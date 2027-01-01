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

#[test]
fn added_removed_and_duplicate_definitions_preserve_public_merge_semantics() {
    let saved = HashMap::from([
        ("BRANCH".to_string(), info("release/2.0", ParamType::String)),
        ("Z_OLD".to_string(), info("old-z", ParamType::String)),
        ("A_OLD".to_string(), info("old-a", ParamType::Password)),
    ]);
    let current = vec![
        def("BRANCH", ParamType::String, Some("main")),
        def("REGION", ParamType::String, Some("us-east")),
        def("OPTIONAL_NOTE", ParamType::String, None),
        def("OPTIONAL_NOTE", ParamType::Text, Some("late-default")),
        def("NEW_SECRET", ParamType::Password, Some(DEFAULT_PARAM_VALUE)),
    ];

    let merged = merge_parameters(&saved, &current);
    assert_eq!(merged["BRANCH"], info("release/2.0", ParamType::String));
    assert_eq!(merged["REGION"], info("us-east", ParamType::String));
    assert_eq!(merged["OPTIONAL_NOTE"], info("late-default", ParamType::Text));
    assert_eq!(merged["NEW_SECRET"], info(DEFAULT_PARAM_VALUE, ParamType::Password));
    assert!(!merged.contains_key("A_OLD"));
    assert!(!merged.contains_key("Z_OLD"));

    let history_entry = HistoryEntry {
        params: Some(saved.clone()),
        ..Default::default()
    };
    let preset = ParameterPreset {
        name: "release".to_string(),
        params: saved,
        ..Default::default()
    };
    assert_eq!(History::merge_parameters(&history_entry, &current), merged);
    assert_eq!(merge_preset_parameters(&preset, &current), merged);
}
