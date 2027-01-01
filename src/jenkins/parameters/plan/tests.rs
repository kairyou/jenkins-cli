use super::*;
use crate::constants::DEFAULT_PARAM_VALUE;
use crate::jenkins::history::{History, HistoryEntry};
use crate::jenkins::presets::{merge_preset_parameters, ParameterPreset};

fn info(value: &str, r#type: ParamType) -> ParamInfo {
    ParamInfo {
        value: value.to_string(),
        r#type,
    }
}

fn def(name: &str, param_type: ParamType, default_value: Option<&str>) -> JenkinsJobParameter {
    JenkinsJobParameter {
        name: name.to_string(),
        param_type: Some(param_type),
        default_value: default_value.map(str::to_string),
        ..Default::default()
    }
}

fn choice_def(name: &str, choices: &[&str], default_value: Option<&str>) -> JenkinsJobParameter {
    JenkinsJobParameter {
        name: name.to_string(),
        param_type: Some(ParamType::Choice),
        choices: Some(choices.iter().map(|c| (*c).to_string()).collect()),
        default_value: default_value.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn matching_v2_preset_with_choice_boolean_empty_string_and_default_password_has_no_drift() {
    let saved = HashMap::from([
        ("BRANCH".to_string(), info("release/1.0", ParamType::String)),
        ("EMPTY_NOTE".to_string(), info("", ParamType::String)),
        ("ENV".to_string(), info("prod", ParamType::String)),
        ("DRY_RUN".to_string(), info("false", ParamType::String)),
        ("NOTES".to_string(), info("line1\nline2", ParamType::String)),
        ("API_SECRET".to_string(), info(DEFAULT_PARAM_VALUE, ParamType::Password)),
    ]);
    let current = vec![
        def("BRANCH", ParamType::String, Some("main")),
        def("EMPTY_NOTE", ParamType::String, Some("fallback")),
        choice_def("ENV", &["dev", "prod"], None),
        def("DRY_RUN", ParamType::Boolean, Some("true")),
        def("NOTES", ParamType::Text, None),
        def("API_SECRET", ParamType::Password, Some(DEFAULT_PARAM_VALUE)),
    ];

    let plan = plan_parameters(&saved, &current);
    assert!(!plan.has_any_changes());
    assert!(!plan.all_saved_removed(&current));
    assert!(plan.prompt_modes().is_empty());
    assert_eq!(plan.merged_params["ENV"], info("prod", ParamType::Choice));
    assert_eq!(plan.merged_params["EMPTY_NOTE"], info("", ParamType::String));
    assert_eq!(plan.merged_params["DRY_RUN"], info("false", ParamType::Boolean));
    assert_eq!(plan.merged_params["NOTES"], info("line1\nline2", ParamType::Text));
    assert!(is_submitted_param_value(&plan.merged_params["EMPTY_NOTE"].value));
    assert!(!is_submitted_param_value(&plan.merged_params["API_SECRET"].value));
}

#[test]
fn detects_blocking_drift_builds_prompt_modes_and_clears_unsafe_editor_defaults() {
    let saved = HashMap::from([
        ("BRANCH".to_string(), info("release/2.0", ParamType::String)),
        ("ENV".to_string(), info("staging", ParamType::String)),
        ("DRY_RUN".to_string(), info("TRUE", ParamType::String)),
        ("SECRET_STR".to_string(), info("my-secret", ParamType::Password)),
        ("SECRET_DEF".to_string(), info(DEFAULT_PARAM_VALUE, ParamType::Password)),
        ("SECRET_CHOICE".to_string(), info("dev", ParamType::Password)),
    ]);
    let current = vec![
        def("BRANCH", ParamType::String, Some("main")),
        choice_def("ENV", &["dev", "prod"], Some("prod")),
        def("DRY_RUN", ParamType::Boolean, Some("false")),
        def("SECRET_STR", ParamType::String, Some("fallback")),
        def("SECRET_DEF", ParamType::String, None),
        choice_def("SECRET_CHOICE", &["prod"], None),
    ];

    let plan = plan_parameters(&saved, &current);
    assert!(plan.has_blocking_issues());
    assert_eq!(
        plan.blocking_issues,
        vec![
            ParameterBlockingIssue {
                name: "ENV".to_string(),
                reason: ParameterBlockingReason::InvalidChoice,
            },
            ParameterBlockingIssue {
                name: "DRY_RUN".to_string(),
                reason: ParameterBlockingReason::InvalidBoolean,
            },
            ParameterBlockingIssue {
                name: "SECRET_STR".to_string(),
                reason: ParameterBlockingReason::PasswordDowngraded,
            },
            ParameterBlockingIssue {
                name: "SECRET_DEF".to_string(),
                reason: ParameterBlockingReason::PasswordDowngraded,
            },
            ParameterBlockingIssue {
                name: "SECRET_CHOICE".to_string(),
                reason: ParameterBlockingReason::PasswordDowngraded,
            },
        ]
    );

    let modes = plan.prompt_modes();
    assert_eq!(modes.get("BRANCH"), None);
    assert_eq!(modes.get("ENV"), Some(&ParamPromptMode::RequireExplicitSelection));
    assert_eq!(modes.get("DRY_RUN"), Some(&ParamPromptMode::RequireExplicitSelection));
    assert_eq!(modes.get("SECRET_STR"), Some(&ParamPromptMode::PasswordDowngraded));
    assert_eq!(modes.get("SECRET_DEF"), Some(&ParamPromptMode::PasswordDowngraded));
    assert_eq!(modes.get("SECRET_CHOICE"), Some(&ParamPromptMode::PasswordDowngraded));

    let editor_defs = plan.editor_definitions(&current);
    assert_eq!(editor_defs[0].default_value.as_deref(), Some("release/2.0"));
    for def in &editor_defs[1..] {
        assert_eq!(def.default_value, None);
    }

    // Legacy fallback in `merged_params` stays intact for public API compatibility.
    assert_eq!(plan.merged_params["ENV"], info("prod", ParamType::Choice));
    assert_eq!(plan.merged_params["SECRET_CHOICE"], info("prod", ParamType::Choice));
}

#[test]
fn non_password_promoted_to_password_refreshes_type_without_blocking() {
    let saved = HashMap::from([("TOKEN".to_string(), info("plain-val", ParamType::String))]);
    let current = vec![def("TOKEN", ParamType::Password, Some(DEFAULT_PARAM_VALUE))];

    let plan = plan_parameters(&saved, &current);
    assert!(!plan.has_any_changes());
    assert_eq!(plan.merged_params["TOKEN"], info("plain-val", ParamType::Password));
}

#[test]
fn added_removed_all_removed_and_duplicate_definitions_preserve_public_merge_semantics() {
    let saved = HashMap::from([
        ("BRANCH".to_string(), info("release/2.0", ParamType::String)),
        ("Z_OLD".to_string(), info("old-z", ParamType::String)),
        ("A_OLD".to_string(), info("old-a", ParamType::Password)),
    ]);
    let current = vec![
        def("BRANCH", ParamType::String, Some("main")),
        def("REGION", ParamType::String, Some("us-east")),
        def("NO_DEFAULT", ParamType::String, None),
        def("OPTIONAL_NOTE", ParamType::String, None),
        def("OPTIONAL_NOTE", ParamType::Text, Some("late-default")),
        def("NEW_SECRET", ParamType::Password, Some(DEFAULT_PARAM_VALUE)),
    ];

    let plan = plan_parameters(&saved, &current);
    assert!(!plan.has_blocking_issues());
    assert!(plan.has_non_blocking_changes());
    assert!(!plan.all_saved_removed(&current));
    assert_eq!(plan.added, vec!["REGION", "NO_DEFAULT", "OPTIONAL_NOTE", "NEW_SECRET"]);
    assert_eq!(plan.removed, vec!["A_OLD", "Z_OLD"]);
    assert_eq!(
        plan.merged_params["OPTIONAL_NOTE"],
        info("late-default", ParamType::Text)
    );
    assert!(!plan.merged_params.contains_key("NO_DEFAULT"));
    assert!(!plan.merged_params.contains_key("A_OLD"));
    assert!(!plan.merged_params.contains_key("Z_OLD"));

    let history_entry = HistoryEntry {
        params: Some(saved.clone()),
        ..Default::default()
    };
    let preset = ParameterPreset {
        name: "release".to_string(),
        params: saved.clone(),
        ..Default::default()
    };
    assert_eq!(History::merge_parameters(&history_entry, &current), plan.merged_params);
    assert_eq!(merge_preset_parameters(&preset, &current), plan.merged_params);

    let all_removed = plan_parameters(&saved, &[]);
    assert!(all_removed.all_saved_removed(&[]));
    assert!(all_removed.merged_params.is_empty());

    let both_empty = plan_parameters(&HashMap::new(), &[]);
    assert!(!both_empty.all_saved_removed(&[]));
    assert!(!both_empty.has_any_changes());
}
