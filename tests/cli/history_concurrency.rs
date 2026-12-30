use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use tokio::time::Instant;

use super::{CliOutput, IsolatedHome, RunningCli};
use crate::common::fixtures::BUILD_11_SUCCESS_JSON;
use crate::common::mock_jenkins::{IncomingRequest, MockJenkinsServer, MockResponse};

const CONCURRENCY_TIMEOUT: Duration = Duration::from_secs(15);
const LEAK_CANARY: &str = "NOT_A_REAL_HISTORY_SECRET";
const SINGLE_ENV_CONFIG_XML: &str = r#"<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
    <hudson.model.StringParameterDefinition><name>ENV</name><defaultValue>dev</defaultValue></hudson.model.StringParameterDefinition>
</parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>"#;

fn write_service_config(home: &IsolatedHome, root: &str, extra_config: &str) {
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
{extra_config}
[[jenkins]]
name = "primary"
url = "{root}"
user = "ci-user"
token = "ci-token"
"#
    ));
}

fn write_presets_for_jobs(home: &IsolatedHome, root: &str, jobs: &[(&str, &str)]) {
    let mut doc = String::from("version = 2\n");
    for (job_name, env_val) in jobs {
        doc.push_str(&format!(
            r#"
[[jobs]]
service_url = "{root}"
job_url = "{root}/job/{job_name}"
job_name = "{job_name}"

[[jobs.presets]]
name = "release"

[jobs.presets.params]
ENV = "{env_val}"
"#
        ));
    }
    home.write_presets(&doc);
}

fn job_metadata_json(root: &str, job_name: &str) -> String {
    serde_json::json!({
        "name": job_name,
        "displayName": format!("Job {job_name}"),
        "url": format!("{root}/job/{job_name}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string()
}

fn queue_executable_json(root: &str, job_name: &str, build_num: u64) -> String {
    serde_json::json!({
        "executable": {
            "number": build_num,
            "url": format!("{root}/job/{job_name}/{build_num}/")
        }
    })
    .to_string()
}

fn success_console_response() -> MockResponse {
    MockResponse::ok("build output\n")
        .with_header("X-Text-Size", "13")
        .with_header("X-More-Data", "false")
}

fn job_response(method: &str, path: &str, root: &str, job_name: &str, queue_id: u64, build_num: u64) -> MockResponse {
    let meta_path = format!("/job/{job_name}/api/json");
    let xml_path = format!("/job/{job_name}/config.xml");
    let trigger_path = format!("/job/{job_name}/buildWithParameters");
    let queue_path = format!("/queue/item/{queue_id}/api/json");
    let build_path = format!("/job/{job_name}/{build_num}/api/json");
    let log_prefix = format!("/job/{job_name}/{build_num}/logText/progressiveHtml?start=");

    match (method, path) {
        ("GET", p) if p == meta_path => MockResponse::ok(job_metadata_json(root, job_name)),
        ("GET", p) if p == xml_path => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
        ("POST", p) if p == trigger_path => MockResponse::created(format!("/queue/item/{queue_id}/")),
        ("GET", p) if p == queue_path => MockResponse::ok(queue_executable_json(root, job_name, build_num)),
        ("GET", p) if p == build_path => MockResponse::ok(BUILD_11_SUCCESS_JSON),
        ("GET", p) if p.starts_with(&log_prefix) => success_console_response(),
        (m, p) => panic!("unexpected request for {job_name}: {m} {p}"),
    }
}

fn serve_standard_job_request(req: IncomingRequest, root: &str, job_name: &str, queue_id: u64, build_num: u64) {
    let response = job_response(&req.method, &req.path, root, job_name, queue_id, build_num);
    req.respond(response);
}

async fn drive_until_hold(
    server: &mut MockJenkinsServer,
    root: &str,
    job_name: &str,
    queue_id: u64,
    build_num: u64,
    deadline: Instant,
) -> IncomingRequest {
    let hold_path = format!("/job/{job_name}/{build_num}/api/json");
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for CLI to reach build poll");
        let req = server
            .try_next_request(remaining)
            .await
            .expect("mock closed before reaching held build poll");
        if req.method == "GET" && req.path == hold_path {
            return req;
        }
        serve_standard_job_request(req, root, job_name, queue_id, build_num);
    }
}

async fn finish_single_cli(
    cli: RunningCli,
    server: &mut MockJenkinsServer,
    root: &str,
    job_name: &str,
    queue_id: u64,
    build_num: u64,
    deadline: Instant,
) -> CliOutput {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .expect("timed out before finishing CLI");
    let (output, _) = cli
        .run_with_mock(server, remaining, |req| {
            job_response(&req.method, &req.path, root, job_name, queue_id, build_num)
        })
        .await;
    output
}

#[tokio::test]
async fn cli_two_processes_interleaved_different_jobs_preserve_both_entries_and_run_ids() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let home = IsolatedHome::new();
    write_service_config(&home, &root, "");
    write_presets_for_jobs(&home, &root, &[("alpha", "alpha-prod"), ("beta", "beta-prod")]);

    let deadline = Instant::now() + CONCURRENCY_TIMEOUT;
    let alpha_url = format!("{root}/job/alpha");
    let beta_url = format!("{root}/job/beta");

    // 1. Start CLI-1 (alpha) and hold it mid-build after it has written alpha's build-start record.
    let cli1 = home.spawn_cli(&["-U", &alpha_url, "--preset", "release"], &[]);
    let held_alpha = drive_until_hold(&mut server, &root, "alpha", 91, 11, deadline).await;

    // 2. Start CLI-2 (beta) and run it all the way to completion while CLI-1 is still running.
    let cli2 = home.spawn_cli(&["-U", &beta_url, "--preset", "release"], &[]);
    let out2 = finish_single_cli(cli2, &mut server, &root, "beta", 92, 22, deadline).await;
    assert_eq!(out2.status_code, Some(0), "cli2 stderr:\n{}", out2.stderr_plain());
    assert!(!out2.stderr_plain().contains("Warning: failed to load build history"));

    // 3. Release CLI-1 (alpha) so it completes and writes its completed_at.
    held_alpha.respond(MockResponse::ok(BUILD_11_SUCCESS_JSON));
    let out1 = finish_single_cli(cli1, &mut server, &root, "alpha", 91, 11, deadline).await;
    assert_eq!(out1.status_code, Some(0), "cli1 stderr:\n{}", out1.stderr_plain());
    assert!(!out1.stderr_plain().contains("Warning: failed to load build history"));

    // Verify both entries, their parameters, completed_at, and distinct 128-bit run_ids survived.
    let parsed: toml::Value = toml::from_str(&fs::read_to_string(home.history_path()).unwrap()).unwrap();
    assert_eq!(parsed["version"].as_integer(), Some(1));
    let entries = parsed["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "expected both alpha and beta in history: {parsed}");

    let alpha = entries.iter().find(|e| e["name"].as_str() == Some("alpha")).unwrap();
    let beta = entries.iter().find(|e| e["name"].as_str() == Some("beta")).unwrap();
    assert_eq!(alpha["params"]["ENV"]["value"].as_str(), Some("alpha-prod"));
    assert_eq!(beta["params"]["ENV"]["value"].as_str(), Some("beta-prod"));
    assert!(alpha["completed_at"].as_integer().unwrap_or(0) > 0);
    assert!(beta["completed_at"].as_integer().unwrap_or(0) > 0);
    let run_a = alpha["run_id"].as_str().unwrap();
    let run_b = beta["run_id"].as_str().unwrap();
    assert_eq!(run_a.len(), 32);
    assert_eq!(run_b.len(), 32);
    assert_ne!(run_a, run_b);

    let lock_path = home.data_dir().join(".history.toml.lock");
    assert!(lock_path.exists());
    assert_eq!(fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777, 0o600);
}

#[tokio::test]
async fn cli_same_job_identical_params_interleaving_and_cancel_respect_run_id() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let home = IsolatedHome::new();
    write_service_config(&home, &root, "");
    write_presets_for_jobs(&home, &root, &[("example", "prod")]);
    let job_url = format!("{root}/job/example");

    let deadline = Instant::now() + CONCURRENCY_TIMEOUT;

    // 1. Start CLI-1 and hold at build #11 poll.
    let cli1 = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
    let held1 = drive_until_hold(&mut server, &root, "example", 91, 11, deadline).await;
    let parsed1: toml::Value = toml::from_str(&fs::read_to_string(home.history_path()).unwrap()).unwrap();
    let run_id_1 = parsed1["entries"][0]["run_id"].as_str().unwrap().to_string();

    // 2. Start CLI-2 with the exact same Job & preset and hold at build #12 poll.
    let cli2 = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
    let held2 = drive_until_hold(&mut server, &root, "example", 92, 12, deadline).await;
    let parsed2: toml::Value = toml::from_str(&fs::read_to_string(home.history_path()).unwrap()).unwrap();
    let run_id_2 = parsed2["entries"][0]["run_id"].as_str().unwrap().to_string();
    assert_ne!(run_id_1, run_id_2, "each build must get a distinct run_id");
    assert_eq!(parsed2["entries"][0]["completed_at"].as_integer(), Some(0));

    // 3. Complete CLI-1 first: CLI-1 must skip completed_at because CLI-2's run_id owns the entry.
    held1.respond(MockResponse::ok(BUILD_11_SUCCESS_JSON));
    let out1 = finish_single_cli(cli1, &mut server, &root, "example", 91, 11, deadline).await;
    assert_eq!(out1.status_code, Some(0), "cli1 stderr:\n{}", out1.stderr_plain());

    let parsed_mid: toml::Value = toml::from_str(&fs::read_to_string(home.history_path()).unwrap()).unwrap();
    assert_eq!(parsed_mid["entries"][0]["run_id"].as_str(), Some(run_id_2.as_str()));
    assert_eq!(
        parsed_mid["entries"][0]["completed_at"].as_integer(),
        Some(0),
        "older run finishing first must NOT stamp completed_at onto newer run"
    );

    // 4. Complete CLI-2: matching run_id_2 writes completed_at.
    held2.respond(MockResponse::ok(BUILD_11_SUCCESS_JSON));
    let out2 = finish_single_cli(cli2, &mut server, &root, "example", 92, 12, deadline).await;
    assert_eq!(out2.status_code, Some(0), "cli2 stderr:\n{}", out2.stderr_plain());

    let parsed_done: toml::Value = toml::from_str(&fs::read_to_string(home.history_path()).unwrap()).unwrap();
    assert_eq!(parsed_done["entries"][0]["run_id"].as_str(), Some(run_id_2.as_str()));
    assert!(parsed_done["entries"][0]["completed_at"].as_integer().unwrap_or(0) > 0);

    // 5. Cancelled queue item exits cleanly without stamping completed_at.
    let cli3 = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
    let (out3, _) = cli3
        .run_with_mock(&mut server, CONCURRENCY_TIMEOUT, |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root, "example")),
                ("GET", "/job/example/config.xml") => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
                ("POST", "/job/example/buildWithParameters") => MockResponse::created("/queue/item/93/"),
                ("GET", "/queue/item/93/api/json") => MockResponse::ok(r#"{"cancelled":true}"#),
                (m, p) => panic!("unexpected cancel-case request: {m} {p}"),
            }
        })
        .await;
    assert_eq!(out3.status_code, Some(0), "cli3 stderr:\n{}", out3.stderr_plain());
    let parsed_cancel: toml::Value = toml::from_str(&fs::read_to_string(home.history_path()).unwrap()).unwrap();
    let run_id_3 = parsed_cancel["entries"][0]["run_id"].as_str().unwrap();
    assert_ne!(run_id_3, run_id_2);
    assert_eq!(parsed_cancel["entries"][0]["completed_at"].as_integer(), Some(0));
}

#[tokio::test]
async fn cli_concurrent_legacy_history_migration_coordinates_cleanly_without_disabling_history() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let home = IsolatedHome::new();
    write_service_config(&home, &root, "");
    write_presets_for_jobs(&home, &root, &[("alpha", "a"), ("beta", "b")]);

    let legacy_yaml =
        format!("- job_url: \"{root}/job/legacy\"\n  name: \"legacy\"\n  user_params:\n    BRANCH: \"main\"\n");
    let yaml_path = home.path().join(".jenkins_history.yaml");
    let bak_path = home.path().join(".jenkins_history.yaml.bak");
    fs::write(&yaml_path, &legacy_yaml).unwrap();

    let alpha_url = format!("{root}/job/alpha");
    let beta_url = format!("{root}/job/beta");

    // Spawn both CLI processes simultaneously before any `history.toml` exists.
    let cli1 = home.spawn_cli(&["-U", &alpha_url, "--preset", "release"], &[]);
    let cli2 = home.spawn_cli(&["-U", &beta_url, "--preset", "release"], &[]);

    let wait_both = async {
        let (out1, out2) = tokio::join!(
            cli1.wait_within(CONCURRENCY_TIMEOUT),
            cli2.wait_within(CONCURRENCY_TIMEOUT)
        );
        (out1, out2)
    };
    tokio::pin!(wait_both);

    let (out1, out2) = loop {
        tokio::select! {
            biased;
            maybe_req = server.try_next_request(Duration::from_millis(200)) => {
                if let Some(req) = maybe_req {
                    let resp = match (req.method.as_str(), req.path.as_str()) {
                        ("GET", "/job/alpha/api/json") => MockResponse::ok(job_metadata_json(&root, "alpha")),
                        ("GET", "/job/alpha/config.xml") => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
                        ("POST", "/job/alpha/buildWithParameters") => {
                            MockResponse::status("500 Internal Server Error", "controlled exit")
                        }
                        ("GET", "/job/beta/api/json") => MockResponse::ok(job_metadata_json(&root, "beta")),
                        ("GET", "/job/beta/config.xml") => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
                        ("POST", "/job/beta/buildWithParameters") => {
                            MockResponse::status("500 Internal Server Error", "controlled exit")
                        }
                        (m, p) => panic!("unexpected concurrent migration request: {m} {p}"),
                    };
                    req.respond(resp);
                }
            }
            outputs = &mut wait_both => break outputs,
        }
    };

    assert!(
        !out1.stderr_plain().contains("Warning: failed to load build history"),
        "cli1 stderr:\n{}",
        out1.stderr_plain()
    );
    assert!(
        !out2.stderr_plain().contains("Warning: failed to load build history"),
        "cli2 stderr:\n{}",
        out2.stderr_plain()
    );

    assert!(!yaml_path.exists());
    assert_eq!(fs::read_to_string(&bak_path).unwrap(), legacy_yaml);
    assert_eq!(fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777, 0o600);

    let parsed: toml::Value = toml::from_str(&fs::read_to_string(home.history_path()).unwrap()).unwrap();
    assert_eq!(parsed["version"].as_integer(), Some(1));
    let names: Vec<&str> = parsed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(names.contains(&"legacy"), "missing migrated legacy entry: {names:?}");
    assert!(names.contains(&"alpha"), "missing alpha entry: {names:?}");
    assert!(names.contains(&"beta"), "missing beta entry: {names:?}");
}

#[tokio::test]
async fn cli_mid_run_deleted_or_corrupt_history_and_disabled_history_lock_behavior() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    // 1. Deleted history.toml mid-run -> sanitized warning on completed_at, must NOT recreate deleted file.
    {
        let home = IsolatedHome::new();
        write_service_config(&home, &root, "");
        write_presets_for_jobs(&home, &root, &[("example", "prod")]);
        let deadline = Instant::now() + CONCURRENCY_TIMEOUT;

        let cli = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
        let held = drive_until_hold(&mut server, &root, "example", 91, 11, deadline).await;
        assert!(home.history_path().exists());
        fs::remove_file(home.history_path()).unwrap();

        held.respond(MockResponse::ok(BUILD_11_SUCCESS_JSON));
        let out = finish_single_cli(cli, &mut server, &root, "example", 91, 11, deadline).await;
        assert_eq!(out.status_code, Some(0), "stderr:\n{}", out.stderr_plain());
        assert!(
            out.stderr_plain().contains("Failed to update completed_at"),
            "stderr:\n{}",
            out.stderr_plain()
        );
        assert!(
            !home.history_path().exists(),
            "must not recreate deleted history.toml from stale snapshot"
        );
    }

    // 2. Corrupted history.toml mid-run -> sanitized warning (no secret leak), preserves corrupted bytes.
    {
        let home = IsolatedHome::new();
        write_service_config(&home, &root, "");
        write_presets_for_jobs(&home, &root, &[("example", "prod")]);
        let deadline = Instant::now() + CONCURRENCY_TIMEOUT;

        let cli = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
        let held = drive_until_hold(&mut server, &root, "example", 91, 11, deadline).await;
        let bad_toml = format!("version = 1\n[[entries]]\nname = \"{LEAK_CANARY}\"\nbroken = [");
        fs::write(home.history_path(), &bad_toml).unwrap();

        held.respond(MockResponse::ok(BUILD_11_SUCCESS_JSON));
        let out = finish_single_cli(cli, &mut server, &root, "example", 91, 11, deadline).await;
        assert_eq!(out.status_code, Some(0), "stderr:\n{}", out.stderr_plain());
        let stderr = out.stderr_plain();
        assert!(stderr.contains("Failed to update completed_at"), "stderr:\n{stderr}");
        assert!(!stderr.contains(LEAK_CANARY), "leaked secret in stderr:\n{stderr}");
        assert_eq!(fs::read_to_string(home.history_path()).unwrap(), bad_toml);
    }

    // 3. `enable_history = false` -> neither `history.toml` nor `.history.toml.lock` is created.
    {
        let home = IsolatedHome::new();
        write_service_config(&home, &root, "enable_history = false\n");
        write_presets_for_jobs(&home, &root, &[("example", "prod")]);

        let cli = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
        let (_out, recorded) = cli
            .run_with_mock(&mut server, CONCURRENCY_TIMEOUT, |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root, "example")),
                    ("GET", "/job/example/config.xml") => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
                    ("POST", "/job/example/buildWithParameters") => {
                        MockResponse::status("500 Internal Server Error", "controlled exit")
                    }
                    (m, p) => panic!("unexpected disabled-history request: {m} {p}"),
                }
            })
            .await;

        assert_eq!(recorded.len(), 3);
        assert!(!home.history_path().exists());
        assert!(!home.data_dir().join(".history.toml.lock").exists());
    }

    // 4. Mid-run empty history.toml + legacy HOME/.jenkins_history.toml placed while blocked on /config.xml:
    //    must refuse overwriting empty history.toml, preserve legacy source, warn sanitized, and still trigger build.
    {
        let home = IsolatedHome::new();
        write_service_config(&home, &root, "");
        write_presets_for_jobs(&home, &root, &[("example", "prod")]);
        fs::write(
            home.history_path(),
            "version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/cur\"\nname = \"cur\"\n",
        )
        .unwrap();
        let legacy_toml = format!(
            "version = 1\n\n[[entries]]\njob_url = \"{root}/job/legacy\"\nname = \"legacy\"\n[entries.params.TOKEN]\nvalue = \"{LEAK_CANARY}\"\ntype = \"password\"\n"
        );
        let legacy_path = home.path().join(".jenkins_history.toml");

        let deadline = Instant::now() + CONCURRENCY_TIMEOUT;
        let cli = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);

        // Drive up to /job/example/config.xml and hold it.
        let held_xml = loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for /config.xml");
            let req = server
                .try_next_request(remaining)
                .await
                .expect("mock closed before /config.xml");
            if req.method == "GET" && req.path == "/job/example/config.xml" {
                break req;
            }
            serve_standard_job_request(req, &root, "example", 91, 11);
        };

        // While CLI is paused on /config.xml, empty history.toml and drop legacy source in HOME.
        fs::write(home.history_path(), "").unwrap();
        fs::write(&legacy_path, &legacy_toml).unwrap();
        held_xml.respond(MockResponse::ok(SINGLE_ENV_CONFIG_XML));

        let mut saw_trigger_post = false;
        let (out, recorded) = cli
            .run_with_mock(&mut server, CONCURRENCY_TIMEOUT, |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("POST", "/job/example/buildWithParameters") => {
                        saw_trigger_post = true;
                        MockResponse::status("500 Internal Server Error", "controlled exit")
                    }
                    (m, p) => panic!("unexpected request after /config.xml: {m} {p}"),
                }
            })
            .await;

        assert!(
            saw_trigger_post && recorded.len() == 1,
            "build trigger must still proceed"
        );
        let stderr = out.stderr_plain();
        assert!(stderr.contains("Failed to update history"), "stderr:\n{stderr}");
        assert!(
            stderr.contains("coexists with legacy history file"),
            "stderr:\n{stderr}"
        );
        assert!(!stderr.contains(LEAK_CANARY), "leaked secret in stderr:\n{stderr}");
        assert_eq!(fs::read_to_string(home.history_path()).unwrap(), "");
        assert_eq!(fs::read_to_string(&legacy_path).unwrap(), legacy_toml);
    }
}
