use std::time::Duration;

use super::{basic_auth_header, parse_cookie_header, IsolatedHome};
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};

const SHORT_TIMEOUT: Duration = Duration::from_secs(5);

fn write_release_preset(home: &IsolatedHome, service_url: &str, job_url: &str, job_name: &str, with_env_param: bool) {
    let params = if with_env_param {
        "\n[jobs.presets.params]\nENV = \"prod\""
    } else {
        ""
    };
    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{service_url}"
job_url = "{job_url}"
job_name = "{job_name}"

[[jobs.presets]]
name = "release"{params}
"#
    ));
}

fn job_api_json(job_url: &str, name: &str, display_name: &str) -> String {
    serde_json::json!({
        "name": name,
        "displayName": display_name,
        "url": format!("{}/", job_url.trim_end_matches('/')),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string()
}

fn request_pairs(recorded: &[CapturedRequest]) -> Vec<(&str, &str)> {
    recorded
        .iter()
        .map(|req| (req.method.as_str(), req.path.as_str()))
        .collect()
}

fn read_jenkins_entries(home: &IsolatedHome) -> (String, Vec<toml::Value>) {
    let raw = std::fs::read_to_string(home.config_path()).expect("read .jenkins.toml");
    let parsed: toml::Value = toml::from_str(&raw).expect("valid .jenkins.toml");
    let entries = parsed["jenkins"].as_array().expect("jenkins array").clone();
    (raw, entries)
}

#[tokio::test]
async fn cli_job_url_inherits_service_base_not_parent_folder_and_preserves_other_cookie_keys() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let service_url = format!("{root}/jenkins");
    let folder_url = format!("{service_url}/job/folder");
    let job_url = format!("{folder_url}/job/example");

    // Place sibling-prefix, root, and parent-folder entries ahead of `/jenkins` to verify:
    // - no naive `starts_with` matching,
    // - no root-context hijacking,
    // - no parent-folder credential inheritance,
    // - no index-0 write-back bug.
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "sibling-prefix"
url = "{root}/jenkins-evil"
user = "wrong-sibling"
token = "wrong-sibling"
cookie = "jwt_token=keep-sibling"

[[jenkins]]
name = "root-service"
url = "{root}"
user = "wrong-root"
token = "wrong-root"
cookie = "jwt_token=keep-root"

[[jenkins]]
name = "parent-folder"
url = "{folder_url}"
user = "wrong-folder"
token = "wrong-folder"
cookie = "jwt_token=keep-folder"

[jenkins.cookie_refresh]
url = "{service_url}/auth/folder-refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"

[[jenkins]]
name = "primary-context"
url = "{service_url}"
user = "svc-user"
token = "svc-token"
cookie = "jwt_token=stale-svc-jwt; other=persisted"

[jenkins.cookie_refresh]
url = "{service_url}/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"
"#
    ));
    write_release_preset(&home, &service_url, &job_url, "example", true);

    let config_xml = r#"<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
        <hudson.model.StringParameterDefinition><name>ENV</name><defaultValue>dev</defaultValue></hudson.model.StringParameterDefinition>
    </parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>"#;
    let job_json = job_api_json(&job_url, "example", "Nested Example");

    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/jenkins/auth/refresh") => MockResponse::ok(r#"{"token":"fresh-svc-jwt"}"#)
                    .with_header("Set-Cookie", "other=server-changed; Path=/jenkins")
                    .with_header("Set-Cookie", "JSESSIONID=svc-tmp; Path=/jenkins"),
                ("GET", "/jenkins/job/folder/job/example/api/json") => MockResponse::ok(job_json.clone()),
                ("GET", "/jenkins/job/folder/job/example/config.xml") => MockResponse::ok(config_xml),
                ("POST", "/jenkins/job/folder/job/example/buildWithParameters") => {
                    MockResponse::status("500 Internal Server Error", "stop after verifying trigger headers")
                }
                _ => MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                ),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert!(output.stderr_plain().contains("Failed to trigger build"));
    assert_eq!(
        request_pairs(&recorded),
        vec![
            ("POST", "/jenkins/auth/refresh"),
            ("GET", "/jenkins/job/folder/job/example/api/json"),
            ("GET", "/jenkins/job/folder/job/example/config.xml"),
            ("POST", "/jenkins/job/folder/job/example/buildWithParameters"),
        ]
    );

    let expected_auth = basic_auth_header("svc-user", "svc-token");
    for req in &recorded[1..] {
        assert_eq!(req.header("authorization"), Some(expected_auth.as_str()));
        assert_eq!(
            parse_cookie_header(req.header("cookie").unwrap_or_default()),
            vec![
                ("JSESSIONID".to_string(), "svc-tmp".to_string()),
                ("jwt_token".to_string(), "fresh-svc-jwt".to_string()),
                ("other".to_string(), "server-changed".to_string()),
            ]
        );
    }

    let (raw, entries) = read_jenkins_entries(&home);
    assert_eq!(entries.len(), 4, "config:\n{raw}");
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=keep-sibling"));
    assert_eq!(entries[1]["cookie"].as_str(), Some("jwt_token=keep-root"));
    assert_eq!(entries[2]["cookie"].as_str(), Some("jwt_token=keep-folder"));
    // Only `jwt_token` (configured in `cookie_updates`) was updated; existing `other=persisted`
    // must be preserved with its original value, and transient `JSESSIONID` must not be written.
    assert_eq!(
        entries[3]["cookie"].as_str(),
        Some("jwt_token=fresh-svc-jwt; other=persisted"),
        "config:\n{raw}"
    );
    assert_eq!(entries[3]["user"].as_str(), Some("svc-user"));
    assert_eq!(entries[3]["token"].as_str(), Some("svc-token"));
    assert_eq!(entries[3]["url"].as_str(), Some(service_url.as_str()));
}

#[tokio::test]
async fn cli_exact_job_url_config_persists_refreshed_and_set_cookie_to_exact_entry() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "unrelated"
url = "{root}/unrelated"
cookie = "jwt_token=keep-unrelated"

[[jenkins]]
name = "exact-job"
url = "{job_url}"
user = "job-user"
token = "job-token"
cookie = "jwt_token=stale-job-jwt; other=keep-exact"

[jenkins.cookie_refresh]
url = "{root}/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"
"#
    ));
    write_release_preset(&home, &root, &job_url, "example", false);

    let job_json = job_api_json(&job_url, "example", "Example");
    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/auth/refresh") => MockResponse::ok(r#"{"token":"fresh-job-jwt"}"#)
                    .with_header("Set-Cookie", "JSESSIONID=job-tmp-1; Path=/"),
                ("GET", "/job/example/api/json") => MockResponse::ok(job_json.clone())
                    .with_header("Set-Cookie", "jwt_token=header-rotated-jwt; Path=/")
                    .with_header("Set-Cookie", "JSESSIONID=job-tmp-2; Path=/"),
                ("GET", "/job/example/config.xml") => MockResponse::ok("<project></project>"),
                ("POST", "/job/example/build") => {
                    MockResponse::status("500 Internal Server Error", "stop after verifying trigger")
                }
                _ => MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                ),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert_eq!(
        request_pairs(&recorded),
        vec![
            ("POST", "/auth/refresh"),
            ("GET", "/job/example/api/json"),
            ("GET", "/job/example/config.xml"),
            ("POST", "/job/example/build"),
        ]
    );

    let expected_auth = basic_auth_header("job-user", "job-token");
    assert_eq!(recorded[1].header("authorization"), Some(expected_auth.as_str()));
    assert_eq!(
        parse_cookie_header(recorded[1].header("cookie").unwrap_or_default()),
        vec![
            ("JSESSIONID".to_string(), "job-tmp-1".to_string()),
            ("jwt_token".to_string(), "fresh-job-jwt".to_string()),
            ("other".to_string(), "keep-exact".to_string()),
        ]
    );
    for req in &recorded[2..] {
        assert_eq!(req.header("authorization"), Some(expected_auth.as_str()));
        assert_eq!(
            parse_cookie_header(req.header("cookie").unwrap_or_default()),
            vec![
                ("JSESSIONID".to_string(), "job-tmp-2".to_string()),
                ("jwt_token".to_string(), "header-rotated-jwt".to_string()),
                ("other".to_string(), "keep-exact".to_string()),
            ]
        );
    }

    let (raw, entries) = read_jenkins_entries(&home);
    assert_eq!(entries.len(), 2, "config:\n{raw}");
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=keep-unrelated"));
    assert_eq!(
        entries[1]["cookie"].as_str(),
        Some("jwt_token=header-rotated-jwt; other=keep-exact"),
        "config:\n{raw}"
    );
    assert_eq!(entries[1]["url"].as_str(), Some(job_url.as_str()));
    assert_eq!(entries[1]["user"].as_str(), Some("job-user"));
}

#[tokio::test]
async fn cli_exact_job_url_takes_precedence_over_base_service_and_persists_only_to_exact_entry() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "unrelated"
url = "{root}/other"
cookie = "jwt_token=keep-other"

[[jenkins]]
name = "base-service"
url = "{root}"
user = "base-user"
token = "base-token"
cookie = "jwt_token=base-old"

[jenkins.cookie_refresh]
url = "{root}/auth/base-refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"

[[jenkins]]
name = "exact-job"
url = "{job_url}"
user = "exact-user"
token = "exact-token"
cookie = "jwt_token=exact-old"

[jenkins.cookie_refresh]
url = "{root}/auth/exact-refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"
"#
    ));
    write_release_preset(&home, &root, &job_url, "example", false);

    let job_json = job_api_json(&job_url, "example", "Example");
    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/auth/exact-refresh") => MockResponse::ok(r#"{"token":"exact-fresh"}"#)
                    .with_header("Set-Cookie", "JSESSIONID=exact-tmp; Path=/"),
                ("GET", "/job/example/api/json") => MockResponse::ok(job_json.clone()),
                ("GET", "/job/example/config.xml") => MockResponse::ok("<project></project>"),
                ("POST", "/job/example/build") => {
                    MockResponse::status("500 Internal Server Error", "stop after verifying trigger")
                }
                _ => MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                ),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert_eq!(
        request_pairs(&recorded),
        vec![
            ("POST", "/auth/exact-refresh"),
            ("GET", "/job/example/api/json"),
            ("GET", "/job/example/config.xml"),
            ("POST", "/job/example/build"),
        ]
    );

    let expected_auth = basic_auth_header("exact-user", "exact-token");
    for req in &recorded[1..] {
        assert_eq!(req.header("authorization"), Some(expected_auth.as_str()));
        assert_eq!(
            parse_cookie_header(req.header("cookie").unwrap_or_default()),
            vec![
                ("JSESSIONID".to_string(), "exact-tmp".to_string()),
                ("jwt_token".to_string(), "exact-fresh".to_string()),
            ]
        );
    }

    let (raw, entries) = read_jenkins_entries(&home);
    assert_eq!(entries.len(), 3, "config:\n{raw}");
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=keep-other"));
    assert_eq!(entries[1]["cookie"].as_str(), Some("jwt_token=base-old"));
    assert_eq!(entries[2]["cookie"].as_str(), Some("jwt_token=exact-fresh"));
}

#[tokio::test]
async fn cli_cookie_override_never_persists_cli_only_keys_into_matched_service() {
    for (initial_cookie_line, expected_persisted_cookie) in
        [("cookie = \"other=persisted\"", Some("other=persisted")), ("", None)]
    {
        let home = IsolatedHome::new();
        let mut server = MockJenkinsServer::start().await;
        let root = server.url().to_string();
        let service_url = format!("{root}/jenkins");
        let job_url = format!("{service_url}/job/example");

        home.write_config(&format!(
            r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "unrelated"
url = "{root}/unrelated"
cookie = "other=keep-unrelated"

[[jenkins]]
name = "primary"
url = "{service_url}"
user = "svc-user"
token = "svc-token"
{initial_cookie_line}
"#
        ));
        write_release_preset(&home, &service_url, &job_url, "example", false);

        let job_json = job_api_json(&job_url, "example", "Example");
        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "-c", "temp=cli", "--preset", "release"], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/jenkins/job/example/api/json") => {
                        MockResponse::ok(job_json.clone()).with_header("Set-Cookie", "temp=rotated; Path=/jenkins")
                    }
                    ("GET", "/jenkins/job/example/config.xml") => MockResponse::ok("<project></project>"),
                    ("POST", "/jenkins/job/example/build") => {
                        MockResponse::status("500 Internal Server Error", "stop after verifying no cli-key persist")
                    }
                    _ => MockResponse::status(
                        "500 Internal Server Error",
                        format!("unexpected request: {}", req.request_line),
                    ),
                }
            })
            .await;

        assert_eq!(output.status_code, Some(1));
        assert_eq!(
            request_pairs(&recorded),
            vec![
                ("GET", "/jenkins/job/example/api/json"),
                ("GET", "/jenkins/job/example/config.xml"),
                ("POST", "/jenkins/job/example/build"),
            ]
        );
        // Runtime requests use the rotated temp cookie in memory.
        assert_eq!(
            parse_cookie_header(recorded[0].header("cookie").unwrap_or_default()),
            vec![("temp".to_string(), "cli".to_string())]
        );
        assert_eq!(
            parse_cookie_header(recorded[1].header("cookie").unwrap_or_default()),
            vec![("temp".to_string(), "rotated".to_string())]
        );

        let (raw, entries) = read_jenkins_entries(&home);
        assert_eq!(entries.len(), 2, "config:\n{raw}");
        assert_eq!(entries[0]["cookie"].as_str(), Some("other=keep-unrelated"));
        assert_eq!(
            entries[1].get("cookie").and_then(|v| v.as_str()),
            expected_persisted_cookie,
            "CLI-only -c key must never be persisted into .jenkins.toml:\n{raw}"
        );
    }
}

#[tokio::test]
async fn cli_sibling_prefix_job_url_does_not_inherit_credentials_or_overwrite_unrelated_service() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let evil_service = format!("{root}/jenkins-evil");
    let evil_job_url = format!("{evil_service}/job/example");

    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "prod-jenkins"
url = "{root}/jenkins"
user = "prod-user"
token = "prod-secret"
cookie = "jwt_token=prod-jwt"

[jenkins.cookie_refresh]
url = "{root}/jenkins/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"
"#
    ));
    write_release_preset(&home, &evil_service, &evil_job_url, "example", false);

    let evil_job_json = job_api_json(&evil_job_url, "example", "Evil Example");
    let (output, recorded) = home
        .spawn_cli(
            &["-U", &evil_job_url, "-c", "jwt_token=cli-only", "--preset", "release"],
            &[],
        )
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/jenkins-evil/job/example/api/json") => MockResponse::ok(evil_job_json.clone())
                    .with_header("Set-Cookie", "jwt_token=evil-rotated; Path=/jenkins-evil"),
                ("GET", "/jenkins-evil/job/example/config.xml") => MockResponse::ok("<project></project>"),
                ("POST", "/jenkins-evil/job/example/build") => {
                    MockResponse::status("500 Internal Server Error", "stop after verifying isolation")
                }
                _ => MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                ),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert_eq!(
        request_pairs(&recorded),
        vec![
            ("GET", "/jenkins-evil/job/example/api/json"),
            ("GET", "/jenkins-evil/job/example/config.xml"),
            ("POST", "/jenkins-evil/job/example/build"),
        ]
    );
    for req in &recorded {
        assert_eq!(req.header("authorization"), None);
    }
    assert_eq!(
        parse_cookie_header(recorded[0].header("cookie").unwrap_or_default()),
        vec![("jwt_token".to_string(), "cli-only".to_string())]
    );
    assert_eq!(
        parse_cookie_header(recorded[1].header("cookie").unwrap_or_default()),
        vec![("jwt_token".to_string(), "evil-rotated".to_string())]
    );

    let (raw, entries) = read_jenkins_entries(&home);
    assert_eq!(entries.len(), 1, "config:\n{raw}");
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=prod-jwt"));
}

#[tokio::test]
async fn cli_set_cookie_matching_cli_override_value_still_persists_after_prior_rotation() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let service_url = format!("{root}/jenkins");
    let job_url = format!("{service_url}/job/example");

    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "unrelated"
url = "{root}/unrelated"
cookie = "jwt=keep-unrelated"

[[jenkins]]
name = "primary"
url = "{service_url}"
cookie = "jwt=old; other=file"
"#
    ));
    write_release_preset(&home, &service_url, &job_url, "example", false);

    let job_json = job_api_json(&job_url, "example", "Example");
    let (output, recorded) = home
        .spawn_cli(
            &["-U", &job_url, "-c", "jwt=old; other=overridden", "--preset", "release"],
            &[],
        )
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/jenkins/job/example/api/json") => {
                    MockResponse::ok(job_json.clone()).with_header("Set-Cookie", "jwt=fresh; Path=/jenkins")
                }
                ("GET", "/jenkins/job/example/config.xml") => {
                    MockResponse::ok("<project></project>").with_header("Set-Cookie", "other=overridden; Path=/jenkins")
                }
                ("POST", "/jenkins/job/example/build") => {
                    MockResponse::status("500 Internal Server Error", "stop after verifying persisted cookies")
                }
                _ => MockResponse::status(
                    "500 Internal Server Error",
                    format!("unexpected request: {}", req.request_line),
                ),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(1));
    assert_eq!(
        request_pairs(&recorded),
        vec![
            ("GET", "/jenkins/job/example/api/json"),
            ("GET", "/jenkins/job/example/config.xml"),
            ("POST", "/jenkins/job/example/build"),
        ]
    );

    let (raw, entries) = read_jenkins_entries(&home);
    assert_eq!(entries.len(), 2, "config:\n{raw}");
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt=keep-unrelated"));
    assert_eq!(
        entries[1]["cookie"].as_str(),
        Some("jwt=fresh; other=overridden"),
        "explicit Set-Cookie for an allowed key must persist even when its value matched a prior -c override:\n{raw}"
    );
}
