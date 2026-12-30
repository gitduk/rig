//! `[[repo]]` install flow — GitHub/Codeberg release binaries.

use std::fs;
use std::io::IsTerminal;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, anyhow, bail};
use time::OffsetDateTime;

use crate::config::{self, BpickSpec, RepoEntry};
use crate::lock::{Lock, ToolLock};
use crate::output::{progress, warning};
use crate::paths::Layout;
use crate::version::github::{self, Asset};

use super::{
    AssetPick, Phase, apply_env, bpick_selects, collect_artifacts, download, extract,
    finalize_partial, run_setup, select_asset, tool_key,
};

/// Resolves the release `install` takes, with the context every caller wants.
pub fn resolve(entry: &RepoEntry) -> anyhow::Result<github::Release> {
    github::latest_release(&entry.name, entry.host)
        .with_context(|| format!("failed to resolve latest release for {}", entry.name))
}

/// Installs the release the caller resolved; regenerating init.zsh is the
/// caller's job. Returns the new lock entry — the caller inserts it and saves
/// `rig.lock`.
pub fn install(
    entry: &RepoEntry,
    layout: &Layout,
    lock: &Lock,
    phase: Phase,
    release: &github::Release,
) -> anyhow::Result<ToolLock> {
    let tool = tool_key(&entry.name);
    progress!(
        "{tool}: {} via {} release ({})",
        phase.describe_doing(&release.tag),
        entry.host.prefix(),
        entry.name
    );

    let asset = match select_asset(&release.assets, entry.bpick.as_ref()) {
        AssetPick::Found(asset) => asset,
        AssetPick::NoMatch {
            bpick_configured,
            relevant,
            all,
        } => {
            let headline = if bpick_configured {
                "no release asset matches bpick"
            } else {
                "no release asset auto-matches your platform — bpick not set"
            };
            let body = no_match_body(
                entry,
                layout,
                &release.tag,
                bpick_configured,
                &relevant,
                all,
            );
            return Err(anyhow!(body).context(headline));
        }
        AssetPick::Ambiguous(matches) => {
            let _prompt_guard = super::exec::lock_prompt();
            let _counter_guard = crate::output::pause_counter();
            let asset =
                super::asset::pick_ambiguous_unlocked(tool, &matches, entry.bpick.is_some())?;
            suggest_narrowed_bpick(tool, &release.assets, asset, entry, layout, &release.tag);
            asset
        }
    };

    let install_deb = is_deb_asset(&asset.name, entry.extract);

    progress!("{tool}: asset {}", asset.name);
    let cache_dir = layout.cache_dir.join(tool);
    let cache_path = cache_dir.join(&asset.name);
    if let Err(e) = download(
        tool,
        &asset.url,
        &cache_path,
        Some(asset.size),
        asset.digest.as_deref(),
    ) {
        fs::remove_file(&cache_path).ok();
        fs::remove_dir(&cache_dir).ok();
        return Err(e).with_context(|| format!("failed to download {}", asset.name));
    }

    if install_deb {
        let result = install_via_apt(entry, asset, &cache_path, layout, lock, phase, release);
        fs::remove_file(&cache_path).ok();
        fs::remove_dir(&cache_dir).ok();
        return result;
    }

    let tool_dir = layout.tool_pkg_dir(tool);
    let final_dir = layout.pkg_dir(tool, &release.tag);
    let partial_dir = tool_dir.join(format!("{}.partial", release.tag));
    let extracted = extract(&cache_path, &partial_dir, entry.extract);
    // `download` never reuses a cached archive, so it's dead weight now.
    fs::remove_file(&cache_path).ok();
    fs::remove_dir(&cache_dir).ok();
    extracted.with_context(|| format!("failed to extract {}", asset.name))?;

    if let Some(setup) = &entry.common.setup {
        run_setup(tool, setup, &partial_dir, phase, &entry.common.env)
            .with_context(|| format!("setup hook failed for {tool}"))?;
    }

    // Only for rig's own entry (by binary identity, not by repo owner, so
    // forks still match) — a broken release must never go live unverified.
    if tool == env!("CARGO_PKG_NAME") {
        super::smoke_test_version(&partial_dir, entry.common.bin.as_ref(), tool)
            .with_context(|| "new build failed its smoke test — keeping the current rig live")?;

        adopt_bootstrap_binary(&layout.prefix_bin_dir.join(tool))?;
    }

    // Collect (and thus conflict-check) *before* the atomic rename — a
    // failure here must never have already destroyed the old version.
    let artifacts = collect_artifacts(
        &partial_dir,
        &final_dir,
        &entry.common,
        tool,
        &layout.prefix_bin_dir,
        &layout.completions_dir,
        lock,
    )?;
    finalize_partial(&partial_dir, &final_dir)?;

    // Only after finalize: the eval command may resolve through the symlink
    // collect_bins just created, which points at final_dir, not partial_dir.
    let (eval_cacheable, eval_cached_output, eval_evidence) =
        super::resolve_eval_cache(tool, entry.common.eval.as_ref());

    Ok(ToolLock {
        version: release.tag.clone(),
        source: format!("{}:{}", entry.host.prefix(), entry.name),
        installed_at: OffsetDateTime::now_utc(),
        bins: artifacts
            .bins
            .iter()
            .map(|(_, target)| target.display().to_string())
            .collect(),
        completions: artifacts
            .completions
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        asset: Some(asset.name.clone()),
        size: Some(asset.size),
        pkg: Some(final_dir.display().to_string()),
        manager: None,
        root: None,
        apt_package: None,
        eval_cacheable,
        eval_cached_output,
        eval_evidence,
    })
}

/// `.deb` release assets install via `apt` automatically unless `extract = false`.
fn is_deb_asset(asset_name: &str, extract_flag: Option<bool>) -> bool {
    extract_flag != Some(false) && asset_name.to_ascii_lowercase().ends_with(".deb")
}

/// Installs a downloaded `.deb` release asset via `sudo apt-get install -y`
/// so dpkg resolves `Depends`, runs maintainer scripts, and registers desktop
/// integration. Records `apt_package` so `rig remove` calls `apt-get remove`.
fn install_via_apt(
    entry: &RepoEntry,
    asset: &Asset,
    cache_path: &Path,
    layout: &Layout,
    lock: &Lock,
    phase: Phase,
    release: &github::Release,
) -> anyhow::Result<ToolLock> {
    let tool = tool_key(&entry.name);
    if matches!(phase, Phase::Install) {
        warning!(
            "{tool}: warning: installing .deb via `sudo apt-get install` — \
             `rig remove` will run `apt-get remove` to undo"
        );
    }
    let package = read_deb_package(cache_path)
        .with_context(|| format!("failed to read package name from {}", asset.name))?;
    // Serialize `sudo apt-get` calls across parallel workers (prevents dpkg
    // lock collisions and keeps sudo prompts from interleaving with counter redraws).
    {
        let _prompt_guard = super::exec::lock_prompt();
        let _counter_guard = crate::output::pause_counter();
        let mut command = Command::new("sudo");
        command.args(["apt-get", "install", "-y"]).arg(cache_path);
        apply_env(&mut command, &entry.common.env)?;
        super::exec::run_child_in(
            &mut command,
            &format!("`sudo apt-get install -y {}`", asset.name),
            true,
        )?;
    }

    // When switching from extracted mode to apt, temporarily move old
    // rig-owned symlinks aside so they don't shadow the system package during
    // `resolve_apt_bins`; delete them only after `finalize_apt_install`
    // succeeds, and restore them on failure.
    let mut stashed: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();
    if let Some(prev) = lock.tool.get(tool)
        && prev.apt_package.is_none()
    {
        for raw in prev.bins.iter().chain(&prev.completions) {
            let path = Path::new(raw);
            if crate::remove::is_owned_symlink(path, layout) {
                let mut backup_name = path.file_name().unwrap_or_default().to_os_string();
                backup_name.push(format!(".rig-bak-{}", std::process::id()));
                let backup = path.with_file_name(backup_name);
                if fs::rename(path, &backup).is_ok() {
                    stashed.push((path.to_path_buf(), backup));
                }
            }
        }
    }

    let result = super::apt::finalize_apt_install(
        tool,
        &entry.common,
        layout,
        phase,
        super::apt::AptLockSpec {
            version: release.tag.clone(),
            source: format!("{}:{}", entry.host.prefix(), entry.name),
            apt_package: package.clone(),
            install_desc: &format!("installing {} via apt", asset.name),
        },
    );
    let mut tool_lock = match result {
        Ok(lock) => {
            for (_, backup) in stashed {
                fs::remove_file(backup).ok();
            }
            lock
        }
        Err(err) => {
            for (orig, backup) in stashed {
                fs::rename(backup, orig).ok();
            }
            return Err(err).with_context(|| {
                format!(
                    "package `{package}` was already installed via apt — remove it manually \
                     or rerun after fixing the error above"
                )
            });
        }
    };
    tool_lock.asset = Some(asset.name.clone());
    tool_lock.size = Some(asset.size);
    Ok(tool_lock)
}

fn is_valid_deb_package_name(name: &str) -> bool {
    let (pkg, arch) = match name.split_once(':') {
        Some((p, a)) => (p, Some(a)),
        None => (name, None),
    };
    let pkg_ok = pkg.len() >= 2
        && (pkg.as_bytes()[0].is_ascii_lowercase() || pkg.as_bytes()[0].is_ascii_digit())
        && pkg.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.')
        });
    let arch_ok = arch.is_none_or(|a| {
        !a.is_empty()
            && a.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    pkg_ok && arch_ok
}

fn read_deb_package(archive: &Path) -> anyhow::Result<String> {
    let output = Command::new("dpkg-deb")
        .arg("-f")
        .arg(archive)
        .arg("Package")
        .output()
        .with_context(|| format!("failed to run `dpkg-deb -f {} Package`", archive.display()))?;
    if !output.status.success() {
        bail!(
            "`dpkg-deb -f {} Package` failed ({}): {}",
            archive.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let package = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if package.is_empty() {
        bail!("{} declares no Package field", archive.display());
    }
    if !is_valid_deb_package_name(&package) {
        bail!(
            "{} declares invalid Debian package name `{package}`",
            archive.display()
        );
    }
    Ok(package)
}

/// Adopt a raw binary left by the bootstrap snippet; a real symlink here
/// means rig already owns it — leave that to `check_conflict`.
fn adopt_bootstrap_binary(live: &Path) -> anyhow::Result<()> {
    if live.exists() && !live.is_symlink() {
        fs::remove_file(live)
            .with_context(|| format!("failed to remove the pre-managed {}", live.display()))?;
    }
    Ok(())
}

/// Builds the config-diff body for a failed asset pick — the one place
/// with both the release version and config path needed to suggest a fix.
fn no_match_body(
    entry: &RepoEntry,
    layout: &Layout,
    version: &str,
    bpick_configured: bool,
    relevant: &[&Asset],
    all: &[Asset],
) -> String {
    if let Some(value) = suggest_bpick(relevant, version, entry.extract)
        && let Some(diff) = config::render_bpick_diff(
            &layout.config_path,
            &entry.name,
            Some(&BpickSpec::Single(value)),
        )
    {
        return format!("{}\n{diff}", layout.config_path.display());
    }

    let candidates: Vec<&Asset> = if relevant.is_empty() {
        all.iter().collect()
    } else {
        relevant.to_vec()
    };
    let list: String = candidates
        .iter()
        .map(|a| format!("\n    - {}", a.name))
        .collect();
    let suffix = if bpick_configured {
        ""
    } else {
        " — set `bpick` explicitly"
    };
    format!("no asset matches your platform{suffix}\navailable assets:{list}")
}

/// Shows the `bpick` that would make this pick automatic next release;
/// says so instead when even a glob plus exclusions cannot express it.
fn suggest_narrowed_bpick(
    tool: &str,
    assets: &[Asset],
    asset: &Asset,
    entry: &RepoEntry,
    layout: &Layout,
    tag: &str,
) {
    let Some(suggested) = suggest_narrowing(assets, asset, tag, entry.extract) else {
        warning!(
            "{tool}: no `bpick` can single out {} in this release — you'll be asked again next release",
            asset.name
        );
        return;
    };

    let current = entry
        .bpick
        .as_ref()
        .map(config::BpickSpec::patterns)
        .unwrap_or_default();
    if current == suggested.patterns() {
        return;
    }
    if let Some(diff) =
        config::render_bpick_diff(&layout.config_path, &entry.name, Some(&suggested))
    {
        warning!(
            "{tool}: picked {} — set `bpick` to skip this prompt next time\n{diff}",
            asset.name
        );
        offer_write_bpick(tool, &entry.name, &layout.config_path, &suggested);
    }
}

/// Offers to persist the suggested `bpick` into `~/.rig.toml` after an
/// interactive asset choice so the user doesn't have to copy the diff by hand.
/// Caller holds `exec::lock_prompt()` across the diff print and this prompt.
fn offer_write_bpick(tool: &str, name: &str, config_path: &Path, suggested: &BpickSpec) {
    if !std::io::stdin().is_terminal() {
        return;
    }
    let Ok(line) = crate::output::prompt(&format!(
        "{tool}: write this `bpick` to {}? [y/N] ",
        config_path.display()
    )) else {
        return;
    };
    if !super::artifacts::answer_is_yes(&line) {
        return;
    }
    match config::write_bpick(config_path, name, suggested) {
        Ok(true) => warning!("{tool}: updated `bpick` in {}", config_path.display()),
        Ok(false) => warning!(
            "{tool}: could not update {} automatically — apply the diff above manually",
            config_path.display()
        ),
        Err(e) => warning!("{tool}: failed to update {}: {e}", config_path.display()),
    }
}

/// Settles `asset` next release: the plain glob when it already singles the
/// asset out, else that glob plus one `!` exclusion per sibling it catches.
fn suggest_narrowing(
    assets: &[Asset],
    asset: &Asset,
    tag: &str,
    extract_flag: Option<bool>,
) -> Option<BpickSpec> {
    let glob = suggest_bpick(std::slice::from_ref(&asset), tag, extract_flag)?;
    let plain = BpickSpec::Single(glob.clone());
    if narrows_to(&plain, assets, asset) {
        return Some(plain);
    }

    let (require, forbid) = plain.filters();
    let mut patterns = vec![glob];
    for sibling in assets
        .iter()
        .filter(|a| a.name != asset.name && bpick_selects(&require, &forbid, &a.name))
    {
        patterns.push(format!("!{}", exclusion_for(asset, sibling)?));
    }
    let narrowed = BpickSpec::Multiple(patterns);
    narrows_to(&narrowed, assets, asset).then_some(narrowed)
}

/// A glob that matches `sibling` and not `asset`: the sibling's first word
/// absent from `asset`'s name, which survives future versions.
fn exclusion_for(asset: &Asset, sibling: &Asset) -> Option<String> {
    sibling
        .name
        .split(|c: char| !c.is_alphanumeric())
        .find(|word| word.len() > 2 && !asset.name.contains(word))
        .map(|word| format!("*{word}*"))
}

/// True when `spec` selects `asset` and nothing else in the release.
fn narrows_to(spec: &BpickSpec, assets: &[Asset], asset: &Asset) -> bool {
    let (require, forbid) = spec.filters();
    let mut matched = assets
        .iter()
        .filter(|a| bpick_selects(&require, &forbid, &a.name));
    matches!((matched.next(), matched.next()), (Some(only), None) if only.name == asset.name)
}

/// `foo-15.2.0-linux.tar.gz` -> `foo-*-linux.tar.gz`, so the fix survives
/// future releases instead of pinning this exact version.
fn suggest_bpick(relevant: &[&Asset], version: &str, extract_flag: Option<bool>) -> Option<String> {
    // Tags are often `v`-prefixed while asset names carry the bare version.
    let version = version.strip_prefix('v').unwrap_or(version);
    let extractable = |name: &str| {
        if extract_flag == Some(false) {
            return true;
        }
        let lower = name.to_ascii_lowercase();
        lower.ends_with(".tar.gz")
            || lower.ends_with(".tgz")
            || lower.ends_with(".zip")
            || lower.ends_with(".deb")
            || lower.ends_with(".appimage")
    };
    let candidate = relevant.iter().find(|a| extractable(&a.name))?;
    candidate
        .name
        .contains(version)
        .then(|| candidate.name.replacen(version, "*", 1))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::config::{BpickSpec, Common, Host};

    #[test]
    fn tool_key_takes_the_last_path_segment() {
        assert_eq!(tool_key("dandavison/delta"), "delta");
        assert_eq!(tool_key("delta"), "delta");
    }

    #[test]
    fn adopt_bootstrap_binary_removes_a_plain_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let live = tmp.path().join("rig");
        fs::write(&live, b"bootstrap binary").expect("write fake bootstrap binary");

        adopt_bootstrap_binary(&live).expect("plain file should be adopted");

        assert!(!live.exists());
    }

    #[test]
    fn adopt_bootstrap_binary_leaves_an_existing_symlink_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("real-rig");
        fs::write(&target, b"managed binary").expect("write managed binary");
        let live = tmp.path().join("rig");
        std::os::unix::fs::symlink(&target, &live).expect("symlink managed binary");

        adopt_bootstrap_binary(&live).expect("an existing symlink must be a no-op");

        assert!(live.is_symlink());
    }

    #[test]
    fn adopt_bootstrap_binary_is_a_noop_when_nothing_is_there() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let live = tmp.path().join("rig");

        adopt_bootstrap_binary(&live).expect("a missing path must be a no-op");
    }

    fn delta_entry() -> RepoEntry {
        RepoEntry {
            name: "dandavison/delta".to_string(),
            host: Host::Github,
            bpick: Some(BpickSpec::Single(
                "*-x86_64-unknown-linux-gnu.tar.gz".to_string(),
            )),
            extract: None,
            common: Common {
                ..config::test_common()
            },
        }
    }

    fn test_asset(name: &str) -> Asset {
        Asset {
            name: name.to_string(),
            url: String::new(),
            size: 0,
            digest: None,
        }
    }

    #[test]
    fn suggest_bpick_strips_a_v_prefixed_tag() {
        let assets = [test_asset("DBX_0.6.68_amd64.deb")];
        let refs: Vec<&Asset> = assets.iter().collect();

        assert_eq!(
            suggest_bpick(&refs, "v0.6.68", None).as_deref(),
            Some("DBX_*_amd64.deb")
        );
        assert_eq!(suggest_bpick(&refs, "v0.6.69", None), None);
    }

    #[test]
    fn suggest_bpick_supports_appimage_and_raw_binaries() {
        let appimage = [test_asset("Obsidian-1.15.1.AppImage")];
        let appimage_refs: Vec<&Asset> = appimage.iter().collect();
        assert_eq!(
            suggest_bpick(&appimage_refs, "v1.15.1", None).as_deref(),
            Some("Obsidian-*.AppImage")
        );

        let raw = [test_asset("mytool-1.2.3-linux-amd64")];
        let raw_refs: Vec<&Asset> = raw.iter().collect();
        assert_eq!(suggest_bpick(&raw_refs, "1.2.3", None), None);
        assert_eq!(
            suggest_bpick(&raw_refs, "1.2.3", Some(false)).as_deref(),
            Some("mytool-*-linux-amd64")
        );
    }

    #[test]
    fn no_match_body_suggests_a_pattern_for_a_v_prefixed_tag() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let layout = Layout::new(tmp.path(), "~/.local");
        fs::write(&layout.config_path, "[[repo]]\nname = \"t8y2/dbx\"\n").expect("write config");
        let entry = RepoEntry {
            name: "t8y2/dbx".to_string(),
            host: Host::Github,
            bpick: None,
            extract: None,
            common: Common {
                ..config::test_common()
            },
        };
        let assets = [test_asset("DBX_0.6.68_amd64.deb")];
        let relevant: Vec<&Asset> = assets.iter().collect();

        let body = no_match_body(&entry, &layout, "v0.6.68", false, &relevant, &assets);

        assert!(
            body.contains("+ bpick = \"DBX_*_amd64.deb\""),
            "unexpected body:\n{body}"
        );
    }

    #[test]
    fn narrows_to_rejects_a_pattern_that_still_matches_a_sibling() {
        let assets = [
            test_asset("DBX_0.6.68_amd64.deb"),
            test_asset("DBX_0.6.68-beta.20261107.4_amd64.deb"),
        ];
        let stable = &assets[0];

        assert!(!narrows_to(
            &BpickSpec::Single("DBX_*_amd64.deb".to_string()),
            &assets,
            stable
        ));
        assert!(narrows_to(
            &BpickSpec::Single("DBX_0.6.68_amd64.deb".to_string()),
            &assets,
            stable
        ));
        assert!(narrows_to(
            &BpickSpec::list(&["DBX_*_amd64.deb", "!*beta*"]),
            &assets,
            stable
        ));
    }

    #[test]
    fn suggest_narrowing_excludes_a_sibling_a_plain_glob_catches() {
        let assets = [
            test_asset("DBX_0.6.68_amd64.deb"),
            test_asset("DBX_0.6.68-beta.20261107.4_amd64.deb"),
        ];

        let suggested = suggest_narrowing(&assets, &assets[0], "v0.6.68", None)
            .expect("a glob plus an exclusion settles it");
        assert_eq!(suggested.patterns(), ["DBX_*_amd64.deb", "!*beta*"]);
    }

    #[test]
    fn suggest_narrowing_gives_up_when_a_sibling_shares_every_word() {
        let assets = [test_asset("tool-1.0.zip"), test_asset("tool-2.0.zip")];

        assert!(suggest_narrowing(&assets, &assets[0], "v1.0", None).is_none());
    }

    #[test]
    fn is_deb_asset_detects_deb_unless_extract_is_false() {
        assert!(is_deb_asset("DBX_0.6.68_amd64.deb", None));
        assert!(is_deb_asset("DBX_0.6.68_amd64.DEB", Some(true)));
        assert!(!is_deb_asset("DBX_0.6.68_amd64.deb", Some(false)));
        assert!(!is_deb_asset("delta-0.18.2.tar.gz", None));
    }

    #[test]
    fn is_valid_deb_package_name_enforces_debian_policy() {
        assert!(is_valid_deb_package_name("dbx"));
        assert!(is_valid_deb_package_name("git-delta+1.0"));
        assert!(is_valid_deb_package_name("foo:amd64"));
        assert!(!is_valid_deb_package_name(""));
        assert!(!is_valid_deb_package_name("a"));
        assert!(!is_valid_deb_package_name("-rf"));
        assert!(!is_valid_deb_package_name("BadName"));
        assert!(!is_valid_deb_package_name("foo:AMD64"));
        assert!(!is_valid_deb_package_name("foo;id"));
    }

    #[test]
    #[ignore = "hits the real GitHub API and downloads a real release; run with `cargo test -- --ignored`"]
    fn installs_delta_into_a_scratch_layout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).expect("mkdir home");
        let layout = Layout::new(&home, "~/.local");
        let entry = delta_entry();

        let release = resolve(&entry).expect("resolve delta release");
        let lock = Lock::default();
        let tool_lock = install(&entry, &layout, &lock, Phase::Install, &release)
            .expect("delta should install cleanly");

        assert_eq!(tool_lock.bins.len(), 1);
        let bin_path = PathBuf::from(&tool_lock.bins[0]);
        assert!(bin_path.is_symlink());
        assert!(bin_path.exists(), "symlink should resolve to a real file");

        // Reinstalling the same tool must not trip the untracked-conflict check.
        let mut lock2 = Lock::default();
        lock2.tool.insert("delta".to_string(), tool_lock);
        install(&entry, &layout, &lock2, Phase::Install, &release)
            .expect("reinstall over our own tracked bins should succeed");
    }
}
