use std::fs;

use crate::common::fixtures::{
    BUILD_11_API_PATH, BUILD_11_SUCCESS_JSON, QUEUE_99_API_PATH, QUEUE_99_EXECUTABLE_11_JSON,
};
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};
use crate::pty::PtySession;
use crate::shared::{parse_form_body, IsolatedHome};
use crate::{assert_clean_exit_and_terminal_restored, assert_terminal_restored, PTY_TEST_TIMEOUT};

fn xml_project(defs: &str) -> String {
    if defs.is_empty() {
        return "<project/>".to_string();
    }
    format!(
        "<project><properties><hudson.model.ParametersDefinitionProperty>\
         <parameterDefinitions>{defs}</parameterDefinitions>\
         </hudson.model.ParametersDefinitionProperty></properties></project>"
    )
}

fn setup_example_home(
    root: &str,
    preset_block: Option<&str>,
    history_block: Option<&str>,
) -> (IsolatedHome, String, Option<String>) {
    let home = IsolatedHome::new();
    let job_url = format!("{root}/job/example");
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

    let presets_raw = preset_block.map(|block| {
        let toml = format!(
            r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "release"
created_at = 100
updated_at = 150
last_used_at = 200

{block}
"#
        );
        home.write_presets(&toml);
        toml
    });

    if let Some(block) = history_block {
        fs::create_dir_all(home.data_dir()).expect("create data dir");
        fs::write(
            home.data_dir().join("history.toml"),
            format!(
                r#"version = 1

[[entries]]
job_url = "{job_url}/"
name = "example"
created_at = 100
completed_at = 150

{block}
"#
            ),
        )
        .expect("seed history.toml");
    }

    (home, job_url, presets_raw)
}

fn build_mock_handler(
    job_url: &str,
    config_xml: String,
    log_line: &'static str,
) -> impl FnMut(&CapturedRequest) -> MockResponse {
    let job_body = serde_json::json!({
        "name": "example",
        "displayName": "Example Job",
        "url": format!("{job_url}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string();
    let log_html = format!("<div>{log_line}</div>\n");
    let log_size = log_html.len();

    move |req: &CapturedRequest| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/job/example/api/json") => MockResponse::ok(job_body.clone()),
        ("GET", "/job/example/config.xml") => MockResponse::ok(config_xml.clone()),
        ("POST", "/job/example/build") | ("POST", "/job/example/buildWithParameters") => {
            MockResponse::created("/queue/item/99/")
        }
        ("GET", QUEUE_99_API_PATH) => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
        ("GET", BUILD_11_API_PATH) => MockResponse::ok(BUILD_11_SUCCESS_JSON),
        ("GET", "/job/example/11/logText/progressiveHtml?start=0") => MockResponse::console(log_html.clone(), log_size),
        _ => MockResponse::status(
            "500 Internal Server Error",
            format!("unexpected request: {}", req.request_line),
        ),
    }
}

fn mutating_requests(recorded: &[CapturedRequest]) -> Vec<&CapturedRequest> {
    recorded
        .iter()
        .filter(|req| !matches!(req.method.as_str(), "GET" | "HEAD"))
        .collect()
}

#[tokio::test]
async fn pty_preset_added_and_removed_drift_blocks_empty_enter_and_allows_explicit_y_matching_preview() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, _) = setup_example_home(
        &root,
        Some(
            r#"[jobs.presets.params]
BRANCH = "release/2.0"
EMPTY_VAL = ""
API_SECRET = "<DEFAULT>"
PROMOTED_PWD = "SECRET_PROMOTED_CANARY"
OLD_PLAIN = "old-plain"
OLD_PWD = "SECRET_REMOVED_CANARY"

[jobs.presets.param_types]
API_SECRET = "password"
OLD_PWD = "password""#,
        ),
        None,
    );
    let config_xml = xml_project(
        "<hudson.model.StringParameterDefinition><name>BRANCH</name><defaultValue>main</defaultValue></hudson.model.StringParameterDefinition>\
         <hudson.model.StringParameterDefinition><name>EMPTY_VAL</name><defaultValue>fallback</defaultValue></hudson.model.StringParameterDefinition>\
         <hudson.model.PasswordParameterDefinition><name>API_SECRET</name><defaultValue>{enc}</defaultValue></hudson.model.PasswordParameterDefinition>\
         <hudson.model.PasswordParameterDefinition><name>PROMOTED_PWD</name><defaultValue>{enc2}</defaultValue></hudson.model.PasswordParameterDefinition>\
         <hudson.model.StringParameterDefinition><name>REGION</name><defaultValue>us-east</defaultValue></hudson.model.StringParameterDefinition>\
         <hudson.model.StringParameterDefinition><name>OPTIONAL_NOTE</name></hudson.model.StringParameterDefinition>",
    );
    let mut handler = build_mock_handler(&job_url, config_xml, "added removed drift build ok");

    let mut session = PtySession::spawn(&home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "parameter source menu",
            &["Select parameter source", "release (preset)"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r").await;

    session
        .wait_for_prompt_ready(
            "preset drift preview and action prompt",
            &[
                "The build parameters have changed",
                "BRANCH: release/2.0",
                "EMPTY_VAL: \"\"",
                "API_SECRET: ******* (not sent; Jenkins default)",
                "PROMOTED_PWD: *******",
                "+ REGION: us-east (added)",
                "+ OPTIONAL_NOTE: <not sent> (added)",
                "- OLD_PLAIN (removed, not sent)",
                "- OLD_PWD (removed, not sent)",
                "Enter y/e/u/s",
            ],
            &mut server,
            &mut handler,
        )
        .await;
    let preview = session.new_plain_output();
    assert!(
        !preview.contains("Enter without input = y"),
        "non-blocking drift must not advertise empty-Enter default:\n{preview}"
    );
    assert!(
        !preview.contains("SECRET_PROMOTED_CANARY")
            && !preview.contains("SECRET_REMOVED_CANARY")
            && !preview.contains("old-plain"),
        "password and removed values must not appear in preview"
    );

    // Empty Enter must be rejected without sending any POST.
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "empty enter rejected on drift",
            &["Invalid input. Enter y/e/u/s"],
            &mut server,
            &mut handler,
        )
        .await;
    assert!(mutating_requests(session.recorded_requests()).is_empty());

    // Explicit `y` submits the exact previewed form parameters.
    session.send_bytes(b"y\r").await;
    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert_terminal_restored(&exit);
    assert!(exit.plain_output.contains("added removed drift build ok"));
    assert!(
        !exit.plain_output.contains("SECRET_PROMOTED_CANARY") && !exit.plain_output.contains("SECRET_REMOVED_CANARY"),
        "password secrets must never appear in terminal output"
    );

    let posts = mutating_requests(&exit.recorded);
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].path, "/job/example/buildWithParameters");
    assert_eq!(
        parse_form_body(&posts[0].body),
        vec![
            ("BRANCH".to_string(), "release/2.0".to_string()),
            ("EMPTY_VAL".to_string(), String::new()),
            ("PROMOTED_PWD".to_string(), "SECRET_PROMOTED_CANARY".to_string()),
            ("REGION".to_string(), "us-east".to_string()),
        ]
    );

    let history_toml: toml::Value =
        toml::from_str(&fs::read_to_string(home.data_dir().join("history.toml")).unwrap()).unwrap();
    assert_eq!(
        history_toml["entries"][0]["params"]["PROMOTED_PWD"]["type"].as_str(),
        Some("password")
    );
    let presets_toml: toml::Value = toml::from_str(&fs::read_to_string(home.presets_path()).unwrap()).unwrap();
    assert!(
        presets_toml["jobs"][0]["presets"][0]["last_used_at"]
            .as_integer()
            .unwrap_or(0)
            > 200
    );
}

#[tokio::test]
async fn pty_preset_all_params_removed_defaults_to_no_and_prevents_empty_edit_or_preset_wipe() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, original_presets) =
        setup_example_home(&root, Some("[jobs.presets.params]\nENV = \"staging\""), None);
    let original_presets = original_presets.unwrap();
    let mut handler = build_mock_handler(&job_url, xml_project(""), "should not build");

    let mut session = PtySession::spawn(&home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "parameter source menu",
            &["Select parameter source", "release (preset)"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r").await;

    session
        .wait_for_prompt_ready(
            "all-removed confirmation prompt",
            &[
                "The build parameters have changed",
                "(no parameters to submit)",
                "- ENV (removed, not sent)",
                "All saved parameters were removed in Jenkins. Trigger build with no parameters?",
            ],
            &mut server,
            &mut handler,
        )
        .await;
    let confirm_out = session.new_plain_output();
    assert!(
        !confirm_out.contains("Enter y/e/u/s") && !confirm_out.contains("Edit, update preset"),
        "all-removed preset must not expose e/u/s empty-edit menu:\n{confirm_out}"
    );

    // Pressing Enter chooses default No -> returns to parameter source menu without POST or preset wipe.
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "returned to parameter source menu",
            &["Select parameter source", "release (preset)", "Manage presets"],
            &mut server,
            &mut handler,
        )
        .await;
    assert!(mutating_requests(session.recorded_requests()).is_empty());

    // Enter Manage presets -> release -> View / edit parameters: must skip editing instead of wiping preset.
    session.send_bytes(b"\x1b[B\x1b[B\r").await;
    session
        .wait_for_prompt_ready(
            "preset management list",
            &["Preset management · Current job", "release"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "preset management actions",
            &["Preset management", "View / edit parameters"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "manage edit skipped on all-removed job",
            &[
                "Jenkins currently defines no parameters; skipped editing to avoid clearing saved parameters.",
                "View / edit parameters",
            ],
            &mut server,
            &mut handler,
        )
        .await;

    // Back out cleanly via vim Esc+q across manage action -> preset list -> parameter source.
    session
        .quit_fuzzy_select_via_vim("exit manage action", "Preset management", &mut server, &mut handler)
        .await;
    session
        .wait_for_prompt_ready(
            "preset management list before exit",
            &["Preset management · Current job"],
            &mut server,
            &mut handler,
        )
        .await;
    session
        .quit_fuzzy_select_via_vim(
            "exit preset management list",
            "Preset management · Current job",
            &mut server,
            &mut handler,
        )
        .await;
    session
        .wait_for_prompt_ready(
            "parameter source before exit",
            &["Select parameter source"],
            &mut server,
            &mut handler,
        )
        .await;
    session
        .quit_fuzzy_select_via_vim(
            "exit parameter source",
            "Select parameter source",
            &mut server,
            &mut handler,
        )
        .await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_clean_exit_and_terminal_restored(&exit);
    assert!(mutating_requests(&exit.recorded).is_empty());
    assert!(
        fs::read_to_string(home.presets_path()).unwrap() == original_presets,
        "presets.toml must remain untouched"
    );
    assert!(
        fs::read_to_string(home.data_dir().join("history.toml"))
            .unwrap_or_default()
            .trim()
            .is_empty(),
        "history.toml must remain empty"
    );
}

#[tokio::test]
async fn pty_preset_blocking_drift_disables_y_and_enforces_safe_explicit_edit_and_ctrl_c_back() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, original_presets) = setup_example_home(
        &root,
        Some(
            r#"[jobs.presets.params]
ENV = "legacy-env"
DRY_RUN = "maybe"
API_SECRET = "OLD_SECRET_MUST_NOT_LEAK"

[jobs.presets.param_types]
API_SECRET = "password""#,
        ),
        None,
    );
    let original_presets = original_presets.unwrap();
    let config_xml = xml_project(
        "<hudson.model.ChoiceParameterDefinition><name>ENV</name>\
             <choices><a class=\"string-array\"><string>prod</string><string>staging</string></a></choices>\
         </hudson.model.ChoiceParameterDefinition>\
         <hudson.model.BooleanParameterDefinition><name>DRY_RUN</name><defaultValue>true</defaultValue></hudson.model.BooleanParameterDefinition>\
         <hudson.model.StringParameterDefinition><name>API_SECRET</name><defaultValue>jenkins-default</defaultValue></hudson.model.StringParameterDefinition>",
    );
    let mut handler = build_mock_handler(&job_url, config_xml, "blocking preset edit ok");

    let mut session = PtySession::spawn(&home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "parameter source menu",
            &["Select parameter source", "release (preset)"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r").await;

    session
        .wait_for_prompt_ready(
            "blocking drift preset action menu",
            &[
                "The build parameters have changed",
                "! ENV: saved choice is no longer valid",
                "! DRY_RUN: saved value is not a valid boolean (true/false)",
                "! API_SECRET: saved password parameter is no longer a password parameter",
                "Enter e/u/s",
            ],
            &mut server,
            &mut handler,
        )
        .await;
    let menu_out = session.new_plain_output();
    assert!(
        !menu_out.contains("Build now") && !menu_out.contains("OLD_SECRET_MUST_NOT_LEAK"),
        "blocking drift must disable Build now and never print old secret"
    );

    // Neither `y` nor empty Enter can bypass blocking drift.
    session.send_bytes(b"y\r").await;
    session
        .wait_for_prompt_ready(
            "y rejected on blocking drift",
            &["Invalid input. Enter e/u/s"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "empty enter rejected on blocking drift",
            &["Invalid input. Enter e/u/s"],
            &mut server,
            &mut handler,
        )
        .await;
    assert!(mutating_requests(session.recorded_requests()).is_empty());

    // Enter `e`, then cancel via Ctrl+C on Choice prompt -> returns to preset action menu with zero side effects.
    session.send_bytes(b"e\r").await;
    session
        .wait_for_prompt_ready(
            "ENV choice before cancel",
            &["Select 'ENV'", "prod", "staging"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\x03").await;
    session
        .wait_for_prompt_ready(
            "preset action menu after Ctrl+C",
            &["Parameter preset: release", "Enter e/u/s"],
            &mut server,
            &mut handler,
        )
        .await;
    assert!(mutating_requests(session.recorded_requests()).is_empty());
    assert!(
        fs::read_to_string(home.presets_path()).unwrap() == original_presets,
        "presets.toml must remain untouched after Ctrl+C"
    );

    // Enter `e` again and complete safe explicit inputs:
    // - ENV FuzzySelect has no default: leading `\r` is ignored, two Down arrows + `\r` selects `staging`.
    // - DRY_RUN Confirm has no default: leading `\r` is ignored, `y` selects `true`.
    // - API_SECRET String clears old password default: user enters fresh non-secret value.
    session.send_bytes(b"e\r").await;
    session
        .wait_for_prompt_ready(
            "ENV choice for edit",
            &["Select 'ENV'", "prod", "staging"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r\x1b[B\x1b[B\r").await;
    session
        .wait_for_prompt_ready("DRY_RUN confirm", &["Confirm 'DRY_RUN'"], &mut server, &mut handler)
        .await;
    session.send_bytes(b"\ry").await;
    session
        .wait_for_prompt_ready("API_SECRET input", &["Enter 'API_SECRET'"], &mut server, &mut handler)
        .await;
    let secret_prompt = session.new_plain_output();
    assert!(
        !secret_prompt.contains("OLD_SECRET_MUST_NOT_LEAK") && !secret_prompt.contains("jenkins-default"),
        "downgraded password prompt must start empty without old secret"
    );
    // Empty Enter on downgraded password String must ask for confirmation (default No) before submitting "".
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "empty downgraded password confirm",
            &["is empty. Submit empty value?"],
            &mut server,
            &mut handler,
        )
        .await;
    // Pressing Enter chooses default No -> re-prompts API_SECRET.
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "API_SECRET re-prompt after declining empty",
            &["Enter 'API_SECRET'"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"safe-new-value\r").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert_terminal_restored(&exit);
    assert!(exit.plain_output.contains("blocking preset edit ok"));
    assert!(
        !exit.plain_output.contains("OLD_SECRET_MUST_NOT_LEAK"),
        "downgraded password must never leak anywhere in output"
    );

    let posts = mutating_requests(&exit.recorded);
    assert_eq!(posts.len(), 1);
    assert_eq!(
        parse_form_body(&posts[0].body),
        vec![
            ("API_SECRET".to_string(), "safe-new-value".to_string()),
            ("DRY_RUN".to_string(), "true".to_string()),
            ("ENV".to_string(), "staging".to_string()),
        ]
    );
    assert!(
        fs::read_to_string(home.presets_path()).unwrap() == original_presets,
        "one-off edit must preserve original presets.toml"
    );
}

#[tokio::test]
async fn pty_last_build_blocking_drift_disables_y_and_direct_s_and_edits_safely() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, _) = setup_example_home(
        &root,
        None,
        Some(
            r#"[entries.params.BRANCH]
value = "old-history-branch"
type = "string"

[entries.params.ENV]
value = "retired"
type = "choice"

[entries.params.DRY_RUN]
value = "invalid-bool"
type = "boolean""#,
        ),
    );
    let config_xml = xml_project(
        "<hudson.model.StringParameterDefinition><name>BRANCH</name><defaultValue>main</defaultValue></hudson.model.StringParameterDefinition>\
         <hudson.model.ChoiceParameterDefinition><name>ENV</name>\
             <choices><a class=\"string-array\"><string>prod</string><string>uat</string></a></choices>\
         </hudson.model.ChoiceParameterDefinition>\
         <hudson.model.BooleanParameterDefinition><name>DRY_RUN</name><defaultValue>true</defaultValue></hudson.model.BooleanParameterDefinition>",
    );
    let mut handler = build_mock_handler(&job_url, config_xml, "last build blocking edit ok");

    let mut session = PtySession::spawn(&home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "parameter source menu with last build",
            &["Select parameter source", "Last build parameters"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r").await;

    session
        .wait_for_prompt_ready(
            "last build blocking action menu",
            &[
                "Last build parameters:",
                "The build parameters have changed",
                "! ENV: saved choice is no longer valid",
                "! DRY_RUN: saved value is not a valid boolean (true/false)",
                "Enter e/r",
            ],
            &mut server,
            &mut handler,
        )
        .await;

    // Both `y` and direct `s` must be rejected without POST or creating a preset.
    session.send_bytes(b"y\r").await;
    session
        .wait_for_prompt_ready(
            "y rejected on last build blocking drift",
            &["Invalid input. Enter e/r"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"s\r").await;
    session
        .wait_for_prompt_ready(
            "s rejected on last build blocking drift",
            &["Invalid input. Enter e/r"],
            &mut server,
            &mut handler,
        )
        .await;
    assert!(mutating_requests(session.recorded_requests()).is_empty());

    // Enter `r` (refill from Jenkins defaults) -> must NOT reuse history values AND still enforces
    // explicit Choice/Boolean selection (leading `\r` ignored on both).
    session.send_bytes(b"r\r").await;
    session
        .wait_for_prompt_ready(
            "last build refill BRANCH uses Jenkins default",
            &["Enter 'BRANCH'", "main"],
            &mut server,
            &mut handler,
        )
        .await;
    assert!(
        !session.new_plain_output().contains("old-history-branch"),
        "refill must use Jenkins default instead of history value"
    );
    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "last build ENV choice",
            &["Select 'ENV'", "prod", "uat"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r\x1b[B\x1b[B\r").await;
    session
        .wait_for_prompt_ready(
            "last build DRY_RUN confirm",
            &["Confirm 'DRY_RUN'"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\rn").await;
    session
        .wait_for_prompt_ready(
            "after edit action menu",
            &["Build now", "Save as new preset and build", "y/s"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"y\r").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert_terminal_restored(&exit);
    assert!(exit.plain_output.contains("last build blocking edit ok"));

    let posts = mutating_requests(&exit.recorded);
    assert_eq!(posts.len(), 1);
    assert_eq!(
        parse_form_body(&posts[0].body),
        vec![
            ("BRANCH".to_string(), "main".to_string()),
            ("DRY_RUN".to_string(), "false".to_string()),
            ("ENV".to_string(), "uat".to_string()),
        ]
    );
}
