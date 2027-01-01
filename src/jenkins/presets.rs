mod interactive_save;
mod persistence;
mod preview;

use anyhow::Result;
use colored::Colorize;
use dialoguer::{theme::ColorfulTheme, FuzzySelect};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use crate::constants::{ParamType, MASKED_PASSWORD};
use crate::i18n::macros::t;
use crate::jenkins::{plan_parameters, JenkinsJobParameter, ParamInfo, ParameterPlan};
use crate::prompt::{
    self,
    job_parameters::{prompt_job_parameters, prompt_job_parameters_for_plan},
};
use crate::utils;

pub(crate) use interactive_save::{save_preset_as_new_interactive, save_preset_update_interactive};
pub(crate) use persistence::{
    PresetCreateOutcome, PresetDeleteOutcome, PresetRenameOutcome, PresetSnapshot, PresetUpdateOutcome,
};
pub(crate) use preview::print_parameter_plan;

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

#[derive(Debug, Clone)]
pub(crate) enum SaveFlowOutcome {
    Saved(PresetSnapshot),
    BuildWithoutSaving,
    Cancelled,
}

impl PresetStore {
    pub fn new() -> Result<Self> {
        Self::open_default_presets()
    }

    pub fn load_presets(&mut self) -> Result<()> {
        self.load_from_disk()
    }

    /// Persist the entire in-memory `PresetStore` snapshot atomically under `.presets.toml.lock`.
    ///
    /// Unlike CRUD helpers (`upsert_preset`, `mark_preset_used`, `delete_preset`, `rename_preset`,
    /// `cleanup_obsolete_projects`), which reload and merge on-disk state inside the lock, this
    /// method explicitly writes the full in-memory snapshot as-is.
    pub fn save_presets(&self) -> Result<()> {
        self.save_full_locked()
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
        self.upsert_preset_locked(identity, preset_name, params)
    }

    pub fn mark_preset_used(&mut self, identity: &JobPresetIdentity, preset_name: &str) -> Result<()> {
        self.mark_preset_used_locked(identity, preset_name)
    }

    pub fn preset_exists(&self, identity: &JobPresetIdentity, preset_name: &str) -> bool {
        self.get_job_presets(identity)
            .map(|job| job.presets.iter().any(|preset| preset.name == preset_name))
            .unwrap_or(false)
    }

    pub fn delete_preset(&mut self, identity: &JobPresetIdentity, preset_name: &str) -> Result<bool> {
        self.delete_preset_locked(identity, preset_name)
    }

    pub fn rename_preset(&mut self, identity: &JobPresetIdentity, old_name: &str, new_name: &str) -> Result<bool> {
        self.rename_preset_locked(identity, old_name, new_name)
    }

    pub fn cleanup_obsolete_projects<T>(&mut self, existing_projects: &[T], service_url: &str) -> Result<Vec<String>>
    where
        T: AsRef<str>,
    {
        self.cleanup_obsolete_projects_locked(existing_projects, service_url)
    }

    pub(super) fn matches_job(job: &JobPresets, identity: &JobPresetIdentity) -> bool {
        utils::simplify_url(&job.service_url) == utils::simplify_url(&identity.service_url)
            && utils::simplify_url(&job.job_url) == utils::simplify_url(&identity.job_url)
    }
}

/// Run a synchronous `PresetStore` disk/lock operation off Tokio worker threads without cloning
/// `store.jobs`. Restores `store` on both `Ok` and `Err`.
pub(crate) async fn run_preset_blocking<T, F>(store: &mut PresetStore, op: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut PresetStore) -> Result<T> + Send + 'static,
{
    let mut owned = std::mem::take(store);
    let joined = tokio::task::spawn_blocking(move || {
        let res = op(&mut owned);
        (owned, res)
    })
    .await;
    match joined {
        Ok((returned, res)) => {
            *store = returned;
            res
        }
        Err(_) => anyhow::bail!("Preset task failed"),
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

pub(crate) fn confirm_build_without_removed_params() -> bool {
    println!();
    confirm_action(t!("preset-all-removed-confirm")).unwrap_or(false)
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

fn preset_build_actions() -> [(&'static str, String, PresetBuildAction); 4] {
    [
        ("y", t!("action-build-now"), PresetBuildAction::Build),
        ("e", t!("preset-action-edit-once"), PresetBuildAction::Edit),
        (
            "u",
            t!("preset-action-edit-update-current"),
            PresetBuildAction::EditAndUpdate,
        ),
        ("s", t!("preset-action-edit-save-as"), PresetBuildAction::EditAndSaveAs),
    ]
}

fn last_build_actions(allow_direct: bool) -> Vec<(&'static str, String, PresetBuildAction)> {
    if allow_direct {
        vec![
            ("y", t!("history-action-use-last"), PresetBuildAction::Build),
            ("e", t!("history-action-edit-last"), PresetBuildAction::Edit),
            ("r", t!("history-action-refill"), PresetBuildAction::Refill),
            ("s", t!("preset-action-save-as"), PresetBuildAction::SaveAs),
        ]
    } else {
        vec![
            ("e", t!("history-action-edit-last"), PresetBuildAction::Edit),
            ("r", t!("history-action-refill"), PresetBuildAction::Refill),
        ]
    }
}

pub async fn select_preset_action(preset: &ParameterPreset) -> Option<PresetBuildAction> {
    println!("{}: {}", t!("parameter-preset").bold(), preset.name.bold().green());
    println!();
    print_params(&preset.params);
    let actions = preset_build_actions();
    prompt_preset_action(&actions, Some("y"))
}

pub(crate) async fn select_preset_action_for_plan(
    preset: &ParameterPreset,
    current_parameters: &[JenkinsJobParameter],
    plan: &ParameterPlan,
) -> Option<PresetBuildAction> {
    println!("{}: {}", t!("parameter-preset").bold(), preset.name.bold().green());
    println!();
    print_parameter_plan(&preset.params, current_parameters, plan);
    let actions = preset_build_actions();
    let (visible, default_key) = if plan.has_blocking_issues() {
        (&actions[1..], None)
    } else if plan.has_non_blocking_changes() {
        (&actions[..], None)
    } else {
        (&actions[..], Some("y"))
    };
    prompt_preset_action(visible, default_key)
}

pub async fn select_after_edit_action() -> Option<PresetBuildAction> {
    prompt_preset_action(
        &[
            ("y", t!("action-build-now"), PresetBuildAction::Build),
            ("s", t!("preset-action-save-as"), PresetBuildAction::SaveAs),
        ],
        Some("y"),
    )
}

pub async fn select_last_build_action() -> Option<PresetBuildAction> {
    let actions = last_build_actions(true);
    prompt_preset_action(&actions, Some("y"))
}

pub(crate) async fn select_last_build_action_for_plan(plan: &ParameterPlan) -> Option<PresetBuildAction> {
    let allow_direct = !plan.has_blocking_issues();
    let actions = last_build_actions(allow_direct);
    let default_key = if plan.has_any_changes() { None } else { Some("y") };
    prompt_preset_action(&actions, default_key)
}

pub(super) fn confirm_action(prompt_text: String) -> Option<bool> {
    prompt::handle_confirm_opt(prompt::with_prompt_kind(prompt::PromptKind::Confirm, || {
        dialoguer::Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt(prompt_text)
            .default(false)
            .show_default(true)
            .wait_for_newline(false)
            .interact_opt()
    }))
}

pub async fn manage_presets(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    current_parameters: &[JenkinsJobParameter],
) {
    loop {
        if let Err(e) = run_preset_blocking(store, |s| s.load_presets()).await {
            eprintln!("{}: {:#}", t!("load-presets-failed"), e);
        }
        let preset = match select_preset_for_management(store, identity) {
            None => return,
            Some(PresetListSelection::Preset(preset)) => preset,
            Some(PresetListSelection::Create) => {
                let _ = create_preset(store, identity, current_parameters).await;
                continue;
            }
            Some(PresetListSelection::Back) => return,
        };
        let base_snapshot = PresetSnapshot::from_preset(identity, &preset);
        while let Some(action) = select_preset_manage_action(&preset) {
            match action {
                PresetManageAction::Edit => {
                    if edit_preset(store, identity, &preset, &base_snapshot, current_parameters)
                        .await
                        .is_none()
                    {
                        continue;
                    }
                    break;
                }
                PresetManageAction::Delete => {
                    let Some(confirmed) = confirm_action(t!("delete-preset-confirm", "name" => preset.name.clone()))
                    else {
                        continue;
                    };
                    if confirmed {
                        delete_preset_interactive(store, identity, &base_snapshot).await;
                    }
                    break;
                }
                PresetManageAction::Rename => {
                    if rename_preset_interactive(store, identity, &base_snapshot)
                        .await
                        .is_none()
                    {
                        continue;
                    }
                    break;
                }
                PresetManageAction::Duplicate => {
                    let _ = save_preset_as_new_interactive(store, identity, &preset.params, false, false).await;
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

async fn delete_preset_interactive(store: &mut PresetStore, identity: &JobPresetIdentity, base: &PresetSnapshot) {
    let mut expected = base.clone();
    loop {
        let id_clone = identity.clone();
        let exp_clone = expected.clone();
        match run_preset_blocking(store, move |s| s.delete_preset_if_unchanged(&id_clone, &exp_clone)).await {
            Ok(PresetDeleteOutcome::Deleted) => {
                println!("{}", t!("parameter-preset-deleted", "name" => expected.name.clone()));
                return;
            }
            Ok(PresetDeleteOutcome::AlreadyMissing) => {
                println!("{}", t!("preset-not-found", "name" => expected.name.clone()).yellow());
                return;
            }
            Ok(PresetDeleteOutcome::ConflictModified { current }) => {
                if confirm_action(t!("preset-delete-modified-confirm", "name" => current.name.clone())) == Some(true) {
                    expected = PresetSnapshot::from_preset(identity, &current);
                    continue;
                }
                return;
            }
            Err(e) => {
                eprintln!("{}", t!("update-preset-failed", "error" => format!("{:#}", e)));
                return;
            }
        }
    }
}

async fn rename_preset_interactive(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    base: &PresetSnapshot,
) -> Option<()> {
    let mut expected = base.clone();
    loop {
        let new_name = prompt_preset_name(Some(&expected.name))?;
        loop {
            let id_clone = identity.clone();
            let exp_clone = expected.clone();
            let new_clone = new_name.clone();
            match run_preset_blocking(store, move |s| {
                s.rename_preset_if_unchanged(&id_clone, &exp_clone, &new_clone)
            })
            .await
            {
                Ok(PresetRenameOutcome::Renamed) => {
                    println!(
                        "{}",
                        t!("parameter-preset-renamed", "old" => expected.name.clone(), "new" => new_name)
                    );
                    return Some(());
                }
                Ok(PresetRenameOutcome::SourceMissing) => {
                    println!("{}", t!("preset-not-found", "name" => expected.name.clone()).yellow());
                    return Some(());
                }
                Ok(PresetRenameOutcome::TargetAlreadyExists) => {
                    println!("{}", t!("parameter-preset-exists", "name" => new_name).yellow());
                    break;
                }
                Ok(PresetRenameOutcome::ConflictModified { current }) => {
                    if confirm_action(
                        t!("preset-rename-modified-confirm", "name" => current.name.clone(), "new" => new_name.clone()),
                    ) == Some(true)
                    {
                        expected = PresetSnapshot::from_preset(identity, &current);
                        continue;
                    }
                    return Some(());
                }
                Err(e) => {
                    eprintln!("{}", t!("update-preset-failed", "error" => format!("{:#}", e)));
                    return Some(());
                }
            }
        }
    }
}

async fn create_preset(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    current_parameters: &[JenkinsJobParameter],
) -> Option<()> {
    let params = prompt_job_parameters(current_parameters.to_vec())?;
    let _ = save_preset_as_new_interactive(store, identity, &params, false, false).await;
    Some(())
}

async fn edit_preset(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    preset: &ParameterPreset,
    base_snapshot: &PresetSnapshot,
    current_parameters: &[JenkinsJobParameter],
) -> Option<()> {
    let plan = plan_parameters(&preset.params, current_parameters);
    println!("{}: {}", t!("parameter-preset").bold(), preset.name.bold().green());
    println!();
    print_parameter_plan(&preset.params, current_parameters, &plan);
    if plan.all_saved_removed(current_parameters) {
        println!("{}", t!("preset-manage-all-removed").yellow());
        return None;
    }

    let definitions = plan.editor_definitions(current_parameters);
    let prompt_modes = plan.prompt_modes();
    let params = prompt_job_parameters_for_plan(definitions, &prompt_modes)?;

    match select_preset_edit_save_action()? {
        PresetEditSaveAction::Update => {
            let _ = save_preset_update_interactive(store, identity, base_snapshot, &params, false).await;
        }
        PresetEditSaveAction::SaveAs => {
            let _ = save_preset_as_new_interactive(store, identity, &params, false, false).await;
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

fn prompt_preset_action(
    actions: &[(&str, String, PresetBuildAction)],
    default_key: Option<&str>,
) -> Option<PresetBuildAction> {
    println!();
    println!("{}:", t!("action-prompt"));
    for (key, label, _) in actions {
        println!("  {}  {}", key, label);
    }

    loop {
        let input_hint = preset_action_input_hint(actions);
        let prompt_text = match default_key {
            Some(default_key) => t!(
                "action-input",
                "keys" => input_hint.as_str(),
                "default" => default_key
            ),
            None => t!("action-input-no-default", "keys" => input_hint.as_str()),
        };
        let input = prompt::handle_input(prompt::with_prompt_kind(prompt::PromptKind::Input, || {
            dialoguer::Input::with_theme(&ColorfulTheme::default())
                .with_prompt(prompt_text)
                .allow_empty(true)
                .interact_text()
        }))?;

        let trimmed = input.trim().to_lowercase();
        let selected = if trimmed.is_empty() {
            default_key
        } else {
            Some(trimmed.as_str())
        };
        if let Some(selected_key) = selected {
            if let Some((_, _, action)) = actions.iter().find(|(key, _, _)| *key == selected_key) {
                return Some(*action);
            }
        }
        println!("{}", t!("action-invalid", "keys" => input_hint.as_str()).yellow());
    }
}

fn preset_action_input_hint(actions: &[(&str, String, PresetBuildAction)]) -> String {
    actions.iter().map(|(key, _, _)| *key).collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod tests;
