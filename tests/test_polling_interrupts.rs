mod common;

use common::fixtures::{QUEUE_99_API_PATH, QUEUE_99_CANCELLED_JSON};
use common::mock_jenkins::MockJenkinsServer;
use jenkins::jenkins::{client::JenkinsClient, Event};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn build_pause_waits_for_in_flight_output_and_resumes_polling() {
    let mut server = MockJenkinsServer::start().await;
    let client = JenkinsClient::new(server.url(), None, None, None, None);
    let build_url = format!("{}/job/example/1", server.url());
    let (sender, mut receiver) = mpsc::channel(8);
    let polling = tokio::spawn(async move { client.poll_build_status(&build_url, &mut receiver).await });

    let status = server.next_request().await;
    assert!(status.path.ends_with("/api/json"));
    let (acknowledged, mut paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    assert!(timeout(Duration::from_millis(100), &mut paused).await.is_err());
    status.respond_ok(r#"{"building":true}"#);
    let console = server.next_request().await;
    assert!(console.path.contains("/logText/progressiveHtml"));
    assert!(console.path.ends_with("start=0"));
    assert!(timeout(Duration::from_millis(100), &mut paused).await.is_err());
    console.respond_console("first log line\n", 10);
    timeout(Duration::from_millis(250), paused).await.unwrap().unwrap();

    server.expect_no_request(Duration::from_millis(800)).await;
    sender.send(Event::ResumeSpinner).await.unwrap();
    server
        .next_request()
        .await
        .respond_ok(r#"{"building":false,"result":"SUCCESS"}"#);
    let remaining_console = server.next_request().await;
    assert!(remaining_console.path.ends_with("start=10"));
    remaining_console.respond_console("final log line\n", 10);
    timeout(Duration::from_secs(3), polling)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn queue_pause_stays_paused_until_explicit_resume() {
    let mut server = MockJenkinsServer::start().await;
    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url()));
    let queue_url = format!("{}/queue/item/1", server.url());
    let (sender, mut receiver) = mpsc::channel(8);
    let (acknowledged, paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    let polling = tokio::spawn(async move { client.poll_queue_item(&queue_url, &mut receiver).await });
    timeout(Duration::from_secs(2), paused).await.unwrap().unwrap();
    server.expect_no_request(Duration::from_millis(2100)).await;
    sender.send(Event::ResumeSpinner).await.unwrap();
    server.next_request().await.respond_ok(r#"{"executable":{"number":1}}"#);
    let url = timeout(Duration::from_secs(3), polling)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(url, format!("{}/job/example/1", server.url()));
}

#[tokio::test]
async fn retry_pause_waits_for_resume_and_allows_cancellation() {
    let mut server = MockJenkinsServer::start().await;
    let client = JenkinsClient::new(server.url(), None, None, None, None);
    let build_url = format!("{}/job/example/1", server.url());
    let (sender, mut receiver) = mpsc::channel(8);
    let polling = tokio::spawn(async move { client.poll_build_status(&build_url, &mut receiver).await });
    let status = server.next_request().await;
    let (acknowledged, paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    status.respond_ok("invalid JSON");
    timeout(Duration::from_secs(3), paused).await.unwrap().unwrap();
    server.expect_no_request(Duration::from_millis(1100)).await;
    sender.send(Event::CancelPolling).await.unwrap();
    let error = timeout(Duration::from_secs(3), polling)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("cancelled!"));
}

#[tokio::test]
async fn poll_queue_item_exits_when_queue_item_is_cancelled_externally() {
    let mut server = MockJenkinsServer::start().await;
    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url()));
    let queue_url = format!("{}/queue/item/99/", server.url());
    let (_sender, mut receiver) = mpsc::channel(8);
    let polling = tokio::spawn(async move { client.poll_queue_item(&queue_url, &mut receiver).await });

    let req = server.next_request().await;
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, QUEUE_99_API_PATH);
    req.respond_ok(QUEUE_99_CANCELLED_JSON);

    let err = timeout(Duration::from_secs(3), polling)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(err.to_string().contains("queue item cancelled"));
}
