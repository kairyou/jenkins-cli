mod common;

use common::fixtures::{
    BUILDS_OTHER_QUEUE_88_JSON, BUILD_11_API_PATH, BUILD_11_RUNNING_JSON, BUILD_11_STOP_PATH, EXAMPLE_BUILDS_TREE_PATH,
    QUEUE_99_API_PATH, QUEUE_99_BLOCKED_BY_10_JSON, QUEUE_99_CANCELLED_JSON, QUEUE_99_CANCEL_PATH,
};
use common::mock_jenkins::{ExpectedExchange, MockJenkinsServer, MockResponse, ScriptedJenkinsServer};
use jenkins::jenkins::{client::JenkinsClient, Event};
use jenkins::models::CookieRefreshConfig;
use std::collections::HashMap;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn cancellation_checks_and_stops_only_the_polled_build() {
    let mut server = MockJenkinsServer::start().await;
    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url()));
    let client = std::sync::Arc::new(client);
    let build_url = format!("{}/job/example/1", server.url());
    let (sender, mut receiver) = mpsc::channel(8);
    let (acknowledged, paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    let polling_client = client.clone();
    let polling = tokio::spawn(async move { polling_client.poll_build_status(&build_url, &mut receiver).await });
    timeout(Duration::from_secs(2), paused).await.unwrap().unwrap();

    // Even when lastBuild could now refer to a newer run, query the original run.
    let status_client = client.clone();
    let status = tokio::spawn(async move { status_client.is_building().await });
    let request = server.next_request().await;
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/job/example/1/api/json");
    request.respond_ok(r#"{"building":false,"number":1,"result":"SUCCESS"}"#);
    let status = status.await.unwrap().unwrap();
    assert!(!status.building);
    assert_eq!(status.id, Some(1));

    // Stop and verification requests must also retain the original run's URL.
    let stop_client = client.clone();
    let stop = tokio::spawn(async move { stop_client.cancel_build(None).await });
    let request = server.next_request().await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/job/example/1/stop");
    request.respond_ok("");
    stop.await.unwrap().unwrap();
    sender.send(Event::CancelPolling).await.unwrap();
    assert!(polling.await.unwrap().is_err());
}

#[tokio::test]
async fn queue_cancellation_cancels_only_the_queued_item_not_running_build() {
    let mut server = MockJenkinsServer::start().await;
    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url()));
    let client = std::sync::Arc::new(client);
    let queue_url = format!("{}/queue/item/99/", server.url());
    let (sender, mut receiver) = mpsc::channel(8);
    let (acknowledged, paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    let polling_client = client.clone();
    let polling = tokio::spawn(async move { polling_client.poll_queue_item(&queue_url, &mut receiver).await });
    timeout(Duration::from_secs(2), paused).await.unwrap().unwrap();

    // While queued behind another terminal's build (#10), is_building must inspect only our queue item.
    let status_client = client.clone();
    let status = tokio::spawn(async move { status_client.is_building().await });
    let request = server.next_request().await;
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, QUEUE_99_API_PATH);
    request.respond_ok(QUEUE_99_BLOCKED_BY_10_JSON);
    let status = status.await.unwrap().unwrap();
    assert!(!status.building);
    assert!(status.in_queue);
    assert_eq!(status.id, None);

    // Cancelling must target /queue/cancelItem?id=99, never /job/example/10/stop or lastBuild/stop.
    let stop_client = client.clone();
    let stop = tokio::spawn(async move { stop_client.cancel_build(None).await });
    let request = server.next_request().await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, QUEUE_99_CANCEL_PATH);
    request.respond(MockResponse::no_content());
    stop.await.unwrap().unwrap();

    // Verification sees cancelled=true and reports neither building nor queued.
    let verify_client = client.clone();
    let verify = tokio::spawn(async move { verify_client.is_building().await });
    let request = server.next_request().await;
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, QUEUE_99_API_PATH);
    request.respond_ok(QUEUE_99_CANCELLED_JSON);
    let status = verify.await.unwrap().unwrap();
    assert!(!status.building);
    assert!(!status.in_queue);

    sender.send(Event::CancelPolling).await.unwrap();
    assert!(polling.await.unwrap().is_err());
}

#[tokio::test]
async fn queue_cancellation_promotes_and_stops_only_its_own_build_if_already_started() {
    let mut server = MockJenkinsServer::start().await;
    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url()));
    let client = std::sync::Arc::new(client);
    let queue_url = format!("{}/queue/item/99/", server.url());
    let (sender, mut receiver) = mpsc::channel(8);
    let (acknowledged, paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    let polling_client = client.clone();
    let polling = tokio::spawn(async move { polling_client.poll_queue_item(&queue_url, &mut receiver).await });
    timeout(Duration::from_secs(2), paused).await.unwrap().unwrap();

    // If Jenkins already moved item 99 to build #11 before cancelItem arrived, 404/500 is uncertain (not Ok).
    let stop_client = client.clone();
    let stop = tokio::spawn(async move { stop_client.cancel_build(None).await });
    let request = server.next_request().await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, QUEUE_99_CANCEL_PATH);
    request.respond(MockResponse::status("500 Internal Server Error", ""));
    assert!(stop.await.unwrap().is_err());

    // Checking status discovers executable #11, promotes active target, and queries build #11.
    let status_client = client.clone();
    let status = tokio::spawn(async move { status_client.is_building().await });
    let queue_req = server.next_request().await;
    assert_eq!(queue_req.method, "GET");
    assert_eq!(queue_req.path, QUEUE_99_API_PATH);
    queue_req.respond_ok(r#"{"id":99,"executable":{"number":11,"url":"http://other-host/job/example/11/"}}"#);
    let build_req = server.next_request().await;
    assert_eq!(build_req.method, "GET");
    assert_eq!(build_req.path, BUILD_11_API_PATH);
    build_req.respond_ok(BUILD_11_RUNNING_JSON);
    let status = status.await.unwrap().unwrap();
    assert!(status.building);
    assert!(!status.in_queue);
    assert_eq!(status.id, Some(11));

    // Subsequent cancel stops only build #11.
    let stop_client = client.clone();
    let stop = tokio::spawn(async move { stop_client.cancel_build(status.id).await });
    let stop_req = server.next_request().await;
    assert_eq!(stop_req.method, "POST");
    assert_eq!(stop_req.path, BUILD_11_STOP_PATH);
    stop_req.respond_ok("");
    stop.await.unwrap().unwrap();

    sender.send(Event::CancelPolling).await.unwrap();
    assert!(polling.await.unwrap().is_err());
}

#[tokio::test]
async fn trigger_build_tracks_queue_item_before_polling_starts() {
    let mut server = MockJenkinsServer::start().await;
    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    let job_url = format!("{}/job/example", server.url());
    client.job_url = Some(job_url.clone());
    let client = std::sync::Arc::new(client);

    let trigger_client = client.clone();
    let trigger = tokio::spawn(async move { trigger_client.trigger_build(&job_url, HashMap::new()).await });
    let trigger_req = server.next_request().await;
    assert_eq!(trigger_req.method, "POST");
    assert_eq!(trigger_req.path, "/job/example/build");
    trigger_req.respond(MockResponse::created(format!("{}/queue/item/42/", server.url())));
    let location = trigger.await.unwrap().unwrap();
    assert_eq!(location, format!("{}/queue/item/42/", server.url()));

    let stop_client = client.clone();
    let stop = tokio::spawn(async move { stop_client.cancel_build(None).await });
    let cancel_req = server.next_request().await;
    assert_eq!(cancel_req.method, "POST");
    assert_eq!(cancel_req.path, "/queue/cancelItem?id=42");
    cancel_req.respond(MockResponse::no_content());
    stop.await.unwrap().unwrap();
}

#[tokio::test]
async fn trigger_build_with_context_path_and_relative_or_foreign_location_uses_configured_origin() {
    let mut server = MockJenkinsServer::start().await;
    let base_url = format!("{}/jenkins", server.url());
    let job_url = format!("{base_url}/job/example");
    let mut client = JenkinsClient::new(&base_url, Some("user:token"), None, None, None);
    client.job_url = Some(job_url.clone());
    let client = std::sync::Arc::new(client);

    for location in [
        "/jenkins/queue/item/42/",
        "/queue/item/42/?foo=bar",
        "queue/item/42/",
        "http://internal-jenkins.local:8080/jenkins/queue/item/42/",
    ] {
        let trigger_client = client.clone();
        let job_url_clone = job_url.clone();
        let trigger = tokio::spawn(async move { trigger_client.trigger_build(&job_url_clone, HashMap::new()).await });
        let trigger_req = server.next_request().await;
        assert_eq!(trigger_req.method, "POST");
        assert_eq!(trigger_req.path, "/jenkins/job/example/build");
        trigger_req.respond(MockResponse::created(location));
        trigger.await.unwrap().unwrap();

        let status_client = client.clone();
        let status = tokio::spawn(async move { status_client.is_building().await });
        let status_req = server.next_request().await;
        assert_eq!(status_req.method, "GET");
        assert_eq!(status_req.path, "/jenkins/queue/item/42/api/json");
        status_req.respond_ok(r#"{"id":42,"blocked":true}"#);
        let status = status.await.unwrap().unwrap();
        assert!(status.in_queue);

        let stop_client = client.clone();
        let stop = tokio::spawn(async move { stop_client.cancel_build(None).await });
        let cancel_req = server.next_request().await;
        assert_eq!(cancel_req.method, "POST");
        assert_eq!(cancel_req.path, "/jenkins/queue/cancelItem?id=42");
        cancel_req.respond(MockResponse::no_content());
        stop.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn queue_item_404_without_matching_queue_id_returns_error_not_completed() {
    let mut server = MockJenkinsServer::start().await;
    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url()));
    let client = std::sync::Arc::new(client);
    let queue_url = format!("{}/queue/item/99/", server.url());
    let (sender, mut receiver) = mpsc::channel(8);
    let (acknowledged, paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    let polling_client = client.clone();
    let polling = tokio::spawn(async move { polling_client.poll_queue_item(&queue_url, &mut receiver).await });
    timeout(Duration::from_secs(2), paused).await.unwrap().unwrap();

    let status_client = client.clone();
    let status = tokio::spawn(async move { status_client.is_building().await });
    let queue_req = server.next_request().await;
    assert_eq!(queue_req.path, QUEUE_99_API_PATH);
    queue_req.respond(MockResponse::status("404 Not Found", ""));
    let builds_req = server.next_request().await;
    assert_eq!(builds_req.path, EXAMPLE_BUILDS_TREE_PATH);
    builds_req.respond_ok(BUILDS_OTHER_QUEUE_88_JSON);
    assert!(status.await.unwrap().is_err());

    sender.send(Event::CancelPolling).await.unwrap();
    assert!(polling.await.unwrap().is_err());
}

#[tokio::test]
async fn is_building_and_cancel_build_return_error_without_network_when_no_target_or_job_url() {
    let mut server = MockJenkinsServer::start().await;
    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        ..Default::default()
    };

    for job_url in [None, Some(""), Some("   ")] {
        let mut client = JenkinsClient::new(server.url(), None, None, Some(refresh_config.clone()), None);
        client.job_url = job_url.map(str::to_string);

        let status_err = client
            .is_building()
            .await
            .err()
            .expect("is_building should error when no active target or job_url is configured");
        assert!(
            status_err.to_string().contains("job_url"),
            "unexpected error: {status_err}"
        );

        let cancel_none_err = client
            .cancel_build(None)
            .await
            .expect_err("cancel_build(None) should error when no active target or job_url is configured");
        assert!(
            cancel_none_err.to_string().contains("job_url"),
            "unexpected error: {cancel_none_err}"
        );

        let cancel_num_err = client
            .cancel_build(Some(11))
            .await
            .expect_err("cancel_build(Some(11)) should error when no active target or job_url is configured");
        assert!(
            cancel_num_err.to_string().contains("job_url"),
            "unexpected error: {cancel_num_err}"
        );
    }

    // Must not issue any API request or trigger cookie refresh.
    server.expect_no_request(Duration::from_millis(80)).await;
}

#[tokio::test]
async fn active_target_takes_priority_in_is_building_and_cancel_build_even_without_job_url() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("POST", "/job/example/build", MockResponse::created("/queue/item/42/")),
        ExpectedExchange::new(
            "GET",
            "/queue/item/42/api/json",
            MockResponse::ok(r#"{"id":42,"blocked":true}"#),
        ),
        ExpectedExchange::new("POST", "/queue/cancelItem?id=42", MockResponse::no_content()),
    ])
    .await;

    let client = JenkinsClient::new(server.url(), None, None, None, None);
    assert!(client.job_url.is_none());

    let job_url = format!("{}/job/example", server.url());
    client.trigger_build(&job_url, HashMap::new()).await.unwrap();
    assert!(client.job_url.is_none());

    let status = client.is_building().await.unwrap();
    assert!(status.in_queue);
    client.cancel_build(None).await.unwrap();

    server.finish().await;
}

#[tokio::test]
async fn legacy_cancel_build_with_job_url_supports_explicit_number_and_last_build() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("POST", "/job/example/11/stop", MockResponse::ok("")),
        ExpectedExchange::new("POST", "/job/example/lastBuild/stop", MockResponse::ok("")),
    ])
    .await;

    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url()));

    client.cancel_build(Some(11)).await.unwrap();
    client.cancel_build(None).await.unwrap();

    server.finish().await;
}
