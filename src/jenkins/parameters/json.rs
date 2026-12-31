use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::collections::HashSet;

use super::{normalize_default_value, resolve_param_type};
use crate::jenkins::JenkinsJobParameter;

#[derive(Debug, Default, Deserialize)]
struct JenkinsParametersApiResponse {
    #[serde(default)]
    actions: Vec<Option<JenkinsParametersAction>>,
    #[serde(default)]
    property: Vec<Option<JenkinsParametersProperty>>,
}

#[derive(Debug, Default, Deserialize)]
struct JenkinsParametersAction {
    #[serde(rename = "parameterDefinitions", default)]
    parameter_definitions: Vec<JenkinsApiParameterDefinition>,
}

#[derive(Debug, Default, Deserialize)]
struct JenkinsParametersProperty {
    #[serde(rename = "_class")]
    class: Option<String>,
    #[serde(rename = "parameterDefinitions", default)]
    parameter_definitions: Vec<JenkinsApiParameterDefinition>,
}

#[derive(Debug, Default, Deserialize)]
struct JenkinsApiParameterDefinition {
    #[serde(rename = "_class")]
    class: Option<String>,
    #[serde(rename = "type")]
    type_field: Option<String>,
    name: Option<String>,
    description: Option<String>,
    #[serde(rename = "defaultParameterValue")]
    default_parameter_value: Option<JenkinsApiDefaultParameterValue>,
    #[serde(default)]
    choices: Vec<JsonValue>,
    trim: Option<bool>,
    #[serde(rename = "credentialType")]
    credential_type: Option<String>,
    required: Option<bool>,
    filter: Option<String>,
    #[serde(rename = "projectName")]
    project_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct JenkinsApiDefaultParameterValue {
    value: Option<JsonValue>,
}

fn json_value_to_string(value: &JsonValue) -> Option<String> {
    match value {
        JsonValue::Null => None,
        JsonValue::String(s) => Some(s.clone()),
        JsonValue::Bool(b) => Some(b.to_string()),
        JsonValue::Number(n) => Some(n.to_string()),
        JsonValue::Array(_) | JsonValue::Object(_) => Some(value.to_string()),
    }
}

/// Parse Jenkins job parameters from the remote API JSON response.
pub fn parse_job_parameters_from_json(json_data: &JsonValue) -> Vec<JenkinsJobParameter> {
    let response: JenkinsParametersApiResponse = serde_json::from_value(json_data.clone()).unwrap_or_default();
    let mut parameters = Vec::new();
    let mut seen_names = HashSet::new();

    let mut push_definitions = |definitions: Vec<JenkinsApiParameterDefinition>| {
        for definition in definitions {
            let JenkinsApiParameterDefinition {
                class,
                type_field,
                name,
                description,
                default_parameter_value,
                choices,
                trim,
                credential_type,
                required,
                filter,
                project_name,
            } = definition;

            let Some(name) = name else { continue };
            if !seen_names.insert(name.clone()) {
                continue;
            }

            let param_type = resolve_param_type(class.as_deref()).or_else(|| resolve_param_type(type_field.as_deref()));
            if param_type.is_none() {
                continue;
            }

            let default_value = default_parameter_value
                .as_ref()
                .and_then(|value| value.value.as_ref())
                .and_then(json_value_to_string);

            let default_value = normalize_default_value(param_type.as_ref(), default_value);

            let parsed_choices: Vec<String> = choices.iter().filter_map(json_value_to_string).collect();
            let choices = if parsed_choices.is_empty() {
                None
            } else {
                Some(parsed_choices)
            };

            parameters.push(JenkinsJobParameter {
                param_type,
                name,
                description,
                default_value,
                choices,
                trim,
                required,
                credential_type,
                project_name,
                filter,
            });
        }
    };

    for action in response.actions.into_iter().flatten() {
        push_definitions(action.parameter_definitions);
    }

    for property in response.property.into_iter().flatten() {
        if property
            .class
            .as_ref()
            .map(|class_name| class_name == "hudson.model.ParametersDefinitionProperty")
            .unwrap_or(true)
        {
            push_definitions(property.parameter_definitions);
        }
    }

    parameters
}
