//! `[[plugin]]` — rig only clones/updates; zsh sources the result
//! directly, so there's no build step and no bin/completions collection
//! here (unlike every other source type in this module). Still produces
//! a `ToolLock` like the other six, tracked in `rig.lock` the same way.

use std::path::Path;
use std::process::Command;

use anyhow::bail;
use time::OffsetDateTime;

use crate::config::PluginEntry;
use crate::lock::ToolLock;
use crate::output::progress;
use crate::paths::Layout;

use super::{git_head_commit, run_child, tool_key};

pub fn install(entry: &PluginEntry, layout: &Layout) -> anyhow::Result<ToolLock> {
    let dest = layout.plugins_dir.join(tool_key(&entry.name));
    if dest.exists() {
        bail!("{} already cloned; use update() to pull", dest.display());
    }

    progress!(
        "{}: installing via git clone ({})",
        tool_key(&entry.name),
        entry.name
    );
    let url = super::git::clone_url(entry.host, &entry.name);
    run_child(
        Command::new("git")
            .args(["clone", "--quiet", &url])
            .arg(&dest),
        &format!("`git clone {url}`"),
    )?;
    build_lock(entry, &dest)
}

pub fn update(entry: &PluginEntry, layout: &Layout) -> anyhow::Result<ToolLock> {
    let key = tool_key(&entry.name);
    let dest = layout.plugins_dir.join(key);
    let expected_url = super::git::clone_url(entry.host, &entry.name);
    if let Some(origin_url) = git_origin_url(&dest)
        && normalize_git_url(&origin_url) != normalize_git_url(&expected_url)
    {
        bail!(
            "{key}: origin is {origin_url}, but config expects {expected_url} — \
             run `rig remove {key} && rig sync` to switch hosts"
        );
    }
    progress!("{key}: updating via git pull ({})", entry.name);
    run_child(
        Command::new("git")
            .args(["pull", "--quiet"])
            .current_dir(&dest),
        &format!("`git pull` in {}", dest.display()),
    )?;
    build_lock(entry, &dest)
}

fn git_origin_url(repo_dir: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(repo_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!url.is_empty()).then_some(url)
}

fn normalize_git_url(url: &str) -> &str {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed.strip_suffix(".git").unwrap_or(trimmed)
}

/// The upstream HEAD a `git pull` would land, without touching the clone.
pub fn remote_head_commit(entry: &PluginEntry) -> anyhow::Result<String> {
    super::git::remote_head_commit(entry.host, &entry.name)
}

/// Reads an already-cloned plugin's current commit into a `ToolLock`
/// without touching it — backfills `rig.lock` for clones that predate
/// plugin tracking, so `sync` doesn't reclone what's already on disk.
pub fn read_installed(entry: &PluginEntry, layout: &Layout) -> anyhow::Result<ToolLock> {
    let dest = layout.plugins_dir.join(tool_key(&entry.name));
    build_lock(entry, &dest)
}

fn build_lock(entry: &PluginEntry, dest: &Path) -> anyhow::Result<ToolLock> {
    Ok(ToolLock {
        version: git_head_commit(dest)?,
        source: format!("plugin:{}", entry.name),
        installed_at: OffsetDateTime::now_utc(),
        bins: Vec::new(),
        completions: Vec::new(),
        asset: None,
        size: None,
        pkg: Some(dest.display().to_string()),
        manager: None,
        root: None,
        apt_package: None,
        eval_cacheable: None,
        eval_cached_output: None,
        eval_evidence: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn autosuggestions_entry() -> PluginEntry {
        PluginEntry {
            name: "zsh-users/zsh-autosuggestions".to_string(),
            host: crate::config::Host::Github,
            description: None,
            source: Some("zsh-autosuggestions.zsh".to_string()),
            run: None,
        }
    }

    #[test]
    fn normalize_git_url_ignores_dot_git_and_trailing_slash() {
        assert_eq!(
            normalize_git_url("https://codeberg.org/user/plug.git"),
            normalize_git_url("https://codeberg.org/user/plug/")
        );
        assert_ne!(
            normalize_git_url("https://github.com/user/plug.git"),
            normalize_git_url("https://codeberg.org/user/plug.git")
        );
    }

    #[test]
    #[ignore = "clones a real (tiny) GitHub repo; run with `cargo test -- --ignored`"]
    fn clones_then_updates_a_real_plugin() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).expect("mkdir home");
        let layout = Layout::new(&home, "~/.local");
        let entry = autosuggestions_entry();

        install(&entry, &layout).expect("clone should succeed");
        let dest = layout.plugins_dir.join("zsh-autosuggestions");
        assert!(dest.join("zsh-autosuggestions.zsh").exists());

        // Idempotent-guard: a second install() must refuse, not clobber.
        assert!(install(&entry, &layout).is_err());

        update(&entry, &layout).expect("pull should succeed on an existing clone");
    }
}
