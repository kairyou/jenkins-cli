use super::{
    cancel_running_build_with_config, wait_for_polling_pause, CancelConfig, CancelOutcome, CtrlCControl, CtrlCSource,
    PauseWaitOutcome,
};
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

struct CapturedRequest {
    method: String,
    path: String,
    headers: std::collections::HashMap<String, String>,
}

async fn start_mock_server(
    responses: Vec<(&'static str, &'static str, &'static str, &'static str)>,
) -> (String, tokio::task::JoinHandle<Vec<CapturedRequest>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let mut seen = Vec::new();
        for (expected_method, expected_path, status, body) in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 1024];
            while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                let count = socket.read(&mut buffer).await.unwrap();
                if count == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..count]);
            }
            let header = String::from_utf8_lossy(&bytes);
            let mut lines = header.lines();
            let request_line = lines.next().unwrap_or_default();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            let mut headers = std::collections::HashMap::new();
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            assert_eq!(method, expected_method);
            assert_eq!(path, expected_path);
            seen.push(CapturedRequest { method, path, headers });
            let raw = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(raw.as_bytes()).await.unwrap();
        }
        seen
    });
    (url, handle)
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
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":true,"why":"Build #10 is already in progress"}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "204 No Content", ""),
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"cancelled":true}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_stops_only_own_build_when_already_started_before_cancel() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"executable":{"number":11}}"#,
        ),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":true,"number":11}"#,
        ),
        ("POST", "/job/example/11/stop", "200 OK", ""),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":false,"number":11,"result":"ABORTED"}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_stops_promoted_build_on_404_queue_race() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":false}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "404 Not Found", ""),
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"executable":{"number":11}}"#,
        ),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":true,"number":11}"#,
        ),
        ("POST", "/job/example/11/stop", "200 OK", ""),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":false,"number":11,"result":"ABORTED"}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 6);
}

#[tokio::test]
async fn cancel_running_build_stops_promoted_build_on_500_queue_race() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":false}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "500 Internal Server Error", ""),
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"executable":{"number":11}}"#,
        ),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":true,"number":11}"#,
        ),
        ("POST", "/job/example/11/stop", "200 OK", ""),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":false,"number":11,"result":"ABORTED"}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 6);
}

#[tokio::test]
async fn cancel_running_build_fails_when_500_persists_while_still_queued() {
    let mut config = fast_cancel_config();
    config.max_attempts = 2;
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":true}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "500 Internal Server Error", ""),
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":true}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "500 Internal Server Error", ""),
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":true}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, config).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Failed);
    assert_eq!(seen.len(), 5);
}

#[tokio::test]
async fn cancel_running_build_confirms_204_when_queue_evicted_and_no_matching_build() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":true}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "204 No Content", ""),
        ("GET", "/queue/item/99/api/json", "404 Not Found", ""),
        (
            "GET",
            "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}",
            "200 OK",
            r#"{"builds":[{"number":10,"queueId":88,"building":true,"result":null}]}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_redirect_to_login_html_is_not_confirmation() {
    let q = "/queue/item/99/api/json";
    let b = "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}";
    let (url, server) = start_mock_server(vec![
        ("GET", q, "200 OK", r#"{"id":99}"#),
        ("POST", "/queue/cancelItem?id=99", "302 Found\r\nLocation: /login", ""),
        ("GET", q, "404 Not Found", ""),
        ("GET", b, "200 OK", r#"{"builds":[]}"#),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", "/queue/item/99/").await;
    let mut config = fast_cancel_config();
    config.unknown_max_attempts = 1;
    let outcome = run_cancel_for_snapshot(client, config).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_redirect_to_other_cancel_item_204_is_not_confirmation() {
    let q = "/queue/item/99/api/json";
    let b = "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}";
    let (url, server) = start_mock_server(vec![
        ("GET", q, "200 OK", r#"{"id":99}"#),
        (
            "POST",
            "/queue/cancelItem?id=99",
            "302 Found\r\nLocation: /queue/cancelItem?id=888",
            "",
        ),
        ("GET", q, "404 Not Found", ""),
        ("GET", b, "200 OK", r#"{"builds":[]}"#),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", "/queue/item/99/").await;
    let mut config = fast_cancel_config();
    config.unknown_max_attempts = 1;
    let outcome = run_cancel_for_snapshot(client, config).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_queue_redirect_still_confirms_via_cancelled_true() {
    let (url, server) = start_mock_server(vec![
        ("GET", "/queue/item/99/api/json", "200 OK", r#"{"id":99}"#),
        ("POST", "/queue/cancelItem?id=99", "302 Found\r\nLocation: /", ""),
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"cancelled":true}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", "/queue/item/99/").await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_stop_redirect_confirms_aborted() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":true,"number":11}"#,
        ),
        (
            "POST",
            "/job/example/11/stop",
            "302 Found\r\nLocation: /job/example/11/",
            "",
        ),
        ("GET", "/job/example/11/", "200 OK", "<html>build page</html>"),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":false,"number":11,"result":"ABORTED"}"#,
        ),
    ])
    .await;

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
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_reports_unknown_when_404_cancel_and_404_queue_have_no_matching_build() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":true}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "404 Not Found", ""),
        ("GET", "/queue/item/99/api/json", "404 Not Found", ""),
        (
            "GET",
            "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}",
            "200 OK",
            r#"{"builds":[{"number":10,"queueId":88,"building":true,"result":null}]}"#,
        ),
        ("GET", "/queue/item/99/api/json", "404 Not Found", ""),
        (
            "GET",
            "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}",
            "200 OK",
            r#"{"builds":[{"number":10,"queueId":88,"building":true,"result":null}]}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(seen.len(), 6);
}

#[tokio::test]
async fn cancel_running_build_reports_unknown_when_initial_queue_query_returns_404() {
    let (url, server) = start_mock_server(vec![
        ("GET", "/queue/item/99/api/json", "404 Not Found", ""),
        (
            "GET",
            "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}",
            "200 OK",
            r#"{"builds":[{"number":10,"queueId":88,"building":true,"result":null}]}"#,
        ),
        ("GET", "/queue/item/99/api/json", "404 Not Found", ""),
        (
            "GET",
            "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}",
            "200 OK",
            r#"{"builds":[{"number":10,"queueId":88,"building":true,"result":null}]}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_uses_strict_queue_id_fallback_when_queue_item_404() {
    let (url, server) = start_mock_server(vec![
        ("GET", "/queue/item/99/api/json", "404 Not Found", ""),
        (
            "GET",
            "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}",
            "200 OK",
            r#"{"builds":[{"number":12,"queueId":100,"building":true,"result":null},{"number":11,"queueId":99,"building":true,"result":null},{"number":10,"queueId":88,"building":true,"result":null}]}"#,
        ),
        ("POST", "/job/example/11/stop", "200 OK", ""),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":false,"number":11,"result":"ABORTED"}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_distinguishes_natural_success_from_cancellation() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":false}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "404 Not Found", ""),
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"executable":{"number":11}}"#,
        ),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":false,"number":11,"result":"SUCCESS"}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::AlreadyCompleted);
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn cancel_running_build_stops_immediately_on_permission_denied() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":true}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "403 Forbidden", ""),
        ("GET", "/crumbIssuer/api/json", "404 Not Found", ""),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::PermissionDenied);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_retries_with_csrf_crumb_on_403() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"blocked":true}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "403 Forbidden", ""),
        (
            "GET",
            "/crumbIssuer/api/json",
            "200 OK",
            r#"{"crumbRequestField":"Jenkins-Crumb","crumb":"abc123"}"#,
        ),
        ("POST", "/queue/cancelItem?id=99", "204 No Content", ""),
        (
            "GET",
            "/queue/item/99/api/json",
            "200 OK",
            r#"{"id":99,"cancelled":true}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 5);
    assert_eq!(seen[3].method, "POST");
    assert_eq!(seen[3].path, "/queue/cancelItem?id=99");
    assert_eq!(seen[3].headers.get("jenkins-crumb").map(String::as_str), Some("abc123"));
}

#[tokio::test]
async fn cancel_running_build_handles_transient_api_failures_with_bounded_retries() {
    let mut config = fast_cancel_config();
    config.max_attempts = 2;
    let (url, server) = start_mock_server(vec![
        ("GET", "/queue/item/99/api/json", "503 Service Unavailable", ""),
        ("GET", "/queue/item/99/api/json", "503 Service Unavailable", ""),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", &format!("{url}/queue/item/99/")).await;
    let outcome = run_cancel_for_snapshot(client, config).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Failed);
    assert_eq!(seen.len(), 2);
}

#[tokio::test]
async fn cancel_running_build_last_queue_attempt_races_into_build_still_stops_build() {
    let q = "/queue/item/99/api/json";
    let (url, server) = start_mock_server(vec![
        ("GET", q, "503 Service Unavailable", ""),
        ("GET", q, "503 Service Unavailable", ""),
        ("GET", q, "503 Service Unavailable", ""),
        ("GET", q, "200 OK", r#"{"id":99}"#),
        ("POST", "/queue/cancelItem?id=99", "500 Internal Server Error", ""),
        ("GET", q, "200 OK", r#"{"id":99,"executable":{"number":11}}"#),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"number":11,"building":true}"#,
        ),
        ("POST", "/job/example/11/stop", "200 OK", ""),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"number":11,"building":false,"result":"ABORTED"}"#,
        ),
    ])
    .await;

    let client = client_in_queue(&url, "/job/example", "/queue/item/99/").await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 9);
}

#[tokio::test]
async fn cancel_running_build_bounds_retries_on_same_running_build() {
    let mut config = fast_cancel_config();
    config.max_attempts = 2;
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":true,"number":11}"#,
        ),
        ("POST", "/job/example/11/stop", "200 OK", ""),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":true,"number":11}"#,
        ),
        ("POST", "/job/example/11/stop", "200 OK", ""),
        (
            "GET",
            "/job/example/11/api/json",
            "200 OK",
            r#"{"building":true,"number":11}"#,
        ),
    ])
    .await;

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
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Failed);
    assert_eq!(seen.len(), 5);
}

#[tokio::test]
async fn cancel_running_build_works_with_context_path_and_relative_location() {
    let (url, server) = start_mock_server(vec![
        (
            "GET",
            "/jenkins/queue/item/42/api/json",
            "200 OK",
            r#"{"id":42,"blocked":true}"#,
        ),
        ("POST", "/jenkins/queue/cancelItem?id=42", "204 No Content", ""),
        (
            "GET",
            "/jenkins/queue/item/42/api/json",
            "200 OK",
            r#"{"id":42,"cancelled":true}"#,
        ),
    ])
    .await;

    let base_url = format!("{url}/jenkins");
    let client = client_in_queue(&base_url, "/job/example", "/jenkins/queue/item/42/").await;
    let outcome = run_cancel_for_snapshot(client, fast_cancel_config()).await;
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_uses_fixed_target_snapshot_even_if_shared_target_changes() {
    let (url, server) = start_mock_server(vec![
        ("GET", "/job/A/1/api/json", "200 OK", r#"{"building":true,"number":1}"#),
        ("POST", "/job/A/1/stop", "200 OK", ""),
        (
            "GET",
            "/job/A/1/api/json",
            "200 OK",
            r#"{"building":false,"number":1,"result":"ABORTED"}"#,
        ),
    ])
    .await;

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
    let seen = timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn cancel_running_build_does_not_send_stop_after_slow_query_exceeds_deadline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = client_in_queue(&url, "/job/example", "/queue/item/99/").await;
    let mut config = fast_cancel_config();
    config.max_wait = Duration::from_millis(60);
    config.request_timeout = Duration::from_millis(500);

    let run = run_cancel_for_snapshot(client, config);
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0; 4096];
        let len = stream.read(&mut buf).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&buf[..len]).lines().next(),
            Some("GET /queue/item/99/api/json HTTP/1.1")
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        let body = r#"{"id":99}"#;
        let _ = stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await;
        if let Ok(Ok((mut next, _))) = timeout(Duration::from_millis(120), listener.accept()).await {
            let n = next.read(&mut buf).await.unwrap();
            return Some(String::from_utf8_lossy(&buf[..n]).lines().next().unwrap().to_string());
        }
        None
    };

    let (outcome, late_request) = timeout(Duration::from_secs(2), async { tokio::join!(run, server) })
        .await
        .unwrap();
    assert_eq!(outcome, CancelOutcome::Failed);
    assert_eq!(late_request, None);
}

#[tokio::test]
async fn cancel_running_build_reports_unknown_when_in_flight_stop_exceeds_deadline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = client_in_queue(&url, "/job/example", "/queue/item/99/").await;
    let mut config = fast_cancel_config();
    config.max_wait = Duration::from_millis(80);
    config.request_timeout = Duration::from_millis(500);

    let run = run_cancel_for_snapshot(client, config);
    let server = async {
        let mut buf = [0; 4096];
        // 1. Fast queue GET -> Queued
        let (mut stream, _) = listener.accept().await.unwrap();
        let len = stream.read(&mut buf).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&buf[..len]).lines().next(),
            Some("GET /queue/item/99/api/json HTTP/1.1")
        );
        let body = r#"{"id":99}"#;
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        // 2. Slow stop POST that exceeds max_wait
        let (mut stream, _) = listener.accept().await.unwrap();
        let len = stream.read(&mut buf).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&buf[..len]).lines().next(),
            Some("POST /queue/cancelItem?id=99 HTTP/1.1")
        );
        tokio::time::sleep(Duration::from_millis(180)).await;
        let _ = stream
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;

        // 3. No further request may be sent after deadline
        if let Ok(Ok((mut next, _))) = timeout(Duration::from_millis(120), listener.accept()).await {
            let n = next.read(&mut buf).await.unwrap();
            return Some(String::from_utf8_lossy(&buf[..n]).lines().next().unwrap().to_string());
        }
        None
    };

    let (outcome, late_request) = timeout(Duration::from_secs(2), async { tokio::join!(run, server) })
        .await
        .unwrap();
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(late_request, None);
}
