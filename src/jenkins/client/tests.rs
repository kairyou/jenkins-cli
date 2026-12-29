use super::{build_matches_upstream, BuildIdentity};
use serde_json::json;

#[test]
fn build_matches_upstream_by_number_and_url() {
    let upstream = BuildIdentity {
        number: 123,
        upstream_url: "job/forder-test/job/main".to_string(),
    };
    let build = json!({
        "actions": [
            {
                "causes": [
                    {
                        "upstreamBuild": 123,
                        "upstreamUrl": "job/forder-test/job/main/"
                    }
                ]
            }
        ]
    });

    assert!(build_matches_upstream(&build, &upstream));
}

#[test]
fn build_does_not_match_different_upstream() {
    let upstream = BuildIdentity {
        number: 123,
        upstream_url: "job/forder-test/job/main".to_string(),
    };
    let build = json!({
        "actions": [
            {
                "causes": [
                    {
                        "upstreamBuild": 456,
                        "upstreamUrl": "job/forder-test/job/main/"
                    }
                ]
            }
        ]
    });

    assert!(!build_matches_upstream(&build, &upstream));
}

#[test]
fn converts_build_relative_url_to_job_url() {
    assert_eq!(
        super::build_relative_url_to_job_url("job/forder-test/job/main/123/", 123),
        "job/forder-test/job/main"
    );
}

#[test]
fn extracts_queue_item_id_from_queue_urls() {
    let base = Some("https://ci.example.org/jenkins");
    assert_eq!(
        super::extract_queue_item_id("http://jenkins.example.com/queue/item/99/", base),
        Some(99)
    );
    assert_eq!(
        super::extract_queue_item_id("https://ci.example.org/jenkins/queue/item/12345", base),
        Some(12345)
    );
    assert_eq!(super::extract_queue_item_id("/jenkins/queue/item/42/", base), Some(42));
    assert_eq!(super::extract_queue_item_id("/queue/item/42/?foo=bar", base), Some(42));
    assert_eq!(super::extract_queue_item_id("queue/item/42/", base), Some(42));
    assert_eq!(
        super::extract_queue_item_id("http://internal-host:8080/queue/item/7/?x=1#frag", base),
        Some(7)
    );
    assert_eq!(
        super::extract_queue_item_id("http://jenkins.example.com/queue/item/abc/", base),
        None
    );
    assert_eq!(
        super::extract_queue_item_id("http://jenkins.example.com/queue/item/42/extra", base),
        None
    );
    assert_eq!(
        super::extract_queue_item_id("http://jenkins.example.com/job/demo/1", base),
        None
    );
}

#[test]
fn builds_queue_urls_with_context_path_and_never_leaks_foreign_host() {
    let client = super::JenkinsClient::new("https://ci.example.org/jenkins", None, None, None, None);
    for location in [
        "https://ci.example.org/jenkins/queue/item/42/",
        "http://internal-jenkins:8080/jenkins/queue/item/42/",
        "http://internal-jenkins:8080/queue/item/42/?foo=bar",
        "/jenkins/queue/item/42/",
        "/queue/item/42/?foo=bar",
        "queue/item/42/",
        "queue/item/42",
    ] {
        let queue_id = super::extract_queue_item_id(location, Some(&client.base_url)).unwrap();
        assert_eq!(queue_id, 42);
        assert_eq!(
            client.queue_item_api_url(queue_id).unwrap(),
            "https://ci.example.org/jenkins/queue/item/42/api/json"
        );
        assert_eq!(
            client.queue_cancel_url(queue_id).unwrap(),
            "https://ci.example.org/jenkins/queue/cancelItem?id=42"
        );
    }
}

#[test]
fn resolves_configured_urls_without_duplicating_context_path_or_foreign_origin() {
    let client = super::JenkinsClient::new("https://ci.example.org/jenkins", None, None, None, None);
    assert_eq!(
        client.absolute_jenkins_url("/jenkins/job/demo/11/"),
        "https://ci.example.org/jenkins/job/demo/11/"
    );
    assert_eq!(
        client.absolute_jenkins_url("/job/demo/11/"),
        "https://ci.example.org/jenkins/job/demo/11/"
    );
    assert_eq!(
        client.absolute_jenkins_url("job/demo/11/"),
        "https://ci.example.org/jenkins/job/demo/11/"
    );
    assert_eq!(
        client.absolute_jenkins_url("http://internal-jenkins:8080/jenkins/job/demo/11/"),
        "https://ci.example.org/jenkins/job/demo/11/"
    );
    assert_eq!(
        client.absolute_jenkins_url("http://internal-jenkins:8080/job/demo/11/"),
        "https://ci.example.org/jenkins/job/demo/11/"
    );
}
async fn accept_http_request(
    listener: &tokio::net::TcpListener,
) -> (tokio::net::TcpStream, String, std::collections::HashMap<String, String>) {
    use tokio::io::AsyncReadExt;

    let (mut stream, _) = listener.accept().await.unwrap();
    let mut bytes = Vec::new();
    let mut buf = [0; 2048];
    while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
        let n = stream.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut headers = std::collections::HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    (stream, request_line, headers)
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) {
    use tokio::io::AsyncWriteExt;

    let mut raw = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.push_str("\r\n");
    raw.push_str(body);
    stream.write_all(raw.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn downstream_cancel_propagates_and_stops_only_snapshotted_target() {
    use super::*;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = std::sync::Arc::new(JenkinsClient::new(&url, None, None, None, None));
    let jobs: Vec<_> = ["A", "B"]
        .into_iter()
        .map(|name| DownstreamJobLink {
            href: format!("/job/{name}"),
            label: name.to_owned(),
        })
        .collect();
    let located = jobs
        .iter()
        .map(|job| DownstreamBuild {
            build_url: format!("{}{}/1", client.base_url, job.href),
            job: job.clone(),
        })
        .collect();
    let (tx, mut rx) = mpsc::channel(8);
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    tx.send(Event::StopSpinner(ack_tx)).await.unwrap();

    let worker = client.clone();
    let handle = tokio::spawn(async move {
        worker
            .maybe_follow_downstream_builds(
                "ignored",
                &jobs,
                located,
                Some(BuildIdentity {
                    number: 1,
                    upstream_url: "job/root".to_owned(),
                }),
                &mut rx,
                &mut HashSet::new(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), ack_rx)
        .await
        .unwrap()
        .unwrap();

    // Snapshot target before signalling CancelPolling, matching handle_ctrl_c().
    let mut snapshot = client.snapshot_active_target();
    assert_eq!(snapshot, Some(ActiveTarget::Build(format!("{url}/job/A/1"))));
    tx.send(Event::CancelPolling).await.unwrap();

    let cancel_client = client.clone();
    let cancel = async move {
        let state = cancel_client.inspect_target(&mut snapshot).await.unwrap();
        assert_eq!(state, TargetState::Running { id: Some(1) });
        cancel_client.stop_target(&snapshot).await
    };
    let serve = async {
        let mut requests = Vec::new();
        for _ in 0..2 {
            let (mut stream, line, _) = accept_http_request(&listener).await;
            requests.push(line);
            tokio::time::sleep(Duration::from_millis(10)).await;
            write_http_response(&mut stream, "200 OK", &[], r#"{"number":1,"building":true}"#).await;
        }
        requests
    };
    let (stop_attempt, requests) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(cancel, serve) })
        .await
        .expect("cancel operation timed out");

    let poll_err = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        poll_err.downcast_ref::<PollEndReason>(),
        Some(&PollEndReason::CancelledByUser)
    );
    assert_eq!(stop_attempt, StopAttempt::Accepted);
    assert_eq!(
        requests,
        vec!["GET /job/A/1/api/json HTTP/1.1", "POST /job/A/1/stop HTTP/1.1"]
    );
}

#[tokio::test]
async fn downstream_cancel_during_locate_retry_propagates_immediately() {
    use super::*;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = std::sync::Arc::new(JenkinsClient::new(&url, None, None, None, None));
    let jobs: Vec<_> = ["A", "B"]
        .into_iter()
        .map(|name| DownstreamJobLink {
            href: format!("/job/{name}"),
            label: name.to_owned(),
        })
        .collect();
    let (tx, mut rx) = mpsc::channel(8);

    let worker = client.clone();
    let handle = tokio::spawn(async move {
        worker
            .maybe_follow_downstream_builds(
                "ignored",
                &jobs,
                Vec::new(),
                Some(BuildIdentity {
                    number: 1,
                    upstream_url: "job/root".to_owned(),
                }),
                &mut rx,
                &mut HashSet::new(),
            )
            .await
    });

    let (mut stream, line, _) = tokio::time::timeout(Duration::from_secs(2), accept_http_request(&listener))
        .await
        .unwrap();
    assert!(line.starts_with("GET /job/A/api/json"));
    write_http_response(&mut stream, "200 OK", &[], r#"{"builds":[]}"#).await;

    // Cancel while locate_downstream_build_with_retry is sleeping before retry.
    tx.send(Event::CancelPolling).await.unwrap();

    let err = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<PollEndReason>(),
        Some(&PollEndReason::CancelledByUser)
    );
    // Must not proceed to look up downstream job B.
    assert!(tokio::time::timeout(Duration::from_millis(150), listener.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn downstream_ordinary_build_failure_continues_to_next_downstream() {
    use super::*;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = std::sync::Arc::new(JenkinsClient::new(&url, None, None, None, None));
    let jobs: Vec<_> = ["A", "B"]
        .into_iter()
        .map(|name| DownstreamJobLink {
            href: format!("/job/{name}"),
            label: name.to_owned(),
        })
        .collect();
    let located = jobs
        .iter()
        .map(|job| DownstreamBuild {
            build_url: format!("{}{}/1", client.base_url, job.href),
            job: job.clone(),
        })
        .collect();
    let (_tx, mut rx) = mpsc::channel(8);

    let worker = client.clone();
    let handle = tokio::spawn(async move {
        worker
            .maybe_follow_downstream_builds(
                "ignored",
                &jobs,
                located,
                Some(BuildIdentity {
                    number: 1,
                    upstream_url: "job/root".to_owned(),
                }),
                &mut rx,
                &mut HashSet::new(),
            )
            .await
    });

    let serve = async {
        let mut seen = Vec::new();
        for (expected_prefix, body) in [
            (
                "GET /job/A/1/api/json",
                r#"{"building":false,"number":1,"result":"FAILURE"}"#,
            ),
            ("GET /job/A/1/logText/progressiveHtml", "build A failed\n"),
            (
                "GET /job/B/1/api/json",
                r#"{"building":false,"number":1,"result":"SUCCESS"}"#,
            ),
            ("GET /job/B/1/logText/progressiveHtml", "build B succeeded\n"),
        ] {
            let (mut stream, line, _) = accept_http_request(&listener).await;
            assert!(line.starts_with(expected_prefix), "unexpected request: {line}");
            seen.push(line);
            write_http_response(&mut stream, "200 OK", &[("X-Text-Size", "10")], body).await;
        }
        seen
    };

    let (result, seen) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(handle, serve) })
        .await
        .expect("downstream failure test timed out");
    let err = result.unwrap().unwrap_err();
    assert!(err.downcast_ref::<PollEndReason>().is_none());
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn snapshot_target_ignores_concurrent_shared_target_switch() {
    use super::*;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = std::sync::Arc::new(JenkinsClient::new(&url, None, None, None, None));
    client.set_active_target(Some(ActiveTarget::Build(format!("{url}/job/A/1"))));
    let mut snapshot = client.snapshot_active_target();

    // Simulate shared target switching to B while cancelling A.
    client.set_active_target(Some(ActiveTarget::Build(format!("{url}/job/B/1"))));

    let serve = async {
        let mut requests = Vec::new();
        for _ in 0..2 {
            let (mut stream, line, _) = accept_http_request(&listener).await;
            requests.push(line);
            write_http_response(&mut stream, "200 OK", &[], r#"{"number":1,"building":true}"#).await;
        }
        requests
    };
    let cancel = async {
        let state = client.inspect_target(&mut snapshot).await.unwrap();
        assert_eq!(state, TargetState::Running { id: Some(1) });
        client.stop_target(&snapshot).await
    };

    let (attempt, requests) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(cancel, serve) })
        .await
        .unwrap();
    assert_eq!(attempt, StopAttempt::Accepted);
    assert_eq!(
        requests,
        vec!["GET /job/A/1/api/json HTTP/1.1", "POST /job/A/1/stop HTTP/1.1"]
    );
}

#[tokio::test]
async fn cookie_rotation_across_queue_crumb_and_build_cancel_updates_subsequent_headers() {
    use super::*;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mut client = JenkinsClient::new(&url, None, Some("JSESSIONID=init"), None, None);
    client.job_url = Some(format!("{url}/job/example"));
    let mut target = Some(ActiveTarget::Queue(99));

    let server = tokio::spawn(async move {
        // 1. Queue GET rotates JSESSIONID -> q1
        let (mut stream, line, headers) = accept_http_request(&listener).await;
        assert_eq!(line, "GET /queue/item/99/api/json HTTP/1.1");
        assert_eq!(headers.get("cookie").map(String::as_str), Some("JSESSIONID=init"));
        write_http_response(
            &mut stream,
            "200 OK",
            &[("Set-Cookie", "JSESSIONID=q1; Path=/")],
            r#"{"id":99}"#,
        )
        .await;

        // 2. Queue cancel POST sends q1, receives 403 + Set-Cookie f1
        let (mut stream, line, headers) = accept_http_request(&listener).await;
        assert_eq!(line, "POST /queue/cancelItem?id=99 HTTP/1.1");
        assert_eq!(headers.get("cookie").map(String::as_str), Some("JSESSIONID=q1"));
        write_http_response(
            &mut stream,
            "403 Forbidden",
            &[("Set-Cookie", "JSESSIONID=f1; Path=/")],
            "",
        )
        .await;

        // 3. Crumb GET sends f1, returns crumb + Set-Cookie c1
        let (mut stream, line, headers) = accept_http_request(&listener).await;
        assert_eq!(line, "GET /crumbIssuer/api/json HTTP/1.1");
        assert_eq!(headers.get("cookie").map(String::as_str), Some("JSESSIONID=f1"));
        write_http_response(
            &mut stream,
            "200 OK",
            &[("Set-Cookie", "JSESSIONID=c1; Path=/")],
            r#"{"crumbRequestField":"Jenkins-Crumb","crumb":"crumb-xyz"}"#,
        )
        .await;

        // 4. Retried queue cancel POST sends c1 + Jenkins-Crumb, returns 500 + Set-Cookie p1
        let (mut stream, line, headers) = accept_http_request(&listener).await;
        assert_eq!(line, "POST /queue/cancelItem?id=99 HTTP/1.1");
        assert_eq!(headers.get("cookie").map(String::as_str), Some("JSESSIONID=c1"));
        assert_eq!(headers.get("jenkins-crumb").map(String::as_str), Some("crumb-xyz"));
        write_http_response(
            &mut stream,
            "500 Internal Server Error",
            &[("Set-Cookie", "JSESSIONID=p1; Path=/")],
            "",
        )
        .await;

        // 5. Queue re-check GET sends p1, returns executable #11
        let (mut stream, line, headers) = accept_http_request(&listener).await;
        assert_eq!(line, "GET /queue/item/99/api/json HTTP/1.1");
        assert_eq!(headers.get("cookie").map(String::as_str), Some("JSESSIONID=p1"));
        write_http_response(&mut stream, "200 OK", &[], r#"{"id":99,"executable":{"number":11}}"#).await;

        // 6. Build GET sends p1, rotates cookie -> b1
        let (mut stream, line, headers) = accept_http_request(&listener).await;
        assert_eq!(line, "GET /job/example/11/api/json HTTP/1.1");
        assert_eq!(headers.get("cookie").map(String::as_str), Some("JSESSIONID=p1"));
        write_http_response(
            &mut stream,
            "200 OK",
            &[("Set-Cookie", "JSESSIONID=b1; Path=/")],
            r#"{"number":11,"building":true}"#,
        )
        .await;

        // 7. Build stop POST sends b1, rotates cookie -> b2
        let (mut stream, line, headers) = accept_http_request(&listener).await;
        assert_eq!(line, "POST /job/example/11/stop HTTP/1.1");
        assert_eq!(headers.get("cookie").map(String::as_str), Some("JSESSIONID=b1"));
        write_http_response(&mut stream, "200 OK", &[("Set-Cookie", "JSESSIONID=b2; Path=/")], "").await;
    });

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), client.inspect_target(&mut target))
            .await
            .unwrap()
            .unwrap(),
        TargetState::Queued { queue_id: 99 }
    );
    assert_eq!(client.cookie_store.get_value("JSESSIONID").as_deref(), Some("q1"));

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), client.stop_target(&target))
            .await
            .unwrap(),
        StopAttempt::Uncertain
    );
    assert_eq!(client.cookie_store.get_value("JSESSIONID").as_deref(), Some("p1"));

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), client.inspect_target(&mut target))
            .await
            .unwrap()
            .unwrap(),
        TargetState::Running { id: Some(11) }
    );
    assert_eq!(client.cookie_store.get_value("JSESSIONID").as_deref(), Some("b1"));

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), client.stop_target(&target))
            .await
            .unwrap(),
        StopAttempt::Accepted
    );
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(client.cookie_store.get_value("JSESSIONID").as_deref(), Some("b2"));
}
