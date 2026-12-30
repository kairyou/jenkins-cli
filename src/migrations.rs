use crate::config::{ensure_data_dir, validate_config_toml};
use crate::constants::ParamType;
use crate::i18n::macros::t;
use crate::jenkins::history::{History, HISTORY_FILE};
use crate::jenkins::ParamInfo;
use crate::persistence::{
    atomic_write_file, create_file_if_absent, format_toml_parse_error, path_exists, read_regular_file_to_string,
    CreateOutcome,
};
use anyhow::{anyhow, bail, Context, Result};
use dirs::home_dir;
use indexmap::IndexMap;
use serde_json::json;
use serde_json::Value as JsonValue;
use std::fs;
use std::path::{Path, PathBuf};

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table};

pub const CURRENT_HISTORY_VERSION: u32 = 1; // latest version

const NULLABLE_LEGACY_CONFIG_FIELDS: &[&str] = &[
    "user",
    "token",
    "cookie",
    "includes",
    "excludes",
    "enable_history",
    "cookie_refresh",
];

fn parse_legacy_yaml<T: serde::de::DeserializeOwned>(path: &Path, content: &str) -> Result<T> {
    // Match serde_yaml's scalar and merge-key handling for existing files.
    let options = serde_saphyr::options! {
        strict_booleans: true,
        merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
    };
    serde_saphyr::from_str_with_options(content, options).map_err(|_| {
        anyhow!(
            "Failed to parse legacy YAML {}: invalid YAML syntax or structure",
            path.display()
        )
    })
}

fn toml_basic_string_value(s: &str) -> Result<toml_edit::Value> {
    // Reuse serde_json's double-quoted string escaping and additionally escape raw U+007F (DEL),
    // which TOML basic strings forbid unescaped.
    let encoded = serde_json::to_string(s)
        .map_err(|_| anyhow!("Failed to encode TOML string value"))?
        .replace('\u{007F}', "\\u007F");
    encoded
        .parse::<toml_edit::Value>()
        .map_err(|_| anyhow!("Failed to construct TOML string value"))
}

fn render_legacy_config_yaml_to_toml(yaml_path: &Path, yml_content: &str) -> Result<String> {
    let configs: Vec<IndexMap<String, JsonValue>> = parse_legacy_yaml(yaml_path, yml_content)?;

    let mut doc = DocumentMut::new();
    let mut config_table = Table::new();
    config_table.decor_mut().set_suffix("\n# locale = \"en-US\"");
    doc.insert("config", Item::Table(config_table));

    if !configs.is_empty() {
        let mut jenkins_tables = ArrayOfTables::new();
        for config in configs {
            let mut table = Table::new();
            table.decor_mut().set_prefix("\n");
            // IndexMap retains the original YAML field order.
            for (key, value) in config {
                match value {
                    JsonValue::String(s) => {
                        table.insert(&key, Item::Value(toml_basic_string_value(&s)?));
                    }
                    JsonValue::Bool(b) => {
                        table.insert(&key, toml_edit::value(b));
                    }
                    JsonValue::Array(seq) => {
                        let mut arr = Array::new();
                        for (i, item) in seq.into_iter().enumerate() {
                            let Some(s) = item.as_str() else {
                                bail!(
                                    "Unsupported non-string array element in legacy config {}",
                                    yaml_path.display()
                                );
                            };
                            let mut val = toml_basic_string_value(s)?;
                            if i > 0 {
                                val.decor_mut().set_prefix(" ");
                            }
                            arr.push_formatted(val);
                        }
                        table.insert(&key, toml_edit::value(arr));
                    }
                    JsonValue::Null => {
                        if !NULLABLE_LEGACY_CONFIG_FIELDS.contains(&key.as_str()) {
                            bail!("Unsupported null value in legacy config {}", yaml_path.display());
                        }
                    }
                    _ => {
                        bail!("Unsupported field value in legacy config {}", yaml_path.display());
                    }
                }
            }
            jenkins_tables.push(table);
        }
        doc.insert("jenkins", Item::ArrayOfTables(jenkins_tables));
    }

    let toml_content = doc.to_string();
    // Validate generated TOML against the real `ConfigFile` schema before writing any files.
    validate_config_toml(yaml_path, &toml_content)?;
    Ok(toml_content)
}

/// Migrate config from yaml to toml
#[allow(clippy::ptr_arg)]
pub fn migrate_config_yaml_to_toml(config_path: &PathBuf) -> Result<()> {
    let yaml_path = config_path.with_extension("yaml");
    if path_exists(config_path)? {
        return Ok(());
    }
    if !path_exists(&yaml_path)? {
        return Ok(());
    }
    let bak_path = yaml_path.with_extension("yaml.bak");
    if path_exists(&bak_path)? {
        bail!(
            "Legacy config backup {} already exists; refusing to overwrite existing backup",
            bak_path.display()
        );
    }

    let yml_content = read_regular_file_to_string(&yaml_path)?;
    let toml_content = render_legacy_config_yaml_to_toml(&yaml_path, &yml_content)?;

    // Write backup without overwriting any existing `.yaml.bak`.
    if create_file_if_absent(&bak_path, yml_content.as_bytes())? == CreateOutcome::AlreadyExists {
        bail!(
            "Legacy config backup {} already exists; refusing to overwrite existing backup",
            bak_path.display()
        );
    }

    // Create `.jenkins.toml` without overwriting any concurrently created file.
    match create_file_if_absent(config_path, toml_content.as_bytes()) {
        Ok(CreateOutcome::Created) => {
            fs::remove_file(&yaml_path)?;
            Ok(())
        }
        Ok(CreateOutcome::AlreadyExists) => {
            let _ = fs::remove_file(&bak_path);
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&bak_path);
            Err(err)
        }
    }
}

/// Migrate history from yaml to toml (v0)
#[allow(clippy::ptr_arg)]
pub fn migrate_history_yaml_to_toml(yaml_path: &PathBuf, toml_path: &PathBuf) -> Result<()> {
    if !path_exists(yaml_path)? {
        return Ok(());
    }
    if path_exists(toml_path)? {
        bail!(
            "Legacy history file {} conflicts with existing {}; refusing to overwrite",
            yaml_path.display(),
            toml_path.display()
        );
    }

    let yaml_content = read_regular_file_to_string(yaml_path)?;
    // HistoryItem: job_url/name/display_name/user_params(key=value)/created_at/completed_at
    let yaml_entries: Vec<JsonValue> = parse_legacy_yaml(yaml_path, &yaml_content)?;

    let mut entries = Vec::with_capacity(yaml_entries.len());
    for entry in yaml_entries {
        let Some(entry_obj) = entry.as_object() else {
            bail!(
                "Invalid legacy history entry in {}: expected mapping",
                yaml_path.display()
            );
        };
        let mut json_entry = serde_json::Map::new();

        if let Some(val) = entry_obj.get("job_url").filter(|v| !v.is_null()) {
            let s = val
                .as_str()
                .ok_or_else(|| anyhow!("Invalid job_url in legacy history {}", yaml_path.display()))?;
            json_entry.insert("job_url".to_string(), JsonValue::String(s.to_string()));
        }
        if let Some(val) = entry_obj.get("name").filter(|v| !v.is_null()) {
            let s = val
                .as_str()
                .ok_or_else(|| anyhow!("Invalid name in legacy history {}", yaml_path.display()))?;
            json_entry.insert("name".to_string(), JsonValue::String(s.to_string()));
        }
        if let Some(val) = entry_obj.get("display_name").filter(|v| !v.is_null()) {
            let s = val
                .as_str()
                .ok_or_else(|| anyhow!("Invalid display_name in legacy history {}", yaml_path.display()))?;
            json_entry.insert("display_name".to_string(), JsonValue::String(s.to_string()));
        }
        if let Some(val) = entry_obj.get("created_at").filter(|v| !v.is_null()) {
            let n = val
                .as_i64()
                .ok_or_else(|| anyhow!("Invalid created_at in legacy history {}", yaml_path.display()))?;
            json_entry.insert("created_at".to_string(), JsonValue::Number(n.into()));
        }
        if let Some(val) = entry_obj.get("completed_at").filter(|v| !v.is_null()) {
            let n = val
                .as_i64()
                .ok_or_else(|| anyhow!("Invalid completed_at in legacy history {}", yaml_path.display()))?;
            json_entry.insert("completed_at".to_string(), JsonValue::Number(n.into()));
        }
        let raw_params = match (
            entry_obj.get("user_params").filter(|v| !v.is_null()),
            entry_obj.get("params").filter(|v| !v.is_null()),
        ) {
            (Some(_), Some(_)) => bail!(
                "Conflicting params and user_params in legacy history {}",
                yaml_path.display()
            ),
            (Some(val), None) => Some(("user_params", val)),
            (None, Some(val)) => Some(("params", val)),
            (None, None) => None,
        };
        if let Some((field_name, val)) = raw_params {
            let param_map = val.as_object().ok_or_else(|| {
                anyhow!(
                    "Invalid {field_name} in legacy history {}: expected mapping",
                    yaml_path.display()
                )
            })?;
            let mut params = serde_json::Map::with_capacity(param_map.len());
            for (k, v) in param_map {
                let Some(s) = v.as_str() else {
                    bail!(
                        "Unsupported non-string parameter value in legacy history {}",
                        yaml_path.display()
                    );
                };
                params.insert(k.clone(), JsonValue::String(s.to_string()));
            }
            json_entry.insert("params".to_string(), JsonValue::Object(params));
        }
        entries.push(JsonValue::Object(json_entry));
    }

    let file_history = json!({
        "entries": entries,
        "version": 0
    });
    let content = toml::to_string(&file_history)?;

    // Validate the generated v0 history can cleanly upgrade to a valid v1 `History` before writing.
    let mut check_json = file_history;
    let _ = plan_history_upgrade(yaml_path, &content, &mut check_json)?;

    if create_file_if_absent(toml_path, content.as_bytes())? == CreateOutcome::AlreadyExists {
        bail!(
            "Legacy history file {} conflicts with existing {}; refusing to overwrite",
            yaml_path.display(),
            toml_path.display()
        );
    }
    fs::remove_file(yaml_path)?;
    Ok(())
}

/// Migrate old location of history file
#[allow(clippy::ptr_arg)]
pub fn migrate_history_location(history_path: &PathBuf) -> Result<()> {
    let home_dir = home_dir().ok_or_else(|| anyhow!(t!("get-home-dir-failed")))?;
    let old_path = home_dir.join(".jenkins_history.toml");
    migrate_history_location_from(&old_path, history_path)
}

pub(crate) fn migrate_history_location_from(old_path: &Path, history_path: &Path) -> Result<()> {
    if !path_exists(old_path)? {
        return Ok(());
    }
    if path_exists(history_path)? {
        bail!(
            "Legacy history file {} conflicts with existing {}; refusing to overwrite",
            old_path.display(),
            history_path.display()
        );
    }

    let content = read_regular_file_to_string(old_path)
        .with_context(|| format!("Failed to read legacy history {}", old_path.display()))?;
    if !content.trim().is_empty() {
        let mut json_value: JsonValue =
            toml::from_str(&content).map_err(|err| anyhow!(format_toml_parse_error(old_path, &content, &err)))?;
        let _ = plan_history_upgrade(old_path, &content, &mut json_value)?;
    }

    if create_file_if_absent(history_path, content.as_bytes())? == CreateOutcome::AlreadyExists {
        bail!(
            "Legacy history file {} conflicts with existing {}; refusing to overwrite",
            old_path.display(),
            history_path.display()
        );
    }
    fs::remove_file(old_path)?;
    Ok(())
}

/// Migrate history to the latest version
pub fn migrate_history() -> Result<()> {
    let data_dir = ensure_data_dir()?;
    let history_path = data_dir.join(HISTORY_FILE);
    let home_dir = home_dir().ok_or_else(|| anyhow!(t!("get-home-dir-failed")))?;
    let yaml_path = home_dir.join(".jenkins_history.yaml");
    let old_toml_path = home_dir.join(".jenkins_history.toml");

    if !path_exists(&history_path)? {
        if path_exists(&yaml_path)? && path_exists(&old_toml_path)? {
            bail!(
                "Multiple legacy history files exist ({} and {}); refusing to overwrite",
                yaml_path.display(),
                old_toml_path.display()
            );
        }
        migrate_history_yaml_to_toml(&yaml_path, &history_path)?;
        migrate_history_location_from(&old_toml_path, &history_path)?;
    }

    if !path_exists(&history_path)? {
        return Ok(());
    }

    let content = read_regular_file_to_string(&history_path)
        .with_context(|| format!("Failed to read history file {}", history_path.display()))?;

    if content.trim().is_empty() {
        // An empty current history.toml coexisting with a legacy source is ambiguous:
        // preserve all files and let the caller warn & disable history for this run.
        if path_exists(&yaml_path)? || path_exists(&old_toml_path)? {
            bail!(
                "Empty {} coexists with legacy history file; refusing to overwrite or ignore legacy data",
                history_path.display()
            );
        }
        return Ok(());
    }

    let mut json_value: JsonValue =
        toml::from_str(&content).map_err(|err| anyhow!(format_toml_parse_error(&history_path, &content, &err)))?;
    if let Some(migrated_toml) = plan_history_upgrade(&history_path, &content, &mut json_value)? {
        atomic_write_file(&history_path, migrated_toml.as_bytes()).context("Failed to write migrated history")?;
    }

    Ok(())
}

/// Validate a parsed history document and return `Ok(Some(v1_toml))` only when a verified
/// v0 -> v1 upgrade is required and the upgraded result deserializes cleanly as `History`.
fn plan_history_upgrade(path: &Path, raw_content: &str, json_value: &mut JsonValue) -> Result<Option<String>> {
    let Some(root_obj) = json_value.as_object() else {
        bail!("Invalid history format in {}: expected TOML table", path.display());
    };

    let version = match root_obj.get("version") {
        None => None,
        Some(value) => match value.as_u64() {
            Some(v) => Some(v),
            None => bail!("Invalid history file version in {}", path.display()),
        },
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

    let Some(entries) = root_obj.get("entries").and_then(JsonValue::as_array) else {
        bail!(
            "Invalid history format in {}: missing or non-array entries",
            path.display()
        );
    };

    let mut has_legacy_user_params = false;
    for entry in entries {
        let Some(entry_obj) = entry.as_object() else {
            bail!("Invalid history entry in {}: expected table", path.display());
        };
        let has_params = entry_obj.contains_key("params");
        let has_user_params = entry_obj.contains_key("user_params");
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

    if version == Some(CURRENT_HISTORY_VERSION as u64) {
        if has_legacy_user_params {
            bail!(
                "Version {} history {} cannot contain legacy user_params",
                CURRENT_HISTORY_VERSION,
                path.display()
            );
        }
        toml::from_str::<History>(raw_content)
            .map_err(|err| anyhow!(format_toml_parse_error(path, raw_content, &err)))?;
        return Ok(None);
    }

    // Only treat an unversioned file as already-v1 when no legacy `user_params` fields exist
    // AND it deserializes cleanly as the current `History` schema.
    if version.is_none() && !has_legacy_user_params && toml::from_str::<History>(raw_content).is_ok() {
        return Ok(None);
    }

    migrate_to_v1(json_value)?;
    let migrated_toml = toml::to_string(json_value).context("Failed to convert migrated history to TOML")?;
    toml::from_str::<History>(&migrated_toml)
        .map_err(|_| anyhow!("Migrated history for {} failed schema validation", path.display()))?;
    Ok(Some(migrated_toml))
}

// 1. add ParamInfo(type/value)
// 2. rename user_params to params
pub fn migrate_to_v1(json: &mut JsonValue) -> Result<()> {
    let entries = json
        .get_mut("entries")
        .and_then(JsonValue::as_array_mut)
        .ok_or_else(|| anyhow!("Invalid v0 history: missing or non-array entries"))?;

    for entry in entries {
        let Some(entry_obj) = entry.as_object_mut() else {
            bail!("Invalid v0 history entry: expected table");
        };

        let has_params = entry_obj.contains_key("params");
        let has_user_params = entry_obj.contains_key("user_params");
        if has_params && has_user_params {
            bail!("Invalid v0 history entry: cannot contain both params and user_params");
        }

        let params_key = if has_params {
            "params"
        } else if has_user_params {
            "user_params"
        } else {
            continue;
        };

        if let Some(params) = entry_obj.remove(params_key) {
            let JsonValue::Object(map) = params else {
                bail!("Invalid v0 history entry: {params_key} must be a table");
            };
            let mut new_map = serde_json::Map::new();
            for (key, value) in map {
                let converted = match value {
                    JsonValue::String(s) => {
                        let sensitive_keywords = ["password", "token"];
                        let param_type = if sensitive_keywords
                            .iter()
                            .any(|keyword| key.to_lowercase().contains(keyword))
                        {
                            ParamType::Password
                        } else {
                            ParamType::String
                        };
                        json!({
                            "value": s,
                            "type": param_type,
                        })
                    }
                    JsonValue::Object(ref _obj) if serde_json::from_value::<ParamInfo>(value.clone()).is_ok() => value,
                    _ => bail!("Unsupported parameter value for key in v0 history"),
                };
                new_map.insert(key, converted);
            }
            entry_obj.insert("params".to_string(), JsonValue::Object(new_map));
        }
    }

    json["version"] = json!(1);
    Ok(())
}

#[cfg(test)]
mod tests;
