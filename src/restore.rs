use crate::naming::{parse_archive_filename, unique_token};
use anyhow::{Context, Result};
use std::fs::{self, File};
use std::future::Future;
use std::path::{Component, Path, PathBuf};

/// Only accept a single literal filesystem component; decoded storage names
/// must never become directories outside the selected restore root.
fn single_component(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    !name.contains(['/', '\\', '\0'])
        && matches!(parts.next(), Some(Component::Normal(_)))
        && parts.next().is_none()
}

/// Holds only a fresh, exclusively created staging directory. A failed or
/// cancelled restore cleans up this invocation's own directory, never a prior restore.
struct Staging(PathBuf);

impl Staging {
    fn create(parent: &Path) -> Result<(Self, String)> {
        for _ in 0..8 {
            let token = unique_token()?;
            let path = parent.join(format!(".partial-restore-{token}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok((Self(path), token)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("could not allocate a unique restore staging directory")
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Download into a unique staging directory on the same filesystem, verify the
/// listed byte count, and extract completely before publishing a new version
/// directory. A successful restore never merges into an earlier restore.
pub async fn restore_with<F, Fut>(
    download_dir: &Path,
    key: &str,
    expected_size: u64,
    download: F,
) -> Result<PathBuf>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let parsed = parse_archive_filename(key)
        .ok_or_else(|| anyhow::anyhow!("cannot parse archive name {key}"))?;
    anyhow::ensure!(
        single_component(key)
            && single_component(&parsed.server)
            && parsed.chain.iter().all(|part| single_component(part)),
        "invalid restore path component"
    );

    let mut parent = download_dir.join(&parsed.server);
    for part in &parsed.chain {
        parent.push(part);
    }
    fs::create_dir_all(&parent)?;
    let (stage, token) = Staging::create(&parent)?;
    let payload = stage.0.join("download.part");
    download(payload.clone()).await?;
    let actual = fs::metadata(&payload)?.len();
    anyhow::ensure!(
        actual == expected_size,
        "downloaded {actual} bytes, expected {expected_size}"
    );

    let contents = stage.0.join("contents");
    fs::create_dir(&contents)?;
    let is_zip = parsed.ext == "zip";
    if is_zip {
        // Extraction validates the ZIP entries/CRC before anything is published.
        let mut archive = zip::ZipArchive::new(File::open(&payload)?)?;
        archive
            .extract(&contents)
            .context("ZIP extraction failed; incomplete restore not published")?;
        drop(archive);
    } else {
        fs::rename(&payload, contents.join(key))?;
    }

    // Different version directory for every restore (including a repeat of the
    // same key). A random per-invocation suffix avoids concurrent clobbering.
    let dest = parent.join(format!("{key}.restore-{token}"));
    anyhow::ensure!(!dest.try_exists()?, "restore destination already exists");
    fs::rename(&contents, &dest).context("could not publish completed local restore")?;
    Ok(if is_zip { dest } else { dest.join(key) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Cursor, Write};
    use std::sync::atomic::{AtomicU64, Ordering};
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "nyades-restore-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn files(&self) -> Vec<PathBuf> {
            walkdir::WalkDir::new(&self.0)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
                .map(|e| e.into_path())
                .collect()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = ZipWriter::new(Cursor::new(Vec::new()));
        let o = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, bytes) in entries {
            z.start_file(*name, o).unwrap();
            z.write_all(bytes).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    async fn from_bytes(root: &Path, key: &str, bytes: Vec<u8>) -> Result<PathBuf> {
        restore_with(root, key, bytes.len() as u64, |path| async move {
            tokio::fs::write(path, bytes).await?;
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn two_versions_restore_into_independent_directories() {
        let f = Fixture::new();
        let k1 = format!("fixture-{}--2026-12-08-1200-UTC.zip", std::process::id());
        let k2 = format!("fixture-{}--2026-12-09-1200-UTC.zip", std::process::id());
        let first = from_bytes(&f.0, &k1, zip_bytes(&[("value.txt", b"old")]))
            .await
            .unwrap();
        let second = from_bytes(&f.0, &k2, zip_bytes(&[("value.txt", b"new")]))
            .await
            .unwrap();
        assert_ne!(first, second, "restore must not merge versions");
        assert_eq!(fs::read(first.join("value.txt")).unwrap(), b"old");
        assert_eq!(fs::read(second.join("value.txt")).unwrap(), b"new");
    }

    #[tokio::test]
    async fn corrupt_zip_does_not_publish_partial_tree() {
        let f = Fixture::new();
        let key = format!(
            "fixture-{}-crc--2026-12-09-1200-UTC.zip",
            std::process::id()
        );
        let marker = b"synthetic-corruption-check";
        let mut z = zip_bytes(&[("first.txt", b"complete first"), ("second.txt", marker)]);
        let at = z.windows(marker.len()).position(|s| s == marker).unwrap();
        z[at] ^= 1; // benign local corruption, retain original stored CRC
        assert!(from_bytes(&f.0, &key, z).await.is_err());
        assert!(
            f.files().is_empty(),
            "failed extraction left partial files in final restore root"
        );
    }

    #[tokio::test]
    async fn failed_stream_does_not_publish_partial_file() {
        let f = Fixture::new();
        let key = format!(
            "fixture-{}__db--2026-12-09-1200-UTC.dump",
            std::process::id()
        );
        let result = restore_with(&f.0, &key, 100, |path| async move {
            tokio::fs::write(path, b"partial").await?;
            anyhow::bail!("synthetic interruption")
        })
        .await;
        assert!(result.is_err());
        assert!(
            f.files().is_empty(),
            "partial stream published at final path"
        );
    }

    #[tokio::test]
    async fn successful_transport_with_short_size_is_not_a_restore() {
        let f = Fixture::new();
        let key = format!(
            "fixture-{}__db-short--2026-12-09-1200-UTC.dump",
            std::process::id()
        );
        let result = restore_with(&f.0, &key, 100, |path| async move {
            tokio::fs::write(path, b"short").await?;
            Ok(())
        })
        .await;
        assert!(result.is_err(), "byte size must match actual listing");
        assert!(f.files().is_empty());
    }

    #[tokio::test]
    async fn simultaneous_restores_of_same_key_do_not_clobber() {
        let f = Fixture::new();
        let key = format!(
            "fixture-{}__db-parallel--2026-12-09-1200-UTC.dump",
            std::process::id()
        );
        let (a, b) = tokio::join!(
            from_bytes(&f.0, &key, b"first".to_vec()),
            from_bytes(&f.0, &key, b"second".to_vec())
        );
        let a = a.unwrap();
        let b = b.unwrap();
        assert_ne!(a, b);
        assert_eq!(fs::read(a).unwrap(), b"first");
        assert_eq!(fs::read(b).unwrap(), b"second");
    }

    #[tokio::test]
    async fn failed_repeat_restore_leaves_prior_success_intact_and_cleans_staging() {
        let f = Fixture::new();
        let key = format!("fixture-{}--2026-12-09-1200-UTC.zip", std::process::id());
        let prior = from_bytes(&f.0, &key, zip_bytes(&[("value.txt", b"good")]))
            .await
            .unwrap();
        let broken = restore_with(&f.0, &key, 100, |path| async move {
            tokio::fs::write(path, b"only partial").await?;
            anyhow::bail!("local simulated interruption")
        })
        .await;
        assert!(broken.is_err());
        assert_eq!(fs::read(prior.join("value.txt")).unwrap(), b"good");
        assert_eq!(f.files().len(), 1);
        assert!(walkdir::WalkDir::new(&f.0)
            .into_iter()
            .filter_map(Result::ok)
            .all(|e| !e
                .file_name()
                .to_string_lossy()
                .starts_with(".partial-restore-")));
    }
}
