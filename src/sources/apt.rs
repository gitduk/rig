//! `[[apt]]`: system packages via `apt-get`. `rig update` compares the
//! locked version against apt's local candidate and only reruns the install
//! (under sudo) when they differ. dpkg owns file placement system-wide, so there's no
//! `pkg/<tool>/<version>` tree here and no symlinks for rig to create; it
//! just records what dpkg reports.

use std::process::Command;

use anyhow::{Context, bail};
use time::OffsetDateTime;

use crate::config::{AptEntry, Common};
use crate::lock::ToolLock;
use crate::paths::Layout;

use crate::output::{progress, warning};

use super::{
    Phase, apply_env, collect_completions, resolve_declared_bins, run_child_in, run_setup, tool_key,
};

pub fn install(entry: &AptEntry, layout: &Layout, phase: Phase) -> anyhow::Result<ToolLock> {
    let tool = tool_key(&entry.name);

    progress!("{tool}: {} via sudo apt-get install", phase.verb());
    // Only on install: every `rig update` reruns apt-get, and repeating the
    // caveat on each one is noise rather than news.
    if matches!(phase, Phase::Install) {
        warning!(
            "{tool}: warning: apt packages land outside rig's pkg tree; \
             `rig remove` will run `apt-get remove` to undo"
        );
    }
    let mut command = Command::new("sudo");
    command.args(["apt-get", "install", "-y"]).arg(&entry.name);
    apply_env(&mut command, &entry.common.env)?;
    // sudo prompts on /dev/tty, so capturing apt's chatter on update keeps
    // the prompt visible; a fresh install still streams its progress.
    run_child_in(
        &mut command,
        &format!("`sudo apt-get install -y {}`", entry.name),
        crate::output::streaming() && matches!(phase, Phase::Install),
    )?;

    let version = dpkg_version(&entry.name)?;
    finalize_apt_install(
        tool,
        &entry.common,
        layout,
        phase,
        AptLockSpec {
            version,
            source: format!("apt:{}", entry.name),
            apt_package: entry.name.clone(),
            install_desc: &format!("installing {}", entry.name),
        },
    )
}

pub(super) struct AptLockSpec<'a> {
    pub version: String,
    pub source: String,
    pub apt_package: String,
    pub install_desc: &'a str,
}

/// Finishes an apt-backed install after `sudo apt-get install` succeeds:
/// creates a scratch dir for hooks/completions, runs `setup`, records
/// declared bins, completions, and eval cacheability, and builds `ToolLock`.
pub(super) fn finalize_apt_install(
    tool: &str,
    common: &Common,
    layout: &Layout,
    phase: Phase,
    spec: AptLockSpec<'_>,
) -> anyhow::Result<ToolLock> {
    // No unpack dir for apt-backed installs, so setup/completions hooks get a
    // rig-created scratch dir instead.
    let scratch = layout.pkg_dir(tool, &spec.version);
    std::fs::create_dir_all(&scratch)
        .with_context(|| format!("failed to create {}", scratch.display()))?;

    if let Some(setup) = &common.setup {
        run_setup(tool, setup, &scratch, phase, &common.env)
            .with_context(|| format!("setup hook failed for {tool}"))?;
    }

    let bins = resolve_apt_bins(
        common.bin.as_ref(),
        tool,
        &spec.apt_package,
        spec.install_desc,
    )?;
    let completions = collect_completions(
        tool,
        &scratch,
        &scratch,
        &scratch,
        &common.completions,
        &layout.completions_dir,
        &common.env,
    )?;

    let (eval_cacheable, eval_cached_output, eval_evidence) =
        super::resolve_eval_cache(tool, common.eval.as_ref());

    Ok(ToolLock {
        version: spec.version,
        source: spec.source,
        installed_at: OffsetDateTime::now_utc(),
        bins,
        completions: completions
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        asset: None,
        size: None,
        pkg: Some(scratch.display().to_string()),
        manager: None,
        root: None,
        apt_package: Some(spec.apt_package),
        eval_cacheable,
        eval_cached_output,
        eval_evidence,
    })
}

const APT_BIN_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/local/bin", "/usr/games"];

/// Resolves declared bins via PATH; when no explicit `bin` is set and the
/// default name isn't on PATH, inspects `dpkg-query -L <package>` to pick a
/// sole installed binary (e.g. `yaak` -> `/usr/bin/yaak-app-client`) or list
/// the candidates so the user knows what to put in `bin`.
fn resolve_apt_bins(
    bin: Option<&crate::config::BinSpec>,
    tool: &str,
    package: &str,
    install_desc: &str,
) -> anyhow::Result<Vec<String>> {
    match resolve_declared_bins(bin, tool, None, install_desc) {
        Ok(bins) => Ok(bins),
        Err(err) if bin.is_some() => Err(err),
        Err(err) => {
            let Ok(candidates) = query_installed_bins(package) else {
                return Err(err);
            };
            pick_apt_bin_fallback(tool, package, &candidates, err)
        }
    }
}

fn query_installed_bins(package: &str) -> anyhow::Result<Vec<String>> {
    use std::os::unix::fs::PermissionsExt;

    let output = Command::new("dpkg-query")
        .args(["-L", "--", package])
        .output()
        .with_context(|| format!("failed to run `dpkg-query -L {package}`"))?;
    if !output.status.success() {
        bail!("dpkg-query -L {package} failed");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let bins = find_apt_bin_candidates(&text)
        .into_iter()
        .filter(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .collect();
    Ok(bins)
}

fn find_apt_bin_candidates(dpkg_list: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in dpkg_list.lines().map(str::trim) {
        let Some(parent) = std::path::Path::new(line).parent().and_then(|p| p.to_str()) else {
            continue;
        };
        if APT_BIN_DIRS.contains(&parent) && !out.iter().any(|existing| existing == line) {
            out.push(line.to_string());
        }
    }
    out.sort();
    out
}

fn pick_apt_bin_fallback(
    tool: &str,
    package: &str,
    candidates: &[String],
    original_err: anyhow::Error,
) -> anyhow::Result<Vec<String>> {
    match candidates {
        [] => Err(original_err),
        [only] => {
            let name = std::path::Path::new(only)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(only);
            warning!(
                "{tool}: `{tool}` not found on PATH; using `{only}` from package `{package}` \
                 (set `bin = \"{name}\"` in {} to pin it)",
                crate::paths::CONFIG_PATH_HINT
            );
            Ok(vec![only.clone()])
        }
        many => {
            let list: String = many.iter().map(|p| format!("\n    - {p}")).collect();
            Err(original_err.context(format!(
                "package `{package}` installed multiple binaries:{list}\n\
                 fix: set `bin` for {tool} in {}",
                crate::paths::CONFIG_PATH_HINT
            )))
        }
    }
}

fn dpkg_version(package: &str) -> anyhow::Result<String> {
    let output = Command::new("dpkg-query")
        .args(["-W", "-f=${Version}", package])
        .output()
        .with_context(|| format!("failed to run `dpkg-query` for {package}"))?;
    if !output.status.success() {
        bail!(
            "dpkg-query couldn't find {package} after install: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The version `apt-get install` would land, from the local package index
/// (no sudo, no network). `None` when apt has no candidate or can't be read.
pub fn candidate_version(package: &str) -> Option<String> {
    let output = Command::new("apt-cache")
        .args(["policy", package])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_candidate(&String::from_utf8_lossy(&output.stdout))
}

fn parse_candidate(policy: &str) -> Option<String> {
    policy
        .lines()
        .find_map(|l| l.trim().strip_prefix("Candidate:"))
        .map(str::trim)
        .filter(|v| !v.is_empty() && *v != "(none)")
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_apt_bin_candidates_extracts_standard_bin_paths_only() {
        let list = "\
/usr\n\
/usr/bin\n\
/usr/bin/yaak-app-client\n\
/usr/share/applications/yaak.desktop\n\
/usr/local/bin/helper\n\
/usr/bin/yaak-app-client\n";
        assert_eq!(
            find_apt_bin_candidates(list),
            vec!["/usr/bin/yaak-app-client", "/usr/local/bin/helper"]
        );
    }

    #[test]
    fn pick_apt_bin_fallback_selects_sole_candidate_and_lists_multiple() {
        let sole = vec!["/usr/bin/yaak-app-client".to_string()];
        let picked = pick_apt_bin_fallback("yaak", "yaak", &sole, anyhow::anyhow!("missing"))
            .expect("sole candidate should be adopted");
        assert_eq!(picked, sole);

        let many = vec!["/usr/bin/a".to_string(), "/usr/bin/b".to_string()];
        let err = pick_apt_bin_fallback("yaak", "yaak", &many, anyhow::anyhow!("missing"))
            .expect_err("multiple candidates must require explicit bin");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("/usr/bin/a") && msg.contains("/usr/bin/b"),
            "{msg}"
        );

        let err = pick_apt_bin_fallback("yaak", "yaak", &[], anyhow::anyhow!("missing"))
            .expect_err("no candidates must keep original error");
        assert!(err.to_string().contains("missing"), "{err}");
    }

    #[test]
    fn parses_candidate_from_policy_output() {
        let policy = "git:\n  Installed: 1:2.53.0-1ubuntu1\n  Candidate: 1:2.53.0-1ubuntu2\n";
        assert_eq!(
            parse_candidate(policy).as_deref(),
            Some("1:2.53.0-1ubuntu2")
        );
    }

    #[test]
    fn no_candidate_when_apt_has_none() {
        assert_eq!(
            parse_candidate("foo:\n  Installed: (none)\n  Candidate: (none)\n"),
            None
        );
        assert_eq!(parse_candidate(""), None);
    }
}
