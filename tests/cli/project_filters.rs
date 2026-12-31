use std::fs;
use std::time::Duration;

use super::{assert_none_present, job_metadata_json, write_minimal_preset, IsolatedHome};
use crate::common::fixtures::{
    BUILD_11_API_PATH, BUILD_11_SUCCESS_JSON, QUEUE_99_API_PATH, QUEUE_99_EXECUTABLE_11_JSON,
};
use crate::common::mock_jenkins::{MockJenkinsServer, MockResponse};

const SHORT_TIMEOUT: Duration = Duration::from_secs(6);
const POLL_TIMEOUT: Duration = Duration::from_secs(12);

#[tokio::test]
async fn cli_default_config_template_uses_valid_filter_comment() {
    let home = IsolatedHome::new();
    let output = home.run_cli(&[], &[], SHORT_TIMEOUT).await;
    assert_eq!(output.status_code, Some(1));

    let template = fs::read_to_string(home.config_path()).expect("default .jenkins.toml should exist");
    assert!(
        template.contains("# includes = []"),
        "expected empty includes comment in default config template"
    );
    assert!(
        !template.contains("# includes = [\"*\"]"),
        "default config template must not suggest invalid regex '*'"
    );
}

#[tokio::test]
async fn cli_rejects_invalid_project_filters_fail_fast_without_network_mutation_or_secret_leaks() {
    let include_canary = "FILTER_INCLUDE_SECRET_中文";
    let exclude_canary = "FILTER_EXCLUDE_SECRET_令牌";
    let token_canary = "SECRET_API_TOKEN_FILTER_CASE";
    let cookie_canary = "SECRET_REFRESH_COOKIE_FILTER_CASE";

    struct Case {
        label: &'static str,
        filter_lines: String,
        extra_env: &'static [(&'static str, &'static str)],
        expected_field: &'static str,
        expected_entry: &'static str,
        seed_state_files: bool,
    }

    let cases = [
        Case {
            label: "invalid_includes_normal_with_seeded_files",
            filter_lines: format!(r#"includes = ["^ok-", "(?P<{include_canary}>[unclosed"]"#),
            extra_env: &[],
            expected_field: "includes",
            expected_entry: "#2",
            seed_state_files: true,
        },
        Case {
            label: "invalid_includes_debug_without_state_files",
            filter_lines: format!(r#"includes = ["^ok-", "(?P<{include_canary}>[unclosed"]"#),
            extra_env: &[("JENKINS_DEBUG", "1")],
            expected_field: "includes",
            expected_entry: "#2",
            seed_state_files: false,
        },
        Case {
            label: "bare_wildcard_includes_not_treated_as_glob",
            filter_lines: r#"includes = ["*"]"#.to_string(),
            extra_env: &[],
            expected_field: "includes",
            expected_entry: "#1",
            seed_state_files: false,
        },
        Case {
            label: "invalid_excludes_debug_with_seeded_files",
            filter_lines: format!(r#"excludes = ["{exclude_canary}["]"#),
            extra_env: &[("JENKINS_DEBUG", "1")],
            expected_field: "excludes",
            expected_entry: "#1",
            seed_state_files: true,
        },
    ];

    let forbidden = [
        include_canary,
        exclude_canary,
        token_canary,
        cookie_canary,
        "unclosed",
        "regex parse error",
        "*",
    ];

    for case in cases {
        let mut server = MockJenkinsServer::start().await;
        let root = server.url().to_string();
        let home = IsolatedHome::new();
        let config_content = format!(
            r#"[config]
locale = "en-US"
check_update = false
enable_history = true

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
token = "{token_canary}"
cookie = "jwt={cookie_canary}"
{}

[jenkins.cookie_refresh]
url = "{root}/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt = "body.json:token"
"#,
            case.filter_lines
        );
        home.write_config(&config_content);

        let seeded_history = format!(
            "version = 1\n\n[[entries]]\njob_url = \"{root}/job/example\"\nname = \"example\"\ncreated_at = 100\ncompleted_at = 200\n"
        );
        let seeded_presets = format!(
            "version = 2\n\n[[jobs]]\nservice_url = \"{root}\"\njob_url = \"{root}/job/example\"\njob_name = \"example\"\n\n[[jobs.presets]]\nname = \"release\"\n"
        );
        if case.seed_state_files {
            fs::create_dir_all(home.data_dir()).expect("create data dir");
            fs::write(home.history_path(), &seeded_history).expect("seed history");
            fs::write(home.presets_path(), &seeded_presets).expect("seed presets");
        }

        let (output, recorded) = home
            .spawn_cli(&[], case.extra_env)
            .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
                MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line))
            })
            .await;

        assert_eq!(output.status_code, Some(1), "[{}] expected exit 1", case.label);
        assert!(
            recorded.is_empty(),
            "[{}] invalid filters must fail before any HTTP/refresh request, got: {:?}",
            case.label,
            recorded
                .iter()
                .map(|r| format!("{} {}", r.method, r.path))
                .collect::<Vec<_>>()
        );

        let stdout = output.stdout_plain();
        let stderr = output.stderr_plain();
        assert!(!stderr.contains("panicked at"), "[{}] must not panic", case.label);
        assert_eq!(
            stderr.matches("Invalid regex pattern").count(),
            1,
            "[{}] expected single filter error message",
            case.label
        );
        assert!(
            stderr.contains(case.expected_field) && stderr.contains(case.expected_entry),
            "[{}] expected field {} and entry {} in stderr",
            case.label,
            case.expected_field,
            case.expected_entry
        );
        assert_none_present("stdout", &stdout, &forbidden);
        assert_none_present("stderr", &stderr, &forbidden);

        assert!(
            fs::read_to_string(home.config_path()).expect("read config") == config_content,
            "[{}] config must remain untouched",
            case.label
        );
        if case.seed_state_files {
            assert!(
                fs::read_to_string(home.history_path()).expect("read history") == seeded_history,
                "[{}] history must remain untouched",
                case.label
            );
            assert!(
                fs::read_to_string(home.presets_path()).expect("read presets") == seeded_presets,
                "[{}] presets must remain untouched",
                case.label
            );
        } else {
            assert!(
                !home.history_path().exists(),
                "[{}] must not create history.toml before filter validation",
                case.label
            );
            assert!(
                !home.presets_path().exists(),
                "[{}] must not create presets.toml before filter validation",
                case.label
            );
        }
    }
}

#[tokio::test]
async fn cli_invalid_filters_do_not_block_job_url_or_unselected_services_and_valid_filters_apply() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();

    // 1. Direct Job URL + --preset bypasses project filters even when both an unrelated service
    //    and the matched service contain invalid includes/excludes.
    let home = IsolatedHome::new();
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "broken-other"
url = "{root}/other"
user = "bob"
token = "other-token"
includes = ["*"]
excludes = ["["]

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
token = "api-token"
includes = ["*"]
excludes = ["["]
"#
    ));
    let job_url = write_minimal_preset(&home, &root, "example");
    let root_for_mock = root.clone();

    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, POLL_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root_for_mock, "example")),
                ("GET", "/job/example/config.xml") => MockResponse::ok("<project></project>"),
                ("POST", "/job/example/build") => MockResponse::created("/queue/item/99/"),
                ("GET", QUEUE_99_API_PATH) => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
                ("GET", BUILD_11_API_PATH) => MockResponse::ok(BUILD_11_SUCCESS_JSON),
                ("GET", "/job/example/11/logText/progressiveHtml?start=0") => MockResponse::console("ok\n", 3),
                _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(0), "stderr:\n{}", output.stderr_plain());
    assert_eq!(
        recorded
            .iter()
            .filter(|r| r.method == "POST")
            .map(|r| r.path.as_str())
            .collect::<Vec<_>>(),
        vec!["/job/example/build"]
    );

    // 2. Service URL with valid filters + another unselected service with invalid filters succeeds
    //    and applies exclude-precedence cleanly (all jobs filtered out -> friendly exit 0).
    let home2 = IsolatedHome::new();
    home2.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "broken-other"
url = "{root}/other"
user = "bob"
token = "other-token"
includes = ["*"]

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
token = "api-token"
includes = ["^api-"]
excludes = ["deprecated$"]
"#
    ));
    let projects_body = serde_json::json!({
        "jobs": [
            {
                "name": "api-deprecated",
                "displayName": "API Deprecated",
                "url": format!("{root}/job/api-deprecated/"),
                "_class": "hudson.model.FreeStyleProject"
            },
            {
                "name": "web-app",
                "displayName": "Web App",
                "url": format!("{root}/job/web-app/"),
                "_class": "hudson.model.FreeStyleProject"
            }
        ]
    })
    .to_string();

    let (output2, recorded2) = home2
        .spawn_cli(&["-U", &root], &[])
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            if req.method == "GET" && req.path.starts_with("/api/json?tree=") {
                MockResponse::ok(projects_body.clone())
            } else {
                MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line))
            }
        })
        .await;

    assert_eq!(output2.status_code, Some(0), "stderr:\n{}", output2.stderr_plain());
    assert_eq!(recorded2.len(), 1);
    assert!(
        output2.stdout_plain().contains("No available projects found"),
        "stdout:\n{}",
        output2.stdout_plain()
    );
}
