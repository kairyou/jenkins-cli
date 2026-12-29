use super::downstream::{build_matches_upstream, BuildIdentity, DownstreamBuild};
use super::target::{StopAttempt, TargetState};
use super::url::{build_relative_url_to_job_url, extract_queue_item_id};
use crate::jenkins::console_html::DownstreamJobLink;
use crate::jenkins::Event;
use crate::test_support::fixtures::{
    BUILDS_EMPTY_JSON, BUILDS_WITH_MATCHING_QUEUE_99_JSON, BUILD_11_API_PATH, BUILD_11_RUNNING_JSON,
    BUILD_11_STOP_PATH, EXAMPLE_BUILDS_TREE_PATH, QUEUE_99_API_PATH, QUEUE_99_CANCEL_PATH, QUEUE_99_EXECUTABLE_11_JSON,
    QUEUE_99_JSON,
};
use crate::test_support::mock_jenkins::{ExpectedExchange, MockJenkinsServer, MockResponse, ScriptedJenkinsServer};
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;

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

    assert!(build_matches_upstream(&build, &upstream, "/"));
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

    assert!(!build_matches_upstream(&build, &upstream, "/"));
}

#[test]
fn converts_build_relative_url_to_job_url() {
    assert_eq!(
        build_relative_url_to_job_url("job/forder-test/job/main/123/", 123),
        "job/forder-test/job/main"
    );
}

#[test]
fn extracts_queue_item_id_from_queue_urls() {
    let base = Some("https://ci.example.org/jenkins");
    assert_eq!(
        extract_queue_item_id("http://jenkins.example.com/queue/item/99/", base),
        Some(99)
    );
    assert_eq!(
        extract_queue_item_id("https://ci.example.org/jenkins/queue/item/12345", base),
        Some(12345)
    );
    assert_eq!(extract_queue_item_id("/jenkins/queue/item/42/", base), Some(42));
    assert_eq!(extract_queue_item_id("/queue/item/42/?foo=bar", base), Some(42));
    assert_eq!(extract_queue_item_id("queue/item/42/", base), Some(42));
    assert_eq!(
        extract_queue_item_id("http://internal-host:8080/queue/item/7/?x=1#frag", base),
        Some(7)
    );
    assert_eq!(
        extract_queue_item_id("http://jenkins.example.com/queue/item/abc/", base),
        None
    );
    assert_eq!(
        extract_queue_item_id("http://jenkins.example.com/queue/item/42/extra", base),
        None
    );
    assert_eq!(
        extract_queue_item_id("http://jenkins.example.com/job/demo/1", base),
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
        let queue_id = extract_queue_item_id(location, Some(&client.base_url)).unwrap();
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
        client.resolve_configured_url("/jenkins/job/demo/11/").as_deref(),
        Some("https://ci.example.org/jenkins/job/demo/11/")
    );
    assert_eq!(
        client.resolve_configured_url("/job/demo/11/").as_deref(),
        Some("https://ci.example.org/jenkins/job/demo/11/")
    );
    assert_eq!(
        client.resolve_configured_url("job/demo/11/").as_deref(),
        Some("https://ci.example.org/jenkins/job/demo/11/")
    );
    assert_eq!(
        client.resolve_configured_url("jenkins/job/demo/11/").as_deref(),
        Some("https://ci.example.org/jenkins/job/demo/11/")
    );
    assert_eq!(
        client
            .resolve_configured_url("http://internal-jenkins:8080/jenkins/job/demo/11/")
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/demo/11/")
    );
    assert_eq!(
        client
            .resolve_configured_url("http://internal-jenkins:8080/job/demo/11/")
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/demo/11/")
    );
}

#[tokio::test]
async fn downstream_cancel_propagates_and_stops_only_snapshotted_target() {
    use super::*;

    let mut server = MockJenkinsServer::start().await;
    let url = server.url().to_string();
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
            let req = server.next_request().await;
            requests.push(req.request_line.clone());
            req.respond(MockResponse::ok(r#"{"number":1,"building":true}"#).with_delay(Duration::from_millis(10)));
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

    let mut server = MockJenkinsServer::start().await;
    let client = std::sync::Arc::new(JenkinsClient::new(server.url(), None, None, None, None));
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

    let req = server.next_request_within(Duration::from_secs(2)).await;
    assert_eq!(req.method, "GET");
    assert!(req.path.starts_with("/job/A/api/json"));
    req.respond_ok(BUILDS_EMPTY_JSON);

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
    server.expect_no_request(Duration::from_millis(150)).await;
}

#[tokio::test]
async fn downstream_ordinary_build_failure_continues_to_next_downstream() {
    use super::*;

    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::with_path_prefix(
            "GET",
            "/job/A/1/api/json",
            MockResponse::ok(r#"{"building":false,"number":1,"result":"FAILURE"}"#),
        ),
        ExpectedExchange::with_path_prefix(
            "GET",
            "/job/A/1/logText/progressiveHtml",
            MockResponse::console("build A failed\n", 10),
        ),
        ExpectedExchange::with_path_prefix(
            "GET",
            "/job/B/1/api/json",
            MockResponse::ok(r#"{"building":false,"number":1,"result":"SUCCESS"}"#),
        ),
        ExpectedExchange::with_path_prefix(
            "GET",
            "/job/B/1/logText/progressiveHtml",
            MockResponse::console("build B succeeded\n", 10),
        ),
    ])
    .await;

    let client = std::sync::Arc::new(JenkinsClient::new(server.url(), None, None, None, None));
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

    let err = tokio::time::timeout(
        Duration::from_secs(5),
        client.maybe_follow_downstream_builds(
            "ignored",
            &jobs,
            located,
            Some(BuildIdentity {
                number: 1,
                upstream_url: "job/root".to_owned(),
            }),
            &mut rx,
            &mut HashSet::new(),
        ),
    )
    .await
    .expect("downstream failure test timed out")
    .unwrap_err();
    let seen = server.finish().await;
    assert!(err.downcast_ref::<PollEndReason>().is_none());
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn snapshot_target_ignores_concurrent_shared_target_switch() {
    use super::*;

    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "GET",
            "/job/A/1/api/json",
            MockResponse::ok(r#"{"number":1,"building":true}"#),
        ),
        ExpectedExchange::new("POST", "/job/A/1/stop", MockResponse::ok("")),
    ])
    .await;

    let url = server.url().to_string();
    let client = std::sync::Arc::new(JenkinsClient::new(&url, None, None, None, None));
    client.set_active_target(Some(ActiveTarget::Build(format!("{url}/job/A/1"))));
    let mut snapshot = client.snapshot_active_target();

    // Simulate shared target switching to B while cancelling A.
    client.set_active_target(Some(ActiveTarget::Build(format!("{url}/job/B/1"))));

    let state = tokio::time::timeout(Duration::from_secs(3), client.inspect_target(&mut snapshot))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state, TargetState::Running { id: Some(1) });
    let attempt = tokio::time::timeout(Duration::from_secs(3), client.stop_target(&snapshot))
        .await
        .unwrap();
    let seen = server.finish().await;
    assert_eq!(attempt, StopAttempt::Accepted);
    assert_eq!(
        seen.iter().map(|req| req.request_line.as_str()).collect::<Vec<_>>(),
        vec!["GET /job/A/1/api/json HTTP/1.1", "POST /job/A/1/stop HTTP/1.1"]
    );
}

#[tokio::test]
async fn stale_queue_snapshot_promotion_via_executable_does_not_overwrite_switched_shared_target() {
    use super::*;

    let mut server = MockJenkinsServer::start().await;
    let url = server.url().to_string();
    let mut client = JenkinsClient::new(&url, None, None, None, None);
    client.job_url = Some(format!("{url}/job/example"));
    let client = std::sync::Arc::new(client);
    client.set_active_target(Some(ActiveTarget::Queue(99)));
    let mut snapshot = client.snapshot_active_target();

    let switched_shared = Some(ActiveTarget::Build(format!("{url}/job/other/20")));
    let inspect_client = client.clone();
    let switch_client = client.clone();
    let switch_target = switched_shared.clone();

    let (state, inspect_requests) = tokio::time::timeout(Duration::from_secs(3), async {
        let inspect = async { inspect_client.inspect_target(&mut snapshot).await };
        let serve = async {
            let queue_req = server.next_request().await;
            assert_eq!(queue_req.method, "GET");
            assert_eq!(queue_req.path, QUEUE_99_API_PATH);
            let queue_line = queue_req.request_line.clone();

            // Switch shared target while the queue GET is in flight across `.await`.
            switch_client.set_active_target(switch_target);
            queue_req.respond_ok(QUEUE_99_EXECUTABLE_11_JSON);

            let build_req = server.next_request().await;
            assert_eq!(build_req.method, "GET");
            assert_eq!(build_req.path, BUILD_11_API_PATH);
            let build_line = build_req.request_line.clone();
            build_req.respond_ok(BUILD_11_RUNNING_JSON);

            vec![queue_line, build_line]
        };
        tokio::join!(inspect, serve)
    })
    .await
    .expect("in-flight queue promotion test timed out");

    assert_eq!(state.unwrap(), TargetState::Running { id: Some(11) });
    assert_eq!(snapshot, Some(ActiveTarget::Build(format!("{url}/job/example/11"))));
    assert_eq!(client.snapshot_active_target(), switched_shared);

    let (attempt, stop_line) = tokio::time::timeout(Duration::from_secs(3), async {
        let stop = async { client.stop_target(&snapshot).await };
        let serve = async {
            let stop_req = server.next_request().await;
            assert_eq!(stop_req.method, "POST");
            assert_eq!(stop_req.path, BUILD_11_STOP_PATH);
            let stop_line = stop_req.request_line.clone();
            stop_req.respond_ok("");
            stop_line
        };
        tokio::join!(stop, serve)
    })
    .await
    .expect("stop target timed out");

    assert_eq!(attempt, StopAttempt::Accepted);
    assert_eq!(
        [inspect_requests, vec![stop_line]].concat(),
        vec![
            format!("GET {QUEUE_99_API_PATH} HTTP/1.1"),
            format!("GET {BUILD_11_API_PATH} HTTP/1.1"),
            format!("POST {BUILD_11_STOP_PATH} HTTP/1.1"),
        ]
    );
    server.expect_no_request(Duration::from_millis(80)).await;
}

#[tokio::test]
async fn stale_queue_snapshot_promotion_via_404_queue_id_fallback_does_not_overwrite_switched_shared_target() {
    use super::*;

    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::status("404 Not Found", "")),
        ExpectedExchange::new(
            "GET",
            EXAMPLE_BUILDS_TREE_PATH,
            MockResponse::ok(BUILDS_WITH_MATCHING_QUEUE_99_JSON),
        ),
        ExpectedExchange::new("POST", BUILD_11_STOP_PATH, MockResponse::ok("")),
    ])
    .await;

    let url = server.url().to_string();
    let mut client = JenkinsClient::new(&url, None, None, None, None);
    client.job_url = Some(format!("{url}/job/example"));
    client.set_active_target(Some(ActiveTarget::Queue(99)));
    let mut snapshot = client.snapshot_active_target();

    // Shared target switches to a different queue item before Queue(99) hits 404 fallback.
    let switched_shared = Some(ActiveTarget::Queue(100));
    client.set_active_target(switched_shared.clone());

    let state = tokio::time::timeout(Duration::from_secs(3), client.inspect_target(&mut snapshot))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state, TargetState::Running { id: Some(11) });
    assert_eq!(snapshot, Some(ActiveTarget::Build(format!("{url}/job/example/11"))));
    assert_eq!(client.snapshot_active_target(), switched_shared);

    let attempt = tokio::time::timeout(Duration::from_secs(3), client.stop_target(&snapshot))
        .await
        .unwrap();
    let seen = server.finish().await;
    assert_eq!(attempt, StopAttempt::Accepted);
    assert_eq!(
        seen.iter().map(|req| req.request_line.as_str()).collect::<Vec<_>>(),
        vec![
            format!("GET {QUEUE_99_API_PATH} HTTP/1.1"),
            format!("GET {EXAMPLE_BUILDS_TREE_PATH} HTTP/1.1"),
            format!("POST {BUILD_11_STOP_PATH} HTTP/1.1"),
        ]
    );
}

#[tokio::test]
async fn cookie_rotation_across_queue_crumb_and_build_cancel_updates_subsequent_headers() {
    use super::*;

    let server = ScriptedJenkinsServer::start(vec![
        // 1. Queue GET rotates JSESSIONID -> q1
        ExpectedExchange::new(
            "GET",
            QUEUE_99_API_PATH,
            MockResponse::ok(QUEUE_99_JSON).with_header("Set-Cookie", "JSESSIONID=q1; Path=/"),
        )
        .expect_header("cookie", "JSESSIONID=init"),
        // 2. Queue cancel POST sends q1, receives 403 + Set-Cookie f1
        ExpectedExchange::new(
            "POST",
            QUEUE_99_CANCEL_PATH,
            MockResponse::status("403 Forbidden", "").with_header("Set-Cookie", "JSESSIONID=f1; Path=/"),
        )
        .expect_header("cookie", "JSESSIONID=q1"),
        // 3. Crumb GET sends f1, returns crumb + Set-Cookie c1
        ExpectedExchange::new(
            "GET",
            "/crumbIssuer/api/json",
            MockResponse::ok(r#"{"crumbRequestField":"Jenkins-Crumb","crumb":"crumb-xyz"}"#)
                .with_header("Set-Cookie", "JSESSIONID=c1; Path=/"),
        )
        .expect_header("cookie", "JSESSIONID=f1"),
        // 4. Retried queue cancel POST sends c1 + Jenkins-Crumb, returns 500 + Set-Cookie p1
        ExpectedExchange::new(
            "POST",
            QUEUE_99_CANCEL_PATH,
            MockResponse::status("500 Internal Server Error", "").with_header("Set-Cookie", "JSESSIONID=p1; Path=/"),
        )
        .expect_header("cookie", "JSESSIONID=c1")
        .expect_header("jenkins-crumb", "crumb-xyz"),
        // 5. Queue re-check GET sends p1, returns executable #11
        ExpectedExchange::new("GET", QUEUE_99_API_PATH, MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON))
            .expect_header("cookie", "JSESSIONID=p1"),
        // 6. Build GET sends p1, rotates cookie -> b1
        ExpectedExchange::new(
            "GET",
            BUILD_11_API_PATH,
            MockResponse::ok(BUILD_11_RUNNING_JSON).with_header("Set-Cookie", "JSESSIONID=b1; Path=/"),
        )
        .expect_header("cookie", "JSESSIONID=p1"),
        // 7. Build stop POST sends b1, rotates cookie -> b2
        ExpectedExchange::new(
            "POST",
            BUILD_11_STOP_PATH,
            MockResponse::ok("").with_header("Set-Cookie", "JSESSIONID=b2; Path=/"),
        )
        .expect_header("cookie", "JSESSIONID=b1"),
    ])
    .await;

    let url = server.url().to_string();
    let mut client = JenkinsClient::new(&url, None, Some("JSESSIONID=init"), None, None);
    client.job_url = Some(format!("{url}/job/example"));
    let mut target = Some(ActiveTarget::Queue(99));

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
    server.finish().await;
    assert_eq!(client.cookie_store.get_value("JSESSIONID").as_deref(), Some("b2"));
}

#[test]
fn mock_http_request_parser_ignores_body_headers_and_rejects_incomplete_head() {
    use crate::test_support::mock_jenkins::parse_http_request_head;

    let raw = b"POST /queue/cancelItem?id=99 HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: JSESSIONID=real\r\n\r\nCookie: JSESSIONID=spoofed\r\n";
    let parsed = parse_http_request_head(raw).expect("complete head should parse");
    assert_eq!(parsed.method, "POST");
    assert_eq!(parsed.path, "/queue/cancelItem?id=99");
    assert_eq!(parsed.header("cookie"), Some("JSESSIONID=real"));

    let incomplete = b"GET /queue/item/99/api/json HTTP/1.1\r\nHost: 127.0.0.1\r\n";
    assert!(parse_http_request_head(incomplete).is_none());
}

#[tokio::test]
async fn cookie_refresh_resolves_templates_and_extracts_body_json_cookie_updates() {
    use super::*;
    use crate::models::{CookieRefreshConfig, CookieRefreshRequest};

    let project_json = json!({
        "_class": "hudson.model.FreeStyleProject",
        "name": "demo",
        "displayName": "Demo Job",
        "url": "http://example/job/demo/"
    })
    .to_string();

    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok(r#"{"data":{"token":"fresh-1"}}"#),
        )
        .expect_header("Cookie", "refresh_tok=rt-0; session=stale"),
        ExpectedExchange::new("GET", "/job/demo/api/json", MockResponse::ok(project_json.clone()))
            .expect_header("Cookie", "refresh_tok=rt-0; session=fresh-1"),
        ExpectedExchange::new("GET", "/job/demo/api/json", MockResponse::ok(project_json))
            .expect_header("Cookie", "refresh_tok=rt-0; session=fresh-1"),
    ])
    .await;

    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        request: CookieRefreshRequest {
            json: json!({ "refreshToken": "${cookie.refresh_tok}" }),
            ..Default::default()
        },
        cookie_updates: HashMap::from([("session".to_string(), "body.json:data.token".to_string())]),
    };

    let mut client = JenkinsClient::new(server.url(), None, None, Some(refresh_config), None);
    // Replace CookieStore with persist_keys = None so update_from_pairs never touches user config.
    client.cookie_store = CookieStore::new(None, None);
    client.cookie_store.update_from_pairs(
        vec![
            ("refresh_tok".to_string(), "rt-0".to_string()),
            ("session".to_string(), "stale".to_string()),
        ],
        &client.base_url,
    );

    let job_url = format!("{}/job/demo", server.url());
    let first = client.get_project(&job_url).await.unwrap();
    let second = client.get_project(&job_url).await.unwrap();
    assert_eq!(first.name, "demo");
    assert_eq!(second.name, "demo");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests.iter().filter(|req| req.path == "/auth/refresh").count(),
        1,
        "initial cookie refresh should run only once across consecutive requests"
    );
    let refresh_body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(refresh_body, json!({ "refreshToken": "rt-0" }));
}

#[test]
fn truncate_body_respects_utf8_char_boundaries_and_byte_limit() {
    use super::JenkinsClient;

    let exact_ascii = "a".repeat(1200);
    assert_eq!(JenkinsClient::truncate_body(&exact_ascii), exact_ascii);

    let over_ascii = "a".repeat(1201);
    assert_eq!(
        JenkinsClient::truncate_body(&over_ascii),
        format!("{}...[truncated]", "a".repeat(1200))
    );

    // 1199 ASCII bytes + 3-byte Chinese chars straddling byte 1200
    let crossing_zh = format!("{}中文错误", "x".repeat(1199));
    let truncated_zh = JenkinsClient::truncate_body(&crossing_zh);
    assert_eq!(truncated_zh, format!("{}...[truncated]", "x".repeat(1199)));
    assert!(truncated_zh.strip_suffix("...[truncated]").unwrap().len() <= 1200);

    // 1197 ASCII bytes + 3-byte Chinese char landing exactly on byte 1200
    let exact_zh_boundary = format!("{}中文错误", "x".repeat(1197));
    assert_eq!(
        JenkinsClient::truncate_body(&exact_zh_boundary),
        format!("{}中...[truncated]", "x".repeat(1197))
    );

    // 4-byte emoji straddling byte 1200
    let crossing_emoji = format!("{}🚀abc", "x".repeat(1198));
    assert_eq!(
        JenkinsClient::truncate_body(&crossing_emoji),
        format!("{}...[truncated]", "x".repeat(1198))
    );

    // Exact 1200 bytes of 4-byte emoji (300 * 4 = 1200) vs 1204 bytes (301 * 4)
    let exact_emoji = "🚀".repeat(300);
    assert_eq!(JenkinsClient::truncate_body(&exact_emoji), exact_emoji);
    let over_emoji = "🚀".repeat(301);
    assert_eq!(
        JenkinsClient::truncate_body(&over_emoji),
        format!("{}...[truncated]", "🚀".repeat(300))
    );
}

#[tokio::test]
async fn cookie_refresh_non_json_multibyte_error_body_returns_err_without_panicking() {
    use super::*;
    use crate::models::CookieRefreshConfig;

    let invalid_body = format!("{}中文错误", "x".repeat(1199));
    let server = ScriptedJenkinsServer::start(vec![ExpectedExchange::new(
        "POST",
        "/auth/refresh",
        MockResponse::ok(invalid_body),
    )])
    .await;

    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        cookie_updates: HashMap::from([("session".to_string(), "body.json:data.token".to_string())]),
        ..Default::default()
    };

    let mut client = JenkinsClient::new(server.url(), None, None, Some(refresh_config), None);
    client.cookie_store = CookieStore::new(None, None);

    let err = client
        .trigger_build(&format!("{}/job/demo", server.url()), HashMap::new())
        .await
        .expect_err("non-JSON cookie refresh body should return an error without panicking");
    let msg = err.to_string();
    assert!(msg.contains("Response is not valid JSON"), "unexpected error: {msg}");
    assert!(msg.contains("...[truncated]"), "expected truncated body marker: {msg}");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
}

#[test]
fn context_path_upstream_matching_respects_prefix_boundaries_folders_and_encoding() {
    use super::JenkinsClient;

    let client = JenkinsClient::new("https://ci.example.org/jenkins", None, None, None, None);
    let base_path = client.configured_base_path();
    assert_eq!(base_path, "/jenkins/");

    // Configured /jenkins context path + reverse proxy reporting a different internal prefix.
    let top_identity = BuildIdentity {
        number: 11,
        upstream_url: client.upstream_job_path_from_build(
            "https://ci.example.org/jenkins/job/top/11/",
            Some("http://internal:8080/internal-ci/job/top/11/"),
            11,
        ),
    };
    assert_eq!(top_identity.upstream_url, "job/top");

    for matching_cause in [
        "job/top/",
        "job/top",
        "/job/top/",
        "/jenkins/job/top/",
        "jenkins/job/top/",
        "https://ci.example.org/jenkins/job/top/",
        "http://internal:8080/job/top/",
        "/jenkins/view/Release/job/top/",
    ] {
        let build = json!({
            "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": matching_cause}]}]
        });
        assert!(
            build_matches_upstream(&build, &top_identity, &base_path),
            "expected cause '{matching_cause}' to match job/top"
        );
    }

    // Must not mis-strip similar prefix (/jenkins2) or a folder literally named `jenkins`,
    // and must not match wrong job path or wrong build number.
    for non_matching in [
        (11, "/jenkins2/job/top/"),
        (11, "job/jenkins/job/top/"),
        (11, "/jenkins/job/jenkins/job/top/"),
        (11, "job/other/job/top/"),
        (12, "job/top/"),
    ] {
        let build = json!({
            "actions": [{"causes": [{"upstreamBuild": non_matching.0, "upstreamUrl": non_matching.1}]}]
        });
        assert!(
            !build_matches_upstream(&build, &top_identity, &base_path),
            "expected cause {:?} NOT to match job/top #11",
            non_matching
        );
    }

    // Folder named `jenkins` under `/jenkins` keeps `job/jenkins/job/top` intact.
    let folder_named_jenkins =
        client.upstream_job_path_from_build("https://ci.example.org/jenkins/job/jenkins/job/top/11/", None, 11);
    assert_eq!(folder_named_jenkins, "job/jenkins/job/top");

    // Context path `/job/team` colliding with a relative folder path `job/team/job/top`:
    // forward and reverse must remain strictly distinct (never strip relative `job/...` or re-strip identity).
    let job_team_client = JenkinsClient::new("https://ci.example.org/job/team", None, None, None, None);
    let job_team_base = job_team_client.configured_base_path();
    assert_eq!(job_team_base, "/job/team/");

    let top_under_job_team = BuildIdentity {
        number: 11,
        upstream_url: job_team_client.upstream_job_path_from_build(
            "https://ci.example.org/job/team/job/top/11/",
            None,
            11,
        ),
    };
    assert_eq!(top_under_job_team.upstream_url, "job/top");

    let folder_under_job_team = BuildIdentity {
        number: 11,
        upstream_url: job_team_client.upstream_job_path_from_build(
            "https://ci.example.org/job/team/job/team/job/top/11/",
            None,
            11,
        ),
    };
    assert_eq!(folder_under_job_team.upstream_url, "job/team/job/top");

    let build_from_top = json!({"actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/top/"}]}]});
    let build_from_folder =
        json!({"actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/team/job/top/"}]}]});
    assert!(build_matches_upstream(
        &build_from_top,
        &top_under_job_team,
        &job_team_base
    ));
    assert!(!build_matches_upstream(
        &build_from_folder,
        &top_under_job_team,
        &job_team_base
    ));
    assert!(build_matches_upstream(
        &build_from_folder,
        &folder_under_job_team,
        &job_team_base
    ));
    assert!(!build_matches_upstream(
        &build_from_top,
        &folder_under_job_team,
        &job_team_base
    ));

    // View URL alias strips only structural `view/<name>`, never a folder literally named `view`.
    assert_eq!(
        client.upstream_job_path_from_build("https://ci.example.org/jenkins/view/Release/job/top/11/", None, 11),
        "job/top"
    );
    assert_eq!(
        client.upstream_job_path_from_build("https://ci.example.org/jenkins/job/view/job/top/11/", None, 11),
        "job/view/job/top"
    );

    // Non-canonical polled alias falls back to canonical server-reported build URL.
    assert_eq!(
        client.upstream_job_path_from_build(
            "https://ci.example.org/jenkins/alias-link/11",
            Some("https://ci.example.org/jenkins/job/canonical/11/"),
            11,
        ),
        "job/canonical"
    );

    // Encoded nested job path is preserved without double encoding.
    let encoded_identity = BuildIdentity {
        number: 11,
        upstream_url: client.upstream_job_path_from_build(
            "https://ci.example.org/jenkins/job/team%20a/job/%E5%8F%91%E5%B8%83/11",
            None,
            11,
        ),
    };
    assert_eq!(encoded_identity.upstream_url, "job/team%20a/job/%E5%8F%91%E5%B8%83");
    let encoded_build = json!({
        "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/team%20a/job/%E5%8F%91%E5%B8%83/"}]}]
    });
    assert!(build_matches_upstream(&encoded_build, &encoded_identity, &base_path));

    // Root deployment (`/`) continues working as before.
    let root_client = JenkinsClient::new("https://ci.example.org", None, None, None, None);
    assert_eq!(
        root_client.upstream_job_path_from_build("https://ci.example.org/job/folder/job/top/7/", None, 7),
        "job/folder/job/top"
    );
}

#[test]
fn downstream_job_and_build_url_resolution_enforces_configured_origin_and_validates_paths() {
    use super::JenkinsClient;

    let client = JenkinsClient::new("https://ci.example.org/jenkins", None, None, None, None);

    assert_eq!(
        client.resolve_configured_job_url("/jenkins/job/child/").as_deref(),
        Some("https://ci.example.org/jenkins/job/child")
    );
    assert_eq!(
        client.resolve_configured_job_url("/job/child/").as_deref(),
        Some("https://ci.example.org/jenkins/job/child")
    );
    assert_eq!(
        client.resolve_configured_job_url("job/child/").as_deref(),
        Some("https://ci.example.org/jenkins/job/child")
    );
    assert_eq!(
        client.resolve_configured_job_url("jenkins/job/child/").as_deref(),
        Some("https://ci.example.org/jenkins/job/child")
    );
    assert_eq!(
        client
            .resolve_configured_job_url("jenkins/job/folder/job/child/")
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/folder/job/child")
    );
    assert_eq!(
        client
            .resolve_configured_job_url("/jenkins/view/Release/job/folder/view/Sub/job/child/?x=1#top")
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/folder/job/child")
    );
    assert_eq!(
        client
            .resolve_configured_job_url("/jenkins/job/view/job/jenkins/job/child/")
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/view/job/jenkins/job/child")
    );
    assert_eq!(
        client
            .resolve_configured_job_url("http://internal:8080/jenkins/job/child/")
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/child")
    );
    assert_eq!(
        client
            .resolve_configured_job_url("http://internal:8080/job/child/")
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/child")
    );
    assert_eq!(
        client
            .resolve_configured_job_url("/jenkins/job/team%20a/job/%E5%8F%91%E5%B8%83/")
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/team%20a/job/%E5%8F%91%E5%B8%83")
    );

    // Under `/job/team`, relative `job/team/job/child/` must retain the `team` folder hierarchy.
    let job_team_client = JenkinsClient::new("https://ci.example.org/job/team", None, None, None, None);
    assert_eq!(
        job_team_client.resolve_configured_job_url("job/child/").as_deref(),
        Some("https://ci.example.org/job/team/job/child")
    );
    assert_eq!(
        job_team_client
            .resolve_configured_job_url("job/team/job/child/")
            .as_deref(),
        Some("https://ci.example.org/job/team/job/team/job/child")
    );

    // Reject wrong prefixes, unconfirmed different proxy prefixes, traversal, and non-job paths.
    for rejected in [
        "/jenkins2/job/child/",
        "http://internal:8080/internal-ci/job/child/",
        "/job/child/../../admin/",
        "/jenkins/view/Release/",
        "/jenkins/job/child/23/",
    ] {
        assert_eq!(
            client.resolve_configured_job_url(rejected),
            None,
            "expected downstream job href '{rejected}' to be rejected"
        );
    }

    let job_url = "https://ci.example.org/jenkins/job/child";
    // Prefer resolved job_url + matched build.number over foreign/different-prefix build.url.
    assert_eq!(
        client
            .resolve_downstream_build_url(
                job_url,
                &json!({"number": 23, "url": "http://evil.invalid:9999/internal-ci/job/child/23/"}),
            )
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/child/23")
    );
    // URL-only compatibility when `number` is absent.
    assert_eq!(
        client
            .resolve_downstream_build_url(job_url, &json!({"url": "http://internal:8080/jenkins/job/child/23/"}))
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/child/23")
    );
    assert_eq!(
        client
            .resolve_downstream_build_url(job_url, &json!({"url": "http://internal:8080/job/child/23/"}))
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/child/23")
    );
    assert_eq!(
        client
            .resolve_downstream_build_url(
                job_url,
                &json!({"url": "https://ci.example.org/jenkins/view/Release/job/child/23/"}),
            )
            .as_deref(),
        Some("https://ci.example.org/jenkins/job/child/23")
    );
    // Reject URL-only mismatches: different job, non-numeric lastBuild, unconfirmed prefix, or missing info.
    for bad_build in [
        json!({"url": "https://ci.example.org/jenkins/job/other/23/"}),
        json!({"url": "https://ci.example.org/jenkins/job/child/lastBuild/"}),
        json!({"url": "http://internal:8080/internal-ci/job/child/23/"}),
        json!({}),
    ] {
        assert_eq!(
            client.resolve_downstream_build_url(job_url, &bad_build),
            None,
            "expected build payload {bad_build} to be rejected"
        );
    }
}
