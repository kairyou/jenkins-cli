use jenkins::jenkins::{client::JenkinsClient, Event};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, Duration};

#[derive(Debug)]
struct Response {
    status: &'static str,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn ok(body: impl Into<String>) -> Self {
        Self {
            status: "200 OK",
            headers: vec![("X-Text-Size".into(), "10".into())],
            body: body.into(),
        }
    }

    fn status(status: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    fn created(location: impl Into<String>) -> Self {
        Self {
            status: "201 Created",
            headers: vec![("Location".into(), location.into())],
            body: String::new(),
        }
    }
}

struct Request {
    method: String,
    path: String,
    response: oneshot::Sender<Response>,
}

impl Request {
    fn send_ok(self, body: impl Into<String>) {
        self.response.send(Response::ok(body)).unwrap();
    }

    fn send(self, response: Response) {
        self.response.send(response).unwrap();
    }
}

struct Server {
    url: String,
    requests: mpsc::Receiver<Request>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (requests, receiver) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let requests = requests.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buffer = [0; 1024];
                    while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                        let count = socket.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..count]);
                    }
                    let header_text = String::from_utf8_lossy(&bytes);
                    let mut parts = header_text.split_whitespace();
                    let method = parts.next().unwrap().to_string();
                    let path = parts.next().unwrap().to_string();
                    let (response, reply) = oneshot::channel();
                    requests.send(Request { method, path, response }).await.unwrap();
                    let reply = reply.await.unwrap();
                    let mut raw = format!(
                        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        reply.status,
                        reply.body.len()
                    );
                    for (name, value) in reply.headers {
                        raw.push_str(&format!("{name}: {value}\r\n"));
                    }
                    raw.push_str("\r\n");
                    raw.push_str(&reply.body);
                    socket.write_all(raw.as_bytes()).await.unwrap();
                });
            }
        });
        Self {
            url,
            requests: receiver,
            task,
        }
    }

    async fn next_request(&mut self) -> Request {
        timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .unwrap()
            .unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn build_pause_waits_for_in_flight_output_and_resumes_polling() {
    let mut server = Server::new().await;
    let client = JenkinsClient::new(&server.url, None, None, None, None);
    let build_url = format!("{}/job/example/1", server.url);
    let (sender, mut receiver) = mpsc::channel(8);
    let polling = tokio::spawn(async move { client.poll_build_status(&build_url, &mut receiver).await });

    let status = server.next_request().await;
    assert!(status.path.ends_with("/api/json"));
    let (acknowledged, mut paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    assert!(timeout(Duration::from_millis(100), &mut paused).await.is_err());
    status.send_ok(r#"{"building":true}"#);
    let console = server.next_request().await;
    assert!(console.path.contains("/logText/progressiveHtml"));
    assert!(console.path.ends_with("start=0"));
    assert!(timeout(Duration::from_millis(100), &mut paused).await.is_err());
    console.send_ok("first log line\n");
    timeout(Duration::from_millis(250), paused).await.unwrap().unwrap();

    assert!(timeout(Duration::from_millis(800), server.requests.recv())
        .await
        .is_err());
    sender.send(Event::ResumeSpinner).await.unwrap();
    server
        .next_request()
        .await
        .send_ok(r#"{"building":false,"result":"SUCCESS"}"#);
    let remaining_console = server.next_request().await;
    assert!(remaining_console.path.ends_with("start=10"));
    remaining_console.send_ok("final log line\n");
    timeout(Duration::from_secs(3), polling)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn queue_pause_stays_paused_until_explicit_resume() {
    let mut server = Server::new().await;
    let mut client = JenkinsClient::new(&server.url, None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url));
    let queue_url = format!("{}/queue/item/1", server.url);
    let (sender, mut receiver) = mpsc::channel(8);
    let (acknowledged, paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    let polling = tokio::spawn(async move { client.poll_queue_item(&queue_url, &mut receiver).await });
    timeout(Duration::from_secs(2), paused).await.unwrap().unwrap();
    assert!(timeout(Duration::from_millis(2100), server.requests.recv())
        .await
        .is_err());
    sender.send(Event::ResumeSpinner).await.unwrap();
    server.next_request().await.send_ok(r#"{"executable":{"number":1}}"#);
    let url = timeout(Duration::from_secs(3), polling)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(url, format!("{}/job/example/1", server.url));
}

#[tokio::test]
async fn retry_pause_waits_for_resume_and_allows_cancellation() {
    let mut server = Server::new().await;
    let client = JenkinsClient::new(&server.url, None, None, None, None);
    let build_url = format!("{}/job/example/1", server.url);
    let (sender, mut receiver) = mpsc::channel(8);
    let polling = tokio::spawn(async move { client.poll_build_status(&build_url, &mut receiver).await });
    let status = server.next_request().await;
    let (acknowledged, paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    status.send_ok("invalid JSON");
    timeout(Duration::from_secs(3), paused).await.unwrap().unwrap();
    assert!(timeout(Duration::from_millis(1100), server.requests.recv())
        .await
        .is_err());
    sender.send(Event::CancelPolling).await.unwrap();
    let error = timeout(Duration::from_secs(3), polling)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("cancelled!"));
}

#[tokio::test]
async fn cancellation_checks_and_stops_only_the_polled_build() {
    let mut server = Server::new().await;
    let mut client = JenkinsClient::new(&server.url, None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url));
    let client = std::sync::Arc::new(client);
    let build_url = format!("{}/job/example/1", server.url);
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
    request.send_ok(r#"{"building":false,"number":1,"result":"SUCCESS"}"#);
    let status = status.await.unwrap().unwrap();
    assert!(!status.building);
    assert_eq!(status.id, Some(1));

    // Stop and verification requests must also retain the original run's URL.
    let stop_client = client.clone();
    let stop = tokio::spawn(async move { stop_client.cancel_build(None).await });
    let request = server.next_request().await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/job/example/1/stop");
    request.send_ok("");
    stop.await.unwrap().unwrap();
    sender.send(Event::CancelPolling).await.unwrap();
    assert!(polling.await.unwrap().is_err());
}

#[tokio::test]
async fn queue_cancellation_cancels_only_the_queued_item_not_running_build() {
    let mut server = Server::new().await;
    let mut client = JenkinsClient::new(&server.url, None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url));
    let client = std::sync::Arc::new(client);
    let queue_url = format!("{}/queue/item/99/", server.url);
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
    assert_eq!(request.path, "/queue/item/99/api/json");
    request.send_ok(r#"{"id":99,"blocked":true,"why":"Build #10 is already in progress"}"#);
    let status = status.await.unwrap().unwrap();
    assert!(!status.building);
    assert!(status.in_queue);
    assert_eq!(status.id, None);

    // Cancelling must target /queue/cancelItem?id=99, never /job/example/10/stop or lastBuild/stop.
    let stop_client = client.clone();
    let stop = tokio::spawn(async move { stop_client.cancel_build(None).await });
    let request = server.next_request().await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/queue/cancelItem?id=99");
    request.send(Response::status("204 No Content", ""));
    stop.await.unwrap().unwrap();

    // Verification sees cancelled=true and reports neither building nor queued.
    let verify_client = client.clone();
    let verify = tokio::spawn(async move { verify_client.is_building().await });
    let request = server.next_request().await;
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/queue/item/99/api/json");
    request.send_ok(r#"{"id":99,"cancelled":true}"#);
    let status = verify.await.unwrap().unwrap();
    assert!(!status.building);
    assert!(!status.in_queue);

    sender.send(Event::CancelPolling).await.unwrap();
    assert!(polling.await.unwrap().is_err());
}

#[tokio::test]
async fn queue_cancellation_promotes_and_stops_only_its_own_build_if_already_started() {
    let mut server = Server::new().await;
    let mut client = JenkinsClient::new(&server.url, None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url));
    let client = std::sync::Arc::new(client);
    let queue_url = format!("{}/queue/item/99/", server.url);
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
    assert_eq!(request.path, "/queue/cancelItem?id=99");
    request.send(Response::status("500 Internal Server Error", ""));
    assert!(stop.await.unwrap().is_err());

    // Checking status discovers executable #11, promotes active target, and queries build #11.
    let status_client = client.clone();
    let status = tokio::spawn(async move { status_client.is_building().await });
    let queue_req = server.next_request().await;
    assert_eq!(queue_req.method, "GET");
    assert_eq!(queue_req.path, "/queue/item/99/api/json");
    queue_req.send_ok(r#"{"id":99,"executable":{"number":11,"url":"http://other-host/job/example/11/"}}"#);
    let build_req = server.next_request().await;
    assert_eq!(build_req.method, "GET");
    assert_eq!(build_req.path, "/job/example/11/api/json");
    build_req.send_ok(r#"{"building":true,"number":11}"#);
    let status = status.await.unwrap().unwrap();
    assert!(status.building);
    assert!(!status.in_queue);
    assert_eq!(status.id, Some(11));

    // Subsequent cancel stops only build #11.
    let stop_client = client.clone();
    let stop = tokio::spawn(async move { stop_client.cancel_build(status.id).await });
    let stop_req = server.next_request().await;
    assert_eq!(stop_req.method, "POST");
    assert_eq!(stop_req.path, "/job/example/11/stop");
    stop_req.send_ok("");
    stop.await.unwrap().unwrap();

    sender.send(Event::CancelPolling).await.unwrap();
    assert!(polling.await.unwrap().is_err());
}

#[tokio::test]
async fn trigger_build_tracks_queue_item_before_polling_starts() {
    let mut server = Server::new().await;
    let mut client = JenkinsClient::new(&server.url, None, None, None, None);
    let job_url = format!("{}/job/example", server.url);
    client.job_url = Some(job_url.clone());
    let client = std::sync::Arc::new(client);

    let trigger_client = client.clone();
    let trigger = tokio::spawn(async move { trigger_client.trigger_build(&job_url, HashMap::new()).await });
    let trigger_req = server.next_request().await;
    assert_eq!(trigger_req.method, "POST");
    assert_eq!(trigger_req.path, "/job/example/build");
    trigger_req.send(Response::created(format!("{}/queue/item/42/", server.url)));
    let location = trigger.await.unwrap().unwrap();
    assert_eq!(location, format!("{}/queue/item/42/", server.url));

    let stop_client = client.clone();
    let stop = tokio::spawn(async move { stop_client.cancel_build(None).await });
    let cancel_req = server.next_request().await;
    assert_eq!(cancel_req.method, "POST");
    assert_eq!(cancel_req.path, "/queue/cancelItem?id=42");
    cancel_req.send(Response::status("204 No Content", ""));
    stop.await.unwrap().unwrap();
}

#[tokio::test]
async fn poll_queue_item_exits_when_queue_item_is_cancelled_externally() {
    let mut server = Server::new().await;
    let mut client = JenkinsClient::new(&server.url, None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url));
    let queue_url = format!("{}/queue/item/99/", server.url);
    let (_sender, mut receiver) = mpsc::channel(8);
    let polling = tokio::spawn(async move { client.poll_queue_item(&queue_url, &mut receiver).await });

    let req = server.next_request().await;
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, "/queue/item/99/api/json");
    req.send_ok(r#"{"id":99,"cancelled":true}"#);

    let err = timeout(Duration::from_secs(3), polling)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(err.to_string().contains("queue item cancelled"));
}

#[tokio::test]
async fn trigger_build_with_context_path_and_relative_or_foreign_location_uses_configured_origin() {
    let mut server = Server::new().await;
    let base_url = format!("{}/jenkins", server.url);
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
        trigger_req.send(Response::created(location));
        trigger.await.unwrap().unwrap();

        let status_client = client.clone();
        let status = tokio::spawn(async move { status_client.is_building().await });
        let status_req = server.next_request().await;
        assert_eq!(status_req.method, "GET");
        assert_eq!(status_req.path, "/jenkins/queue/item/42/api/json");
        status_req.send_ok(r#"{"id":42,"blocked":true}"#);
        let status = status.await.unwrap().unwrap();
        assert!(status.in_queue);

        let stop_client = client.clone();
        let stop = tokio::spawn(async move { stop_client.cancel_build(None).await });
        let cancel_req = server.next_request().await;
        assert_eq!(cancel_req.method, "POST");
        assert_eq!(cancel_req.path, "/jenkins/queue/cancelItem?id=42");
        cancel_req.send(Response::status("204 No Content", ""));
        stop.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn queue_item_404_without_matching_queue_id_returns_error_not_completed() {
    let mut server = Server::new().await;
    let mut client = JenkinsClient::new(&server.url, None, None, None, None);
    client.job_url = Some(format!("{}/job/example", server.url));
    let client = std::sync::Arc::new(client);
    let queue_url = format!("{}/queue/item/99/", server.url);
    let (sender, mut receiver) = mpsc::channel(8);
    let (acknowledged, paused) = oneshot::channel();
    sender.send(Event::StopSpinner(acknowledged)).await.unwrap();
    let polling_client = client.clone();
    let polling = tokio::spawn(async move { polling_client.poll_queue_item(&queue_url, &mut receiver).await });
    timeout(Duration::from_secs(2), paused).await.unwrap().unwrap();

    let status_client = client.clone();
    let status = tokio::spawn(async move { status_client.is_building().await });
    let queue_req = server.next_request().await;
    assert_eq!(queue_req.path, "/queue/item/99/api/json");
    queue_req.send(Response::status("404 Not Found", ""));
    let builds_req = server.next_request().await;
    assert_eq!(
        builds_req.path,
        "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}"
    );
    builds_req.send_ok(r#"{"builds":[{"number":10,"queueId":88,"building":true,"result":null}]}"#);
    assert!(status.await.unwrap().is_err());

    sender.send(Event::CancelPolling).await.unwrap();
    assert!(polling.await.unwrap().is_err());
}
