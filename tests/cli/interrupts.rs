use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::{job_metadata_json, write_minimal_preset, IsolatedHome};
use crate::common::fixtures::{
    BUILD_11_API_PATH, BUILD_11_RUNNING_JSON, QUEUE_99_API_PATH, QUEUE_99_EXECUTABLE_11_JSON,
};
use crate::common::mock_jenkins::{MockJenkinsServer, MockResponse};

const POLL_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Copy, Clone)]
enum PollPhase {
    Queue,
    Build,
}

async fn assert_non_interactive_sigint_exits_without_cancel(phase: PollPhase) {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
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
token = "api-token"
"#
    ));
    let job_url = write_minimal_preset(&home, &root, "example");

    let child = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
    let pid = child.id().expect("spawned CLI should have a pid") as libc::pid_t;
    let signal_sent = Arc::new(AtomicBool::new(false));
    let signal_sent_in_mock = Arc::clone(&signal_sent);
    let target_path = match phase {
        PollPhase::Queue => QUEUE_99_API_PATH,
        PollPhase::Build => BUILD_11_API_PATH,
    };
    let root_for_mock = root.clone();

    let (output, recorded) = child
        .run_with_mock(&mut server, POLL_TIMEOUT, move |req| {
            if req.method == "GET" && req.path == target_path && !signal_sent_in_mock.swap(true, Ordering::SeqCst) {
                // SAFETY: `pid` is the live child process spawned by this test.
                assert_eq!(
                    unsafe { libc::kill(pid, libc::SIGINT) },
                    0,
                    "send SIGINT during polling"
                );
            }
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root_for_mock, "example")),
                ("GET", "/job/example/config.xml") => MockResponse::ok("<project></project>"),
                ("POST", "/job/example/build") => MockResponse::created("/queue/item/99/"),
                ("GET", QUEUE_99_API_PATH) => match phase {
                    PollPhase::Queue => MockResponse::ok(r#"{"why":"Waiting for executor"}"#),
                    PollPhase::Build => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
                },
                ("GET", BUILD_11_API_PATH) => MockResponse::ok(BUILD_11_RUNNING_JSON),
                ("GET", path) if path.starts_with("/job/example/11/logText/progressiveHtml") => {
                    MockResponse::console("running...\n", 11)
                }
                _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
            }
        })
        .await;

    assert!(
        signal_sent.load(Ordering::SeqCst),
        "expected mock to observe target polling request before SIGINT"
    );
    assert_eq!(output.status_code, Some(1), "stderr:\n{}", output.stderr_plain());
    let stderr = output.stderr_plain();
    assert!(!stderr.contains("panicked at"), "must not panic:\n{stderr}");
    assert!(
        stderr.contains("Confirmation error"),
        "expected clean non-interactive confirmation failure:\n{stderr}"
    );

    let posts: Vec<&str> = recorded
        .iter()
        .filter(|req| req.method == "POST")
        .map(|req| req.path.as_str())
        .collect();
    assert_eq!(
        posts,
        vec!["/job/example/build"],
        "SIGINT without interactive confirmation must never send cancel/stop POSTs"
    );
}

#[tokio::test]
async fn cli_non_interactive_sigint_during_queue_polling_exits_cleanly_without_cancel() {
    assert_non_interactive_sigint_exits_without_cancel(PollPhase::Queue).await;
}

#[tokio::test]
async fn cli_non_interactive_sigint_during_build_polling_exits_cleanly_without_cancel() {
    assert_non_interactive_sigint_exits_without_cancel(PollPhase::Build).await;
}
