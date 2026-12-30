//! Archive extraction and staged package directory lifecycle.

use std::fs;
use std::path::Path;

use anyhow::{Context, bail};

use crate::lock::ToolLock;
use crate::output::warning;
use crate::paths::Layout;

/// Symlinks repoint only after success — clear any stale `final_dir`,
/// then atomically rename `.partial` into place.
pub fn finalize_partial(partial_dir: &Path, final_dir: &Path) -> anyhow::Result<()> {
    remove_stale_dir(final_dir)?;
    fs::rename(partial_dir, final_dir).with_context(|| {
        format!(
            "failed to move {} into place at {}",
            partial_dir.display(),
            final_dir.display()
        )
    })
}

/// Deletes everything beside `tool.pkg` in its `pkg/<tool>/` dir: superseded
/// versions and abandoned `.partial`s. Call only after the lock is saved.
pub fn prune_superseded(key: &str, tool: &ToolLock, layout: &Layout) {
    let Some(pkg) = tool.pkg.as_deref().map(Path::new) else {
        return;
    };
    let Some(tool_dir) = pkg.parent() else {
        return;
    };
    // Whatever the lock claims, never prune outside rig's own pkg tree.
    if tool_dir.parent() != Some(layout.state_dir.join("pkg").as_path()) {
        return;
    }
    if let Err(e) = remove_all_but(tool_dir, pkg) {
        warning!("{key}: warning: failed to remove old versions: {e:#}");
    }
}

fn remove_dir_entry(entry: &fs::DirEntry) -> anyhow::Result<()> {
    let path = entry.path();
    let is_dir = entry
        .file_type()
        .with_context(|| format!("failed to stat {}", path.display()))?
        .is_dir();
    let removed = if is_dir {
        fs::remove_dir_all(&path)
    } else {
        fs::remove_file(&path)
    };
    removed.with_context(|| format!("failed to remove {}", path.display()))
}

fn remove_all_but(dir: &Path, keep: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let entry = entry.with_context(|| format!("failed to read entry in {}", dir.display()))?;
        if entry.path() == keep {
            continue;
        }
        remove_dir_entry(&entry)?;
    }
    Ok(())
}

/// Removes `dir` and everything in it if present; a missing `dir` is fine.
pub fn remove_stale_dir(dir: &Path) -> anyhow::Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir)
            .with_context(|| format!("failed to remove stale {}", dir.display()))?;
    }
    Ok(())
}

/// Dispatches by extension into a freshly emptied `dest`; `extract_flag =
/// Some(false)` copies a raw binary as-is. No checksum verification.
pub fn extract(archive: &Path, dest: &Path, extract_flag: Option<bool>) -> anyhow::Result<()> {
    remove_stale_dir(dest)?;
    fs::create_dir_all(dest).with_context(|| format!("failed to create {}", dest.display()))?;

    if extract_flag == Some(false) {
        return copy_raw_binary(archive, dest);
    }

    let name = archive
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    if name.to_ascii_lowercase().ends_with(".appimage") {
        return copy_raw_binary(archive, dest);
    }

    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        extract_tar_gz(archive, dest)?;
    } else if name.ends_with(".zip") {
        extract_zip(archive, dest)?;
    } else {
        bail!("don't know how to extract {name}; set `extract = false` if this is a raw binary")
    }
    unwrap_single_root(dest)
}

/// Archiver droppings, dropped before deciding whether an archive is
/// wrapped in a single top-level directory.
const ARCHIVE_JUNK: &[&str] = &["__MACOSX", ".DS_Store", "Thumbs.db"];

/// Lifts a lone top-level dir into `dest`, so `bin` and `setup` paths
/// ignore how upstream wrapped a release.
fn unwrap_single_root(dest: &Path) -> anyhow::Result<()> {
    let mut content = Vec::new();
    for entry in fs::read_dir(dest).with_context(|| format!("failed to read {}", dest.display()))? {
        let entry = entry.with_context(|| format!("failed to read entry in {}", dest.display()))?;
        if !ARCHIVE_JUNK.iter().any(|j| entry.file_name() == *j) {
            content.push(entry);
            continue;
        }
        remove_dir_entry(&entry)?;
    }
    let [root] = content.as_slice() else {
        return Ok(());
    };
    // `DirEntry::file_type` doesn't follow symlinks: a lone symlink stays put.
    let is_dir = root
        .file_type()
        .with_context(|| format!("failed to stat {}", root.path().display()))?
        .is_dir();
    if !is_dir {
        return Ok(());
    }

    // Moving the wrapper aside first lets a child share its name (`foo/foo`).
    let staged = dest.join(".rig-unwrap");
    fs::rename(root.path(), &staged)
        .with_context(|| format!("failed to move {} aside", root.path().display()))?;
    for entry in
        fs::read_dir(&staged).with_context(|| format!("failed to read {}", staged.display()))?
    {
        let entry =
            entry.with_context(|| format!("failed to read entry in {}", staged.display()))?;
        let target = dest.join(entry.file_name());
        fs::rename(entry.path(), &target)
            .with_context(|| format!("failed to move {} up", target.display()))?;
    }
    fs::remove_dir(&staged).with_context(|| format!("failed to remove {}", staged.display()))
}

/// Upper bounds on archive extraction to defend against tar/zip bombs.
const MAX_EXTRACT_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_EXTRACT_ENTRIES: usize = 100_000;

struct LimitedReader<R> {
    inner: R,
    remaining: u64,
    limit: u64,
}

impl<R> LimitedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
            limit,
        }
    }
}

impl<R: std::io::Read> std::io::Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let cap = buf.len().min(self.remaining.saturating_add(1) as usize);
        let n = self.inner.read(&mut buf[..cap])?;
        if n as u64 > self.remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("decompressed archive exceeds the {}-byte limit", self.limit),
            ));
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

fn extract_tar_gz(archive: &Path, dest: &Path) -> anyhow::Result<()> {
    extract_tar_gz_limited(archive, dest, MAX_EXTRACT_BYTES, MAX_EXTRACT_ENTRIES)
}

fn extract_tar_gz_limited(
    archive: &Path,
    dest: &Path,
    max_bytes: u64,
    max_entries: usize,
) -> anyhow::Result<()> {
    let file =
        fs::File::open(archive).with_context(|| format!("failed to open {}", archive.display()))?;
    let limited = LimitedReader::new(flate2::read::GzDecoder::new(file), max_bytes);
    let mut tar = tar::Archive::new(limited);
    let mut count = 0usize;
    let mut total_bytes = 0u64;
    for entry in tar
        .entries()
        .with_context(|| format!("failed to read entries in {}", archive.display()))?
    {
        count += 1;
        if count > max_entries {
            bail!(
                "{} contains more than {max_entries} entries",
                archive.display()
            );
        }
        let mut entry =
            entry.with_context(|| format!("failed to read entry in {}", archive.display()))?;
        total_bytes = total_bytes.saturating_add(entry.size());
        if total_bytes > max_bytes {
            bail!(
                "{} exceeds the {max_bytes}-byte extraction limit",
                archive.display()
            );
        }
        entry
            .unpack_in(dest)
            .with_context(|| format!("failed to unpack {}", archive.display()))?;
    }
    Ok(())
}

fn extract_zip(archive: &Path, dest: &Path) -> anyhow::Result<()> {
    extract_zip_limited(archive, dest, MAX_EXTRACT_BYTES, MAX_EXTRACT_ENTRIES)
}

fn extract_zip_limited(
    archive: &Path,
    dest: &Path,
    max_bytes: u64,
    max_entries: usize,
) -> anyhow::Result<()> {
    use std::io::Read as _;

    let file =
        fs::File::open(archive).with_context(|| format!("failed to open {}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file)
        .with_context(|| format!("failed to read {} as a zip archive", archive.display()))?;
    if zip.len() > max_entries {
        bail!(
            "{} contains {} entries, exceeding the {max_entries}-entry limit",
            archive.display(),
            zip.len()
        );
    }

    // Verify both declared and actual decompressed byte counts before
    // delegating to `ZipArchive::extract` (which owns path, symlink, and
    // child-first permission handling).
    let mut declared_total = 0u64;
    let mut actual_total = 0u64;
    for i in 0..zip.len() {
        let entry = zip
            .by_index(i)
            .with_context(|| format!("failed to read entry {i} in {}", archive.display()))?;
        declared_total = declared_total.saturating_add(entry.size());
        if declared_total > max_bytes {
            bail!(
                "{} exceeds the {max_bytes}-byte extraction limit",
                archive.display()
            );
        }
        let remaining = max_bytes - actual_total;
        let copied = std::io::copy(
            &mut entry.take(remaining.saturating_add(1)),
            &mut std::io::sink(),
        )
        .with_context(|| format!("failed to measure entry {i} in {}", archive.display()))?;
        actual_total = actual_total.saturating_add(copied);
        if actual_total > max_bytes {
            bail!(
                "{} exceeds the {max_bytes}-byte extraction limit",
                archive.display()
            );
        }
    }

    zip.extract(dest)
        .with_context(|| format!("failed to unpack {}", archive.display()))
}

fn copy_raw_binary(archive: &Path, dest: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let name = archive
        .file_name()
        .context("archive path has no file name")?;
    let dest_path = dest.join(name);
    fs::copy(archive, &dest_path).with_context(|| {
        format!(
            "failed to copy {} into {}",
            archive.display(),
            dest_path.display()
        )
    })?;

    // Raw (unextracted) assets are downloaded as plain data, not marked
    // executable — the archive itself never carries a +x bit.
    let mut perms = fs::metadata(&dest_path)
        .with_context(|| format!("failed to stat {}", dest_path.display()))?
        .permissions();
    perms.set_mode(perms.mode() | 0o111);
    fs::set_permissions(&dest_path, perms)
        .with_context(|| format!("failed to chmod +x {}", dest_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn prune_superseded_keeps_only_the_locked_version() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let layout = Layout::new(tmp.path(), "~/.local");
        let tool_dir = layout.tool_pkg_dir("delta");
        for dir in ["0.18.1", "0.18.2", "0.19.0.partial"] {
            fs::create_dir_all(tool_dir.join(dir).join("sub")).expect("mkdir version");
        }
        fs::write(tool_dir.join("stray"), b"").expect("write stray file");
        let tool = ToolLock {
            pkg: Some(tool_dir.join("0.18.2").display().to_string()),
            ..crate::lock::test_tool_lock()
        };

        prune_superseded("delta", &tool, &layout);

        assert_eq!(names_in(&tool_dir), ["0.18.2"]);
        assert!(tool_dir.join("0.18.2/sub").is_dir());
    }

    #[test]
    fn prune_superseded_never_touches_a_pkg_outside_the_pkg_tree() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let layout = Layout::new(&tmp.path().join("home"), "~/.local");
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("keep")).expect("mkdir");
        fs::create_dir_all(elsewhere.join("sibling")).expect("mkdir");
        let tool = ToolLock {
            pkg: Some(elsewhere.join("keep").display().to_string()),
            ..crate::lock::test_tool_lock()
        };

        prune_superseded("delta", &tool, &layout);

        assert_eq!(names_in(&elsewhere), ["keep", "sibling"]);
    }

    #[test]
    fn extract_unwraps_a_tarball_with_a_single_root_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let archive = tmp.path().join("bat.tar.gz");
        let gz = flate2::write::GzEncoder::new(
            fs::File::create(&archive).expect("create archive"),
            flate2::Compression::default(),
        );
        let mut builder = tar::Builder::new(gz);
        for path in ["bat-v1/bat", "bat-v1/autocomplete/bat.zsh"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, path, &b"x"[..])
                .expect("append entry");
        }
        builder
            .into_inner()
            .expect("finish tar")
            .finish()
            .expect("finish gzip");

        let dest = tmp.path().join("dest");
        extract(&archive, &dest, None).expect("extract should succeed");

        assert_eq!(names_in(&dest), ["autocomplete", "bat"]);
        assert!(dest.join("autocomplete/bat.zsh").is_file());
    }

    #[test]
    fn unwrap_single_root_handles_a_child_named_like_its_wrapper() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(tmp.path().join("foo/doc")).expect("mkdir");
        fs::write(tmp.path().join("foo/foo"), b"bin").expect("write bin");

        unwrap_single_root(tmp.path()).expect("unwrap should succeed");

        assert_eq!(names_in(tmp.path()), ["doc", "foo"]);
        assert!(tmp.path().join("foo").is_file());
    }

    #[test]
    fn unwrap_single_root_ignores_and_drops_archiver_junk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(tmp.path().join("__MACOSX/foo")).expect("mkdir junk");
        fs::write(tmp.path().join(".DS_Store"), b"").expect("write junk");
        fs::create_dir(tmp.path().join("foo")).expect("mkdir root");
        fs::write(tmp.path().join("foo/foo"), b"bin").expect("write bin");

        unwrap_single_root(tmp.path()).expect("unwrap should succeed");

        assert_eq!(names_in(tmp.path()), ["foo"]);
        assert!(tmp.path().join("foo").is_file());
    }

    #[test]
    fn unwrap_single_root_leaves_other_layouts_alone() {
        let several = tempfile::tempdir().expect("tempdir");
        fs::create_dir(several.path().join("a")).expect("mkdir");
        fs::write(several.path().join("b"), b"").expect("write");
        fs::write(several.path().join(".DS_Store"), b"").expect("write junk");
        unwrap_single_root(several.path()).expect("unwrap should succeed");
        assert_eq!(names_in(several.path()), ["a", "b"]);

        let lone_file = tempfile::tempdir().expect("tempdir");
        fs::write(lone_file.path().join("tool"), b"").expect("write");
        unwrap_single_root(lone_file.path()).expect("unwrap should succeed");
        assert_eq!(names_in(lone_file.path()), ["tool"]);

        let lone_link = tempfile::tempdir().expect("tempdir");
        std::os::unix::fs::symlink(several.path(), lone_link.path().join("link")).expect("symlink");
        unwrap_single_root(lone_link.path()).expect("unwrap should succeed");
        assert_eq!(names_in(lone_link.path()), ["link"]);
    }

    #[test]
    fn extract_false_marks_the_copied_binary_executable() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let archive = tmp.path().join("witr-linux-amd64");
        fs::write(&archive, b"not a real binary").expect("write fake asset");
        // Downloads land with the ordinary, non-executable default mode.
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o644)).expect("chmod source");

        let dest = tmp.path().join("dest");
        extract(&archive, &dest, Some(false)).expect("copy_raw_binary should succeed");

        let copied = dest.join("witr-linux-amd64");
        let mode = fs::metadata(&copied)
            .expect("stat copied file")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "copied raw binary must be executable");
    }

    #[test]
    fn extract_copies_appimage_as_executable_without_flag() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let archive = tmp.path().join("Obsidian-1.15.1.AppImage");
        fs::write(&archive, b"fake appimage").expect("write fake appimage");
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o644)).expect("chmod source");

        let dest = tmp.path().join("dest");
        extract(&archive, &dest, None).expect("appimage should copy as executable");

        let copied = dest.join("Obsidian-1.15.1.AppImage");
        let mode = fs::metadata(&copied)
            .expect("stat copied appimage")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "copied appimage must be executable");
    }

    #[test]
    fn extract_tar_gz_enforces_byte_and_entry_limits() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let archive = tmp.path().join("sample.tar.gz");
        {
            let file = fs::File::create(&archive).expect("create tar.gz");
            let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut tar = tar::Builder::new(gz);
            for (name, data) in [("a", b"123456" as &[u8]), ("b", b"789012")] {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, name, data)
                    .expect("append entry");
            }
            tar.into_inner()
                .expect("finish tar")
                .finish()
                .expect("finish gz");
        }

        let dest = tmp.path().join("out");
        fs::create_dir_all(&dest).expect("mkdir out");
        assert!(extract_tar_gz_limited(&archive, &dest, 10, 10).is_err());
        assert!(extract_tar_gz_limited(&archive, &dest, 1024 * 1024, 1).is_err());
        extract_tar_gz_limited(&archive, &dest, 1024 * 1024, 2).expect("within limits");
        assert_eq!(fs::read(dest.join("a")).expect("read a"), b"123456");
        assert_eq!(fs::read(dest.join("b")).expect("read b"), b"789012");
    }

    #[test]
    fn extract_zip_enforces_byte_and_entry_limits() {
        use std::io::Write as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let archive = tmp.path().join("sample.zip");
        {
            let file = fs::File::create(&archive).expect("create zip");
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, data) in [("a", b"123456" as &[u8]), ("b", b"789012")] {
                zip.start_file(name, opts).expect("start file");
                zip.write_all(data).expect("write file");
            }
            zip.finish().expect("finish zip");
        }

        let dest = tmp.path().join("out");
        fs::create_dir_all(&dest).expect("mkdir out");
        assert!(extract_zip_limited(&archive, &dest, 10, 10).is_err());
        assert!(extract_zip_limited(&archive, &dest, 1024, 1).is_err());
        extract_zip_limited(&archive, &dest, 12, 2).expect("within exact limits");
        assert_eq!(fs::read(dest.join("a")).expect("read a"), b"123456");
        assert_eq!(fs::read(dest.join("b")).expect("read b"), b"789012");
    }
}
