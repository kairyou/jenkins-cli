use super::{JobPresetIdentity, JobPresets, ParameterPreset, PresetStore, CURRENT_PRESETS_VERSION, PRESETS_FILE};
use crate::config::ensure_data_dir;
use crate::constants::ParamType;
use crate::jenkins::ParamInfo;
use crate::persistence::lock::FileLock;
use crate::persistence::{
    atomic_write_file, create_file_if_absent, format_toml_parse_error, path_exists, read_regular_file_to_string,
};
use crate::utils::{self, current_timestamp};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// Normalized snapshot of a selected preset's authored identity and content.
///
/// Compares `(service_url, job_url, exact raw name, created_at, description, key -> (value, is_password))`,
/// ignoring parameter key order, non-password parameter types (v1/v2 normalization), Jenkins-merged
/// defaults, `updated_at`, and `last_used_at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PresetSnapshot {
    pub(crate) service_url: String,
    pub(crate) job_url: String,
    pub(crate) name: String,
    pub(crate) created_at: Option<i64>,
    pub(crate) description: Option<String>,
    pub(crate) normalized_params: BTreeMap<String, (String, bool)>,
}

impl PresetSnapshot {
    pub(crate) fn from_preset(identity: &JobPresetIdentity, preset: &ParameterPreset) -> Self {
        let normalized_params = preset
            .params
            .iter()
            .map(|(k, info)| (k.clone(), (info.value.clone(), info.r#type == ParamType::Password)))
            .collect();
        Self {
            service_url: utils::simplify_url(&identity.service_url),
            job_url: utils::simplify_url(&identity.job_url),
            name: preset.name.clone(),
            created_at: preset.created_at,
            description: preset.description.clone(),
            normalized_params,
        }
    }

    fn matches_preset(&self, job: &JobPresets, preset: &ParameterPreset) -> bool {
        if utils::simplify_url(&job.service_url) != self.service_url
            || utils::simplify_url(&job.job_url) != self.job_url
            || preset.name != self.name
            || preset.created_at != self.created_at
            || preset.description != self.description
            || preset.params.len() != self.normalized_params.len()
        {
            return false;
        }
        preset.params.iter().all(|(k, info)| {
            self.normalized_params
                .get(k)
                .is_some_and(|(val, is_pwd)| *val == info.value && *is_pwd == (info.r#type == ParamType::Password))
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) enum PresetCreateOutcome {
    Created(ParameterPreset),
    AlreadyExists(ParameterPreset),
}

#[derive(Debug, Clone)]
pub(crate) enum PresetUpdateOutcome {
    Updated(ParameterPreset),
    ConflictModified { current: ParameterPreset },
    ConflictMissing,
}

#[derive(Debug, Clone)]
pub(crate) enum PresetDeleteOutcome {
    Deleted,
    ConflictModified { current: ParameterPreset },
    AlreadyMissing,
}

#[derive(Debug, Clone)]
pub(crate) enum PresetRenameOutcome {
    Renamed,
    ConflictModified { current: ParameterPreset },
    SourceMissing,
    TargetAlreadyExists,
}

fn parse_presets_jobs(path: &Path, raw_content: &str) -> Result<Vec<JobPresets>> {
    if raw_content.trim().is_empty() {
        return Ok(vec![]);
    }

    let file_store: PresetStore =
        toml::from_str(raw_content).map_err(|err| anyhow!(format_toml_parse_error(path, raw_content, &err)))?;
    if let Some(version) = file_store.version {
        if version > CURRENT_PRESETS_VERSION {
            bail!(
                "Unsupported presets file version {} in {} (max supported: {})",
                version,
                path.display(),
                CURRENT_PRESETS_VERSION
            );
        }
    }
    Ok(file_store.jobs)
}

fn read_and_validate_presets(path: &Path) -> Result<Vec<JobPresets>> {
    let content =
        read_regular_file_to_string(path).with_context(|| format!("Failed to read presets file {}", path.display()))?;
    parse_presets_jobs(path, &content)
}

fn write_presets_jobs(path: &Path, jobs: &[JobPresets]) -> Result<()> {
    let snapshot = PresetStore {
        jobs: jobs.to_vec(),
        file_path: path.to_path_buf(),
        version: Some(CURRENT_PRESETS_VERSION),
    };
    let content = toml::to_string(&snapshot).context("Failed to serialize presets")?;
    atomic_write_file(path, content.as_bytes())
}

fn ensure_job_in_list<'a>(jobs: &'a mut Vec<JobPresets>, identity: &JobPresetIdentity) -> &'a mut JobPresets {
    if let Some(idx) = jobs.iter().position(|job| PresetStore::matches_job(job, identity)) {
        let job = &mut jobs[idx];
        job.job_name = identity.job_name.clone();
        job.display_name = identity.display_name.clone();
        return job;
    }

    jobs.push(JobPresets {
        service_url: utils::simplify_url(&identity.service_url),
        job_url: utils::simplify_url(&identity.job_url),
        job_name: identity.job_name.clone(),
        display_name: identity.display_name.clone(),
        last_preset: None,
        presets: vec![],
    });

    jobs.last_mut().expect("just pushed job presets")
}

fn recompute_last_preset_after_removal(job: &mut JobPresets, removed_name: &str) {
    if job.last_preset.as_deref() == Some(removed_name) {
        job.last_preset = job
            .presets
            .iter()
            .max_by_key(|preset| {
                preset
                    .last_used_at
                    .or(preset.updated_at)
                    .or(preset.created_at)
                    .unwrap_or(0)
            })
            .map(|preset| preset.name.clone());
    }
}

impl PresetStore {
    pub(super) fn open_default_presets() -> Result<Self> {
        let data_dir = ensure_data_dir()?;
        let file_path = data_dir.join(PRESETS_FILE);

        // Normal read when `presets.toml` already exists stays lock-free (does not create `.presets.toml.lock`).
        if path_exists(&file_path)? {
            let mut store = Self {
                jobs: vec![],
                version: Some(CURRENT_PRESETS_VERSION),
                file_path,
            };
            store.load_presets()?;
            return Ok(store);
        }

        // First-time creation coordinates concurrent cold starts under `.presets.toml.lock`.
        let _lock = FileLock::acquire(&file_path)?;
        create_file_if_absent(&file_path, b"")?;

        let mut store = Self {
            jobs: vec![],
            version: Some(CURRENT_PRESETS_VERSION),
            file_path,
        };
        store.load_presets()?;
        Ok(store)
    }

    pub(super) fn load_from_disk(&mut self) -> Result<()> {
        self.jobs = read_and_validate_presets(&self.file_path)?;
        // Reading an older representation is supported; saving upgrades to v2 compact format.
        self.version = Some(CURRENT_PRESETS_VERSION);
        Ok(())
    }

    pub(super) fn save_full_locked(&self) -> Result<()> {
        let _lock = FileLock::acquire(&self.file_path)?;
        if path_exists(&self.file_path)? {
            // Refuse to overwrite an on-disk corrupt or unsupported future-version file.
            let _ = read_and_validate_presets(&self.file_path)?;
        }
        let content = toml::to_string(self).context("Failed to serialize presets")?;
        atomic_write_file(&self.file_path, content.as_bytes())
    }

    /// Shared locked reload -> mutate -> atomic write -> sync-memory pipeline.
    ///
    /// Only public `upsert_preset` sets `allow_initial_create = true`, and even then only when
    /// `self.jobs.is_empty()` and `self.file_path` does not exist yet (preserving direct empty
    /// struct-literal compatibility in library/tests such as `PresetStore { jobs: vec![], file_path,
    /// version: Some(2) }`). All CLI guarded operations and other mutations strictly require the
    /// presets file to exist on disk so a deleted file is never recreated from a stale snapshot.
    fn mutate_locked<R, F>(&mut self, allow_initial_create: bool, op: F) -> Result<R>
    where
        F: FnOnce(&mut Vec<JobPresets>) -> Result<(bool, R)>,
    {
        let _lock = FileLock::acquire(&self.file_path)?;
        let mut jobs = if path_exists(&self.file_path)? {
            read_and_validate_presets(&self.file_path)?
        } else if allow_initial_create && self.jobs.is_empty() {
            vec![]
        } else {
            bail!(
                "Presets file {} is missing on disk; refusing to overwrite from stale snapshot",
                self.file_path.display()
            );
        };

        let (dirty, result) = op(&mut jobs)?;
        if dirty {
            write_presets_jobs(&self.file_path, &jobs)?;
        }

        self.jobs = jobs;
        self.version = Some(CURRENT_PRESETS_VERSION);
        Ok(result)
    }

    pub(super) fn upsert_preset_locked(
        &mut self,
        identity: &JobPresetIdentity,
        preset_name: &str,
        params: HashMap<String, ParamInfo>,
    ) -> Result<()> {
        let name = preset_name.trim();
        if name.is_empty() {
            bail!("Preset name cannot be empty");
        }

        self.mutate_locked(true, |jobs| {
            let now = current_timestamp();
            let job = ensure_job_in_list(jobs, identity);
            job.last_preset = Some(name.to_string());

            if let Some(existing) = job.presets.iter_mut().find(|preset| preset.name == name) {
                existing.params = params;
                existing.updated_at = Some(now);
            } else {
                job.presets.push(ParameterPreset {
                    name: name.to_string(),
                    description: None,
                    params,
                    created_at: Some(now),
                    updated_at: Some(now),
                    last_used_at: None,
                });
            }
            Ok((true, ()))
        })
    }

    pub(crate) fn create_preset_if_absent(
        &mut self,
        identity: &JobPresetIdentity,
        preset_name: &str,
        params: HashMap<String, ParamInfo>,
    ) -> Result<PresetCreateOutcome> {
        let name = preset_name.trim();
        if name.is_empty() {
            bail!("Preset name cannot be empty");
        }

        self.mutate_locked(false, |jobs| {
            if let Some(existing) = jobs
                .iter()
                .find(|job| Self::matches_job(job, identity))
                .and_then(|job| job.presets.iter().find(|preset| preset.name == name))
                .cloned()
            {
                return Ok((false, PresetCreateOutcome::AlreadyExists(existing)));
            }

            let now = current_timestamp();
            let created = ParameterPreset {
                name: name.to_string(),
                description: None,
                params,
                created_at: Some(now),
                updated_at: Some(now),
                last_used_at: None,
            };
            let job = ensure_job_in_list(jobs, identity);
            job.last_preset = Some(name.to_string());
            job.presets.push(created.clone());
            Ok((true, PresetCreateOutcome::Created(created)))
        })
    }

    pub(crate) fn update_preset_if_unchanged(
        &mut self,
        identity: &JobPresetIdentity,
        expected: &PresetSnapshot,
        params: HashMap<String, ParamInfo>,
    ) -> Result<PresetUpdateOutcome> {
        self.mutate_locked(false, |jobs| {
            let Some(job) = jobs.iter_mut().find(|job| Self::matches_job(job, identity)) else {
                return Ok((false, PresetUpdateOutcome::ConflictMissing));
            };
            let Some(idx) = job.presets.iter().position(|preset| preset.name == expected.name) else {
                return Ok((false, PresetUpdateOutcome::ConflictMissing));
            };
            if !expected.matches_preset(job, &job.presets[idx]) {
                return Ok((
                    false,
                    PresetUpdateOutcome::ConflictModified {
                        current: job.presets[idx].clone(),
                    },
                ));
            }

            let now = current_timestamp();
            job.job_name = identity.job_name.clone();
            job.display_name = identity.display_name.clone();
            job.last_preset = Some(expected.name.clone());
            let existing = &mut job.presets[idx];
            existing.params = params;
            existing.updated_at = Some(now);
            let updated = existing.clone();
            Ok((true, PresetUpdateOutcome::Updated(updated)))
        })
    }

    pub(super) fn mark_preset_used_locked(&mut self, identity: &JobPresetIdentity, preset_name: &str) -> Result<()> {
        let name = preset_name.trim();
        self.mutate_locked(false, |jobs| {
            let now = current_timestamp();
            let mut changed = false;
            if let Some(job) = jobs.iter_mut().find(|job| Self::matches_job(job, identity)) {
                if let Some(preset) = job.presets.iter_mut().find(|preset| preset.name == name) {
                    job.last_preset = Some(name.to_string());
                    preset.last_used_at = Some(preset.last_used_at.unwrap_or(0).max(now));
                    changed = true;
                }
            }
            Ok((changed, ()))
        })
    }

    pub(crate) fn mark_preset_used_if_unchanged(
        &mut self,
        identity: &JobPresetIdentity,
        expected: &PresetSnapshot,
    ) -> Result<bool> {
        self.mutate_locked(false, |jobs| {
            let now = current_timestamp();
            let mut changed = false;
            if let Some(job) = jobs.iter_mut().find(|job| Self::matches_job(job, identity)) {
                if let Some(idx) = job.presets.iter().position(|preset| preset.name == expected.name) {
                    if expected.matches_preset(job, &job.presets[idx]) {
                        job.last_preset = Some(expected.name.clone());
                        let preset = &mut job.presets[idx];
                        preset.last_used_at = Some(preset.last_used_at.unwrap_or(0).max(now));
                        changed = true;
                    }
                }
            }
            Ok((changed, changed))
        })
    }

    pub(super) fn delete_preset_locked(&mut self, identity: &JobPresetIdentity, preset_name: &str) -> Result<bool> {
        let name = preset_name.trim();
        self.mutate_locked(false, |jobs| {
            let mut deleted = false;
            if let Some(job) = jobs.iter_mut().find(|job| Self::matches_job(job, identity)) {
                let before_len = job.presets.len();
                job.presets.retain(|preset| preset.name != name);
                if job.presets.len() != before_len {
                    recompute_last_preset_after_removal(job, name);
                    deleted = true;
                }
            }
            Ok((deleted, deleted))
        })
    }

    pub(crate) fn delete_preset_if_unchanged(
        &mut self,
        identity: &JobPresetIdentity,
        expected: &PresetSnapshot,
    ) -> Result<PresetDeleteOutcome> {
        self.mutate_locked(false, |jobs| {
            let Some(job) = jobs.iter_mut().find(|job| Self::matches_job(job, identity)) else {
                return Ok((false, PresetDeleteOutcome::AlreadyMissing));
            };
            let Some(idx) = job.presets.iter().position(|preset| preset.name == expected.name) else {
                return Ok((false, PresetDeleteOutcome::AlreadyMissing));
            };
            if !expected.matches_preset(job, &job.presets[idx]) {
                return Ok((
                    false,
                    PresetDeleteOutcome::ConflictModified {
                        current: job.presets[idx].clone(),
                    },
                ));
            }

            job.presets.remove(idx);
            recompute_last_preset_after_removal(job, &expected.name);
            Ok((true, PresetDeleteOutcome::Deleted))
        })
    }

    pub(super) fn rename_preset_locked(
        &mut self,
        identity: &JobPresetIdentity,
        old_name: &str,
        new_name: &str,
    ) -> Result<bool> {
        let old_name = old_name.trim();
        let new_name = new_name.trim();
        if new_name.is_empty() {
            bail!("Preset name cannot be empty");
        }

        self.mutate_locked(false, |jobs| {
            let mut renamed = false;
            if let Some(job) = jobs.iter_mut().find(|job| Self::matches_job(job, identity)) {
                if old_name != new_name && job.presets.iter().any(|preset| preset.name == new_name) {
                    bail!("Preset already exists");
                }
                if let Some(preset) = job.presets.iter_mut().find(|preset| preset.name == old_name) {
                    preset.name = new_name.to_string();
                    preset.updated_at = Some(current_timestamp());
                    if job.last_preset.as_deref() == Some(old_name) {
                        job.last_preset = Some(new_name.to_string());
                    }
                    renamed = true;
                }
            }
            Ok((renamed, renamed))
        })
    }

    pub(crate) fn rename_preset_if_unchanged(
        &mut self,
        identity: &JobPresetIdentity,
        expected: &PresetSnapshot,
        new_name: &str,
    ) -> Result<PresetRenameOutcome> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            bail!("Preset name cannot be empty");
        }

        self.mutate_locked(false, |jobs| {
            let Some(job) = jobs.iter_mut().find(|job| Self::matches_job(job, identity)) else {
                return Ok((false, PresetRenameOutcome::SourceMissing));
            };
            let Some(idx) = job.presets.iter().position(|preset| preset.name == expected.name) else {
                return Ok((false, PresetRenameOutcome::SourceMissing));
            };
            if !expected.matches_preset(job, &job.presets[idx]) {
                return Ok((
                    false,
                    PresetRenameOutcome::ConflictModified {
                        current: job.presets[idx].clone(),
                    },
                ));
            }
            if expected.name != new_name && job.presets.iter().any(|preset| preset.name == new_name) {
                return Ok((false, PresetRenameOutcome::TargetAlreadyExists));
            }

            job.presets[idx].name = new_name.to_string();
            job.presets[idx].updated_at = Some(current_timestamp());
            if job.last_preset.as_deref() == Some(expected.name.as_str()) {
                job.last_preset = Some(new_name.to_string());
            }
            Ok((true, PresetRenameOutcome::Renamed))
        })
    }

    pub(super) fn cleanup_obsolete_projects_locked<T>(
        &mut self,
        existing_projects: &[T],
        service_url: &str,
    ) -> Result<Vec<String>>
    where
        T: AsRef<str>,
    {
        let set: HashSet<&str> = existing_projects.iter().map(|p| p.as_ref()).collect();
        let input_url = utils::simplify_url(service_url);

        self.mutate_locked(false, |jobs| {
            let mut removed_names = Vec::new();
            jobs.retain(|job| {
                let url_matches = utils::simplify_url(&job.service_url) == input_url;
                let keep = !url_matches || set.contains(job.job_name.as_str());
                if !keep {
                    removed_names.push(job.job_name.clone());
                }
                keep
            });
            Ok((!removed_names.is_empty(), removed_names))
        })
    }
}
