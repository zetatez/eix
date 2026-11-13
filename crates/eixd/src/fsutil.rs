//! Crash-safe file replacement.
//!
//! A write that is interrupted halfway leaves a truncated file behind. Tools
//! that change the workspace (patches, writes, snapshot restores) instead
//! write a sibling temp file, flush it, and rename it over the target, so a
//! reader always sees either the old bytes or the new bytes.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    // Keep the temp file in the same directory: `rename` is only atomic within
    // one filesystem, and a target in /tmp could be on another mount.
    path.with_file_name(format!(".{name}.eix-{}-{counter}.tmp", std::process::id()))
}

/// Carry the target's mode over to the replacement, so `rename` does not
/// silently reset permissions on an existing script or config file.
fn preserve_permissions(path: &Path, temp: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(temp, meta.permissions());
    }
}

fn cleanup(temp: &Path, result: io::Result<()>) -> io::Result<()> {
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

/// Replace `path` with `bytes` atomically.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;

    let temp = temp_path(path);
    let result = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        preserve_permissions(path, &temp);
        std::fs::rename(&temp, path)
    })();
    cleanup(&temp, result)
}

/// Non-blocking variant of [`write_atomic`] for daemon write paths.
pub async fn write_atomic_async(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let temp = temp_path(path);
    let result = async {
        let mut file = tokio::fs::File::create(&temp).await?;
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        preserve_permissions(path, &temp);
        tokio::fs::rename(&temp, path).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eix-fsutil-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn replaces_content_in_place() {
        let dir = temp_dir("replace");
        let path = dir.join("file.txt");
        std::fs::write(&path, "old").unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creates_a_missing_file() {
        let dir = temp_dir("create");
        let path = dir.join("new.txt");
        write_atomic(&path, b"hello").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_existing_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("mode");
        let path = dir.join("script.sh");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_atomic(&path, b"#!/bin/sh\necho hi\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn async_replace_cleans_up_on_failure() {
        let dir = temp_dir("async-fail");
        let path = dir.join("missing").join("file.txt");
        assert!(write_atomic_async(&path, b"x").await.is_err());
        // No stray temp file in the parent that does exist.
        let strays = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".eix-"))
            .count();
        assert_eq!(strays, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
