use std::fs;

use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};
use crate::pty::PtySession;
use crate::shared::IsolatedHome;
use crate::{assert_clean_exit_and_terminal_restored, projects_json, PTY_TEST_TIMEOUT};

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
