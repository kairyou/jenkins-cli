use std::collections::{HashMap, HashSet};

use crate::constants::ParamType;
use crate::jenkins::{JenkinsJobParameter, ParamInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParameterBlockingReason {
    InvalidChoice,
    InvalidBoolean,
    PasswordDowngraded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParameterBlockingIssue {
    pub(crate) name: String,
    pub(crate) reason: ParameterBlockingReason,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ParameterPlan {
    pub(crate) merged_params: HashMap<String, ParamInfo>,
    pub(crate) added: Vec<String>,
    pub(crate) removed: Vec<String>,
    pub(crate) blocking_issues: Vec<ParameterBlockingIssue>,
}

impl ParameterPlan {
    pub(crate) fn has_blocking_issues(&self) -> bool {
        !self.blocking_issues.is_empty()
    }

    pub(crate) fn has_non_blocking_changes(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty()
    }
}

fn detect_blocking_reason(saved_info: &ParamInfo, param: &JenkinsJobParameter) -> Option<ParameterBlockingReason> {
    let current_type = param.param_type.as_ref()?;
    if saved_info.r#type == ParamType::Password && *current_type != ParamType::Password {
        return Some(ParameterBlockingReason::PasswordDowngraded);
    }
    match current_type {
        ParamType::Choice => param
            .choices
            .as_ref()
            .filter(|choices| !choices.contains(&saved_info.value))
            .map(|_| ParameterBlockingReason::InvalidChoice),
        ParamType::Boolean if !matches!(saved_info.value.as_str(), "true" | "false") => {
            Some(ParameterBlockingReason::InvalidBoolean)
        }
        _ => None,
    }
}

/// Reconcile saved parameters (from a preset or history entry) against current Jenkins definitions.
///
/// Preserves existing merge/fallback semantics in `merged_params` while detecting drift against
/// the current Jenkins definitions:
/// - Blocking drift: saved choice no longer valid, saved boolean not `true`/`false`, or saved
///   password parameter downgraded to a non-password parameter.
/// - Non-blocking drift: parameters added in Jenkins or removed from Jenkins.
///
/// Note: v2 `presets.toml` only persists `ParamType::Password`; non-password types deserialize as
/// `ParamType::String`, so non-password type differences are evaluated by current Jenkins type and
/// value validity rather than comparing stored non-password types.
pub(crate) fn plan_parameters(
    saved_params: &HashMap<String, ParamInfo>,
    current_parameters: &[JenkinsJobParameter],
) -> ParameterPlan {
    let current_names: HashSet<&str> = current_parameters.iter().map(|param| param.name.as_str()).collect();
    let mut merged_params = saved_params.clone();
    merged_params.retain(|key, _| current_names.contains(key.as_str()));

    let mut added = Vec::new();
    let mut seen_added = HashSet::new();
    for param in current_parameters {
        if let Some(param_info) = merged_params.get_mut(&param.name) {
            if let Some(param_type) = &param.param_type {
                param_info.r#type = param_type.clone();
            }
        } else {
            if !saved_params.contains_key(&param.name) && seen_added.insert(param.name.as_str()) {
                added.push(param.name.clone());
            }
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

    let mut blocking_issues = Vec::new();
    for param in current_parameters {
        if let Some(saved_info) = saved_params.get(&param.name) {
            if let Some(reason) = detect_blocking_reason(saved_info, param) {
                blocking_issues.push(ParameterBlockingIssue {
                    name: param.name.clone(),
                    reason,
                });
            }
        }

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

    let mut removed: Vec<String> = saved_params
        .keys()
        .filter(|name| !current_names.contains(name.as_str()))
        .cloned()
        .collect();
    removed.sort();

    ParameterPlan {
        merged_params,
        added,
        removed,
        blocking_issues,
    }
}

#[cfg(test)]
mod tests;
