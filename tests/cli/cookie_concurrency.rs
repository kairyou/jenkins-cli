use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::time::Duration;

use tokio::time::Instant;

use super::{parse_cookie_header, CliOutput, IsolatedHome, RunningCli};
use crate::common::mock_jenkins::{IncomingRequest, MockJenkinsServer, MockResponse};

const CONCURRENCY_TIMEOUT: Duration = Duration::from_secs(15);
const PERSIST_WARNING: &str =
    "Warning: failed to persist updated cookie to config file; keeping it in memory for this run.";
const SINGLE_ENV_CONFIG_XML: &str = r#"<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
    <hudson.model.StringParameterDefinition><name>ENV</name><defaultValue>dev</defaultValue></hudson.model.StringParameterDefinition>
</parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>"#;

fn job_metadata_json(service_url: &str, job_name: &str) -> String {
    serde_json::json!({
        "name": job_name,
        "displayName": format!("Job {job_name}"),
        "url": format!("{service_url}/job/{job_name}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string()
}

fn write_release_presets(home: &IsolatedHome, entries: &[(&str, &str, &str, &str)]) {
    let mut out = String::from("version = 2\n");
    for (service_url, job_url, job_name, env_val) in entries {
        out.push_str(&format!(
            r#"
[[jobs]]
service_url = "{service_url}"
job_url = "{job_url}"
job_name = "{job_name}"

[[jobs.presets]]
name = "release"

[jobs.presets.params]
ENV = "{env_val}"
"#
        ));
    }
    home.write_presets(&out);
}

fn read_jenkins_entries(home: &IsolatedHome) -> (String, Vec<toml::Value>) {
    let raw = fs::read_to_string(home.config_path()).expect("read .jenkins.toml");
    let parsed: toml::Value = toml::from_str(&raw).expect("valid .jenkins.toml");
    let entries = parsed["jenkins"].as_array().expect("jenkins array").clone();
    (raw, entries)
}

fn assert_controlled_trigger_exit(out: &CliOutput) {
    assert_eq!(out.status_code, Some(1), "stderr:\n{}", out.stderr_plain());
    assert!(
        out.stderr_plain().contains("Failed to trigger build"),
        "expected controlled trigger exit, stderr:\n{}",
        out.stderr_plain()
    );
}

fn assert_private_config_lock(home: &IsolatedHome) {
    let mode = fs::metadata(home.path().join(".jenkins.toml.lock"))
        .expect("lock exists")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "lock file should be 0600, got {:o}", mode);
}

async fn hold_request(
    server: &mut MockJenkinsServer,
    target_method: &str,
    target_path: &str,
    deadline: Instant,
    mut on_other: impl FnMut(&IncomingRequest) -> Option<MockResponse>,
) -> IncomingRequest {
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("timed out waiting for {target_method} {target_path}"));
        let req = server
            .try_next_request(remaining)
            .await
            .unwrap_or_else(|| panic!("mock closed before {target_method} {target_path}"));
        if req.method == target_method && req.path == target_path {
            return req;
        }
        if let Some(resp) = on_other(&req) {
            req.respond(resp);
        } else {
            panic!(
                "unexpected request before {target_method} {target_path}: {} {}",
                req.method, req.path
            );
        }
    }
}

async fn drive_two_clis(
    server: &mut MockJenkinsServer,
    cli1: RunningCli,
    cli2: RunningCli,
    mut handler: impl FnMut(&IncomingRequest) -> MockResponse,
) -> (CliOutput, CliOutput) {
    let wait_both = async {
        tokio::join!(
            cli1.wait_within(CONCURRENCY_TIMEOUT),
            cli2.wait_within(CONCURRENCY_TIMEOUT)
        )
    };
    tokio::pin!(wait_both);

    loop {
        tokio::select! {
            biased;
            maybe_req = server.try_next_request(Duration::from_millis(200)) => {
                if let Some(req) = maybe_req {
                    let resp = handler(&req);
                    req.respond(resp);
                }
            }
            outputs = &mut wait_both => break outputs,
        }
    }
}

#[tokio::test]
async fn cli_concurrent_cookie_refresh_across_services_preserves_both_updates_and_inline_comments() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let svc_a = format!("{root}/a");
    let svc_b = format!("{root}/b");
    let job_a = format!("{svc_a}/job/alpha");
    let job_b = format!("{svc_b}/job/beta");

    let home = IsolatedHome::new();
    home.write_config(&format!(
        r#"# keep top comment
[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "keep-me"
url = "{root}/keep"
user = "keep"
cookie = "jwt_token=keep-unrelated"

[[jenkins]]
# service A comment
name = "svc-a"
url = "{svc_a}"
user = "alice"
cookie = "jwt_token=old-a; keep_a=orig" # keep-inline-a

[jenkins.cookie_refresh]
url = "{svc_a}/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"

[[jenkins]]
# service B comment
name = "svc-b"
url = "{svc_b}"
user = "bob"
cookie = "jwt_token=old-b; keep_b=orig" # keep-inline-b

[jenkins.cookie_refresh]
url = "{svc_b}/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"
"#
    ));
    write_release_presets(
        &home,
        &[(&svc_a, &job_a, "alpha", "prod-a"), (&svc_b, &job_b, "beta", "prod-b")],
    );

    let deadline = Instant::now() + CONCURRENCY_TIMEOUT;
    let cli1 = home.spawn_cli(&["-U", &job_a, "--preset", "release"], &[]);
    let held_a = hold_request(&mut server, "POST", "/a/auth/refresh", deadline, |_| None).await;
    let cli2 = home.spawn_cli(&["-U", &job_b, "--preset", "release"], &[]);
    let held_b = hold_request(&mut server, "POST", "/b/auth/refresh", deadline, |_| None).await;

    held_a.respond(MockResponse::ok(r#"{"token":"fresh-a"}"#));
    held_b.respond(MockResponse::ok(r#"{"token":"fresh-b"}"#));

    let mut alpha_cookie = None;
    let mut beta_cookie = None;
    let (out1, out2) = drive_two_clis(&mut server, cli1, cli2, |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/a/job/alpha/api/json") => MockResponse::ok(job_metadata_json(&svc_a, "alpha")),
            ("GET", "/b/job/beta/api/json") => MockResponse::ok(job_metadata_json(&svc_b, "beta")),
            ("GET", "/a/job/alpha/config.xml") | ("GET", "/b/job/beta/config.xml") => {
                MockResponse::ok(SINGLE_ENV_CONFIG_XML)
            }
            ("POST", "/a/job/alpha/buildWithParameters") => {
                alpha_cookie = req.header("cookie").map(str::to_string);
                MockResponse::status("500 Internal Server Error", "stop after trigger")
            }
            ("POST", "/b/job/beta/buildWithParameters") => {
                beta_cookie = req.header("cookie").map(str::to_string);
                MockResponse::status("500 Internal Server Error", "stop after trigger")
            }
            (m, p) => panic!("unexpected concurrent service request: {m} {p}"),
        }
    })
    .await;

    assert_controlled_trigger_exit(&out1);
    assert_controlled_trigger_exit(&out2);
    assert!(!out1.stderr_plain().contains(PERSIST_WARNING));
    assert!(!out2.stderr_plain().contains(PERSIST_WARNING));
    assert_eq!(
        parse_cookie_header(alpha_cookie.as_deref().expect("alpha POST")),
        vec![
            ("jwt_token".to_string(), "fresh-a".to_string()),
            ("keep_a".to_string(), "orig".to_string()),
        ]
    );
    assert_eq!(
        parse_cookie_header(beta_cookie.as_deref().expect("beta POST")),
        vec![
            ("jwt_token".to_string(), "fresh-b".to_string()),
            ("keep_b".to_string(), "orig".to_string()),
        ]
    );

    let (raw, entries) = read_jenkins_entries(&home);
    assert!(raw.contains("# keep top comment"));
    assert!(raw.contains("# service A comment"));
    assert!(raw.contains("# service B comment"));
    assert!(
        raw.contains(r#"cookie = "jwt_token=fresh-a; keep_a=orig" # keep-inline-a"#),
        "inline comment lost for svc-a:\n{raw}"
    );
    assert!(
        raw.contains(r#"cookie = "jwt_token=fresh-b; keep_b=orig" # keep-inline-b"#),
        "inline comment lost for svc-b:\n{raw}"
    );
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=keep-unrelated"));
    assert_eq!(entries[1]["cookie"].as_str(), Some("jwt_token=fresh-a; keep_a=orig"));
    assert_eq!(entries[2]["cookie"].as_str(), Some("jwt_token=fresh-b; keep_b=orig"));
    assert_private_config_lock(&home);
}

#[tokio::test]
async fn cli_concurrent_cookie_updates_across_keys_on_same_service_merge_cleanly() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let svc = format!("{root}/same");
    let job_a = format!("{svc}/job/alpha");
    let job_b = format!("{svc}/job/beta");

    let home = IsolatedHome::new();
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "shared-svc"
url = "{svc}"
user = "alice"
cookie = "key_a=old-a; key_b=old-b; keep=orig" # keep-inline-shared
"#
    ));
    write_release_presets(
        &home,
        &[(&svc, &job_a, "alpha", "prod"), (&svc, &job_b, "beta", "prod")],
    );

    let deadline = Instant::now() + CONCURRENCY_TIMEOUT;
    let cli1 = home.spawn_cli(&["-U", &job_a, "--preset", "release"], &[]);
    let held_a = hold_request(&mut server, "GET", "/same/job/alpha/config.xml", deadline, |req| {
        (req.method == "GET" && req.path == "/same/job/alpha/api/json")
            .then(|| MockResponse::ok(job_metadata_json(&svc, "alpha")))
    })
    .await;
    let cli2 = home.spawn_cli(&["-U", &job_b, "--preset", "release"], &[]);
    let held_b = hold_request(&mut server, "GET", "/same/job/beta/config.xml", deadline, |req| {
        (req.method == "GET" && req.path == "/same/job/beta/api/json")
            .then(|| MockResponse::ok(job_metadata_json(&svc, "beta")))
    })
    .await;

    held_a.respond(MockResponse::ok(SINGLE_ENV_CONFIG_XML).with_header("Set-Cookie", "key_a=new-a; Path=/same"));
    held_b.respond(MockResponse::ok(SINGLE_ENV_CONFIG_XML).with_header("Set-Cookie", "key_b=new-b; Path=/same"));

    let mut alpha_posted = false;
    let mut beta_posted = false;
    let (out1, out2) = drive_two_clis(&mut server, cli1, cli2, |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/same/job/alpha/buildWithParameters") => {
                alpha_posted = true;
                MockResponse::status("500 Internal Server Error", "stop after trigger")
            }
            ("POST", "/same/job/beta/buildWithParameters") => {
                beta_posted = true;
                MockResponse::status("500 Internal Server Error", "stop after trigger")
            }
            (m, p) => panic!("unexpected same-service concurrent request: {m} {p}"),
        }
    })
    .await;

    assert!(alpha_posted && beta_posted, "both CLIs must reach buildWithParameters");
    assert_controlled_trigger_exit(&out1);
    assert_controlled_trigger_exit(&out2);
    assert!(!out1.stderr_plain().contains(PERSIST_WARNING));
    assert!(!out2.stderr_plain().contains(PERSIST_WARNING));
    let (raw, entries) = read_jenkins_entries(&home);
    assert!(
        raw.contains(r#"cookie = "keep=orig; key_a=new-a; key_b=new-b" # keep-inline-shared"#),
        "inline comment or merged keys lost:\n{raw}"
    );
    assert_eq!(
        entries[0]["cookie"].as_str(),
        Some("keep=orig; key_a=new-a; key_b=new-b")
    );
}

#[tokio::test]
async fn cli_cookie_lock_timeout_falls_back_to_memory_without_leaking_or_modifying_disk() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let home = IsolatedHome::new();
    let secret = "TIMEOUT_FRESH_COOKIE_CANARY";

    let original_config = format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
cookie = "jwt_token=old-jwt"

[jenkins.cookie_refresh]
url = "{root}/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"
"#
    );
    home.write_config(&original_config);
    write_release_presets(&home, &[(&root, &job_url, "example", "prod")]);

    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(home.path().join(".jenkins.toml.lock"))
        .expect("open lock file");
    lock_file.try_lock().expect("acquire exclusive config lock");

    let job_json = job_metadata_json(&root, "example");
    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, CONCURRENCY_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/auth/refresh") => MockResponse::ok(format!(r#"{{"token":"{secret}"}}"#)),
                ("GET", "/job/example/api/json") => MockResponse::ok(job_json.clone()),
                ("GET", "/job/example/config.xml") => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
                ("POST", "/job/example/buildWithParameters") => {
                    MockResponse::status("500 Internal Server Error", "stop after trigger")
                }
                _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
            }
        })
        .await;
    drop(lock_file);

    assert_controlled_trigger_exit(&output);
    assert!(
        output.stderr_plain().contains(PERSIST_WARNING),
        "expected sanitized warning, stderr:\n{}",
        output.stderr_plain()
    );
    assert!(!output.stderr_plain().contains(secret));
    assert!(!output.stdout_plain().contains(secret));

    let trigger = recorded
        .iter()
        .find(|r| r.method == "POST" && r.path == "/job/example/buildWithParameters")
        .expect("expected buildWithParameters POST");
    assert_eq!(
        parse_cookie_header(trigger.header("cookie").unwrap_or("")),
        vec![("jwt_token".to_string(), secret.to_string())]
    );
    assert_eq!(fs::read_to_string(home.config_path()).unwrap(), original_config);
}

#[tokio::test]
async fn cli_cookie_mid_run_narrowing_protects_revoked_keys_on_disk() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let home = IsolatedHome::new();
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
cookie = "jwt_token=old-jwt; sid=old-sid; keep=orig"
"#
    ));
    write_release_presets(&home, &[(&root, &job_url, "example", "prod")]);

    let deadline = Instant::now() + CONCURRENCY_TIMEOUT;
    let cli = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
    let held_xml = hold_request(&mut server, "GET", "/job/example/config.xml", deadline, |req| {
        (req.method == "GET" && req.path == "/job/example/api/json")
            .then(|| MockResponse::ok(job_metadata_json(&root, "example")))
    })
    .await;

    // While CLI is in flight, user revokes `sid` from `.jenkins.toml`.
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
cookie = "jwt_token=old-jwt; keep=orig" # keep-after-narrow
"#
    ));
    held_xml.respond(
        MockResponse::ok(SINGLE_ENV_CONFIG_XML)
            .with_header("Set-Cookie", "jwt_token=fresh-jwt; Path=/")
            .with_header("Set-Cookie", "sid=revoked-sid; Path=/"),
    );

    let post_req = hold_request(
        &mut server,
        "POST",
        "/job/example/buildWithParameters",
        deadline,
        |_| None,
    )
    .await;
    let sent_cookie = parse_cookie_header(post_req.header("cookie").unwrap_or(""));
    post_req.respond(MockResponse::status("500 Internal Server Error", "stop after trigger"));

    let out = cli.wait_within(CONCURRENCY_TIMEOUT).await;
    assert_controlled_trigger_exit(&out);
    assert!(!out.stderr_plain().contains(PERSIST_WARNING));
    assert_eq!(
        sent_cookie,
        vec![
            ("jwt_token".to_string(), "fresh-jwt".to_string()),
            ("keep".to_string(), "orig".to_string()),
            ("sid".to_string(), "revoked-sid".to_string()),
        ]
    );
    let (raw, entries) = read_jenkins_entries(&home);
    assert!(raw.contains(r#"cookie = "jwt_token=fresh-jwt; keep=orig" # keep-after-narrow"#));
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=fresh-jwt; keep=orig"));
}

#[tokio::test]
async fn cli_cookie_mid_run_corrupt_config_preserves_disk_and_keeps_cookie_in_memory() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let home = IsolatedHome::new();
    let secret = "CORRUPT_MIDRUN_COOKIE_CANARY";
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
cookie = "jwt_token=old-jwt"
"#
    ));
    write_release_presets(&home, &[(&root, &job_url, "example", "prod")]);

    let deadline = Instant::now() + CONCURRENCY_TIMEOUT;
    let cli = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
    let held_xml = hold_request(&mut server, "GET", "/job/example/config.xml", deadline, |req| {
        (req.method == "GET" && req.path == "/job/example/api/json")
            .then(|| MockResponse::ok(job_metadata_json(&root, "example")))
    })
    .await;

    let broken_config = format!(
        r#"[config]
timeout = "not-a-number"

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
cookie = "jwt_token=old-jwt"
"#
    );
    home.write_config(&broken_config);
    held_xml.respond(
        MockResponse::ok(SINGLE_ENV_CONFIG_XML).with_header("Set-Cookie", format!("jwt_token={secret}; Path=/")),
    );

    let post_req = hold_request(
        &mut server,
        "POST",
        "/job/example/buildWithParameters",
        deadline,
        |_| None,
    )
    .await;
    let sent_cookie = parse_cookie_header(post_req.header("cookie").unwrap_or(""));
    post_req.respond(MockResponse::status("500 Internal Server Error", "stop after trigger"));

    let out = cli.wait_within(CONCURRENCY_TIMEOUT).await;
    assert_controlled_trigger_exit(&out);
    assert!(out.stderr_plain().contains(PERSIST_WARNING));
    assert!(!out.stderr_plain().contains(secret));
    assert!(!out.stdout_plain().contains(secret));
    assert_eq!(sent_cookie, vec![("jwt_token".to_string(), secret.to_string())]);
    assert_eq!(fs::read_to_string(home.config_path()).unwrap(), broken_config);
}

#[tokio::test]
async fn cli_cookie_first_time_cookie_updates_writes_cookie_and_private_lock() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let home = IsolatedHome::new();
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"

[jenkins.cookie_refresh]
url = "{root}/auth/refresh"
method = "POST"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"
"#
    ));
    write_release_presets(&home, &[(&root, &job_url, "example", "prod")]);

    let job_json = job_metadata_json(&root, "example");
    let (out, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, CONCURRENCY_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/auth/refresh") => MockResponse::ok(r#"{"token":"first-time-jwt"}"#),
                ("GET", "/job/example/api/json") => MockResponse::ok(job_json.clone()),
                ("GET", "/job/example/config.xml") => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
                ("POST", "/job/example/buildWithParameters") => {
                    MockResponse::status("500 Internal Server Error", "stop after trigger")
                }
                _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
            }
        })
        .await;

    assert_controlled_trigger_exit(&out);
    assert!(!out.stderr_plain().contains(PERSIST_WARNING));
    let trigger = recorded
        .iter()
        .find(|r| r.method == "POST" && r.path == "/job/example/buildWithParameters")
        .expect("expected buildWithParameters POST");
    assert_eq!(
        parse_cookie_header(trigger.header("cookie").unwrap_or("")),
        vec![("jwt_token".to_string(), "first-time-jwt".to_string())]
    );
    let (_raw, entries) = read_jenkins_entries(&home);
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=first-time-jwt"));
    assert_private_config_lock(&home);
}

#[tokio::test]
async fn cli_no_write_and_temp_cli_cookie_runs_do_not_create_config_lock() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let home = IsolatedHome::new();
    let original_config = format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "token-only"
url = "{root}"
user = "alice"
token = "api-token"
"#
    );
    home.write_config(&original_config);
    write_release_presets(&home, &[(&root, &job_url, "example", "prod")]);

    let job_json = job_metadata_json(&root, "example");
    let (out, recorded) = home
        .spawn_cli(&["-U", &job_url, "-c", "temp_key=cli_val", "--preset", "release"], &[])
        .run_with_mock(&mut server, CONCURRENCY_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/example/api/json") => {
                    MockResponse::ok(job_json.clone()).with_header("Set-Cookie", "temp_key=rotated; Path=/")
                }
                ("GET", "/job/example/config.xml") => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
                ("POST", "/job/example/buildWithParameters") => {
                    MockResponse::status("500 Internal Server Error", "stop after trigger")
                }
                _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
            }
        })
        .await;

    assert_controlled_trigger_exit(&out);
    assert!(!out.stderr_plain().contains(PERSIST_WARNING));
    let trigger = recorded
        .iter()
        .find(|r| r.method == "POST" && r.path == "/job/example/buildWithParameters")
        .expect("expected buildWithParameters POST");
    assert_eq!(
        parse_cookie_header(trigger.header("cookie").unwrap_or("")),
        vec![("temp_key".to_string(), "rotated".to_string())]
    );
    assert_eq!(fs::read_to_string(home.config_path()).unwrap(), original_config);
    assert!(
        !home.path().join(".jenkins.toml.lock").exists(),
        "no-write run must not create .jenkins.toml.lock"
    );
}
