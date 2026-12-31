use std::time::Duration;

use super::{assert_none_present, job_metadata_json, write_minimal_preset, IsolatedHome};
use crate::common::fixtures::QUEUE_99_EXECUTABLE_11_JSON;
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};

const BUILD_TIMEOUT: Duration = Duration::from_secs(15);

fn extract_log_url_lines(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("Log URL:"))
        .map(str::to_string)
        .collect()
}

fn write_downstream_config(home: &IsolatedHome, service_url: &str, enable_history: bool) {
    home.write_config(&format!(
        "[config]\nlocale = \"en-US\"\ncheck_update = false\nenable_history = {enable_history}\n\
         follow_downstream = true\n\n[[jenkins]]\nname = \"primary\"\nurl = \"{service_url}\"\n\
         user = \"alice\"\ntoken = \"api-token\"\n"
    ));
}

fn lookup_response(number: Option<u64>, url: &str, upstream_build: u64, upstream_url: &str) -> MockResponse {
    let mut build = serde_json::json!({
        "url": url,
        "building": false,
        "result": "SUCCESS",
        "actions": [{ "causes": [{ "upstreamBuild": upstream_build, "upstreamUrl": upstream_url }] }]
    });
    if let Some(n) = number {
        build["number"] = serde_json::json!(n);
    }
    MockResponse::ok(serde_json::json!({ "builds": [build] }).to_string())
}

fn serve_root_setup(req: &CapturedRequest, prefix: &str, service_url: &str) -> Option<MockResponse> {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", p) if p == format!("{prefix}/job/root/api/json") => {
            Some(MockResponse::ok(job_metadata_json(service_url, "root")))
        }
        ("GET", p) if p == format!("{prefix}/job/root/config.xml") => Some(MockResponse::ok("<project></project>")),
        ("POST", p) if p == format!("{prefix}/job/root/build") => {
            Some(MockResponse::created(format!("{prefix}/queue/item/99/")))
        }
        ("GET", p) if p == format!("{prefix}/queue/item/99/api/json") => {
            Some(MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON))
        }
        _ => None,
    }
}

fn serve_builds(
    req: &CapturedRequest,
    prefix: &str,
    service_url: &str,
    builds: &[(&str, u64, &str, &str)],
) -> Option<MockResponse> {
    if req.method != "GET" {
        return None;
    }
    for &(job, num, result, html) in builds {
        let base = format!("{prefix}/job/{job}/{num}");
        if req.path == format!("{base}/api/json?tree=number,url") {
            let body = serde_json::json!({ "number": num, "url": format!("{service_url}/job/{job}/{num}/") });
            return Some(MockResponse::ok(body.to_string()));
        }
        if req.path == format!("{base}/api/json") {
            return Some(MockResponse::ok(format!(
                r#"{{"building":false,"number":{num},"result":"{result}"}}"#
            )));
        }
        if req.path == format!("{base}/logText/progressiveHtml?start=0") {
            return Some(MockResponse::console(html, html.len()));
        }
    }
    None
}

#[tokio::test]
async fn cli_downstream_failure_reports_only_failed_build_log_urls_across_siblings_and_levels() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let home = IsolatedHome::new();
    write_downstream_config(&home, &root, true);
    let job_url = write_minimal_preset(&home, &root, "root");

    let root_url = root.clone();
    let (output, _recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, BUILD_TIMEOUT, move |req| {
            let builds = [
                (
                    "root",
                    11,
                    "SUCCESS",
                    "<span>Scheduling project: <a href='/job/child-a/'>Child A</a></span>\n\
                     <span>Scheduling project: <a href='/job/child-b/'>Child B</a></span>\n",
                ),
                ("child-a", 27, "FAILURE", "<div>child-a boom</div>\n"),
                (
                    "child-b",
                    31,
                    "SUCCESS",
                    "<div>child-b ok</div>\n\
                     <span>Scheduling project: <a href='/job/grandchild-c/'>Grandchild C</a></span>\n",
                ),
                ("grandchild-c", 42, "UNSTABLE", "<div>grandchild-c warn</div>\n"),
            ];
            if let Some(resp) =
                serve_root_setup(req, "", &root_url).or_else(|| serve_builds(req, "", &root_url, &builds))
            {
                return resp;
            }
            match req.path.as_str() {
                p if req.method == "GET" && p.starts_with("/job/child-a/api/json?tree=builds") => {
                    lookup_response(Some(27), &format!("{root_url}/job/child-a/27/"), 11, "job/root/")
                }
                p if req.method == "GET" && p.starts_with("/job/child-b/api/json?tree=builds") => {
                    lookup_response(Some(31), &format!("{root_url}/job/child-b/31/"), 11, "job/root/")
                }
                p if req.method == "GET" && p.starts_with("/job/grandchild-c/api/json?tree=builds") => lookup_response(
                    Some(42),
                    &format!("{root_url}/job/grandchild-c/42/"),
                    31,
                    "job/child-b/",
                ),
                _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
            }
        })
        .await;

    assert_eq!(output.status_code, Some(0), "stderr:\n{}", output.stderr_plain());
    let stdout = output.stdout_plain();
    for expected in ["child-a boom", "child-b ok", "grandchild-c warn"] {
        assert!(stdout.contains(expected), "missing {expected:?} in stdout:\n{stdout}");
    }
    assert_eq!(
        extract_log_url_lines(&stdout),
        vec![
            format!("Log URL: {root}/job/child-a/27/consoleText"),
            format!("Log URL: {root}/job/grandchild-c/42/consoleText"),
        ]
    );

    let history_raw = std::fs::read_to_string(home.history_path()).expect("history.toml should exist");
    let history_toml: toml::Value = toml::from_str(&history_raw).expect("valid history.toml");
    assert_eq!(
        history_toml["entries"].as_array().expect("entries")[0]["completed_at"].as_integer(),
        Some(0),
        "failed downstream build must not stamp completed_at:\n{history_raw}"
    );
}

#[tokio::test]
async fn cli_root_and_downstream_failures_under_context_path_rebase_url_only_candidate_once() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let service_url = format!("{root}/jenkins");
    let home = IsolatedHome::new();
    write_downstream_config(&home, &service_url, false);
    let job_url = write_minimal_preset(&home, &service_url, "root");

    let svc = service_url.clone();
    let (output, _recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, BUILD_TIMEOUT, move |req| {
            let builds = [
                (
                    "root",
                    11,
                    "FAILURE",
                    "<div>root failed</div>\n\
                     <span>Scheduling project: <a href='/jenkins/job/child-a/'>Child A</a></span>\n",
                ),
                ("child-a", 27, "FAILURE", "<div>child-a failed</div>\n"),
            ];
            if let Some(resp) =
                serve_root_setup(req, "/jenkins", &svc).or_else(|| serve_builds(req, "/jenkins", &svc, &builds))
            {
                return resp;
            }
            if req.method == "GET" && req.path.starts_with("/jenkins/job/child-a/api/json?tree=builds") {
                // Omit `number` to exercise URL-only rebasing onto the configured origin and context path.
                return lookup_response(
                    None,
                    "https://user:secret@foreign.invalid:9443/jenkins/job/child-a/27/?token=abc#frag",
                    11,
                    "job/root/",
                );
            }
            MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line))
        })
        .await;

    assert_eq!(output.status_code, Some(0), "stderr:\n{}", output.stderr_plain());
    let stdout = output.stdout_plain();
    assert_eq!(
        extract_log_url_lines(&stdout),
        vec![
            format!("Log URL: {service_url}/job/root/11/consoleText"),
            format!("Log URL: {service_url}/job/child-a/27/consoleText"),
        ]
    );
    assert_none_present("stdout", &stdout, &["foreign.invalid", "secret", "token=abc"]);
}

#[tokio::test]
async fn cli_downstream_upstream_identity_failure_warns_without_false_log_url_or_leaks() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let home = IsolatedHome::new();
    write_downstream_config(&home, &root, false);
    let job_url = write_minimal_preset(&home, &root, "root");
    let body_secret = "IDENTITY_404_SECRET_BODY";

    let root_url = root.clone();
    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, BUILD_TIMEOUT, move |req| {
            if req.method == "GET" && req.path == "/job/root/11/api/json?tree=number,url" {
                return MockResponse::status("404 Not Found", body_secret);
            }
            let builds = [(
                "root",
                11,
                "SUCCESS",
                "<span>Scheduling project: <a href='/job/child-a/'>Child A</a></span>\n",
            )];
            serve_root_setup(req, "", &root_url)
                .or_else(|| serve_builds(req, "", &root_url, &builds))
                .unwrap_or_else(|| {
                    MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line))
                })
        })
        .await;

    assert_eq!(output.status_code, Some(0), "stderr:\n{}", output.stderr_plain());
    let identity_attempts = recorded
        .iter()
        .filter(|req| req.method == "GET" && req.path == "/job/root/11/api/json?tree=number,url")
        .count();
    assert_eq!(
        identity_attempts, 2,
        "expected initial and retry upstream identity lookup"
    );

    let stdout = output.stdout_plain();
    let stderr = output.stderr_plain();
    assert!(
        extract_log_url_lines(&stdout).is_empty(),
        "successful upstream must not report a Log URL:\n{stdout}"
    );
    assert!(
        stderr.contains("Failed to identify upstream build; skipping downstream tracking")
            && stderr.contains("HTTP 404"),
        "expected sanitized upstream identity warning in stderr:\n{stderr}"
    );
    assert_none_present("stdout", &stdout, &[body_secret, "tree=number,url"]);
    assert_none_present("stderr", &stderr, &[body_secret, "tree=number,url"]);
}
