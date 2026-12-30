use std::time::{Duration, Instant};

use crate::assert_terminal_restored;
use crate::common::fixtures::{QUEUE_99_API_PATH, QUEUE_99_BLOCKED_JSON, QUEUE_99_CANCEL_PATH};
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};
use crate::pty::{MockReply, PtySession};
use crate::request_pairs;
use crate::shared::IsolatedHome;

const CANCEL_PTY_TIMEOUT: Duration = Duration::from_secs(20);
const FORCE_EXIT_UPPER_BOUND: Duration = Duration::from_secs(3);
const CANCEL_PROMPT_MARKER: &str = "There is a build in progress. Do you want to cancel it? [y/N]";

const SETUP_PREFIX: &[(&str, &str)] = &[
    ("GET", "/job/example/api/json"),
    ("GET", "/job/example/config.xml"),
    ("POST", "/job/example/build"),
];

fn setup_example_job_home(root: &str) -> (IsolatedHome, String, String) {
    let home = IsolatedHome::new();
    let job_url = format!("{root}/job/example");
    home.write_config(
        r#"[config]
locale = "en-US"
check_update = false
"#,
    );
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

fn assert_setup_and_allowed_polling(before: &[CapturedRequest], allowed_poll_gets: &[(&str, &str)]) {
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
        poll_pairs.iter().all(|pair| allowed_poll_gets.contains(pair)),
        "unexpected request before confirmation boundary: {poll_pairs:?} (allowed: {allowed_poll_gets:?})"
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
