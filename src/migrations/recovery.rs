use crate::persistence::{
    atomic_write_file_with_outcome, create_file_if_absent_with_outcome, path_exists, read_regular_file_to_string,
    CreateOutcome,
};
use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

struct MigrationBackup {
    path: PathBuf,
    parent_sync_uncertain: bool,
}

pub(super) fn backup_path_for(source: &Path) -> PathBuf {
    let mut os = source.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

/// A public migration helper can be given an arbitrary target. Check the parent
/// directories before creating either file, even when the target does not exist yet.
fn check_backup_destination(backup: &Path, target: &Path) -> Result<()> {
    let (Some(name), Some(target_name)) = (backup.file_name(), target.file_name()) else {
        return Ok(());
    };
    // Reserve case variants of the backup name on case-insensitive volumes too.
    if !name.eq_ignore_ascii_case(target_name) {
        return Ok(());
    }
    let parent = |path: &Path| {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::canonicalize(dir).with_context(|| format!("Failed to resolve directory {}", dir.display()))
    };
    if parent(backup)? == parent(target)? {
        bail!(
            "Migration target {} coincides with backup path {}",
            target.display(),
            backup.display()
        );
    }
    Ok(())
}

/// An interrupted migration can only reuse a separate regular file with the exact original bytes.
fn verify_existing_backup(backup: &Path, source: &Path, target: &Path, original: &[u8]) -> Result<()> {
    let meta =
        fs::symlink_metadata(backup).with_context(|| format!("Failed to inspect backup {}", backup.display()))?;
    if !meta.is_file() {
        bail!("Refusing to use symlink or non-regular backup {}", backup.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            bail!("Backup {} must be an independent copy", backup.display());
        }
    }
    // The source itself may be a symlink to the backup, including during an in-place upgrade.
    let canonical =
        fs::canonicalize(backup).with_context(|| format!("Failed to resolve backup {}", backup.display()))?;
    for path in [source, target] {
        if path == target && path != source && !path_exists(path)? {
            continue;
        }
        let resolved =
            fs::canonicalize(path).with_context(|| format!("Failed to resolve migration path {}", path.display()))?;
        if canonical == resolved {
            bail!(
                "Refusing to use backup {} that aliases {}",
                backup.display(),
                path.display()
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let other =
                fs::metadata(path).with_context(|| format!("Failed to inspect migration path {}", path.display()))?;
            if meta.dev() == other.dev() && meta.ino() == other.ino() {
                bail!("Backup {} must be independent of {}", backup.display(), path.display());
            }
        }
    }
    let bytes = fs::read(backup).with_context(|| format!("Failed to read backup {}", backup.display()))?;
    if bytes != original {
        bail!(
            "Existing backup {} differs from {}; refusing to overwrite",
            backup.display(),
            source.display()
        );
    }
    Ok(())
}

fn prepare_backup(source: &Path, target: &Path, original: &[u8]) -> Result<MigrationBackup> {
    let path = backup_path_for(source);
    check_backup_destination(&path, target)?;
    let result = create_file_if_absent_with_outcome(&path, original)?;
    if result.outcome == CreateOutcome::AlreadyExists {
        verify_existing_backup(&path, source, target, original)?;
    }
    Ok(MigrationBackup {
        path,
        parent_sync_uncertain: result.parent_sync_error.is_some(),
    })
}

pub(super) fn finalize_cross_file_cleanup<F>(
    source_path: &Path,
    target_path: &Path,
    backup_path: &Path,
    source_bytes: &[u8],
    sync_uncertain: bool,
    remove_source: F,
) -> Option<String>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    let warning = |reason: &str| {
        Some(format!(
            "Warning: migrated {} to {}, but {reason}. Retained {} for recovery.",
            source_path.display(),
            target_path.display(),
            backup_path.display()
        ))
    };
    if sync_uncertain {
        return warning("directory sync could not be confirmed, so the source was retained");
    }
    match path_exists(source_path) {
        Ok(false) => return None,
        Err(_) => return warning("the source could not be verified before cleanup"),
        Ok(true) => {}
    }
    match read_regular_file_to_string(source_path) {
        Ok(current) if current.as_bytes() == source_bytes => {}
        Ok(_) => return warning("the source changed before cleanup and was retained"),
        Err(_) => return warning("the source could not be read before cleanup and was retained"),
    }
    match remove_source(source_path) {
        Ok(()) => None,
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => warning(&format!("failed to remove legacy source ({:?})", err.kind())),
    }
}

pub(super) fn commit_cross_file_migration(
    source_path: &Path,
    target_path: &Path,
    source_bytes: &[u8],
    target_bytes: &[u8],
) -> Result<()> {
    let backup = prepare_backup(source_path, target_path, source_bytes)?;

    let target_res = create_file_if_absent_with_outcome(target_path, target_bytes)?;
    if target_res.outcome == CreateOutcome::AlreadyExists {
        bail!(
            "Migration target {} already exists; refusing to overwrite (kept {} and backup {})",
            target_path.display(),
            source_path.display(),
            backup.path.display()
        );
    }

    // Target is now committed on disk; never roll it back from here on.
    let sync_uncertain = backup.parent_sync_uncertain || target_res.parent_sync_error.is_some();
    if let Some(warning) = finalize_cross_file_cleanup(
        source_path,
        target_path,
        &backup.path,
        source_bytes,
        sync_uncertain,
        |path| fs::remove_file(path),
    ) {
        eprintln!("{warning}");
    }

    Ok(())
}

pub(super) fn verify_in_place_source_unchanged(
    history_path: &Path,
    backup_path: &Path,
    source_bytes: &[u8],
) -> Result<()> {
    let current = read_regular_file_to_string(history_path)
        .with_context(|| format!("Failed to re-read {} before upgrade", history_path.display()))?;
    if current.as_bytes() != source_bytes {
        bail!(
            "History file {} changed before in-place upgrade; refusing to overwrite (kept backup {})",
            history_path.display(),
            backup_path.display()
        );
    }
    Ok(())
}

pub(super) fn format_in_place_sync_warning(history_path: &Path, backup_path: &Path) -> String {
    format!(
        "Warning: upgraded {} in place, but directory sync could not be confirmed; kept backup {} for recovery.",
        history_path.display(),
        backup_path.display()
    )
}

pub(super) fn commit_in_place_upgrade(history_path: &Path, source_bytes: &[u8], upgraded_bytes: &[u8]) -> Result<()> {
    let backup = prepare_backup(history_path, history_path, source_bytes)?;
    verify_in_place_source_unchanged(history_path, &backup.path, source_bytes)?;

    let write_res =
        atomic_write_file_with_outcome(history_path, upgraded_bytes).context("Failed to write migrated history")?;
    if backup.parent_sync_uncertain || write_res.parent_sync_error.is_some() {
        eprintln!("{}", format_in_place_sync_warning(history_path, &backup.path));
    }

    Ok(())
}
