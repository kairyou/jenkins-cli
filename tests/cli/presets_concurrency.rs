use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use tokio::time::Instant;

use super::IsolatedHome;
use crate::common::mock_jenkins::{IncomingRequest, MockJenkinsServer, MockResponse};

const CONCURRENCY_TIMEOUT: Duration = Duration::from_secs(15);
const LEAK_CANARY: &str = "PRESET_SECRET_DO_NOT_LEAK";
const SINGLE_ENV_CONFIG_XML: &str = r#"<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
    <hudson.model.StringParameterDefinition><name>ENV</name><defaultValue>dev</defaultValue></hudson.model.StringParameterDefinition>
    <hudson.model.StringParameterDefinition><name>EXTRA_DEFAULT</name><defaultValue>from-jenkins</defaultValue></hudson.model.StringParameterDefinition>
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

fn job_metadata_json(root: &str, job_name: &str) -> String {
    serde_json::json!({
        "name": job_name,
        "displayName": format!("Job {job_name}"),
        "url": format!("{root}/job/{job_name}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string()
}

fn presets_path(home: &IsolatedHome) -> std::path::PathBuf {
    home.data_dir().join("presets.toml")
}

async fn hold_config_xml(
    server: &mut MockJenkinsServer,
    root: &str,
    job_name: &str,
    deadline: Instant,
) -> IncomingRequest {
    let meta_path = format!("/job/{job_name}/api/json");
    let xml_path = format!("/job/{job_name}/config.xml");
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for /config.xml");
        let req = server
            .try_next_request(remaining)
            .await
            .expect("mock closed before /config.xml");
        if req.method == "GET" && req.path == meta_path {
            req.respond(MockResponse::ok(job_metadata_json(root, job_name)));
        } else if req.method == "GET" && req.path == xml_path {
            return req;
        } else {
            panic!("unexpected request before /config.xml: {} {}", req.method, req.path);
        }
    }
}

#[tokio::test]
async fn cli_concurrent_preset_builds_preserve_both_usage_timestamps_and_respect_disabled_history() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let home = IsolatedHome::new();
    write_service_config(&home, &root, "enable_history = false\n");
    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{root}/job/alpha"
job_name = "alpha"

[[jobs.presets]]
name = "release"
created_at = 100

[jobs.presets.params]
ENV = "alpha-prod"

[[jobs]]
service_url = "{root}"
job_url = "{root}/job/beta"
job_name = "beta"

[[jobs.presets]]
name = "release"
created_at = 100

[jobs.presets.params]
ENV = "beta-prod"
"#
    ));

    let alpha_url = format!("{root}/job/alpha");
    let beta_url = format!("{root}/job/beta");
    let deadline = Instant::now() + CONCURRENCY_TIMEOUT;

    // Deterministically overlap both CLI processes before either performs `mark_preset_used`.
    let cli1 = home.spawn_cli(&["-U", &alpha_url, "--preset", "release"], &[]);
    let held_alpha = hold_config_xml(&mut server, &root, "alpha", deadline).await;
    let cli2 = home.spawn_cli(&["-U", &beta_url, "--preset", "release"], &[]);
    let held_beta = hold_config_xml(&mut server, &root, "beta", deadline).await;

    held_alpha.respond(MockResponse::ok(SINGLE_ENV_CONFIG_XML));
    held_beta.respond(MockResponse::ok(SINGLE_ENV_CONFIG_XML));

    let wait_both = async {
        tokio::join!(
            cli1.wait_within(CONCURRENCY_TIMEOUT),
            cli2.wait_within(CONCURRENCY_TIMEOUT)
        )
    };
    tokio::pin!(wait_both);

    let mut alpha_post_body = None;
    let mut beta_post_body = None;
    let (out1, out2) = loop {
        tokio::select! {
            biased;
            maybe_req = server.try_next_request(Duration::from_millis(200)) => {
                if let Some(req) = maybe_req {
                    let resp = match (req.method.as_str(), req.path.as_str()) {
                        ("POST", "/job/alpha/buildWithParameters") => {
                            alpha_post_body = Some(req.body.clone());
                            MockResponse::status("500 Internal Server Error", "controlled exit")
                        }
                        ("POST", "/job/beta/buildWithParameters") => {
                            beta_post_body = Some(req.body.clone());
                            MockResponse::status("500 Internal Server Error", "controlled exit")
                        }
                        (m, p) => panic!("unexpected concurrent preset request: {m} {p}"),
                    };
                    req.respond(resp);
                }
            }
            outputs = &mut wait_both => break outputs,
        }
    };

    assert!(!out1.stderr_plain().contains("Failed to update parameter preset"));
    assert!(!out2.stderr_plain().contains("Failed to update parameter preset"));
    assert!(
        alpha_post_body.as_deref().unwrap_or("").contains("ENV=alpha-prod"),
        "alpha post body: {alpha_post_body:?}"
    );
    assert!(
        beta_post_body.as_deref().unwrap_or("").contains("ENV=beta-prod"),
        "beta post body: {beta_post_body:?}"
    );

    let parsed: toml::Value = toml::from_str(&fs::read_to_string(presets_path(&home)).unwrap()).unwrap();
    let jobs = parsed["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);
    for job_name in ["alpha", "beta"] {
        let job = jobs.iter().find(|j| j["job_name"].as_str() == Some(job_name)).unwrap();
        let preset = &job["presets"].as_array().unwrap()[0];
        assert!(
            preset["last_used_at"].as_integer().unwrap_or(0) > 0,
            "missing last_used_at for {job_name}: {parsed}"
        );
    }

    let lock_path = home.data_dir().join(".presets.toml.lock");
    assert!(lock_path.exists());
    assert_eq!(fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777, 0o600);
    // Disabled history must never touch history.toml or .history.toml.lock.
    assert!(!home.history_path().exists());
    assert!(!home.data_dir().join(".history.toml.lock").exists());
}

#[tokio::test]
async fn cli_preset_auto_mark_skips_when_modified_or_deleted_and_warns_sanitized_on_disk_anomaly() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    // 1. Preset modified mid-run while blocked on /config.xml -> `--preset` skips auto-mark silently
    //    without prompting, preserving external edit and still triggering build.
    {
        let home = IsolatedHome::new();
        write_service_config(&home, &root, "enable_history = false\n");
        home.write_presets(&format!(
            r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "release"
created_at = 100

[jobs.presets.params]
ENV = "prod"
"#
        ));
        let deadline = Instant::now() + CONCURRENCY_TIMEOUT;
        let cli = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
        let held_xml = hold_config_xml(&mut server, &root, "example", deadline).await;

        let external_edit = format!(
            r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "release"
created_at = 100

[jobs.presets.params]
ENV = "external-updated"
"#
        );
        fs::write(presets_path(&home), &external_edit).unwrap();
        held_xml.respond(MockResponse::ok(SINGLE_ENV_CONFIG_XML));

        let (out, recorded) = cli
            .run_with_mock(&mut server, CONCURRENCY_TIMEOUT, |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("POST", "/job/example/buildWithParameters") => {
                        MockResponse::status("500 Internal Server Error", "controlled exit")
                    }
                    (m, p) => panic!("unexpected request: {m} {p}"),
                }
            })
            .await;

        assert_eq!(recorded.len(), 1);
        assert!(
            recorded[0].body.contains("ENV=prod"),
            "must trigger build with originally selected ENV=prod: {}",
            recorded[0].body
        );
        assert!(!out.stderr_plain().contains("Failed to update parameter preset"));
        // File must stay byte-identical (no last_used_at stamped onto externally modified preset).
        assert_eq!(fs::read_to_string(presets_path(&home)).unwrap(), external_edit);
    }

    // 2. Preset deleted mid-run -> `--preset` does NOT resurrect it and still triggers build.
    {
        let home = IsolatedHome::new();
        write_service_config(&home, &root, "enable_history = false\n");
        home.write_presets(&format!(
            r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "release"
created_at = 100

[jobs.presets.params]
ENV = "prod"
"#
        ));
        let deadline = Instant::now() + CONCURRENCY_TIMEOUT;
        let cli = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
        let held_xml = hold_config_xml(&mut server, &root, "example", deadline).await;

        let empty_presets = "version = 2\njobs = []\n";
        fs::write(presets_path(&home), empty_presets).unwrap();
        held_xml.respond(MockResponse::ok(SINGLE_ENV_CONFIG_XML));

        let (_out, recorded) = cli
            .run_with_mock(&mut server, CONCURRENCY_TIMEOUT, |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("POST", "/job/example/buildWithParameters") => {
                        MockResponse::status("500 Internal Server Error", "controlled exit")
                    }
                    (m, p) => panic!("unexpected request: {m} {p}"),
                }
            })
            .await;
        assert_eq!(recorded.len(), 1);
        assert_eq!(fs::read_to_string(presets_path(&home)).unwrap(), empty_presets);
    }

    // 3. `presets.toml` deleted or corrupted mid-run -> non-fatal sanitized warning, no recreate/overwrite,
    //    no secret leak, build still triggers.
    for is_delete in [true, false] {
        let home = IsolatedHome::new();
        write_service_config(&home, &root, "enable_history = false\n");
        home.write_presets(&format!(
            r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "release"
created_at = 100

[jobs.presets.params]
ENV = "prod"
"#
        ));
        let deadline = Instant::now() + CONCURRENCY_TIMEOUT;
        let cli = home.spawn_cli(&["-U", &job_url, "--preset", "release"], &[]);
        let held_xml = hold_config_xml(&mut server, &root, "example", deadline).await;

        let corrupt_bytes = format!("version = 2\n[[jobs]]\njob_name = \"{LEAK_CANARY}\"\nbroken = [");
        if is_delete {
            fs::remove_file(presets_path(&home)).unwrap();
        } else {
            fs::write(presets_path(&home), &corrupt_bytes).unwrap();
        }
        held_xml.respond(MockResponse::ok(SINGLE_ENV_CONFIG_XML));

        let (out, recorded) = cli
            .run_with_mock(&mut server, CONCURRENCY_TIMEOUT, |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("POST", "/job/example/buildWithParameters") => {
                        MockResponse::status("500 Internal Server Error", "controlled exit")
                    }
                    (m, p) => panic!("unexpected request: {m} {p}"),
                }
            })
            .await;

        assert_eq!(recorded.len(), 1);
        let stderr = out.stderr_plain();
        assert!(
            stderr.contains("Failed to update parameter preset"),
            "stderr:\n{stderr}"
        );
        assert!(!stderr.contains(LEAK_CANARY), "leaked secret in stderr:\n{stderr}");
        if is_delete {
            assert!(!presets_path(&home).exists(), "must not recreate deleted presets.toml");
        } else {
            assert_eq!(fs::read_to_string(presets_path(&home)).unwrap(), corrupt_bytes);
        }
    }
}

#[tokio::test]
async fn cli_concurrent_cold_start_missing_presets_file_coordinates_cleanly() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let home = IsolatedHome::new();
    write_service_config(&home, &root, "enable_history = false\n");
    // Ensure `presets.toml` does NOT exist yet before both processes start.
    assert!(!presets_path(&home).exists());

    let job_url = format!("{root}/job/example");
    let cli1 = home.spawn_cli(&["-U", &job_url, "--preset", "missing"], &[]);
    let cli2 = home.spawn_cli(&["-U", &job_url, "--preset", "missing"], &[]);

    let wait_both = async {
        tokio::join!(
            cli1.wait_within(CONCURRENCY_TIMEOUT),
            cli2.wait_within(CONCURRENCY_TIMEOUT)
        )
    };
    tokio::pin!(wait_both);

    let (out1, out2) = loop {
        tokio::select! {
            biased;
            maybe_req = server.try_next_request(Duration::from_millis(200)) => {
                if let Some(req) = maybe_req {
                    let resp = match (req.method.as_str(), req.path.as_str()) {
                        ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root, "example")),
                        ("GET", "/job/example/config.xml") => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
                        (m, p) => panic!("unexpected cold-start request: {m} {p}"),
                    };
                    req.respond(resp);
                }
            }
            outputs = &mut wait_both => break outputs,
        }
    };

    // Both must exit 1 with "not found" (neither fails to load/create presets.toml).
    for (idx, out) in [out1, out2].into_iter().enumerate() {
        assert_eq!(out.status_code, Some(1), "cli{idx} stderr:\n{}", out.stderr_plain());
        assert!(
            out.stderr_plain().contains("Parameter preset not found"),
            "cli{idx} stderr:\n{}",
            out.stderr_plain()
        );
        assert!(
            !out.stderr_plain().contains("Failed to load parameter presets"),
            "cli{idx} stderr:\n{}",
            out.stderr_plain()
        );
    }
    assert!(presets_path(&home).exists());
}
