use anyhow::{anyhow, bail, Result};
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::collections::HashSet;

use super::{is_java_fqcn, normalize_default_value, resolve_param_type};
use crate::constants::ParamType;
use crate::jenkins::JenkinsJobParameter;

const INVALID_JSON_ERROR: &str = "Invalid Jenkins job parameters JSON response";
const PARAMETERS_PROPERTY_CLASS: &str = "hudson.model.ParametersDefinitionProperty";

fn optional_str<'a>(obj: &'a JsonMap<String, JsonValue>, key: &str) -> Result<Option<&'a str>> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(s)) => Ok(Some(s.as_str())),
        Some(_) => bail!(INVALID_JSON_ERROR),
    }
}

fn optional_bool(obj: &JsonMap<String, JsonValue>, key: &str) -> Result<Option<bool>> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Bool(b)) => Ok(Some(*b)),
        Some(_) => bail!(INVALID_JSON_ERROR),
    }
}

fn has_non_null_key(obj: &JsonMap<String, JsonValue>, key: &str) -> bool {
    obj.get(key).is_some_and(|v| !v.is_null())
}

fn has_error_marker(obj: &JsonMap<String, JsonValue>) -> bool {
    has_non_null_key(obj, "error") || has_non_null_key(obj, "errors") || has_non_null_key(obj, "exception")
}

fn scalar_json_to_string(value: &JsonValue) -> Result<Option<String>> {
    match value {
        JsonValue::Null => Ok(None),
        JsonValue::String(s) => Ok(Some(s.clone())),
        JsonValue::Bool(b) => Ok(Some(b.to_string())),
        JsonValue::Number(n) => Ok(Some(n.to_string())),
        JsonValue::Array(_) | JsonValue::Object(_) => bail!(INVALID_JSON_ERROR),
    }
}

fn parse_boolean_default_value(value: &JsonValue) -> Result<Option<String>> {
    match value {
        JsonValue::Null => Ok(None),
        JsonValue::Bool(b) => Ok(Some(b.to_string())),
        JsonValue::String(s) if s == "true" || s == "false" => Ok(Some(s.clone())),
        _ => bail!(INVALID_JSON_ERROR),
    }
}

fn is_plausible_unknown_json_param(
    class_name: Option<&str>,
    type_field: Option<&str>,
    def: &JsonMap<String, JsonValue>,
) -> bool {
    let has_valid_name = def
        .get("name")
        .and_then(JsonValue::as_str)
        .is_some_and(|name| !name.trim().is_empty());
    if !has_valid_name {
        return false;
    }
    class_name.is_some_and(is_java_fqcn)
        || type_field.is_some_and(|t| t.ends_with("ParameterDefinition") || t.ends_with("Parameter"))
}

fn parse_definition(
    value: &JsonValue,
    section_seen: &mut HashSet<String>,
    global_seen: &mut HashSet<String>,
) -> Result<Option<JenkinsJobParameter>> {
    let def = value.as_object().ok_or_else(|| anyhow!(INVALID_JSON_ERROR))?;
    if has_error_marker(def) {
        bail!(INVALID_JSON_ERROR);
    }

    let class_name = optional_str(def, "_class")?;
    let type_field = optional_str(def, "type")?;
    let class_type = resolve_param_type(class_name);
    let field_type = resolve_param_type(type_field);

    // Reject contradictory `_class` and `type` declarations (e.g. String vs Password).
    let param_type = match (class_type, field_type) {
        (Some(c), Some(t)) if c != t => bail!(INVALID_JSON_ERROR),
        (Some(_), None) if type_field.is_some() => bail!(INVALID_JSON_ERROR),
        (Some(c), _) => Some(c),
        (None, Some(t)) => Some(t),
        (None, None) => None,
    };

    let Some(param_type) = param_type else {
        // Unknown plugin parameter types are isolated and skipped without polluting deduplication,
        // while error objects or untyped records are rejected as corrupted metadata.
        if !is_plausible_unknown_json_param(class_name, type_field, def) {
            bail!(INVALID_JSON_ERROR);
        }
        return Ok(None);
    };

    let raw_name = optional_str(def, "name")?.ok_or_else(|| anyhow!(INVALID_JSON_ERROR))?;
    if raw_name.trim().is_empty() {
        bail!(INVALID_JSON_ERROR);
    }
    let name = raw_name.to_string();

    // Reject duplicate supported parameter names within the same section (`property` or `actions`),
    // while allowing first-wins deduplication across `actions` and `property` mirrors in public mode.
    if !section_seen.insert(name.clone()) {
        bail!(INVALID_JSON_ERROR);
    }

    let description = optional_str(def, "description")?.map(str::to_string);
    let trim = optional_bool(def, "trim")?;
    let credential_type = optional_str(def, "credentialType")?.map(str::to_string);
    let required = optional_bool(def, "required")?;
    let filter = optional_str(def, "filter")?.map(str::to_string);
    let project_name = optional_str(def, "projectName")?.map(str::to_string);

    let default_value = match def.get("defaultParameterValue") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Object(dpv)) => match dpv.get("value") {
            None | Some(JsonValue::Null) => None,
            Some(val) if param_type == ParamType::Boolean => parse_boolean_default_value(val)?,
            Some(_) if param_type == ParamType::Password => None,
            Some(val) => scalar_json_to_string(val)?,
        },
        Some(_) => bail!(INVALID_JSON_ERROR),
    };
    let default_value = normalize_default_value(Some(&param_type), default_value);

    let choices = match def.get("choices") {
        None | Some(JsonValue::Null) => {
            if param_type == ParamType::Choice {
                bail!(INVALID_JSON_ERROR);
            }
            None
        }
        Some(JsonValue::Array(items)) => {
            if param_type == ParamType::Choice {
                if items.is_empty() {
                    bail!(INVALID_JSON_ERROR);
                }
                let mut parsed = Vec::with_capacity(items.len());
                for item in items {
                    let choice = scalar_json_to_string(item)?.ok_or_else(|| anyhow!(INVALID_JSON_ERROR))?;
                    parsed.push(choice);
                }
                Some(parsed)
            } else if items.is_empty() {
                None
            } else {
                bail!(INVALID_JSON_ERROR);
            }
        }
        Some(_) => bail!(INVALID_JSON_ERROR),
    };

    if !global_seen.insert(name.clone()) {
        return Ok(None);
    }

    Ok(Some(JenkinsJobParameter {
        param_type: Some(param_type),
        name,
        description,
        default_value,
        choices,
        trim,
        required,
        credential_type,
        project_name,
        filter,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContainerMode {
    Actions,
    Property,
    ApiProperty,
}

fn parse_container_array(
    items: &[JsonValue],
    mode: ContainerMode,
    global_seen: &mut HashSet<String>,
    parameters: &mut Vec<JenkinsJobParameter>,
) -> Result<()> {
    let mut section_seen = HashSet::new();

    for item in items {
        if item.is_null() {
            continue;
        }
        let obj = item.as_object().ok_or_else(|| anyhow!(INVALID_JSON_ERROR))?;
        if has_error_marker(obj) {
            bail!(INVALID_JSON_ERROR);
        }
        let is_explicit_params_property = match mode {
            ContainerMode::Actions => false,
            ContainerMode::Property | ContainerMode::ApiProperty => match optional_str(obj, "_class")? {
                Some(PARAMETERS_PROPERTY_CLASS) => true,
                Some(_) => {
                    // In strict HTTP property-tree fallback mode, a non-parameter property carrying
                    // a `parameterDefinitions` array (e.g. misspelled `_class`) is ambiguous.
                    if mode == ContainerMode::ApiProperty
                        && obj.get("parameterDefinitions").is_some_and(JsonValue::is_array)
                    {
                        bail!(INVALID_JSON_ERROR);
                    }
                    continue;
                }
                None => false,
            },
        };

        let defs = match obj.get("parameterDefinitions") {
            Some(JsonValue::Array(defs)) => defs,
            None if !is_explicit_params_property => continue,
            Some(JsonValue::Null) if mode == ContainerMode::Actions => continue,
            // An explicit `ParametersDefinitionProperty` missing `parameterDefinitions` or holding
            // `null`/non-array is malformed and must not degrade silently to 0 parameters.
            _ => bail!(INVALID_JSON_ERROR),
        };

        for def in defs {
            if let Some(param) = parse_definition(def, &mut section_seen, global_seen)? {
                parameters.push(param);
            }
        }
    }
    Ok(())
}

fn parse_json_inner(json_data: &JsonValue, require_property_array: bool) -> Result<Vec<JenkinsJobParameter>> {
    let root = json_data.as_object().ok_or_else(|| anyhow!(INVALID_JSON_ERROR))?;
    if has_error_marker(root) {
        bail!(INVALID_JSON_ERROR);
    }

    let mut parameters = Vec::new();
    let mut global_seen = HashSet::new();

    if require_property_array {
        let property = match root.get("property") {
            Some(JsonValue::Array(items)) => items,
            _ => bail!(INVALID_JSON_ERROR),
        };
        parse_container_array(property, ContainerMode::ApiProperty, &mut global_seen, &mut parameters)?;
        return Ok(parameters);
    }

    let mut found_container = false;

    if let Some(actions_val) = root.get("actions") {
        if !actions_val.is_null() {
            let actions = actions_val.as_array().ok_or_else(|| anyhow!(INVALID_JSON_ERROR))?;
            found_container = true;
            parse_container_array(actions, ContainerMode::Actions, &mut global_seen, &mut parameters)?;
        }
    }

    if let Some(property_val) = root.get("property") {
        if !property_val.is_null() {
            let property = property_val.as_array().ok_or_else(|| anyhow!(INVALID_JSON_ERROR))?;
            found_container = true;
            parse_container_array(property, ContainerMode::Property, &mut global_seen, &mut parameters)?;
        }
    }

    if !found_container {
        bail!(INVALID_JSON_ERROR);
    }

    Ok(parameters)
}

/// Strictly parse the HTTP 403 fallback JSON API response (requires a trusted `property` array).
pub(crate) fn try_parse_job_parameters_from_json_api(json_data: &JsonValue) -> Result<Vec<JenkinsJobParameter>> {
    parse_json_inner(json_data, true)
}

/// Strictly parse Jenkins job parameters JSON for both `property` and legacy `actions` containers.
pub(crate) fn try_parse_job_parameters_from_json(json_data: &JsonValue) -> Result<Vec<JenkinsJobParameter>> {
    parse_json_inner(json_data, false)
}
