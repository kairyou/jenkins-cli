use std::collections::{HashMap, HashSet};

use colored::Colorize;

use crate::constants::{ParamType, MASKED_PASSWORD};
use crate::i18n::macros::t;
use crate::jenkins::{
    blocking_reason_message, is_submitted_param_value, JenkinsJobParameter, ParamInfo, ParameterPlan,
};

fn format_display_value(value: &str, is_password: bool) -> String {
    if is_password {
        MASKED_PASSWORD.to_string()
    } else if value.is_empty() {
        "\"\"".to_string()
    } else {
        value.to_string()
    }
}

fn print_tagged_param_line(prefix: &str, key: &str, value: &str, suffix: Option<&str>) {
    if value.contains('\n') {
        match (prefix.is_empty(), suffix) {
            (true, Some(tag)) => println!("{key} ({tag}): |"),
            (true, None) => println!("{key}: |"),
            (false, Some(tag)) => println!("{prefix} {key} ({tag}): |"),
            (false, None) => println!("{prefix} {key}: |"),
        }
        for line in value.lines() {
            println!("{line}");
        }
        if value.ends_with('\n') {
            println!();
        }
        return;
    }

    match (prefix.is_empty(), suffix) {
        (true, Some(tag)) => println!("{key}: {value} ({tag})"),
        (true, None) => println!("{key}: {value}"),
        (false, Some(tag)) => println!("{prefix} {key}: {value} ({tag})"),
        (false, None) => println!("{prefix} {key}: {value}"),
    }
}

/// Preview the reconciled build parameters and any drift against current Jenkins definitions.
///
/// Borrows directly from `saved_params`, `current_parameters`, and `plan.merged_params` without
/// copying removed parameter values.
pub(crate) fn print_parameter_plan(
    saved_params: &HashMap<String, ParamInfo>,
    current_parameters: &[JenkinsJobParameter],
    plan: &ParameterPlan,
) {
    if plan.has_any_changes() {
        println!("{}", t!("params-changed-warning").yellow());
    }

    let blocking_by_name: HashMap<&str, _> = plan
        .blocking_issues
        .iter()
        .map(|issue| (issue.name.as_str(), issue.reason))
        .collect();
    let not_sent_label = t!("param-plan-not-sent");
    let not_sent_default_label = t!("param-plan-not-sent-default");
    let added_label = t!("param-plan-added");
    let removed_label = t!("param-plan-removed");

    if current_parameters.is_empty() {
        println!("{}", t!("param-plan-no-params").dimmed());
    } else {
        let mut seen = HashSet::with_capacity(current_parameters.len());
        for param in current_parameters {
            if !seen.insert(param.name.as_str()) {
                continue;
            }
            if let Some(&reason) = blocking_by_name.get(param.name.as_str()) {
                let reason_text = blocking_reason_message(reason);
                println!(
                    "{} {}: {}",
                    "!".yellow().bold(),
                    param.name.yellow().bold(),
                    reason_text.yellow()
                );
                continue;
            }

            let saved_info = saved_params.get(&param.name);
            let merged_info = plan.merged_params.get(&param.name);
            let is_password = saved_info.is_some_and(|info| info.r#type == ParamType::Password)
                || param.param_type == Some(ParamType::Password)
                || merged_info.is_some_and(|info| info.r#type == ParamType::Password);
            let is_added = saved_info.is_none();

            if is_added {
                let prefix = "+".green().to_string();
                let key = param.name.green().bold().to_string();
                match merged_info {
                    Some(info) if is_submitted_param_value(&info.value) => {
                        let rendered = format_display_value(&info.value, is_password).green().to_string();
                        print_tagged_param_line(&prefix, &key, &rendered, Some(added_label.as_str()));
                    }
                    Some(_) => {
                        let rendered = if is_password {
                            MASKED_PASSWORD.green().to_string()
                        } else {
                            format!("<{not_sent_label}>").green().to_string()
                        };
                        let tag = if is_password {
                            format!("{added_label}; {not_sent_default_label}")
                        } else {
                            added_label.clone()
                        };
                        print_tagged_param_line(&prefix, &key, &rendered, Some(tag.as_str()));
                    }
                    None => {
                        let rendered = format!("<{not_sent_label}>").green().to_string();
                        print_tagged_param_line(&prefix, &key, &rendered, Some(added_label.as_str()));
                    }
                }
            } else {
                let key = param.name.bold().to_string();
                match merged_info {
                    Some(info) if is_submitted_param_value(&info.value) => {
                        let rendered = format_display_value(&info.value, is_password);
                        print_tagged_param_line("", &key, &rendered, None);
                    }
                    Some(_) if is_password => {
                        print_tagged_param_line("", &key, MASKED_PASSWORD, Some(not_sent_default_label.as_str()));
                    }
                    _ => {
                        let rendered = format!("<{not_sent_label}>");
                        print_tagged_param_line("", &key, &rendered, None);
                    }
                }
            }
        }
    }

    // Print removed parameter names only so obsolete secrets or long values are never leaked.
    for name in &plan.removed {
        println!("{} {} ({})", "-".red(), name.red().bold(), removed_label.red());
    }
}
