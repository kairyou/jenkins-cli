mod json;
mod plan;
mod xml;

#[cfg(test)]
mod tests;

use once_cell::sync::Lazy;
use serde_json::Value as JsonValue;
use std::collections::HashMap;

use crate::constants::{ParamType, DEFAULT_PARAM_VALUE};
use crate::jenkins::JenkinsJobParameter;

pub(crate) use json::{try_parse_job_parameters_from_json, try_parse_job_parameters_from_json_api};
pub(crate) use plan::{
    blocking_reason_message, is_submitted_param_value, plan_parameters, ParamPromptMode, ParameterBlockingIssue,
    ParameterPlan,
};
pub(crate) use xml::{try_parse_job_parameters_from_xml, try_parse_job_parameters_from_xml_bytes};

static PARAMETER_DEFINITIONS: Lazy<HashMap<&'static [u8], ParamType>> = Lazy::new(|| {
    HashMap::from([
        (b"hudson.model.StringParameterDefinition" as &[u8], ParamType::String),
        (b"hudson.model.TextParameterDefinition", ParamType::Text),
        (b"hudson.model.ChoiceParameterDefinition", ParamType::Choice),
        (b"hudson.model.BooleanParameterDefinition", ParamType::Boolean),
        (b"hudson.model.PasswordParameterDefinition", ParamType::Password),
    ])
});

fn resolve_param_type(class_name: Option<&str>) -> Option<ParamType> {
    let name = class_name?;
    if let Some(param_type) = PARAMETER_DEFINITIONS.get(name.as_bytes()) {
        return Some(param_type.clone());
    }
    match name {
        "StringParameterDefinition" => Some(ParamType::String),
        "TextParameterDefinition" => Some(ParamType::Text),
        "ChoiceParameterDefinition" => Some(ParamType::Choice),
        "BooleanParameterDefinition" => Some(ParamType::Boolean),
        "PasswordParameterDefinition" => Some(ParamType::Password),
        _ => None,
    }
}

fn normalize_default_value(param_type: Option<&ParamType>, value: Option<String>) -> Option<String> {
    if matches!(param_type, Some(ParamType::Password)) {
        Some(DEFAULT_PARAM_VALUE.to_string())
    } else {
        value
    }
}

fn is_java_fqcn(name: &str) -> bool {
    let mut count = 0usize;
    for seg in name.split('.') {
        let mut chars = seg.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return false;
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
            return false;
        }
        count += 1;
    }
    count >= 2
}

/// Parse Jenkins job parameters from XML data.
///
/// Returns an empty `Vec` if the input is malformed, non-Jenkins XML, or contains invalid
/// supported parameter definitions. Internal CLI paths use strict error-returning parsing instead.
pub fn parse_job_parameters_from_xml(xml_data: &str) -> Vec<JenkinsJobParameter> {
    try_parse_job_parameters_from_xml(xml_data).unwrap_or_default()
}

/// Parse Jenkins job parameters from the remote API JSON response.
///
/// Supports both `property` and legacy `actions` parameter containers. Returns an empty `Vec` if
/// the input is malformed or contains invalid supported parameter definitions. Internal CLI paths
/// use strict error-returning parsing instead.
pub fn parse_job_parameters_from_json(json_data: &JsonValue) -> Vec<JenkinsJobParameter> {
    try_parse_job_parameters_from_json(json_data).unwrap_or_default()
}
