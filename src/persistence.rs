pub(crate) mod lock;

use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreateOutcome {
    Created,
    AlreadyExists,
}

#[derive(Debug)]
struct ResolvedTarget {
    real_path: PathBuf,
    #[cfg(unix)]
    existing_mode: Option<u32>,
}

#[derive(Debug)]
pub(crate) struct WriteOutcome {
    pub(crate) parent_sync_error: Option<io::Error>,
}

#[derive(Debug)]
pub(crate) struct CreateResult {
    pub(crate) outcome: CreateOutcome,
    pub(crate) parent_sync_error: Option<io::Error>,
}

/// Ensure a private directory exists (mode `0700` when newly created on Unix).
/// Never broadens existing directory permissions and rejects non-directory paths.
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    match fs::metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                bail!("Path is not a directory: {}", dir.display());
            }
            return Ok(());
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to inspect directory {}", dir.display()));
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("Failed to create directory {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).with_context(|| format!("Failed to create directory {}", dir.display()))?;
    }
    Ok(())
}

/// Check whether any filesystem entry exists at `path` (including symlinks) while propagating
/// non-`NotFound` metadata errors (such as permission denied or non-directory parent).
pub(crate) fn path_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("Failed to inspect path {}", path.display())),
    }
}

/// Read a regular file (following valid symlinks) as UTF-8 text.
/// Refuses directories, FIFOs, sockets, device nodes, and dangling/looping symlinks before opening.
pub(crate) fn read_regular_file_to_string(path: &Path) -> Result<String> {
    let real_path = resolve_read_target(path)?;
    fs::read_to_string(&real_path).with_context(|| format!("Failed to read file {}", real_path.display()))
}

fn classify_toml_error_kind(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.contains("invalid type") || lower.contains("invalid value") {
        "invalid field type or value"
    } else if lower.contains("missing field") {
        "missing required field"
    } else if lower.contains("duplicate key") {
        "duplicate key"
    } else if lower.contains("unknown variant") || lower.contains("unknown field") {
        "unsupported field or value"
    } else {
        "invalid TOML syntax"
    }
}

/// Format a `toml::de::Error` with file path, sanitized error category, and 1-based line number
/// computed against the original untrimmed content (never echoing raw values or source snippets).
pub(crate) fn format_toml_parse_error(path: &Path, original_content: &str, err: &toml::de::Error) -> String {
    let line_suffix = err
        .span()
        .map(|span| {
            let offset = span.start.min(original_content.len());
            let mut end = offset;
            while end > 0 && !original_content.is_char_boundary(end) {
                end -= 1;
            }
            let line = original_content[..end].bytes().filter(|&b| b == b'\n').count() + 1;
            format!(" (line {line})")
        })
        .unwrap_or_default();
    format!(
        "Failed to parse {}: {}{}",
        path.display(),
        classify_toml_error_kind(err.message()),
        line_suffix
    )
}

/// Atomically create a new sensitive file only if no entry exists at `path` (non-overwriting).
/// Uses a same-directory `0600` temp file, flushes & fsyncs before `persist_noclobber`.
pub(crate) fn create_file_if_absent(path: &Path, content: &[u8]) -> Result<CreateOutcome> {
    let result = create_file_if_absent_with_outcome(path, content)?;
    if let Some(err) = result.parent_sync_error {
        log_parent_sync_warning(parent_dir(path), &err);
    }
    Ok(result.outcome)
}

/// Same as `create_file_if_absent`, returning any post-create parent directory sync error so
/// migration flows can preserve recovery copies when durability is uncertain.
pub(crate) fn create_file_if_absent_with_outcome(path: &Path, content: &[u8]) -> Result<CreateResult> {
    create_file_if_absent_with_sync(path, content, sync_parent_dir)
}

fn create_file_if_absent_with_sync<F>(path: &Path, content: &[u8], sync_dir: F) -> Result<CreateResult>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    if path_exists(path)? {
        return Ok(CreateResult {
            outcome: CreateOutcome::AlreadyExists,
            parent_sync_error: None,
        });
    }

    let parent = parent_dir(path);
    ensure_private_dir(parent)?;

    let mut tmp = create_temp_file(parent)?;
    write_temp_file(&mut tmp, content, path, None)?;

    match tmp.persist_noclobber(path) {
        Ok(_file) => {
            let parent_sync_error = sync_dir(parent).err();
            Ok(CreateResult {
                outcome: CreateOutcome::Created,
                parent_sync_error,
            })
        }
        Err(persist_err) if persist_err.error.kind() == ErrorKind::AlreadyExists => Ok(CreateResult {
            outcome: CreateOutcome::AlreadyExists,
            parent_sync_error: None,
        }),
        Err(persist_err) => Err(persist_err.error).with_context(|| format!("Failed to create file {}", path.display())),
    }
}

/// Atomically write `content` to `path` via a same-directory `0600` temporary file.
///
/// - Rejects non-regular files (directories, FIFOs, sockets, devices), read-only files,
///   and dangling or looping symlinks before touching disk.
/// - Preserves valid symlinks by atomically replacing the canonical target in its directory.
/// - Creates new files with Unix mode `0600` and explicitly restores existing permission bits
///   via `fchmod` before sync/persist so strict `umask` values (e.g. `077`) do not alter them.
/// - Distinguishes post-replace parent directory sync failures so callers never roll back an
///   already-committed file replacement.
pub(crate) fn atomic_write_file(path: &Path, content: &[u8]) -> Result<()> {
    let outcome = atomic_write_file_with_outcome(path, content)?;
    if let Some(err) = outcome.parent_sync_error {
        log_parent_sync_warning(parent_dir(path), &err);
    }
    Ok(())
}

pub(crate) fn atomic_write_file_with_outcome(path: &Path, content: &[u8]) -> Result<WriteOutcome> {
    atomic_write_file_with_sync(path, content, sync_parent_dir)
}

fn atomic_write_file_with_sync<F>(path: &Path, content: &[u8], sync_dir: F) -> Result<WriteOutcome>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    let target = resolve_write_target(path)?;
    let parent = parent_dir(&target.real_path);
    ensure_private_dir(parent)?;

    #[cfg(unix)]
    let existing_mode = target.existing_mode;
    #[cfg(not(unix))]
    let existing_mode: Option<u32> = None;

    let mut tmp = create_temp_file(parent)?;
    write_temp_file(&mut tmp, content, &target.real_path, existing_mode)?;

    tmp.persist(&target.real_path)
        .map_err(|persist_err| persist_err.error)
        .with_context(|| format!("Failed to atomically replace {}", target.real_path.display()))?;

    let parent_sync_error = sync_dir(parent).err();
    Ok(WriteOutcome { parent_sync_error })
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn is_read_only(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o200) == 0
    }
    #[cfg(not(unix))]
    {
        meta.permissions().readonly()
    }
}

fn resolve_read_target(path: &Path) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("Failed to inspect file {}", path.display()))?;
    let (real_path, target_meta) = if meta.file_type().is_symlink() {
        let canonical = fs::canonicalize(path).map_err(|err| {
            anyhow!(
                "Refusing to read unresolved or looping symlink {}: {}",
                path.display(),
                err
            )
        })?;
        let canonical_meta = fs::metadata(&canonical)
            .with_context(|| format!("Failed to inspect symlink target {}", canonical.display()))?;
        (canonical, canonical_meta)
    } else {
        (path.to_path_buf(), meta)
    };

    if !target_meta.is_file() {
        bail!("Refusing to read non-regular file {}", real_path.display());
    }
    Ok(real_path)
}

fn resolve_write_target(path: &Path) -> Result<ResolvedTarget> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(ResolvedTarget {
                real_path: path.to_path_buf(),
                #[cfg(unix)]
                existing_mode: None,
            });
        }
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to inspect target {}", path.display()));
        }
    };

    let (real_path, target_meta) = if meta.file_type().is_symlink() {
        let canonical = fs::canonicalize(path).map_err(|err| {
            anyhow!(
                "Refusing to replace unresolved or looping symlink {}: {}",
                path.display(),
                err
            )
        })?;
        let canonical_meta = fs::metadata(&canonical)
            .with_context(|| format!("Failed to inspect symlink target {}", canonical.display()))?;
        (canonical, canonical_meta)
    } else {
        (path.to_path_buf(), meta)
    };

    if !target_meta.is_file() {
        bail!("Refusing to replace non-regular file {}", real_path.display());
    }
    if is_read_only(&target_meta) {
        bail!("Refusing to replace read-only file {}", real_path.display());
    }

    #[cfg(unix)]
    let existing_mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(target_meta.permissions().mode() & 0o777)
    };

    Ok(ResolvedTarget {
        real_path,
        #[cfg(unix)]
        existing_mode,
    })
}

fn create_temp_file(parent: &Path) -> Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".jenkins-cli-tmp-");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Always create temporary files with owner-only `0600` before writing sensitive data.
        builder.permissions(fs::Permissions::from_mode(0o600));
    }

    builder
        .tempfile_in(parent)
        .with_context(|| format!("Failed to create temporary file in {}", parent.display()))
}

fn write_temp_file(
    tmp: &mut tempfile::NamedTempFile,
    content: &[u8],
    target: &Path,
    existing_mode: Option<u32>,
) -> Result<()> {
    let file = tmp.as_file_mut();
    file.write_all(content)
        .with_context(|| format!("Failed to write temporary content for {}", target.display()))?;
    file.flush()
        .with_context(|| format!("Failed to flush temporary content for {}", target.display()))?;

    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::PermissionsExt;
        // Restore existing mode explicitly via fchmod so process umask (e.g. 077) does not alter it.
        file.set_permissions(fs::Permissions::from_mode(mode))
            .with_context(|| format!("Failed to restore file permissions for {}", target.display()))?;
    }
    #[cfg(not(unix))]
    let _ = existing_mode;

    file.sync_all()
        .with_context(|| format!("Failed to sync temporary content for {}", target.display()))?;
    Ok(())
}

fn sync_parent_dir(parent: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(parent)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
        Ok(())
    }
}

fn log_parent_sync_warning(parent: &Path, err: &io::Error) {
    if crate::utils::debug_enabled() {
        crate::utils::debug_line(&format!(
            "[debug] persistence: parent dir sync failed for {}: {}",
            parent.display(),
            err
        ));
    }
}

#[cfg(test)]
mod tests;
