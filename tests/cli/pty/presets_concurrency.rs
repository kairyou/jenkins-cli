use std::fs;

use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};
use crate::pty::PtySession;
use crate::shared::IsolatedHome;
use crate::{assert_clean_exit_and_terminal_restored, PTY_TEST_TIMEOUT};

const SINGLE_ENV_XML: &str = r#"<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
    <hudson.model.StringParameterDefinition><name>ENV</name><defaultValue>dev</defaultValue></hudson.model.StringParameterDefinition>
</parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>"#;

fn single_preset_toml(root: &str, job_url: &str, name: &str, env_val: &str) -> String {
    format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "{name}"
created_at = 100

[jobs.presets.params]
ENV = "{env_val}"
"#
    )
}

fn setup_example_job(
    home: &IsolatedHome,
    root: &str,
    job_url: &str,
) -> (std::path::PathBuf, impl FnMut(&CapturedRequest) -> MockResponse) {
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = true

[[jenkins]]
name = "primary"
url = "{job_url}"
user = "ci-user"
token = "ci-token"
"#
    ));
    home.write_presets(&single_preset_toml(root, job_url, "release", "prod"));
    let presets_path = home.data_dir().join("presets.toml");
    let job_body = serde_json::json!({
        "name": "example",
        "displayName": "Example Job",
        "url": format!("{job_url}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string();

    let handler = move |req: &CapturedRequest| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/job/example/api/json") => MockResponse::ok(job_body.clone()),
        ("GET", "/job/example/config.xml") => MockResponse::ok(SINGLE_ENV_XML),
        ("POST", "/job/example/buildWithParameters") => {
            MockResponse::status("500 Internal Server Error", "controlled exit")
        }
        _ => MockResponse::status("500 Internal Server Error", format!("unexpected: {}", req.request_line)),
    };
    (presets_path, handler)
}

async fn enter_release_edit_env_prompt<F>(
    home: &IsolatedHome,
    server: &mut MockJenkinsServer,
    handler: &mut F,
) -> PtySession
where
    F: FnMut(&CapturedRequest) -> MockResponse,
{
    let mut session = PtySession::spawn(home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "parameter source menu",
            &["Select parameter source", "release (preset)"],
            server,
            handler,
        )
        .await;
    session.send_bytes(b"\r").await;

    session
        .wait_for_prompt_ready(
            "preset action prompt",
            &["Edit, update preset, then build"],
            server,
            handler,
        )
        .await;
    session.send_bytes(b"u\r").await;

    session
        .wait_for_prompt_ready("ENV parameter input", &["ENV"], server, handler)
        .await;
    session
}

#[tokio::test]
async fn pty_build_edit_update_conflict_cancel_has_zero_post_history_or_usage_write() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let (presets_path, mut handler) = setup_example_job(&home, &root, &job_url);

    let mut session = enter_release_edit_env_prompt(&home, &mut server, &mut handler).await;

    // External process modifies `release` while user is editing ENV.
    let external = single_preset_toml(&root, &job_url, "release", "external-prod");
    fs::write(&presets_path, &external).unwrap();

    session.send_bytes(b"\x7f\x7f\x7f\x7fdraft-uat\r").await;
    session
        .wait_for_prompt_ready(
            "preset conflict menu",
            &[
                "was modified by another process",
                "Save as a new preset",
                "Overwrite latest preset",
                "Build once without saving preset",
                "Cancel",
            ],
            &mut server,
            &mut handler,
        )
        .await;

    // Select explicit "Cancel" menu item (index 3) -> returns to parameter source menu (no POST, no history/usage write).
    session.send_bytes(b"\x1b[B\x1b[B\x1b[B\r").await;
    session
        .wait_for_prompt_ready(
            "returned parameter source menu",
            &["Select parameter source", "release (preset)"],
            &mut server,
            &mut handler,
        )
        .await;

    // Exit cleanly from parameter source menu via Ctrl+C.
    session.send_bytes(&[0x03]).await;
    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_clean_exit_and_terminal_restored(&exit);
    assert!(exit.plain_output.contains("Bye!"), "output:\n{}", exit.plain_output);

    assert!(
        !exit.recorded.iter().any(|r| r.method == "POST"),
        "cancel must send zero build POSTs: {:?}",
        exit.recorded
    );
    assert_eq!(fs::read_to_string(&presets_path).unwrap(), external);
    let history_raw = fs::read_to_string(home.data_dir().join("history.toml")).unwrap_or_default();
    assert!(
        history_raw.trim().is_empty(),
        "cancel must not write history.toml: {history_raw}"
    );
}

#[tokio::test]
async fn pty_build_edit_update_conflict_default_save_as_preserves_draft_and_external_edit() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let (presets_path, mut handler) = setup_example_job(&home, &root, &job_url);

    let mut session = enter_release_edit_env_prompt(&home, &mut server, &mut handler).await;

    fs::write(
        &presets_path,
        single_preset_toml(&root, &job_url, "release", "external-prod"),
    )
    .unwrap();

    // User enters `draft-uat` -> conflict prompt appears with default 0 = `Save as a new preset`.
    session.send_bytes(b"\x7f\x7f\x7f\x7fdraft-uat\r").await;
    session
        .wait_for_prompt_ready(
            "conflict menu default save-as",
            &["was modified by another process", "Save as a new preset"],
            &mut server,
            &mut handler,
        )
        .await;

    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "new preset name prompt",
            &["Parameter preset name"],
            &mut server,
            &mut handler,
        )
        .await;

    // Colliding name `release` -> warns exists and re-prompts without losing draft.
    session.send_bytes(b"release\r").await;
    session
        .wait_for_prompt_ready(
            "duplicate name retry prompt",
            &["Parameter preset already exists", "Parameter preset name"],
            &mut server,
            &mut handler,
        )
        .await;

    // Fresh name `release-v2` -> saves draft and triggers build with ENV=draft-uat.
    session.send_bytes(b"release-v2\r").await;
    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(1), "controlled 500 exit:\n{}", exit.plain_output);

    let post = exit
        .recorded
        .iter()
        .find(|r| r.method == "POST" && r.path == "/job/example/buildWithParameters")
        .expect("expected buildWithParameters POST");
    assert!(post.body.contains("ENV=draft-uat"), "post body: {}", post.body);

    let parsed: toml::Value = toml::from_str(&fs::read_to_string(&presets_path).unwrap()).unwrap();
    let presets = parsed["jobs"][0]["presets"].as_array().unwrap();
    assert_eq!(
        presets.len(),
        2,
        "must keep both external edit and new preset: {parsed}"
    );
    let orig = presets.iter().find(|p| p["name"].as_str() == Some("release")).unwrap();
    let saved = presets
        .iter()
        .find(|p| p["name"].as_str() == Some("release-v2"))
        .unwrap();
    assert_eq!(orig["params"]["ENV"].as_str(), Some("external-prod"));
    assert_eq!(saved["params"]["ENV"].as_str(), Some("draft-uat"));
    assert!(saved["last_used_at"].as_integer().unwrap_or(0) > 0);
}

#[tokio::test]
async fn pty_build_edit_update_overwrite_rechecks_second_external_change_inside_lock() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let (presets_path, mut handler) = setup_example_job(&home, &root, &job_url);

    let mut session = enter_release_edit_env_prompt(&home, &mut server, &mut handler).await;

    // 1st external change while editing.
    fs::write(
        &presets_path,
        single_preset_toml(&root, &job_url, "release", "external-v1"),
    )
    .unwrap();
    session.send_bytes(b"\x7f\x7f\x7f\x7ffinal-draft\r").await;
    session
        .wait_for_prompt_ready(
            "first conflict menu",
            &["was modified by another process", "Overwrite latest preset"],
            &mut server,
            &mut handler,
        )
        .await;

    // Select "Overwrite latest preset".
    session.send_bytes(b"\x1b[B\r").await;
    session
        .wait_for_prompt_ready(
            "overwrite confirm prompt",
            &["Overwrite the latest version of preset"],
            &mut server,
            &mut handler,
        )
        .await;

    // 2nd external change BEFORE user confirms overwrite!
    fs::write(
        &presets_path,
        single_preset_toml(&root, &job_url, "release", "external-v2"),
    )
    .unwrap();

    // User confirms `y` -> lock re-check detects `external-v2` and re-prompts conflict!
    session.send_bytes(b"y").await;
    session
        .wait_for_prompt_ready(
            "second conflict menu after recheck",
            &["was modified by another process", "Overwrite latest preset"],
            &mut server,
            &mut handler,
        )
        .await;

    // Confirm overwrite against `external-v2` (unchanged this time) -> saves & builds!
    session.send_bytes(b"\x1b[B\r").await;
    session
        .wait_for_prompt_ready(
            "second overwrite confirm",
            &["Overwrite the latest version of preset"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"y").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(1), "controlled 500 exit:\n{}", exit.plain_output);
    let parsed: toml::Value = toml::from_str(&fs::read_to_string(&presets_path).unwrap()).unwrap();
    assert_eq!(
        parsed["jobs"][0]["presets"][0]["params"]["ENV"].as_str(),
        Some("final-draft")
    );
    assert!(
        parsed["jobs"][0]["presets"][0]["last_used_at"]
            .as_integer()
            .unwrap_or(0)
            > 0
    );
}
