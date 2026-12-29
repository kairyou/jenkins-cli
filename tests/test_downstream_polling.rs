mod common;

use common::mock_jenkins::{ExpectedExchange, IncomingRequest, MockJenkinsServer, MockResponse, ScriptedJenkinsServer};
use jenkins::jenkins::{
    client::{ClientConfig, JenkinsClient},
    Event,
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};

fn follow_downstream_client(base_url: &str) -> JenkinsClient {
    JenkinsClient::new(
        base_url,
        None,
        None,
        None,
        Some(ClientConfig {
            timeout: Some(5),
            follow_downstream: true,
        }),
    )
}

async fn expect_get(server: &mut MockJenkinsServer, expected_path: &str) -> IncomingRequest {
    let req = server.next_request().await;
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, expected_path);
    req
}

async fn serve_identity(server: &mut MockJenkinsServer, base_url: &str, job: &str, number: u64) {
    let req = expect_get(server, &format!("/job/{job}/{number}/api/json?tree=number,url")).await;
    req.respond_ok(json!({ "number": number, "url": format!("{base_url}/job/{job}/{number}/") }).to_string());
}

async fn serve_build_poll(
    server: &mut MockJenkinsServer,
    job: &str,
    number: u64,
    status_json: &str,
    start: usize,
    console_html: &str,
    next_offset: usize,
) {
    expect_get(server, &format!("/job/{job}/{number}/api/json"))
        .await
        .respond_ok(status_json);
    expect_get(
        server,
        &format!("/job/{job}/{number}/logText/progressiveHtml?start={start}"),
    )
    .await
    .respond_console(console_html, next_offset);
}

async fn serve_downstream_lookup(
    server: &mut MockJenkinsServer,
    base_url: &str,
    job: &str,
    entries: &[(u64, u64, &str)],
) {
    let req = server.next_request().await;
    assert_eq!(req.method, "GET");
    assert!(
        req.path.starts_with(&format!("/job/{job}/api/json?tree=builds")),
        "unexpected lookup path: {}",
        req.path
    );
    let builds: Vec<_> = entries
        .iter()
        .map(|(number, upstream_build, upstream_url)| {
            json!({
                "number": number,
                "url": format!("{base_url}/job/{job}/{number}/"),
                "building": false,
                "result": "SUCCESS",
                "actions": [{ "causes": [{ "upstreamBuild": upstream_build, "upstreamUrl": upstream_url }] }]
            })
        })
        .collect();
    req.respond_ok(json!({ "builds": builds }).to_string());
}

#[tokio::test]
async fn poll_build_status_follows_multilevel_downstream_builds_in_depth_first_order() {
    let mut server = MockJenkinsServer::start().await;
    let base_url = server.url().to_string();
    let client = follow_downstream_client(&base_url);
    let root_url = format!("{base_url}/job/root/1");
    let (_tx, mut rx) = mpsc::channel(8);

    let polling = tokio::spawn(async move { client.poll_build_status(&root_url, &mut rx).await });

    let mut polled_build_order = Vec::new();
    let base = base_url.clone();
    let server_task = async {
        // Root triggers A and B
        serve_identity(&mut server, &base, "root", 1).await;
        polled_build_order.push("root/1");
        serve_build_poll(
            &mut server,
            "root",
            1,
            r#"{"building":false,"result":"SUCCESS"}"#,
            0,
            "<span>Scheduling project: <a href='/job/A/'>Job A</a></span>\n\
             <span>Scheduling project: <a href='/job/B/'>Job B</a></span>\n",
            120,
        )
        .await;
        serve_downstream_lookup(&mut server, &base, "A", &[(9, 999, "job/other/"), (10, 1, "job/root/")]).await;
        serve_downstream_lookup(&mut server, &base, "B", &[(20, 1, "job/root/")]).await;

        // Depth-first: follow A/10 -> nested C/30 before sibling B/20
        serve_identity(&mut server, &base, "A", 10).await;
        polled_build_order.push("A/10");
        serve_build_poll(
            &mut server,
            "A",
            10,
            r#"{"building":false,"result":"SUCCESS"}"#,
            0,
            "<span>Triggering a new build of <a href='/job/C/'>Job C</a></span>\n",
            64,
        )
        .await;
        serve_downstream_lookup(&mut server, &base, "C", &[(30, 10, "job/A/")]).await;

        serve_identity(&mut server, &base, "C", 30).await;
        polled_build_order.push("C/30");
        serve_build_poll(
            &mut server,
            "C",
            30,
            r#"{"building":false,"result":"SUCCESS"}"#,
            0,
            "C finished\n",
            11,
        )
        .await;

        serve_identity(&mut server, &base, "B", 20).await;
        polled_build_order.push("B/20");
        serve_build_poll(
            &mut server,
            "B",
            20,
            r#"{"building":false,"result":"SUCCESS"}"#,
            0,
            "B finished\n",
            11,
        )
        .await;
    };

    let (poll_res, ()) = timeout(Duration::from_secs(10), async { tokio::join!(polling, server_task) })
        .await
        .expect("multilevel downstream polling timed out");
    poll_res.unwrap().unwrap();
    assert_eq!(polled_build_order, vec!["root/1", "A/10", "C/30", "B/20"]);
    server.expect_no_request(Duration::from_millis(120)).await;
}

#[tokio::test]
async fn poll_build_status_deduplicates_repeated_downstream_links_and_breaks_cycles() {
    let mut server = MockJenkinsServer::start().await;
    let base_url = server.url().to_string();
    let client = follow_downstream_client(&base_url);
    // Intentionally omit trailing slash while cycle target includes trailing slash to test normalization.
    let root_url = format!("{base_url}/job/root/1");
    let (_tx, mut rx) = mpsc::channel(8);

    let polling = tokio::spawn(async move { client.poll_build_status(&root_url, &mut rx).await });

    let base = base_url.clone();
    let server_task = async {
        serve_identity(&mut server, &base, "root", 1).await;
        // Poll 1 (building=true): discovers A and locates A/10
        serve_build_poll(
            &mut server,
            "root",
            1,
            r#"{"building":true}"#,
            0,
            "<span>Scheduling project: <a href='/job/A/'>Job A</a></span>\n",
            60,
        )
        .await;
        serve_downstream_lookup(&mut server, &base, "A", &[(10, 1, "job/root/")]).await;

        // Poll 2 (building=false): repeats the exact same downstream link to A
        serve_build_poll(
            &mut server,
            "root",
            1,
            r#"{"building":false,"result":"SUCCESS"}"#,
            60,
            "<span>Scheduling project: <a href='/job/A/'>Job A</a></span>\n",
            120,
        )
        .await;

        // Follow A/10 once; A/10 links back to root/1 (cycle!)
        serve_identity(&mut server, &base, "A", 10).await;
        serve_build_poll(
            &mut server,
            "A",
            10,
            r#"{"building":false,"result":"SUCCESS"}"#,
            0,
            "<span>Scheduling project: <a href='/job/root/'>Root</a></span>\n",
            60,
        )
        .await;
        serve_downstream_lookup(&mut server, &base, "root", &[(1, 10, "job/A/")]).await;
    };

    let (poll_res, ()) = timeout(Duration::from_secs(10), async { tokio::join!(polling, server_task) })
        .await
        .expect("cycle/dedup downstream polling timed out");
    poll_res.unwrap().unwrap();
    // Neither A/10 nor root/1 may be polled again.
    server.expect_no_request(Duration::from_millis(120)).await;
}

#[tokio::test]
async fn poll_build_status_continues_after_downstream_failure_and_returns_first_error() {
    let mut server = MockJenkinsServer::start().await;
    let base_url = server.url().to_string();
    let client = follow_downstream_client(&base_url);
    let root_url = format!("{base_url}/job/root/1");
    let (_tx, mut rx) = mpsc::channel(8);

    let polling = tokio::spawn(async move { client.poll_build_status(&root_url, &mut rx).await });

    let mut polled = Vec::new();
    let base = base_url.clone();
    let server_task = async {
        serve_identity(&mut server, &base, "root", 1).await;
        polled.push("root/1");
        serve_build_poll(
            &mut server,
            "root",
            1,
            r#"{"building":false,"result":"SUCCESS"}"#,
            0,
            "<span>Scheduling project: <a href='/job/A/'>Job A</a></span>\n\
             <span>Scheduling project: <a href='/job/B/'>Job B</a></span>\n",
            120,
        )
        .await;
        serve_downstream_lookup(&mut server, &base, "A", &[(10, 1, "job/root/")]).await;
        serve_downstream_lookup(&mut server, &base, "B", &[(20, 1, "job/root/")]).await;

        // Downstream A fails with FAILURE
        serve_identity(&mut server, &base, "A", 10).await;
        polled.push("A/10");
        serve_build_poll(
            &mut server,
            "A",
            10,
            r#"{"building":false,"result":"FAILURE"}"#,
            0,
            "A failed\n",
            9,
        )
        .await;

        // Downstream B must still be followed and fails with distinct UNSTABLE
        serve_identity(&mut server, &base, "B", 20).await;
        polled.push("B/20");
        serve_build_poll(
            &mut server,
            "B",
            20,
            r#"{"building":false,"result":"UNSTABLE"}"#,
            0,
            "B unstable\n",
            11,
        )
        .await;
    };

    let (poll_res, ()) = timeout(Duration::from_secs(10), async { tokio::join!(polling, server_task) })
        .await
        .expect("downstream failure continuation timed out");
    let err = poll_res.unwrap().expect_err("failed downstream should surface error");
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("FAILURE"),
        "expected first downstream error (FAILURE), got: {err_msg}"
    );
    assert!(
        !err_msg.contains("UNSTABLE"),
        "should return first downstream error rather than last (UNSTABLE), got: {err_msg}"
    );
    assert_eq!(polled, vec!["root/1", "A/10", "B/20"]);
    server.expect_no_request(Duration::from_millis(120)).await;
}

#[tokio::test]
async fn poll_build_status_propagates_user_cancel_from_downstream_without_following_next() {
    let mut server = MockJenkinsServer::start().await;
    let base_url = server.url().to_string();
    let client = follow_downstream_client(&base_url);
    let root_url = format!("{base_url}/job/root/1");
    let (tx, mut rx) = mpsc::channel(8);

    let polling = tokio::spawn(async move { client.poll_build_status(&root_url, &mut rx).await });

    let base = base_url.clone();
    let server_task = async {
        serve_identity(&mut server, &base, "root", 1).await;
        serve_build_poll(
            &mut server,
            "root",
            1,
            r#"{"building":false,"result":"SUCCESS"}"#,
            0,
            "<span>Scheduling project: <a href='/job/A/'>Job A</a></span>\n\
             <span>Scheduling project: <a href='/job/B/'>Job B</a></span>\n",
            120,
        )
        .await;
        serve_downstream_lookup(&mut server, &base, "A", &[(10, 1, "job/root/")]).await;
        serve_downstream_lookup(&mut server, &base, "B", &[(20, 1, "job/root/")]).await;

        // Entering downstream A/10: cancel while A/10 is running
        serve_identity(&mut server, &base, "A", 10).await;
        serve_build_poll(&mut server, "A", 10, r#"{"building":true}"#, 0, "A running...\n", 13).await;

        tx.send(Event::CancelPolling).await.unwrap();
    };

    let (poll_res, ()) = timeout(Duration::from_secs(10), async { tokio::join!(polling, server_task) })
        .await
        .expect("downstream cancel propagation timed out");
    let err = poll_res
        .unwrap()
        .expect_err("user cancel should abort downstream polling");
    assert!(err.to_string().contains("cancelled!"), "unexpected error: {err}");
    // Must not proceed to downstream B/20 after cancellation.
    server.expect_no_request(Duration::from_millis(150)).await;
}

#[tokio::test]
async fn poll_build_status_advances_progressive_html_offset_and_keeps_offset_on_missing_or_invalid_header() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new("GET", "/job/demo/5/api/json", MockResponse::ok(r#"{"building":true}"#)),
        ExpectedExchange::new(
            "GET",
            "/job/demo/5/logText/progressiveHtml?start=0",
            MockResponse::console("chunk 1\n", 15),
        ),
        ExpectedExchange::new("GET", "/job/demo/5/api/json", MockResponse::ok(r#"{"building":true}"#)),
        ExpectedExchange::new(
            "GET",
            "/job/demo/5/logText/progressiveHtml?start=15",
            MockResponse::ok("chunk without header\n"),
        ),
        ExpectedExchange::new("GET", "/job/demo/5/api/json", MockResponse::ok(r#"{"building":true}"#)),
        ExpectedExchange::new(
            "GET",
            "/job/demo/5/logText/progressiveHtml?start=15",
            MockResponse::ok("chunk invalid header\n").with_header("X-Text-Size", "not-a-number"),
        ),
        ExpectedExchange::new(
            "GET",
            "/job/demo/5/api/json",
            MockResponse::ok(r#"{"building":false,"result":"SUCCESS"}"#),
        ),
        ExpectedExchange::new(
            "GET",
            "/job/demo/5/logText/progressiveHtml?start=15",
            MockResponse::console("final chunk\n", 42),
        ),
    ])
    .await;

    let client = JenkinsClient::new(server.url(), None, None, None, None);
    let build_url = format!("{}/job/demo/5", server.url());
    let (_tx, mut rx) = mpsc::channel(8);

    timeout(Duration::from_secs(10), client.poll_build_status(&build_url, &mut rx))
        .await
        .expect("progressive HTML offset polling timed out")
        .unwrap();

    let seen = server.finish().await;
    assert_eq!(seen.len(), 8);
}

#[tokio::test]
async fn poll_build_status_follows_downstream_under_context_path_and_rebases_foreign_build_url() {
    let mut server = MockJenkinsServer::start().await;
    let base_url = format!("{}/jenkins", server.url());
    let client = follow_downstream_client(&base_url);
    let encoded_top = "job/team%20a/job/%E5%8F%91%E5%B8%83";
    let root_url = format!("{base_url}/{encoded_top}/11");
    let (_tx, mut rx) = mpsc::channel(8);

    let polling = tokio::spawn(async move { client.poll_build_status(&root_url, &mut rx).await });

    let server_task = async {
        // Upstream identity returns a reverse-proxy internal URL with foreign host and different prefix.
        expect_get(
            &mut server,
            &format!("/jenkins/{encoded_top}/11/api/json?tree=number,url"),
        )
        .await
        .respond_ok(
            json!({
                "number": 11,
                "url": format!("http://internal-jenkins.invalid:8080/internal-ci/{encoded_top}/11/")
            })
            .to_string(),
        );

        expect_get(&mut server, &format!("/jenkins/{encoded_top}/11/api/json"))
            .await
            .respond_ok(r#"{"building":false,"result":"SUCCESS"}"#);

        // Downstream console link uses a Jenkins view link under /jenkins.
        expect_get(
            &mut server,
            &format!("/jenkins/{encoded_top}/11/logText/progressiveHtml?start=0"),
        )
        .await
        .respond_console(
            "<span>Scheduling project: <a href='/jenkins/view/Release/job/child/'>Child</a></span>\n",
            80,
        );

        // Lookup must resolve to canonical /jenkins/job/child and strictly match full encoded job path + number 11.
        let req = server.next_request().await;
        assert_eq!(req.method, "GET");
        assert!(
            req.path.starts_with("/jenkins/job/child/api/json?tree=builds"),
            "unexpected lookup path: {}",
            req.path
        );
        req.respond_ok(
            json!({
                "builds": [
                    {
                        "number": 21,
                        "url": "http://foreign-host.invalid:9999/internal-ci/job/child/21/",
                        "building": false,
                        "result": "SUCCESS",
                        "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/other/job/%E5%8F%91%E5%B8%83/"}]}]
                    },
                    {
                        "number": 22,
                        "url": "http://foreign-host.invalid:9999/internal-ci/job/child/22/",
                        "building": false,
                        "result": "SUCCESS",
                        "actions": [{"causes": [{"upstreamBuild": 12, "upstreamUrl": format!("{encoded_top}/")}]}]
                    },
                    {
                        "number": 23,
                        "url": "http://foreign-host.invalid:9999/internal-ci/job/child/23/",
                        "building": false,
                        "result": "SUCCESS",
                        "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": format!("{encoded_top}/")}]}]
                    }
                ]
            })
            .to_string(),
        );

        // Downstream build #23 must be polled on the configured origin and /jenkins context path.
        expect_get(&mut server, "/jenkins/job/child/23/api/json?tree=number,url")
            .await
            .respond_ok(
                json!({
                    "number": 23,
                    "url": "http://foreign-host.invalid:9999/internal-ci/job/child/23/"
                })
                .to_string(),
            );
        expect_get(&mut server, "/jenkins/job/child/23/api/json")
            .await
            .respond_ok(r#"{"building":false,"result":"SUCCESS"}"#);
        expect_get(&mut server, "/jenkins/job/child/23/logText/progressiveHtml?start=0")
            .await
            .respond_console("child ok\n", 9);
    };

    let (poll_res, ()) = timeout(Duration::from_secs(6), async { tokio::join!(polling, server_task) })
        .await
        .expect("context-path downstream polling timed out");
    poll_res.unwrap().unwrap();
    server.expect_no_request(Duration::from_millis(120)).await;
}

#[tokio::test]
async fn poll_build_status_downstream_cancel_under_context_path_uses_configured_origin() {
    use std::sync::Arc;
    use tokio::sync::oneshot;

    let mut server = MockJenkinsServer::start().await;
    let base_url = format!("{}/jenkins", server.url());
    let client = Arc::new(follow_downstream_client(&base_url));
    let root_url = format!("{base_url}/job/top/11");
    let (tx, mut rx) = mpsc::channel(8);

    let polling_client = client.clone();
    let polling = tokio::spawn(async move { polling_client.poll_build_status(&root_url, &mut rx).await });

    let cancel_client = client.clone();
    let server_task = async {
        expect_get(&mut server, "/jenkins/job/top/11/api/json?tree=number,url")
            .await
            .respond_ok(json!({ "number": 11, "url": format!("{base_url}/job/top/11/") }).to_string());
        expect_get(&mut server, "/jenkins/job/top/11/api/json")
            .await
            .respond_ok(r#"{"building":false,"result":"SUCCESS"}"#);
        expect_get(&mut server, "/jenkins/job/top/11/logText/progressiveHtml?start=0")
            .await
            .respond_console(
                "<span>Scheduling project: <a href='/jenkins/job/child/'>Child</a></span>\n",
                72,
            );

        let req = server.next_request().await;
        assert_eq!(req.method, "GET");
        assert!(req.path.starts_with("/jenkins/job/child/api/json?tree=builds"));
        req.respond_ok(
            json!({
                "builds": [{
                    "number": 23,
                    "url": "http://foreign-host.invalid:9999/job/child/23/",
                    "building": true,
                    "result": null,
                    "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/top/"}]}]
                }]
            })
            .to_string(),
        );

        // Enter downstream build #23 and pause polling while running.
        expect_get(&mut server, "/jenkins/job/child/23/api/json?tree=number,url")
            .await
            .respond_ok(json!({ "number": 23, "url": "http://foreign-host.invalid:9999/job/child/23/" }).to_string());
        expect_get(&mut server, "/jenkins/job/child/23/api/json")
            .await
            .respond_ok(r#"{"building":true}"#);
        let (ack_tx, ack_rx) = oneshot::channel();
        tx.send(Event::StopSpinner(ack_tx)).await.unwrap();
        expect_get(&mut server, "/jenkins/job/child/23/logText/progressiveHtml?start=0")
            .await
            .respond_console("child running...\n", 17);
        timeout(Duration::from_secs(2), ack_rx).await.unwrap().unwrap();

        // Cancel active target: stop POST must target configured origin and /jenkins context path.
        let cancel_handle = tokio::spawn(async move { cancel_client.cancel_build(None).await });
        let stop_req = server.next_request().await;
        assert_eq!(stop_req.method, "POST");
        assert_eq!(stop_req.path, "/jenkins/job/child/23/stop");
        stop_req.respond_ok("");
        timeout(Duration::from_secs(2), cancel_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        tx.send(Event::CancelPolling).await.unwrap();
    };

    let (poll_res, ()) = timeout(Duration::from_secs(8), async { tokio::join!(polling, server_task) })
        .await
        .expect("context-path downstream cancel timed out");
    let err = poll_res.unwrap().expect_err("cancelled downstream should return error");
    assert!(err.to_string().contains("cancelled!"), "unexpected error: {err}");
    server.expect_no_request(Duration::from_millis(120)).await;
}

#[tokio::test]
async fn poll_build_status_distinguishes_context_prefix_from_same_named_folder_and_handles_relative_hrefs() {
    // 1. Base `/job/team`, upstream `/job/team/job/top/11` vs `/job/team/job/team/job/top/11`:
    //    candidate #52 (cause=job/team/job/top/) precedes #42 (cause=job/top/).
    for (upstream_rel, expected_build_number) in [("job/top", 42u64), ("job/team/job/top", 52u64)] {
        let mut server = MockJenkinsServer::start().await;
        let base_url = format!("{}/job/team", server.url());
        let client = follow_downstream_client(&base_url);
        let root_url = format!("{base_url}/{upstream_rel}/11");
        let (_tx, mut rx) = mpsc::channel(8);

        let polling = tokio::spawn(async move { client.poll_build_status(&root_url, &mut rx).await });

        let server_task = async {
            expect_get(
                &mut server,
                &format!("/job/team/{upstream_rel}/11/api/json?tree=number,url"),
            )
            .await
            .respond_ok(json!({ "number": 11, "url": format!("{base_url}/{upstream_rel}/11/") }).to_string());
            expect_get(&mut server, &format!("/job/team/{upstream_rel}/11/api/json"))
                .await
                .respond_ok(r#"{"building":false,"result":"SUCCESS"}"#);
            // Relative `href='job/stage/'` (no leading slash) must be extracted and resolved cleanly.
            expect_get(
                &mut server,
                &format!("/job/team/{upstream_rel}/11/logText/progressiveHtml?start=0"),
            )
            .await
            .respond_console("<span>Scheduling project: <a href='job/stage/'>Stage</a></span>\n", 64);

            let req = server.next_request().await;
            assert_eq!(req.method, "GET");
            assert!(
                req.path.starts_with("/job/team/job/stage/api/json?tree=builds"),
                "unexpected lookup path: {}",
                req.path
            );
            req.respond_ok(
                json!({
                    "builds": [
                        {
                            "number": 52,
                            "url": format!("{base_url}/job/stage/52/"),
                            "building": false,
                            "result": "SUCCESS",
                            "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/team/job/top/"}]}]
                        },
                        {
                            "number": 42,
                            "url": format!("{base_url}/job/stage/42/"),
                            "building": false,
                            "result": "SUCCESS",
                            "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/top/"}]}]
                        }
                    ]
                })
                .to_string(),
            );

            expect_get(
                &mut server,
                &format!("/job/team/job/stage/{expected_build_number}/api/json?tree=number,url"),
            )
            .await
            .respond_ok(
                json!({
                    "number": expected_build_number,
                    "url": format!("{base_url}/job/stage/{expected_build_number}/")
                })
                .to_string(),
            );
            expect_get(
                &mut server,
                &format!("/job/team/job/stage/{expected_build_number}/api/json"),
            )
            .await
            .respond_ok(r#"{"building":false,"result":"SUCCESS"}"#);
            expect_get(
                &mut server,
                &format!("/job/team/job/stage/{expected_build_number}/logText/progressiveHtml?start=0"),
            )
            .await
            .respond_console("stage ok\n", 9);
        };

        let (poll_res, ()) = timeout(Duration::from_secs(6), async { tokio::join!(polling, server_task) })
            .await
            .expect("job/team folder collision test timed out");
        poll_res.unwrap().unwrap();
        server.expect_no_request(Duration::from_millis(120)).await;
    }

    // 2. Context-prefixed relative `href='jenkins/job/folder/job/stage/'` under `/jenkins`
    //    must not duplicate `/jenkins/jenkins/`.
    let mut server = MockJenkinsServer::start().await;
    let base_url = format!("{}/jenkins", server.url());
    let client = follow_downstream_client(&base_url);
    let root_url = format!("{base_url}/job/top/11");
    let (_tx, mut rx) = mpsc::channel(8);

    let polling = tokio::spawn(async move { client.poll_build_status(&root_url, &mut rx).await });
    let server_task = async {
        expect_get(&mut server, "/jenkins/job/top/11/api/json?tree=number,url")
            .await
            .respond_ok(json!({ "number": 11, "url": format!("{base_url}/job/top/11/") }).to_string());
        expect_get(&mut server, "/jenkins/job/top/11/api/json")
            .await
            .respond_ok(r#"{"building":false,"result":"SUCCESS"}"#);
        expect_get(&mut server, "/jenkins/job/top/11/logText/progressiveHtml?start=0")
            .await
            .respond_console(
                "<span>Scheduling project: <a href='jenkins/job/folder/job/stage/'>Folder Stage</a></span>\n",
                88,
            );

        let req = server.next_request().await;
        assert_eq!(req.method, "GET");
        assert!(
            req.path
                .starts_with("/jenkins/job/folder/job/stage/api/json?tree=builds"),
            "unexpected lookup path: {}",
            req.path
        );
        req.respond_ok(
            json!({
                "builds": [{
                    "number": 7,
                    "url": format!("{base_url}/job/folder/job/stage/7/"),
                    "building": false,
                    "result": "SUCCESS",
                    "actions": [{"causes": [{"upstreamBuild": 11, "upstreamUrl": "job/top/"}]}]
                }]
            })
            .to_string(),
        );

        expect_get(&mut server, "/jenkins/job/folder/job/stage/7/api/json?tree=number,url")
            .await
            .respond_ok(json!({ "number": 7, "url": format!("{base_url}/job/folder/job/stage/7/") }).to_string());
        expect_get(&mut server, "/jenkins/job/folder/job/stage/7/api/json")
            .await
            .respond_ok(r#"{"building":false,"result":"SUCCESS"}"#);
        expect_get(
            &mut server,
            "/jenkins/job/folder/job/stage/7/logText/progressiveHtml?start=0",
        )
        .await
        .respond_console("folder stage ok\n", 16);
    };

    let (poll_res, ()) = timeout(Duration::from_secs(6), async { tokio::join!(polling, server_task) })
        .await
        .expect("context-prefixed relative href test timed out");
    poll_res.unwrap().unwrap();
    server.expect_no_request(Duration::from_millis(120)).await;
}
