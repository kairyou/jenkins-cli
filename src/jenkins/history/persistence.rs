use super::{job_url_belongs_to_scope, urls_match_exact, History, HistoryEntry, HISTORY_FILE};
use crate::config::{ensure_data_dir, DATA_DIR_NAME};
use crate::i18n::macros::t;
use crate::migrations::{migrate_history_unlocked, plan_history_upgrade_from_table, CURRENT_HISTORY_VERSION};
use crate::persistence::lock::FileLock;
use crate::persistence::{
    atomic_write_file, create_file_if_absent, format_toml_parse_error, path_exists, read_regular_file_to_string,
    CreateOutcome,
};
use crate::utils::current_timestamp;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HistoryRunReceipt {
    pub(crate) job_url: String,
    pub(crate) name: String,
    pub(crate) run_id: String,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub(super) struct HistoryFile {
    pub(super) entries: Vec<HistoryEntryFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) version: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub(super) struct HistoryEntryFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) run_id: Option<String>,
    #[serde(flatten)]
    pub(super) entry: HistoryEntry,
}

impl HistoryEntryFile {
    fn matches(&self, job_url: &str, name: &str) -> bool {
        urls_match_exact(&self.entry.job_url, job_url) && self.entry.name == name
    }
}

impl HistoryFile {
    fn from_public_entries(entries: &[HistoryEntry]) -> Self {
        Self {
            entries: entries
                .iter()
                .cloned()
                .map(|entry| HistoryEntryFile { run_id: None, entry })
                .collect(),
            version: Some(CURRENT_HISTORY_VERSION),
        }
    }

    pub(super) fn into_public_entries(self) -> Vec<HistoryEntry> {
        self.entries.into_iter().map(|e| e.entry).collect()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HistoryTableInspection {
    pub(crate) version: Option<u64>,
    pub(crate) has_legacy_user_params: bool,
}

/// Inspect a parsed TOML root table once for version, entries array shape, and legacy `user_params`.
pub(crate) fn inspect_history_toml_table(path: &Path, table: &toml::Table) -> Result<HistoryTableInspection> {
    let version = match table.get("version") {
        None => None,
        Some(toml::Value::Integer(v)) if *v >= 0 => Some(*v as u64),
        Some(_) => bail!("Invalid history file version in {}", path.display()),
    };

    if let Some(v) = version {
        if v > CURRENT_HISTORY_VERSION as u64 {
            bail!(
                "Unsupported history file version {} in {} (max supported: {})",
                v,
                path.display(),
                CURRENT_HISTORY_VERSION
            );
        }
    }

    let Some(entries) = table.get("entries").and_then(toml::Value::as_array) else {
        bail!(
            "Invalid history format in {}: missing or non-array entries",
            path.display()
        );
    };

    let mut has_legacy_user_params = false;
    for entry in entries {
        let Some(entry_table) = entry.as_table() else {
            bail!("Invalid history entry in {}: expected table", path.display());
        };
        let has_params = entry_table.contains_key("params");
        let has_user_params = entry_table.contains_key("user_params");
        if has_params && has_user_params {
            bail!(
                "Invalid history entry in {}: cannot contain both params and user_params",
                path.display()
            );
        }
        if has_user_params {
            has_legacy_user_params = true;
        }
    }

    Ok(HistoryTableInspection {
        version,
        has_legacy_user_params,
    })
}

/// Deserialize an already-inspected TOML table into `HistoryFile`, enforcing current v1 constraints.
fn parse_history_file_from_table(
    path: &Path,
    raw_content: &str,
    table: toml::Table,
    inspection: HistoryTableInspection,
) -> Result<HistoryFile> {
    if inspection.version == Some(0) {
        bail!(
            "Unsupported legacy v0 history format in {}; refusing to overwrite",
            path.display()
        );
    }
    if inspection.has_legacy_user_params {
        bail!(
            "Unsupported legacy user_params in history {}; refusing to overwrite",
            path.display()
        );
    }

    let mut file: HistoryFile = toml::Value::Table(table)
        .try_into()
        .map_err(|err| anyhow!(format_toml_parse_error(path, raw_content, &err)))?;
    file.version = file.version.or(Some(CURRENT_HISTORY_VERSION));
    Ok(file)
}

/// Parse and strictly validate a v1 (or empty/unversioned-v1) history TOML document in a single pass.
pub(super) fn parse_strict_history_file(path: &Path, raw_content: &str) -> Result<HistoryFile> {
    if raw_content.trim().is_empty() {
        return Ok(HistoryFile {
            entries: vec![],
            version: Some(CURRENT_HISTORY_VERSION),
        });
    }

    let table: toml::Table =
        toml::from_str(raw_content).map_err(|err| anyhow!(format_toml_parse_error(path, raw_content, &err)))?;
    let inspection = inspect_history_toml_table(path, &table)?;
    parse_history_file_from_table(path, raw_content, table, inspection)
}

pub(crate) fn validate_history_table_v1(
    path: &Path,
    raw_content: &str,
    table: toml::Table,
    inspection: HistoryTableInspection,
) -> Result<()> {
    let _ = parse_history_file_from_table(path, raw_content, table, inspection)?;
    Ok(())
}

pub(crate) fn validate_history_v1_toml(path: &Path, raw_content: &str) -> Result<()> {
    let _ = parse_strict_history_file(path, raw_content)?;
    Ok(())
}

/// Fast lock-free startup check: returns `Ok(Some(HistoryFile))` when `history_path` is already
/// valid v1 (or empty with no legacy sources), `Ok(None)` when locked migration/creation/conflict
/// handling is required, or `Err` immediately when the file is unreadable/corrupt/unsupported.
pub(super) fn try_load_ready_history_without_lock(
    history_path: &Path,
    yaml_path: &Path,
    old_toml_path: &Path,
) -> Result<Option<HistoryFile>> {
    if !path_exists(history_path)? {
        return Ok(None);
    }

    let content = read_regular_file_to_string(history_path)
        .with_context(|| format!("Failed to read history file {}", history_path.display()))?;

    if content.trim().is_empty() {
        if path_exists(yaml_path)? || path_exists(old_toml_path)? {
            return Ok(None);
        }
        return Ok(Some(HistoryFile {
            entries: vec![],
            version: Some(CURRENT_HISTORY_VERSION),
        }));
    }

    let table: toml::Table =
        toml::from_str(&content).map_err(|err| anyhow!(format_toml_parse_error(history_path, &content, &err)))?;
    let inspection = inspect_history_toml_table(history_path, &table)?;

    if inspection.version == Some(CURRENT_HISTORY_VERSION as u64) {
        return parse_history_file_from_table(history_path, &content, table, inspection).map(Some);
    }
    if inspection.version.is_none() && !inspection.has_legacy_user_params {
        if let Ok(file) = parse_history_file_from_table(history_path, &content, table.clone(), inspection) {
            return Ok(Some(file));
        }
    }

    // Distinguish upgradeable legacy formats (which need the lock) from corrupt/unsupported v1 files
    // (which fail fast without creating a lock file).
    let _ = plan_history_upgrade_from_table(history_path, &content, table, inspection)?;
    Ok(None)
}

pub(crate) fn is_history_ready_without_lock(
    history_path: &Path,
    yaml_path: &Path,
    old_toml_path: &Path,
) -> Result<bool> {
    Ok(try_load_ready_history_without_lock(history_path, yaml_path, old_toml_path)?.is_some())
}

fn check_empty_history_legacy_conflict(history_path: &Path) -> Result<()> {
    let Some(home_dir) = dirs::home_dir() else {
        return Ok(());
    };
    let default_history_path = home_dir.join(DATA_DIR_NAME).join(HISTORY_FILE);
    // Only the default store participates in migration from HOME.
    if history_path != default_history_path {
        return Ok(());
    }

    let yaml_path = home_dir.join(".jenkins_history.yaml");
    let old_toml_path = home_dir.join(".jenkins_history.toml");
    if path_exists(&yaml_path)? || path_exists(&old_toml_path)? {
        bail!(
            "Empty {} coexists with legacy history file; refusing to overwrite or ignore legacy data",
            history_path.display()
        );
    }
    Ok(())
}

fn generate_run_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| anyhow!("Failed to generate build run identifier"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn write_history_file(path: &Path, file: &HistoryFile) -> Result<()> {
    let content = toml::to_string(file).context("Failed to serialize history")?;
    atomic_write_file(path, content.as_bytes())
}

impl History {
    pub(super) fn open_default_history() -> Result<Self> {
        let data_dir = ensure_data_dir()?;
        let file_path = data_dir.join(HISTORY_FILE);
        let home_dir = dirs::home_dir().ok_or_else(|| anyhow!(t!("get-home-dir-failed")))?;
        let yaml_path = home_dir.join(".jenkins_history.yaml");
        let old_toml_path = home_dir.join(".jenkins_history.toml");

        // Fast lock-free single-parse path when `history.toml` is already valid v1 (or empty without legacy).
        if let Some(file_history) = try_load_ready_history_without_lock(&file_path, &yaml_path, &old_toml_path)? {
            return Ok(Self {
                version: file_history.version.or(Some(CURRENT_HISTORY_VERSION)),
                entries: file_history.into_public_entries(),
                file_path,
            });
        }

        // Migration, in-place upgrade, conflict check, or initial file creation runs inside one lock.
        let _lock = FileLock::acquire(&file_path)?;
        migrate_history_unlocked(&file_path, &yaml_path, &old_toml_path)?;

        if create_file_if_absent(&file_path, b"")? == CreateOutcome::Created {
            println!("Creating history file: {:?}", file_path);
        }
        let mut history = Self {
            entries: vec![],
            version: Some(CURRENT_HISTORY_VERSION),
            file_path,
        };
        history.load_history()?;
        Ok(history)
    }

    pub(super) fn load_from_disk(&mut self) -> Result<()> {
        let content = read_regular_file_to_string(&self.file_path)
            .with_context(|| format!("Failed to read history file {}", self.file_path.display()))?;
        let file_history = parse_strict_history_file(&self.file_path, &content)?;
        self.version = file_history.version.or(Some(CURRENT_HISTORY_VERSION));
        self.entries = file_history.into_public_entries();
        Ok(())
    }

    pub(super) fn save_full_locked(&self) -> Result<()> {
        let _lock = FileLock::acquire(&self.file_path)?;
        let content = toml::to_string(self).context("Failed to serialize history")?;
        atomic_write_file(&self.file_path, content.as_bytes())
    }

    fn reload_for_mutation_locked(&self, allow_uninitialized_create: bool) -> Result<HistoryFile> {
        if !path_exists(&self.file_path)? {
            if allow_uninitialized_create && self.version.is_none() {
                return Ok(HistoryFile::from_public_entries(&self.entries));
            }
            bail!(
                "History file {} is missing on disk; refusing to overwrite from stale snapshot",
                self.file_path.display()
            );
        }

        let content = read_regular_file_to_string(&self.file_path)
            .with_context(|| format!("Failed to read history file {}", self.file_path.display()))?;
        if content.trim().is_empty() {
            check_empty_history_legacy_conflict(&self.file_path)?;
        }
        parse_strict_history_file(&self.file_path, &content)
    }

    pub(super) fn upsert_entry_locked(&mut self, entry: &mut HistoryEntry, run_id: Option<String>) -> Result<()> {
        let _lock = FileLock::acquire(&self.file_path)?;
        let mut file = self.reload_for_mutation_locked(true)?;
        let mut recorded = entry.clone();
        let created_at = current_timestamp();
        recorded.created_at = Some(created_at);
        let new_file_entry = HistoryEntryFile {
            run_id,
            entry: recorded,
        };
        if let Some(existing_entry) = file.entries.iter_mut().find(|e| e.matches(&entry.job_url, &entry.name)) {
            *existing_entry = new_file_entry;
        } else {
            file.entries.push(new_file_entry);
        }
        file.version = Some(CURRENT_HISTORY_VERSION);

        write_history_file(&self.file_path, &file)?;
        entry.created_at = Some(created_at);
        self.entries = file.into_public_entries();
        self.version = Some(CURRENT_HISTORY_VERSION);
        Ok(())
    }

    /// Record build start parameters with a fresh 128-bit `run_id`, returning a receipt for
    /// matching `completed_at` updates once this specific build finishes.
    pub(crate) fn record_build_start(&mut self, entry: &mut HistoryEntry) -> Result<HistoryRunReceipt> {
        let run_id = generate_run_id()?;
        self.upsert_entry_locked(entry, Some(run_id.clone()))?;
        Ok(HistoryRunReceipt {
            job_url: entry.job_url.clone(),
            name: entry.name.clone(),
            run_id,
        })
    }

    /// Update `completed_at` only if the on-disk entry for this Job still carries the exact
    /// `run_id` from `receipt`. Returns `Ok(true)` if updated, `Ok(false)` if superseded/skipped.
    pub(crate) fn record_build_completed(&mut self, receipt: &HistoryRunReceipt, completed_at: i64) -> Result<bool> {
        let _lock = FileLock::acquire(&self.file_path)?;
        let mut file = self.reload_for_mutation_locked(false)?;

        let mut updated = false;
        if let Some(existing) = file
            .entries
            .iter_mut()
            .find(|e| e.matches(&receipt.job_url, &receipt.name))
        {
            if existing.run_id.as_deref() == Some(receipt.run_id.as_str()) {
                existing.entry.completed_at = Some(completed_at);
                updated = true;
            }
        }

        if updated {
            file.version = Some(CURRENT_HISTORY_VERSION);
            write_history_file(&self.file_path, &file)?;
        }

        self.entries = file.into_public_entries();
        self.version = Some(CURRENT_HISTORY_VERSION);
        Ok(updated)
    }

    pub(super) fn update_field_locked<F>(&mut self, info: &HistoryEntry, update_fn: F) -> Result<()>
    where
        F: FnOnce(&mut HistoryEntry),
    {
        let _lock = FileLock::acquire(&self.file_path)?;
        let mut file = self.reload_for_mutation_locked(true)?;
        let Some(existing) = file.entries.iter_mut().find(|e| e.matches(&info.job_url, &info.name)) else {
            bail!("Entry not found");
        };

        update_fn(&mut existing.entry);
        file.version = Some(CURRENT_HISTORY_VERSION);

        write_history_file(&self.file_path, &file)?;
        self.entries = file.into_public_entries();
        self.version = Some(CURRENT_HISTORY_VERSION);
        Ok(())
    }

    pub(super) fn cleanup_obsolete_projects_locked<T>(
        &mut self,
        existing_projects: &[T],
        base_url: &str,
    ) -> Result<Vec<String>>
    where
        T: AsRef<str>,
    {
        let _lock = FileLock::acquire(&self.file_path)?;
        let existed = path_exists(&self.file_path)?;
        let mut file = self.reload_for_mutation_locked(true)?;
        let set: HashSet<&str> = existing_projects.iter().map(|p| p.as_ref()).collect();
        let mut removed_names = Vec::new();
        file.entries.retain(|item| {
            let url_matches = job_url_belongs_to_scope(&item.entry.job_url, base_url);
            let keep = !url_matches || set.contains(item.entry.name.as_str());
            if !keep {
                removed_names.push(item.entry.name.clone());
            }
            keep
        });
        if !removed_names.is_empty() {
            file.version = Some(CURRENT_HISTORY_VERSION);
            write_history_file(&self.file_path, &file)?;
        }
        self.entries = file.into_public_entries();
        if existed || !removed_names.is_empty() {
            self.version = Some(CURRENT_HISTORY_VERSION);
        }
        Ok(removed_names)
    }
}
