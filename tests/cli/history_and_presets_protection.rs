use std::fs;
use std::time::Duration;

use super::{parse_form_body, IsolatedHome};
use crate::common::fixtures::{
    BUILD_11_RUNNING_JSON, BUILD_11_SUCCESS_JSON, QUEUE_99_API_PATH, QUEUE_99_EXECUTABLE_11_JSON,
};
use crate::common::mock_jenkins::{MockJenkinsServer, MockResponse};

const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
const BUILD_TIMEOUT: Duration = Duration::from_secs(15);
const SINGLE_ENV_CONFIG_XML: &str = r#"<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
    <hudson.model.StringParameterDefinition><name>ENV</name><defaultValue>dev</defaultValue></hudson.model.StringParameterDefinition>
</parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>"#;

fn write_release_preset(home: &IsolatedHome, service_url: &str, job_url: &str, job_name: &str) {
    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{service_url}"
job_url = "{job_url}"
job_name = "{job_name}"

[[jobs.presets]]
name = "release"

[jobs.presets.params]
ENV = "prod"
"#
    ));
}

fn read_preset_last_used(home: &IsolatedHome) -> Option<i64> {
    let raw = fs::read_to_string(home.data_dir().join("presets.toml")).expect("presets.toml should exist");
    let parsed: toml::Value = toml::from_str(&raw).expect("valid presets.toml");
    parsed["jobs"][0]["presets"][0]["last_used_at"].as_integer()
}

/// Drive `--preset release` through either a full successful build or a fast controlled-500 trigger,
/// always verifying the exact request sequence and that `POST buildWithParameters` sends `ENV=prod`.
async fn run_preset_cli(
    home: &IsolatedHome,
    server: &mut MockJenkinsServer,
    service_prefix: &str,
    job_name: &str,
    args: &[&str],
    complete_build: bool,
) {
    let root = server.url().to_string();
    let job_url = format!("{root}{service_prefix}/job/{job_name}");
    let job_api_path = format!("{service_prefix}/job/{job_name}/api/json");
    let config_xml_path = format!("{service_prefix}/job/{job_name}/config.xml");
    let trigger_path = format!("{service_prefix}/job/{job_name}/buildWithParameters");
    let queue_api_path = format!("{service_prefix}{QUEUE_99_API_PATH}");
    let build_api_path = format!("{service_prefix}/job/{job_name}/11/api/json");
    let log_0_path = format!("{service_prefix}/job/{job_name}/11/logText/progressiveHtml?start=0");
    let log_12_path = format!("{service_prefix}/job/{job_name}/11/logText/progressiveHtml?start=12");
    let job_body = serde_json::json!({
        "name": job_name,
        "displayName": "Example Job",
        "url": format!("{job_url}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string();

    let mut build_polls = 0usize;
    let wait = if complete_build { BUILD_TIMEOUT } else { SHORT_TIMEOUT };
    let (output, recorded) = home
        .spawn_cli(args, &[])
        .run_with_mock(server, wait, |req| match (req.method.as_str(), req.path.as_str()) {
            ("GET", path) if path == job_api_path => MockResponse::ok(job_body.clone()),
            ("GET", path) if path == config_xml_path => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
            ("POST", path) if path == trigger_path => {
                if complete_build {
                    MockResponse::created(format!("{service_prefix}/queue/item/99/"))
                } else {
                    MockResponse::status("500 Internal Server Error", "controlled exit")
                }
            }
            ("GET", path) if complete_build && path == queue_api_path => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
            ("GET", path) if complete_build && path == build_api_path => {
                build_polls += 1;
                if build_polls == 1 {
                    MockResponse::ok(BUILD_11_RUNNING_JSON)
                } else {
                    MockResponse::ok(BUILD_11_SUCCESS_JSON)
                }
            }
            ("GET", path) if complete_build && path == log_0_path => MockResponse::console("step 1 ok\n\n\n", 12),
            ("GET", path) if complete_build && path == log_12_path => MockResponse::console("done\n", 17),
            _ => MockResponse::status(
                "500 Internal Server Error",
                format!("unexpected request: {}", req.request_line),
            ),
        })
        .await;

    let pairs: Vec<(&str, &str)> = recorded
        .iter()
        .map(|req| (req.method.as_str(), req.path.as_str()))
        .collect();
    if complete_build {
        assert_eq!(output.status_code, Some(0), "stderr:\n{}", output.stderr_plain());
        assert!(
            output.stdout_plain().contains("step 1 ok") && output.stdout_plain().contains("done"),
            "stdout:\n{}",
            output.stdout_plain()
        );
        assert_eq!(
            pairs,
            vec![
                ("GET", job_api_path.as_str()),
                ("GET", config_xml_path.as_str()),
                ("POST", trigger_path.as_str()),
                ("GET", queue_api_path.as_str()),
                ("GET", build_api_path.as_str()),
                ("GET", log_0_path.as_str()),
                ("GET", build_api_path.as_str()),
                ("GET", log_12_path.as_str()),
            ]
        );
    } else {
        assert_eq!(output.status_code, Some(1), "stderr:\n{}", output.stderr_plain());
        assert_eq!(
            pairs,
            vec![
                ("GET", job_api_path.as_str()),
                ("GET", config_xml_path.as_str()),
                ("POST", trigger_path.as_str()),
            ]
        );
    }

    assert_eq!(
        parse_form_body(&recorded[2].body),
        vec![("ENV".to_string(), "prod".to_string())],
        "preset parameter ENV=prod must be sent in buildWithParameters form"
    );
}

#[tokio::test]
async fn cli_empty_and_filtered_project_list_exits_cleanly_without_deleting_history_or_presets() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let single_job = serde_json::json!({
        "jobs": [{
            "name": "hidden-app",
            "displayName": "Hidden App",
            "url": format!("{root}/job/hidden-app/"),
            "_class": "hudson.model.FreeStyleProject"
        }]
    })
    .to_string();

    for (case_name, filter_toml, jobs_json) in [
        ("empty_from_server", "", serde_json::json!({ "jobs": [] }).to_string()),
        (
            "all_hidden_by_excludes",
            "excludes = [\"hidden\"]\n",
            single_job.clone(),
        ),
        ("all_hidden_by_includes", "includes = [\"^other-only$\"]\n", single_job),
    ] {
        let home = IsolatedHome::new();
        home.write_config(&format!(
            r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "primary"
url = "{root}"
user = "ci-user"
token = "ci-token"
{filter_toml}"#
        ));
        let original_history = format!(
            r#"version = 1

[[entries]]
job_url = "{root}/job/hidden-app"
name = "hidden-app"
created_at = 1000
completed_at = 2000
"#
        );
        let original_presets = format!(
            r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{root}/job/hidden-app"
job_name = "hidden-app"

[[jobs.presets]]
name = "release"

[jobs.presets.params]
ENV = "prod"
"#
        );
        home.write_presets(&original_presets);
        fs::write(home.data_dir().join("history.toml"), &original_history).expect("write history.toml");

        let (output, recorded) = home
            .spawn_cli(&["-U", &root], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
                if req.method == "GET" && req.path.starts_with("/api/json?tree=") {
                    MockResponse::ok(jobs_json.clone())
                } else {
                    MockResponse::status(
                        "500 Internal Server Error",
                        format!("unexpected request: {}", req.request_line),
                    )
                }
            })
            .await;

        assert_eq!(
            output.status_code,
            Some(0),
            "[{case_name}] stderr:\n{}",
            output.stderr_plain()
        );
        assert!(
            output.stdout_plain().contains("No available projects found"),
            "[{case_name}] stdout:\n{}",
            output.stdout_plain()
        );
        assert_eq!(recorded.len(), 1);
        assert!(recorded.iter().all(|req| req.method == "GET"));
        assert_eq!(
            fs::read_to_string(home.data_dir().join("history.toml")).unwrap(),
            original_history
        );
        assert_eq!(
            fs::read_to_string(home.data_dir().join("presets.toml")).unwrap(),
            original_presets
        );
    }
}

#[tokio::test]
async fn cli_enable_history_global_false_matched_service_completes_build_without_history_or_migration() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let home = IsolatedHome::new();
    let job_url = format!("{root}/job/example");

    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "primary"
url = "{root}"
user = "ci-user"
token = "ci-token"
"#
    ));
    write_release_preset(&home, &root, &job_url, "example");

    let legacy_yaml = home.path().join(".jenkins_history.yaml");
    let legacy_toml = home.path().join(".jenkins_history.toml");
    let legacy_yaml_content = "- job_url: \"http://old/job/a\"\n  name: \"a\"\n";
    let legacy_toml_content = "version = 1\nentries = []\n";
    fs::write(&legacy_yaml, legacy_yaml_content).expect("write legacy .jenkins_history.yaml");
    fs::write(&legacy_toml, legacy_toml_content).expect("write legacy .jenkins_history.toml");

    run_preset_cli(
        &home,
        &mut server,
        "",
        "example",
        &["-U", &job_url, "--preset", "release"],
        true,
    )
    .await;

    assert!(!home.data_dir().join("history.toml").exists());
    assert_eq!(fs::read_to_string(&legacy_yaml).unwrap(), legacy_yaml_content);
    assert_eq!(fs::read_to_string(&legacy_toml).unwrap(), legacy_toml_content);
    assert!(read_preset_last_used(&home).unwrap_or(0) > 0);
}

#[tokio::test]
async fn cli_enable_history_service_true_overrides_global_false_and_records_completed_at() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let home = IsolatedHome::new();
    let job_url = format!("{root}/job/example");

    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "override-on"
url = "{root}"
user = "ci-user"
token = "ci-token"
enable_history = true
"#
    ));
    write_release_preset(&home, &root, &job_url, "example");

    run_preset_cli(
        &home,
        &mut server,
        "",
        "example",
        &["-U", &job_url, "--preset", "release"],
        true,
    )
    .await;

    let history_raw = fs::read_to_string(home.data_dir().join("history.toml"))
        .expect("service enable_history = true must create history.toml");
    let history_toml: toml::Value = toml::from_str(&history_raw).expect("valid history.toml");
    let entries = history_toml["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"].as_str(), Some("example"));
    assert!(entries[0]["created_at"].as_integer().unwrap_or(0) > 0);
    assert!(entries[0]["completed_at"].as_integer().unwrap_or(0) > 0);
    assert!(read_preset_last_used(&home).unwrap_or(0) > 0);
}

#[tokio::test]
async fn cli_enable_history_priority_fast_matrix_exact_job_service_off_and_unmatched_url() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let exact_job_url = format!("{root}/job/example");
    let unmatched_job_url = format!("{root}/unmatched/job/example");

    struct Case {
        label: &'static str,
        config_toml: String,
        service_prefix: &'static str,
        job_url: String,
        extra_args: Vec<&'static str>,
        seed_history: bool,
    }

    let cases = [
        Case {
            label: "global_false_exact_job",
            config_toml: format!(
                r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "exact"
url = "{exact_job_url}"
user = "ci-user"
token = "ci-token"
"#
            ),
            service_prefix: "",
            job_url: exact_job_url.clone(),
            extra_args: vec![],
            seed_history: false,
        },
        Case {
            label: "global_true_service_false",
            config_toml: format!(
                r#"[config]
locale = "en-US"
check_update = false
enable_history = true

[[jenkins]]
name = "override-off"
url = "{root}"
user = "ci-user"
token = "ci-token"
enable_history = false
"#
            ),
            service_prefix: "",
            job_url: exact_job_url.clone(),
            extra_args: vec![],
            seed_history: true,
        },
        Case {
            label: "global_false_unmatched_with_other_service",
            config_toml: format!(
                r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "other"
url = "{root}/configured"
user = "other"
token = "other"
enable_history = true
"#
            ),
            service_prefix: "/unmatched",
            job_url: unmatched_job_url.clone(),
            extra_args: vec!["-u", "cli-user", "-t", "cli-token"],
            seed_history: false,
        },
        Case {
            label: "global_false_no_services_configured",
            config_toml: r#"[config]
locale = "en-US"
check_update = false
enable_history = false
"#
            .to_string(),
            service_prefix: "/unmatched",
            job_url: unmatched_job_url,
            extra_args: vec!["-u", "cli-user", "-t", "cli-token"],
            seed_history: false,
        },
    ];

    for case in cases {
        let home = IsolatedHome::new();
        home.write_config(&case.config_toml);
        let service_url = format!("{root}{}", case.service_prefix);
        write_release_preset(&home, &service_url, &case.job_url, "example");

        let seeded = format!(
            r#"version = 1

[[entries]]
job_url = "{}"
name = "example"
created_at = 1111
completed_at = 2222
"#,
            case.job_url
        );
        if case.seed_history {
            fs::write(home.data_dir().join("history.toml"), &seeded).expect("seed history.toml");
        }

        let mut args = vec!["-U", case.job_url.as_str(), "--preset", "release"];
        args.extend(case.extra_args);
        run_preset_cli(&home, &mut server, case.service_prefix, "example", &args, false).await;

        if case.seed_history {
            assert_eq!(
                fs::read_to_string(home.data_dir().join("history.toml")).unwrap(),
                seeded,
                "[{}] disabled history must leave existing history.toml untouched",
                case.label
            );
        } else {
            assert!(
                !home.data_dir().join("history.toml").exists(),
                "[{}] disabled history must not create history.toml",
                case.label
            );
        }
    }
}
