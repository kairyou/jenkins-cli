use std::collections::{HashMap, HashSet};

use crate::constants::{ParamType, DEFAULT_PARAM_VALUE};
use crate::i18n::macros::t;
use crate::jenkins::{JenkinsJobParameter, ParamInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParameterBlockingReason {
    InvalidChoice,
    InvalidBoolean,
    PasswordDowngraded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParamPromptMode {
    /// Invalid choice or boolean: omit `.default(...)` on Choice/Boolean/Branch selectors.
    RequireExplicitSelection,
    /// Password downgraded to non-password: never prefill old secret, omit selector defaults,
    /// and require explicit confirmation before submitting an empty String/Text value.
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

    pub(crate) fn has_any_changes(&self) -> bool {
        self.has_blocking_issues() || self.has_non_blocking_changes()
    }

    pub(crate) fn all_saved_removed(&self, current_parameters: &[JenkinsJobParameter]) -> bool {
        current_parameters.is_empty() && !self.removed.is_empty()
    }

    pub(crate) fn prompt_modes(&self) -> HashMap<String, ParamPromptMode> {
        self.blocking_issues
            .iter()
            .map(|issue| {
                let mode = match issue.reason {
                    ParameterBlockingReason::PasswordDowngraded => ParamPromptMode::PasswordDowngraded,
                    ParameterBlockingReason::InvalidChoice | ParameterBlockingReason::InvalidBoolean => {
                        ParamPromptMode::RequireExplicitSelection
                    }
                };
                (issue.name.clone(), mode)
            })
            .collect()
    }

    /// Build safe editor definitions for `e`/`u`/`s` and management editing.
    ///
    /// Blocking parameters clear `default_value` so downgraded passwords are never prefilled into
    /// non-password prompts and invalid choices/booleans cannot silently reuse fallbacks.
    pub(crate) fn editor_definitions(&self, current_parameters: &[JenkinsJobParameter]) -> Vec<JenkinsJobParameter> {
        let blocking_names: HashSet<&str> = self.blocking_issues.iter().map(|issue| issue.name.as_str()).collect();
        let mut defs = current_parameters.to_vec();

        for param in &mut defs {
            if blocking_names.contains(param.name.as_str()) {
                param.default_value = None;
            } else if let Some(merged_info) = self.merged_params.get(&param.name) {
                param.default_value = Some(merged_info.value.clone());
            }
        }

        defs
    }
}

/// Returns whether a merged parameter value is actually sent in the Jenkins build form.
///
/// `DEFAULT_PARAM_VALUE` (`<DEFAULT>`) is omitted so Jenkins keeps its configured default secret.
pub(crate) fn is_submitted_param_value(value: &str) -> bool {
    value != DEFAULT_PARAM_VALUE
}

pub(crate) fn blocking_reason_message(reason: ParameterBlockingReason) -> String {
    match reason {
        ParameterBlockingReason::InvalidChoice => t!("preset-drift-reason-invalid-choice"),
        ParameterBlockingReason::InvalidBoolean => t!("preset-drift-reason-invalid-boolean"),
        ParameterBlockingReason::PasswordDowngraded => t!("preset-drift-reason-password-downgraded"),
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
