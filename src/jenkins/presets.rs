use anyhow::{Context, Result};
use colored::Colorize;
use dialoguer::{theme::ColorfulTheme, FuzzySelect};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use crate::config::ensure_data_dir;
use crate::constants::{ParamType, MASKED_PASSWORD};
use crate::i18n::macros::t;
use crate::jenkins::{JenkinsJobParameter, ParamInfo};
use crate::persistence::{
    atomic_write_file, create_file_if_absent, format_toml_parse_error, read_regular_file_to_string,
};
use crate::prompt::{self, job_parameters::prompt_job_parameters};
use crate::utils::{self, current_timestamp};

pub const PRESETS_FILE: &str = "presets.toml";
const CURRENT_PRESETS_VERSION: u32 = 2;

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct PresetStore {
    pub jobs: Vec<JobPresets>,
    #[serde(skip)]
    pub file_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct JobPresets {
    pub service_url: String,
    pub job_url: String,
    pub job_name: String,
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<ParameterPreset>,
}

#[derive(Debug, Clone, Default)]
pub struct ParameterPreset {
    pub name: String,
    pub description: Option<String>,
    pub params: HashMap<String, ParamInfo>,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
    pub last_used_at: Option<i64>,
}

// Presets are stored as compact value and type tables for easy manual editing.
// Only password types need to be persisted; Jenkins supplies the other type
// information when the job is loaded. The legacy nested `{ value, type }` map
// remains accepted when reading existing files.
#[derive(Serialize)]
struct ParameterPresetFile {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    params: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    param_types: BTreeMap<String, ParamType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_used_at: Option<i64>,
}

impl Serialize for ParameterPreset {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut params = BTreeMap::new();
        let mut param_types = BTreeMap::new();
        for (name, info) in &self.params {
            params.insert(name.clone(), info.value.clone());
            if info.r#type == ParamType::Password {
                param_types.insert(name.clone(), info.r#type.clone());
            }
        }

        ParameterPresetFile {
            name: self.name.clone(),
            description: self.description.clone(),
            params,
            param_types,
            created_at: self.created_at,
            updated_at: self.updated_at,
            last_used_at: self.last_used_at,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ParameterPreset {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct ParameterPresetFile {
            name: String,
            #[serde(default)]
            description: Option<String>,
            #[serde(default)]
            params: HashMap<String, toml::Value>,
            #[serde(default)]
            param_types: HashMap<String, ParamType>,
            #[serde(default)]
            created_at: Option<i64>,
            #[serde(default)]
            updated_at: Option<i64>,
            #[serde(default)]
            last_used_at: Option<i64>,
        }

        let file = ParameterPresetFile::deserialize(deserializer)?;
        let mut params = HashMap::with_capacity(file.params.len());
        for (name, value) in file.params {
            let info = match value {
                toml::Value::String(value) => ParamInfo {
                    value,
                    r#type: file.param_types.get(&name).cloned().unwrap_or(ParamType::String),
                },
                value => value.try_into().map_err(serde::de::Error::custom)?,
            };
            params.insert(name, info);
        }

        Ok(Self {
            name: file.name,
            description: file.description,
            params,
            created_at: file.created_at,
            updated_at: file.updated_at,
            last_used_at: file.last_used_at,
        })
    }
}

#[derive(Debug, Clone)]
pub struct JobPresetIdentity {
    pub service_url: String,
    pub job_url: String,
    pub job_name: String,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ParameterSource {
    Preset(ParameterPreset),
    LastBuild,
    JenkinsDefault,
    ManagePresets,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetBuildAction {
    Build,
    Edit,
    EditAndUpdate,
    EditAndSaveAs,
    Refill,
    Update,
    SaveAs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresetManageAction {
    Edit,
    Delete,
    Rename,
    Duplicate,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresetEditSaveAction {
    Update,
    SaveAs,
    Cancel,
}

enum PresetListSelection {
    Preset(ParameterPreset),
    Create,
    Back,
}

impl PresetStore {
    pub fn new() -> Result<Self> {
        let data_dir = ensure_data_dir()?;
        let file_path = data_dir.join(PRESETS_FILE);
        create_file_if_absent(&file_path, b"")?;

        let mut store = Self {
            jobs: vec![],
            version: Some(CURRENT_PRESETS_VERSION),
            file_path,
        };
        store.load_presets()?;
        Ok(store)
    }

    pub fn load_presets(&mut self) -> Result<()> {
        let content = read_regular_file_to_string(&self.file_path)
            .with_context(|| format!("Failed to read presets file {}", self.file_path.display()))?;
        if content.trim().is_empty() {
            self.jobs = vec![];
            self.version = Some(CURRENT_PRESETS_VERSION);
            return Ok(());
        }

        let file_store: PresetStore = toml::from_str(&content)
            .map_err(|err| anyhow::anyhow!(format_toml_parse_error(&self.file_path, &content, &err)))?;
        if let Some(version) = file_store.version {
            if version > CURRENT_PRESETS_VERSION {
                anyhow::bail!(
                    "Unsupported presets file version {} in {} (max supported: {})",
                    version,
                    self.file_path.display(),
                    CURRENT_PRESETS_VERSION
                );
            }
        }
        self.jobs = file_store.jobs;
        // Reading an older representation is supported; saving it
        // upgrades the file to the current compact representation.
        self.version = Some(CURRENT_PRESETS_VERSION);
        Ok(())
    }

    pub fn save_presets(&self) -> Result<()> {
        let content = toml::to_string(self).context("Failed to serialize presets")?;
        atomic_write_file(&self.file_path, content.as_bytes())
    }

    pub fn get_job_presets(&self, identity: &JobPresetIdentity) -> Option<JobPresets> {
        self.jobs.iter().find(|job| Self::matches_job(job, identity)).cloned()
    }

    pub fn sorted_presets(&self, identity: &JobPresetIdentity) -> Vec<ParameterPreset> {
        let mut presets = self
            .get_job_presets(identity)
            .map(|job| job.presets)
            .unwrap_or_default();
        presets.sort_by(|a, b| {
            let a_used = a.last_used_at.is_some();
            let b_used = b.last_used_at.is_some();
            b_used
                .cmp(&a_used)
                .then_with(|| {
                    let a_time = a.last_used_at.or(a.updated_at).or(a.created_at).unwrap_or(0);
                    let b_time = b.last_used_at.or(b.updated_at).or(b.created_at).unwrap_or(0);
                    b_time.cmp(&a_time)
                })
                .then_with(|| a.name.cmp(&b.name))
        });
        presets
    }

    pub fn find_preset(&self, identity: &JobPresetIdentity, preset_name: &str) -> Option<ParameterPreset> {
        let name = preset_name.trim();
        self.get_job_presets(identity)
            .and_then(|job| job.presets.into_iter().find(|preset| preset.name == name))
    }

    pub fn upsert_preset(
        &mut self,
        identity: &JobPresetIdentity,
        preset_name: &str,
        params: HashMap<String, ParamInfo>,
    ) -> Result<()> {
        let name = preset_name.trim();
        if name.is_empty() {
            anyhow::bail!("Preset name cannot be empty");
        }

        let prev_jobs = self.jobs.clone();
        let now = current_timestamp();
        let job = self.ensure_job(identity);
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

        if let Err(err) = self.save_presets() {
            self.jobs = prev_jobs;
            return Err(err);
        }
        Ok(())
    }

    pub fn mark_preset_used(&mut self, identity: &JobPresetIdentity, preset_name: &str) -> Result<()> {
        let prev_jobs = self.jobs.clone();
        let now = current_timestamp();
        let mut changed = false;
        if let Some(job) = self.jobs.iter_mut().find(|job| Self::matches_job(job, identity)) {
            if let Some(preset) = job.presets.iter_mut().find(|preset| preset.name == preset_name) {
                job.last_preset = Some(preset_name.to_string());
                preset.last_used_at = Some(now);
                changed = true;
            }
        }
        if changed {
            if let Err(err) = self.save_presets() {
                self.jobs = prev_jobs;
                return Err(err);
            }
        }
        Ok(())
    }

    pub fn preset_exists(&self, identity: &JobPresetIdentity, preset_name: &str) -> bool {
        self.get_job_presets(identity)
            .map(|job| job.presets.iter().any(|preset| preset.name == preset_name))
            .unwrap_or(false)
    }

    pub fn delete_preset(&mut self, identity: &JobPresetIdentity, preset_name: &str) -> Result<bool> {
        let name = preset_name.trim();
        let prev_jobs = self.jobs.clone();
        if let Some(job) = self.jobs.iter_mut().find(|job| Self::matches_job(job, identity)) {
            let before_len = job.presets.len();
            job.presets.retain(|preset| preset.name != name);
            if job.presets.len() == before_len {
                return Ok(false);
            }
            if job.last_preset.as_deref() == Some(name) {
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
            if let Err(err) = self.save_presets() {
                self.jobs = prev_jobs;
                return Err(err);
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub fn rename_preset(&mut self, identity: &JobPresetIdentity, old_name: &str, new_name: &str) -> Result<bool> {
        let old_name = old_name.trim();
        let new_name = new_name.trim();
        if new_name.is_empty() {
            anyhow::bail!("Preset name cannot be empty");
        }

        let prev_jobs = self.jobs.clone();
        if let Some(job) = self.jobs.iter_mut().find(|job| Self::matches_job(job, identity)) {
            if old_name != new_name && job.presets.iter().any(|preset| preset.name == new_name) {
                anyhow::bail!("Preset already exists");
            }

            if let Some(preset) = job.presets.iter_mut().find(|preset| preset.name == old_name) {
                preset.name = new_name.to_string();
                preset.updated_at = Some(current_timestamp());
                if job.last_preset.as_deref() == Some(old_name) {
                    job.last_preset = Some(new_name.to_string());
                }
                if let Err(err) = self.save_presets() {
                    self.jobs = prev_jobs;
                    return Err(err);
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn cleanup_obsolete_projects<T>(&mut self, existing_projects: &[T], service_url: &str) -> Result<Vec<String>>
    where
        T: AsRef<str>,
    {
        let set: HashSet<&str> = existing_projects.iter().map(|p| p.as_ref()).collect();
        let input_url = utils::simplify_url(service_url);
        let prev_jobs = self.jobs.clone();
        let mut removed_names = Vec::new();

        self.jobs.retain(|job| {
            let url_matches = utils::simplify_url(&job.service_url) == input_url;
            let keep = !url_matches || set.contains(job.job_name.as_str());
            if !keep {
                removed_names.push(job.job_name.clone());
            }
            keep
        });

        if !removed_names.is_empty() {
            if let Err(err) = self.save_presets() {
                self.jobs = prev_jobs;
                return Err(err);
            }
        }
        Ok(removed_names)
    }

    fn ensure_job(&mut self, identity: &JobPresetIdentity) -> &mut JobPresets {
        if let Some(idx) = self.jobs.iter().position(|job| Self::matches_job(job, identity)) {
            let job = &mut self.jobs[idx];
            job.job_name = identity.job_name.clone();
            job.display_name = identity.display_name.clone();
            return job;
        }

        self.jobs.push(JobPresets {
            service_url: utils::simplify_url(&identity.service_url),
            job_url: utils::simplify_url(&identity.job_url),
            job_name: identity.job_name.clone(),
            display_name: identity.display_name.clone(),
            last_preset: None,
            presets: vec![],
        });

        self.jobs.last_mut().expect("just pushed job presets")
    }

    fn matches_job(job: &JobPresets, identity: &JobPresetIdentity) -> bool {
        utils::simplify_url(&job.service_url) == utils::simplify_url(&identity.service_url)
            && utils::simplify_url(&job.job_url) == utils::simplify_url(&identity.job_url)
    }
}

pub fn print_params(params: &HashMap<String, ParamInfo>) {
    let mut items: Vec<_> = params.iter().collect();
    items.sort_by_key(|(key, _)| *key);

    for (key, param_info) in items {
        let display_value = if param_info.r#type == ParamType::Password {
            MASKED_PASSWORD.to_string()
        } else {
            param_info.value.clone()
        };
        print_param_line(key.bold().to_string(), display_value);
    }
}

fn print_param_line(key: String, value: String) {
    if value.contains('\n') {
        println!("{}: |", key);
        for line in value.lines() {
            println!("{}", line);
        }
        if value.ends_with('\n') {
            println!();
        }
    } else {
        println!("{}: {}", key, value);
    }
}

pub async fn select_parameter_source(
    store: &PresetStore,
    identity: &JobPresetIdentity,
    has_history: bool,
) -> Option<ParameterSource> {
    let presets = store.sorted_presets(identity);

    if presets.is_empty() {
        let mut items = Vec::new();
        let mut sources = Vec::new();
        if has_history {
            items.push(t!("parameter-source-last-build"));
            sources.push(ParameterSource::LastBuild);
        }
        items.push(t!("parameter-source-reenter"));
        sources.push(ParameterSource::JenkinsDefault);
        items.push(t!("parameter-source-manage-presets"));
        sources.push(ParameterSource::ManagePresets);
        return select_parameter_source_item(items, sources);
    }

    let mut items = Vec::new();
    let mut sources = Vec::new();

    for preset in presets {
        items.push(format!("{} ({})", preset.name, t!("parameter-source-preset")));
        sources.push(ParameterSource::Preset(preset));
    }

    if has_history {
        items.push(t!("parameter-source-last-build"));
        sources.push(ParameterSource::LastBuild);
    }

    items.push(t!("parameter-source-reenter"));
    sources.push(ParameterSource::JenkinsDefault);
    items.push(t!("parameter-source-manage-presets"));
    sources.push(ParameterSource::ManagePresets);

    select_parameter_source_item(items, sources)
}

fn select_parameter_source_item(items: Vec<String>, sources: Vec<ParameterSource>) -> Option<ParameterSource> {
    let selection = prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelectVim, || {
        FuzzySelect::with_theme(&ColorfulTheme::default())
            .with_prompt(t!("select-parameter-source"))
            .items(items)
            .default(0)
            .vim_mode(true)
            .with_initial_text("")
            .interact_opt()
    }));
    selection.map(|idx| sources[idx].clone())
}

pub async fn select_preset_action(preset: &ParameterPreset) -> Option<PresetBuildAction> {
    println!("{}: {}", t!("parameter-preset").bold(), preset.name.bold().green());
    println!();
    print_params(&preset.params);
    prompt_preset_action(&[
        ("y", t!("action-build-now"), PresetBuildAction::Build),
        (
            "u",
            t!("preset-action-edit-update-current"),
            PresetBuildAction::EditAndUpdate,
        ),
        ("s", t!("preset-action-edit-save-as"), PresetBuildAction::EditAndSaveAs),
    ])
}

pub async fn select_after_edit_action() -> Option<PresetBuildAction> {
    prompt_preset_action(&[
        ("y", t!("action-build-now"), PresetBuildAction::Build),
        ("s", t!("preset-action-save-as"), PresetBuildAction::SaveAs),
    ])
}

pub async fn select_last_build_action() -> Option<PresetBuildAction> {
    prompt_preset_action(&[
        ("y", t!("history-action-use-last"), PresetBuildAction::Build),
        ("e", t!("history-action-edit-last"), PresetBuildAction::Edit),
        ("r", t!("history-action-refill"), PresetBuildAction::Refill),
        ("s", t!("preset-action-save-as"), PresetBuildAction::SaveAs),
    ])
}

pub async fn manage_presets(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    current_parameters: &[JenkinsJobParameter],
) {
    loop {
        let preset = match select_preset_for_management(store, identity) {
            None => return,
            Some(PresetListSelection::Preset(preset)) => preset,
            Some(PresetListSelection::Create) => {
                let _ = create_preset(store, identity, current_parameters);
                continue;
            }
            Some(PresetListSelection::Back) => return,
        };
        while let Some(action) = select_preset_manage_action(&preset) {
            match action {
                PresetManageAction::Edit => {
                    if edit_preset(store, identity, &preset, current_parameters).is_none() {
                        continue;
                    }
                    break;
                }
                PresetManageAction::Delete => {
                    let Some(confirmed) =
                        prompt::handle_confirm_opt(prompt::with_prompt_kind(prompt::PromptKind::Confirm, || {
                            dialoguer::Confirm::with_theme(&ColorfulTheme::default())
                                .with_prompt(t!("delete-preset-confirm", "name" => preset.name.clone()))
                                .default(false)
                                .show_default(true)
                                .wait_for_newline(false)
                                .interact_opt()
                        }))
                    else {
                        continue;
                    };
                    if confirmed {
                        match store.delete_preset(identity, &preset.name) {
                            Ok(true) => println!("{}", t!("parameter-preset-deleted", "name" => preset.name)),
                            Ok(false) => println!("{}", t!("preset-not-found", "name" => preset.name).yellow()),
                            Err(e) => eprintln!("{}", t!("update-preset-failed", "error" => e.to_string())),
                        }
                    }
                    break;
                }
                PresetManageAction::Rename => {
                    let Some(new_name) = prompt_preset_name(Some(&preset.name)) else {
                        continue;
                    };
                    match store.rename_preset(identity, &preset.name, &new_name) {
                        Ok(true) => println!(
                            "{}",
                            t!("parameter-preset-renamed", "old" => preset.name, "new" => new_name)
                        ),
                        Ok(false) => println!("{}", t!("preset-not-found", "name" => preset.name).yellow()),
                        Err(e) => eprintln!("{}", t!("update-preset-failed", "error" => e.to_string())),
                    }
                    break;
                }
                PresetManageAction::Duplicate => {
                    let Some(new_name) = prompt_unique_preset_name(store, identity) else {
                        continue;
                    };
                    match store.upsert_preset(identity, &new_name, preset.params.clone()) {
                        Ok(()) => println!("{}", t!("parameter-preset-saved", "name" => new_name)),
                        Err(e) => eprintln!("{}", t!("update-preset-failed", "error" => e.to_string())),
                    }
                    break;
                }
                PresetManageAction::Back => break,
            }
        }

        if store.sorted_presets(identity).is_empty() {
            return;
        }
    }
}

fn create_preset(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    current_parameters: &[JenkinsJobParameter],
) -> Option<()> {
    let params = prompt_job_parameters(current_parameters.to_vec())?;
    let name = prompt_unique_preset_name(store, identity)?;
    match store.upsert_preset(identity, &name, params) {
        Ok(()) => println!("{}", t!("parameter-preset-saved", "name" => name)),
        Err(e) => eprintln!("{}", t!("update-preset-failed", "error" => e.to_string())),
    }
    Some(())
}

fn edit_preset(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    preset: &ParameterPreset,
    current_parameters: &[JenkinsJobParameter],
) -> Option<()> {
    println!("{}: {}", t!("parameter-preset").bold(), preset.name.bold().green());
    println!();
    print_params(&preset.params);
    let definitions = apply_preset_defaults(preset, current_parameters.to_vec());
    let params = prompt_job_parameters(definitions)?;

    match select_preset_edit_save_action()? {
        PresetEditSaveAction::Update => match store.upsert_preset(identity, &preset.name, params) {
            Ok(()) => println!("{}", t!("parameter-preset-updated", "name" => preset.name.clone())),
            Err(e) => eprintln!("{}", t!("update-preset-failed", "error" => e.to_string())),
        },
        PresetEditSaveAction::SaveAs => {
            let name = prompt_unique_preset_name(store, identity)?;
            match store.upsert_preset(identity, &name, params) {
                Ok(()) => println!("{}", t!("parameter-preset-saved", "name" => name)),
                Err(e) => eprintln!("{}", t!("update-preset-failed", "error" => e.to_string())),
            }
        }
        PresetEditSaveAction::Cancel => {}
    }
    Some(())
}

pub fn prompt_preset_name(existing_name: Option<&str>) -> Option<String> {
    loop {
        let default_name = existing_name.unwrap_or("");
        let input = prompt::handle_input(prompt::with_prompt_kind(prompt::PromptKind::Input, || {
            dialoguer::Input::with_theme(&ColorfulTheme::default())
                .with_prompt(t!("parameter-preset-name"))
                .with_initial_text(default_name.to_string())
                .allow_empty(false)
                .interact_text()
        }))?;

        let name = input.trim().to_string();
        if !name.is_empty() {
            return Some(name);
        }
        println!("{}", t!("parameter-preset-name-empty").yellow());
    }
}

fn select_preset_manage_action(preset: &ParameterPreset) -> Option<PresetManageAction> {
    let items = vec![
        t!("manage-preset-edit"),
        t!("manage-preset-rename"),
        t!("manage-preset-duplicate"),
        t!("manage-preset-delete"),
        t!("action-back"),
    ];
    let actions = [
        PresetManageAction::Edit,
        PresetManageAction::Rename,
        PresetManageAction::Duplicate,
        PresetManageAction::Delete,
        PresetManageAction::Back,
    ];
    println!("{}: {}", t!("parameter-preset").bold(), preset.name.bold().green());
    let selection = prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelectVim, || {
        FuzzySelect::with_theme(&ColorfulTheme::default())
            .with_prompt(t!("manage-presets"))
            .items(&items)
            .default(0)
            .vim_mode(true)
            .with_initial_text("")
            .interact_opt()
    }));

    selection.map(|idx| actions[idx])
}

fn select_preset_edit_save_action() -> Option<PresetEditSaveAction> {
    let items = vec![
        t!("manage-preset-update"),
        t!("manage-preset-save-as"),
        t!("action-cancel"),
    ];
    let actions = [
        PresetEditSaveAction::Update,
        PresetEditSaveAction::SaveAs,
        PresetEditSaveAction::Cancel,
    ];
    let selection = prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelectVim, || {
        FuzzySelect::with_theme(&ColorfulTheme::default())
            .with_prompt(t!("action-prompt"))
            .items(&items)
            .default(0)
            .vim_mode(true)
            .with_initial_text("")
            .interact_opt()
    }));
    selection.map(|idx| actions[idx])
}

fn select_preset_for_management(store: &PresetStore, identity: &JobPresetIdentity) -> Option<PresetListSelection> {
    let presets = store.sorted_presets(identity);
    if presets.is_empty() {
        let items = vec![t!("parameter-source-new-preset"), t!("action-back")];
        let selection = select_management_item(&items);
        return selection.map(|idx| {
            if idx == 0 {
                PresetListSelection::Create
            } else {
                PresetListSelection::Back
            }
        });
    }

    let mut items: Vec<String> = presets.iter().map(format_preset_item).collect();
    items.push(t!("action-back"));
    let selection = select_management_item(&items);
    selection.map(|idx| {
        if idx == presets.len() {
            PresetListSelection::Back
        } else {
            PresetListSelection::Preset(presets[idx].clone())
        }
    })
}

fn select_management_item(items: &[String]) -> Option<usize> {
    prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelectVim, || {
        FuzzySelect::with_theme(&ColorfulTheme::default())
            .with_prompt(t!("preset-management"))
            .items(items)
            .default(0)
            .vim_mode(true)
            .with_initial_text("")
            .interact_opt()
    }))
}

fn format_preset_item(preset: &ParameterPreset) -> String {
    let status = preset
        .last_used_at
        .map(|timestamp| t!("preset-last-used", "time" => format_preset_timestamp(timestamp)))
        .unwrap_or_else(|| t!("preset-never-used"));
    t!(
        "preset-list-item",
        "name" => preset.name.clone(),
        "status" => status
    )
}

fn format_preset_timestamp(timestamp: i64) -> String {
    utils::format_local_timestamp(timestamp, "%Y-%m-%d %H:%M").unwrap_or_else(|| "-".to_string())
}

fn prompt_unique_preset_name(store: &PresetStore, identity: &JobPresetIdentity) -> Option<String> {
    loop {
        let name = prompt_preset_name(None)?;
        if !store.preset_exists(identity, &name) {
            return Some(name);
        }
        println!("{}", t!("parameter-preset-exists", "name" => name).yellow());
    }
}

pub fn apply_preset_defaults(
    preset: &ParameterPreset,
    current_parameters: Vec<JenkinsJobParameter>,
) -> Vec<JenkinsJobParameter> {
    let history_entry = crate::jenkins::history::HistoryEntry {
        params: Some(preset.params.clone()),
        ..Default::default()
    };
    crate::jenkins::history::History::apply_history_defaults(&history_entry, current_parameters)
}

pub fn merge_preset_parameters(
    preset: &ParameterPreset,
    current_parameters: &[JenkinsJobParameter],
) -> HashMap<String, ParamInfo> {
    let history_entry = crate::jenkins::history::HistoryEntry {
        params: Some(preset.params.clone()),
        ..Default::default()
    };
    crate::jenkins::history::History::merge_parameters(&history_entry, current_parameters)
}

fn prompt_preset_action(actions: &[(&str, String, PresetBuildAction)]) -> Option<PresetBuildAction> {
    println!();
    println!("{}:", t!("action-prompt"));
    for (key, label, _) in actions {
        println!("  {}  {}", key, label);
    }

    loop {
        let input_hint = preset_action_input_hint(actions);
        let default_key = "y";
        let input = prompt::handle_input(prompt::with_prompt_kind(prompt::PromptKind::Input, || {
            dialoguer::Input::with_theme(&ColorfulTheme::default())
                .with_prompt(t!("action-input", "keys" => input_hint.clone(), "default" => default_key.to_string()))
                .allow_empty(true)
                .interact_text()
        }))?;

        let value = input.trim().to_lowercase();
        let value = if value.is_empty() { "y" } else { value.as_str() };
        if let Some((_, _, action)) = actions.iter().find(|(key, _, _)| *key == value) {
            return Some(*action);
        }
        println!("{}", t!("action-invalid", "keys" => input_hint).yellow());
    }
}

fn preset_action_input_hint(actions: &[(&str, String, PresetBuildAction)]) -> String {
    actions.iter().map(|(key, _, _)| *key).collect::<Vec<_>>().join("/")
}
