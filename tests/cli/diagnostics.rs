use std::time::Duration;

use super::IsolatedHome;
use crate::common::fixtures::{QUEUE_99_API_PATH, QUEUE_99_EXECUTABLE_11_JSON};
use crate::common::mock_jenkins::{MockJenkinsServer, MockResponse};

const SHORT_TIMEOUT: Duration = Duration::from_secs(8);
const POLL_TIMEOUT: Duration = Duration::from_secs(20);

fn job_metadata_json(root: &str, name: &str) -> String {
    serde_json::json!({
        "name": name,
        "displayName": format!("Job {name}"),
        "url": format!("{root}/job/{name}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string()
}

fn setup_isolated_job(root: &str, job_name: &str, jenkins_section: &str) -> (IsolatedHome, String) {
    let home = IsolatedHome::new();
    let job_url = format!("{root}/job/{job_name}");
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

{jenkins_section}
"#
    ));
    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "{job_name}"

[[jobs.presets]]
name = "release"
"#
    ));
    (home, job_url)
}

fn basic_service_section(root: &str, token: &str) -> String {
    format!(
        r#"[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
token = "{token}""#
    )
}

fn assert_none_present(label: &str, text: &str, forbidden: &[&str]) {
    // A failing assertion must not echo the marker or captured CLI output.
    for (index, needle) in forbidden.iter().enumerate() {
        assert!(
            !text.contains(needle),
            "{label} contained forbidden marker at index {index}"
        );
    }
}

#[tokio::test]
async fn cli_config_xml_http_502_exits_cleanly_once_without_panicking_or_leaking_body() {
    let body_secret = "BAD_GATEWAY_BODY_秘密_🚀";

    for extra_env in [&[][..], &[("JENKINS_DEBUG", "1")][..]] {
        let mut server = MockJenkinsServer::start().await;
        let root = server.url().to_string();
        let (home, job_url) = setup_isolated_job(&root, "example", &basic_service_section(&root, "TOKEN_SECRET_502"));

        let root_clone = root.clone();
        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], extra_env)
            .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root_clone, "example")),
                    ("GET", "/job/example/config.xml") => MockResponse::status("502 Bad Gateway", body_secret),
                    _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
                }
            })
            .await;

        let stdout = output.stdout_plain();
        let stderr = output.stderr_plain();
        assert_eq!(output.status_code, Some(1));
        assert_eq!(recorded.len(), 2);
        assert!(!stderr.contains("panicked at"), "must not panic");
        assert_eq!(stderr.matches("Failed to get job parameters").count(), 1);
        assert!(stderr.contains("HTTP 502"), "expected HTTP 502 in stderr");
        assert_none_present("stdout", &stdout, &[body_secret, "TOKEN_SECRET_502", "/config.xml"]);
        assert_none_present(
            "stderr",
            &stderr,
            &[body_secret, "TOKEN_SECRET_502", "/config.xml", "Response:"],
        );
    }
}

#[tokio::test]
async fn cli_cookie_refresh_diagnostics_redact_secrets_names_urls_and_prevent_duplicate_errors() {
    let forbidden = [
        "PATH_SID_SECRET_中文",
        "FRESH_JWT_CANARY_令牌",
        "HDR_SECRET_VAL",
        "Q_SECRET_VAL",
        "JSON_SECRET_VAL",
        "X-Custom-Secret-Hdr",
        "secret_query_param",
        "secret_json_field",
        "ARBITRARY_SERVER_COOKIE",
        "SRV_COOKIE_VAL",
        "ERROR_BODY_SECRET_中文_🚀",
        "my_secret_cookie_key",
        "data.secret_token_path",
        "sessions/",
        "len=",
    ];

    for extra_env in [&[][..], &[("JENKINS_DEBUG", "1")][..], &[("JENKINS_DEBUG", "true")][..]] {
        let mut server = MockJenkinsServer::start().await;
        let root = server.url().to_string();
        let section = format!(
            r#"[[jenkins]]
name = "refresh-svc"
url = "{root}"
cookie = "my_secret_cookie_key=PATH_SID_SECRET_中文"

[jenkins.cookie_refresh]
url = "{root}/sessions/${{cookie.my_secret_cookie_key}}/refresh"
method = "POST"

[jenkins.cookie_refresh.request.headers]
X-Custom-Secret-Hdr = "HDR_SECRET_VAL"

[jenkins.cookie_refresh.request.query]
secret_query_param = "Q_SECRET_VAL"

[jenkins.cookie_refresh.request.json]
secret_json_field = "JSON_SECRET_VAL"

[jenkins.cookie_refresh.cookie_updates]
my_secret_cookie_key = "body.json:data.secret_token_path""#
        );
        let (home, job_url) = setup_isolated_job(&root, "example", &section);

        let root_clone = root.clone();
        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], extra_env)
            .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
                if req.method == "POST" && req.path.starts_with("/sessions/") {
                    MockResponse::ok(r#"{"data":{"secret_token_path":"FRESH_JWT_CANARY_令牌"}}"#)
                        .with_header("Set-Cookie", "ARBITRARY_SERVER_COOKIE=SRV_COOKIE_VAL; Path=/")
                } else {
                    match (req.method.as_str(), req.path.as_str()) {
                        ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root_clone, "example")),
                        ("GET", "/job/example/config.xml") => MockResponse::ok("<project></project>"),
                        ("POST", "/job/example/build") => {
                            MockResponse::status("401 Unauthorized", "ERROR_BODY_SECRET_中文_🚀")
                        }
                        _ => MockResponse::status(
                            "500 Internal Server Error",
                            format!("unexpected: {}", req.request_line),
                        ),
                    }
                }
            })
            .await;

        let stdout = output.stdout_plain();
        let stderr = output.stderr_plain();
        assert_eq!(output.status_code, Some(1));
        let build_posts = recorded
            .iter()
            .filter(|r| r.method == "POST" && r.path == "/job/example/build")
            .count();
        assert_eq!(build_posts, 2, "expected initial POST + single post-refresh retry");
        assert_eq!(stderr.matches("Failed to trigger build").count(), 1);
        assert_eq!(stderr.matches("HTTP 401").count(), 1);
        assert!(!stderr.contains("(401)"), "duplicate 401 in stderr");
        assert_none_present("stdout", &stdout, &forbidden);
        assert_none_present("stderr", &stderr, &forbidden);
        if extra_env.is_empty() {
            assert!(!stderr.contains("[debug]"), "unexpected debug output");
        } else {
            assert!(stderr.contains("[debug] cookie_refresh:"), "expected debug output");
            assert_eq!(
                stderr.matches("attempting initial refresh").count(),
                1,
                "initial refresh debug line should not repeat"
            );
        }
    }

    // No-cookie initial refresh failure with JENKINS_DEBUG=1 must not duplicate the error.
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let section = format!(
        r#"[[jenkins]]
name = "refresh-only"
url = "{root}"

[jenkins.cookie_refresh]
url = "{root}/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
my_secret_cookie_key = "body.json:data.secret_token_path""#
    );
    let (home, job_url) = setup_isolated_job(&root, "example", &section);
    let (output, _recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[("JENKINS_DEBUG", "1")])
        .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
            if req.method == "POST" && req.path == "/auth/refresh" {
                MockResponse::ok("NOT_JSON_ERROR_BODY_SECRET_中文_🚀")
            } else {
                MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line))
            }
        })
        .await;

    let stderr = output.stderr_plain();
    assert_eq!(output.status_code, Some(1));
    assert_eq!(
        stderr.matches("Response is not valid JSON").count(),
        1,
        "no-cookie refresh error must not duplicate"
    );
    assert_none_present("stdout", &output.stdout_plain(), &forbidden);
    assert_none_present("stderr", &stderr, &forbidden);
}

#[tokio::test]
async fn cli_jenkins_debug_falsy_values_disable_debug_output() {
    for falsy in ["", "   ", "0", "false", "FALSE"] {
        let mut server = MockJenkinsServer::start().await;
        let root = server.url().to_string();
        let section = format!(
            r#"[[jenkins]]
name = "primary"
url = "{root}"
cookie = "jwt_token=stale-jwt"

[jenkins.cookie_refresh]
url = "{root}/auth/refresh"
method = "POST""#
        );
        let (home, job_url) = setup_isolated_job(&root, "example", &section);

        let (output, _recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], &[("JENKINS_DEBUG", falsy)])
            .run_with_mock(&mut server, SHORT_TIMEOUT, |_| {
                MockResponse::status("500 Internal Server Error", "stop")
            })
            .await;

        assert_eq!(output.status_code, Some(1));
        assert!(
            !output.stderr_plain().contains("[debug]"),
            "JENKINS_DEBUG={falsy:?} must not emit debug output"
        );
        assert!(!output.stdout_plain().contains("[debug]"));
    }
}

#[tokio::test]
async fn cli_invalid_location_and_network_error_redact_urls_and_credentials() {
    // 1. Invalid scheme-relative Location header containing userinfo, path, and query secrets.
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url) = setup_isolated_job(&root, "example", &basic_service_section(&root, "api-token"));
    let root_clone = root.clone();
    let (output, _recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[("JENKINS_DEBUG", "1")])
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root_clone, "example")),
                ("GET", "/job/example/config.xml") => MockResponse::ok("<project></project>"),
                ("POST", "/job/example/build") => {
                    MockResponse::created("//alice:LOC_PASS_SECRET@127.0.0.1/secret-loc-path?tok=LOC_Q_SECRET")
                }
                _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
            }
        })
        .await;

    let stderr = output.stderr_plain();
    assert_eq!(output.status_code, Some(1));
    assert!(stderr.contains("Invalid queue Location header"));
    assert_none_present(
        "stderr",
        &stderr,
        &["LOC_PASS_SECRET", "LOC_Q_SECRET", "secret-loc-path"],
    );
    assert_none_present(
        "stdout",
        &output.stdout_plain(),
        &["LOC_PASS_SECRET", "LOC_Q_SECRET", "secret-loc-path"],
    );

    // 2. Network connection refused with userinfo, path, and query in `-U` URL.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unused_port = listener.local_addr().unwrap().port();
    drop(listener);

    let home = IsolatedHome::new();
    home.write_default_config();
    let target_url = format!("http://alice:NET_PASS_SECRET@127.0.0.1:{unused_port}/job/net-secret?tok=NET_Q_SECRET");
    let output = home
        .run_cli(
            &["-U", &target_url, "-t", "tok", "-u", "alice"],
            &[("JENKINS_DEBUG", "1")],
            SHORT_TIMEOUT,
        )
        .await;

    let stderr = output.stderr_plain();
    assert_eq!(output.status_code, Some(1));
    assert!(
        stderr.contains("Connection error") || stderr.contains("Request error"),
        "expected safe network classification"
    );
    assert_none_present(
        "stderr",
        &stderr,
        &["NET_PASS_SECRET", "NET_Q_SECRET", "net-secret", "127.0.0.1"],
    );
    assert_none_present(
        "stdout",
        &output.stdout_plain(),
        &["NET_PASS_SECRET", "NET_Q_SECRET", "net-secret"],
    );
}

#[tokio::test]
async fn cli_non_tty_debug_polling_throttles_missing_result_warnings_and_avoids_raw_mode_spam() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url) = setup_isolated_job(&root, "plain", &basic_service_section(&root, "api-token"));

    let mut queue_calls = 0usize;
    let mut build_calls = 0usize;
    let mut console_calls = 0usize;
    let root_clone = root.clone();

    let (output, _recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[("JENKINS_DEBUG", "1")])
        .run_with_mock(&mut server, POLL_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/plain/api/json") => MockResponse::ok(job_metadata_json(&root_clone, "plain")),
                ("GET", "/job/plain/config.xml") => MockResponse::ok("<project></project>"),
                ("POST", "/job/plain/build") => MockResponse::created("/queue/item/99/"),
                ("GET", QUEUE_99_API_PATH) => {
                    queue_calls += 1;
                    if queue_calls == 1 {
                        MockResponse::status("500 Internal Server Error", "QUEUE_POLL_BODY_SECRET")
                    } else {
                        MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON)
                    }
                }
                ("GET", "/job/plain/11/api/json") => {
                    build_calls += 1;
                    if build_calls <= 3 {
                        // Missing `result` while `building=false` must accumulate `status_failures`
                        // so throttling suppresses repeats on attempts 2 and 3.
                        MockResponse::ok(r#"{"building":false,"number":11,"result":null}"#)
                    } else {
                        MockResponse::ok(r#"{"building":false,"number":11,"result":"SUCCESS"}"#)
                    }
                }
                ("GET", "/job/plain/11/logText/progressiveHtml?start=0") => {
                    console_calls += 1;
                    if console_calls == 1 {
                        MockResponse::status("500 Internal Server Error", "CONSOLE_POLL_BODY_SECRET")
                    } else {
                        MockResponse::console("<div>Deploy step OK</div>\n", 26)
                    }
                }
                ("GET", "/job/plain/11/logText/progressiveHtml?start=26") => MockResponse::console("", 26),
                _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
            }
        })
        .await;

    let stdout = output.stdout_plain();
    let stderr = output.stderr_plain();
    assert_eq!(output.status_code, Some(0));
    assert!(stdout.contains("Deploy step OK"));
    assert!(stdout.contains(&format!("Job URL: {root}/job/plain")));
    assert_eq!(
        stderr.matches("Build result incomplete; retrying").count(),
        1,
        "missing-result warning should throttle after first failure"
    );
    assert!(stderr.contains("Queue status unavailable; retrying:"));
    assert!(stderr.contains("Console log unavailable; retrying:"));
    assert!(
        !stderr.contains("key listener: raw enabled"),
        "non-TTY polling must not spam fake raw-mode debug lines"
    );
    assert!(
        output.stderr.len() < 4096,
        "non-TTY debug stderr grew unexpectedly large ({} bytes)",
        output.stderr.len()
    );
    assert_none_present(
        "stdout",
        &stdout,
        &["QUEUE_POLL_BODY_SECRET", "CONSOLE_POLL_BODY_SECRET"],
    );
    assert_none_present(
        "stderr",
        &stderr,
        &["QUEUE_POLL_BODY_SECRET", "CONSOLE_POLL_BODY_SECRET"],
    );
}
