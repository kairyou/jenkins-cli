mod cli;
#[cfg(unix)]
mod common;

use std::time::Duration;

use cli::run_cli_stateless;
#[cfg(unix)]
use cli::{basic_auth_header, parse_cookie_header, parse_form_body, IsolatedHome};
#[cfg(unix)]
use common::fixtures::{
    BUILD_11_API_PATH, BUILD_11_RUNNING_JSON, BUILD_11_SUCCESS_JSON, QUEUE_99_API_PATH, QUEUE_99_EXECUTABLE_11_JSON,
};
#[cfg(unix)]
use common::mock_jenkins::{MockJenkinsServer, MockResponse};

const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const BUILD_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(unix)]
fn job_json(base_url: &str, name: &str, display_name: &str) -> String {
    serde_json::json!({
        "name": name,
        "displayName": display_name,
        "url": format!("{base_url}/job/{name}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string()
}

#[tokio::test]
async fn cli_help_and_version_succeed() {
    let help = run_cli_stateless(&["--help"], SHORT_TIMEOUT).await;
    assert_eq!(help.status_code, Some(0), "stderr: {}", help.stderr_plain());
    let help_out = help.stdout_plain();
    for flag in ["--url", "--user", "--token", "--cookie", "--preset"] {
        assert!(help_out.contains(flag), "expected {flag} in --help output:\n{help_out}");
    }

    let version = run_cli_stateless(&["--version"], SHORT_TIMEOUT).await;
    assert_eq!(version.status_code, Some(0), "stderr: {}", version.stderr_plain());
    let version_out = version.stdout_plain();
    assert!(version_out.contains("jenkins"), "stdout:\n{version_out}");
    assert!(
        version_out.contains(env!("CARGO_PKG_VERSION")),
        "expected package version in --version output:\n{version_out}"
    );
}

#[tokio::test]
async fn cli_rejects_unknown_flag_and_missing_value() {
    let unknown = run_cli_stateless(&["--unknown-cli-flag"], SHORT_TIMEOUT).await;
    assert_eq!(unknown.status_code, Some(2));
    assert!(
        unknown.stderr_plain().contains("--unknown-cli-flag"),
        "stderr:\n{}",
        unknown.stderr_plain()
    );

    let missing_value = run_cli_stateless(&["--preset"], SHORT_TIMEOUT).await;
    assert_eq!(missing_value.status_code, Some(2));
    assert!(
        missing_value.stderr_plain().contains("--preset"),
        "stderr:\n{}",
        missing_value.stderr_plain()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cli_exits_with_instructions_when_config_is_missing() {
    let home = IsolatedHome::new();
    assert!(!home.config_path().exists());

    let output = home.run_cli(&[], &[], SHORT_TIMEOUT).await;
    assert_eq!(output.status_code, Some(1));
    assert!(
        home.config_path().exists(),
        "expected default .jenkins.toml to be created inside isolated HOME"
    );
    assert!(
        output
            .stderr_plain()
            .contains("Please fill in the required configuration"),
        "stderr:\n{}",
        output.stderr_plain()
    );
    assert!(
        output.stdout_plain().contains("Log in to Jenkins"),
        "stdout:\n{}",
        output.stdout_plain()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cli_rejects_low_version_mintty_without_network_or_config() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let job_url = format!("{}/job/example", server.url());

    let (output, recorded) = home
        .spawn_cli(
            &["-U", &job_url, "--preset", "local"],
            &[("TERM_PROGRAM", "mintty"), ("TERM_PROGRAM_VERSION", "3.6.3")],
        )
        .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
            MockResponse::status(
                "500 Internal Server Error",
                format!("unexpected request: {}", req.request_line),
            )
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert!(
        recorded.is_empty(),
        "expected zero network requests for unsupported mintty, got: {:?}",
        recorded
    );
    assert!(
        !home.config_path().exists(),
        "terminal check should exit before creating .jenkins.toml"
    );
    assert!(
        output.stdout_plain().contains("Git Bash"),
        "stdout:\n{}",
        output.stdout_plain()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cli_preset_requires_job_url_without_making_requests() {
    let home = IsolatedHome::new();
    home.write_default_config();
    let mut server = MockJenkinsServer::start().await;
    let root_url = server.url().to_string();

    let (output, recorded) = home
        .spawn_cli(&["-U", &root_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
            MockResponse::status(
                "500 Internal Server Error",
                format!("unexpected request: {}", req.request_line),
            )
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert!(
        recorded.is_empty(),
        "expected zero HTTP requests when --preset lacks a job URL, got: {:?}",
        recorded
    );
    assert!(
        output
            .stderr_plain()
            .contains("--preset requires -U/--url to point to a Jenkins job URL"),
        "stderr:\n{}",
        output.stderr_plain()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cli_missing_preset_fetches_job_metadata_without_triggering_build() {
    let home = IsolatedHome::new();
    home.write_default_config();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "existing"
"#
    ));

    let root_for_mock = root.clone();
    let (output, recorded) = home
        .spawn_cli(
            &[
                "-U",
                &job_url,
                "-u",
                "alice",
                "-t",
                "secret-token",
                "--preset",
                "missing",
            ],
            &[],
        )
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/example/api/json") => {
                    MockResponse::ok(job_json(&root_for_mock, "example", "Example Job"))
                }
                ("GET", "/job/example/config.xml") => MockResponse::ok("<project></project>"),
                _ => MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                ),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert!(
        output
            .stderr_plain()
            .contains("Parameter preset not found for this job: missing"),
        "stderr:\n{}",
        output.stderr_plain()
    );
    let pairs: Vec<(&str, &str)> = recorded.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect();
    assert_eq!(
        pairs,
        vec![("GET", "/job/example/api/json"), ("GET", "/job/example/config.xml")]
    );
    let expected_auth = basic_auth_header("alice", "secret-token");
    for req in &recorded {
        assert_eq!(req.header("authorization"), Some(expected_auth.as_str()));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cli_preset_parameterized_build_succeeds_and_persists_history_and_preset() {
    let home = IsolatedHome::new();
    home.write_default_config();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"
display_name = "Example Job"

[[jobs.presets]]
name = "release"
[jobs.presets.params]
BRANCH = "release/1.0"
DRY_RUN = "false"
API_SECRET = "<DEFAULT>"
[jobs.presets.param_types]
API_SECRET = "password"
"#
    ));

    let config_xml = r#"<flow-definition>
  <properties>
    <hudson.model.ParametersDefinitionProperty>
      <parameterDefinitions>
        <hudson.model.StringParameterDefinition>
          <name>BRANCH</name>
          <defaultValue>main</defaultValue>
        </hudson.model.StringParameterDefinition>
        <hudson.model.BooleanParameterDefinition>
          <name>DRY_RUN</name>
          <defaultValue>true</defaultValue>
        </hudson.model.BooleanParameterDefinition>
        <hudson.model.StringParameterDefinition>
          <name>REGION</name>
          <defaultValue>us-east</defaultValue>
        </hudson.model.StringParameterDefinition>
        <hudson.model.PasswordParameterDefinition>
          <name>API_SECRET</name>
          <defaultValue>{AQAAABAAAAAQsecret}</defaultValue>
        </hudson.model.PasswordParameterDefinition>
      </parameterDefinitions>
    </hudson.model.ParametersDefinitionProperty>
  </properties>
</flow-definition>"#;

    let root_for_mock = root.clone();
    let mut build_status_calls = 0usize;
    let (output, recorded) = home
        .spawn_cli(
            &["-U", &job_url, "-u", "ci-bot", "-t", "tok123", "--preset", "release"],
            &[],
        )
        .run_with_mock(&mut server, BUILD_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/example/api/json") => {
                    MockResponse::ok(job_json(&root_for_mock, "example", "Example Job"))
                }
                ("GET", "/job/example/config.xml") => MockResponse::ok(config_xml),
                ("POST", "/job/example/buildWithParameters") => MockResponse::created("/queue/item/99/"),
                ("GET", QUEUE_99_API_PATH) => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
                ("GET", BUILD_11_API_PATH) => {
                    build_status_calls += 1;
                    if build_status_calls == 1 {
                        MockResponse::ok(BUILD_11_RUNNING_JSON)
                    } else {
                        MockResponse::ok(BUILD_11_SUCCESS_JSON)
                    }
                }
                ("GET", "/job/example/11/logText/progressiveHtml?start=0") => {
                    MockResponse::console("<div>Building step 1</div>\n", 26)
                }
                ("GET", "/job/example/11/logText/progressiveHtml?start=26") => {
                    MockResponse::console("<div>Deploy complete</div>\n", 53)
                }
                _ => MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                ),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(0), "stderr:\n{}", output.stderr_plain());

    let pairs: Vec<(&str, &str)> = recorded.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect();
    assert_eq!(
        pairs,
        vec![
            ("GET", "/job/example/api/json"),
            ("GET", "/job/example/config.xml"),
            ("POST", "/job/example/buildWithParameters"),
            ("GET", QUEUE_99_API_PATH),
            ("GET", BUILD_11_API_PATH),
            ("GET", "/job/example/11/logText/progressiveHtml?start=0"),
            ("GET", BUILD_11_API_PATH),
            ("GET", "/job/example/11/logText/progressiveHtml?start=26"),
        ]
    );

    let expected_auth = basic_auth_header("ci-bot", "tok123");
    for req in &recorded {
        assert_eq!(req.header("authorization"), Some(expected_auth.as_str()));
    }

    let trigger_req = &recorded[2];
    let content_type = trigger_req.header("content-type").unwrap_or_default();
    assert!(
        content_type.starts_with("application/x-www-form-urlencoded"),
        "expected form Content-Type, got: {content_type:?}"
    );
    assert_eq!(
        parse_form_body(&trigger_req.body),
        vec![
            ("BRANCH".to_string(), "release/1.0".to_string()),
            ("DRY_RUN".to_string(), "false".to_string()),
            ("REGION".to_string(), "us-east".to_string()),
        ],
        "expected exact form fields without duplicate keys or DEFAULT_PARAM_VALUE password"
    );

    let stdout = output.stdout_plain();
    assert!(stdout.contains("Job URL:"), "stdout:\n{stdout}");
    assert!(stdout.contains("Building step 1"), "stdout:\n{stdout}");
    assert!(stdout.contains("Deploy complete"), "stdout:\n{stdout}");

    // Verify history.toml persisted with completed_at > 0.
    let history_raw = std::fs::read_to_string(home.history_path()).expect("history.toml should be written");
    let history_toml: toml::Value = toml::from_str(&history_raw).expect("valid history.toml");
    let entries = history_toml["entries"].as_array().expect("history entries array");
    assert_eq!(entries.len(), 1, "history.toml:\n{history_raw}");
    let entry = &entries[0];
    assert_eq!(entry["name"].as_str(), Some("example"));
    assert!(entry["created_at"].as_integer().unwrap_or(0) > 0);
    assert!(
        entry["completed_at"].as_integer().unwrap_or(0) > 0,
        "completed_at should be recorded after successful build:\n{history_raw}"
    );
    assert_eq!(entry["params"]["BRANCH"]["value"].as_str(), Some("release/1.0"));
    assert_eq!(entry["params"]["REGION"]["value"].as_str(), Some("us-east"));

    // Verify presets.toml updated last_preset and last_used_at.
    let presets_raw = std::fs::read_to_string(home.presets_path()).expect("presets.toml should exist");
    let presets_toml: toml::Value = toml::from_str(&presets_raw).expect("valid presets.toml");
    let jobs = presets_toml["jobs"].as_array().expect("jobs array");
    assert_eq!(jobs.len(), 1, "presets.toml:\n{presets_raw}");
    assert_eq!(jobs[0]["last_preset"].as_str(), Some("release"));
    let preset = &jobs[0]["presets"].as_array().expect("presets array")[0];
    assert_eq!(preset["name"].as_str(), Some("release"));
    assert!(
        preset["last_used_at"].as_integer().unwrap_or(0) > 0,
        "preset last_used_at should be updated:\n{presets_raw}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cli_plain_build_path_and_failure_log_url_without_completed_timestamp() {
    let home = IsolatedHome::new();
    home.write_default_config();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/plain");

    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "plain"

[[jobs.presets]]
name = "default"
"#
    ));

    let root_for_mock = root.clone();
    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "default"], &[])
        .run_with_mock(&mut server, BUILD_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/plain/api/json") => MockResponse::ok(job_json(&root_for_mock, "plain", "Plain Job")),
                ("GET", "/job/plain/config.xml") => MockResponse::ok("<project></project>"),
                ("POST", "/job/plain/build") => MockResponse::created("/queue/item/99/"),
                ("GET", QUEUE_99_API_PATH) => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
                ("GET", "/job/plain/11/api/json") => {
                    MockResponse::ok(r#"{"building":false,"number":11,"result":"FAILURE"}"#)
                }
                ("GET", "/job/plain/11/logText/progressiveHtml?start=0") => {
                    MockResponse::console("<div>Lint failed</div>\n", 22)
                }
                _ => MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                ),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(0), "stderr:\n{}", output.stderr_plain());
    let pairs: Vec<(&str, &str)> = recorded.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect();
    assert_eq!(
        pairs,
        vec![
            ("GET", "/job/plain/api/json"),
            ("GET", "/job/plain/config.xml"),
            ("POST", "/job/plain/build"),
            ("GET", QUEUE_99_API_PATH),
            ("GET", "/job/plain/11/api/json"),
            ("GET", "/job/plain/11/logText/progressiveHtml?start=0"),
        ]
    );
    assert!(
        recorded[2].body.is_empty(),
        "plain /build trigger should have an empty body, got: {:?}",
        recorded[2].body
    );

    let stdout = output.stdout_plain();
    assert!(stdout.contains("Lint failed"), "stdout:\n{stdout}");
    assert!(
        stdout.contains(&format!("Log URL: {root}/job/plain/11/consoleText")),
        "expected consoleText Log URL on failed build:\n{stdout}"
    );

    let history_raw = std::fs::read_to_string(home.history_path()).expect("history.toml should be written");
    let history_toml: toml::Value = toml::from_str(&history_raw).expect("valid history.toml");
    let entry = &history_toml["entries"].as_array().expect("entries")[0];
    assert_eq!(
        entry["completed_at"].as_integer(),
        Some(0),
        "failed build must not stamp completed_at:\n{history_raw}"
    );
}

#[cfg(unix)]
async fn assert_trigger_build_failure_does_not_retry(trigger_response: MockResponse) {
    let home = IsolatedHome::new();
    home.write_default_config();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "local"
[jobs.presets.params]
ENV = "staging"
"#
    ));

    let config_xml = r#"<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
        <hudson.model.StringParameterDefinition><name>ENV</name><defaultValue>dev</defaultValue></hudson.model.StringParameterDefinition>
    </parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>"#;

    let root_for_mock = root.clone();
    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "local"], &[])
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/example/api/json") => {
                    MockResponse::ok(job_json(&root_for_mock, "example", "Example Job"))
                }
                ("GET", "/job/example/config.xml") => MockResponse::ok(config_xml),
                ("POST", "/job/example/buildWithParameters") => trigger_response.clone(),
                ("GET", "/login") => MockResponse::status("403 Forbidden", "redirect should not be followed"),
                _ => MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                ),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert!(
        output.stderr_plain().contains("Failed to trigger build"),
        "stderr:\n{}",
        output.stderr_plain()
    );
    let pairs: Vec<(&str, &str)> = recorded.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect();
    assert_eq!(
        pairs,
        vec![
            ("GET", "/job/example/api/json"),
            ("GET", "/job/example/config.xml"),
            ("POST", "/job/example/buildWithParameters"),
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cli_trigger_build_302_does_not_follow_redirect_or_resubmit() {
    assert_trigger_build_failure_does_not_retry(MockResponse::redirect("/login")).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cli_trigger_build_500_exits_without_retrying_submission() {
    assert_trigger_build_failure_does_not_retry(MockResponse::status(
        "500 Internal Server Error",
        "jenkins internal error",
    ))
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn cli_cookie_refresh_persists_only_configured_key_for_matching_service() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();

    // Place the unrelated service first so a regression that always updates index 0 fails.
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "unrelated"
url = "{root}/unrelated"
cookie = "jwt_token=keep-untouched"

[[jenkins]]
name = "primary"
url = "{root}"
cookie = "jwt_token=stale-jwt"

[jenkins.cookie_refresh]
url = "{root}/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"
"#
    ));

    let (output, recorded) = home
        .spawn_cli(&["-U", &root], &[])
        .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
            if req.method == "POST" && req.path == "/auth/refresh" {
                MockResponse::ok(r#"{"token":"fresh-jwt"}"#)
                    .with_header("Set-Cookie", "JSESSIONID=transient-session; Path=/")
            } else if req.method == "GET" && req.path.starts_with("/api/json?tree=") {
                // Exit cleanly before entering interactive project selection.
                MockResponse::status("500 Internal Server Error", "stop after verifying refreshed cookie")
            } else {
                MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                )
            }
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert!(
        output.stderr_plain().contains("Failed to get projects"),
        "stderr:\n{}",
        output.stderr_plain()
    );
    assert_eq!(recorded.len(), 2, "recorded requests: {:?}", recorded);
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(recorded[0].path, "/auth/refresh");
    assert_eq!(recorded[1].method, "GET");
    assert!(
        recorded[1].path.starts_with("/api/json?tree="),
        "unexpected path: {}",
        recorded[1].path
    );

    let sent_cookie = recorded[1].header("cookie").unwrap_or_default();
    assert_eq!(
        parse_cookie_header(sent_cookie),
        vec![
            ("JSESSIONID".to_string(), "transient-session".to_string()),
            ("jwt_token".to_string(), "fresh-jwt".to_string()),
        ],
        "expected exact refreshed + transient cookies without stale duplicates: {sent_cookie}"
    );

    // Verify persisted .jenkins.toml updated only the matching second entry and configured key.
    let updated_raw = std::fs::read_to_string(home.config_path()).expect("read updated .jenkins.toml");
    let updated_toml: toml::Value = toml::from_str(&updated_raw).expect("valid updated .jenkins.toml");
    let services = updated_toml["jenkins"].as_array().expect("jenkins services array");
    assert_eq!(services.len(), 2, "config:\n{updated_raw}");
    assert_eq!(
        services[0]["cookie"].as_str(),
        Some("jwt_token=keep-untouched"),
        "unrelated leading service entry must remain untouched:\n{updated_raw}"
    );
    assert_eq!(
        services[1]["cookie"].as_str(),
        Some("jwt_token=fresh-jwt"),
        "only configured key should be persisted for the matching service, never transient JSESSIONID:\n{updated_raw}"
    );
}
