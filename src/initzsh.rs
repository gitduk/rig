//! Generates `init.zsh` — fpath, a `compdef` queue, env, `RIG_CMD` +
//! `command_not_found`, cached/live `eval` blocks, and the plugin load
//! queue. Pure text assembly; writing the file is the caller's job.

use std::collections::HashSet;

use crate::config::{self, BinSpec, Common, Config, EvalSpec, tool_key};
use crate::lock::{Lock, ToolLock};
use crate::paths::Layout;

/// Reads back `RIG_CMD` plus the `# rig-plugin:` markers `render_plugins`
/// leaves (plugins never enter `RIG_CMD`) — lets `sync` diff declared tools.
pub fn declared_tool_keys(init_zsh: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    let mut in_rig_cmd = false;
    for line in init_zsh.lines() {
        if let Some(plugin) = line.strip_prefix("# rig-plugin: ") {
            keys.insert(plugin.to_string());
        } else if in_rig_cmd {
            if line.trim() == ")" {
                in_rig_cmd = false;
            } else if let Some(name) = line.split_whitespace().nth(1) {
                keys.insert(name.to_string());
            }
        } else if line.trim() == "RIG_CMD=(" {
            in_rig_cmd = true;
        }
    }
    keys
}

pub fn render(config: &Config, lock: &Lock, layout: &Layout) -> String {
    let entries: Vec<(String, &Common)> = config::all_entries(config)
        .into_iter()
        .filter_map(|e| e.common().map(|c| (e.key(), c)))
        .collect();
    let eager: Vec<(String, &Common)> = entries.iter().filter(|(_, c)| !c.lazy).cloned().collect();

    let mut out = String::new();
    render_fpath(&mut out, layout);
    render_compdef_queue(&mut out);
    render_env(&mut out, &eager);
    render_run(&mut out, &eager);
    render_rig_cmd_and_handler(&mut out, config, layout);
    render_eval_blocks(&mut out, &eager, lock);
    render_lazy_blocks(&mut out, config, lock);
    render_plugins(&mut out, config, layout);
    out
}

fn render_fpath(out: &mut String, layout: &Layout) {
    out.push_str(&format!(
        "fpath=(\"{}\" $fpath)\n\n",
        escape_dquoted(&layout.completions_dir.display().to_string())
    ));
}

/// Sourced before compinit (fpath), so eval output's `compdef` gets queued
/// and replayed at the first precmd after compinit — which may be deferred.
fn render_compdef_queue(out: &mut String) {
    out.push_str(
        r#"if (( ! ${+functions[compdef]} )); then
  typeset -ga _rig_compdef_queue
  compdef() { _rig_compdef_queue+=("${(j: :)${(@q)@}}") }
  typeset -g _rig_compdef_shim=$functions[compdef]
  _rig_compdef_replay() {
    (( ${+functions[compdef]} )) || return
    [[ $functions[compdef] == $_rig_compdef_shim ]] && return
    local call
    for call in $_rig_compdef_queue; do eval "compdef $call"; done
    unset _rig_compdef_queue _rig_compdef_shim
    precmd_functions=(${precmd_functions:#_rig_compdef_replay})
    unfunction _rig_compdef_replay
  }
  precmd_functions+=(_rig_compdef_replay)
fi

"#,
    );
}

/// Rig, not the shell, is responsible for `~` expansion in `env`.
fn render_env(out: &mut String, entries: &[(String, &Common)]) {
    for (_, common) in entries {
        for (key, value) in &common.env {
            out.push_str(&format!(
                "export {key}=\"{}\"\n",
                expand_tilde_export(value)
            ));
        }
    }
    out.push('\n');
}

/// Plain shell text (e.g. an alias) — unlike `eval`, output isn't captured.
fn render_run(out: &mut String, entries: &[(String, &Common)]) {
    for (_, common) in entries {
        let Some(run) = &common.run else { continue };
        for line in run.lines() {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push('\n');
}

/// Rig expands a leading `~` itself; the rest is escaped so it can't
/// break out of the double-quoted `export` or trigger zsh substitution.
fn expand_tilde_export(value: &str) -> String {
    match value.strip_prefix("~/") {
        Some(rest) => format!("$HOME/{}", escape_dquoted(rest)),
        None if value == "~" => "$HOME".to_string(),
        None => escape_dquoted(value),
    }
}

fn escape_dquoted(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '"' | '`' | '$') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// `RIG_CMD` covers every configured tool, installed or not.
fn render_rig_cmd_and_handler(out: &mut String, config: &Config, layout: &Layout) {
    out.push_str("typeset -gA RIG_CMD\nRIG_CMD=(\n");
    for entry in config::all_entries(config) {
        // A plugin is sourced, never invoked by command name.
        let Some(common) = entry.common() else {
            continue;
        };
        let key = entry.key();
        // The lock key stays scope-prefixed, but a real command is never
        // typed with the `@scope/` prefix — guess by last path segment.
        let default = tool_key(entry.name());
        for cmd in BinSpec::declared_names(common.bin.as_ref(), default) {
            out.push_str(&format!("  {cmd} {key}\n"));
        }
    }
    out.push_str(")\n\n");

    out.push_str(&format!(
        r#"if (( ${{+functions[command_not_found_handler]}} )) && [[ $functions[command_not_found_handler] != *RIG_CMD* ]]; then
  functions -c command_not_found_handler _rig_prev_cnf_handler
fi
command_not_found_handler() {{
  local tool="${{RIG_CMD[$1]}}"
  [[ -z "$tool" ]] && tool=$(rig which "$1" 2>/dev/null)
  if [[ -z "$tool" ]]; then
    if (( ${{+functions[_rig_prev_cnf_handler]}} )); then
      _rig_prev_cnf_handler "$@"
      return $?
    fi
    print -ru2 "zsh: command not found: $1"
    return 127
  fi
  rig install "$tool" || return 127
  source "{init_zsh}"
  rehash
  command "$@"
}}


# `rig cd` must change this shell's directory, which a subprocess can't do —
# shadow rig here and delegate every other invocation (flags too) to `command rig`.
rig() {{
  if [[ $1 == cd && ( $# -eq 1 || ( $# -eq 2 && $2 != -* ) ) ]]; then
    local dir
    dir=$(command rig cd "${{@:2}}") || return $?
    builtin cd -- "$dir"
  else
    command rig "$@"
  fi
}}

"#,
        init_zsh = escape_dquoted(&layout.init_zsh_path.display().to_string())
    ));
}

/// `eval` only appears once a tool is installed and probed; an unprobed
/// installed tool falls back to a live call, never silence.
fn render_eval_blocks(out: &mut String, entries: &[(String, &Common)], lock: &Lock) {
    for (key, common) in entries {
        let Some(eval) = &common.eval else { continue };
        let Some(tool_lock) = lock.tool.get(key) else {
            continue;
        };
        out.push_str(&render_eval_text(eval, tool_lock));
        out.push('\n');
    }
}

/// Cached -> inline the captured output; else a plain `eval` call. Shared
/// so the eager and lazy render paths can't disagree on this decision.
fn render_eval_text(eval: &EvalSpec, tool_lock: &ToolLock) -> String {
    let cmd = eval.command();
    if tool_lock.eval_is_cached()
        && let Some(cached) = &tool_lock.eval_cached_output
    {
        format!("# cached: {cmd} (evidence: none — probed clean)\n{cached}\n")
    } else {
        format!("eval \"$({cmd})\"\n")
    }
}

/// `lazy = true`: env + eval + run move into a shared init, run once from
/// whichever trigger fires first (command name, or `bind`'s ZLE widget).
fn render_lazy_blocks(out: &mut String, config: &Config, lock: &Lock) {
    for entry in config::all_entries(config) {
        // A plugin has no `Common` and thus can never be `lazy`.
        let Some(common) = entry.common() else {
            continue;
        };
        if !common.lazy || (common.env.is_empty() && common.eval.is_none() && common.run.is_none())
        {
            continue;
        }
        let key = entry.key();
        let Some(tool_lock) = lock.tool.get(&key) else {
            continue;
        };
        let names = BinSpec::declared_names(common.bin.as_ref(), tool_key(entry.name()));
        let bound = common
            .bind
            .as_deref()
            .and_then(|spec| spec.split_once(':'))
            .map(|(key_seq, widget)| (quote_bindkey_seq(key_seq), widget));
        if names.is_empty() && bound.is_none() {
            continue;
        }

        let ident = zsh_ident(&key);
        let init_fn = format!("_rig_lazy_init_{ident}");

        let mut body = String::new();
        if !names.is_empty() {
            body.push_str(&format!("  unfunction {} 2>/dev/null\n", names.join(" ")));
        }
        for (env_key, value) in &common.env {
            body.push_str(&format!(
                "  export {env_key}=\"{}\"\n",
                expand_tilde_export(value)
            ));
        }
        if let Some(eval) = &common.eval {
            for line in render_eval_text(eval, tool_lock).lines() {
                body.push_str(&format!("  {line}\n"));
            }
        }
        if let Some(run) = &common.run {
            for line in run.lines() {
                body.push_str(&format!("  {line}\n"));
            }
        }
        out.push_str(&format!("{init_fn}() {{\n{body}}}\n\n"));

        // Rebinding on every trigger path (not just the widget one) lets a
        // typed command name fix up `bind`'s key too, whichever fires first.
        let rebind = bound
            .as_ref()
            .map(|(quoted_seq, widget)| format!("  bindkey {quoted_seq} {widget}\n"))
            .unwrap_or_default();
        for name in &names {
            out.push_str(&format!(
                "{name}() {{\n  {init_fn}\n{rebind}  {name} \"$@\"\n}}\n\n"
            ));
        }

        if let Some((quoted_seq, widget)) = &bound {
            let widget_fn = format!("_rig_lazy_bind_{ident}");
            out.push_str(&format!(
                "{widget_fn}() {{\n  {init_fn}\n{rebind}  zle {widget}\n}}\n\
                 zle -N {widget_fn}\n\
                 bindkey {quoted_seq} {widget_fn}\n\n"
            ));
        }
    }
}

fn quote_bindkey_seq(key_seq: &str) -> String {
    if let Some(rest) = key_seq
        .strip_prefix("$'")
        .and_then(|rest| rest.strip_suffix('\''))
        && is_valid_ansi_c_body(rest)
    {
        key_seq.to_string()
    } else {
        format!("'{}'", key_seq.replace('\'', r"'\''"))
    }
}

/// True when `body` contains no unescaped single quotes inside `$'...'`.
fn is_valid_ansi_c_body(body: &str) -> bool {
    let mut escaped = false;
    for ch in body.chars() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '\'' {
            return false;
        }
    }
    !escaped
}

/// A tool key can contain `@`, `/`, `-` — none valid in a zsh identifier.
fn zsh_ident(key: &str) -> String {
    key.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Plugins are sourced in config order, and each plugin's `run` is emitted
/// right after its `source` — the functions `run` may call are only defined
/// once the plugin has been sourced.
fn render_plugins(out: &mut String, config: &Config, layout: &Layout) {
    for plugin in &config.plugin {
        let key = tool_key(&plugin.name);
        out.push_str(&format!("# rig-plugin: {key}\n"));
        let clone_dir = layout.plugins_dir.join(key);
        if let Some(source) = &plugin.source {
            out.push_str(&format!(
                "source \"{}\"\n",
                escape_dquoted(&clone_dir.join(source).display().to_string())
            ));
        }
        if let Some(run) = &plugin.run {
            for line in run.lines() {
                out.push_str(line);
                out.push('\n');
            }
        }
        out.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, EvalSpec, Host, PluginEntry, RepoEntry, RunSpec};
    use crate::lock::ToolLock;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn layout() -> Layout {
        Layout::new(Path::new("/home/kaige"), "~/.local")
    }

    fn repo_entry(name: &str, eval: Option<EvalSpec>) -> RepoEntry {
        RepoEntry {
            name: name.to_string(),
            host: Host::Github,
            bpick: None,
            extract: None,
            common: Common {
                eval,
                ..config::test_common()
            },
        }
    }

    fn lazy_repo_entry(
        name: &str,
        env: BTreeMap<String, String>,
        eval: Option<EvalSpec>,
        bind: Option<&str>,
    ) -> RepoEntry {
        RepoEntry {
            name: name.to_string(),
            host: Host::Github,
            bpick: None,
            extract: None,
            common: Common {
                env,
                eval,
                lazy: true,
                bind: bind.map(str::to_string),
                ..config::test_common()
            },
        }
    }

    #[test]
    fn lazy_tool_defers_env_and_eval_into_a_stub_function() {
        let mut env = BTreeMap::new();
        env.insert("ATUIN_TMUX_POPUP".to_string(), "false".to_string());
        let mut config = Config::default();
        config.repo.push(lazy_repo_entry(
            "atuinsh/atuin",
            env,
            Some(EvalSpec::Cmd("atuin init zsh".to_string())),
            None,
        ));

        let mut lock = Lock::default();
        lock.tool
            .insert("atuin".to_string(), tool_lock_with_eval(None, None));

        let out = render(&config, &lock, &layout());
        let lines: Vec<&str> = out.lines().collect();

        assert!(!lines.contains(&"export ATUIN_TMUX_POPUP=\"false\""));
        assert!(!lines.contains(&"eval \"$(atuin init zsh)\""));
        assert!(lines.contains(&"_rig_lazy_init_atuin() {"));
        assert!(lines.contains(&"  unfunction atuin 2>/dev/null"));
        assert!(lines.contains(&"  export ATUIN_TMUX_POPUP=\"false\""));
        assert!(lines.contains(&"  eval \"$(atuin init zsh)\""));
        assert!(lines.contains(&"atuin() {"));
        assert!(lines.contains(&"  _rig_lazy_init_atuin"));
        assert!(lines.contains(&"  atuin \"$@\""));
    }

    #[test]
    fn lazy_tool_not_yet_installed_is_skipped() {
        let mut config = Config::default();
        config.repo.push(lazy_repo_entry(
            "atuinsh/atuin",
            BTreeMap::new(),
            Some(EvalSpec::Cmd("atuin init zsh".to_string())),
            None,
        ));

        let out = render(&config, &Lock::default(), &layout());

        assert!(!out.contains("atuin() {"));
    }

    #[test]
    fn lazy_bind_wires_a_placeholder_widget_that_rebinds_on_first_use() {
        let mut config = Config::default();
        config.repo.push(lazy_repo_entry(
            "denisidoro/navi",
            BTreeMap::new(),
            Some(EvalSpec::Cmd("navi widget zsh".to_string())),
            Some("^g:_navi_widget"),
        ));

        let mut lock = Lock::default();
        lock.tool
            .insert("navi".to_string(), tool_lock_with_eval(None, None));

        let out = render(&config, &lock, &layout());
        let lines: Vec<&str> = out.lines().collect();

        assert!(lines.contains(&"_rig_lazy_bind_navi() {"));
        assert!(lines.contains(&"  _rig_lazy_init_navi"));
        assert!(lines.contains(&"  bindkey '^g' _navi_widget"));
        assert!(lines.contains(&"  zle _navi_widget"));
        assert!(lines.contains(&"zle -N _rig_lazy_bind_navi"));
        assert!(lines.contains(&"bindkey '^g' _rig_lazy_bind_navi"));
        // The command-name path rebinds too, so whichever trigger fires
        // first leaves the key pointed at the real widget, not the stub.
        assert!(lines.contains(&"navi() {"));
        assert!(lines.contains(&"  _rig_lazy_init_navi"));
    }

    #[test]
    fn expand_tilde_export_escapes_dquote_metacharacters() {
        assert_eq!(
            expand_tilde_export(r#"say "hi" `whoami` $USER \done"#),
            r#"say \"hi\" \`whoami\` \$USER \\done"#
        );
        assert_eq!(
            expand_tilde_export("~/configs/$secret"),
            r"$HOME/configs/\$secret"
        );
        assert_eq!(expand_tilde_export("~"), "$HOME");
    }

    #[test]
    fn eager_run_is_rendered_verbatim_at_top_level() {
        let mut config = Config::default();
        config.repo.push(RepoEntry {
            name: "casey/just".to_string(),
            host: Host::Github,
            bpick: None,
            extract: None,
            common: Common {
                run: Some(RunSpec::Single(r#"alias js="just""#.to_string())),
                ..config::test_common()
            },
        });

        let out = render(&config, &Lock::default(), &layout());
        let lines: Vec<&str> = out.lines().collect();

        assert!(lines.contains(&r#"alias js="just""#));
    }

    #[test]
    fn lazy_run_is_deferred_into_the_shared_init_function() {
        let mut config = Config::default();
        config.repo.push(RepoEntry {
            name: "dandavison/delta".to_string(),
            host: Host::Github,
            bpick: None,
            extract: None,
            common: Common {
                run: Some(RunSpec::Multiple(vec![
                    "alias d=delta".to_string(),
                    "alias dd=\"delta --diff-so-fancy\"".to_string(),
                ])),
                lazy: true,
                ..config::test_common()
            },
        });

        let mut lock = Lock::default();
        lock.tool
            .insert("delta".to_string(), tool_lock_with_eval(None, None));

        let out = render(&config, &lock, &layout());
        let lines: Vec<&str> = out.lines().collect();

        // Not rendered before the tool's own init function ran.
        assert!(!lines.contains(&"alias d=delta"));
        assert!(lines.contains(&"_rig_lazy_init_delta() {"));
        assert!(lines.contains(&"  alias d=delta"));
        assert!(lines.contains(&"  alias dd=\"delta --diff-so-fancy\""));
    }

    /// A no-op sync must render byte-identical text, or every shell
    /// start rewrites init.zsh (and its backup) for nothing.
    #[test]
    fn env_and_mapped_bins_render_in_key_order() {
        let mut config = Config::default();
        config.repo.push(RepoEntry {
            name: "Nukesor/pueue".to_string(),
            host: Host::Github,
            bpick: None,
            extract: None,
            common: Common {
                env: ["Z_VAR", "A_VAR", "M_VAR"]
                    .map(|k| (k.to_string(), "1".to_string()))
                    .into(),
                bin: Some(BinSpec::Mapped(
                    [("pueued*-musl", "pueued"), ("pueue*-musl", "pueue")]
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .into(),
                )),
                ..config::test_common()
            },
        });

        let out = render(&config, &Lock::default(), &layout());
        let pos = |needle: &str| out.find(needle).expect(needle);

        assert!(pos("export A_VAR") < pos("export M_VAR"));
        assert!(pos("export M_VAR") < pos("export Z_VAR"));
        assert!(pos("  pueue pueue\n") < pos("  pueued pueue\n"));
    }

    #[test]
    fn rig_cmd_covers_uninstalled_tools() {
        let mut config = Config::default();
        config.repo.push(repo_entry("dandavison/delta", None));

        let lock = Lock::default();
        let out = render(&config, &lock, &layout());

        assert!(out.contains("RIG_CMD"));
        assert!(out.contains("delta delta"));
        assert!(out.contains("command_not_found_handler"));
    }

    #[test]
    fn declared_tool_keys_round_trips_through_a_rendered_rig_cmd_block() {
        let mut config = Config::default();
        config.repo.push(repo_entry("dandavison/delta", None));
        config.repo.push(repo_entry("sharkdp/fd", None));

        let out = render(&config, &Lock::default(), &layout());
        let keys = declared_tool_keys(&out);

        assert_eq!(keys.len(), 2);
        assert!(keys.contains("delta"));
        assert!(keys.contains("fd"));
    }

    /// A plugin never enters `RIG_CMD` — without this, `sync`'s diff report
    /// would call every plugin newly "added" on every single run.
    #[test]
    fn declared_tool_keys_also_round_trips_plugin_markers() {
        let mut config = Config::default();
        config.repo.push(repo_entry("dandavison/delta", None));
        config.plugin.push(PluginEntry {
            name: "zsh-users/zsh-autosuggestions".to_string(),
            host: Host::Github,
            description: None,
            source: Some("zsh-autosuggestions.zsh".to_string()),
            run: None,
        });

        let out = render(&config, &Lock::default(), &layout());
        let keys = declared_tool_keys(&out);

        assert_eq!(keys.len(), 2);
        assert!(keys.contains("delta"));
        assert!(keys.contains("zsh-autosuggestions"));
    }

    #[test]
    fn cached_eval_is_inlined_and_live_eval_is_not() {
        let mut config = Config::default();
        config.repo.push(repo_entry(
            "ajeetdsouza/zoxide",
            Some(EvalSpec::Cmd("zoxide init zsh".to_string())),
        ));
        config.repo.push(repo_entry(
            "jdx/mise",
            Some(EvalSpec::Cmd("mise activate zsh".to_string())),
        ));

        let mut lock = Lock::default();
        lock.tool.insert(
            "zoxide".to_string(),
            tool_lock_with_eval(Some(true), Some("_zoxide_hook() { :; }".to_string())),
        );
        lock.tool
            .insert("mise".to_string(), tool_lock_with_eval(Some(false), None));

        let out = render(&config, &lock, &layout());

        assert!(out.contains("# cached: zoxide init zsh"));
        assert!(out.contains("_zoxide_hook"));
        assert!(out.contains("eval \"$(mise activate zsh)\""));
    }

    fn tool_lock_with_eval(cacheable: Option<bool>, cached_output: Option<String>) -> ToolLock {
        ToolLock {
            eval_cacheable: cacheable,
            eval_cached_output: cached_output,
            ..crate::lock::test_tool_lock()
        }
    }

    #[test]
    fn plugin_source_and_run_are_emitted() {
        let mut config = Config::default();
        config.plugin.push(PluginEntry {
            name: "zsh-users/zsh-autosuggestions".to_string(),
            host: Host::Github,
            description: None,
            source: Some("zsh-autosuggestions.zsh".to_string()),
            run: Some(RunSpec::Single("_zsh_autosuggest_start".to_string())),
        });

        let out = render(&config, &Lock::default(), &layout());

        assert!(out.contains(
            "/home/kaige/.local/share/rig/plugins/zsh-autosuggestions/zsh-autosuggestions.zsh"
        ));
        assert!(out.contains("_zsh_autosuggest_start"));
    }

    #[test]
    fn rendered_output_is_syntactically_valid_zsh() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut config = Config::default();
        config.repo.push(repo_entry(
            "dandavison/delta",
            Some(EvalSpec::Detailed {
                cmd: "starship init zsh".to_string(),
                cache: Some(false),
            }),
        ));
        config.plugin.push(PluginEntry {
            name: "zsh-users/zsh-autosuggestions".to_string(),
            host: Host::Github,
            description: None,
            source: Some("zsh-autosuggestions.zsh".to_string()),
            run: Some(RunSpec::Single(
                "ZSH_AUTOSUGGEST_STRATEGY=(match_prev_cmd history)".to_string(),
            )),
        });
        let mut env = BTreeMap::new();
        env.insert("ATUIN_TMUX_POPUP".to_string(), "false".to_string());
        config.repo.push(lazy_repo_entry(
            "atuinsh/atuin",
            env,
            Some(EvalSpec::Cmd("atuin init zsh".to_string())),
            Some("^r:_atuin_search_widget"),
        ));
        config.repo.push(RepoEntry {
            name: "casey/just".to_string(),
            host: Host::Github,
            bpick: None,
            extract: None,
            common: Common {
                run: Some(RunSpec::Single(r#"alias js="just""#.to_string())),
                ..config::test_common()
            },
        });

        let mut lock = Lock::default();
        lock.tool.insert(
            "delta".to_string(),
            tool_lock_with_eval(Some(true), Some("alias cat=bat".to_string())),
        );
        lock.tool.insert(
            "atuin".to_string(),
            tool_lock_with_eval(
                Some(true),
                Some(
                    "function __atuin_hook() {\n  local x=\"quoted `cmd` \\$val\"\n}\nprecmd_functions+=(__atuin_hook)"
                        .to_string(),
                ),
            ),
        );

        let out = render(&config, &lock, &layout());

        let mut child = Command::new("zsh")
            .arg("-n")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("zsh should be on PATH");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(out.as_bytes())
            .expect("write to zsh -n");
        let result = child.wait_with_output().expect("zsh -n should run");

        assert!(
            result.status.success(),
            "zsh -n rejected generated init.zsh:\n{}\n--- output ---\n{out}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    /// Guarded (zoxide) and unguarded (clap) `compdef` both run before
    /// compinit; the first precmd still sees rig's shim and must wait.
    #[test]
    fn compdef_before_compinit_is_replayed_after_it() {
        use std::process::Command;

        let mut config = Config::default();
        config.repo.push(repo_entry(
            "ajeetdsouza/zoxide",
            Some(EvalSpec::Cmd("zoxide init zsh".to_string())),
        ));
        let mut lock = Lock::default();
        lock.tool.insert(
            "zoxide".to_string(),
            tool_lock_with_eval(
                Some(true),
                Some(
                    "_z_comp() {}\n\
                     [[ \"${+functions[compdef]}\" -ne 0 ]] && \\compdef _z_comp j\n\
                     compdef _z_comp 'two words' -p 'x*'"
                        .to_string(),
                ),
            ),
        );
        let out = render(&config, &lock, &layout());

        let script = format!(
            "{out}\n\
             for f in $precmd_functions; $f\n\
             autoload -Uz compinit; compinit -D -u\n\
             for f in $precmd_functions; $f\n\
             print -r -- \"$_comps[j]|$_comps[two words]|${{+_patcomps[x*]}}|$precmd_functions\""
        );
        let output = Command::new("zsh")
            .args(["--no-rcs", "-c", &script])
            .output()
            .expect("zsh -c should run");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && stderr.is_empty(), "{stderr}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "_z_comp|_z_comp|1|"
        );
    }

    /// Sources a rendered init.zsh under a fake `rig` and runs `script`.
    /// The fake echoes how it was called, so tests see what the wrapper passed.
    fn run_rig_wrapper(script: &str) -> (std::path::PathBuf, String) {
        use std::fs;
        use std::process::Command;

        let tmp = tempfile::tempdir().expect("tempdir").keep();
        let home = tmp.join("home");
        let layout = Layout::new(&home, "~/.local");
        fs::create_dir_all(&layout.state_dir).expect("mkdir state dir");

        let mut config = Config::default();
        config.repo.push(repo_entry("dandavison/delta", None));
        let out = render(&config, &Lock::default(), &layout);
        fs::write(&layout.init_zsh_path, &out).expect("write init.zsh");

        // `cd` prints exactly a path on stdout like the real binary, picked by
        // args so tests can tell `rig cd` from `rig cd delta` from anything else.
        let target = tmp.join("repo");
        fs::create_dir_all(target.join("one")).expect("mkdir target");
        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        let fake_rig = bin_dir.join("rig");
        fs::write(
            &fake_rig,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = cd ] && [ $# -eq 1 ]; then printf '%s\\n' '{t}/one'\n\
                 elif [ \"$1 $2\" = \"cd delta\" ] && [ $# -eq 2 ]; then printf '%s\\n' '{t}'\n\
                 else echo \"passthrough $*\"; fi\n",
                t = target.display()
            ),
        )
        .expect("write fake rig");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_rig, fs::Permissions::from_mode(0o755))
                .expect("chmod fake rig");
        }

        let script = format!("source {}\n{script}", layout.init_zsh_path.display());
        // Must not read ~/.zshenv: that can prepend ~/.local/bin to $PATH
        // and shadow the fake rig, so keep the session clean with --no-rcs.
        let output = Command::new("zsh")
            .arg("--no-rcs")
            .arg("-c")
            .arg(&script)
            .current_dir(&tmp)
            .env(
                "PATH",
                format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap()),
            )
            .output()
            .expect("zsh -c should run");
        assert!(
            output.status.success(),
            "wrapper script failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        fs::remove_dir_all(&tmp).expect("cleanup tempdir");
        (target, stdout)
    }

    #[test]
    fn rig_cd_wrapper_changes_directory_in_the_loaded_shell() {
        let (target, stdout) = run_rig_wrapper("rig cd delta\npwd");
        assert_eq!(stdout, target.display().to_string());
    }

    #[test]
    fn rig_cd_wrapper_without_a_tool_still_changes_directory() {
        let (target, stdout) = run_rig_wrapper("rig cd\npwd");
        assert_eq!(stdout, target.join("one").display().to_string());
    }

    #[test]
    fn command_not_found_handler_chains_existing_handler() {
        let mut config = Config::default();
        config.repo.push(repo_entry("dandavison/delta", None));
        let out = render(&config, &Lock::default(), &layout());
        assert!(out.contains("_rig_prev_cnf_handler"));
        assert!(out.contains("!= *RIG_CMD*"));
    }

    #[test]
    fn quote_bindkey_seq_validates_ansi_c_quoting() {
        assert_eq!(quote_bindkey_seq(r"$'\C-r'"), r"$'\C-r'");
        assert_eq!(quote_bindkey_seq(r"$'\''"), r"$'\''");
        assert_eq!(quote_bindkey_seq(r"$'a'b'"), r"'$'\''a'\''b'\'''");
        assert_eq!(quote_bindkey_seq("^R"), "'^R'");
    }

    #[test]
    fn rig_cd_wrapper_passes_flags_through_untouched() {
        let (target, stdout) = run_rig_wrapper("rig cd --help\npwd");
        let mut lines = stdout.lines();
        assert_eq!(lines.next(), Some("passthrough cd --help"));
        assert_ne!(lines.next(), Some(target.display().to_string().as_str()));
    }
}
