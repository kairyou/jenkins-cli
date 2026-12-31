use colored::*;
use dialoguer::theme::ColorfulTheme;
use std::collections::{HashMap, HashSet};

use crate::constants::ParamType;
use crate::i18n::macros::t;
use crate::jenkins::{JenkinsJobParameter, ParamInfo};
use crate::prompt;
use crate::utils::{get_current_branch, get_git_branches};

/// Build branch picker options for GIT_BRANCH-like parameters.
///
/// Order priority is:
/// 1) manual input
/// 2) default branch
/// 3) current local branch
/// 4) remaining remote branches
///
/// Remove duplicate branch names while preserving first-seen order in the prioritized list.
pub(crate) fn build_branch_options(
    branches: &[String],
    default_branch: Option<&str>,
    current_branch: Option<&str>,
    manual_input: &str,
) -> Vec<String> {
    let mut options = Vec::new();
    options.push(manual_input.to_string());
    if let Some(default_branch) = default_branch.filter(|value| !value.is_empty()) {
        options.push(default_branch.to_string());
    }
    if let Some(current_branch) = current_branch.filter(|value| !value.is_empty()) {
        options.push(current_branch.to_string());
    }
    options.extend(branches.iter().cloned());

    let mut seen = HashSet::new();
    options
        .into_iter()
        .filter(|branch| seen.insert(branch.clone()))
        .collect()
}

pub(crate) fn default_choice_selection(choices: &[String], default_value: &str) -> usize {
    choices.iter().position(|choice| choice == default_value).unwrap_or(0)
}

/// Prompts the user to enter values for the given parameter definitions.
///
/// # Arguments
///
/// * `parameter_definitions` - The parameter definitions.
///
/// # Returns
///
/// `Some(HashMap)` with parameters, or `None` if user pressed Ctrl+C to go back
pub(crate) fn prompt_job_parameters(
    parameter_definitions: Vec<JenkinsJobParameter>,
) -> Option<HashMap<String, ParamInfo>> {
    let mut parameters = HashMap::new();
    let branches = get_git_branches();
    let branch_names = ["GIT_BRANCH", "gitBranch"];

    for param in parameter_definitions {
        let JenkinsJobParameter {
            param_type,
            name,
            description,
            default_value,
            choices,
            trim,
            ..
        } = param;
        let default_value = default_value.unwrap_or_else(|| "".to_string());
        let fmt_name = format!("'{}'", name.bold().yellow());
        let fmt_desc = description
            .as_ref()
            .map_or("".to_string(), |d| format!(" ({})", d.bold().blue()));
        // let fmt_choices = choices.as_ref().map_or("".to_string(), |c| {
        //     format!(" [可选值: {}]", c.join(", ").bold().green())
        // });
        let (final_value, param_type) = if let Some(choices) = choices.filter(|c| !c.is_empty()) {
            let default_selection = default_choice_selection(&choices, &default_value);
            // Use Select to display the Choice list
            let selection =
                prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelect, || {
                    dialoguer::FuzzySelect::with_theme(&ColorfulTheme::default())
                        .with_prompt(format!("{}{}", t!("prompt-select", "name" => &fmt_name), fmt_desc))
                        .items(&choices)
                        .default(default_selection)
                        .interact_opt()
                }));

            match selection {
                Some(idx) => (choices[idx].clone(), ParamType::Choice),
                None => return None, // Ctrl+C pressed - go back
            }
        } else if param_type == Some(ParamType::Boolean) {
            let default_bool = default_value.parse::<bool>().unwrap_or(false);
            let value = prompt::handle_confirm_opt(prompt::with_prompt_kind(prompt::PromptKind::Confirm, || {
                dialoguer::Confirm::with_theme(&ColorfulTheme::default())
                    .with_prompt(format!("{}{}", t!("prompt-confirm", "name" => fmt_name), fmt_desc))
                    .default(default_bool)
                    .show_default(true)
                    .wait_for_newline(false)
                    .interact_opt()
            }));

            match value {
                Some(v) => (v.to_string(), ParamType::Boolean),
                None => return None, // Ctrl+C pressed - go back
            }
        } else if param_type == Some(ParamType::Password) {
            let prompt_text = format!("{}{}", t!("prompt-password", "name" => fmt_name), fmt_desc);
            match prompt::password_input(&prompt_text, &default_value) {
                Some(pwd) if pwd.is_empty() => (default_value.to_string(), ParamType::Password),
                Some(pwd) => (pwd, ParamType::Password),
                None => return None, // Ctrl+C pressed - go back
            }
        } else if param_type == Some(ParamType::Text) {
            let prompt_text = format!("{}{}", t!("prompt-text", "name" => fmt_name), fmt_desc);
            match prompt::text_input(&prompt_text, &default_value) {
                Some(v) => (v, ParamType::Text),
                None => return None, // Ctrl+C pressed - go back
            }
        } else if !branches.is_empty()
            && branch_names
                .iter()
                .any(|&b| name.to_lowercase().contains(&b.to_lowercase()))
        {
            // If the parameter name contains GIT_BRANCH
            let current_branch = get_current_branch();
            let manual_input = t!("manual-input");
            let branch_options =
                build_branch_options(&branches, Some(&default_value), Some(&current_branch), &manual_input);

            // Priority: default_value, then current_branch, finally use 0
            let default_selection = branch_options
                .iter()
                .position(|b| b == &default_value)
                .or_else(|| branch_options.iter().position(|b| b == &current_branch))
                .unwrap_or(0);
            let custom_theme = ColorfulTheme {
                // active_item_style: console::Style::new(), // Cancel default style
                ..ColorfulTheme::default()
            };
            let selected_idx =
                prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelectVim, || {
                    dialoguer::FuzzySelect::with_theme(&custom_theme)
                        .with_prompt(format!(
                            "{}{}",
                            t!("prompt-select-branch", "name" => &fmt_name),
                            fmt_desc
                        ))
                        .items(&branch_options)
                        .default(default_selection)
                        .vim_mode(true) // Esc, j|k
                        .with_initial_text("")
                        .interact_opt()
                }));

            match selected_idx {
                Some(idx) if branch_options[idx] == manual_input => {
                    let prompt_text = format!("{}{}", t!("prompt-input", "name" => fmt_name), fmt_desc);
                    match prompt::string_input(&prompt_text, "", trim) {
                        Some(v) => (v, ParamType::String),
                        None => return None, // Ctrl+C in manual input
                    }
                }
                Some(idx) => (branch_options[idx].clone(), ParamType::String),
                None => return None, // Ctrl+C pressed - go back
            }
        } else {
            // For other types, use text input
            let prompt_text = format!("{}{}", t!("prompt-input", "name" => fmt_name), fmt_desc);
            match prompt::string_input(&prompt_text, &default_value, trim) {
                Some(v) => (v, param_type.unwrap_or(ParamType::String)),
                None => return None, // Ctrl+C pressed
            }
        };

        parameters.insert(
            name,
            ParamInfo {
                value: final_value,
                r#type: param_type,
            },
        );
    }
    Some(parameters)
}
