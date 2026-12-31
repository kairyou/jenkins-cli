use std::fs;

use crate::common::fixtures::{
    BUILD_11_API_PATH, BUILD_11_SUCCESS_JSON, QUEUE_99_API_PATH, QUEUE_99_EXECUTABLE_11_JSON,
};
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};
use crate::pty::PtySession;
use crate::shared::{parse_form_body, IsolatedHome};
use crate::{assert_clean_exit_and_terminal_restored, assert_terminal_restored, projects_json, PTY_TEST_TIMEOUT};

fn build_history_toml(entries: &[(&str, &str, i64, Option<&str>)]) -> String {
    let mut out = String::from("version = 1\n");
    for (job_url, name, ts, env_param) in entries {
        out.push_str(&format!(
            r#"
[[entries]]
job_url = "{job_url}"
name = "{name}"
created_at = {ts}
completed_at = {}
"#,
            ts + 10
        ));
        if let Some(env_val) = env_param {
            out.push_str(&format!(
                r#"
[entries.params.ENV]
value = "{env_val}"
type = "string"
"#
            ));
        }
    }
    out
}

fn build_presets_toml(service_url: &str, jobs: &[(&str, &str, &str)]) -> String {
    let mut out = String::from("version = 2\n");
    for (job_url, job_name, preset_name) in jobs {
        out.push_str(&format!(
            r#"
[[jobs]]
service_url = "{service_url}"
job_url = "{job_url}"
job_name = "{job_name}"

[[jobs.presets]]
name = "{preset_name}"
"#
        ));
    }
    out
}

async fn verify_disabled_history_menu_flow(home: &IsolatedHome, server: &mut MockJenkinsServer, root: &str) {
    let projects_body = projects_json(&[
        ("alpha", "Alpha Project", format!("{root}/job/alpha/")),
        ("beta", "Beta Project", format!("{root}/job/beta/")),
    ]);
    let mut handler = move |req: &CapturedRequest| {
        if req.method == "GET" && req.path.starts_with("/api/json?tree=") {
            MockResponse::ok(projects_body.clone())
        } else if req.method == "GET" && req.path == "/job/alpha/config.xml" {
            MockResponse::ok("<project></project>")
        } else {
            MockResponse::status(
                "500 Internal Server Error",
                format!("unexpected request: {}", req.request_line),
            )
        }
    };

    let mut session = PtySession::spawn(home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "project menu with history disabled",
            &[
                "Select a project to deploy",
                "Alpha Project (alpha)",
                "Beta Project (beta)",
            ],
            server,
            &mut handler,
        )
        .await;

    let menu_plain = session.new_plain_output();
    let alpha_pos = menu_plain.find("Alpha Project (alpha)").expect("alpha should appear");
    let beta_pos = menu_plain.find("Beta Project (beta)").expect("beta should appear");
    assert!(
        alpha_pos < beta_pos,
        "disabled history must preserve server order and not reorder by history:\n{menu_plain}"
    );

    session.send_bytes(b"\r").await;
    session
        .wait_for_prompt_ready(
            "parameter source menu with preset and disabled history",
            &[
                "Select parameter source",
                "release (preset)",
                "Re-enter parameters",
                "Manage presets",
            ],
            server,
            &mut handler,
        )
        .await;
    let param_menu = session.new_plain_output();
    assert!(
        !param_menu.contains("Last build parameters"),
        "disabled history must not offer Last build parameters:\n{param_menu}"
    );

    session
        .quit_fuzzy_select_via_vim(
            "back from parameter source menu",
            "Select parameter source",
            server,
            &mut handler,
        )
        .await;
    session
        .wait_for_prompt_ready(
            "project menu before quit",
            &["Select a project to deploy"],
            server,
            &mut handler,
        )
        .await;
    session
        .quit_fuzzy_select_via_vim("quit project menu", "Select a project to deploy", server, &mut handler)
        .await;

    let exit = session.wait_for_exit(server, &mut handler).await;
    assert_clean_exit_and_terminal_restored(&exit);
    assert!(exit.recorded.iter().all(|req| req.method == "GET"));
}

#[tokio::test]
async fn pty_filtered_or_partial_project_list_preserves_hidden_history_and_presets_and_keeps_recent_order() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let service_url = format!("{root}/jenkins");
    let sibling_url = format!("{root}/jenkins-staging");

    // Combine `includes` and `excludes` so both filter directions are exercised alongside partial responses.
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "ctx-service"
url = "{service_url}"
user = "ci-user"
token = "ci-token"
includes = ["^(alpha|beta|hidden-1)$"]
excludes = ["hidden"]
"#
    ));

    // Seed 6 hidden/unreturned entries newer than `beta` so top-5 visible recent filtering is verified,
    // plus a sibling `/jenkins-staging/job/alpha` entry even newer to verify cross-service isolation.
    let alpha_url = format!("{service_url}/job/alpha");
    let beta_url = format!("{service_url}/job/beta");
    let hidden_url = format!("{service_url}/job/hidden-1");
    let non_included_url = format!("{service_url}/job/not-included");
    let unreturned_urls: Vec<String> = (1..=4)
        .map(|idx| format!("{service_url}/job/unreturned-{idx}"))
        .collect();
    let sibling_alpha_url = format!("{sibling_url}/job/alpha");
    let original_history = build_history_toml(&[
        (&alpha_url, "alpha", 1000, None),
        (&beta_url, "beta", 2000, None),
        (&hidden_url, "hidden-1", 3001, None),
        (&non_included_url, "not-included", 3002, None),
        (&unreturned_urls[0], "unreturned-1", 3003, None),
        (&unreturned_urls[1], "unreturned-2", 3004, None),
        (&unreturned_urls[2], "unreturned-3", 3005, None),
        (&unreturned_urls[3], "unreturned-4", 3006, None),
        (&sibling_alpha_url, "alpha", 9999, None),
    ]);
    let original_presets = build_presets_toml(
        &service_url,
        &[
            (&hidden_url, "hidden-1", "release"),
            (&non_included_url, "not-included", "staging"),
            (&unreturned_urls[0], "unreturned-1", "hotfix"),
        ],
    );
    home.write_presets(&original_presets);
    fs::write(home.data_dir().join("history.toml"), &original_history).expect("seed history.toml");

    let projects_body = projects_json(&[
        ("alpha", "Alpha Project", format!("{service_url}/job/alpha/")),
        ("beta", "Beta Project", format!("{service_url}/job/beta/")),
        ("hidden-1", "Hidden App", format!("{service_url}/job/hidden-1/")),
        (
            "not-included",
            "Excluded By Includes",
            format!("{service_url}/job/not-included/"),
        ),
    ]);

    let mut handler = move |req: &CapturedRequest| {
        if req.method == "GET" && req.path.starts_with("/jenkins/api/json?tree=") {
            MockResponse::ok(projects_body.clone())
        } else {
            MockResponse::status(
                "500 Internal Server Error",
                format!("unexpected request: {}", req.request_line),
            )
        }
    };

    let mut session = PtySession::spawn(&home, &[], &[], PTY_TEST_TIMEOUT);
    session
        .wait_for_prompt_ready(
            "filtered project menu",
            &[
                "Select a project to deploy",
                "Beta Project (beta)",
                "Alpha Project (alpha)",
            ],
            &mut server,
            &mut handler,
        )
        .await;

    let menu_plain = session.new_plain_output();
    assert!(
        !menu_plain.contains("Hidden App") && !menu_plain.contains("Excluded By Includes"),
        "filtered projects must be hidden from menu:\n{menu_plain}"
    );
    let beta_pos = menu_plain
        .find("Beta Project (beta)")
        .expect("beta should appear in menu");
    let alpha_pos = menu_plain
        .find("Alpha Project (alpha)")
        .expect("alpha should appear in menu");
    assert!(
        beta_pos < alpha_pos,
        "beta (newer visible entry in /jenkins) must appear before alpha even with 6 newer hidden/unreturned entries and sibling /jenkins-staging:\n{menu_plain}"
    );

    session
        .quit_fuzzy_select_via_vim(
            "exit filtered project menu",
            "Select a project to deploy",
            &mut server,
            &mut handler,
        )
        .await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_clean_exit_and_terminal_restored(&exit);
    assert!(exit.recorded.iter().all(|req| req.method == "GET"));
    assert_eq!(
        fs::read_to_string(home.data_dir().join("history.toml")).unwrap(),
        original_history
    );
    assert_eq!(
        fs::read_to_string(home.data_dir().join("presets.toml")).unwrap(),
        original_presets
    );
}

#[tokio::test]
async fn pty_menu_respects_enable_history_disabled_without_creating_or_using_history_while_keeping_presets() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let alpha_url = format!("{root}/job/alpha");
    let beta_url = format!("{root}/job/beta");

    for (seed_existing_history, case_label) in [(false, "no_history_file"), (true, "existing_history_file")] {
        let home = IsolatedHome::new();
        home.write_config(&format!(
            r#"[config]
locale = "en-US"
check_update = false
enable_history = false

[[jenkins]]
name = "single-service"
url = "{root}"
user = "ci-user"
token = "ci-token"
"#
        ));
        home.write_presets(&build_presets_toml(&root, &[(&alpha_url, "alpha", "release")]));

        let legacy_yaml = home.path().join(".jenkins_history.yaml");
        let legacy_toml = home.path().join(".jenkins_history.toml");
        let legacy_yaml_content = "- job_url: \"http://old/job/alpha\"\n  name: \"alpha\"\n";
        let legacy_toml_content = "version = 1\nentries = []\n";
        let existing_history = build_history_toml(&[
            (&alpha_url, "alpha", 1000, Some("sit")),
            (&beta_url, "beta", 9000, None),
        ]);

        if seed_existing_history {
            fs::write(home.data_dir().join("history.toml"), &existing_history).expect("seed history.toml");
        } else {
            fs::write(&legacy_yaml, legacy_yaml_content).expect("write HOME/.jenkins_history.yaml");
            fs::write(&legacy_toml, legacy_toml_content).expect("write HOME/.jenkins_history.toml");
        }

        verify_disabled_history_menu_flow(&home, &mut server, &root).await;

        if seed_existing_history {
            assert_eq!(
                fs::read_to_string(home.data_dir().join("history.toml")).unwrap(),
                existing_history,
                "[{case_label}] disabled history must leave existing history.toml untouched"
            );
        } else {
            assert!(!home.data_dir().join("history.toml").exists(), "[{case_label}]");
            assert_eq!(fs::read_to_string(&legacy_yaml).unwrap(), legacy_yaml_content);
            assert_eq!(fs::read_to_string(&legacy_toml).unwrap(), legacy_toml_content);
        }
    }
}

#[tokio::test]
async fn pty_preset_one_off_edit_cancel_and_build_preserves_preset_and_records_history() {
    let home = IsolatedHome::new();
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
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

    let original_presets = format!(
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

[jobs.presets.params]
ENV = "staging"
TAG = "v1.0"
"#
    );
    home.write_presets(&original_presets);

    let job_body = serde_json::json!({
        "name": "example",
        "displayName": "Example Job",
        "url": format!("{job_url}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string();
    let params_xml = r#"<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
        <hudson.model.StringParameterDefinition><name>ENV</name><defaultValue>dev</defaultValue></hudson.model.StringParameterDefinition>
        <hudson.model.StringParameterDefinition><name>TAG</name><defaultValue>latest</defaultValue></hudson.model.StringParameterDefinition>
    </parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>"#;

    let mut handler = move |req: &CapturedRequest| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/job/example/api/json") => MockResponse::ok(job_body.clone()),
        ("GET", "/job/example/config.xml") => MockResponse::ok(params_xml),
        ("POST", "/job/example/buildWithParameters") => MockResponse::created("/queue/item/99/"),
        ("GET", QUEUE_99_API_PATH) => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
        ("GET", BUILD_11_API_PATH) => MockResponse::ok(BUILD_11_SUCCESS_JSON),
        ("GET", "/job/example/11/logText/progressiveHtml?start=0") => {
            MockResponse::console("<div>One-off preset build ok</div>\n", 35)
        }
        _ => MockResponse::status(
            "500 Internal Server Error",
            format!("unexpected request: {}", req.request_line),
        ),
    };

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

    let action_markers = [
        "Parameter preset: release",
        "Edit and build once (without saving preset)",
        "y/e/u/s",
    ];
    session
        .wait_for_prompt_ready("preset action menu", &action_markers, &mut server, &mut handler)
        .await;

    // Choose `e`, then cancel via Ctrl+C -> returns directly to preset action menu with no extra save prompt.
    session.send_bytes(b"e\r").await;
    session
        .wait_for_prompt_ready(
            "ENV input before cancel",
            &["ENV", "staging"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\x03").await;
    session
        .wait_for_prompt_ready(
            "preset action menu after edit cancel",
            &action_markers,
            &mut server,
            &mut handler,
        )
        .await;
    let after_cancel = session.new_plain_output();
    assert!(
        !after_cancel.contains("Save as new preset") && !after_cancel.contains("Parameter preset name"),
        "cancelling one-off edit must not show an extra save prompt:\n{after_cancel}"
    );
    assert!(
        !session.recorded_requests().iter().any(|r| r.method == "POST"),
        "cancelling one-off edit must not trigger a build"
    );
    assert_eq!(fs::read_to_string(home.presets_path()).unwrap(), original_presets);
    assert!(
        fs::read_to_string(home.data_dir().join("history.toml"))
            .unwrap_or_default()
            .trim()
            .is_empty(),
        "cancelling one-off edit must leave history empty or absent"
    );

    // Choose `e` again, change ENV from `staging` to `hotfix`, keep preset TAG (`v1.0`), and submit without saving preset.
    session.send_bytes(b"e\r").await;
    session
        .wait_for_prompt_ready(
            "ENV input for one-off edit",
            &["ENV", "staging"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\x7f\x7f\x7f\x7f\x7f\x7f\x7fhotfix\r").await;
    session
        .wait_for_prompt_ready(
            "TAG input for one-off edit",
            &["TAG", "v1.0"],
            &mut server,
            &mut handler,
        )
        .await;
    session.send_bytes(b"\r").await;

    let exit = session.wait_for_exit(&mut server, &mut handler).await;
    assert_eq!(exit.status_code, Some(0), "output:\n{}", exit.plain_output);
    assert_terminal_restored(&exit);
    assert!(
        exit.plain_output.contains("One-off preset build ok"),
        "output:\n{}",
        exit.plain_output
    );
    assert!(
        !exit.plain_output.contains("Saved parameter preset")
            && !exit.plain_output.contains("Updated parameter preset"),
        "one-off edit must not save or update preset:\n{}",
        exit.plain_output
    );

    let mutating: Vec<_> = exit
        .recorded
        .iter()
        .filter(|req| !matches!(req.method.as_str(), "GET" | "HEAD"))
        .collect();
    assert_eq!(mutating.len(), 1, "expected a single build POST: {:?}", mutating);
    assert_eq!(
        (mutating[0].method.as_str(), mutating[0].path.as_str()),
        ("POST", "/job/example/buildWithParameters")
    );
    assert_eq!(
        parse_form_body(&mutating[0].body),
        vec![
            ("ENV".to_string(), "hotfix".to_string()),
            ("TAG".to_string(), "v1.0".to_string()),
        ]
    );

    // Original preset (name, params, created_at, updated_at, last_used_at) must remain unchanged.
    assert_eq!(fs::read_to_string(home.presets_path()).unwrap(), original_presets);

    // Actual edited parameters must be recorded in history.toml with completed_at stamped.
    let history_raw = fs::read_to_string(home.data_dir().join("history.toml")).expect("history.toml written");
    let history_toml: toml::Value = toml::from_str(&history_raw).expect("valid history.toml");
    let entries = history_toml["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1, "history.toml:\n{history_raw}");
    assert_eq!(entries[0]["job_url"].as_str(), Some(format!("{job_url}/").as_str()));
    assert_eq!(entries[0]["name"].as_str(), Some("example"));
    assert_eq!(entries[0]["params"]["ENV"]["value"].as_str(), Some("hotfix"));
    assert_eq!(entries[0]["params"]["TAG"]["value"].as_str(), Some("v1.0"));
    assert!(entries[0]["created_at"].as_integer().unwrap_or(0) > 0);
    assert!(entries[0]["completed_at"].as_integer().unwrap_or(0) > 0);
}
