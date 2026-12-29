mod common;

use std::collections::HashMap;
use std::time::Duration;

use common::mock_jenkins::{ExpectedExchange, MockJenkinsServer, MockResponse, ScriptedJenkinsServer};
use jenkins::constants::{ParamType, DEFAULT_PARAM_VALUE};
use jenkins::jenkins::{client::JenkinsClient, ParamInfo};
use jenkins::models::CookieRefreshConfig;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const JOB_PARAMETERS_CONFIG_XML: &str = include_str!("fixtures/job_parameters_config.xml");
const JOB_PARAMETERS_API_JSON: &str = include_str!("fixtures/job_parameters_api.json");

fn demo_project_json(base_url: &str) -> String {
    json!({
        "_class": "hudson.model.FreeStyleProject",
        "name": "demo",
        "displayName": "Demo Job",
        "url": format!("{base_url}/job/demo/")
    })
    .to_string()
}

#[tokio::test]
async fn cookie_refresh_runs_once_before_first_request_and_updates_cookie_header() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=fresh-1; Path=/; HttpOnly"),
        ),
        ExpectedExchange::new(
            "GET",
            "/job/demo/api/json",
            MockResponse::ok(demo_project_json("http://example")),
        )
        .expect_header("Cookie", "session=fresh-1"),
        ExpectedExchange::new(
            "GET",
            "/job/demo/api/json",
            MockResponse::ok(demo_project_json("http://example")),
        )
        .expect_header("Cookie", "session=fresh-1"),
    ])
    .await;

    // Initial cookie and cookie_updates are both empty, so CookieStore has persist_keys = None
    // and never reads or writes the user's real config file.
    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        ..Default::default()
    };

    let client = JenkinsClient::new(server.url(), None, None, Some(refresh_config), None);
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
}

#[tokio::test]
async fn cookie_refresh_retries_after_401_and_sends_rotated_cookie() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=v1; Path=/; HttpOnly"),
        ),
        ExpectedExchange::new(
            "GET",
            "/job/demo/api/json",
            MockResponse::status("401 Unauthorized", "expired"),
        )
        .expect_header("Cookie", "session=v1"),
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=v2; Path=/; HttpOnly"),
        )
        .expect_header("Cookie", "session=v1"),
        ExpectedExchange::new(
            "GET",
            "/job/demo/api/json",
            MockResponse::ok(demo_project_json("http://example")),
        )
        .expect_header("Cookie", "session=v2"),
    ])
    .await;

    // Initial cookie and cookie_updates are both empty, so CookieStore has persist_keys = None
    // and never reads or writes the user's real config file.
    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        ..Default::default()
    };

    let client = JenkinsClient::new(server.url(), None, None, Some(refresh_config), None);
    let job_url = format!("{}/job/demo", server.url());

    let project = client.get_project(&job_url).await.unwrap();
    assert_eq!(project.name, "demo");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests.iter().filter(|req| req.path == "/auth/refresh").count(),
        2,
        "expected one initial refresh and one refresh triggered by 401"
    );
}

#[tokio::test]
async fn get_job_parameters_reads_config_xml_and_sets_job_url() {
    let server = ScriptedJenkinsServer::start(vec![ExpectedExchange::new(
        "GET",
        "/job/demo/config.xml",
        MockResponse::ok(JOB_PARAMETERS_CONFIG_XML),
    )])
    .await;

    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    let job_url = format!("{}/job/demo", server.url());

    let params = client.get_job_parameters(&job_url).await.unwrap();
    assert_eq!(client.job_url.as_deref(), Some(job_url.as_str()));
    assert_eq!(params.len(), 5);
    assert_eq!(params[0].name, "Git_Branch");
    assert_eq!(params[0].default_value.as_deref(), Some("master"));
    assert_eq!(params[0].trim, Some(true));
    assert_eq!(
        params
            .iter()
            .find(|p| p.name == "Password test")
            .and_then(|p| p.default_value.as_deref()),
        Some(DEFAULT_PARAM_VALUE)
    );

    server.finish().await;
}

#[tokio::test]
async fn get_job_parameters_falls_back_to_json_api_when_config_xml_returns_403() {
    let expected_json_path = "/job/demo/api/json?tree=property[_class,parameterDefinitions[name,description,defaultParameterValue[value],choices,trim,credentialType,required,projectName,filter,_class,type]]";
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "GET",
            "/job/demo/config.xml",
            MockResponse::status("403 Forbidden", "no read config permission"),
        ),
        ExpectedExchange::new("GET", expected_json_path, MockResponse::ok(JOB_PARAMETERS_API_JSON)),
    ])
    .await;

    let mut client = JenkinsClient::new(server.url(), None, None, None, None);
    let job_url = format!("{}/job/demo", server.url());

    let params = client.get_job_parameters(&job_url).await.unwrap();
    assert_eq!(client.job_url.as_deref(), Some(job_url.as_str()));
    assert_eq!(params.len(), 5);
    assert_eq!(
        params
            .iter()
            .find(|p| p.name == "GIT_BRANCH")
            .and_then(|p| p.default_value.as_deref()),
        Some("main")
    );
    assert!(params
        .iter()
        .all(|p| p.name != "Credentials" && p.name != "RUN_BUILD" && p.name != "FILE_UPLOAD"));

    server.finish().await;
}

#[tokio::test]
async fn trigger_build_sends_encoded_form_and_filters_default_param_value() {
    let server = ScriptedJenkinsServer::start(vec![ExpectedExchange::new(
        "POST",
        "/job/demo/buildWithParameters",
        MockResponse::created("/queue/item/77/"),
    )
    .expect_header("Content-Type", "application/x-www-form-urlencoded")])
    .await;

    let client = JenkinsClient::new(server.url(), None, None, None, None);
    let job_url = format!("{}/job/demo", server.url());
    let params = HashMap::from([
        (
            "GIT_BRANCH".to_string(),
            ParamInfo {
                value: "release/2.0".to_string(),
                r#type: ParamType::String,
            },
        ),
        (
            "NOTE".to_string(),
            ParamInfo {
                value: "a & b=c".to_string(),
                r#type: ParamType::String,
            },
        ),
        (
            "SECRET".to_string(),
            ParamInfo {
                value: DEFAULT_PARAM_VALUE.to_string(),
                r#type: ParamType::Password,
            },
        ),
    ]);

    let location = client.trigger_build(&job_url, params).await.unwrap();
    assert_eq!(location, "/queue/item/77/");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    let form_pairs: HashMap<String, String> = url::form_urlencoded::parse(requests[0].body.as_bytes())
        .into_owned()
        .collect();
    assert_eq!(form_pairs.len(), 2);
    assert_eq!(form_pairs.get("GIT_BRANCH").map(String::as_str), Some("release/2.0"));
    assert_eq!(form_pairs.get("NOTE").map(String::as_str), Some("a & b=c"));
    assert!(!form_pairs.contains_key("SECRET"));
}

#[tokio::test]
async fn trigger_build_uses_plain_build_endpoint_when_all_params_are_default_value() {
    let server = ScriptedJenkinsServer::start(vec![ExpectedExchange::new(
        "POST",
        "/job/demo/build",
        MockResponse::created("/queue/item/78/"),
    )])
    .await;

    let client = JenkinsClient::new(server.url(), None, None, None, None);
    let job_url = format!("{}/job/demo", server.url());
    let params = HashMap::from([(
        "SECRET".to_string(),
        ParamInfo {
            value: DEFAULT_PARAM_VALUE.to_string(),
            r#type: ParamType::Password,
        },
    )]);

    let location = client.trigger_build(&job_url, params).await.unwrap();
    assert_eq!(location, "/queue/item/78/");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].body.is_empty());
}

#[tokio::test]
async fn get_projects_recursively_flattens_folders_and_filters_job_types() {
    let expected_tree_path = "/api/json?tree=jobs[name,displayName,url,_class,jobs[name,displayName,url,_class,jobs[name,displayName,url,_class,jobs[name,displayName,url,_class,jobs[name,displayName,url,_class,jobs[name,displayName,url,_class]]]]]]&pretty=false";
    let payload = json!({
        "jobs": [
            {
                "_class": "hudson.model.FreeStyleProject",
                "name": "root-free",
                "displayName": "Root Free",
                "url": "http://jenkins.local/job/root-free/"
            },
            {
                "_class": "org.jenkinsci.plugins.workflow.multibranch.WorkflowMultiBranchProject",
                "name": "auto-mb",
                "displayName": "Auto MB",
                "url": "http://jenkins.local/job/auto-mb/"
            },
            {
                "_class": "com.example.UnknownProject",
                "name": "unknown-item",
                "displayName": "Unknown",
                "url": "http://jenkins.local/job/unknown-item/"
            },
            {
                "_class": "com.cloudbees.hudson.plugins.folder.Folder",
                "name": "team-a",
                "displayName": "Team A",
                "url": "http://jenkins.local/job/team-a/",
                "jobs": [
                    {
                        "_class": "org.jenkinsci.plugins.workflow.job.WorkflowJob",
                        "name": "deploy",
                        "displayName": "Deploy",
                        "url": "http://jenkins.local/job/team-a/job/deploy/"
                    },
                    {
                        "_class": "com.cloudbees.hudson.plugins.folder.Folder",
                        "name": "sub-dir",
                        "displayName": "Sub Dir",
                        "url": "http://jenkins.local/job/team-a/job/sub-dir/",
                        "jobs": [
                            {
                                "_class": "hudson.model.FreeStyleProject",
                                "name": "billing",
                                "displayName": "Billing",
                                "url": "http://jenkins.local/job/team-a/job/sub-dir/job/billing/"
                            },
                            {
                                "_class": "jenkins.branch.OrganizationFolder",
                                "name": "org-scan",
                                "displayName": "Org Scan",
                                "url": "http://jenkins.local/job/team-a/job/sub-dir/job/org-scan/"
                            }
                        ]
                    },
                    {
                        "_class": "com.cloudbees.hudson.plugins.folder.Folder",
                        "name": "empty-folder",
                        "displayName": "Empty",
                        "url": "http://jenkins.local/job/team-a/job/empty-folder/"
                    }
                ]
            }
        ]
    });

    let server = ScriptedJenkinsServer::start(vec![ExpectedExchange::new(
        "GET",
        expected_tree_path,
        MockResponse::ok(payload.to_string()),
    )])
    .await;

    let client = JenkinsClient::new(server.url(), None, None, None, None);
    let projects = client.get_projects().await.unwrap();

    let names: Vec<&str> = projects.iter().map(|job| job.name.as_str()).collect();
    let urls: Vec<&str> = projects.iter().map(|job| job.url.as_str()).collect();
    assert_eq!(names, vec!["root-free", "team-a/deploy", "team-a/sub-dir/billing"]);
    assert_eq!(
        urls,
        vec![
            "http://jenkins.local/job/root-free/",
            "http://jenkins.local/job/team-a/job/deploy/",
            "http://jenkins.local/job/team-a/job/sub-dir/job/billing/",
        ]
    );

    server.finish().await;
}

#[tokio::test]
async fn mock_server_reads_segmented_content_length_body_and_rejects_truncated_body() {
    let mut server = MockJenkinsServer::start().await;
    let addr = server.url().strip_prefix("http://").unwrap().to_string();

    // 1. Segmented TCP delivery of headers + Content-Length body.
    let mut stream = TcpStream::connect(&addr).await.unwrap();
    let body = "GIT_BRANCH=main&NOTE=hello+world";
    let head = format!(
        "POST /job/demo/buildWithParameters HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    stream.write_all(&body.as_bytes()[..12]).await.unwrap();
    stream.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    stream.write_all(&body.as_bytes()[12..]).await.unwrap();
    stream.flush().await.unwrap();

    let req = server.next_request().await;
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/job/demo/buildWithParameters");
    assert_eq!(req.body, body);
    req.respond(MockResponse::no_content());

    // 2. Truncated body closed before Content-Length bytes arrive should be dropped.
    let mut truncated = TcpStream::connect(&addr).await.unwrap();
    truncated
        .write_all(b"POST /job/demo/build HTTP/1.1\r\nHost: localhost\r\nContent-Length: 20\r\n\r\nshort")
        .await
        .unwrap();
    truncated.shutdown().await.unwrap();
    server.expect_no_request(Duration::from_millis(80)).await;
}

#[tokio::test]
async fn post_403_crumb_then_403_refresh_fetches_fresh_crumb_and_preserves_form() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=1; Path=/; HttpOnly"),
        ),
        ExpectedExchange::new(
            "POST",
            "/job/demo/buildWithParameters",
            MockResponse::status("403 Forbidden", "missing crumb"),
        )
        .expect_header("Cookie", "session=1"),
        ExpectedExchange::new(
            "GET",
            "/crumbIssuer/api/json",
            MockResponse::ok(r#"{"crumbRequestField":"Jenkins-Crumb","crumb":"crumb-1"}"#),
        )
        .expect_header("Cookie", "session=1"),
        ExpectedExchange::new(
            "POST",
            "/job/demo/buildWithParameters",
            MockResponse::status("403 Forbidden", "stale session"),
        )
        .expect_header("Cookie", "session=1")
        .expect_header("Jenkins-Crumb", "crumb-1"),
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=2; Path=/; HttpOnly"),
        )
        .expect_header("Cookie", "session=1"),
        ExpectedExchange::new(
            "GET",
            "/crumbIssuer/api/json",
            MockResponse::ok(r#"{"crumbRequestField":"X-New-Crumb","crumb":"crumb-2"}"#),
        )
        .expect_header("Cookie", "session=2"),
        ExpectedExchange::new(
            "POST",
            "/job/demo/buildWithParameters",
            MockResponse::created("/queue/item/99/"),
        )
        .expect_header("Cookie", "session=2")
        .expect_header("X-New-Crumb", "crumb-2"),
    ])
    .await;

    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        ..Default::default()
    };
    let client = JenkinsClient::new(server.url(), None, None, Some(refresh_config), None);
    let params = HashMap::from([(
        "BRANCH".to_string(),
        ParamInfo {
            value: "main".to_string(),
            r#type: ParamType::String,
        },
    )]);

    let location = client
        .trigger_build(&format!("{}/job/demo", server.url()), params)
        .await
        .unwrap();
    assert_eq!(location, "/queue/item/99/");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 7);
    assert_eq!(requests[1].header("jenkins-crumb"), None);
    assert_eq!(requests[6].header("jenkins-crumb"), None);
    assert_eq!(requests[6].header("x-new-crumb"), Some("crumb-2"));
    for idx in [1, 3, 6] {
        assert_eq!(requests[idx].body, "BRANCH=main");
    }
}

#[tokio::test]
async fn post_403_crumb_refresh_without_new_crumb_retries_without_stale_crumb() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=1; Path=/; HttpOnly"),
        ),
        ExpectedExchange::new(
            "POST",
            "/job/demo/build",
            MockResponse::status("403 Forbidden", "missing crumb"),
        )
        .expect_header("Cookie", "session=1"),
        ExpectedExchange::new(
            "GET",
            "/crumbIssuer/api/json",
            MockResponse::ok(r#"{"crumbRequestField":"Jenkins-Crumb","crumb":"crumb-1"}"#),
        )
        .expect_header("Cookie", "session=1"),
        ExpectedExchange::new(
            "POST",
            "/job/demo/build",
            MockResponse::status("401 Unauthorized", "expired"),
        )
        .expect_header("Cookie", "session=1")
        .expect_header("Jenkins-Crumb", "crumb-1"),
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=2; Path=/; HttpOnly"),
        )
        .expect_header("Cookie", "session=1"),
        ExpectedExchange::new(
            "GET",
            "/crumbIssuer/api/json",
            MockResponse::status("404 Not Found", "crumb issuer unavailable"),
        )
        .expect_header("Cookie", "session=2"),
        ExpectedExchange::new(
            "POST",
            "/job/demo/build",
            MockResponse::status("403 Forbidden", "still forbidden"),
        )
        .expect_header("Cookie", "session=2"),
    ])
    .await;

    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        ..Default::default()
    };
    let client = JenkinsClient::new(server.url(), None, None, Some(refresh_config), None);

    let err = client
        .trigger_build(&format!("{}/job/demo", server.url()), HashMap::new())
        .await
        .expect_err("persistent 403 after refresh should fail");
    assert!(err.to_string().contains("403"), "unexpected error: {err}");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 7);
    assert_eq!(
        requests[6].header("jenkins-crumb"),
        None,
        "post-refresh retry must not send stale crumb when fresh crumb is unavailable"
    );
}

#[tokio::test]
async fn post_403_crumb_refresh_propagates_invalid_crumb_json_without_retrying_post() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=1; Path=/; HttpOnly"),
        ),
        ExpectedExchange::new(
            "POST",
            "/job/demo/build",
            MockResponse::status("403 Forbidden", "missing crumb"),
        )
        .expect_header("Cookie", "session=1"),
        ExpectedExchange::new(
            "GET",
            "/crumbIssuer/api/json",
            MockResponse::ok(r#"{"crumbRequestField":"Jenkins-Crumb","crumb":"crumb-1"}"#),
        )
        .expect_header("Cookie", "session=1"),
        ExpectedExchange::new(
            "POST",
            "/job/demo/build",
            MockResponse::status("403 Forbidden", "stale session"),
        )
        .expect_header("Cookie", "session=1")
        .expect_header("Jenkins-Crumb", "crumb-1"),
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=2; Path=/; HttpOnly"),
        )
        .expect_header("Cookie", "session=1"),
        ExpectedExchange::new("GET", "/crumbIssuer/api/json", MockResponse::ok("not-json"))
            .expect_header("Cookie", "session=2"),
    ])
    .await;

    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        ..Default::default()
    };
    let client = JenkinsClient::new(server.url(), None, None, Some(refresh_config), None);

    let err = client
        .trigger_build(&format!("{}/job/demo", server.url()), HashMap::new())
        .await
        .expect_err("malformed crumb response should fail without blind POST retry");
    assert!(!err.to_string().is_empty());

    let requests = server.finish().await;
    assert_eq!(requests.len(), 6);
}

#[tokio::test]
async fn post_500_does_not_retry_or_refresh() {
    let server = ScriptedJenkinsServer::start(vec![
        ExpectedExchange::new(
            "POST",
            "/auth/refresh",
            MockResponse::ok("").with_header("Set-Cookie", "session=1; Path=/; HttpOnly"),
        ),
        ExpectedExchange::new(
            "POST",
            "/job/demo/build",
            MockResponse::status("500 Internal Server Error", "boom"),
        )
        .expect_header("Cookie", "session=1"),
    ])
    .await;

    let refresh_config = CookieRefreshConfig {
        url: format!("{}/auth/refresh", server.url()),
        method: "POST".to_string(),
        ..Default::default()
    };
    let client = JenkinsClient::new(server.url(), None, None, Some(refresh_config), None);

    let err = client
        .trigger_build(&format!("{}/job/demo", server.url()), HashMap::new())
        .await
        .expect_err("HTTP 500 on POST should fail without retry");
    assert!(err.to_string().contains("500"), "unexpected error: {err}");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
}
