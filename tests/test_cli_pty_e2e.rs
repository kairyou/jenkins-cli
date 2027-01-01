#![cfg(target_os = "linux")]

#[path = "cli/pty/cancellation.rs"]
mod cancellation;
mod common;
#[path = "cli/pty/history_and_presets.rs"]
mod history_and_presets;
#[path = "cli/pty/parameter_changes.rs"]
mod parameter_changes;
#[path = "cli/pty/presets_concurrency.rs"]
mod presets_concurrency;
#[path = "cli/pty.rs"]
mod pty;
#[path = "cli/shared.rs"]
mod shared;

use std::time::Duration;

use rustix::termios::LocalModes;

use common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};
use pty::{PtyExit, PtySession};
use shared::{basic_auth_header, parse_cookie_header, IsolatedHome};

const PTY_TEST_TIMEOUT: Duration = Duration::from_secs(12);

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

fn projects_json(jobs: &[(&str, &str, String)]) -> String {
    let items: Vec<serde_json::Value> = jobs
        .iter()
        .map(|(name, display_name, url)| {
            serde_json::json!({
                "name": name,
                "displayName": display_name,
                "url": url,
                "_class": "hudson.model.FreeStyleProject"
            })
        })
        .collect();
    serde_json::json!({ "jobs": items }).to_string()
}

#[tokio::test]
async fn pty_select_second_account_for_duplicate_url_uses_its_auth_and_persists_only_second_entry() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "account-alpha"
url = "{job_url}"
user = "alice"
token = "alice-token"
cookie = "jwt_token=alice-old"

[[jenkins]]
name = "account-beta"
url = "{job_url}"
user = "bob"
token = "bob-token"
cookie = "jwt_token=bob-old; other=keep-beta"
"#
    ));
    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "release"
"#
    ));

    let job_json = serde_json::json!({
        "name": "example",
        "displayName": "Example Job",
        "url": format!("{job_url}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string();

    let mut handler = move |req: &CapturedRequest| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/job/example/api/json") => MockResponse::ok(job_json.clone())
            .with_header("Set-Cookie", "jwt_token=bob-rotated; Path=/")
            .with_header("Set-Cookie", "JSESSIONID=bob-transient; Path=/"),
        ("GET", "/job/example/config.xml") => MockResponse::ok("<project></project>"),
        ("POST", "/job/example/build") => MockResponse::status("500 Internal Server Error", "controlled exit"),
        _ => MockResponse::status(
            "500 Internal Server Error",
            format!("unexpected request: {}", req.request_line),
        ),
    };

    let mut session = PtySession::spawn(&home, &["--preset", "release"], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "first service menu",
            &["Select Jenkins service", "account-alpha", "account-beta"],
            &mut server,
            &mut handler,
        )
        .await;

    // Move selection down to the second account (`account-beta`) and wait for redraw before Enter.
    session.send_bytes(b"\t").await;
    session
        .wait_for_prompt_ready(
            "move selection to account-beta",
            &["account-beta"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(1), "output:\n{}", exit.plain_output);
    assert!(
        exit.plain_output.contains("Failed to trigger build"),
        "output:\n{}",
        exit.plain_output
    );
    assert_eq!(
        request_pairs(&exit.recorded),
        vec![
            ("GET", "/job/example/api/json"),
            ("GET", "/job/example/config.xml"),
            ("POST", "/job/example/build"),
        ]
    );

    let expected_auth = basic_auth_header("bob", "bob-token");
    for req in &exit.recorded {
        assert_eq!(req.header("authorization"), Some(expected_auth.as_str()));
    }
    assert_eq!(
        parse_cookie_header(exit.recorded[0].header("cookie").unwrap_or_default()),
        vec![
            ("jwt_token".to_string(), "bob-old".to_string()),
            ("other".to_string(), "keep-beta".to_string()),
        ]
    );
    for req in &exit.recorded[1..] {
        assert_eq!(
            parse_cookie_header(req.header("cookie").unwrap_or_default()),
            vec![
                ("JSESSIONID".to_string(), "bob-transient".to_string()),
                ("jwt_token".to_string(), "bob-rotated".to_string()),
                ("other".to_string(), "keep-beta".to_string()),
            ]
        );
    }

    let (raw, entries) = read_jenkins_entries(&home);
    assert_eq!(entries.len(), 2, "config:\n{raw}");
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=alice-old"));
    assert_eq!(
        entries[1]["cookie"].as_str(),
        Some("jwt_token=bob-rotated; other=keep-beta"),
        "config:\n{raw}"
    );
}

#[tokio::test]
async fn pty_param_source_ctrl_c_returns_to_project_menu_and_refetches_projects_without_building() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();

    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "single-service"
url = "{root}"
user = "ci-user"
token = "ci-token"
"#
    ));

    let projects_body = projects_json(&[
        ("alpha", "Alpha Project", format!("{root}/job/alpha/")),
        ("beta", "Beta Project", format!("{root}/job/beta/")),
    ]);

    let mut handler = move |req: &CapturedRequest| {
        if req.method == "GET" && req.path.starts_with("/api/json?tree=") {
            MockResponse::ok(projects_body.clone())
        } else if req.method == "GET" && req.path == "/job/alpha/config.xml" {
            MockResponse::ok("<project></project>")
        } else {
            MockResponse::status(
                "500 Internal Server Error",
                format!("unexpected request: {}", req.request_line),
            )
        }
    };

    let mut session = PtySession::spawn(&home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "initial project menu",
            &[
                "Select a project to deploy",
                "Alpha Project (alpha)",
                "Beta Project (beta)",
            ],
            &mut server,
            &mut handler,
        )
        .await;

    // Select the default first project (`alpha`) -> enters parameter source menu.
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "parameter source menu",
            &["Select parameter source", "Re-enter parameters", "Manage presets"],
            &mut server,
            &mut handler,
        )
        .await;

    // Press single Ctrl+C in parameter source menu -> returns to project menu and re-fetches projects.
    session.send_bytes(b"\x03").await;
    session
        .wait_for_prompt_ready(
            "project menu after Ctrl+C back",
            &[
                "Select a project to deploy",
                "Alpha Project (alpha)",
                "Beta Project (beta)",
            ],
            &mut server,
            &mut handler,
        )
        .await;

    // Exit cleanly via vim Esc -> redraw -> q (avoids hitting the 500ms double-Ctrl+C force-exit window).
    session
        .quit_fuzzy_select_via_vim(
            "exit project menu",
            "Select a project to deploy",
            &mut server,
            &mut handler,
        )
        .await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert!(exit.plain_output.contains("Bye!"), "output:\n{}", exit.plain_output);
    assert_eq!(exit.recorded.len(), 3);
    assert_eq!(exit.recorded[0].method, "GET");
    assert!(exit.recorded[0].path.starts_with("/api/json?tree="));
    assert_eq!(
        (exit.recorded[1].method.as_str(), exit.recorded[1].path.as_str()),
        ("GET", "/job/alpha/config.xml")
    );
    assert_eq!(exit.recorded[2].method, "GET");
    assert!(exit.recorded[2].path.starts_with("/api/json?tree="));
    assert!(
        exit.recorded.iter().all(|req| req.method != "POST"),
        "must never trigger a build"
    );
}

fn write_two_services_config(home: &IsolatedHome, root: &str) {
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "svc-alpha"
url = "{root}/alpha"
user = "user-a"
token = "token-a"

[[jenkins]]
name = "svc-beta"
url = "{root}/beta"
user = "user-b"
token = "token-b"
"#
    ));
}

pub(crate) fn assert_terminal_restored(exit: &PtyExit) {
    // Cursor visibility must be restored after menu/prompt exit (`\x1b[?25h` after last `\x1b[?25l`).
    let last_hide = exit
        .raw_output
        .rfind("\x1b[?25l")
        .expect("expected prompt to emit cursor-hide sequence \\x1b[?25l");
    let last_show = exit
        .raw_output
        .rfind("\x1b[?25h")
        .expect("expected cursor-show sequence \\x1b[?25h in PTY output");
    assert!(
        last_show > last_hide,
        "cursor-show sequence must appear after last cursor-hide sequence"
    );

    // Terminal canonical / signal / echo modes must be restored on exit.
    assert!(
        exit.local_modes.contains(LocalModes::ICANON),
        "expected ICANON restored, got {:?}",
        exit.local_modes
    );
    assert!(
        exit.local_modes.contains(LocalModes::ISIG),
        "expected ISIG restored, got {:?}",
        exit.local_modes
    );
    assert!(
        exit.local_modes.contains(LocalModes::ECHO),
        "expected ECHO restored, got {:?}",
        exit.local_modes
    );
}

fn assert_clean_exit_and_terminal_restored(exit: &PtyExit) {
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert!(exit.plain_output.contains("Bye!"), "output:\n{}", exit.plain_output);
    assert_terminal_restored(exit);
}

#[tokio::test]
async fn pty_project_menu_returns_to_service_menu_and_allows_reselecting_service_without_post() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();

    write_two_services_config(&home, &root);

    let alpha_projects = projects_json(&[("job-a", "Job Alpha", format!("{root}/alpha/job/job-a/"))]);
    let beta_projects = projects_json(&[("job-b", "Job Beta", format!("{root}/beta/job/job-b/"))]);

    let mut handler = move |req: &CapturedRequest| {
        if req.method == "GET" && req.path.starts_with("/alpha/api/json?tree=") {
            MockResponse::ok(alpha_projects.clone())
        } else if req.method == "GET" && req.path.starts_with("/beta/api/json?tree=") {
            MockResponse::ok(beta_projects.clone())
        } else {
            MockResponse::status(
                "500 Internal Server Error",
                format!("unexpected request: {}", req.request_line),
            )
        }
    };

    let mut session = PtySession::spawn(&home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "initial service menu",
            &["Select Jenkins service", "svc-alpha", "svc-beta"],
            &mut server,
            &mut handler,
        )
        .await;

    // Select first service (`svc-alpha`).
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "svc-alpha project menu",
            &["Select a project to deploy", "Job Alpha (job-a)"],
            &mut server,
            &mut handler,
        )
        .await;

    // Single Ctrl+C in project menu returns to the service selection menu.
    session.send_bytes(b"\x03").await;
    session
        .wait_for_prompt_ready(
            "service menu after backing out from project menu",
            &["Select Jenkins service", "svc-alpha", "svc-beta"],
            &mut server,
            &mut handler,
        )
        .await;

    // Re-select the second service (`svc-beta`) and verify its project list loads.
    session.send_bytes(b"\t").await;
    session
        .wait_for_prompt_ready("move selection to svc-beta", &["svc-beta"], &mut server, &mut handler)
        .await;
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "svc-beta project menu",
            &["Select a project to deploy", "Job Beta (job-b)"],
            &mut server,
            &mut handler,
        )
        .await;

    // Back out to service menu then quit cleanly using vim Esc -> redraw -> q.
    session
        .quit_fuzzy_select_via_vim(
            "back from svc-beta project menu",
            "Select a project to deploy",
            &mut server,
            &mut handler,
        )
        .await;
    session
        .wait_for_prompt_ready(
            "service menu before final quit",
            &["Select Jenkins service", "svc-alpha", "svc-beta"],
            &mut server,
            &mut handler,
        )
        .await;
    session
        .quit_fuzzy_select_via_vim("quit service menu", "Select Jenkins service", &mut server, &mut handler)
        .await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert!(exit.plain_output.contains("Bye!"), "output:\n{}", exit.plain_output);
    assert_eq!(exit.recorded.len(), 2);
    assert_eq!(exit.recorded[0].method, "GET");
    assert!(exit.recorded[0].path.starts_with("/alpha/api/json?tree="));
    assert_eq!(
        exit.recorded[0].header("authorization"),
        Some(basic_auth_header("user-a", "token-a").as_str())
    );
    assert_eq!(exit.recorded[1].method, "GET");
    assert!(exit.recorded[1].path.starts_with("/beta/api/json?tree="));
    assert_eq!(
        exit.recorded[1].header("authorization"),
        Some(basic_auth_header("user-b", "token-b").as_str())
    );
    assert!(exit.recorded.iter().all(|req| req.method != "POST"));
}

#[tokio::test]
async fn pty_first_service_menu_esc_vim_quit_exits_cleanly_and_restores_terminal() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();

    write_two_services_config(&home, &root);

    let mut handler = |req: &CapturedRequest| {
        MockResponse::status(
            "500 Internal Server Error",
            format!("unexpected request: {}", req.request_line),
        )
    };

    let mut session = PtySession::spawn(&home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "initial service menu",
            &["Select Jenkins service", "svc-alpha", "svc-beta"],
            &mut server,
            &mut handler,
        )
        .await;

    // Enter vim mode with Esc, wait for redraw, then quit with q.
    session
        .quit_fuzzy_select_via_vim(
            "quit initial service menu",
            "Select Jenkins service",
            &mut server,
            &mut handler,
        )
        .await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert!(
        exit.recorded.is_empty(),
        "expected zero HTTP requests when quitting first service menu"
    );
    assert_clean_exit_and_terminal_restored(&exit);
}

#[tokio::test]
async fn pty_first_service_menu_ctrl_c_exits_cleanly_and_restores_terminal() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();

    write_two_services_config(&home, &root);

    let mut handler = |req: &CapturedRequest| {
        MockResponse::status(
            "500 Internal Server Error",
            format!("unexpected request: {}", req.request_line),
        )
    };

    let mut session = PtySession::spawn(&home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "initial service menu",
            &["Select Jenkins service", "svc-alpha", "svc-beta"],
            &mut server,
            &mut handler,
        )
        .await;

    // Send a single real Ctrl+C byte (`\x03`) on the first service selection menu.
    session.send_bytes(b"\x03").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert!(
        exit.recorded.is_empty(),
        "expected zero HTTP requests when pressing Ctrl+C on first service menu"
    );
    assert_clean_exit_and_terminal_restored(&exit);
}
