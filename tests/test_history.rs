use jenkins::constants::ParamType;
use jenkins::jenkins::history::*;
use jenkins::jenkins::{JenkinsJobParameter, ParamInfo};
use jenkins::migrations::{migrate_history_yaml_to_toml, migrate_to_v1};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::fs;
use tempfile::tempdir;

const BASE_URL: &str = "http://example.com";

fn setup_test_history() -> (History, tempfile::TempDir) {
    let temp_dir = tempdir().unwrap();
    let file_path = temp_dir.path().join(HISTORY_FILE);
    let history = History {
        entries: vec![],
        file_path,
        version: None,
    };
    (history, temp_dir)
}

#[test]
fn test_new_history() {
    let (history, _temp_dir) = setup_test_history();
    assert!(history.entries.is_empty());
    // println!("test_new_history: {:?}", history);
}

#[test]
fn test_upsert_history() {
    let (mut history, _temp_dir) = setup_test_history();
    let mut entry = HistoryEntry {
        job_url: format!("{}/job1", BASE_URL),
        name: "Job1".to_string(),
        display_name: Some("Test Job 1".to_string()),
        params: None,
        created_at: None,
        completed_at: None,
    };

    history.upsert_history(&mut entry).unwrap();
    assert_eq!(history.entries.len(), 1);

    // update existing entry
    entry.display_name = Some("Updated Job 1".to_string());
    history.upsert_history(&mut entry).unwrap();
    assert_eq!(history.entries.len(), 1);
    assert_eq!(history.entries[0].display_name, Some("Updated Job 1".to_string()));
    println!("test_upsert_history: {:?}", history);
}

#[test]
fn test_get_history() {
    let (mut history, _temp_dir) = setup_test_history();
    let entry = HistoryEntry {
        job_url: format!("{}/job1", BASE_URL),
        name: "Job1".to_string(),
        display_name: Some("Test Job 1".to_string()),
        params: None,
        created_at: Some(1000),
        completed_at: None,
    };
    history.upsert_history(&mut entry.clone()).unwrap();

    let result = history.get_history(&entry, BASE_URL);
    assert!(result.is_some());
    assert_eq!(result.unwrap().name, "Job1");
}

#[test]
fn test_get_latest_history() {
    let (mut history, _temp_dir) = setup_test_history();

    // setup history entries
    history.entries = vec![
        HistoryEntry {
            job_url: format!("{}/job1", BASE_URL),
            name: "Job1".to_string(),
            created_at: Some(1000), // the older timestamp
            ..Default::default()
        },
        HistoryEntry {
            job_url: format!("{}/job2", BASE_URL),
            name: "Job2".to_string(),
            created_at: Some(2000), // the newer timestamp
            ..Default::default()
        },
    ];

    // get the latest history
    let recent = history.get_recent_histories(BASE_URL, Some(1));
    assert!(!recent.is_empty());
    assert_eq!(recent[0].name, "Job2");

    // test get multiple histories
    let recent_multiple = history.get_recent_histories(BASE_URL, Some(2));
    assert_eq!(recent_multiple.len(), 2);
    assert_eq!(recent_multiple[0].name, "Job2"); // the latest one is at the front
    assert_eq!(recent_multiple[1].name, "Job1"); // the older one is at the back
}

#[test]
fn test_update_field() {
    let (mut history, _temp_dir) = setup_test_history();
    let mut entry = HistoryEntry {
        job_url: format!("{}/job1", BASE_URL),
        name: "Job1".to_string(),
        ..Default::default()
    };
    history.upsert_history(&mut entry).unwrap();

    history.update_field(&entry, |e| e.completed_at = Some(3000)).unwrap();

    let updated = history.get_history(&entry, BASE_URL).unwrap();
    assert_eq!(updated.completed_at, Some(3000));
}

#[test]
fn test_apply_history_defaults() {
    let mut params = HashMap::new();
    params.insert(
        "VERSION".to_string(),
        ParamInfo {
            value: "1.8.4".to_string(),
            r#type: ParamType::String,
        },
    );
    params.insert(
        "ENV".to_string(),
        ParamInfo {
            value: "old-prod".to_string(),
            r#type: ParamType::Choice,
        },
    );
    params.insert(
        "DESC".to_string(),
        ParamInfo {
            value: "line1\nline2".to_string(),
            r#type: ParamType::Text,
        },
    );
    params.insert(
        "SKIP_TEST".to_string(),
        ParamInfo {
            value: "true".to_string(),
            r#type: ParamType::Boolean,
        },
    );
    params.insert(
        "TOKEN".to_string(),
        ParamInfo {
            value: "<DEFAULT>".to_string(),
            r#type: ParamType::Password,
        },
    );

    let history_entry = HistoryEntry {
        job_url: format!("{}/job1", BASE_URL),
        name: "Job1".to_string(),
        params: Some(params),
        ..Default::default()
    };

    let current_parameters = vec![
        JenkinsJobParameter {
            name: "VERSION".to_string(),
            default_value: Some("1.8.3".to_string()),
            param_type: Some(ParamType::String),
            ..Default::default()
        },
        JenkinsJobParameter {
            name: "ENV".to_string(),
            default_value: Some("prod".to_string()),
            choices: Some(vec!["test".to_string(), "prod".to_string()]),
            param_type: Some(ParamType::Choice),
            ..Default::default()
        },
        JenkinsJobParameter {
            name: "GRAY_PERCENT".to_string(),
            default_value: Some("10".to_string()),
            param_type: Some(ParamType::String),
            ..Default::default()
        },
        JenkinsJobParameter {
            name: "DESC".to_string(),
            default_value: Some("default desc".to_string()),
            param_type: Some(ParamType::Text),
            ..Default::default()
        },
        JenkinsJobParameter {
            name: "SKIP_TEST".to_string(),
            default_value: Some("false".to_string()),
            param_type: Some(ParamType::Boolean),
            ..Default::default()
        },
        JenkinsJobParameter {
            name: "TOKEN".to_string(),
            default_value: Some("<DEFAULT>".to_string()),
            param_type: Some(ParamType::Password),
            ..Default::default()
        },
    ];

    let defaults = History::apply_history_defaults(&history_entry, current_parameters);

    assert_eq!(defaults[0].default_value.as_deref(), Some("1.8.4"));
    assert_eq!(defaults[1].default_value.as_deref(), Some("prod"));
    assert_eq!(defaults[2].default_value.as_deref(), Some("10"));
    assert_eq!(defaults[3].default_value.as_deref(), Some("line1\nline2"));
    assert_eq!(defaults[4].default_value.as_deref(), Some("true"));
    assert_eq!(defaults[5].default_value.as_deref(), Some("<DEFAULT>"));
}

#[test]
fn test_merge_parameters_refreshes_types_from_current_definitions() {
    let history_entry = HistoryEntry {
        params: Some(HashMap::from([
            (
                "ENV".to_string(),
                ParamInfo {
                    value: "old".to_string(),
                    r#type: ParamType::String,
                },
            ),
            (
                "TOKEN".to_string(),
                ParamInfo {
                    value: "<DEFAULT>".to_string(),
                    r#type: ParamType::Password,
                },
            ),
        ])),
        ..Default::default()
    };

    let current_parameters = vec![
        JenkinsJobParameter {
            name: "ENV".to_string(),
            param_type: Some(ParamType::Choice),
            choices: Some(vec!["old".to_string(), "new".to_string()]),
            ..Default::default()
        },
        JenkinsJobParameter {
            name: "TOKEN".to_string(),
            param_type: Some(ParamType::Password),
            ..Default::default()
        },
    ];

    let merged = History::merge_parameters(&history_entry, &current_parameters);
    assert_eq!(merged["ENV"].r#type, ParamType::Choice);
    assert_eq!(merged["TOKEN"].r#type, ParamType::Password);
}

#[test]
fn test_history_toml_round_trip_preserves_special_values() {
    let (mut history, _temp_dir) = setup_test_history();
    let mut params = HashMap::new();
    params.insert(
        "说明".to_string(),
        ParamInfo {
            value: "引号 \"、反斜杠 \\\\ 和换行\n第二行".to_string(),
            r#type: ParamType::Text,
        },
    );

    let mut entry = HistoryEntry {
        job_url: format!("{}/job1", BASE_URL),
        name: "Job1".to_string(),
        display_name: Some("显示名 & 特殊值".to_string()),
        params: Some(params),
        completed_at: Some(1_704_124_801),
        ..Default::default()
    };
    history.upsert_history(&mut entry).unwrap();

    let mut loaded = History {
        entries: vec![],
        file_path: history.file_path.clone(),
        version: None,
    };
    loaded.load_history().unwrap();

    let loaded_entry = &loaded.entries[0];
    assert_eq!(loaded_entry.created_at, entry.created_at);
    assert_eq!(loaded_entry.completed_at, Some(1_704_124_801));
    assert_eq!(loaded_entry.display_name.as_deref(), Some("显示名 & 特殊值"));
    let loaded_param = &loaded_entry.params.as_ref().unwrap()["说明"];
    assert_eq!(loaded_param.value, "引号 \"、反斜杠 \\\\ 和换行\n第二行");
    assert_eq!(loaded_param.r#type, ParamType::Text);
}

#[test]
fn test_migrate_history_v0_yaml() {
    let temp_dir = tempdir().unwrap();
    let yaml_path = temp_dir.path().join("test_history.yaml");
    let toml_path = yaml_path.with_extension("toml");

    // Create test YAML file
    let yaml_content = r#"
- job_url: "http://example.com/job1"
  name: "Job1"
  display_name: "Test Job 1"
  created_at: 1000
  completed_at: 2000
  user_params:
    IS_DEBUG: "true"
    APP_ENV: sit
    GIT_BRANCH: main
    SWITCH: on
    ANSWER: no
    BUILD_NUMBER: "00123"
"#;
    fs::write(&yaml_path, yaml_content).unwrap();

    migrate_history_yaml_to_toml(&yaml_path, &toml_path).unwrap();

    assert!(!yaml_path.exists());
    assert!(toml_path.exists());

    // Verify TOML content
    let toml_content = fs::read_to_string(&toml_path).unwrap();
    // println!("test_migrate toml_content: `{}`", toml_content);
    let mut json_value: JsonValue = toml::from_str(&toml_content).unwrap();

    migrate_to_v1(&mut json_value).unwrap();

    let toml_content = toml::to_string(&json_value).unwrap();
    println!("test_migrate toml_content: `{}`", toml_content);

    let history: History = toml::from_str(&toml_content).unwrap();

    let entry = &history.entries[0];
    println!("test_migrate params: {:?}", entry.params);
    assert_eq!(entry.name, "Job1");
    assert_eq!(entry.job_url, format!("{}/job1", BASE_URL));
    assert_eq!(entry.created_at, Some(1000));
    assert_eq!(entry.completed_at, Some(2000));

    let params = entry.params.as_ref().unwrap();
    assert_eq!(params.len(), 6); // params length
    assert_eq!(params["IS_DEBUG"].value, "true");
    assert_eq!(params["SWITCH"].value, "on");
    assert_eq!(params["ANSWER"].value, "no");
    assert_eq!(params["BUILD_NUMBER"].value, "00123");

    let git_branch = params.get("GIT_BRANCH").unwrap();
    assert_eq!(git_branch.value, "main");
    assert_eq!(git_branch.r#type, ParamType::String);
}

#[test]
fn test_invalid_yaml_history_keeps_original_file() {
    for content in ["- name: [unfinished", "- name: first\n  name: duplicate\n"] {
        let temp_dir = tempdir().unwrap();
        let yaml_path = temp_dir.path().join("history.yaml");
        let toml_path = yaml_path.with_extension("toml");
        fs::write(&yaml_path, content).unwrap();

        assert!(migrate_history_yaml_to_toml(&yaml_path, &toml_path).is_err());
        assert_eq!(fs::read_to_string(&yaml_path).unwrap(), content);
        assert!(!toml_path.exists());
    }
}

#[test]
fn history_isolates_services_by_origin_port_context_path_and_sibling_prefix() {
    let (mut history, _temp_dir) = setup_test_history();
    history.entries = vec![
        HistoryEntry {
            job_url: "https://ci.example.com/jenkins/job/app".to_string(),
            name: "app".to_string(),
            created_at: Some(1000),
            ..Default::default()
        },
        HistoryEntry {
            job_url: "https://ci.example.com/jenkins/job/team/job/nested/".to_string(),
            name: "team/nested".to_string(),
            created_at: Some(2000),
            ..Default::default()
        },
        HistoryEntry {
            job_url: "https://ci.example.com/jenkins-staging/job/app".to_string(),
            name: "app".to_string(),
            created_at: Some(9000),
            ..Default::default()
        },
        HistoryEntry {
            job_url: "https://ci.example.com/jenkins/sub/job/app".to_string(),
            name: "app".to_string(),
            created_at: Some(8000),
            ..Default::default()
        },
        HistoryEntry {
            job_url: "http://ci.example.com/jenkins/job/app".to_string(),
            name: "app".to_string(),
            created_at: Some(7000),
            ..Default::default()
        },
        HistoryEntry {
            job_url: "https://ci.example.com:8443/jenkins/job/app".to_string(),
            name: "app".to_string(),
            created_at: Some(6000),
            ..Default::default()
        },
        HistoryEntry {
            job_url: "https://ci.example.com/job/app".to_string(),
            name: "app".to_string(),
            created_at: Some(5000),
            ..Default::default()
        },
    ];

    // Effective default port :443 + trailing slash matches `/jenkins` and nested jobs only.
    let ctx_recent: Vec<&str> = history
        .get_recent_histories("https://ci.example.com:443/jenkins/", None)
        .into_iter()
        .map(|entry| entry.job_url.as_str())
        .collect();
    assert_eq!(
        ctx_recent,
        vec![
            "https://ci.example.com/jenkins/job/team/job/nested/",
            "https://ci.example.com/jenkins/job/app",
        ]
    );

    // Root service must NOT swallow `/jenkins` or `/jenkins-staging` entries.
    let root_recent: Vec<&str> = history
        .get_recent_histories("https://ci.example.com/", None)
        .into_iter()
        .map(|entry| entry.job_url.as_str())
        .collect();
    assert_eq!(root_recent, vec!["https://ci.example.com/job/app"]);

    // Full Job URL lookup handles trailing slash and effective port, without relaxing job scope.
    let nested_query = HistoryEntry {
        job_url: "https://ci.example.com/jenkins/job/team/job/nested".to_string(),
        name: "team/nested".to_string(),
        ..Default::default()
    };
    assert_eq!(
        history
            .get_history(&nested_query, "https://ci.example.com:443/jenkins/job/team/job/nested")
            .map(|entry| entry.created_at),
        Some(Some(2000))
    );
    assert_eq!(
        history
            .get_history(&nested_query, "https://ci.example.com/jenkins")
            .map(|entry| entry.created_at),
        Some(Some(2000))
    );
    // Parent folder URL must not match nested child job; sibling/wrong-scheme/wrong-port must not match.
    assert!(history
        .get_history(&nested_query, "https://ci.example.com/jenkins/job/team")
        .is_none());
    assert!(history
        .get_history(&nested_query, "https://ci.example.com/jenkins-staging")
        .is_none());
    assert!(history
        .get_history(&nested_query, "http://ci.example.com/jenkins")
        .is_none());
    assert!(history
        .get_history(&nested_query, "https://ci.example.com:8443/jenkins")
        .is_none());

    // Direct cleanup on `/jenkins` removes only obsolete entries belonging to `/jenkins`.
    let removed = history
        .cleanup_obsolete_projects(&["app"], "https://ci.example.com/jenkins/")
        .unwrap();
    assert_eq!(removed, vec!["team/nested".to_string()]);
    let remaining_urls: Vec<&str> = history.entries.iter().map(|entry| entry.job_url.as_str()).collect();
    assert_eq!(
        remaining_urls,
        vec![
            "https://ci.example.com/jenkins/job/app",
            "https://ci.example.com/jenkins-staging/job/app",
            "https://ci.example.com/jenkins/sub/job/app",
            "http://ci.example.com/jenkins/job/app",
            "https://ci.example.com:8443/jenkins/job/app",
            "https://ci.example.com/job/app",
        ]
    );
}

#[test]
fn history_treats_schemeless_host_port_entries_conservatively_without_merging_or_prefix_deleting() {
    let (mut history, _temp_dir) = setup_test_history();
    let mut entry_a1 = HistoryEntry {
        job_url: "ci.example.com:8080/ci/job/a".to_string(),
        name: "a".to_string(),
        display_name: Some("first".to_string()),
        ..Default::default()
    };
    let mut entry_a2 = HistoryEntry {
        job_url: "ci.example.com:8443/other/job/a".to_string(),
        name: "a".to_string(),
        display_name: Some("second".to_string()),
        ..Default::default()
    };
    let mut entry_b = HistoryEntry {
        job_url: "ci.example.com:9000/ci/job/b".to_string(),
        name: "b".to_string(),
        display_name: Some("third".to_string()),
        ..Default::default()
    };

    history.upsert_history(&mut entry_a1).unwrap();
    history.upsert_history(&mut entry_a2).unwrap();
    history.upsert_history(&mut entry_b).unwrap();
    assert_eq!(
        history.entries.len(),
        3,
        "distinct schemeless host:port entries must never merge on upsert"
    );

    assert_eq!(
        history
            .get_history(&entry_a1, "ci.example.com:8080/ci/job/a/")
            .and_then(|e| e.display_name),
        Some("first".to_string())
    );
    assert_eq!(
        history
            .get_history(&entry_a2, "ci.example.com:8443/other/job/a")
            .and_then(|e| e.display_name),
        Some("second".to_string())
    );
    assert!(history.get_history(&entry_a1, "ci.example.com:8080/ci").is_none());
    assert!(history.get_recent_histories("ci.example.com:8080/ci", None).is_empty());

    let removed = history
        .cleanup_obsolete_projects::<&str>(&[], "ci.example.com:8080/ci")
        .unwrap();
    assert!(removed.is_empty());
    assert_eq!(history.entries.len(), 3);
}

fn set_readonly(path: &std::path::Path, readonly: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if readonly { 0o400 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_readonly(readonly);
        fs::set_permissions(path, perms).unwrap();
    }
}

#[test]
fn history_load_rejects_corrupt_type_error_and_future_version_without_mutating_state() {
    for (label, content, secret_marker) in [
        (
            "corrupt_toml",
            "version = 1\n[[entries]]\nname = \"secret-param-leak\"\nbroken = [",
            Some("secret-param-leak"),
        ),
        (
            "wrong_type",
            "version = 1\n[[entries]]\njob_url = \"http://example.com/job/a\"\nname = \"a\"\ncreated_at = \"not-int\"\n",
            None,
        ),
        ("future_version", "version = 99\nentries = []\n", None),
    ] {
        let (mut history, _temp_dir) = setup_test_history();
        history.entries = vec![HistoryEntry {
            job_url: format!("{BASE_URL}/job/existing"),
            name: "existing".to_string(),
            ..Default::default()
        }];
        fs::write(&history.file_path, content).unwrap();

        let err = history
            .load_history()
            .expect_err(&format!("[{label}] load_history should fail"))
            .to_string();
        if let Some(secret) = secret_marker {
            assert!(!err.contains(secret), "[{label}] error leaked raw content: {err}");
        }
        assert_eq!(history.entries.len(), 1, "[{label}] must not wipe in-memory state");
        assert_eq!(history.entries[0].name, "existing");
        assert_eq!(fs::read_to_string(&history.file_path).unwrap(), content);
    }

    // Zero-byte file remains valid empty history.
    let (mut empty_history, _temp_dir) = setup_test_history();
    fs::write(&empty_history.file_path, "").unwrap();
    empty_history.load_history().unwrap();
    assert!(empty_history.entries.is_empty());
}

#[test]
fn history_mutations_roll_back_in_memory_state_when_save_fails() {
    let (mut history, _temp_dir) = setup_test_history();
    let mut initial = HistoryEntry {
        job_url: format!("{BASE_URL}/job/alpha"),
        name: "alpha".to_string(),
        created_at: Some(1000),
        completed_at: Some(1100),
        ..Default::default()
    };
    history.upsert_history(&mut initial).unwrap();
    let original_disk = fs::read_to_string(&history.file_path).unwrap();
    let original_created = history.entries[0].created_at;

    set_readonly(&history.file_path, true);

    let mut new_entry = HistoryEntry {
        job_url: format!("{BASE_URL}/job/beta"),
        name: "beta".to_string(),
        created_at: Some(42),
        ..Default::default()
    };
    assert!(history.upsert_history(&mut new_entry).is_err());
    assert_eq!(new_entry.created_at, Some(42));
    assert_eq!(history.entries.len(), 1);
    assert_eq!(history.entries[0].name, "alpha");

    assert!(history.update_field(&initial, |e| e.completed_at = Some(9999)).is_err());
    assert_eq!(history.entries[0].completed_at, Some(1100));
    assert_eq!(history.entries[0].created_at, original_created);

    assert!(history.cleanup_obsolete_projects::<&str>(&[], BASE_URL).is_err());
    assert_eq!(history.entries.len(), 1);
    assert_eq!(fs::read_to_string(&history.file_path).unwrap(), original_disk);

    set_readonly(&history.file_path, false);
}

#[test]
fn migrate_history_yaml_refuses_to_overwrite_existing_target_file() {
    let temp_dir = tempdir().unwrap();
    let yaml_path = temp_dir.path().join(".jenkins_history.yaml");
    let toml_path = temp_dir.path().join("history.toml");
    let yaml_content = "- job_url: \"http://example.com/job/old\"\n  name: \"old\"\n";
    let existing_toml =
        "version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/current\"\nname = \"current\"\n";
    fs::write(&yaml_path, yaml_content).unwrap();
    fs::write(&toml_path, existing_toml).unwrap();

    assert!(migrate_history_yaml_to_toml(&yaml_path, &toml_path).is_err());
    assert_eq!(fs::read_to_string(&yaml_path).unwrap(), yaml_content);
    assert_eq!(fs::read_to_string(&toml_path).unwrap(), existing_toml);
}

#[test]
fn migrate_to_v1_rejects_invalid_structures_and_preserves_existing_param_info() {
    for invalid in [
        serde_json::json!({ "entries": "oops" }),
        serde_json::json!({ "other": 1 }),
        serde_json::json!({ "entries": [{ "name": "a", "job_url": "http://example.com/job/a", "params": { "N": 123 } }] }),
        serde_json::json!({ "entries": [{ "name": "a", "job_url": "http://example.com/job/a", "params": "bad" }] }),
        serde_json::json!({ "entries": [{ "name": "a", "job_url": "http://example.com/job/a", "params": { "X": { "unexpected": true } } }] }),
    ] {
        let mut val = invalid;
        assert!(migrate_to_v1(&mut val).is_err());
    }

    // Existing ParamInfo objects must be preserved intact rather than turned into empty strings.
    let mut already_v1 = serde_json::json!({
        "entries": [{
            "name": "a",
            "job_url": "http://example.com/job/a",
            "params": {
                "BRANCH": { "value": "main", "type": "string" }
            }
        }]
    });
    migrate_to_v1(&mut already_v1).unwrap();
    assert_eq!(
        already_v1["entries"][0]["params"]["BRANCH"]["value"].as_str(),
        Some("main")
    );
}

#[test]
fn migrate_history_yaml_handles_params_only_and_rejects_invalid_shapes_without_deleting_source() {
    // Valid YAML using `params` (without `user_params`) must preserve all parameters instead of dropping them.
    let valid_dir = tempdir().unwrap();
    let valid_yaml = valid_dir.path().join(".jenkins_history.yaml");
    let valid_toml = valid_dir.path().join("history.toml");
    fs::write(
        &valid_yaml,
        "- job_url: \"http://example.com/job/a\"\n  name: \"a\"\n  params:\n    BRANCH: \"master\"\n    API_TOKEN: \"secret\"\n",
    )
    .unwrap();
    migrate_history_yaml_to_toml(&valid_yaml, &valid_toml).unwrap();
    assert!(!valid_yaml.exists());
    let mut json_val: serde_json::Value = toml::from_str(&fs::read_to_string(&valid_toml).unwrap()).unwrap();
    migrate_to_v1(&mut json_val).unwrap();
    assert_eq!(
        json_val["entries"][0]["params"]["BRANCH"]["value"].as_str(),
        Some("master")
    );
    assert_eq!(
        json_val["entries"][0]["params"]["API_TOKEN"]["type"].as_str(),
        Some("password")
    );

    for (label, bad_yaml) in [
        (
            "user_params_scalar",
            "- job_url: \"http://example.com/job/a\"\n  name: \"a\"\n  user_params: \"wrong\"\n",
        ),
        (
            "user_params_non_string_value",
            "- job_url: \"http://example.com/job/a\"\n  name: \"a\"\n  user_params:\n    BRANCH: 123\n",
        ),
        (
            "params_scalar",
            "- job_url: \"http://example.com/job/a\"\n  name: \"a\"\n  params: \"wrong\"\n",
        ),
        (
            "params_non_string_value",
            "- job_url: \"http://example.com/job/a\"\n  name: \"a\"\n  params:\n    BRANCH: 123\n",
        ),
        (
            "params_and_user_params_conflict",
            "- job_url: \"http://example.com/job/a\"\n  name: \"a\"\n  user_params:\n    BRANCH: \"main\"\n  params:\n    BRANCH: \"dev\"\n",
        ),
    ] {
        let temp_dir = tempdir().unwrap();
        let yaml_path = temp_dir.path().join(".jenkins_history.yaml");
        let toml_path = temp_dir.path().join("history.toml");
        fs::write(&yaml_path, bad_yaml).unwrap();

        assert!(
            migrate_history_yaml_to_toml(&yaml_path, &toml_path).is_err(),
            "[{label}] expected migration error"
        );
        assert!(!toml_path.exists(), "[{label}] must not create target history.toml");
        assert_eq!(
            fs::read_to_string(&yaml_path).unwrap(),
            bad_yaml,
            "[{label}] source YAML must remain intact"
        );
    }
}
