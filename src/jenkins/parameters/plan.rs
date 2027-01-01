use std::collections::{HashMap, HashSet};

use crate::constants::ParamType;
use crate::jenkins::{JenkinsJobParameter, ParamInfo};

/// Reconcile saved parameters (from a preset or history entry) against current Jenkins definitions.
pub(crate) fn merge_parameters(
    saved_params: &HashMap<String, ParamInfo>,
    current_parameters: &[JenkinsJobParameter],
) -> HashMap<String, ParamInfo> {
    let current_names: HashSet<&str> = current_parameters.iter().map(|param| param.name.as_str()).collect();
    let mut merged_params = saved_params.clone();
    merged_params.retain(|key, _| current_names.contains(key.as_str()));

    for param in current_parameters {
        if let Some(param_info) = merged_params.get_mut(&param.name) {
            if let Some(param_type) = &param.param_type {
                param_info.r#type = param_type.clone();
            }
        } else if let Some(default_value) = &param.default_value {
            merged_params.insert(
                param.name.clone(),
                ParamInfo {
                    value: default_value.clone(),
                    r#type: param.param_type.clone().unwrap_or(ParamType::String),
                },
            );
        }
    }

    for param in current_parameters {
        if let Some(choices) = &param.choices {
            if let Some(param_info) = merged_params.get_mut(&param.name) {
                if param_info.r#type == ParamType::Choice && !choices.contains(&param_info.value) {
                    param_info.value = param
                        .default_value
                        .clone()
                        .unwrap_or_else(|| choices.first().cloned().unwrap_or_default());
                }
            }
        }
    }

    merged_params
}

#[cfg(test)]
mod tests;
