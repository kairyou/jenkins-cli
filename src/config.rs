use anyhow::{Context, Result};
use colored::*;
use dialoguer::{theme::ColorfulTheme, FuzzySelect};
use dirs::home_dir;
use once_cell::sync::Lazy;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;
use toml_edit::{value, DocumentMut};

use crate::i18n::macros::t;
use crate::i18n::I18n;
use crate::jenkins::cookie::CookieStore;
use crate::migrations::migrate_config_yaml_to_toml;
use crate::models::{Config, GlobalConfig, JenkinsConfig};
use crate::persistence::lock::FileLock;
use crate::persistence::{
    atomic_write_file, create_file_if_absent, ensure_private_dir, format_toml_parse_error, path_exists,
    read_regular_file_to_string,
};
use crate::prompt;

use crate::utils::{
    clear_screen, is_job_path_segments, normalized_path_segments, parse_http_url, raw_urls_match_exact,
    same_http_origin,
};

pub const CONFIG_FILE: &str = ".jenkins.toml";
pub const DATA_DIR_NAME: &str = ".jenkins-cli";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CookiePersistTarget {
    pub(crate) index: usize,
    pub(crate) url: String,
    pub(crate) name: String,
    pub(crate) user: String,
    /// Cookie keys allowed to be written back to this config entry, derived strictly
    /// from the original config entry (never from CLI `-c` overrides).
    pub(crate) allowed_keys: Option<HashSet<String>>,
}

impl CookiePersistTarget {
    fn allowed_keys_from_entry(entry: &JenkinsConfig) -> Option<HashSet<String>> {
        entry
            .cookie_refresh
            .as_ref()
            .filter(|refresh| !refresh.cookie_updates.is_empty())
            .map(|refresh| refresh.cookie_updates.keys().cloned().collect())
            .or_else(|| {
                let keys = CookieStore::parse_cookie_keys(&entry.cookie);
                (!keys.is_empty()).then_some(keys)
            })
    }

    fn from_config_entry(index: usize, entry: &JenkinsConfig) -> Self {
        Self {
            index,
            url: entry.url.clone(),
            name: entry.name.clone(),
            user: entry.user.clone(),
            allowed_keys: Self::allowed_keys_from_entry(entry),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ServiceUrlMatch {
    /// Candidate matches the full Jenkins service/base URL before the first `/job/` segment.
    ServiceBase,
    /// Candidate URL matches the input URL exactly (same origin and normalized path segments).
    Exact,
}

fn match_service_url(input_url: &str, candidate_url: &str) -> Option<ServiceUrlMatch> {
    let (Some(input), Some(candidate)) = (parse_http_url(input_url), parse_http_url(candidate_url)) else {
        // Never strip scheme/protocol when URL parsing fails; only allow exact raw match.
        return raw_urls_match_exact(input_url, candidate_url).then_some(ServiceUrlMatch::Exact);
    };

    if !same_http_origin(&input, &candidate) {
        return None;
    }

    if candidate.query().is_some() && input.query() != candidate.query() {
        return None;
    }

    let input_segs = normalized_path_segments(&input);
    let cand_segs = normalized_path_segments(&candidate);

    if input_segs == cand_segs {
        return Some(ServiceUrlMatch::Exact);
    }

    if let Some(first_job_pos) = input_segs.iter().position(|&segment| segment == "job") {
        let service_segs = &input_segs[..first_job_pos];
        let job_segs = &input_segs[first_job_pos..];
        if cand_segs == service_segs && is_job_path_segments(job_segs) {
            return Some(ServiceUrlMatch::ServiceBase);
        }
    }

    None
}

fn urls_match_exact(a: &str, b: &str) -> bool {
    match_service_url(a, b) == Some(ServiceUrlMatch::Exact)
}

fn find_matching_service<'a>(services: &'a [JenkinsConfig], input_url: &str) -> Option<(usize, &'a JenkinsConfig)> {
    let mut best: Option<(ServiceUrlMatch, usize, &'a JenkinsConfig)> = None;
    for (index, service) in services.iter().enumerate() {
        if service.url.trim().is_empty() {
            continue;
        }
        let Some(rank) = match_service_url(input_url, &service.url) else {
            continue;
        };
        if best.as_ref().is_none_or(|(best_rank, _, _)| rank > *best_rank) {
            best = Some((rank, index, service));
        }
    }
    best.map(|(_, index, service)| (index, service))
}

fn resolve_enable_history(service: &JenkinsConfig, global: Option<&GlobalConfig>) -> bool {
    service
        .enable_history
        .or_else(|| global.and_then(|g| g.enable_history))
        .unwrap_or(true)
}

pub static CONFIG: Lazy<Mutex<Config>> = Lazy::new(|| {
    Mutex::new(Config {
        global: Some(GlobalConfig::default()),
        services: Vec::new(),
        jenkins: None,
    })
});

pub static DATA_DIR: Lazy<PathBuf> = Lazy::new(|| {
    let home_dir = home_dir().expect(&t!("get-home-dir-failed"));
    home_dir.join(DATA_DIR_NAME)
});

pub(crate) fn ensure_data_dir() -> Result<PathBuf> {
    let home_dir = home_dir().ok_or_else(|| anyhow::anyhow!(t!("get-home-dir-failed")))?;
    let data_dir = home_dir.join(DATA_DIR_NAME);
    ensure_private_dir(&data_dir)?;
    Ok(data_dir)
}

#[derive(Debug, Default, serde::Deserialize)]
struct ConfigFile {
    #[serde(default)]
    config: GlobalConfig,
    #[serde(default)]
    jenkins: Vec<JenkinsConfig>,
}

pub(crate) fn validate_config_toml(path: &Path, content: &str) -> Result<()> {
    toml::from_str::<ConfigFile>(content)
        .map(|_| ())
        .map_err(|err| anyhow::anyhow!(format_toml_parse_error(path, content, &err)))
}

pub async fn initialize_config(matches: &clap::ArgMatches) -> Result<(GlobalConfig, bool)> {
    let (global_config, service_step_enabled, _) = initialize_config_with_target(matches).await?;
    Ok((global_config, service_step_enabled))
}

pub(crate) async fn initialize_config_with_target(
    matches: &clap::ArgMatches,
) -> Result<(GlobalConfig, bool, Option<CookiePersistTarget>)> {
    let file_config = load_config()?;
    let global_config = file_config.config;
    let jenkins_configs = file_config.jenkins;

    apply_global_settings(&global_config);

    // println!("arg len: {}", std::env::args().len());
    let url_arg = matches.get_one::<String>("url");
    let cli_config = ["url", "user", "token", "cookie"]
        .iter()
        .fold(JenkinsConfig::default(), |mut config, &field| {
            if let Some(value) = matches.get_one::<String>(field) {
                match field {
                    "url" => config.url = value.to_string(),
                    "user" => config.user = value.to_string(),
                    "token" => config.token = value.to_string(),
                    "cookie" => config.cookie = value.to_string(),
                    _ => {}
                }
            }
            config
        });

    let has_valid_auth = |c: &JenkinsConfig| {
        let has_basic = !c.user.is_empty() && !c.token.is_empty();
        let has_cookie = !c.cookie.is_empty();
        let has_cookie_refresh = c
            .cookie_refresh
            .as_ref()
            .map(|refresh| !refresh.url.trim().is_empty())
            .unwrap_or(false);
        has_cookie || has_basic || has_cookie_refresh
    };

    if url_arg.is_none()
        && (jenkins_configs.is_empty() || jenkins_configs.iter().any(|c| c.url.is_empty() || !has_valid_auth(c)))
    {
        eprintln!("{}", t!("fill-required-config").yellow());
        println!("{}", t!("jenkins-login-instruction"));
        std::process::exit(1);
    }

    ensure_data_dir()?;

    let (need_select, mut persist_target) = {
        let mut config = CONFIG.lock().await;
        config.global = Some(global_config.clone());
        config.services = jenkins_configs.clone();

        match url_arg {
            Some(url) => {
                let (mut resolved_config, persist_target) = if config.services.is_empty() {
                    (cli_config.clone(), None)
                } else {
                    match find_matching_service(&config.services, url) {
                        Some((matched_index, matched)) => {
                            let matched = matched.clone();
                            let target = CookiePersistTarget::from_config_entry(matched_index, &matched);
                            let merged = JenkinsConfig {
                                url: cli_config.url.clone(),
                                user: if cli_config.user.is_empty() {
                                    matched.user
                                } else {
                                    cli_config.user
                                },
                                token: if cli_config.token.is_empty() {
                                    matched.token
                                } else {
                                    cli_config.token
                                },
                                cookie: if cli_config.cookie.is_empty() {
                                    matched.cookie
                                } else {
                                    cli_config.cookie
                                },
                                ..matched
                            };
                            (merged, Some(target))
                        }
                        None => (cli_config, None),
                    }
                };
                resolved_config.enable_history = Some(resolve_enable_history(&resolved_config, Some(&global_config)));
                config.jenkins = Some(resolved_config);
                (false, persist_target)
            }
            None => (!config.services.is_empty(), None),
        }
    };

    if need_select {
        #[cfg(unix)]
        if jenkins_configs.len() > 1 {
            // Synchronously install Tokio's process-wide SIGINT handler before the initial service
            // menu enters `dialoguer::FuzzySelect` (before the global Ctrl+C loop starts in `cli::run`).
            // Tokio keeps the OS handler installed for the process lifetime even after dropping the
            // returned `Signal`, so `console`'s `raise(SIGINT)` on Ctrl+C does not terminate the process
            // and lets `dialoguer` return `Err(Interrupted)` cleanly without triggering double-press exit.
            let _sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .map_err(|e| anyhow::anyhow!("Failed to register Ctrl+C signal handler: {}", e))?;
        }
        persist_target = select_jenkins_service_with_target().await?;
    }

    let service_step_enabled = url_arg.is_none() && !jenkins_configs.is_empty() && jenkins_configs.len() > 1;
    Ok((global_config, service_step_enabled, persist_target))
}

pub async fn select_jenkins_service() -> Result<()> {
    let _ = select_jenkins_service_with_target().await?;
    Ok(())
}

pub(crate) async fn select_jenkins_service_with_target() -> Result<Option<CookiePersistTarget>> {
    let mut config = CONFIG.lock().await;
    let services = config.services.clone();

    let (selected_index, selected_config) = if services.len() > 1 {
        let service_names: Vec<String> = services.iter().map(|c| c.name.clone()).collect();
        let selection =
            prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelectVim, || {
                FuzzySelect::with_theme(&ColorfulTheme::default())
                    .with_prompt(t!("select-jenkins"))
                    .items(&service_names)
                    .default(0)
                    .vim_mode(true) // Esc, j|k
                    .interact_opt()
            }));

        match selection {
            Some(idx) => (idx, services[idx].clone()),
            None => {
                // Ctrl+C or Esc/q at service selection - restore terminal and exit cleanly.
                clear_screen();
                crate::utils::prepare_terminal_for_exit();
                println!("{}", t!("bye"));
                std::process::exit(0);
            }
        }
    } else {
        (0, services[0].clone())
    };

    let persist_target = CookiePersistTarget::from_config_entry(selected_index, &selected_config);

    let enable_history = resolve_enable_history(&selected_config, config.global.as_ref());
    config.jenkins = Some(JenkinsConfig {
        enable_history: Some(enable_history),
        ..selected_config
    });

    Ok(Some(persist_target))
}

/// Persist cookie for matched Jenkins service in config file.
/// Returns true if the cookie is already current or was written.
pub fn persist_cookie_for_url(url: &str, cookie: &str) -> Result<bool> {
    let home_dir = home_dir().ok_or_else(|| anyhow::anyhow!(t!("get-home-dir-failed")))?;
    let config_path = home_dir.join(CONFIG_FILE);
    persist_cookie_by_url_in_file(&config_path, url, cookie)
}

/// Merge allowed cookie updates into the exact config entry selected or matched by the CLI.
pub(crate) fn persist_cookie_updates_for_target(
    target: &CookiePersistTarget,
    allowed_updates: &[(String, String)],
) -> Result<bool> {
    let home_dir = home_dir().ok_or_else(|| anyhow::anyhow!(t!("get-home-dir-failed")))?;
    let config_path = home_dir.join(CONFIG_FILE);
    persist_cookie_updates_in_file(&config_path, target, allowed_updates)
}

fn set_table_cookie_preserving_decor(table: &mut toml_edit::Table, cookie: impl Into<String>) {
    let cookie = cookie.into();
    if let Some(existing_val) = table.get("cookie").and_then(|item| item.as_value()) {
        let mut updated = toml_edit::Value::from(cookie);
        *updated.decor_mut() = existing_val.decor().clone();
        table["cookie"] = toml_edit::Item::Value(updated);
    } else {
        table["cookie"] = value(cookie);
    }
}

fn entry_matches_target_identity(entry: &JenkinsConfig, target: &CookiePersistTarget) -> bool {
    urls_match_exact(&entry.url, &target.url) && entry.name == target.name && entry.user == target.user
}

fn table_matches_target_identity(table: &toml_edit::Table, target: &CookiePersistTarget) -> bool {
    let table_url = table.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let table_name = table.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let table_user = table.get("user").and_then(|v| v.as_str()).unwrap_or("");
    urls_match_exact(table_url, &target.url) && table_name == target.name && table_user == target.user
}

enum CookieMutationOutcome {
    /// Entry not found, identity mismatched, or no effective allowed updates to apply.
    Skipped,
    /// Target already holds the desired cookie value; no disk write required.
    Unchanged,
    /// Target was mutated in `doc` and must be atomically persisted to disk.
    Changed,
}

/// Shared locked critical section for config cookie persistence:
/// acquires `.jenkins.toml.lock`, re-reads and strictly validates the latest `ConfigFile`
/// (rejecting syntax and type errors without overwriting), applies the targeted `toml_edit`
/// mutation, and atomically writes back only when changed.
fn mutate_config_cookies_locked<F>(config_path: &Path, op: F) -> Result<bool>
where
    F: FnOnce(&ConfigFile, &mut DocumentMut) -> Result<CookieMutationOutcome>,
{
    if !path_exists(config_path)? {
        return Ok(false);
    }

    let _lock = FileLock::acquire(config_path)?;
    if !path_exists(config_path)? {
        return Ok(false);
    }

    let content = read_regular_file_to_string(config_path)?;
    let parsed_config = if content.trim().is_empty() {
        ConfigFile::default()
    } else {
        toml::from_str::<ConfigFile>(&content)
            .map_err(|err| anyhow::anyhow!(format_toml_parse_error(config_path, &content, &err)))?
    };
    let mut doc = content
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("Failed to parse {}: invalid TOML syntax", config_path.display()))?;

    match op(&parsed_config, &mut doc)? {
        CookieMutationOutcome::Skipped => Ok(false),
        CookieMutationOutcome::Unchanged => Ok(true),
        CookieMutationOutcome::Changed => {
            let rendered = doc.to_string();
            atomic_write_file(config_path, rendered.as_bytes())?;
            Ok(true)
        }
    }
}

fn persist_cookie_updates_in_file(
    config_path: &Path,
    target: &CookiePersistTarget,
    allowed_updates: &[(String, String)],
) -> Result<bool> {
    let Some(startup_allowed) = target.allowed_keys.as_ref().filter(|keys| !keys.is_empty()) else {
        return Ok(false);
    };
    if !allowed_updates.iter().any(|(key, _)| startup_allowed.contains(key)) {
        return Ok(false);
    }
    if crate::utils::debug_enabled() {
        crate::utils::debug_line(&format!(
            "[debug] persist_cookie_updates: path={}, index={}",
            config_path.display(),
            target.index
        ));
    }

    mutate_config_cookies_locked(config_path, |parsed_config, doc| {
        let Some(latest_entry) = parsed_config.jenkins.get(target.index) else {
            return Ok(CookieMutationOutcome::Skipped);
        };
        if !entry_matches_target_identity(latest_entry, target) {
            if crate::utils::debug_enabled() {
                crate::utils::debug_line(&format!(
                    "[debug] persist_cookie_updates: entry at index={} no longer matches source identity; skipping",
                    target.index
                ));
            }
            return Ok(CookieMutationOutcome::Skipped);
        }

        // Intersect startup-authorized keys with latest on-disk authorized keys to protect user
        // revocations and CLI `-c` temporary keys while still allowing first-time `cookie_updates`
        // writes when no `cookie` field exists yet.
        let Some(latest_allowed) = CookiePersistTarget::allowed_keys_from_entry(latest_entry) else {
            return Ok(CookieMutationOutcome::Skipped);
        };
        let effective_updates: Vec<(&String, &String)> = allowed_updates
            .iter()
            .filter(|(key, _)| startup_allowed.contains(key) && latest_allowed.contains(key))
            .map(|(k, v)| (k, v))
            .collect();
        if effective_updates.is_empty() {
            return Ok(CookieMutationOutcome::Skipped);
        }

        let Some(jenkins) = doc["jenkins"].as_array_of_tables_mut() else {
            return Ok(CookieMutationOutcome::Skipped);
        };
        let Some(table) = jenkins.get_mut(target.index) else {
            return Ok(CookieMutationOutcome::Skipped);
        };
        if !table_matches_target_identity(table, target) {
            return Ok(CookieMutationOutcome::Skipped);
        }

        let existing = table.get("cookie").and_then(|v| v.as_str()).unwrap_or("");
        let existing_map = CookieStore::parse_cookie_map(existing);
        let mut updated_map = existing_map.clone();
        for (key, val) in effective_updates {
            updated_map.insert(key.clone(), val.clone());
        }
        if updated_map == existing_map {
            return Ok(CookieMutationOutcome::Unchanged);
        }

        let merged = CookieStore::cookie_map_to_string(updated_map);
        set_table_cookie_preserving_decor(table, merged);
        Ok(CookieMutationOutcome::Changed)
    })
}

fn persist_cookie_by_url_in_file(config_path: &Path, target_url: &str, cookie: &str) -> Result<bool> {
    if crate::utils::debug_enabled() {
        crate::utils::debug_line(&format!(
            "[debug] persist_cookie_for_url: path={}, url={}",
            config_path.display(),
            target_url
        ));
    }

    mutate_config_cookies_locked(config_path, |_parsed_config, doc| {
        if let Some(jenkins) = doc["jenkins"].as_array_of_tables_mut() {
            if let Some(table) = jenkins.iter_mut().find(|table| {
                table
                    .get("url")
                    .and_then(|v| v.as_str())
                    .is_some_and(|table_url| urls_match_exact(table_url, target_url))
            }) {
                let existing = table.get("cookie").and_then(|v| v.as_str()).unwrap_or("");
                if existing == cookie {
                    return Ok(CookieMutationOutcome::Unchanged);
                }
                set_table_cookie_preserving_decor(table, cookie);
                return Ok(CookieMutationOutcome::Changed);
            }
        }
        Ok(CookieMutationOutcome::Skipped)
    })
}

/// Apply global settings from the global configuration
fn apply_global_settings(global_config: &GlobalConfig) {
    // println!("global_settings: {:?}", global_config);
    if let Some(locale) = &global_config.locale {
        I18n::set_locale(locale);
    }
    // if let Some(log_level) = &global_config.log_level {
    //     set_log_level(log_level);
    // }
}

const DEFAULT_CONFIG_CONTENT: &str = r#"[config]
# locale = "en-US"
# enable_history = true
# check_update = true
# timeout = 30
# follow_downstream = false

[[jenkins]]
name = ""
url = ""
user = ""
token = ""
# includes = ["*"]
# excludes = []
"#;

/// Load or create the Jenkins configuration file
fn load_config() -> Result<ConfigFile> {
    let home_dir = home_dir().ok_or_else(|| anyhow::anyhow!(t!("get-home-dir-failed")))?;
    let config_path = home_dir.join(CONFIG_FILE);
    load_config_from_path(&config_path)
}

fn load_config_from_path(config_path: &Path) -> Result<ConfigFile> {
    if !path_exists(config_path)? {
        let yaml_path = config_path.with_extension("yaml");
        if path_exists(&yaml_path)? {
            migrate_config_yaml_to_toml(&config_path.to_path_buf())
                .with_context(|| format!("Failed to migrate legacy config {}", yaml_path.display()))?;
        } else {
            create_file_if_absent(config_path, DEFAULT_CONFIG_CONTENT.as_bytes())
                .with_context(|| format!("{}: {}", t!("write-default-config-failed"), config_path.display()))?;
        }
    }

    println!("{}: '{}'", t!("config-file"), config_path.display());
    let content = read_regular_file_to_string(config_path)
        .with_context(|| format!("{}: {}", t!("read-config-file-failed"), config_path.display()))?;
    if content.trim().is_empty() {
        return Ok(ConfigFile::default());
    }
    toml::from_str::<ConfigFile>(&content)
        .map_err(|err| anyhow::anyhow!(format_toml_parse_error(config_path, &content, &err)))
}

#[cfg(test)]
mod tests;
