#![allow(dead_code)]

use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, Duration};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct MockResponse {
    pub status: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub delay: Option<Duration>,
}

impl MockResponse {
    pub fn ok(body: impl Into<String>) -> Self {
        Self::status("200 OK", body)
    }

    pub fn ok_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            status: "200 OK".to_string(),
            headers: Vec::new(),
            body: bytes.into(),
            delay: None,
        }
    }

    pub fn console(body: impl Into<String>, text_size: usize) -> Self {
        Self::ok(body).with_header("X-Text-Size", text_size.to_string())
    }

    pub fn no_content() -> Self {
        Self::status("204 No Content", "")
    }

    pub fn status(status: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            headers: Vec::new(),
            body: body.into().into_bytes(),
            delay: None,
        }
    }

    pub fn created(location: impl Into<String>) -> Self {
        Self::status("201 Created", "").with_header("Location", location)
    }

    pub fn redirect(location: impl Into<String>) -> Self {
        Self::status("302 Found", "").with_header("Location", location)
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }
}

#[derive(Debug, Clone)]
pub struct CapturedRequest {
    pub method: String,
    pub path: String,
    pub request_line: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl CapturedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

pub struct IncomingRequest {
    pub method: String,
    pub path: String,
    pub request_line: String,
    pub headers: HashMap<String, String>,
    pub body: String,
    response: oneshot::Sender<MockResponse>,
}

impl IncomingRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    pub fn respond(self, response: MockResponse) {
        let _ = self.response.send(response);
    }

    pub fn respond_ok(self, body: impl Into<String>) {
        self.respond(MockResponse::ok(body));
    }

    pub fn respond_console(self, body: impl Into<String>, text_size: usize) {
        self.respond(MockResponse::console(body, text_size));
    }
}

pub fn parse_http_request_head(bytes: &[u8]) -> Option<CapturedRequest> {
    let header_end = bytes.windows(4).position(|part| part == b"\r\n\r\n")?;
    let text = String::from_utf8_lossy(&bytes[..header_end]);
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Some(CapturedRequest {
        method,
        path,
        request_line,
        headers,
        body: String::new(),
    })
}

fn parse_content_length(captured: &CapturedRequest) -> Option<usize> {
    match captured.header("content-length") {
        None => Some(0),
        Some(raw) => raw.trim().parse::<usize>().ok(),
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<CapturedRequest> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 2048];
    let header_end = loop {
        if let Some(pos) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break pos;
        }
        let count = stream.read(&mut buffer).await.ok()?;
        if count == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..count]);
    };
    let mut captured = parse_http_request_head(&bytes)?;
    let body_len = parse_content_length(&captured)?;
    let body_start = header_end + 4;
    let total_len = body_start.checked_add(body_len)?;
    while bytes.len() < total_len {
        let count = stream.read(&mut buffer).await.ok()?;
        if count == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    captured.body = String::from_utf8_lossy(&bytes[body_start..total_len]).into_owned();
    Some(captured)
}

async fn write_http_response(stream: &mut TcpStream, response: &MockResponse) {
    if let Some(delay) = response.delay {
        tokio::time::sleep(delay).await;
    }
    let body_bytes = response.body.as_slice();
    let has_content_length = response
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    let mut head = if has_content_length {
        format!("HTTP/1.1 {}\r\nConnection: close\r\n", response.status)
    } else {
        format!(
            "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            response.status,
            body_bytes.len()
        )
    };
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let mut raw = head.into_bytes();
    raw.extend_from_slice(body_bytes);
    let _ = stream.write_all(&raw).await;
}

/// Interactive mock Jenkins HTTP server for tests that control request/response timing step by step.
pub struct MockJenkinsServer {
    url: String,
    requests: mpsc::Receiver<IncomingRequest>,
    task: tokio::task::JoinHandle<()>,
    connection_handles: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl MockJenkinsServer {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (requests_tx, requests_rx) = mpsc::channel(16);
        let connection_handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::<tokio::task::AbortHandle>::new()));
        let handles_for_accept = connection_handles.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let requests_tx = requests_tx.clone();
                let conn = tokio::spawn(async move {
                    let Ok(Some(captured)) = timeout(DEFAULT_TIMEOUT, read_http_request(&mut socket)).await else {
                        return;
                    };
                    let (response_tx, response_rx) = oneshot::channel();
                    let incoming = IncomingRequest {
                        method: captured.method,
                        path: captured.path,
                        request_line: captured.request_line,
                        headers: captured.headers,
                        body: captured.body,
                        response: response_tx,
                    };
                    if requests_tx.send(incoming).await.is_err() {
                        return;
                    }
                    if let Ok(reply) = response_rx.await {
                        write_http_response(&mut socket, &reply).await;
                    }
                });
                let mut guard = handles_for_accept.lock().unwrap_or_else(|error| error.into_inner());
                guard.retain(|handle| !handle.is_finished());
                guard.push(conn.abort_handle());
            }
        });
        Self {
            url,
            requests: requests_rx,
            task,
            connection_handles,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn next_request(&mut self) -> IncomingRequest {
        self.next_request_within(DEFAULT_TIMEOUT).await
    }

    pub async fn next_request_within(&mut self, wait: Duration) -> IncomingRequest {
        timeout(wait, self.requests.recv())
            .await
            .expect("timed out waiting for mock Jenkins request")
            .expect("mock Jenkins server stopped unexpectedly")
    }

    pub async fn try_next_request(&mut self, wait: Duration) -> Option<IncomingRequest> {
        match timeout(wait, self.requests.recv()).await {
            Ok(Some(req)) => Some(req),
            Ok(None) => panic!("mock Jenkins server stopped unexpectedly while waiting for request"),
            Err(_) => None,
        }
    }

    pub async fn expect_no_request(&mut self, wait: Duration) {
        if let Some(unexpected) = self.try_next_request(wait).await {
            panic!("unexpected request received: {}", unexpected.request_line);
        }
    }
}

impl Drop for MockJenkinsServer {
    fn drop(&mut self) {
        self.task.abort();
        let mut guard = self
            .connection_handles
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for handle in guard.drain(..) {
            handle.abort();
        }
    }
}

#[derive(Debug, Clone)]
enum PathMatch {
    Exact(String),
    Prefix(String),
}

impl PathMatch {
    fn assert_matches(&self, actual: &str) {
        match self {
            PathMatch::Exact(expected) => assert_eq!(actual, expected),
            PathMatch::Prefix(prefix) => {
                assert!(
                    actual.starts_with(prefix),
                    "expected request path starting with '{prefix}', got '{actual}'"
                );
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExpectedExchange {
    method: String,
    path: PathMatch,
    expected_headers: Vec<(String, String)>,
    response: MockResponse,
}

impl ExpectedExchange {
    pub fn new(method: impl Into<String>, path: impl Into<String>, response: MockResponse) -> Self {
        Self {
            method: method.into(),
            path: PathMatch::Exact(path.into()),
            expected_headers: Vec::new(),
            response,
        }
    }

    pub fn with_path_prefix(method: impl Into<String>, path_prefix: impl Into<String>, response: MockResponse) -> Self {
        Self {
            method: method.into(),
            path: PathMatch::Prefix(path_prefix.into()),
            expected_headers: Vec::new(),
            response,
        }
    }

    pub fn expect_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.expected_headers.push((name.into(), value.into()));
        self
    }
}

/// Ordered scripted mock Jenkins server that validates every expected request and fails the test on mismatch.
pub struct ScriptedJenkinsServer {
    url: String,
    task: Option<tokio::task::JoinHandle<Vec<CapturedRequest>>>,
}

impl ScriptedJenkinsServer {
    pub async fn start(exchanges: Vec<ExpectedExchange>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut seen = Vec::with_capacity(exchanges.len());
            for exchange in exchanges {
                let (mut socket, _) = timeout(DEFAULT_TIMEOUT, listener.accept())
                    .await
                    .expect("timed out waiting for expected mock Jenkins request")
                    .unwrap();
                let captured = timeout(DEFAULT_TIMEOUT, read_http_request(&mut socket))
                    .await
                    .expect("timed out reading mock Jenkins request")
                    .expect("connection closed before complete HTTP request was received");
                assert_eq!(captured.method, exchange.method);
                exchange.path.assert_matches(&captured.path);
                for (name, expected_value) in &exchange.expected_headers {
                    assert_eq!(
                        captured.header(name),
                        Some(expected_value.as_str()),
                        "header '{name}' mismatch on {} {}",
                        captured.method,
                        captured.path
                    );
                }
                write_http_response(&mut socket, &exchange.response).await;
                seen.push(captured);
            }
            seen
        });
        Self { url, task: Some(task) }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn finish(self) -> Vec<CapturedRequest> {
        self.finish_within(DEFAULT_TIMEOUT).await
    }

    pub async fn finish_within(mut self, wait: Duration) -> Vec<CapturedRequest> {
        let handle = self.task.as_mut().expect("scripted server already finished");
        let result = timeout(wait, handle)
            .await
            .expect("timed out waiting for scripted mock Jenkins server to finish");
        self.task = None;
        result.expect("mock Jenkins server task failed an assertion")
    }
}

impl Drop for ScriptedJenkinsServer {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}
