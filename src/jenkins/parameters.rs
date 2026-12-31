mod json;
mod xml;

use once_cell::sync::Lazy;
use std::collections::HashMap;

use crate::constants::{ParamType, DEFAULT_PARAM_VALUE};

pub use json::parse_job_parameters_from_json;
pub use xml::parse_job_parameters_from_xml;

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
