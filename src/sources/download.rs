//! HTTP asset downloads with streaming size and SHA-256 verification.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, bail};
use sha2::{Digest, Sha256};

use crate::USER_AGENT;
use crate::output::warning;

/// Hard upper bound on a single downloaded asset (1 GiB). Guards against
/// unbounded streams when neither release metadata nor `Content-Length`
/// provides a size.
const MAX_DOWNLOAD_BYTES: u64 = 1024 * 1024 * 1024;
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Deletes a temporary download file on drop unless `disarm()` is called
/// after the file has been renamed onto its final destination.
struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn temp_sibling_path(dest: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".rig-tmp-{}-{seq}", std::process::id()));
    dest.with_file_name(name)
}

/// Downloads to `dest` via a unique sibling temp file, streaming through a
/// sha256 while copying. Verifies `expected_size` (else the Content-Length,
/// when sent) and the host's `digest` before atomically renaming into place;
/// on any error the temp file is deleted and `dest` is left untouched.
pub fn download(
    tool: &str,
    url: &str,
    dest: &Path,
    expected_size: Option<u64>,
    digest: Option<&str>,
) -> anyhow::Result<()> {
    download_with_limit(tool, url, dest, expected_size, digest, MAX_DOWNLOAD_BYTES)
}

fn download_with_limit(
    tool: &str,
    url: &str,
    dest: &Path,
    expected_size: Option<u64>,
    digest: Option<&str>,
    max_bytes: u64,
) -> anyhow::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let mut response = ureq::get(url)
        .header("User-Agent", USER_AGENT)
        .call()
        .with_context(|| format!("failed to download {url}"))?;
    let expected_size = expected_size.or(response.body().content_length());
    if let Some(expected) = expected_size
        && expected > max_bytes
    {
        bail!("asset from {url} is {expected} bytes, exceeding the {max_bytes}-byte limit");
    }

    let tmp_path = temp_sibling_path(dest);
    let mut tmp_guard = TempFileGuard(Some(tmp_path.clone()));
    let mut file = fs::File::create(&tmp_path)
        .with_context(|| format!("failed to create {}", tmp_path.display()))?;
    let mut hasher = Sha256::new();
    let mut reader = response.body_mut().as_reader();
    let mut written = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("failed to read from {url}"))?;
        if n == 0 {
            break;
        }
        let next = written.saturating_add(n as u64);
        if next > max_bytes {
            bail!("download from {url} exceeded the {max_bytes}-byte limit");
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        written = next;
    }
    file.flush()
        .with_context(|| format!("failed to flush {}", tmp_path.display()))?;
    drop(file);

    if let Some(expected_size) = expected_size
        && written != expected_size
    {
        bail!(
            "downloaded {written} bytes from {url}, expected {expected_size} \
             (truncated download or asset changed upstream)"
        );
    }
    verify_digest(tool, digest, &hasher.finalize()).with_context(|| {
        format!(
            "sha256 of {} doesn't match the release's digest",
            dest.display()
        )
    })?;

    fs::rename(&tmp_path, dest).with_context(|| {
        format!(
            "failed to move {} into {}",
            tmp_path.display(),
            dest.display()
        )
    })?;
    tmp_guard.disarm();
    Ok(())
}

/// `sha256:<hex>` is the only shape seen in the wild (GitHub emits it,
/// Codeberg doesn't). Unknown algorithms degrade to the size check alone,
/// matching the no-digest path — never hard-fail on a missing capability.
fn verify_digest(tool: &str, digest: Option<&str>, actual: &[u8]) -> anyhow::Result<()> {
    let Some(digest) = digest else {
        return Ok(());
    };
    let Some(hex) = digest.strip_prefix("sha256:") else {
        warning!("{tool}: warning: unrecognized asset digest `{digest}`, skipping hash check");
        return Ok(());
    };
    let actual_hex = to_hex(actual);
    if !hex.eq_ignore_ascii_case(&actual_hex) {
        bail!("expected {hex}, got {actual_hex}");
    }
    Ok(())
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serves `body` exactly once over HTTP on a loopback port, returning
    /// the URL — enough surface for `download`'s size/digest checks.
    fn serve_once(body: Vec<u8>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test client");
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).expect("write head");
            stream.write_all(&body).expect("write body");
        });
        format!("http://{addr}/asset")
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        to_hex(&Sha256::digest(bytes))
    }

    #[test]
    fn verify_digest_matches_and_degrades() {
        let actual = Sha256::digest(b"payload");
        let hex = to_hex(&actual);
        verify_digest("test", Some(&format!("sha256:{hex}")), &actual)
            .expect("matching hex passes");

        let err = verify_digest("test", Some(&format!("sha256:{}", "0".repeat(64))), &actual)
            .expect_err("mismatching hex must fail");
        assert!(err.to_string().contains("expected"), "unexpected: {err}");

        verify_digest("test", None, &actual).expect("missing digest passes");
        verify_digest("test", Some("md5:beef"), &actual).expect("unknown algorithm degrades");
    }

    #[test]
    fn download_accepts_a_matching_digest() {
        let body = b"rig digest test payload".to_vec();
        let url = serve_once(body.clone());
        let tmp = tempfile::tempdir().expect("tempdir");
        let digest = format!("sha256:{}", sha256_hex(&body));
        download(
            "test",
            &url,
            &tmp.path().join("asset"),
            Some(body.len() as u64),
            Some(&digest),
        )
        .expect("matching digest must pass");
    }

    #[test]
    fn download_rejects_a_mismatched_digest() {
        let body = b"rig digest test payload".to_vec();
        let url = serve_once(body.clone());
        let tmp = tempfile::tempdir().expect("tempdir");
        let digest = format!("sha256:{}", "0".repeat(64));
        let err = download(
            "test",
            &url,
            &tmp.path().join("asset"),
            Some(body.len() as u64),
            Some(&digest),
        )
        .expect_err("wrong digest must fail");
        assert!(err.to_string().contains("digest"), "unexpected: {err}");
    }

    #[test]
    fn download_without_digest_only_checks_size() {
        let body = b"rig digest test payload".to_vec();
        let url = serve_once(body.clone());
        let tmp = tempfile::tempdir().expect("tempdir");
        download(
            "test",
            &url,
            &tmp.path().join("asset"),
            Some(body.len() as u64),
            None,
        )
        .expect("no digest must pass");
    }

    #[test]
    fn download_degrades_on_unknown_digest_algorithm() {
        let body = b"rig digest test payload".to_vec();
        let url = serve_once(body.clone());
        let tmp = tempfile::tempdir().expect("tempdir");
        download(
            "test",
            &url,
            &tmp.path().join("asset"),
            Some(body.len() as u64),
            Some("md5:beef"),
        )
        .expect("unknown algorithm degrades to size-only");
    }

    #[test]
    fn download_still_fails_on_size_mismatch() {
        let body = b"rig digest test payload".to_vec();
        let url = serve_once(body.clone());
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("asset");
        let err = download("test", &url, &dest, Some(body.len() as u64 + 1), None)
            .expect_err("size mismatch must fail");
        assert!(err.to_string().contains("expected"), "unexpected: {err}");
        assert!(!dest.exists(), "failed download must not land at dest");
        assert_eq!(
            fs::read_dir(tmp.path()).expect("read dir").count(),
            0,
            "temp file must be cleaned up on failure"
        );
    }

    #[test]
    fn download_enforces_max_bytes_and_cleans_up_temp_file() {
        let body = b"0123456789abcdef".to_vec();
        let url = serve_once(body);
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("asset");
        let err = download_with_limit("test", &url, &dest, None, None, 8)
            .expect_err("oversized download must fail");
        assert!(err.to_string().contains("limit"), "unexpected: {err}");
        assert!(!dest.exists(), "oversized download must not land at dest");
        assert_eq!(
            fs::read_dir(tmp.path()).expect("read dir").count(),
            0,
            "temp file must be cleaned up after limit rejection"
        );
    }
}
