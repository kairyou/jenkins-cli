use super::{ensure_private_dir, parent_dir, path_exists, resolve_read_target};
use anyhow::{anyhow, bail, Context, Result};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(1);
const INITIAL_BACKOFF: Duration = Duration::from_millis(5);
const MAX_BACKOFF: Duration = Duration::from_millis(50);

/// RAII guard for a cross-process exclusive advisory/mandatory sidecar file lock.
///
/// The sidecar lock file is intentionally kept on disk (never truncated or deleted) so
/// concurrent waiters always coordinate on the same inode.
#[derive(Debug)]
pub(crate) struct FileLock {
    file: File,
}

impl FileLock {
    pub(crate) fn acquire(target_path: &Path) -> Result<Self> {
        Self::acquire_with_timeout(target_path, DEFAULT_LOCK_TIMEOUT)
    }

    fn acquire_with_timeout(target_path: &Path, timeout: Duration) -> Result<Self> {
        let lock_path = derive_lock_path(target_path)?;
        let file = open_lock_file(&lock_path)?;
        Self::lock_open_file(target_path, &lock_path, file, timeout)
    }

    fn lock_open_file(target_path: &Path, lock_path: &Path, file: File, timeout: Duration) -> Result<Self> {
        let start = Instant::now();
        let mut backoff = INITIAL_BACKOFF;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    let guard = Self { file };
                    verify_acquired_lock(target_path, lock_path, &guard.file)?;
                    return Ok(guard);
                }
                Err(TryLockError::WouldBlock) => {
                    let remaining = timeout.saturating_sub(start.elapsed());
                    if remaining.is_zero() {
                        bail!("Timed out waiting for lock on {}", target_path.display());
                    }
                    std::thread::sleep(backoff.min(remaining));
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(TryLockError::Error(err)) => {
                    bail!(
                        "Failed to acquire file lock for {} ({:?})",
                        target_path.display(),
                        err.kind()
                    );
                }
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Re-verify after acquiring the lock that `target_path` still maps to `lock_path` and that
/// `lock_path` on disk still refers to the exact single-link regular file held by `file`.
fn verify_acquired_lock(target_path: &Path, expected_lock_path: &Path, file: &File) -> Result<()> {
    let current_lock_path = derive_lock_path(target_path)?;
    if current_lock_path != expected_lock_path {
        bail!(
            "Lock target {} changed while waiting for lock; refusing to write",
            target_path.display()
        );
    }

    let path_meta = fs::symlink_metadata(expected_lock_path).map_err(|err| {
        anyhow!(
            "Lock file {} disappeared or became unreadable while waiting for lock ({:?})",
            expected_lock_path.display(),
            err.kind()
        )
    })?;
    if path_meta.file_type().is_symlink() || !path_meta.is_file() {
        bail!(
            "Lock file {} became non-regular while waiting for lock; refusing to write",
            expected_lock_path.display()
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let fd_meta = file
            .metadata()
            .with_context(|| format!("Failed to inspect locked file handle {}", expected_lock_path.display()))?;
        if !fd_meta.is_file()
            || fd_meta.nlink() != 1
            || path_meta.nlink() != 1
            || fd_meta.dev() != path_meta.dev()
            || fd_meta.ino() != path_meta.ino()
        {
            bail!(
                "Lock file {} was replaced, unlinked, or hard-linked while waiting for lock; refusing to write",
                expected_lock_path.display()
            );
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }

    Ok(())
}

/// Derive a canonical sidecar lock path (`<real_dir>/.<real_name>.lock`, or `<real_name>.lock`
/// when `<real_name>` already begins with `.`) so different path aliases or symlinks pointing to
/// the same real target always coordinate on the same lock file.
pub(crate) fn derive_lock_path(target_path: &Path) -> Result<PathBuf> {
    let target = if path_exists(target_path)? {
        resolve_read_target(target_path)?
    } else {
        ensure_private_dir(parent_dir(target_path))?;
        target_path.to_path_buf()
    };
    let real_dir = fs::canonicalize(parent_dir(&target))
        .with_context(|| format!("Failed to resolve directory for {}", target_path.display()))?;
    let name = target
        .file_name()
        .ok_or_else(|| anyhow!("Invalid lock target path {}", target_path.display()))?;
    let mut lock_name = OsString::new();
    if !name.as_encoded_bytes().starts_with(b".") {
        lock_name.push(".");
    }
    lock_name.push(name);
    lock_name.push(".lock");
    Ok(real_dir.join(lock_name))
}

fn open_lock_file(lock_path: &Path) -> Result<File> {
    match fs::symlink_metadata(lock_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("Refusing to use symlink lock file {}", lock_path.display());
            }
            if !meta.is_file() {
                bail!("Refusing to use non-regular lock file {}", lock_path.display());
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to inspect lock file {}", lock_path.display()));
        }
    }

    let mut options = OpenOptions::new();
    // Never truncate the lock file.
    options.read(true).write(true).create(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }

    let file = options
        .open(lock_path)
        .with_context(|| format!("Failed to open lock file {}", lock_path.display()))?;

    let meta = file
        .metadata()
        .with_context(|| format!("Failed to inspect opened lock file {}", lock_path.display()))?;
    if !meta.is_file() {
        bail!("Refusing to use non-regular lock file {}", lock_path.display());
    }

    Ok(file)
}

#[cfg(test)]
mod tests;
