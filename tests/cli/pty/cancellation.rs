use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::assert_terminal_restored;
use crate::common::fixtures::{
    BUILD_11_ABORTED_JSON, BUILD_11_API_PATH, BUILD_11_RUNNING_JSON, BUILD_11_STOP_PATH, BUILD_11_SUCCESS_JSON,
    QUEUE_99_API_PATH, QUEUE_99_BLOCKED_BY_10_JSON, QUEUE_99_BLOCKED_JSON, QUEUE_99_CANCELLED_JSON,
    QUEUE_99_CANCEL_PATH, QUEUE_99_EXECUTABLE_11_JSON,
};
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};
use crate::pty::{MockReply, PtyExit, PtySession};
use crate::request_pairs;
use crate::shared::{parse_cookie_header, IsolatedHome};

const CANCEL_PTY_TIMEOUT: Duration = Duration::from_secs(20);
const FORCE_EXIT_UPPER_BOUND: Duration = Duration::from_secs(3);
const CANCEL_PROMPT_MARKER: &str = "There is a build in progress. Do you want to cancel it? [y/N]";
const BUILD_11_IDENTITY_PATH: &str = "/job/example/11/api/json?tree=number,url";
const BUILD_11_LOG_START_0: &str = "/job/example/11/logText/progressiveHtml?start=0";
const BUILD_11_LOG_START_31: &str = "/job/example/11/logText/progressiveHtml?start=31";
const BUILD_11_LOG_START_34: &str = "/job/example/11/logText/progressiveHtml?start=34";
const BUILD_11_LOG_START_69: &str = "/job/example/11/logText/progressiveHtml?start=69";
const CHILD_A_23_IDENTITY_PATH: &str = "/job/child-a/23/api/json?tree=number,url";
const CHILD_A_23_API_PATH: &str = "/job/child-a/23/api/json";
const CHILD_A_23_STOP_PATH: &str = "/job/child-a/23/stop";
const CHILD_A_23_LOG_START_0: &str = "/job/child-a/23/logText/progressiveHtml?start=0";
const CHILD_A_23_LOG_START_39: &str = "/job/child-a/23/logText/progressiveHtml?start=39";

const SETUP_PREFIX: &[(&str, &str)] = &[
    ("GET", "/job/example/api/json"),
    ("GET", "/job/example/config.xml"),
    ("POST", "/job/example/build"),
];

fn setup_example_job_home(root: &str) -> (IsolatedHome, String, String) {
    setup_example_job_home_with_downstream(root, false)
}

fn setup_example_job_home_with_downstream(root: &str, follow_downstream: bool) -> (IsolatedHome, String, String) {
    let home = IsolatedHome::new();
    let job_url = format!("{root}/job/example");
    let downstream_line = if follow_downstream {
        "follow_downstream = true\n"
    } else {
        ""
    };
    home.write_config(&format!(
        "[config]\nlocale = \"en-US\"\ncheck_update = false\n{downstream_line}"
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
    (home, job_url, job_json)
}

fn spawn_example_release(home: &IsolatedHome, job_url: &str) -> PtySession {
    PtySession::spawn(home, &["-U", job_url, "--preset", "release"], &[], CANCEL_PTY_TIMEOUT)
}

fn mock_job_setup(req: &CapturedRequest, job_json: &str, queue_location: &str) -> Option<MockResponse> {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/job/example/api/json") => Some(MockResponse::ok(job_json.to_string())),
        ("GET", "/job/example/config.xml") => Some(MockResponse::ok("<project></project>")),
        ("POST", "/job/example/build") => Some(MockResponse::created(queue_location)),
        _ => None,
    }
}

fn unexpected_request_response(req: &CapturedRequest) -> MockResponse {
    MockResponse::status(
        "500 Internal Server Error",
        format!("unexpected request: {}", req.request_line),
    )
}

fn count_requests(recorded: &[CapturedRequest], method: &str, path: &str) -> usize {
    recorded
        .iter()
        .filter(|req| req.method == method && req.path == path)
        .count()
}

fn mutating_requests(recorded: &[CapturedRequest]) -> Vec<(&str, &str)> {
    recorded
        .iter()
        .filter(|req| !matches!(req.method.as_str(), "GET" | "HEAD"))
        .map(|req| (req.method.as_str(), req.path.as_str()))
        .collect()
}

fn assert_setup_and_allowed_polling_by<F>(before: &[CapturedRequest], mut is_allowed: F)
where
    F: FnMut(&str, &str) -> bool,
{
    let pairs = request_pairs(before);
    assert!(
        pairs.len() > SETUP_PREFIX.len(),
        "expected setup prefix plus at least one poll before boundary: {pairs:?}"
    );
    assert_eq!(
        &pairs[..SETUP_PREFIX.len()],
        SETUP_PREFIX,
        "unexpected setup prefix before boundary: {pairs:?}"
    );
    let poll_pairs = &pairs[SETUP_PREFIX.len()..];
    assert!(
        poll_pairs.iter().all(|(method, path)| is_allowed(method, path)),
        "unexpected request before confirmation boundary: {poll_pairs:?}"
    );
}

fn assert_setup_and_allowed_polling(before: &[CapturedRequest], allowed_poll_gets: &[(&str, &str)]) {
    assert_setup_and_allowed_polling_by(before, |method, path| allowed_poll_gets.contains(&(method, path)));
}

fn is_downstream_lookup_path(path: &str, job: &str) -> bool {
    path.starts_with(&format!("/job/{job}/api/json?tree=builds"))
}

fn assert_clean_cancelled_exit(exit: &PtyExit) {
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert!(
        exit.plain_output.contains("Cancelling the build..."),
        "output:\n{}",
        exit.plain_output
    );
    assert!(
        exit.plain_output.contains("Build cancelled"),
        "output:\n{}",
        exit.plain_output
    );
    assert!(exit.plain_output.contains("Bye!"), "output:\n{}", exit.plain_output);
    assert_terminal_restored(exit);
}

fn assert_reported_build_ids(plain_output: &str, expected: &[u32]) {
    let mut reported = Vec::new();
    for segment in plain_output.split(['\n', '\r']) {
        let mut rest = segment;
        while let Some((_, after)) = rest.split_once("Current build ID:") {
            let token = after.trim();
            let id = token.parse::<u32>().unwrap_or_else(|err| {
                panic!(
                    "expected exact numeric build ID after 'Current build ID:', got {token:?} ({err})\noutput:\n{plain_output}"
                )
            });
            reported.push(id);
            rest = after;
        }
    }
    assert_eq!(
        reported, expected,
        "unexpected reported build IDs (expected {expected:?}, got {reported:?})\noutput:\n{plain_output}"
    );
}

async fn wait_for_queue_polling<M, R>(session: &mut PtySession, server: &mut MockJenkinsServer, handler: &mut M)
where
    M: FnMut(&CapturedRequest) -> R,
    R: Into<MockReply>,
{
    session
        .wait_until("queue polling active", server, handler, |s| {
            s.new_plain_output().contains("Task is in queue")
                && count_requests(s.recorded_requests(), "GET", QUEUE_99_API_PATH) >= 1
                && s.is_raw_key_mode()
        })
        .await;
}

/// Send Ctrl+C, wait until the cancel confirmation prompt is newly rendered and ready for input,
/// and return the recorded-request boundary immediately before the user answers `y`/`n`.
async fn trigger_ctrl_c_and_wait_confirm<M, R>(
    session: &mut PtySession,
    step_label: &str,
    server: &mut MockJenkinsServer,
    handler: &mut M,
) -> usize
where
    M: FnMut(&CapturedRequest) -> R,
    R: Into<MockReply>,
{
    session.send_bytes(b"\x03").await;
    session
        .wait_for_prompt_ready(step_label, &[CANCEL_PROMPT_MARKER], server, handler)
        .await;
    session.recorded_requests().len()
}

fn assert_completed_example_history(home: &IsolatedHome) {
    let history_raw =
        std::fs::read_to_string(home.data_dir().join("history.toml")).expect("history.toml should be written");
    let history_toml: toml::Value = toml::from_str(&history_raw).expect("valid history.toml");
    let entries = history_toml["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1, "history.toml:\n{history_raw}");
    assert_eq!(entries[0]["name"].as_str(), Some("example"));
    assert!(entries[0]["created_at"].as_integer().unwrap_or(0) > 0);
    assert!(
        entries[0]["completed_at"].as_integer().unwrap_or(0) > 0,
        "completed_at should be stamped after resumed build succeeds:\n{history_raw}"
    );
}

async fn run_queue_ctrl_c_decline_and_complete(decline_input: &[u8]) {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, job_json) = setup_example_job_home(&root);

    let declined = Arc::new(AtomicBool::new(false));
    let declined_for_mock = Arc::clone(&declined);
    let mut build_polls = 0usize;
    let mut handler = move |req: &CapturedRequest| {
        if let Some(resp) = mock_job_setup(req, &job_json, "/queue/item/99/") {
            return resp;
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", QUEUE_99_API_PATH) => {
                if declined_for_mock.load(Ordering::SeqCst) {
                    MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON)
                } else {
                    MockResponse::ok(QUEUE_99_BLOCKED_BY_10_JSON)
                }
            }
            ("GET", BUILD_11_API_PATH) => {
                build_polls += 1;
                if build_polls == 1 {
                    MockResponse::ok(BUILD_11_RUNNING_JSON)
                } else {
                    MockResponse::ok(BUILD_11_SUCCESS_JSON)
                }
            }
            ("GET", BUILD_11_LOG_START_0) => MockResponse::console("<div>Queue resumed step 1</div>\n", 31),
            ("GET", BUILD_11_LOG_START_31) => MockResponse::console("<div>Build finished ok</div>\n", 59),
            _ => unexpected_request_response(req),
        }
    };

    let mut session = spawn_example_release(&home, &job_url);
    wait_for_queue_polling(&mut session, &mut server, &mut handler).await;
    let decline_boundary =
        trigger_ctrl_c_and_wait_confirm(&mut session, "queue cancel confirm prompt", &mut server, &mut handler).await;

    // Decline cancellation -> polling resumes, promotes to build #11, streams logs, and succeeds.
    declined.store(true, Ordering::SeqCst);
    session.send_bytes(decline_input).await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert_eq!(mutating_requests(&exit.recorded), vec![("POST", "/job/example/build")]);
    assert_setup_and_allowed_polling(&exit.recorded[..decline_boundary], &[("GET", QUEUE_99_API_PATH)]);
    assert_eq!(
        request_pairs(&exit.recorded[decline_boundary..]),
        vec![
            ("GET", QUEUE_99_API_PATH),
            ("GET", BUILD_11_API_PATH),
            ("GET", BUILD_11_LOG_START_0),
            ("GET", BUILD_11_API_PATH),
            ("GET", BUILD_11_LOG_START_31),
        ]
    );

    assert!(
        exit.plain_output.contains("Build URL:"),
        "output:\n{}",
        exit.plain_output
    );
    assert!(
        exit.plain_output.contains("Queue resumed step 1"),
        "output:\n{}",
        exit.plain_output
    );
    assert!(
        exit.plain_output.contains("Build finished ok"),
        "output:\n{}",
        exit.plain_output
    );
    assert!(
        exit.plain_output.contains("Build result: SUCCESS"),
        "output:\n{}",
        exit.plain_output
    );
    assert!(
        !exit.plain_output.contains("Build cancelled"),
        "output:\n{}",
        exit.plain_output
    );

    assert_completed_example_history(&home);
    assert_terminal_restored(&exit);
}

#[tokio::test]
async fn pty_queue_ctrl_c_decline_resumes_polling_and_completes_build_without_cancelling() {
    run_queue_ctrl_c_decline_and_complete(b"n").await;
}

#[tokio::test]
async fn pty_queue_ctrl_c_default_enter_resumes_polling_and_completes_build_without_cancelling() {
    run_queue_ctrl_c_decline_and_complete(b"\r").await;
}

#[tokio::test]
async fn pty_queue_ctrl_c_confirm_cancels_only_own_queue_item_and_restores_terminal() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, job_json) = setup_example_job_home(&root);

    let mut cancelled = false;
    let mut handler = move |req: &CapturedRequest| {
        if let Some(resp) = mock_job_setup(req, &job_json, "/queue/item/99/?test=1") {
            return resp;
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", QUEUE_99_API_PATH) => {
                if cancelled {
                    MockResponse::ok(QUEUE_99_CANCELLED_JSON)
                } else {
                    MockResponse::ok(QUEUE_99_BLOCKED_BY_10_JSON)
                        .with_header("Set-Cookie", "JSESSIONID=rotated-q99; Path=/")
                }
            }
            ("POST", QUEUE_99_CANCEL_PATH) => {
                cancelled = true;
                MockResponse::no_content()
            }
            _ => unexpected_request_response(req),
        }
    };

    let mut session = spawn_example_release(&home, &job_url);
    wait_for_queue_polling(&mut session, &mut server, &mut handler).await;
    let confirm_boundary =
        trigger_ctrl_c_and_wait_confirm(&mut session, "queue cancel confirm prompt", &mut server, &mut handler).await;
    session.send_bytes(b"y").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_clean_cancelled_exit(&exit);

    assert_eq!(
        mutating_requests(&exit.recorded),
        vec![("POST", "/job/example/build"), ("POST", QUEUE_99_CANCEL_PATH)]
    );
    assert_setup_and_allowed_polling(&exit.recorded[..confirm_boundary], &[("GET", QUEUE_99_API_PATH)]);
    assert_eq!(
        request_pairs(&exit.recorded[confirm_boundary..]),
        vec![
            ("GET", QUEUE_99_API_PATH),
            ("POST", QUEUE_99_CANCEL_PATH),
            ("GET", QUEUE_99_API_PATH),
        ]
    );
    let cancel_req = &exit.recorded[confirm_boundary + 1];
    assert_eq!(
        parse_cookie_header(cancel_req.header("cookie").unwrap_or_default()),
        vec![("JSESSIONID".to_string(), "rotated-q99".to_string())]
    );
}

#[tokio::test]
async fn pty_running_build_ctrl_c_confirm_stops_only_own_build_and_restores_terminal() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, job_json) = setup_example_job_home(&root);

    let mut stopped = false;
    let mut handler = move |req: &CapturedRequest| {
        if let Some(resp) = mock_job_setup(req, &job_json, "/queue/item/99/") {
            return resp;
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", QUEUE_99_API_PATH) => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
            ("GET", BUILD_11_API_PATH) => {
                if stopped {
                    MockResponse::ok(BUILD_11_ABORTED_JSON)
                } else {
                    MockResponse::ok(BUILD_11_RUNNING_JSON)
                }
            }
            ("GET", BUILD_11_LOG_START_0) => MockResponse::console("<div>Build 11 streaming log</div>\n", 34),
            ("GET", BUILD_11_LOG_START_34) => MockResponse::console("", 34),
            ("POST", BUILD_11_STOP_PATH) => {
                stopped = true;
                MockResponse::redirect("/done")
            }
            ("GET", "/done") => MockResponse::ok("ok"),
            _ => unexpected_request_response(req),
        }
    };

    let mut session = spawn_example_release(&home, &job_url);
    session
        .wait_until("running build #11 active", &mut server, &mut handler, |s| {
            s.new_plain_output().contains("Build 11 streaming log")
                && count_requests(s.recorded_requests(), "GET", BUILD_11_LOG_START_0) >= 1
                && s.is_raw_key_mode()
        })
        .await;

    let confirm_boundary =
        trigger_ctrl_c_and_wait_confirm(&mut session, "build cancel confirm prompt", &mut server, &mut handler).await;
    session.send_bytes(b"y").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_clean_cancelled_exit(&exit);
    assert_reported_build_ids(&exit.plain_output, &[11]);

    assert_eq!(
        mutating_requests(&exit.recorded),
        vec![("POST", "/job/example/build"), ("POST", BUILD_11_STOP_PATH)]
    );
    let before = &exit.recorded[..confirm_boundary];
    assert_setup_and_allowed_polling(
        before,
        &[
            ("GET", QUEUE_99_API_PATH),
            ("GET", BUILD_11_API_PATH),
            ("GET", BUILD_11_LOG_START_0),
            ("GET", BUILD_11_LOG_START_34),
        ],
    );
    assert_eq!(count_requests(before, "GET", QUEUE_99_API_PATH), 1);
    assert!(count_requests(before, "GET", BUILD_11_API_PATH) >= 1);
    assert_eq!(count_requests(before, "GET", BUILD_11_LOG_START_0), 1);
    assert_eq!(
        request_pairs(&exit.recorded[confirm_boundary..]),
        vec![
            ("GET", BUILD_11_API_PATH),
            ("POST", BUILD_11_STOP_PATH),
            ("GET", "/done"),
            ("GET", BUILD_11_API_PATH),
        ]
    );
}

#[tokio::test]
async fn pty_running_build_ctrl_c_decline_resumes_polling_and_streams_incremental_log_to_success() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, job_json) = setup_example_job_home(&root);

    let declined = Arc::new(AtomicBool::new(false));
    let declined_for_mock = Arc::clone(&declined);
    let mut resumed_logged = false;
    let mut handler = move |req: &CapturedRequest| {
        if let Some(resp) = mock_job_setup(req, &job_json, "/queue/item/99/") {
            return resp;
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", QUEUE_99_API_PATH) => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
            ("GET", BUILD_11_API_PATH) => {
                if resumed_logged {
                    MockResponse::ok(BUILD_11_SUCCESS_JSON)
                } else {
                    MockResponse::ok(BUILD_11_RUNNING_JSON)
                }
            }
            ("GET", BUILD_11_LOG_START_0) => MockResponse::console("<div>Build 11 streaming log</div>\n", 34),
            ("GET", BUILD_11_LOG_START_34) => {
                if declined_for_mock.load(Ordering::SeqCst) {
                    resumed_logged = true;
                    MockResponse::console("<div>Build 11 resumed step 2</div>\n", 69)
                } else {
                    MockResponse::console("", 34)
                }
            }
            ("GET", BUILD_11_LOG_START_69) => MockResponse::console("<div>Build 11 final step</div>\n", 100),
            _ => unexpected_request_response(req),
        }
    };

    let mut session = spawn_example_release(&home, &job_url);
    session
        .wait_until("running build #11 active", &mut server, &mut handler, |s| {
            s.new_plain_output().contains("Build 11 streaming log")
                && count_requests(s.recorded_requests(), "GET", BUILD_11_LOG_START_0) >= 1
                && s.is_raw_key_mode()
        })
        .await;

    let decline_boundary =
        trigger_ctrl_c_and_wait_confirm(&mut session, "build cancel confirm prompt", &mut server, &mut handler).await;

    // Decline cancellation -> resumes from offset 34, streams new log after answering `n`, then succeeds.
    declined.store(true, Ordering::SeqCst);
    session.send_bytes(b"n").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert_eq!(mutating_requests(&exit.recorded), vec![("POST", "/job/example/build")]);
    assert_setup_and_allowed_polling(
        &exit.recorded[..decline_boundary],
        &[
            ("GET", QUEUE_99_API_PATH),
            ("GET", BUILD_11_API_PATH),
            ("GET", BUILD_11_LOG_START_0),
            ("GET", BUILD_11_LOG_START_34),
        ],
    );
    assert_eq!(
        request_pairs(&exit.recorded[decline_boundary..]),
        vec![
            ("GET", BUILD_11_API_PATH),
            ("GET", BUILD_11_LOG_START_34),
            ("GET", BUILD_11_API_PATH),
            ("GET", BUILD_11_LOG_START_69),
        ]
    );

    for expected in [
        "Build 11 streaming log",
        "Build 11 resumed step 2",
        "Build 11 final step",
        "Build result: SUCCESS",
    ] {
        assert!(
            exit.plain_output.contains(expected),
            "missing {expected:?} in output:\n{}",
            exit.plain_output
        );
    }
    assert!(
        !exit.plain_output.contains("Build cancelled"),
        "output:\n{}",
        exit.plain_output
    );

    assert_completed_example_history(&home);
    assert_terminal_restored(&exit);
}

#[tokio::test]
async fn pty_ctrl_c_during_cancelling_forces_immediate_exit_while_cancel_post_is_held() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, job_json) = setup_example_job_home(&root);

    let mut handler = move |req: &CapturedRequest| -> MockReply {
        if let Some(resp) = mock_job_setup(req, &job_json, "/queue/item/99/") {
            return MockReply::Respond(resp);
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", QUEUE_99_API_PATH) => MockReply::Respond(MockResponse::ok(QUEUE_99_BLOCKED_JSON)),
            // Hold the cancel POST unresponded until the CLI exits via forced Ctrl+C.
            ("POST", QUEUE_99_CANCEL_PATH) => MockReply::Hold,
            _ => MockReply::Respond(unexpected_request_response(req)),
        }
    };

    let mut session = spawn_example_release(&home, &job_url);
    wait_for_queue_polling(&mut session, &mut server, &mut handler).await;
    let confirm_boundary =
        trigger_ctrl_c_and_wait_confirm(&mut session, "queue cancel confirm prompt", &mut server, &mut handler).await;
    session.send_bytes(b"y").await;

    // Wait until Cancelling phase is announced, the cancel POST has truly reached the mock
    // (and is held unresponded), and raw key mode is active before sending the second Ctrl+C.
    session
        .wait_until(
            "cancelling phase with in-flight cancel POST",
            &mut server,
            &mut handler,
            |s| {
                s.new_plain_output().contains("Cancelling the build...")
                    && count_requests(s.recorded_requests(), "POST", QUEUE_99_CANCEL_PATH) == 1
                    && s.is_raw_key_mode()
            },
        )
        .await;

    let force_sent = Instant::now();
    session.send_bytes(b"\x03").await;
    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    let force_exit_elapsed = force_sent.elapsed();

    assert!(
        force_exit_elapsed < FORCE_EXIT_UPPER_BOUND,
        "expected immediate forced exit (<{FORCE_EXIT_UPPER_BOUND:?}, below 5s request timeout), took {force_exit_elapsed:?}"
    );
    assert_eq!(exit.status_code, Some(1), "output:\n{}", exit.plain_output);
    assert!(
        exit.plain_output.contains("Ctrl+C pressed again, exiting immediately."),
        "output:\n{}",
        exit.plain_output
    );
    assert!(
        !exit.plain_output.contains("Build cancelled"),
        "forced exit must not falsely claim Build cancelled:\n{}",
        exit.plain_output
    );
    assert!(
        !exit.plain_output.contains("Bye!"),
        "forced exit should exit immediately:\n{}",
        exit.plain_output
    );

    assert_eq!(
        mutating_requests(&exit.recorded),
        vec![("POST", "/job/example/build"), ("POST", QUEUE_99_CANCEL_PATH)]
    );
    assert_setup_and_allowed_polling(&exit.recorded[..confirm_boundary], &[("GET", QUEUE_99_API_PATH)]);
    assert_eq!(
        request_pairs(&exit.recorded[confirm_boundary..]),
        vec![("GET", QUEUE_99_API_PATH), ("POST", QUEUE_99_CANCEL_PATH)]
    );
    assert_terminal_restored(&exit);
}

#[tokio::test]
async fn pty_decline_then_second_ctrl_c_confirm_cancels_after_confirmed_resume() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, job_json) = setup_example_job_home(&root);

    let mut cancelled = false;
    let mut handler = move |req: &CapturedRequest| {
        if let Some(resp) = mock_job_setup(req, &job_json, "/queue/item/99/") {
            return resp;
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", QUEUE_99_API_PATH) => {
                if cancelled {
                    MockResponse::ok(QUEUE_99_CANCELLED_JSON)
                } else {
                    MockResponse::ok(QUEUE_99_BLOCKED_BY_10_JSON)
                }
            }
            ("POST", QUEUE_99_CANCEL_PATH) => {
                cancelled = true;
                MockResponse::no_content()
            }
            _ => unexpected_request_response(req),
        }
    };

    let mut session = spawn_example_release(&home, &job_url);
    wait_for_queue_polling(&mut session, &mut server, &mut handler).await;

    // 1st Ctrl+C -> capture exact boundary and queue GET count right before sending `n`.
    let first_decline_boundary =
        trigger_ctrl_c_and_wait_confirm(&mut session, "first cancel confirm prompt", &mut server, &mut handler).await;
    let queue_gets_before_decline = count_requests(session.recorded_requests(), "GET", QUEUE_99_API_PATH);
    session.send_bytes(b"n").await;

    // Wait for a newly rendered queue spinner and a new queue poll after `n` (proves polling resumed).
    session
        .wait_until("resumed queue polling after decline", &mut server, &mut handler, |s| {
            s.new_plain_output().contains("Task is in queue")
                && count_requests(s.recorded_requests(), "GET", QUEUE_99_API_PATH) > queue_gets_before_decline
                && s.is_raw_key_mode()
        })
        .await;

    // 2nd Ctrl+C -> must render a fresh confirmation prompt from the post-keypress cursor, then confirm `y`.
    let second_confirm_boundary =
        trigger_ctrl_c_and_wait_confirm(&mut session, "second cancel confirm prompt", &mut server, &mut handler).await;
    session.send_bytes(b"y").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_clean_cancelled_exit(&exit);
    assert!(
        !exit.plain_output.contains("exiting immediately"),
        "second single Ctrl+C after resume should prompt, not force exit:\n{}",
        exit.plain_output
    );

    assert_eq!(
        mutating_requests(&exit.recorded),
        vec![("POST", "/job/example/build"), ("POST", QUEUE_99_CANCEL_PATH)]
    );
    assert_setup_and_allowed_polling(&exit.recorded[..first_decline_boundary], &[("GET", QUEUE_99_API_PATH)]);
    let between = request_pairs(&exit.recorded[first_decline_boundary..second_confirm_boundary]);
    assert!(
        !between.is_empty() && between.iter().all(|pair| *pair == ("GET", QUEUE_99_API_PATH)),
        "expected only resumed queue polling between decline and second confirmation: {between:?}"
    );
    assert_eq!(
        request_pairs(&exit.recorded[second_confirm_boundary..]),
        vec![
            ("GET", QUEUE_99_API_PATH),
            ("POST", QUEUE_99_CANCEL_PATH),
            ("GET", QUEUE_99_API_PATH),
        ]
    );
}

#[tokio::test]
async fn pty_downstream_cancel_stops_only_active_child_build() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, job_json) = setup_example_job_home_with_downstream(&root, true);

    let root_for_mock = root.clone();
    let mut child_a_stopped = false;
    let mut handler = move |req: &CapturedRequest| {
        if let Some(resp) = mock_job_setup(req, &job_json, "/queue/item/99/") {
            return resp;
        }
        if req.method == "GET" && is_downstream_lookup_path(&req.path, "child-a") {
            return MockResponse::ok(
                serde_json::json!({
                    "builds": [
                        {
                            "number": 22,
                            "url": format!("{root_for_mock}/job/child-a/22/"),
                            "building": false,
                            "result": "SUCCESS",
                            "actions": [{"causes": [{"upstreamBuild": 10, "upstreamUrl": "job/example/"}]}]
                        },
                        {
                            "number": 23,
                            "url": format!("{root_for_mock}/job/child-a/23/"),
                            "building": true,
                            "result": null,
                            "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/example/"}]}]
                        }
                    ]
                })
                .to_string(),
            );
        }
        if req.method == "GET" && is_downstream_lookup_path(&req.path, "child-b") {
            return MockResponse::ok(
                serde_json::json!({
                    "builds": [
                        {
                            "number": 31,
                            "url": format!("{root_for_mock}/job/child-b/31/"),
                            "building": true,
                            "result": null,
                            "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/example/"}]}]
                        }
                    ]
                })
                .to_string(),
            );
        }

        match (req.method.as_str(), req.path.as_str()) {
            ("GET", QUEUE_99_API_PATH) => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
            ("GET", BUILD_11_IDENTITY_PATH) => MockResponse::ok(
                serde_json::json!({ "number": 11, "url": format!("{root_for_mock}/job/example/11/") }).to_string(),
            ),
            ("GET", BUILD_11_API_PATH) => MockResponse::ok(BUILD_11_SUCCESS_JSON),
            ("GET", BUILD_11_LOG_START_0) => {
                let html = "<span>Scheduling project: <a href='/job/child-a/'>Child A</a></span>\n\
                            <span>Scheduling project: <a href='/job/child-b/'>Child B</a></span>\n";
                MockResponse::console(html, html.len())
            }
            ("GET", CHILD_A_23_IDENTITY_PATH) => MockResponse::ok(
                serde_json::json!({ "number": 23, "url": format!("{root_for_mock}/job/child-a/23/") }).to_string(),
            ),
            ("GET", CHILD_A_23_API_PATH) => {
                if child_a_stopped {
                    MockResponse::ok(r#"{"building":false,"number":23,"result":"ABORTED"}"#)
                } else {
                    MockResponse::ok(r#"{"building":true,"number":23}"#)
                }
            }
            ("GET", CHILD_A_23_LOG_START_0) => {
                let html = "<div>Child A build 23 active log</div>\n";
                MockResponse::console(html, html.len())
            }
            ("GET", CHILD_A_23_LOG_START_39) => MockResponse::console("", 39),
            ("POST", CHILD_A_23_STOP_PATH) => {
                child_a_stopped = true;
                MockResponse::redirect("/done")
            }
            ("GET", "/done") => MockResponse::ok("ok"),
            _ => unexpected_request_response(req),
        }
    };

    let mut session = spawn_example_release(&home, &job_url);
    session
        .wait_until("downstream child A #23 active", &mut server, &mut handler, |s| {
            s.new_plain_output().contains("Child A build 23 active log")
                && count_requests(s.recorded_requests(), "GET", CHILD_A_23_LOG_START_0) >= 1
                && s.is_raw_key_mode()
        })
        .await;

    let confirm_boundary = trigger_ctrl_c_and_wait_confirm(
        &mut session,
        "downstream cancel confirm prompt",
        &mut server,
        &mut handler,
    )
    .await;
    session.send_bytes(b"y").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_clean_cancelled_exit(&exit);
    assert_reported_build_ids(&exit.plain_output, &[23]);
    assert!(
        exit.plain_output.contains("Downstream jobs detected:")
            && exit.plain_output.contains("- Child A")
            && exit.plain_output.contains("- Child B"),
        "expected both Child A and Child B in detected downstream list:\n{}",
        exit.plain_output
    );

    assert_eq!(
        mutating_requests(&exit.recorded),
        vec![("POST", "/job/example/build"), ("POST", CHILD_A_23_STOP_PATH)]
    );

    let before = &exit.recorded[..confirm_boundary];
    assert_setup_and_allowed_polling_by(before, |method, path| {
        method == "GET"
            && (matches!(
                path,
                QUEUE_99_API_PATH
                    | BUILD_11_IDENTITY_PATH
                    | BUILD_11_API_PATH
                    | BUILD_11_LOG_START_0
                    | CHILD_A_23_IDENTITY_PATH
                    | CHILD_A_23_API_PATH
                    | CHILD_A_23_LOG_START_0
                    | CHILD_A_23_LOG_START_39
            ) || is_downstream_lookup_path(path, "child-a")
                || is_downstream_lookup_path(path, "child-b"))
    });
    assert_eq!(count_requests(before, "GET", BUILD_11_API_PATH), 1);
    assert_eq!(count_requests(before, "GET", BUILD_11_LOG_START_0), 1);
    assert!(
        before
            .iter()
            .any(|req| req.method == "GET" && is_downstream_lookup_path(&req.path, "child-a")),
        "expected downstream candidate lookup for child-a before confirmation: {:?}",
        request_pairs(before)
    );
    assert!(
        before
            .iter()
            .any(|req| req.method == "GET" && is_downstream_lookup_path(&req.path, "child-b")),
        "expected downstream candidate lookup for child-b before confirmation: {:?}",
        request_pairs(before)
    );
    assert_eq!(count_requests(before, "GET", CHILD_A_23_IDENTITY_PATH), 1);
    assert!(count_requests(before, "GET", CHILD_A_23_API_PATH) >= 1);
    assert_eq!(count_requests(before, "GET", CHILD_A_23_LOG_START_0), 1);

    // Legitimate candidate metadata lookup for child-b is allowed, but no child-b build request may be sent.
    assert!(
        exit.recorded
            .iter()
            .filter(|req| req.path.starts_with("/job/child-b/"))
            .all(|req| req.method == "GET" && is_downstream_lookup_path(&req.path, "child-b")),
        "only child-b candidate metadata lookup is allowed; must never enter or stop child-b build: {:?}",
        request_pairs(&exit.recorded)
    );
    assert_eq!(
        request_pairs(&exit.recorded[confirm_boundary..]),
        vec![
            ("GET", CHILD_A_23_API_PATH),
            ("POST", CHILD_A_23_STOP_PATH),
            ("GET", "/done"),
            ("GET", CHILD_A_23_API_PATH),
        ]
    );
}

#[tokio::test]
async fn pty_queue_cancel_promotes_to_running_build() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, job_json) = setup_example_job_home(&root);

    let mut cancel_attempted = false;
    let mut build_stopped = false;
    let mut handler = move |req: &CapturedRequest| {
        if let Some(resp) = mock_job_setup(req, &job_json, "/queue/item/99/") {
            return resp;
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", QUEUE_99_API_PATH) => {
                if cancel_attempted {
                    MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON)
                } else {
                    MockResponse::ok(QUEUE_99_BLOCKED_BY_10_JSON)
                }
            }
            ("POST", QUEUE_99_CANCEL_PATH) => {
                cancel_attempted = true;
                MockResponse::status("500 Internal Server Error", "queue item already left queue")
            }
            ("GET", BUILD_11_API_PATH) => {
                if build_stopped {
                    MockResponse::ok(BUILD_11_ABORTED_JSON)
                } else {
                    MockResponse::ok(BUILD_11_RUNNING_JSON)
                }
            }
            ("POST", BUILD_11_STOP_PATH) => {
                build_stopped = true;
                MockResponse::ok("")
            }
            _ => unexpected_request_response(req),
        }
    };

    let mut session = spawn_example_release(&home, &job_url);
    wait_for_queue_polling(&mut session, &mut server, &mut handler).await;

    let confirm_boundary = trigger_ctrl_c_and_wait_confirm(
        &mut session,
        "queue promotion cancel confirm prompt",
        &mut server,
        &mut handler,
    )
    .await;
    session.send_bytes(b"y").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_clean_cancelled_exit(&exit);
    assert_reported_build_ids(&exit.plain_output, &[11]);

    assert_eq!(
        mutating_requests(&exit.recorded),
        vec![
            ("POST", "/job/example/build"),
            ("POST", QUEUE_99_CANCEL_PATH),
            ("POST", BUILD_11_STOP_PATH),
        ]
    );
    assert_setup_and_allowed_polling(&exit.recorded[..confirm_boundary], &[("GET", QUEUE_99_API_PATH)]);
    assert_eq!(
        request_pairs(&exit.recorded[confirm_boundary..]),
        vec![
            ("GET", QUEUE_99_API_PATH),
            ("POST", QUEUE_99_CANCEL_PATH),
            ("GET", QUEUE_99_API_PATH),
            ("GET", BUILD_11_API_PATH),
            ("POST", BUILD_11_STOP_PATH),
            ("GET", BUILD_11_API_PATH),
        ]
    );
}
