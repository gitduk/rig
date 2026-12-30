//! Subprocess execution, environment wiring, setup hooks, and eval-cache probing.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, bail};

use crate::config::{EvalSpec, SetupSpec};
use crate::output::warning;
use crate::paths;
use crate::version::display_version;

/// Serializes interactive stdin prompts across pool workers so concurrent
/// installs can't interleave reads.
static PROMPT_GUARD: Mutex<()> = Mutex::new(());

pub(super) fn lock_prompt() -> MutexGuard<'static, ()> {
    PROMPT_GUARD.lock().expect("prompt guard poisoned")
}

/// Shared by `git.rs` (post-clone, before symlinking) and `plugin.rs`
/// (post-clone/pull, as the plugin's own version marker).
pub fn git_head_commit(repo_dir: &Path) -> anyhow::Result<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_dir)
        .output()
        .context("failed to run `git rev-parse HEAD`")?;
    if !output.status.success() {
        bail!(
            "git rev-parse HEAD failed in {}: {}",
            repo_dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Applies configured `env` to an install subprocess — never inherit-only,
/// or install location depends on the caller's shell.
pub fn apply_env(cmd: &mut Command, env: &BTreeMap<String, String>) -> anyhow::Result<()> {
    if env.is_empty() {
        return Ok(());
    }
    let home = paths::home_dir()?;
    for (key, value) in env {
        cmd.env(key, paths::expand_tilde_in(&home, value));
    }
    Ok(())
}

/// For source types where the package manager places files itself
/// (`[[apt]]`, `[[curl]]`) — rig just records where PATH resolves it.
/// Scans `PATH` directly (no shell) so command names are never interpreted.
pub fn resolve_on_path(name: &str) -> anyhow::Result<String> {
    if name.is_empty() {
        bail!("command name is empty");
    }
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    resolve_on_path_in(name, &path_env).ok_or_else(|| anyhow::anyhow!("{name} is not on PATH"))
}

fn resolve_on_path_in(name: &str, path_env: &std::ffi::OsStr) -> Option<String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let is_exec_file = |p: &Path| {
        if !std::fs::metadata(p).is_ok_and(|m| m.is_file()) {
            return false;
        }
        let Ok(c_path) = CString::new(p.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated path buffer alive for this call.
        unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    };
    if name.contains('/') {
        let candidate = Path::new(name);
        return is_exec_file(candidate).then(|| candidate.display().to_string());
    }
    std::env::split_paths(path_env)
        .map(|dir| dir.join(name))
        .find(|candidate| is_exec_file(candidate))
        .map(|p| p.display().to_string())
}

/// Shared `--version` gate for freshly built/downloaded bins: a build that
/// can't even print its version must never go live. Used by the repo flow
/// and `rig update --self`.
pub fn run_version_smoke(bin: &Path, label: &str) -> anyhow::Result<()> {
    // Always captured: the version text only matters when the check fails.
    run_child_in(
        Command::new(bin).arg("--version"),
        &format!("`{label} --version`"),
        false,
    )
    .with_context(|| format!("`{label} --version` check failed — refusing to make this build live"))
}

#[derive(Debug, Clone, Copy)]
pub enum Phase<'a> {
    Install,
    /// `from`: the version recorded in `rig.lock` before this update.
    Update {
        from: &'a str,
    },
}

impl Phase<'_> {
    /// Present participle for progress lines, so `rig update` stops
    /// announcing "installing".
    pub fn verb(self) -> &'static str {
        match self {
            Phase::Install => "installing",
            Phase::Update { .. } => "updating",
        }
    }

    /// `to` on install or a same-version reinstall, `from -> to` otherwise.
    fn versions(self, to: &str) -> String {
        match self {
            Phase::Update { from } if from != to => {
                format!("{} -> {}", display_version(from), display_version(to))
            }
            _ => display_version(to).to_string(),
        }
    }

    /// (in progress, done) — `--force` on a current version reinstalls.
    fn verbs(self, to: &str) -> (&'static str, &'static str) {
        match self {
            Phase::Install => ("installing", "installed"),
            Phase::Update { from } if from == to => ("reinstalling", "reinstalled"),
            Phase::Update { .. } => ("updating", "updated"),
        }
    }

    /// The bare result word: `installed`, `updated` or `reinstalled`.
    pub fn done_verb(self, to: &str) -> &'static str {
        self.verbs(to).1
    }

    /// Progress text, e.g. `updating 1.0 -> 1.1` or `reinstalling 1.1`.
    pub fn describe_doing(self, to: &str) -> String {
        format!("{} {}", self.verbs(to).0, self.versions(to))
    }

    /// Result text, e.g. `updated 1.0 -> 1.1` or `reinstalled 1.1`.
    pub fn describe_done(self, to: &str) -> String {
        format!("{} {}", self.done_verb(to), self.versions(to))
    }
}

/// `setup`: one field covering both install and update — see the `Split`
/// variant for the rare case that genuinely needs to differ.
pub fn run_setup(
    tool: &str,
    spec: &SetupSpec,
    cwd: &Path,
    phase: Phase,
    env: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    match spec {
        SetupSpec::Single(cmd) => run_shell(tool, cmd, cwd, env),
        SetupSpec::Multiple(cmds) => {
            for cmd in cmds {
                run_shell(tool, cmd, cwd, env)?;
            }
            Ok(())
        }
        SetupSpec::Split { install, update } => {
            let cmd = match phase {
                Phase::Install => install,
                Phase::Update { .. } => update,
            };
            run_shell(tool, cmd, cwd, env)
        }
    }
}

/// `sudo` as a bare word or a `/sudo`-suffixed path, with shell wrapping
/// (`(`/`$(`, `&&`/`|`/`;`) stripped — catches `command sudo`,
/// `/usr/bin/sudo`, and sudo inside a subshell. False positives on `echo
/// sudo` are acceptable: this is a warning, and misses are the real risk.
pub fn mentions_sudo(cmd: &str) -> bool {
    cmd.split_whitespace().any(|word| {
        // Only shell-syntax characters get stripped: `/` and `-` survive so
        // `/usr/bin/sudo` and `sudo -n` still match.
        let bare = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '/' && c != '-');
        bare == "sudo" || bare.ends_with("/sudo")
    })
}

/// Hooks that reach outside rig's control (via `sudo`) are allowed, but
/// must not be silent about it.
pub(super) fn run_shell(
    tool: &str,
    cmd: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    if mentions_sudo(cmd) {
        warning!(
            "{tool}: warning: setup hook runs `sudo` — writes outside rig's control, \
             uninstall will be incomplete: {cmd}"
        );
    }

    // `-e`: `mv a; mv b` must fail on the first `mv`, not report `mv b`'s status.
    let mut command = Command::new("sh");
    command.arg("-ec").arg(cmd).current_dir(cwd);
    apply_env(&mut command, env)?;
    run_child(&mut command, &format!("setup command `{cmd}`"))
}

/// How many trailing lines of a failed child's captured output to keep.
const CAPTURED_TAIL_LINES: usize = 20;

/// Streaming: the child inherits the terminal. Batch mode: its output is
/// captured, dropped on success, and attached to the error on failure —
/// parallel children writing straight to stderr interleave unreadably.
/// `what` names the command in messages, e.g. "`cargo install foo`".
pub(crate) fn run_child(command: &mut Command, what: &str) -> anyhow::Result<()> {
    run_child_in(command, what, crate::output::streaming())
}

pub(super) fn run_child_in(
    command: &mut Command,
    what: &str,
    streaming: bool,
) -> anyhow::Result<()> {
    if streaming {
        let status = command
            .status()
            .with_context(|| format!("failed to run {what}"))?;
        if !status.success() {
            bail!("{what} failed ({status})");
        }
        return Ok(());
    }

    // Batch mode is non-interactive: git would otherwise prompt on /dev/tty.
    let output = command
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .with_context(|| format!("failed to run {what}"))?;
    if output.status.success() {
        return Ok(());
    }
    let head = format!("{what} failed ({})", output.status);
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        bail!(head);
    }
    let skipped = lines.len().saturating_sub(CAPTURED_TAIL_LINES);
    let mut tail = lines[skipped..].join("\n");
    if skipped > 0 {
        tail = format!("… {skipped} earlier lines omitted\n{tail}");
    }
    Err(anyhow::anyhow!(tail).context(head))
}

/// Resolves `eval` to (cacheable?, output to embed, probe evidence).
/// Probe/capture failures degrade to "not cacheable" — never fail the install.
pub fn resolve_eval_cache(
    tool: &str,
    eval: Option<&EvalSpec>,
) -> (Option<bool>, Option<String>, Vec<String>) {
    let Some(eval) = eval else {
        return (None, None, Vec::new());
    };

    match eval.cache_override() {
        Some(false) => return (Some(false), None, Vec::new()),
        Some(true) => {
            let output = crate::evalcache::capture(eval.command())
                .inspect_err(|e| {
                    warning!(
                        "{tool}: warning: eval capture failed for `{}`: {e}",
                        eval.command()
                    )
                })
                .ok();
            return (Some(true), output, Vec::new());
        }
        None => {}
    }

    match crate::evalcache::probe(eval.command()) {
        Ok(probe) => {
            let output = probe.cacheable.then_some(probe.baseline_output);
            (Some(probe.cacheable), output, probe.reasons)
        }
        Err(e) => {
            warning!(
                "{tool}: warning: eval cacheability probe failed for `{}`, falling back to live eval: {e}",
                eval.command()
            );
            (None, None, Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_env_sets_and_expands_tilde_values() {
        let mut map = BTreeMap::new();
        map.insert("RIG_TEST_PLAIN".to_string(), "hello".to_string());
        map.insert("RIG_TEST_TILDE".to_string(), "~/.local".to_string());

        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("echo $RIG_TEST_PLAIN:$RIG_TEST_TILDE");
        apply_env(&mut cmd, &map).expect("apply_env should succeed");

        let output = cmd.output().expect("sh should run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let home = paths::home_dir().expect("$HOME must be set to run this test");
        assert_eq!(stdout.trim(), format!("hello:{}/.local", home.display()));
    }

    #[test]
    fn phase_text_says_reinstalled_when_the_version_did_not_change() {
        let update = Phase::Update { from: "1.0" };
        assert_eq!(update.describe_doing("1.1"), "updating 1.0 -> 1.1");
        assert_eq!(update.describe_done("1.1"), "updated 1.0 -> 1.1");
        assert_eq!(update.describe_doing("1.0"), "reinstalling 1.0");
        assert_eq!(update.describe_done("1.0"), "reinstalled 1.0");
        assert_eq!(Phase::Install.describe_done("1.1"), "installed 1.1");
    }

    #[test]
    fn mentions_sudo_catches_paths_command_and_subshells() {
        assert!(mentions_sudo("sudo apt install x"));
        assert!(mentions_sudo("command sudo apt install x"));
        assert!(mentions_sudo("/usr/bin/sudo apt install x"));
        assert!(mentions_sudo("(sudo apt install x)"));
        assert!(mentions_sudo("$(sudo apt install x)"));
        assert!(mentions_sudo("echo hi && sudo make install"));
        assert!(mentions_sudo("sudo; make install"));
        assert!(mentions_sudo("make install && /usr/bin/sudo make install"));
        assert!(!mentions_sudo("make install"));
        assert!(!mentions_sudo("ls -la"));
    }

    #[test]
    fn run_shell_stops_at_the_first_failing_command() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let err = run_shell("test", "false; touch reached", tmp.path(), &BTreeMap::new())
            .expect_err("`false` must fail the hook");
        assert!(err.to_string().contains("setup command"), "{err}");
        assert!(!tmp.path().join("reached").exists());
    }

    #[test]
    fn batch_mode_attaches_captured_output_tail_to_the_error() {
        let mut command = Command::new("sh");
        command.args(["-c", "seq 1 30; echo boom >&2; exit 3"]);
        let err = run_child_in(&mut command, "`demo`", false).expect_err("exit 3 must fail");

        let chain: Vec<String> = err.chain().map(ToString::to_string).collect();
        assert!(chain[0].starts_with("`demo` failed"), "{chain:?}");
        let tail = &chain[1];
        assert!(tail.starts_with("… 11 earlier lines omitted"), "{tail}");
        assert!(tail.ends_with("boom"), "{tail}");
        assert!(!tail.contains("\n10\n"), "{tail}");
    }

    #[test]
    fn resolve_on_path_finds_only_executable_files_without_a_shell() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();

        let exec = dir.join("mytool");
        std::fs::write(&exec, b"#!/bin/sh\n").expect("write exec");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("chmod +x");

        let plain = dir.join("notexec");
        std::fs::write(&plain, b"data").expect("write non-exec");
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");

        std::fs::create_dir(dir.join("adir")).expect("mkdir");

        let path_env = dir.as_os_str();
        assert_eq!(
            resolve_on_path_in("mytool", path_env),
            Some(exec.display().to_string())
        );
        assert_eq!(resolve_on_path_in("notexec", path_env), None);
        assert_eq!(resolve_on_path_in("adir", path_env), None);
        assert_eq!(resolve_on_path_in("mytool; echo pwned", path_env), None);
        assert_eq!(
            resolve_on_path_in(&exec.display().to_string(), path_env),
            Some(exec.display().to_string())
        );
    }

    #[test]
    fn batch_mode_swallows_output_on_success() {
        let mut command = Command::new("sh");
        command.args(["-c", "echo noisy"]);
        run_child_in(&mut command, "`demo`", false).expect("exit 0 must succeed");
    }
}
