use crate::project::PlannedFile;
use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ArchivePolicy {
    BestEffort,
    Strict,
}

impl ArchivePolicy {
    fn source_failure(self, warnings: &mut Vec<String>, message: String) -> Result<()> {
        if self == Self::Strict {
            anyhow::bail!("strict snapshot rejected: {message}");
        }
        warnings.push(message);
        Ok(())
    }
}

// Own only an exclusively created partial file, never a previous snapshot.
// Hard-link publication is atomic and cannot replace an existing destination.
struct PartialArchive(PathBuf);
impl PartialArchive {
    fn create(dest: &Path) -> Result<(Self, File)> {
        let parent = dest
            .parent()
            .context("snapshot destination has no parent")?;
        for _ in 0..8 {
            let path = parent.join(format!(
                ".partial-snapshot-{}.zip",
                crate::naming::unique_token()?
            ));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((Self(path), file)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("could not allocate local strict snapshot staging")
    }
}
impl Drop for PartialArchive {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_file(&self.0) {
            eprintln!(
                "could not clean strict snapshot staging {}: {e}",
                self.0.display()
            );
        }
    }
}

// `extras` are in-memory files (name, contents) written first, e.g. the tree.
pub fn write_zip_with_policy(
    files: &[PlannedFile],
    extras: &[(&str, &[u8])],
    dest: &Path,
    policy: ArchivePolicy,
) -> Result<Vec<String>> {
    match policy {
        ArchivePolicy::BestEffort => {
            let file = OpenOptions::new().write(true).create_new(true).open(dest)?;
            write_entries(files, extras, file, policy)
        }
        ArchivePolicy::Strict => {
            anyhow::ensure!(!dest.try_exists()?, "snapshot destination already exists");
            let (stage, file) = PartialArchive::create(dest)?;
            let warnings = write_entries(files, extras, file, policy)?;
            // Same directory and filesystem. No overwrite even if another writer
            // creates the destination after the initial check.
            fs::hard_link(&stage.0, dest).context(
                "could not publish complete strict snapshot (create-only hard link required)",
            )?;
            Ok(warnings)
        }
    }
}

fn write_entries(
    files: &[PlannedFile],
    extras: &[(&str, &[u8])],
    file: File,
    policy: ArchivePolicy,
) -> Result<Vec<String>> {
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    let mut warnings = Vec::new();
    for (name, data) in extras {
        zip.start_file(*name, options)?;
        zip.write_all(data)?;
    }
    for pf in files {
        let name = pf.relative.to_string_lossy().replace('\\', "/");
        if policy == ArchivePolicy::Strict {
            let metadata = fs::symlink_metadata(&pf.absolute).with_context(|| {
                format!(
                    "strict snapshot rejected: could not inspect {}",
                    pf.relative.display()
                )
            })?;
            anyhow::ensure!(
                metadata.is_file(),
                "strict snapshot rejected: {} not a regular file",
                pf.relative.display()
            );
        }
        let mut reader = match File::open(&pf.absolute).map(BufReader::new) {
            Ok(r) => r,
            Err(e) => {
                policy.source_failure(
                    &mut warnings,
                    format!("could not read {} ({e}), skipped", pf.relative.display()),
                )?;
                continue;
            }
        };
        let before = if policy == ArchivePolicy::Strict {
            let meta = reader.get_ref().metadata()?;
            anyhow::ensure!(meta.is_file()&&meta.len()==pf.size,"strict snapshot rejected: selected file {} changed type or size before read (expected {} bytes, found {})",pf.relative.display(),pf.size,meta.len());
            Some(meta.modified()?)
        } else {
            None
        };
        if let Err(e) = zip.start_file(&name, options) {
            policy.source_failure(
                &mut warnings,
                format!(
                    "could not add {} to archive ({e}), skipped",
                    pf.relative.display()
                ),
            )?;
            continue;
        }
        let mut buf = [0u8; 64 * 1024];
        let mut captured = 0u64;
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    policy.source_failure(
                        &mut warnings,
                        format!(
                            "read error on {} ({e}), file may be truncated in archive",
                            pf.relative.display()
                        ),
                    )?;
                    break;
                }
            };
            captured += n as u64;
            if policy == ArchivePolicy::Strict {
                anyhow::ensure!(
                    captured <= pf.size,
                    "strict snapshot rejected: {} grew during read",
                    pf.relative.display()
                );
            }
            zip.write_all(&buf[..n])?;
        }
        if let Some(modified) = before {
            let handle = reader.get_ref().metadata()?;
            let named = fs::symlink_metadata(&pf.absolute)?;
            anyhow::ensure!(
                captured == pf.size
                    && handle.len() == pf.size
                    && named.is_file()
                    && named.len() == pf.size
                    && handle.modified()? == modified
                    && named.modified()? == modified,
                "strict snapshot rejected: {} changed during read (expected {} bytes, captured {})",
                pf.relative.display(),
                pf.size,
                captured
            );
        }
    }
    let file = zip.finish()?;
    if policy == ArchivePolicy::Strict {
        file.sync_all()?;
    }
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn an_existing_local_snapshot_is_never_truncated() {
        let dest = std::env::temp_dir().join(format!(
            "nyades-archive-no-clobber-{}.zip",
            crate::naming::unique_token().unwrap()
        ));
        fs::write(&dest, b"existing synthetic snapshot").unwrap();
        let result = write_zip_with_policy(
            &[],
            &[("_snapshot/TREE.txt", b"new")],
            &dest,
            ArchivePolicy::BestEffort,
        );
        let actual = fs::read(&dest).unwrap();
        fs::remove_file(&dest).unwrap();
        assert!(result.is_err(), "existing destination must be rejected");
        assert_eq!(actual, b"existing synthetic snapshot");
    }
}

#[cfg(test)]
mod strict_tests {
    use super::*;
    use std::{fs, path::PathBuf};
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "nyades-strict-synthetic-{}",
                crate::naming::unique_token().unwrap()
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn selected(&self, name: &str, bytes: &[u8]) -> PlannedFile {
            let absolute = self.0.join(name);
            fs::write(&absolute, bytes).unwrap();
            PlannedFile {
                absolute,
                relative: name.into(),
                size: bytes.len() as u64,
            }
        }
        fn dest(&self) -> PathBuf {
            self.0.join("complete.zip")
        }
        fn leftovers(&self) -> Vec<String> {
            fs::read_dir(&self.0)
                .unwrap()
                .map(|x| x.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|x| x.starts_with(".partial-snapshot-") || x == "complete.zip")
                .collect()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    const TREE: &[(&str, &[u8])] = &[("_snapshot/TREE.txt", b"selected fixture paths")];
    #[test]
    fn strict_missing_planned_file_fails_and_publishes_nothing() {
        let f = Fixture::new();
        let file = f.selected("gone.txt", b"abc");
        fs::remove_file(&file.absolute).unwrap();
        let r = write_zip_with_policy(&[file], TREE, &f.dest(), ArchivePolicy::Strict);
        assert!(r.is_err(), "strict missing input must reject the snapshot");
        assert!(f.leftovers().is_empty());
    }
    #[test]
    fn strict_truncated_selected_file_fails_instead_of_claiming_planned_size() {
        let f = Fixture::new();
        let file = f.selected("cut.txt", b"abcdef");
        fs::write(&file.absolute, b"abc").unwrap();
        let r = write_zip_with_policy(&[file], TREE, &f.dest(), ArchivePolicy::Strict);
        assert!(r.is_err(), "strict changed size must reject the snapshot");
        assert!(f.leftovers().is_empty());
    }
    #[test]
    fn strict_grown_selected_file_fails_instead_of_claiming_planned_size() {
        let f = Fixture::new();
        let file = f.selected("grown.txt", b"abc");
        fs::write(&file.absolute, b"abcdef").unwrap();
        let r = write_zip_with_policy(&[file], TREE, &f.dest(), ArchivePolicy::Strict);
        assert!(r.is_err(), "strict growth must reject the snapshot");
        assert!(f.leftovers().is_empty());
    }
    #[test]
    fn strict_duplicate_entry_cannot_leave_a_candidate_zip() {
        let f = Fixture::new();
        let a = f.selected("one.txt", b"first");
        let mut b = f.selected("two.txt", b"second");
        b.relative = a.relative.clone();
        let r = write_zip_with_policy(&[a, b], TREE, &f.dest(), ArchivePolicy::Strict);
        assert!(r.is_err(), "strict duplicate must reject the snapshot");
        assert!(f.leftovers().is_empty());
    }
    #[test]
    fn strict_valid_zip_keeps_selected_contents_and_no_partial_staging() {
        let f = Fixture::new();
        let file = f.selected("good.txt", b"exact bytes");
        assert!(
            write_zip_with_policy(&[file], TREE, &f.dest(), ArchivePolicy::Strict)
                .unwrap()
                .is_empty()
        );
        let mut zip = zip::ZipArchive::new(File::open(f.dest()).unwrap()).unwrap();
        let mut buf = Vec::new();
        zip.by_name("good.txt")
            .unwrap()
            .read_to_end(&mut buf)
            .unwrap();
        assert_eq!(buf, b"exact bytes");
        assert_eq!(f.leftovers(), vec!["complete.zip"]);
    }
    #[test]
    fn strict_existing_destination_is_not_replaced() {
        let f = Fixture::new();
        let file = f.selected("new.txt", b"new");
        fs::write(f.dest(), b"prior archive").unwrap();
        assert!(write_zip_with_policy(&[file], TREE, &f.dest(), ArchivePolicy::Strict).is_err());
        assert_eq!(fs::read(f.dest()).unwrap(), b"prior archive");
        assert_eq!(f.leftovers(), vec!["complete.zip"]);
    }
    #[test]
    fn best_effort_missing_selected_file_remains_a_warning() {
        let f = Fixture::new();
        let gone = f.selected("gone.txt", b"delete me");
        let good = f.selected("good.txt", b"actual good bytes");
        fs::remove_file(&gone.absolute).unwrap();
        let w = write_zip_with_policy(&[gone, good], TREE, &f.dest(), ArchivePolicy::BestEffort)
            .unwrap();
        assert_eq!(w.len(), 1);
        let z = zip::ZipArchive::new(File::open(f.dest()).unwrap()).unwrap();
        assert_eq!(z.len(), 2);
    }
}
