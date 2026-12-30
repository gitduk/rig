//! `rig remove` only deletes symlinks that still point into rig's own
//! `state_dir`. If the lockfile drifted (or a name got reused by something
//! else since), the file is left alone instead of guessed-at.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail};

use crate::lock::ToolLock;
use crate::paths::Layout;
use crate::sources::node::ResolvedManager;

pub fn remove(key: &str, tool: &ToolLock, layout: &Layout) -> anyhow::Result<()> {
    if let Some(manager) = &tool.manager {
        uninstall_node_package(tool, manager, layout)?;
    } else if tool.apt_package.is_some() || tool.source.starts_with("apt:") {
        uninstall_apt_package(key, tool)?;
    }
    for bin in &tool.bins {
        let path = Path::new(bin);
        if !remove_owned_symlink(path, layout)? && fs::symlink_metadata(path).is_ok() {
            crate::output::warning!(
                "{key}: warning: {} lives outside rig's pkg tree and was not removed",
                path.display()
            );
        }
    }
    for completion in &tool.completions {
        remove_owned_symlink(Path::new(completion), layout)?;
    }
    if let Some(pkg) = &tool.pkg {
        let pkg_path = Path::new(pkg);
        if pkg_path.starts_with(&layout.state_dir) && pkg_path.exists() {
            fs::remove_dir_all(pkg_path)
                .with_context(|| format!("failed to remove {}", pkg_path.display()))?;
        }
    }
    Ok(())
}

/// A node package's bins/root live outside `state_dir` (bun/npm own that
/// tree), so only the manager can remove them.
fn uninstall_node_package(tool: &ToolLock, manager: &str, layout: &Layout) -> anyhow::Result<()> {
    let name = tool
        .source
        .strip_prefix("node:")
        .with_context(|| format!("malformed node source in rig.lock: {}", tool.source))?;
    let manager = ResolvedManager::parse(manager)?;
    let (bin, verb) = match manager {
        ResolvedManager::Bun => ("bun", "remove"),
        ResolvedManager::Npm => ("npm", "uninstall"),
    };
    let mut command = Command::new(bin);
    command.args([verb, "-g", name]);
    if let ResolvedManager::Bun = manager {
        // install_via_bun pins $BUN_INSTALL to the rig prefix; remove must
        // pin it the same way, or bun operates on whatever the caller's
        // shell happens to have exported (wrong target, or none at all).
        let prefix = layout
            .prefix_bin_dir
            .parent()
            .context("prefix_bin_dir must have a parent")?;
        command.env("BUN_INSTALL", prefix);
    }
    let status = command
        .status()
        .with_context(|| format!("failed to run `{bin} {verb} -g {name}`"))?;
    if !status.success() {
        bail!("`{bin} {verb} -g {name}` failed ({status})");
    }
    Ok(())
}

/// An apt package's files are placed by dpkg outside `state_dir` (see
/// `sources::apt`'s doc comment), so only `apt-get remove` can undo it.
fn apt_package_name(tool: &ToolLock) -> anyhow::Result<&str> {
    tool.apt_package
        .as_deref()
        .or_else(|| tool.source.strip_prefix("apt:"))
        .with_context(|| format!("malformed apt source in rig.lock: {}", tool.source))
}

fn uninstall_apt_package(key: &str, tool: &ToolLock) -> anyhow::Result<()> {
    let name = apt_package_name(tool)?;
    eprintln!("{key}: removing via `sudo apt-get remove -y {name}`");
    let status = Command::new("sudo")
        .args(["apt-get", "remove", "-y", "--", name])
        .status()
        .with_context(|| format!("failed to run `sudo apt-get remove -y {name}`"))?;
    if !status.success() {
        bail!("apt-get remove -y {name} failed ({status})");
    }
    Ok(())
}

/// Returns `true` when `path` is a symlink whose target resolves inside `state_dir`.
pub(crate) fn is_owned_symlink(path: &Path, layout: &Layout) -> bool {
    if !path.is_symlink() {
        return false;
    }
    let Ok(target) = fs::read_link(path) else {
        return false;
    };
    let resolved = if target.is_absolute() {
        target
    } else {
        path.parent().unwrap_or(Path::new("/")).join(target)
    };
    resolved.starts_with(&layout.state_dir)
}

/// Returns `true` when the symlink pointed into `state_dir` and was removed.
pub(crate) fn remove_owned_symlink(path: &Path, layout: &Layout) -> anyhow::Result<bool> {
    if !is_owned_symlink(path, layout) {
        return Ok(false);
    }

    fs::remove_file(path).with_context(|| format!("failed to remove {}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use time::OffsetDateTime;

    fn tool_lock(bins: Vec<String>, pkg: Option<String>) -> ToolLock {
        ToolLock {
            version: "1.0.0".to_string(),
            source: "github:test/test".to_string(),
            installed_at: OffsetDateTime::UNIX_EPOCH,
            bins,
            completions: Vec::new(),
            asset: None,
            size: None,
            pkg,
            manager: None,
            root: None,
            apt_package: None,
            eval_cacheable: None,
            eval_cached_output: None,
            eval_evidence: Vec::new(),
        }
    }

    #[test]
    fn apt_package_name_prefers_recorded_field_over_source_prefix() {
        let mut tool = tool_lock(Vec::new(), None);
        tool.source = "github:t8y2/dbx".to_string();
        tool.apt_package = Some("dbx".to_string());
        assert_eq!(apt_package_name(&tool).expect("apt package"), "dbx");
    }

    #[test]
    fn uninstall_apt_package_rejects_a_malformed_source() {
        let mut tool = tool_lock(Vec::new(), None);
        tool.source = "cargo:ripgrep".to_string();
        let err = uninstall_apt_package("ripgrep", &tool).expect_err("source has no apt: prefix");
        assert!(err.to_string().contains("cargo:ripgrep"));
    }

    #[test]
    fn uninstall_node_package_rejects_a_malformed_source() {
        let mut tool = tool_lock(Vec::new(), None);
        tool.source = "cargo:ripgrep".to_string();
        let layout = Layout::new(Path::new("/home/kaige"), "~/.local");
        let err =
            uninstall_node_package(&tool, "bun", &layout).expect_err("source has no node: prefix");
        assert!(err.to_string().contains("cargo:ripgrep"));
    }

    #[test]
    fn uninstall_node_package_rejects_an_unknown_manager() {
        let mut tool = tool_lock(Vec::new(), None);
        tool.source = "node:cowsay".to_string();
        let layout = Layout::new(Path::new("/home/kaige"), "~/.local");
        let err =
            uninstall_node_package(&tool, "yarn", &layout).expect_err("yarn isn't a known manager");
        assert!(err.to_string().contains("yarn"));
    }

    #[test]
    fn bun_uninstall_pins_bun_install_to_the_rig_prefix() {
        // install_via_bun sets $BUN_INSTALL explicitly; the remove path
        // must too, or bun operates on whatever the caller's shell exports.
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).expect("mkdir home");
        let layout = Layout::new(&home, "~/.local");

        // A fake `bun` that records $BUN_INSTALL instead of touching a registry.
        let bin_dir = tmp.path().join("fakebin");
        fs::create_dir_all(&bin_dir).expect("mkdir fakebin");
        let captured = tmp.path().join("bun_install_value");
        let script = format!(
            "#!/bin/sh\necho \"$BUN_INSTALL\" > \"{}\"\n",
            captured.display()
        );
        let fake_bun = bin_dir.join("bun");
        fs::write(&fake_bun, script).expect("write fake bun");
        let mut perms = fs::metadata(&fake_bun)
            .expect("stat fake bun")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_bun, perms).expect("chmod +x fake bun");

        let old_path = std::env::var_os("PATH");
        // SAFETY: restored before this test returns; no other test spawns
        // a binary named `bun`, so a leak on panic can't cross-contaminate.
        unsafe {
            std::env::set_var(
                "PATH",
                format!(
                    "{}:{}",
                    bin_dir.display(),
                    old_path.as_deref().unwrap_or_default().to_string_lossy()
                ),
            );
        }

        let mut tool = tool_lock(Vec::new(), None);
        tool.source = "node:cowsay".to_string();
        let result = uninstall_node_package(&tool, "bun", &layout);
        match old_path {
            Some(p) => unsafe { std::env::set_var("PATH", p) },
            None => unsafe { std::env::remove_var("PATH") },
        }

        result.expect("fake bun should exit 0");
        let observed =
            fs::read_to_string(&captured).expect("fake bun should have written the value");
        assert_eq!(
            observed.trim(),
            layout
                .prefix_bin_dir
                .parent()
                .expect("prefix_bin_dir has a parent")
                .display()
                .to_string()
        );
    }

    #[test]
    fn removes_symlink_pointing_into_state_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).expect("mkdir home");
        let layout = Layout::new(&home, "~/.local");

        let pkg_dir = layout.pkg_dir("delta", "0.18.2");
        fs::create_dir_all(&pkg_dir).expect("mkdir pkg dir");
        let real_bin = pkg_dir.join("delta");
        fs::write(&real_bin, b"binary").expect("write fake binary");

        fs::create_dir_all(&layout.prefix_bin_dir).expect("mkdir prefix bin dir");
        let bin_link = layout.prefix_bin_dir.join("delta");
        symlink(&real_bin, &bin_link).expect("create symlink");

        let tool = tool_lock(
            vec![bin_link.display().to_string()],
            Some(pkg_dir.display().to_string()),
        );
        remove("delta", &tool, &layout).expect("remove should succeed");

        assert!(!bin_link.exists());
        assert!(!bin_link.is_symlink());
        assert!(!pkg_dir.exists());
    }

    #[test]
    fn leaves_a_symlink_that_points_outside_state_dir_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).expect("mkdir home");
        let layout = Layout::new(&home, "~/.local");

        // Simulates lockfile drift: this bin now points somewhere rig
        // doesn't own (e.g. reinstalled by a different manager).
        let outside = tmp.path().join("not-rigs.bin");
        fs::write(&outside, b"binary").expect("write fake binary");
        fs::create_dir_all(&layout.prefix_bin_dir).expect("mkdir prefix bin dir");
        let bin_link = layout.prefix_bin_dir.join("delta");
        symlink(&outside, &bin_link).expect("create symlink");

        let tool = tool_lock(vec![bin_link.display().to_string()], None);
        remove("delta", &tool, &layout).expect("remove should succeed");

        assert!(
            bin_link.is_symlink(),
            "untracked-target symlink must survive"
        );
    }
}
