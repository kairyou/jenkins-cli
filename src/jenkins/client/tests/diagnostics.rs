use std::collections::HashMap;

use crate::models::{CookieRefreshConfig, CookieRefreshRequest};
use crate::test_support::mock_jenkins::{ExpectedExchange, MockResponse, ScriptedJenkinsServer};

use super::super::cancellation::{format_state_for_debug, format_target_for_debug};
use super::super::polling::should_emit_retry_warning;
use super::super::target::{ActiveTarget, TargetState};
use super::super::JenkinsClient;

#[tokio::test]
async fn cookie_refresh_header_only_succeeds_even_when_response_body_truncates() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("ok")
                .with_header("X-Foo", "fresh-header-token")
                .with_header("Content-Length", "70"),
        ),
        ExpectedExchange::new("POST", "/job/demo/build", MockResponse::created("/queue/item/99/")),
    ])
    .await;

    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        cookie_updates: HashMap::from([("session".to_string(), "header:X-Foo".to_string())]),
        ..Default::default()
    };
    let mut client = JenkinsClient::new(server.url(), None, None, Some(refresh_config), None);
    client.set_cookie_persist_target(None);

    let location = client
        .trigger_build(&format!("{}/job/demo", server.url()), HashMap::new())
        .await
        .expect("header-only refresh should ignore truncated body");
    assert_eq!(location, "/queue/item/99/");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("cookie"), Some("session=fresh-header-token"));
}

#[tokio::test]
async fn cookie_refresh_extraction_and_template_errors_omit_secrets_and_names() {
    let sibling_secret = "SIBLING_SECRET_令牌_🔒";
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/auth/refresh?api_key=QUERY_SECRET",
            MockResponse::ok(format!(r#"{{"other":"{sibling_secret}"}}"#)),
        ),
        ExpectedExchange::new("POST", "/auth/refresh", MockResponse::ok("token=RAW_BODY_SECRET")),
    ])
    .await;

    // Missing JSON token must not leak sibling secrets, JSON path, cookie name, or query string.
    let refresh_cfg = CookieRefreshConfig {
        url: format!("{}/auth/refresh?api_key=QUERY_SECRET", server.url()),
        method: "POST".to_string(),
        cookie_updates: HashMap::from([("session_cookie".to_string(), "body.json:secret.path.token".to_string())]),
        ..Default::default()
    };
    let client = JenkinsClient::new(server.url(), None, None, Some(refresh_cfg), None);
    let err = format!(
        "{:#}",
        client
            .trigger_build(&format!("{}/job/demo", server.url()), HashMap::new())
            .await
            .unwrap_err()
    );
    assert_eq!(err, "Missing token in JSON response");

    // Invalid regex must not echo regex pattern or response body.
    let bad_regex_cfg = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        cookie_updates: HashMap::from([("session".to_string(), "body.regex:(REGEX_SECRET[".to_string())]),
        ..Default::default()
    };
    let client = JenkinsClient::new(server.url(), None, None, Some(bad_regex_cfg), None);
    let err = format!(
        "{:#}",
        client
            .trigger_build(&format!("{}/job/demo", server.url()), HashMap::new())
            .await
            .unwrap_err()
    );
    assert_eq!(err, "Invalid regex in cookie_updates spec");
    server.finish().await;

    // Unclosed template, missing cookie, and invalid custom header value omit raw values & names.
    for (cfg, expected) in [
        (
            CookieRefreshConfig {
                url: "http://127.0.0.1:9/auth?secret=TEMPLATE_SECRET&t=${cookie.jwt".to_string(),
                method: "POST".to_string(),
                ..Default::default()
            },
            "Invalid cookie_refresh template syntax",
        ),
        (
            CookieRefreshConfig {
                url: "http://127.0.0.1:9/sessions/${cookie.SECRET_COOKIE_NAME}/refresh".to_string(),
                method: "POST".to_string(),
                ..Default::default()
            },
            "Missing cookie value required by cookie_refresh template",
        ),
        (
            CookieRefreshConfig {
                url: "http://127.0.0.1:9/auth".to_string(),
                method: "POST".to_string(),
                request: CookieRefreshRequest {
                    headers: HashMap::from([("X-Secret-Header".to_string(), "HEADER_SECRET\r\ninjected".to_string())]),
                    ..Default::default()
                },
                ..Default::default()
            },
            "Invalid HTTP header value",
        ),
    ] {
        let client = JenkinsClient::new("http://127.0.0.1:9", None, None, Some(cfg), None);
        let err = format!(
            "{:#}",
            client
                .trigger_build("http://127.0.0.1:9/job/demo", HashMap::new())
                .await
                .unwrap_err()
        );
        assert_eq!(err, expected);
    }
}

#[tokio::test]
async fn http_status_and_location_errors_keep_single_code_and_omit_urls_and_bodies() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/job/demo/build",
            MockResponse::created("//alice:LOC_PASS@127.0.0.1/secret-path?tok=LOC_QUERY"),
        ),
        ExpectedExchange::new(
            "GET",
            "/job/secret-path-canary/api/json",
            MockResponse::status("401 Unauthorized", "HTTP_BODY_SECRET"),
        ),
        ExpectedExchange::new(
            "GET",
            "/job/secret-path-canary/api/json",
            MockResponse::status("403 Forbidden", "HTTP_BODY_SECRET"),
        ),
        ExpectedExchange::new(
            "GET",
            "/job/secret-path-canary/api/json",
            MockResponse::status("404 Not Found", "HTTP_BODY_SECRET"),
        ),
    ])
    .await;
    let client = JenkinsClient::new(server.url(), None, None, None, None);

    let loc_err = format!(
        "{:#}",
        client
            .trigger_build(&format!("{}/job/demo", server.url()), HashMap::new())
            .await
            .unwrap_err()
    );
    assert_eq!(loc_err, "Invalid queue Location header");

    for (expected_http, forbidden_dup) in [
        ("HTTP 401 Unauthorized", "(401)"),
        ("HTTP 403 Forbidden", "(403)"),
        ("HTTP 404 Not Found", "(404)"),
    ] {
        let err = format!(
            "{:#}",
            client
                .get_project(&format!("{}/job/secret-path-canary", server.url()))
                .await
                .unwrap_err()
        );
        assert_eq!(err.matches(expected_http).count(), 1, "err: {err}");
        assert!(!err.contains(forbidden_dup), "duplicate status code in: {err}");
        assert!(!err.contains("secret-path-canary"), "URL leaked: {err}");
        assert!(!err.contains("HTTP_BODY_SECRET"), "body leaked: {err}");
    }
    server.finish().await;
}

#[test]
fn polling_warning_schedule_is_bounded_and_cancel_debug_redacts_values() {
    assert_eq!(should_emit_retry_warning(1), Some(false));
    assert_eq!(should_emit_retry_warning(2), None);
    assert_eq!(should_emit_retry_warning(5), Some(false));
    assert_eq!(should_emit_retry_warning(10), None);
    assert_eq!(should_emit_retry_warning(15), Some(true));
    for n in 16..=100 {
        assert_eq!(should_emit_retry_warning(n), None, "warning not bounded at {n}");
    }

    assert_eq!(
        format_target_for_debug(&Some(ActiveTarget::Build(
            "https://alice:CANCEL_PASS@ci.example.com/job/secret-path/11?token=CANCEL_QUERY".to_string(),
        ))),
        "Build"
    );
    assert_eq!(
        format_state_for_debug(&TargetState::Completed {
            id: Some(11),
            result: Some("SUCCESS".to_string()),
        }),
        "Completed(id=Some(11), result=SUCCESS)"
    );
    let untrusted = format_state_for_debug(&TargetState::Completed {
        id: Some(11),
        result: Some("SECRET_ARBITRARY_RESULT_中文".to_string()),
    });
    assert_eq!(untrusted, "Completed(id=Some(11), result=<other>)");
}
