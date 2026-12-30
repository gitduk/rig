//! Handlers for `sync` and `completions`, including rig's own completion script.

use std::collections::HashSet;
use std::fs;
use std::process::ExitCode;

use anyhow::Context as _;

use super::inspect::has_repo_dir;
use super::install::install_entry;
use super::report::{RunReporter, label_width, print_error};
use super::{Cli, Ctx, state_lock_path};
use crate::config::{self, Config};
use crate::initzsh;
use crate::lock;
use crate::paths::Layout;
use crate::sources;
use crate::update;

/// Regenerates `init.zsh` from the current config and clones any plugins
/// that are missing so their `source` line in `init.zsh` resolves. `--force`
/// additionally re-probes every tool's `eval` cacheability in place.
/// `block = false` skips immediately on lock contention (shell startup);
/// `block = true` waits for any active rig process (interactive `rig edit`).
pub(super) fn cmd_sync(force: bool, block: bool) -> anyhow::Result<ExitCode> {
    let _state_lock = if block {
        lock::StateLock::acquire(&state_lock_path()?)?
    } else {
        let Some(guard) = lock::StateLock::try_acquire(&state_lock_path()?)? else {
            eprintln!("rig: warning: another rig process is running; skipping sync");
            return Ok(ExitCode::SUCCESS);
        };
        guard
    };
    let mut ctx = Ctx::load()?;

    let mut failed = false;
    if force {
        let width = label_width(ctx.lock.tool.keys());
        let mut reporter = RunReporter::new(false, width);
        let reports = update::update_all(
            &ctx.config,
            &mut ctx.lock,
            &ctx.layout,
            update::Mode::RefreshEval,
            None,
            false,
            |report| reporter.on_report(report),
        );
        failed |= reporter.finish(&reports);
    }

    let old_keys = fs::read_to_string(&ctx.layout.init_zsh_path)
        .map(|content| initzsh::declared_tool_keys(&content))
        .unwrap_or_default();

    let mut missing = Vec::new();
    // Indexed: the backfill branch below needs `&mut ctx` to save, which a
    // live borrow from `for plugin in &ctx.config.plugin` would rule out.
    for i in 0..ctx.config.plugin.len() {
        let key = config::tool_key(&ctx.config.plugin[i].name).to_string();
        let dest = ctx.layout.plugins_dir.join(&key);
        if dest.exists() {
            // Backfill clones that predate plugin tracking in `rig.lock`,
            // saved right after — same reason as `cmd_install`'s per-tool save.
            if !ctx.lock.tool.contains_key(&key) {
                let result = sources::plugin::read_installed(&ctx.config.plugin[i], &ctx.layout)
                    .and_then(|tool_lock| {
                        ctx.lock.tool.insert(key, tool_lock);
                        ctx.save()
                    });
                if let Err(e) = result {
                    failed = true;
                    print_error(Some(&ctx.config.plugin[i].name), &e);
                }
            }
            continue;
        }
        missing.push(ctx.config.plugin[i].name.clone());
    }
    // Goes through the same path as `rig install` — a plugin's `sync`-time
    // clone shouldn't skip whatever `install_entry` does around it.
    for name in &missing {
        if let Err(e) = install_entry(&mut ctx, name).and_then(|()| ctx.save()) {
            failed = true;
            print_error(Some(name), &e);
        }
    }

    // Unconditional: `sync`'s job is to regenerate init.zsh from the
    // current config even when no plugin needed cloning or backfilling.
    ctx.save()?;
    write_own_completions(&ctx.config, &ctx.layout)?;
    report_tool_set_diff(&old_keys, &ctx.config);
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

pub(super) fn cmd_completions(shell: clap_complete::Shell) {
    // Best-effort: without a readable config, tool names just don't complete.
    let config = Ctx::load().ok().map(|ctx| ctx.config);
    let mut cmd = completion_command(config.as_ref());
    let name = cmd.get_name().to_string();
    clap_complete::generate(shell, &mut cmd, name, &mut std::io::stdout());
}

/// Bakes configured tool names into the completion script as candidates.
/// Only the generated script sees them; argument parsing stays open.
fn completion_command(config: Option<&Config>) -> clap::Command {
    let cmd = <Cli as clap::CommandFactory>::command();
    let Some(config) = config else { return cmd };
    let entries = config::all_entries(config);
    let candidates = |cd_only: bool| {
        let values: Vec<clap::builder::PossibleValue> = entries
            .iter()
            .filter(|e| !cd_only || has_repo_dir(e))
            .map(|e| {
                let value = clap::builder::PossibleValue::new(e.key());
                match e.description() {
                    Some(desc) => value.help(desc.to_owned()),
                    None => value,
                }
            })
            .collect();
        clap::builder::PossibleValuesParser::new(values)
    };
    let cmd = ["install", "update", "remove"]
        .into_iter()
        .fold(cmd, |cmd, sub| {
            cmd.mut_subcommand(sub, |s| {
                s.mut_arg("tools", |a| a.value_parser(candidates(false)))
            })
        });
    cmd.mut_subcommand("cd", |s| {
        s.mut_arg("tool", |a| a.value_parser(candidates(true)))
    })
    .mut_subcommand("info", |s| {
        s.mut_arg("tool", |a| a.value_parser(candidates(false)))
    })
}

/// `rig` isn't installed via its own `[[repo]]`/`[[cargo]]` flow, so nothing
/// else keeps its completions in `completions_dir` current — sync does it.
fn write_own_completions(config: &Config, layout: &Layout) -> anyhow::Result<()> {
    let mut cmd = completion_command(Some(config));
    let mut buf = Vec::new();
    clap_complete::generate(clap_complete::Shell::Zsh, &mut cmd, "rig", &mut buf);
    fs::create_dir_all(&layout.completions_dir)
        .with_context(|| format!("failed to create {}", layout.completions_dir.display()))?;
    let dest = layout.completions_dir.join("_rig");
    let contents = String::from_utf8_lossy(&buf);
    lock::atomic_write(&dest, &contents)
        .with_context(|| format!("failed to write {}", dest.display()))
}

/// `rig sync` can fire unattended on shell startup — this is the only
/// feedback that a manual `~/.rig.toml` edit actually took effect.
fn report_tool_set_diff(old_keys: &HashSet<String>, config: &Config) {
    let new_keys: HashSet<String> = config::all_entries(config)
        .into_iter()
        .map(|e| e.key())
        .collect();

    for (prefix, mut keys) in [
        (
            "+ added",
            new_keys
                .difference(old_keys)
                .map(String::as_str)
                .collect::<Vec<_>>(),
        ),
        (
            "- removed",
            old_keys
                .difference(&new_keys)
                .map(String::as_str)
                .collect::<Vec<_>>(),
        ),
    ] {
        if !keys.is_empty() {
            keys.sort_unstable();
            println!("{prefix}: {}", keys.join(", "));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BinSpec, CargoEntry, Common, Host, RepoEntry};
    use clap::{CommandFactory, FromArgMatches};

    #[test]
    fn completion_offers_tool_names_with_cd_limited_to_repo_dirs() {
        let mut config = Config::default();
        config.repo.push(RepoEntry {
            name: "dandavison/delta".to_string(),
            host: Host::Github,
            bpick: None,
            extract: None,
            common: Common {
                bin: Some(BinSpec::Single("delta".to_string())),
                ..config::test_common()
            },
        });
        config.cargo.push(CargoEntry {
            name: "eza-community/eza".to_string(),
            common: config::test_common(),
        });
        let mut buf = Vec::new();
        let mut cmd = completion_command(Some(&config));
        clap_complete::generate(clap_complete::Shell::Zsh, &mut cmd, "rig", &mut buf);
        let script = String::from_utf8(buf).expect("utf8 completion script");

        let tool_arg = |prefix: &str| {
            script
                .lines()
                .find(|l| l.contains(prefix))
                .unwrap_or_else(|| panic!("no `{prefix}` line in:\n{script}"))
                .to_string()
        };
        let cd = tool_arg("'::tool");
        assert!(cd.contains("delta") && !cd.contains("eza"), "{cd}");
        let install = tool_arg("'*::tools");
        assert!(
            install.contains("delta") && install.contains("eza"),
            "{install}"
        );
    }

    #[test]
    fn completion_parsing_still_accepts_unlisted_tools() {
        let matches = Cli::command()
            .try_get_matches_from(["rig", "cd", "not-in-config"])
            .expect("the real parser has no possible-values restriction");
        assert!(Cli::from_arg_matches(&matches).is_ok());
    }
}
