use super::{
    cancel_running_build_with_config, wait_for_polling_pause, CancelConfig, CancelOutcome, CtrlCControl, CtrlCSource,
    PauseWaitOutcome,
};
use crate::test_support::fixtures::{
    BUILDS_EMPTY_JSON, BUILDS_OTHER_QUEUE_88_JSON, BUILDS_WITH_MATCHING_QUEUE_99_JSON, BUILD_11_ABORTED_JSON,
    BUILD_11_API_PATH, BUILD_11_RUNNING_JSON, BUILD_11_STOP_PATH, BUILD_11_SUCCESS_JSON, EXAMPLE_BUILDS_TREE_PATH,
    QUEUE_99_API_PATH, QUEUE_99_BLOCKED_BY_10_JSON, QUEUE_99_BLOCKED_JSON, QUEUE_99_CANCELLED_JSON,
    QUEUE_99_CANCEL_PATH, QUEUE_99_EXECUTABLE_11_JSON, QUEUE_99_JSON, QUEUE_99_UNBLOCKED_JSON,
};
use crate::test_support::mock_jenkins::{ExpectedExchange, MockJenkinsServer, MockResponse, ScriptedJenkinsServer};
use tokio::time::{timeout, Duration};

fn fast_cancel_config() -> CancelConfig {
    CancelConfig {
        max_attempts: 4,
        unknown_max_attempts: 2,
        max_wait: Duration::from_secs(5),
        request_timeout: Duration::from_millis(500),
        retry_delay_ms: 10,
        verify_delay_ms: 10,
    }
}

#[test]
fn double_ctrl_c_within_window_triggers_exit() {
    let ctrl = CtrlCControl::new();
    assert!(!ctrl.should_force_exit(1_000));
    assert!(ctrl.should_force_exit(1_000));
}

#[test]
fn dedupe_filters_quick_duplicate_events() {
    let ctrl = CtrlCControl::new();
    assert!(!ctrl.is_duplicate_event(CtrlCSource::Signal, 1_000));
    assert!(ctrl.is_duplicate_event(CtrlCSource::KeyListener, 1_000));
}

#[test]
fn dedupe_does_not_drop_same_source_events() {
    let ctrl = CtrlCControl::new();
    assert!(!ctrl.is_duplicate_event(CtrlCSource::Signal, 1_000));
    assert!(!ctrl.is_duplicate_event(CtrlCSource::Signal, 1_000));
}

#[test]
fn reset_double_press_allows_fresh_single_ctrl_c_after_resume() {
    let ctrl = CtrlCControl::new();
    assert_eq!(ctrl.classify_event(CtrlCSource::KeyListener, 120, 1_000), Some(false));
    ctrl.reset_double_press();
    assert_eq!(ctrl.classify_event(CtrlCSource::KeyListener, 120, 1_000), Some(false));
}

#[tokio::test]
async fn rapid_double_ctrl_c_while_waiting_for_pause_forces_exit() {
    let ctrl = CtrlCControl::new();
    assert_eq!(ctrl.classify_event(CtrlCSource::KeyListener, 120, 1_000), Some(false));

    let (_ack_tx, paused_rx) = tokio::sync::oneshot::channel::<()>();
    let (ctrlc_tx, mut ctrlc_rx) = tokio::sync::mpsc::unbounded_channel();
    ctrlc_tx.send(()).unwrap();

    let outcome = timeout(
        Duration::from_secs(2),
        wait_for_polling_pause(&ctrl, paused_rx, &mut ctrlc_rx, Duration::from_secs(2), 120, 1_000),
    )
    .await
    .unwrap();
    assert_eq!(outcome, PauseWaitOutcome::ForceExit);
}

#[tokio::test]
async fn slow_extra_ctrl_c_while_waiting_for_pause_does_not_force_exit_or_requeue() {
    let ctrl = CtrlCControl::new();
    assert_eq!(ctrl.classify_event(CtrlCSource::KeyListener, 50, 20), Some(false));

    let (ack_tx, paused_rx) = tokio::sync::oneshot::channel::<()>();
    let (ctrlc_tx, mut ctrlc_rx) = tokio::sync::mpsc::unbounded_channel();

    let waiter = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        ctrlc_tx.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = ack_tx.send(());
    });

    let outcome = timeout(
        Duration::from_secs(2),
        wait_for_polling_pause(&ctrl, paused_rx, &mut ctrlc_rx, Duration::from_secs(2), 50, 20),
    )
    .await
    .unwrap();
    waiter.await.unwrap();
    assert_eq!(outcome, PauseWaitOutcome::Paused);
    assert!(ctrlc_rx.try_recv().is_err());
}

#[tokio::test]
async fn cross_source_duplicate_during_pause_wait_is_ignored() {
    let ctrl = CtrlCControl::new();
    assert_eq!(ctrl.classify_event(CtrlCSource::Signal, 500, 500), Some(false));

    let (ack_tx, paused_rx) = tokio::sync::oneshot::channel::<()>();
    let (ctrlc_tx, mut ctrlc_rx) = tokio::sync::mpsc::unbounded_channel();
    ctrlc_tx.send(()).unwrap();

    let ack = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = ack_tx.send(());
    });

    let outcome = timeout(
        Duration::from_secs(2),
        wait_for_polling_pause(&ctrl, paused_rx, &mut ctrlc_rx, Duration::from_secs(2), 500, 500),
    )
    .await
    .unwrap();
    ack.await.unwrap();
    assert_eq!(outcome, PauseWaitOutcome::Paused);
}

async fn client_in_queue(
    base_url: &str,
    job_path: &str,
    queue_url: &str,
) -> std::sync::Arc<tokio::sync::RwLock<crate::jenkins::client::JenkinsClient>> {
    let mut client = crate::jenkins::client::JenkinsClient::new(base_url, None, None, None, None);
    client.job_url = Some(format!("{}{}", base_url.trim_end_matches('/'), job_path));
    let client = std::sync::Arc::new(tokio::sync::RwLock::new(client));
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    tx.send(crate::jenkins::Event::StopSpinner(ack_tx)).await.unwrap();
    let poll_client = client.clone();
    let queue_url = queue_url.to_string();
    let polling = tokio::spawn(async move {
        let guard = poll_client.read().await;
        guard.poll_queue_item(&queue_url, &mut rx).await
    });
    timeout(Duration::from_secs(2), ack_rx).await.unwrap().unwrap();
    tx.send(crate::jenkins::Event::CancelPolling).await.unwrap();
    let _ = timeout(Duration::from_secs(2), polling).await.unwrap().unwrap();
    client
}

async fn run_cancel_for_snapshot(
    client: std::sync::Arc<tokio::sync::RwLock<crate::jenkins::client::JenkinsClient>>,
    config: CancelConfig,
) -> CancelOutcome {
    let snapshot = client.read().await.snapshot_active_target();
    timeout(
        Duration::from_secs(3),
        cancel_running_build_with_config(client, snapshot, config),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn cancel_running_build_cancels_queued_item_without_touching_job_builds() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_BLOCKED_BY_10_JSON)),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::no_content()),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_CANCELLED_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_stops_only_own_build_when_already_started_before_cancel() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON)),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_RUNNING_JSON)),
        ExpectedExchange::new("POST", BUILD_11_STOP_PATH, MockResponse::ok("")),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_ABORTED_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_stops_promoted_build_on_404_queue_race() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_UNBLOCKED_JSON)),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON)),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_RUNNING_JSON)),
        ExpectedExchange::new("POST", BUILD_11_STOP_PATH, MockResponse::ok("")),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_ABORTED_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 6);
}

#[tokio::test]
async fn cancel_running_build_stops_promoted_build_on_500_queue_race() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_UNBLOCKED_JSON)),
        ExpectedExchange::new(
            "POST",
            QUEUE_99_CANCEL_PATH,
            MockResponse::status("500 Internal Server Error", ""),
        ),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON)),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_RUNNING_JSON)),
        ExpectedExchange::new("POST", BUILD_11_STOP_PATH, MockResponse::ok("")),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_ABORTED_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 6);
}

#[tokio::test]
async fn cancel_running_build_fails_when_500_persists_while_still_queued() {
    let mut config = fast_cancel_config();
    config.max_attempts = 2;
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_BLOCKED_JSON)),
        ExpectedExchange::new(
            "POST",
            QUEUE_99_CANCEL_PATH,
            MockResponse::status("500 Internal Server Error", ""),
        ),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_BLOCKED_JSON)),
        ExpectedExchange::new(
            "POST",
            QUEUE_99_CANCEL_PATH,
            MockResponse::status("500 Internal Server Error", ""),
        ),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_BLOCKED_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, config).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Failed);
    assert_eq!(seen.len(), 5);
}

#[tokio::test]
async fn cancel_running_build_confirms_204_when_queue_evicted_and_no_matching_build() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_BLOCKED_JSON)),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::no_content()),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new(
            "GET",
            EXAMPLE_BUILDS_TREE_PATH,
            MockResponse::ok(BUILDS_OTHER_QUEUE_88_JSON),
        ),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_redirect_to_login_html_is_not_confirmation() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_JSON)),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::redirect("/login")),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new("GET", EXAMPLE_BUILDS_TREE_PATH, MockResponse::ok(BUILDS_EMPTY_JSON)),
    ])
    .await;

    let client = client_in_queue(server.url(), "/job/example", "/queue/item/99/").await;
    let mut config = fast_cancel_config();
    config.unknown_max_attempts = 1;
    let outcome = run_cancel_for_snapshot(client, config).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_redirect_to_other_cancel_item_204_is_not_confirmation() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_JSON)),
        ExpectedExchange::new(
            "POST",
            QUEUE_99_CANCEL_PATH,
            MockResponse::redirect("/queue/cancelItem?id=888"),
        ),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new("GET", EXAMPLE_BUILDS_TREE_PATH, MockResponse::ok(BUILDS_EMPTY_JSON)),
    ])
    .await;

    let client = client_in_queue(server.url(), "/job/example", "/queue/item/99/").await;
    let mut config = fast_cancel_config();
    config.unknown_max_attempts = 1;
    let outcome = run_cancel_for_snapshot(client, config).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_queue_redirect_still_confirms_via_cancelled_true() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_JSON)),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::redirect("/")),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_CANCELLED_JSON)),
    ])
    .await;

    let client = client_in_queue(server.url(), "/job/example", "/queue/item/99/").await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_stop_redirect_confirms_aborted() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_RUNNING_JSON)),
        ExpectedExchange::new("POST", BUILD_11_STOP_PATH, MockResponse::redirect("/job/example/11/")),
        ExpectedExchange::new("GET", "/job/example/11/", MockResponse::ok("<html>build page</html>")),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_ABORTED_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = std::sync::Arc::new(tokio::sync::RwLock::new(crate::jenkins::client::JenkinsClient::new(
        &url, None, None, None, None,
    )));
    let snapshot = Some(crate::jenkins::client::ActiveTarget::Build(format!(
        "{url}/job/example/11"
    )));
    let outcome = timeout(
        Duration::from_secs(3),
        cancel_running_build_with_config(client, snapshot, fast_cancel_config()),
    )
    .await
    .unwrap();
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_reports_unknown_when_404_cancel_and_404_queue_have_no_matching_build() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_BLOCKED_JSON)),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new(
            "GET",
            EXAMPLE_BUILDS_TREE_PATH,
            MockResponse::ok(BUILDS_OTHER_QUEUE_88_JSON),
        ),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new(
            "GET",
            EXAMPLE_BUILDS_TREE_PATH,
            MockResponse::ok(BUILDS_OTHER_QUEUE_88_JSON),
        ),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(seen.len(), 6);
}

#[tokio::test]
async fn cancel_running_build_reports_unknown_when_initial_queue_query_returns_404() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new(
            "GET",
            EXAMPLE_BUILDS_TREE_PATH,
            MockResponse::ok(BUILDS_OTHER_QUEUE_88_JSON),
        ),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new(
            "GET",
            EXAMPLE_BUILDS_TREE_PATH,
            MockResponse::ok(BUILDS_OTHER_QUEUE_88_JSON),
        ),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_uses_strict_queue_id_fallback_when_queue_item_404() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new(
            "GET",
            EXAMPLE_BUILDS_TREE_PATH,
            MockResponse::ok(BUILDS_WITH_MATCHING_QUEUE_99_JSON),
        ),
        ExpectedExchange::new("POST", BUILD_11_STOP_PATH, MockResponse::ok("")),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_ABORTED_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_distinguishes_natural_success_from_cancellation() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_UNBLOCKED_JSON)),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON)),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_SUCCESS_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::AlreadyCompleted);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_stops_immediately_on_permission_denied() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_BLOCKED_JSON)),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::status("403 Forbidden", "")),
        ExpectedExchange::new(
            "GET",
            "/crumbIssuer/api/json",
            MockResponse::status("404 Not Found", ""),
        ),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::PermissionDenied);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_retries_with_csrf_crumb_on_403() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_BLOCKED_JSON)),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::status("403 Forbidden", "")),
        ExpectedExchange::new(
            "GET",
            "/crumbIssuer/api/json",
            MockResponse::ok(r#"{"crumbRequestField":"Jenkins-Crumb","crumb":"abc123"}"#),
        ),
        ExpectedExchange::new("POST", QUEUE_99_CANCEL_PATH, MockResponse::no_content())
            .expect_header("jenkins-crumb", "abc123"),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_CANCELLED_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 5);
    assert_eq!(seen[3].method, "POST");
    assert_eq!(seen[3].path, QUEUE_99_CANCEL_PATH);
    assert_eq!(seen[3].header("jenkins-crumb"), Some("abc123"));
}

#[tokio::test]
async fn cancel_running_build_handles_transient_api_failures_with_bounded_retries() {
    let mut config = fast_cancel_config();
    config.max_attempts = 2;
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "GET",
            QUEUE_99_API_PATH,
            MockResponse::status("503 Service Unavailable", ""),
        ),
        ExpectedExchange::new(
            "GET",
            QUEUE_99_API_PATH,
            MockResponse::status("503 Service Unavailable", ""),
        ),
    ])
    .await;

    let url = server.url().to_string();
    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, config).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Failed);
    assert_eq!(seen.len(), 2);
}

#[tokio::test]
async fn cancel_running_build_last_queue_attempt_races_into_build_still_stops_build() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "GET",
            QUEUE_99_API_PATH,
            MockResponse::status("503 Service Unavailable", ""),
        ),
        ExpectedExchange::new(
            "GET",
            QUEUE_99_API_PATH,
            MockResponse::status("503 Service Unavailable", ""),
        ),
        ExpectedExchange::new(
            "GET",
            QUEUE_99_API_PATH,
            MockResponse::status("503 Service Unavailable", ""),
        ),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_JSON)),
        ExpectedExchange::new(
            "POST",
            QUEUE_99_CANCEL_PATH,
            MockResponse::status("500 Internal Server Error", ""),
        ),
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON)),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_RUNNING_JSON)),
        ExpectedExchange::new("POST", BUILD_11_STOP_PATH, MockResponse::ok("")),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_ABORTED_JSON)),
    ])
    .await;

    let client = client_in_queue(server.url(), "/job/example", "/queue/item/99/").await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 9);
}

#[tokio::test]
async fn cancel_running_build_bounds_retries_on_same_running_build() {
    let mut config = fast_cancel_config();
    config.max_attempts = 2;
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_RUNNING_JSON)),
        ExpectedExchange::new("POST", BUILD_11_STOP_PATH, MockResponse::ok("")),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_RUNNING_JSON)),
        ExpectedExchange::new("POST", BUILD_11_STOP_PATH, MockResponse::ok("")),
        ExpectedExchange::new("GET", BUILD_11_API_PATH, MockResponse::ok(BUILD_11_RUNNING_JSON)),
    ])
    .await;

    let url = server.url().to_string();
    let client = std::sync::Arc::new(tokio::sync::RwLock::new(crate::jenkins::client::JenkinsClient::new(
        &url, None, None, None, None,
    )));
    let snapshot = Some(crate::jenkins::client::ActiveTarget::Build(format!(
        "{url}/job/example/11"
    )));
    let outcome = timeout(
        Duration::from_secs(3),
        cancel_running_build_with_config(client, snapshot, config),
    )
    .await
    .unwrap();
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Failed);
    assert_eq!(seen.len(), 5);
}

#[tokio::test]
async fn cancel_running_build_works_with_context_path_and_relative_location() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "GET",
            "/jenkins/queue/item/42/api/json",
            MockResponse::ok(r#"{"id":42,"blocked":true}"#),
        ),
        ExpectedExchange::new("POST", "/jenkins/queue/cancelItem?id=42", MockResponse::no_content()),
        ExpectedExchange::new(
            "GET",
            "/jenkins/queue/item/42/api/json",
            MockResponse::ok(r#"{"id":42,"cancelled":true}"#),
        ),
    ])
    .await;

    let base_url = format!("{}/jenkins", server.url());
    let client = client_in_queue(&base_url, "/job/example", "/jenkins/queue/item/42/").await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_uses_fixed_target_snapshot_even_if_shared_target_changes() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "GET",
            "/job/A/1/api/json",
            MockResponse::ok(r#"{"building":true,"number":1}"#),
        ),
        ExpectedExchange::new("POST", "/job/A/1/stop", MockResponse::ok("")),
        ExpectedExchange::new(
            "GET",
            "/job/A/1/api/json",
            MockResponse::ok(r#"{"building":false,"number":1,"result":"ABORTED"}"#),
        ),
    ])
    .await;

    let url = server.url().to_string();
    let client = std::sync::Arc::new(tokio::sync::RwLock::new(crate::jenkins::client::JenkinsClient::new(
        &url, None, None, None, None,
    )));
    let snapshot = Some(crate::jenkins::client::ActiveTarget::Build(format!("{url}/job/A/1")));
    // Mutate shared client target to job B by starting polling on B (paused) before cancel runs.
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    tx.send(crate::jenkins::Event::StopSpinner(ack_tx)).await.unwrap();
    let poll_client = client.clone();
    let b_url = format!("{url}/job/B/1");
    let polling = tokio::spawn(async move {
        let guard = poll_client.read().await;
        guard.poll_build_status(&b_url, &mut rx).await
    });
    timeout(Duration::from_secs(2), ack_rx).await.unwrap().unwrap();
    assert_eq!(
        client.read().await.snapshot_active_target(),
        Some(crate::jenkins::client::ActiveTarget::Build(format!("{url}/job/B/1")))
    );

    let outcome = timeout(
        Duration::from_secs(3),
        cancel_running_build_with_config(client, snapshot, fast_cancel_config()),
    )
    .await
    .unwrap();
    tx.send(crate::jenkins::Event::CancelPolling).await.unwrap();
    let _ = timeout(Duration::from_secs(2), polling).await.unwrap();
    let seen = server.finish_within(Duration::from_secs(3)).await;
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_does_not_send_stop_after_slow_query_exceeds_deadline() {
    let mut server = MockJenkinsServer::start().await;
    let client = client_in_queue(server.url(), "/job/example", "/queue/item/99/").await;
    let mut config = fast_cancel_config();
    config.max_wait = Duration::from_millis(60);
    config.request_timeout = Duration::from_millis(500);

    let run = run_cancel_for_snapshot(client, config);
    let serve = async {
        let req = server.next_request().await;
        assert_eq!(req.request_line, "GET /queue/item/99/api/json HTTP/1.1");
        req.respond(MockResponse::ok(QUEUE_99_JSON).with_delay(Duration::from_millis(150)));
        server
            .try_next_request(Duration::from_millis(270))
            .await
            .map(|next| next.request_line)
    };

    let (outcome, late_request) = timeout(Duration::from_secs(2), async { tokio::join!(run, serve) })
        .await
        .unwrap();
    assert_eq!(outcome, CancelOutcome::Failed);
    assert_eq!(late_request, None);
}

#[tokio::test]
async fn cancel_running_build_reports_unknown_when_in_flight_stop_exceeds_deadline() {
    let mut server = MockJenkinsServer::start().await;
    let client = client_in_queue(server.url(), "/job/example", "/queue/item/99/").await;
    let mut config = fast_cancel_config();
    config.max_wait = Duration::from_millis(80);
    config.request_timeout = Duration::from_millis(500);

    let run = run_cancel_for_snapshot(client, config);
    let serve = async {
        // 1. Fast queue GET -> Queued
        let req = server.next_request().await;
        assert_eq!(req.request_line, "GET /queue/item/99/api/json HTTP/1.1");
        req.respond_ok(QUEUE_99_JSON);

        // 2. Slow stop POST that exceeds max_wait
        let req = server.next_request().await;
        assert_eq!(req.request_line, "POST /queue/cancelItem?id=99 HTTP/1.1");
        req.respond(MockResponse::no_content().with_delay(Duration::from_millis(180)));

        // 3. No further request may be sent after deadline
        server
            .try_next_request(Duration::from_millis(300))
            .await
            .map(|next| next.request_line)
    };

    let (outcome, late_request) = timeout(Duration::from_secs(2), async { tokio::join!(run, serve) })
        .await
        .unwrap();
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(late_request, None);
}
