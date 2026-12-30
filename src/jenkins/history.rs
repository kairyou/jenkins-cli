use anyhow::{Context, Result};
use colored::Colorize;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::config::ensure_data_dir;
use crate::constants::{ParamType, MASKED_PASSWORD};
use crate::i18n::macros::t;
use crate::jenkins::{JenkinsJobParameter, ParamInfo};
use crate::migrations::{migrate_history, CURRENT_HISTORY_VERSION};
use crate::persistence::lock::FileLock;
use crate::persistence::{
    atomic_write_file, create_file_if_absent, format_toml_parse_error, read_regular_file_to_string, CreateOutcome,
};
use crate::prompt;
use crate::utils::{
    self, current_timestamp, is_job_path_segments, normalized_path_segments, parse_http_url, raw_urls_match_exact,
    same_http_origin,
};

pub const HISTORY_FILE: &str = "history.toml";

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct History {
    pub entries: Vec<HistoryEntry>,
    #[serde(skip)]
    pub file_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct HistoryEntry {
    pub job_url: String,
    pub name: String,
    pub display_name: Option<String>,
    pub params: Option<HashMap<String, ParamInfo>>,
    pub created_at: Option<i64>,
    pub completed_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum HistoryParameterAction {
    UseLast,
    EditLast,
    Refill,
}

impl History {
    #[allow(dead_code)]
    fn print_history_param_line(mark: &str, key: String, value: String, suffix: Option<String>) {
        if value.contains('\n') {
            println!("{}{}: |", mark, key);
            for line in value.lines() {
                println!("{}", line);
            }
            if value.ends_with('\n') {
                println!();
            }
            if let Some(suffix) = suffix {
                println!("{}", suffix);
            }
        } else if let Some(suffix) = suffix {
            println!("{}{}: {} {}", mark, key, value, suffix);
        } else {
            println!("{}{}: {}", mark, key, value);
        }
    }

    /// Check if two history entries match
    #[doc(hidden)]
    fn matches_entry(entry: &HistoryEntry, info: &HistoryEntry) -> bool {
        // println!("matches_entry: {:?}, {:?}", entry, info);
        urls_match_exact(&entry.job_url, &info.job_url) && entry.name == info.name
    }

    pub fn new() -> Result<Self> {
        let data_dir = ensure_data_dir()?;
        let file_path = data_dir.join(HISTORY_FILE);

        migrate_history()?;

        // Auto create history file only if absent (never overwrite existing file).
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

    pub fn load_history(&mut self) -> Result<()> {
        let content = read_regular_file_to_string(&self.file_path)
            .with_context(|| format!("Failed to read history file {}", self.file_path.display()))?;
        if content.trim().is_empty() {
            self.entries = vec![];
            self.version = Some(CURRENT_HISTORY_VERSION);
            return Ok(());
        }

        let file_history: History = toml::from_str(&content)
            .map_err(|err| anyhow::anyhow!(format_toml_parse_error(&self.file_path, &content, &err)))?;
        if let Some(version) = file_history.version {
            if version > CURRENT_HISTORY_VERSION {
                anyhow::bail!(
                    "Unsupported history file version {} in {} (max supported: {})",
                    version,
                    self.file_path.display(),
                    CURRENT_HISTORY_VERSION
                );
            }
        }
        self.entries = file_history.entries;
        self.version = file_history.version.or(Some(CURRENT_HISTORY_VERSION));
        Ok(())
    }

    pub fn save_history(&self) -> Result<()> {
        let _lock = FileLock::acquire(&self.file_path)?;
        let content = toml::to_string(self).context("Failed to serialize history")?;
        atomic_write_file(&self.file_path, content.as_bytes())
    }

    pub fn upsert_history(&mut self, entry: &mut HistoryEntry) -> Result<()> {
        let prev_entries = self.entries.clone();
        let prev_created_at = entry.created_at;

        entry.created_at = Some(current_timestamp());
        if let Some(existing_entry) = self.entries.iter_mut().find(|e| Self::matches_entry(e, entry)) {
            *existing_entry = entry.clone();
        } else {
            self.entries.push(entry.clone());
        }

        if let Err(err) = self.save_history() {
            self.entries = prev_entries;
            entry.created_at = prev_created_at;
            return Err(err);
        }
        Ok(())
    }

    /// get the history item by the job_url and name
    #[doc(hidden)]
    pub fn get_history(&self, info: &HistoryEntry, base_url: &str) -> Option<HistoryEntry> {
        self.entries
            .iter()
            .filter(|e| job_url_belongs_to_scope(&e.job_url, base_url))
            .find(|e| Self::matches_entry(e, info))
            .cloned()
    }

    // /// get the latest history item
    // #[doc(hidden)]
    // pub fn get_latest_history(&self, base_url: Option<&str>) -> Option<&HistoryEntry> {
    //     self.get_recent_histories(base_url, 1).first().copied()
    // }

    /// get recent history items sorted by timestamp (newest first)
    #[doc(hidden)]
    pub fn get_recent_histories(&self, base_url: &str, limit: Option<usize>) -> Vec<&HistoryEntry> {
        let mut items: Vec<&HistoryEntry> = self
            .entries
            .iter()
            .filter(|e| job_url_belongs_to_scope(&e.job_url, base_url))
            .collect();

        // Sort by created_at (newest first)
        items.sort_by(|a, b| {
            let a_time = a.created_at.unwrap_or(0);
            let b_time = b.created_at.unwrap_or(0);
            b_time.cmp(&a_time) // reverse order (newest first)
        });

        limit.map(|len| items.truncate(len)).unwrap_or(());

        items
    }

    pub fn update_field<F>(&mut self, info: &HistoryEntry, update_fn: F) -> Result<()>
    where
        F: FnOnce(&mut HistoryEntry),
    {
        if let Some(idx) = self.entries.iter().position(|e| Self::matches_entry(e, info)) {
            let prev_entry = self.entries[idx].clone();
            update_fn(&mut self.entries[idx]);
            if let Err(err) = self.save_history() {
                self.entries[idx] = prev_entry;
                return Err(err);
            }
            Ok(())
        } else {
            anyhow::bail!("Entry not found");
        }
    }

    /// Display parameter differences and ask user how to handle previous parameters.
    /// Returns `Some(action)` if user made a selection,
    /// or `None` if user pressed Ctrl+C to go back.
    #[allow(dead_code)]
    pub async fn select_history_parameter_action(
        &self,
        history_item: &Option<HistoryEntry>,
        current_parameters: &[JenkinsJobParameter],
    ) -> Option<HistoryParameterAction> {
        let current_param_names: HashSet<String> = current_parameters.iter().map(|param| param.name.clone()).collect();

        // create current parameter choices map, for checking if the choice value is still valid
        let current_param_choices: HashMap<String, Option<Vec<String>>> = current_parameters
            .iter()
            .map(|param| (param.name.clone(), param.choices.clone()))
            .collect();

        history_item
            .as_ref()
            .map_or(Some(HistoryParameterAction::Refill), |history| {
                let params = history.params.as_ref().unwrap();
                let datetime_str = history
                    .created_at
                    .and_then(|timestamp| utils::format_local_timestamp(timestamp, "%Y-%m-%d %H:%M:%S"));

                println!(
                    "{}{}:",
                    t!("last-build-params").bold(),
                    datetime_str.map_or("".to_string(), |dt| format!(" ({})", dt))
                );

                // check if history parameters are consistent with current Jenkins config
                let history_param_names: HashSet<String> = params.keys().cloned().collect();

                // find new and missing parameters
                let new_params: Vec<String> = current_param_names.difference(&history_param_names).cloned().collect();
                let missing_params: Vec<String> =
                    history_param_names.difference(&current_param_names).cloned().collect();

                // check invalid choice values
                let invalid_choices: Vec<String> = params
                    .iter()
                    .filter(|(_k, v)| v.r#type == ParamType::Choice)
                    .filter(|(k, v)| {
                        if let Some(Some(choices)) = current_param_choices.get(k.as_str()) {
                            !choices.contains(&v.value)
                        } else {
                            false
                        }
                    })
                    .map(|(k, _)| k.clone())
                    .collect();

                let has_param_changes =
                    !new_params.is_empty() || !missing_params.is_empty() || !invalid_choices.is_empty();

                // display parameter changes info
                if has_param_changes {
                    println!("{}", t!("params-changed-warning").yellow());
                }

                // display history parameter values
                for (key, param_info) in params.iter() {
                    let display_value = if param_info.r#type == ParamType::Password {
                        MASKED_PASSWORD.to_string()
                    } else {
                        param_info.value.clone()
                    };

                    if missing_params.contains(key) {
                        // deleted parameter - whole line red
                        Self::print_history_param_line(
                            &"-".red().to_string(),
                            key.red().bold().to_string(),
                            display_value.red().to_string(),
                            None,
                        );
                    } else if invalid_choices.contains(key) {
                        // invalid choice value - whole line yellow + add mark
                        Self::print_history_param_line(
                            &"!".yellow().to_string(),
                            key.yellow().bold().to_string(),
                            display_value.yellow().to_string(),
                            Some("<invalid>".yellow().italic().to_string()),
                        );
                    } else {
                        // unchanged parameter
                        Self::print_history_param_line("", key.bold().to_string(), display_value, None);
                    }
                }

                // add "+" prefix to new parameters - whole line green
                for key in &new_params {
                    println!("{} {}: {}", "+".green(), key.green().bold(), "<new>".green().italic());
                }

                let options = [
                    ("y", t!("history-action-use-last"), HistoryParameterAction::UseLast),
                    ("e", t!("history-action-edit-last"), HistoryParameterAction::EditLast),
                    ("r", t!("history-action-refill"), HistoryParameterAction::Refill),
                ];
                let default_key = if has_param_changes { "r" } else { "y" };
                let input_hint = options.iter().map(|(key, _, _)| *key).collect::<Vec<_>>().join("/");

                println!();
                println!("{}:", t!("action-prompt"));
                for (key, label, _) in &options {
                    println!("  {}  {}", key, label);
                }

                loop {
                    let input = prompt::handle_input(prompt::with_prompt_kind(prompt::PromptKind::Input, || {
                        dialoguer::Input::with_theme(&dialoguer::theme::ColorfulTheme::default())
                            .with_prompt(
                                t!("action-input", "keys" => input_hint.clone(), "default" => default_key.to_string()),
                            )
                            .allow_empty(true)
                            .interact_text()
                    }))?;

                    let value = input.trim().to_lowercase();
                    let value = if value.is_empty() { default_key } else { value.as_str() };

                    if let Some((_, _, action)) = options.iter().find(|(key, _, _)| *key == value) {
                        break Some(*action);
                    }
                    println!("{}", t!("action-invalid", "keys" => input_hint.clone()).yellow());
                }
            })
    }

    /// process history parameters and merge with latest config
    pub fn merge_parameters(
        history_item: &HistoryEntry,
        current_parameters: &[JenkinsJobParameter],
    ) -> HashMap<String, ParamInfo> {
        let current_param_names: HashSet<String> = current_parameters.iter().map(|param| param.name.clone()).collect();

        // merge history parameters with latest config
        let mut merged_params = history_item.params.clone().unwrap_or_default();

        // remove parameters that no longer exist
        merged_params.retain(|key, _| current_param_names.contains(key));

        // add new parameters (use default value)
        for param in current_parameters {
            if let Some(param_info) = merged_params.get_mut(&param.name) {
                if let Some(param_type) = &param.param_type {
                    param_info.r#type = param_type.clone();
                }
            }
            if !merged_params.contains_key(&param.name) {
                if let Some(default_value) = &param.default_value {
                    merged_params.insert(
                        param.name.clone(),
                        ParamInfo {
                            value: default_value.clone(),
                            r#type: param.param_type.clone().unwrap_or(ParamType::String),
                        },
                    );
                }
            }
        }

        // fix invalid choice values
        for param in current_parameters {
            if let Some(choices) = &param.choices {
                if let Some(param_info) = merged_params.get_mut(&param.name) {
                    if param_info.r#type == ParamType::Choice && !choices.contains(&param_info.value) {
                        // if history value is no longer valid, use default value or first option
                        param_info.value = param
                            .default_value
                            .clone()
                            .unwrap_or_else(|| choices.first().map_or(String::new(), |c| c.clone()));
                    }
                }
            }
        }

        merged_params
    }

    /// Apply previous parameter values as defaults to the latest Jenkins parameter definitions.
    pub fn apply_history_defaults(
        history_item: &HistoryEntry,
        mut current_parameters: Vec<JenkinsJobParameter>,
    ) -> Vec<JenkinsJobParameter> {
        let merged_params = Self::merge_parameters(history_item, &current_parameters);

        for param in &mut current_parameters {
            if let Some(param_info) = merged_params.get(&param.name) {
                param.default_value = Some(param_info.value.clone());
            }
        }

        current_parameters
    }

    /// Clean up history entries for projects that no longer exist in the provided list
    pub fn cleanup_obsolete_projects<T>(&mut self, existing_projects: &[T], base_url: &str) -> Result<Vec<String>>
    where
        T: AsRef<str>,
    {
        let set: HashSet<&str> = existing_projects.iter().map(|p| p.as_ref()).collect();
        let prev_entries = self.entries.clone();
        let mut removed_names = Vec::new();
        self.entries.retain(|entry| {
            let url_matches = job_url_belongs_to_scope(&entry.job_url, base_url);
            let keep = !url_matches || set.contains(entry.name.as_str());
            if !keep {
                removed_names.push(entry.name.clone());
            }
            keep
        });
        if !removed_names.is_empty() {
            if let Err(err) = self.save_history() {
                self.entries = prev_entries;
                return Err(err);
            }
        }
        Ok(removed_names)
    }
}

fn urls_match_exact(a: &str, b: &str) -> bool {
    let (Some(parsed_a), Some(parsed_b)) = (parse_http_url(a), parse_http_url(b)) else {
        return raw_urls_match_exact(a, b);
    };

    same_http_origin(&parsed_a, &parsed_b)
        && parsed_a.query() == parsed_b.query()
        && normalized_path_segments(&parsed_a) == normalized_path_segments(&parsed_b)
}

fn job_url_belongs_to_scope(entry_job_url: &str, scope_url: &str) -> bool {
    let (Some(entry), Some(scope)) = (parse_http_url(entry_job_url), parse_http_url(scope_url)) else {
        // Conservative fallback for schemeless/non-HTTP(S) legacy values: exact raw match only,
        // never prefix-match or assume a scheme.
        return raw_urls_match_exact(entry_job_url, scope_url);
    };

    if !same_http_origin(&entry, &scope) {
        return false;
    }

    if scope.query().is_some() && entry.query() != scope.query() {
        return false;
    }

    let entry_segs = normalized_path_segments(&entry);
    let scope_segs = normalized_path_segments(&scope);

    if entry_segs == scope_segs {
        return true;
    }

    // When `scope_url` itself is a Job URL (contains a `job` segment), require an exact job match.
    if scope_segs.contains(&"job") {
        return false;
    }

    let Some(remaining) = entry_segs.strip_prefix(scope_segs.as_slice()) else {
        return false;
    };

    // Standard Jenkins job URLs under the service context path (including nested folders),
    // plus legacy single-segment URLs without `/job/` directly under the service root.
    is_job_path_segments(remaining) || (!entry_segs.contains(&"job") && remaining.len() == 1)
}
