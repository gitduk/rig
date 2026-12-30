//! Binary and completion discovery, conflict checks, and symlinking.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use super::asset::{format_candidates, glob_match};
use super::exec::{lock_prompt, resolve_on_path, run_shell, run_version_smoke};
use crate::config::{BinSpec, Common, CompletionsSpec};
use crate::lock::Lock;
use crate::output::warning;
use crate::paths::CONFIG_PATH_HINT;

/// Resolves every declared command name via PATH — `[[apt]]`/`[[curl]]`'s
/// equivalent of `collect_bins` for source types rig doesn't symlink into.
/// `preferred_dir` (checked before PATH) is `[[curl]]`'s pinned install dir;
/// `[[apt]]` passes `None` since dpkg places files itself.
pub fn resolve_declared_bins(
    bin: Option<&BinSpec>,
    tool: &str,
    preferred_dir: Option<&Path>,
    context: &str,
) -> anyhow::Result<Vec<String>> {
    BinSpec::declared_names(bin, tool)
        .iter()
        .map(|name| resolve_bin_name(tool, name, preferred_dir, context))
        .collect()
}

fn resolve_bin_name(
    tool: &str,
    name: &str,
    preferred_dir: Option<&Path>,
    context: &str,
) -> anyhow::Result<String> {
    if let Some(dir) = preferred_dir {
        let managed = dir.join(name);
        if managed.exists() {
            return Ok(managed.display().to_string());
        }
        warning!(
            "{tool}: warning: {name} landed outside {} after {context} — \
             recording its ambient PATH location instead",
            dir.display()
        );
    }
    resolve_on_path(name).with_context(|| format!("{name} not found on PATH after {context}"))
}

fn walk_files(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in
            fs::read_dir(&dir).with_context(|| format!("failed to read {}", dir.display()))?
        {
            let entry =
                entry.with_context(|| format!("failed to read entry in {}", dir.display()))?;
            let path = entry.path();
            // Don't follow symlinks: a directory symlink cycle would loop forever.
            let is_dir = entry
                .file_type()
                .with_context(|| format!("failed to stat {}", path.display()))?
                .is_dir();
            if is_dir {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    Ok(out)
}

fn list_files<'a>(
    files: impl IntoIterator<Item = &'a Path>,
    label: impl Fn(&'a Path) -> Option<Cow<'a, str>>,
) -> String {
    let items: Vec<Cow<'a, str>> = files.into_iter().filter_map(label).collect();
    format_candidates(items.iter().map(Cow::as_ref))
}

fn find_by_name(files: &[PathBuf], name: &str) -> anyhow::Result<PathBuf> {
    let matches: Vec<&PathBuf> = files
        .iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))
        .collect();
    match matches.as_slice() {
        [only] => Ok((*only).clone()),
        [] => {
            let list = list_files(files.iter().map(PathBuf::as_path), |p| {
                p.file_name().map(|n| n.to_string_lossy())
            });
            bail!(
                "no file named {name} found in the unpacked archive\nfiles present:{list}\n\
                 fix: set `bin` for this tool in {CONFIG_PATH_HINT}"
            )
        }
        many => {
            let list = list_files(many.iter().copied().map(PathBuf::as_path), |p| {
                Some(p.to_string_lossy())
            });
            bail!(
                "multiple files named {name} found in the unpacked archive:{list}\n\
                 fix: narrow `bin` for this tool in {CONFIG_PATH_HINT}"
            )
        }
    }
}

/// Matches `pattern` against the path relative to `root`, not the basename —
/// a mapped `bin` key like `"target/release/wallust"` has directory components.
fn find_by_glob(root: &Path, files: &[PathBuf], pattern: &str) -> anyhow::Result<PathBuf> {
    let matches: Vec<&PathBuf> = files
        .iter()
        .filter(|p| {
            p.strip_prefix(root)
                .ok()
                .is_some_and(|rel| glob_match(pattern, &rel.to_string_lossy()))
        })
        .collect();
    match matches.as_slice() {
        [only] => Ok((*only).clone()),
        [] => {
            let list = list_files(files.iter().map(PathBuf::as_path), |p| {
                p.strip_prefix(root).ok().map(|rel| rel.to_string_lossy())
            });
            bail!(
                "no file matches `{pattern}` in the unpacked archive\nfiles present:{list}\n\
                 fix: edit `bin` for this tool in {CONFIG_PATH_HINT}"
            )
        }
        many => {
            let list = list_files(many.iter().copied().map(PathBuf::as_path), |p| {
                p.strip_prefix(root).ok().map(|rel| rel.to_string_lossy())
            });
            bail!(
                "`{pattern}` matches multiple files in the unpacked archive:{list}\n\
                 fix: narrow `bin` for this tool in {CONFIG_PATH_HINT}"
            )
        }
    }
}

/// Rewrites a path under `from` to where it will live under `to` — lets
/// collection target the post-rename location (see `collect_bins`).
fn rebase(path: &Path, from: &Path, to: &Path) -> PathBuf {
    match path.strip_prefix(from) {
        Ok(rel) => to.join(rel),
        Err(_) => path.to_path_buf(),
    }
}

/// Runs `<bin> --version` against a freshly extracted, not-yet-live build.
/// `repo::install` calls this only for rig's own entry, before the symlink swap.
pub fn smoke_test_version(
    search_dir: &Path,
    bin_spec: Option<&BinSpec>,
    default_name: &str,
) -> anyhow::Result<()> {
    let (name, path) = resolve_bin_sources(search_dir, bin_spec, default_name)?
        .into_iter()
        .next()
        .context("no bin resolved to smoke-test")?;
    run_version_smoke(&path, &name)
}

/// `collect_bins`'s resolution step, exposed so callers can find where the
/// bin landed without duplicating the `BinSpec` match.
fn resolve_bin_sources(
    search_dir: &Path,
    bin_spec: Option<&BinSpec>,
    default_name: &str,
) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let files = walk_files(search_dir)?;
    resolve_bin_sources_in(search_dir, &files, bin_spec, default_name)
}

fn resolve_bin_sources_in(
    search_dir: &Path,
    files: &[PathBuf],
    bin_spec: Option<&BinSpec>,
    default_name: &str,
) -> anyhow::Result<Vec<(String, PathBuf)>> {
    match bin_spec {
        None => Ok(vec![(
            default_name.to_string(),
            find_by_name(files, default_name)?,
        )]),
        Some(BinSpec::Single(name)) => Ok(vec![(name.clone(), find_by_name(files, name)?)]),
        Some(BinSpec::Multiple(names)) => names
            .iter()
            .map(|name| find_by_name(files, name).map(|p| (name.clone(), p)))
            .collect(),
        Some(BinSpec::Mapped(map)) => map
            .iter()
            .map(|(pattern, cmd)| {
                find_by_glob(search_dir, files, pattern).map(|p| (cmd.clone(), p))
            })
            .collect(),
    }
}

/// Resolves `bin` in `search_dir` (pre-rename `.partial`, so failure here
/// leaves the old version untouched) but links point at `link_root`.
#[cfg(test)]
fn collect_bins(
    search_dir: &Path,
    link_root: &Path,
    bin_spec: Option<&BinSpec>,
    default_name: &str,
    prefix_bin_dir: &Path,
    lock: &Lock,
) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
    let resolved = resolve_bin_sources(search_dir, bin_spec, default_name)?;
    link_bins(
        search_dir,
        link_root,
        &resolved,
        default_name,
        prefix_bin_dir,
        lock,
    )
}

fn link_bins(
    search_dir: &Path,
    link_root: &Path,
    resolved: &[(String, PathBuf)],
    default_name: &str,
    prefix_bin_dir: &Path,
    lock: &Lock,
) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
    fs::create_dir_all(prefix_bin_dir)
        .with_context(|| format!("failed to create {}", prefix_bin_dir.display()))?;

    let mut installed = Vec::new();
    for (cmd, source) in resolved {
        let link_source = rebase(source, search_dir, link_root);
        let target = prefix_bin_dir.join(cmd);
        check_conflict(&target, default_name, lock)?;
        symlink_replacing(&link_source, &target)?;
        installed.push((link_source, target));
    }
    Ok(installed)
}

/// Prompts before deleting `target`. Refuses when stdin isn't a TTY so
/// scripts/CI never hang; callers keep the old error path on refusal.
fn confirm_overwrite(tool: &str, target: &Path) -> anyhow::Result<bool> {
    let _guard = lock_prompt();
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    let line = crate::output::prompt(&format!(
        "{tool}: {} exists and isn't tracked by rig — delete it and let rig take over? [y/N] ",
        target.display()
    ))
    .context("failed to read confirmation")?;
    Ok(answer_is_yes(&line))
}

pub(super) fn answer_is_yes(line: &str) -> bool {
    let answer = line.trim();
    answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
}

/// A target that exists but isn't in `rig.lock` belongs to something
/// else — ask before taking it over, refuse rather than clobber silently.
/// Confirmation only grants permission; the delete happens at write time in
/// `symlink_replacing`, so a later step failing never loses the original.
pub fn check_conflict(target: &Path, tool: &str, lock: &Lock) -> anyhow::Result<()> {
    if !target.exists() {
        return Ok(());
    }
    let target_str = target.to_string_lossy();
    let tracked = |key: &str| {
        lock.tool
            .get(key)
            .is_some_and(|t| t.bins.iter().any(|b| b == target_str.as_ref()))
    };
    // Another rig tool's live bin — taking it over would silently rewire
    // that tool's command, so refuse outright.
    if let Some(owner) = lock.tool.keys().find(|k| *k != tool && tracked(k)) {
        bail!(
            "{} is installed by rig tool `{owner}` — refusing to overwrite another tool's bin",
            target.display()
        );
    }
    if tracked(tool) {
        return Ok(()); // own stale bin: symlink_replacing refreshes it
    }
    if target.is_dir() {
        bail!(
            "{} is a directory and isn't tracked by rig.lock — remove it yourself, rig won't",
            target.display()
        );
    }
    if confirm_overwrite(tool, target)? {
        return Ok(());
    }
    bail!(
        "{} already exists and isn't tracked by rig.lock — refusing to overwrite",
        target.display()
    )
}

fn symlink_replacing(source: &Path, target: &Path) -> anyhow::Result<()> {
    // Anything at `target` was vetted by check_conflict: rig's own stale
    // symlink, or an untracked file the user confirmed. Remove only now,
    // right before the new link lands, so an earlier step failing keeps
    // the original intact. symlink_metadata (not exists) so broken links
    // still count as present.
    if fs::symlink_metadata(target).is_ok() {
        fs::remove_file(target)
            .with_context(|| format!("failed to remove stale {}", target.display()))?;
    }
    std::os::unix::fs::symlink(source, target).with_context(|| {
        format!(
            "failed to symlink {} -> {}",
            target.display(),
            source.display()
        )
    })
}

/// Resolves `completions` in `search_dir`, symlinking into
/// `completions_dir` against `link_root` — same rationale as `collect_bins`.
pub fn collect_completions(
    tool: &str,
    search_dir: &Path,
    generate_cwd: &Path,
    link_root: &Path,
    spec: &CompletionsSpec,
    completions_dir: &Path,
    env: &BTreeMap<String, String>,
) -> anyhow::Result<Vec<PathBuf>> {
    match spec {
        CompletionsSpec::Enabled(false) => Ok(Vec::new()),
        CompletionsSpec::Path { path } => {
            let source = link_root.join(path);
            link_completions(std::slice::from_ref(&source), completions_dir)
        }
        CompletionsSpec::Enabled(true) | CompletionsSpec::Generate { .. } => {
            if let CompletionsSpec::Generate { generate } = spec {
                run_shell(tool, generate, generate_cwd, env)?;
            }
            let files = walk_files(search_dir)?;
            link_underscore_completions(&files, search_dir, link_root, completions_dir)
        }
    }
}

fn link_underscore_completions(
    files: &[PathBuf],
    search_dir: &Path,
    link_root: &Path,
    completions_dir: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let sources: Vec<PathBuf> = files
        .iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('_'))
        })
        .map(|p| rebase(p, search_dir, link_root))
        .collect();
    link_completions(&sources, completions_dir)
}

fn link_completions(sources: &[PathBuf], completions_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    fs::create_dir_all(completions_dir)
        .with_context(|| format!("failed to create {}", completions_dir.display()))?;

    sources
        .iter()
        .map(|source| {
            let name = source
                .file_name()
                .with_context(|| format!("{} has no file name", source.display()))?;
            let target = completions_dir.join(name);
            symlink_replacing(source, &target)?;
            Ok(target)
        })
        .collect()
}

/// The `bin`/`completions`/`eval` tail shared by `repo.rs`, `git.rs`, and
/// `cargo.rs` once each has staged files into `final_dir`.
pub struct CollectedArtifacts {
    pub bins: Vec<(PathBuf, PathBuf)>,
    pub completions: Vec<PathBuf>,
}

/// Deliberately excludes eval-cache resolution: it must run after
/// `finalize_partial`, once a bin's symlink target actually exists.
pub fn collect_artifacts(
    search_dir: &Path,
    link_root: &Path,
    common: &Common,
    tool: &str,
    prefix_bin_dir: &Path,
    completions_dir: &Path,
    lock: &Lock,
) -> anyhow::Result<CollectedArtifacts> {
    let files =
        walk_files(search_dir).with_context(|| format!("failed to collect binaries for {tool}"))?;
    let resolved = resolve_bin_sources_in(search_dir, &files, common.bin.as_ref(), tool)
        .with_context(|| format!("failed to collect binaries for {tool}"))?;
    let bins = link_bins(search_dir, link_root, &resolved, tool, prefix_bin_dir, lock)
        .with_context(|| format!("failed to collect binaries for {tool}"))?;

    // `./tool ...` in a `generate` command must run where the archive
    // actually placed the bin, not always the extraction root.
    let generate_cwd = resolved
        .first()
        .and_then(|(_, source)| source.parent())
        .unwrap_or(search_dir);
    let completions = match &common.completions {
        CompletionsSpec::Enabled(true) => {
            link_underscore_completions(&files, search_dir, link_root, completions_dir)
        }
        spec => collect_completions(
            tool,
            search_dir,
            generate_cwd,
            link_root,
            spec,
            completions_dir,
            &common.env,
        ),
    }
    .with_context(|| format!("failed to collect completions for {tool}"))?;

    Ok(CollectedArtifacts { bins, completions })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::extract::finalize_partial;

    fn write_fake_bin(dir: &Path, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        fs::write(&path, script).expect("write fake bin");
        let mut perms = fs::metadata(&path).expect("stat fake bin").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod +x fake bin");
    }

    #[test]
    fn smoke_test_version_passes_a_working_build() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_fake_bin(tmp.path(), "rig", "#!/bin/sh\nexit 0\n");

        smoke_test_version(tmp.path(), None, "rig").expect("`--version` exiting 0 should pass");
    }

    #[test]
    fn smoke_test_version_rejects_a_broken_build() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_fake_bin(tmp.path(), "rig", "#!/bin/sh\nexit 1\n");

        let err = smoke_test_version(tmp.path(), None, "rig")
            .expect_err("`--version` exiting non-zero must fail the smoke test");
        assert!(err.to_string().contains("--version"));
    }

    #[test]
    fn resolve_bin_name_prefers_the_preferred_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let preferred_dir = tmp.path().join("bin");
        fs::create_dir_all(&preferred_dir).expect("mkdir preferred_dir");
        fs::write(preferred_dir.join("witr"), b"binary").expect("write fake binary");

        let resolved = resolve_bin_name("test", "witr", Some(&preferred_dir), "test")
            .expect("preferred-dir bin should resolve without touching PATH");

        assert_eq!(resolved, preferred_dir.join("witr").display().to_string());
    }

    #[test]
    fn resolve_bin_name_falls_back_to_ambient_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let preferred_dir = tmp.path().join("bin");
        // Never created — nothing landed there, e.g. a script with its own
        // install-location convention (`zb`'s `ZEROBREW_PREFIX`).

        let resolved = resolve_bin_name("test", "sh", Some(&preferred_dir), "test")
            .expect("`sh` should resolve via ambient PATH");

        assert!(resolved.ends_with("/sh"));
    }

    #[test]
    fn collect_bins_resolves_a_nested_mapped_path() {
        // wallust-style layout: only `target/release/wallust` exists, no
        // top-level `wallust` — a basename-only match can never succeed here.
        let tmp = tempfile::tempdir().expect("tempdir");
        let unpacked = tmp.path().join("unpacked");
        let build_dir = unpacked.join("target/release");
        fs::create_dir_all(&build_dir).expect("mkdir build dir");
        fs::write(build_dir.join("wallust"), b"binary").expect("write fake binary");
        // A same-named decoy elsewhere must not satisfy the path-qualified pattern.
        fs::write(unpacked.join("wallust"), b"decoy").expect("write decoy");

        let mut map = std::collections::BTreeMap::new();
        map.insert("target/release/wallust".to_string(), "wallust".to_string());
        let bin_spec = BinSpec::Mapped(map);

        let bin_dir = tmp.path().join("bin");
        let lock = Lock::default();
        let installed = collect_bins(
            &unpacked,
            &unpacked,
            Some(&bin_spec),
            "wallust",
            &bin_dir,
            &lock,
        )
        .expect("nested path should resolve");

        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].0, build_dir.join("wallust"));
    }

    #[test]
    fn answer_is_yes_matches_y_and_yes_case_insensitively() {
        for yes in ["y", "Y", "yes", "YES", "Yes", " y \n"] {
            assert!(answer_is_yes(yes), "{yes:?} should confirm");
        }
        for no in ["n", "no", "N", "", "maybe", "yep"] {
            assert!(!answer_is_yes(no), "{no:?} should not confirm");
        }
    }

    #[test]
    fn untracked_bin_conflict_still_refuses_when_stdin_is_not_a_tty() {
        // `cargo test` inherits the terminal's stdin, where the prompt would
        // block forever — only assert the refusal path when stdin is a pipe.
        if std::io::stdin().is_terminal() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("mkdir bin dir");
        fs::write(bin_dir.join("zoxide"), b"manual install").expect("write decoy");

        let lock = Lock::default();
        let err = collect_bins(
            tmp.path(),
            tmp.path(),
            Some(&BinSpec::Single("zoxide".to_string())),
            "zoxide",
            &bin_dir,
            &lock,
        )
        .expect_err("untracked conflict must fail");

        assert!(
            err.to_string().contains("refusing to overwrite"),
            "unexpected error: {err}"
        );
        assert!(
            bin_dir.join("zoxide").exists(),
            "decoy must survive a refusal"
        );
    }

    #[test]
    fn refuses_overwriting_a_bin_tracked_by_another_tool() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("bin").join("foo");
        fs::create_dir_all(target.parent().expect("parent")).expect("mkdir bin dir");
        fs::write(&target, b"live bin").expect("write bin");

        let mut lock = Lock::default();
        let mut other = crate::lock::test_tool_lock();
        other.bins = vec![target.display().to_string()];
        lock.tool.insert("other".to_string(), other);

        let err = check_conflict(&target, "me", &lock)
            .expect_err("another tool's tracked bin must be refused");
        assert!(
            err.to_string().contains("another tool's bin"),
            "unexpected error: {err}"
        );
        assert!(target.exists(), "refusal must leave the bin alone");
    }

    #[test]
    fn own_tracked_bin_passes_without_deleting() {
        // Deleting is deferred to symlink_replacing, so check_conflict must
        // return Ok while leaving the (stale) symlink in place.
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("bin").join("foo");
        fs::create_dir_all(target.parent().expect("parent")).expect("mkdir bin dir");
        fs::write(&target, b"stale").expect("write stale bin");

        let mut lock = Lock::default();
        let mut mine = crate::lock::test_tool_lock();
        mine.bins = vec![target.display().to_string()];
        lock.tool.insert("me".to_string(), mine);

        check_conflict(&target, "me", &lock).expect("own stale bin should pass");
        assert!(target.exists(), "check_conflict must not delete");
    }

    #[test]
    fn generate_completions_run_from_where_the_bin_actually_landed() {
        // uv-style layout: the archive wraps everything in a version dir,
        // so `./uv ...` from search_dir's root would find nothing there.
        let tmp = tempfile::tempdir().expect("tempdir");
        let search_dir = tmp.path().join("partial");
        let wrapped = search_dir.join("uv-x86_64-unknown-linux-gnu");
        fs::create_dir_all(&wrapped).expect("mkdir wrapped dir");

        use std::os::unix::fs::PermissionsExt;

        let script = "#!/bin/sh\necho '#compdef uv' > _uv\n";
        let bin_path = wrapped.join("uv");
        fs::write(&bin_path, script).expect("write fake uv");
        let mut perms = fs::metadata(&bin_path).expect("stat").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&bin_path, perms).expect("chmod +x");

        let common = Common {
            bin: Some(BinSpec::Single("uv".to_string())),
            completions: CompletionsSpec::Generate {
                generate: "./uv --dummy".to_string(),
            },
            ..crate::config::test_common()
        };
        let lock = Lock::default();
        let artifacts = collect_artifacts(
            &search_dir,
            &search_dir,
            &common,
            "uv",
            &tmp.path().join("bin"),
            &tmp.path().join("completions"),
            &lock,
        )
        .expect("generate command should find ./uv in its own directory");

        assert_eq!(artifacts.completions.len(), 1);
        let generated =
            fs::read_to_string(wrapped.join("_uv")).expect("_uv should exist next to the bin");
        assert_eq!(generated.trim(), "#compdef uv");
    }

    #[test]
    fn a_failed_collect_never_destroys_the_old_version() {
        // finalize_partial must never run before collect_artifacts succeeds
        // — otherwise a collect failure leaves neither version intact.
        let tmp = tempfile::tempdir().expect("tempdir");

        let final_dir = tmp.path().join("pkg/delta/0.18.2");
        fs::create_dir_all(&final_dir).expect("mkdir final_dir");
        fs::write(final_dir.join("delta"), b"old binary").expect("write old binary");

        let prefix_bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&prefix_bin_dir).expect("mkdir prefix_bin_dir");
        let bin_link = prefix_bin_dir.join("delta");
        std::os::unix::fs::symlink(final_dir.join("delta"), &bin_link).expect("symlink old binary");

        let mut lock = Lock::default();
        lock.tool.insert(
            "delta".to_string(),
            crate::lock::ToolLock {
                bins: vec![bin_link.display().to_string()],
                ..crate::lock::test_tool_lock()
            },
        );

        // New version's `.partial` is missing the expected binary entirely.
        let partial_dir = tmp.path().join("pkg/delta/0.19.0.partial");
        fs::create_dir_all(&partial_dir).expect("mkdir partial_dir");
        let new_final_dir = tmp.path().join("pkg/delta/0.19.0");

        let common = Common {
            completions: CompletionsSpec::Enabled(false),
            ..crate::config::test_common()
        };
        let result = collect_artifacts(
            &partial_dir,
            &new_final_dir,
            &common,
            "delta",
            &prefix_bin_dir,
            &tmp.path().join("completions"),
            &lock,
        )
        .and_then(|_| finalize_partial(&partial_dir, &new_final_dir));

        assert!(
            result.is_err(),
            "collect should fail: no `delta` in partial_dir"
        );
        assert!(final_dir.exists(), "old version dir must survive");
        assert_eq!(
            fs::read(final_dir.join("delta")).expect("old binary should be readable"),
            b"old binary"
        );
        assert!(bin_link.is_symlink(), "old symlink must be untouched");
        assert!(
            !new_final_dir.exists(),
            "finalize_partial must never have run"
        );
    }

    #[test]
    fn walk_files_does_not_follow_directory_symlink_cycles() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("tool");
        fs::write(&file, b"bin").expect("write tool");
        let loop_link = tmp.path().join("loop");
        std::os::unix::fs::symlink(tmp.path(), &loop_link).expect("symlink cycle");

        let mut files = walk_files(tmp.path()).expect("walk_files must terminate");
        files.sort();
        assert_eq!(files, vec![loop_link, file]);
    }
}
