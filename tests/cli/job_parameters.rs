use std::fs;
use std::time::Duration;

use super::{parse_form_body, IsolatedHome};
use crate::common::mock_jenkins::{MockJenkinsServer, MockResponse};

const SHORT_TIMEOUT: Duration = Duration::from_secs(8);
const JOB_PARAMETERS_API_JSON: &str = include_str!("../fixtures/job_parameters_api.json");

fn job_metadata_json(root: &str, name: &str) -> String {
    serde_json::json!({
        "name": name,
        "displayName": format!("Job {name}"),
        "url": format!("{root}/job/{name}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string()
}

fn seed_config_history_and_presets(home: &IsolatedHome, root: &str, job_name: &str, enable_history: bool) -> String {
    let job_url = format!("{root}/job/{job_name}");
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = {enable_history}

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
token = "api-token"
"#
    ));
    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "{job_name}"

[[jobs.presets]]
name = "release"
created_at = 100
last_used_at = 200

[jobs.presets.params]
GIT_BRANCH = "release/2.0"
"#
    ));
    if enable_history {
        fs::create_dir_all(home.data_dir()).expect("create data dir");
        fs::write(
            home.data_dir().join("history.toml"),
            format!(
                r#"version = 1

[[entries]]
job_url = "{job_url}"
name = "{job_name}"
created_at = 100
completed_at = 150

[entries.params.GIT_BRANCH]
value = "previous-good-branch"
type = "string"
"#
            ),
        )
        .expect("seed history.toml");
    }
    job_url
}

#[tokio::test]
async fn cli_rejects_html_truncated_and_malformed_config_xml_preserving_history_and_presets() {
    let secret = "HTML_LOGIN_SECRET_中文_🚀";
    let bad_utf8: Vec<u8> = [b"<project>".as_slice(), &[0xff, 0xfe], b"</project>"].concat();
    let truncated_mid_xml = format!(
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>\
         <hudson.model.StringParameterDefinition><name>GIT_BRANCH</name><defaultValue>main</defaultValue></hudson.model.StringParameterDefinition>\
         <hudson.model.StringParameterDefinition><name>{secret}"
    );

    let misspelled_property_xml = "<project><properties><hudson.model.ParametersDefinitionProper><parameterDefinitions>\
         <hudson.model.StringParameterDefinition><name>GIT_BRANCH</name><defaultValue>main</defaultValue></hudson.model.StringParameterDefinition>\
         </parameterDefinitions></hudson.model.ParametersDefinitionProper></properties></project>";
    let misspelled_properties_xml = "<project><propertie><hudson.model.ParametersDefinitionProperty><parameterDefinitions>\
         <hudson.model.StringParameterDefinition><name>GIT_BRANCH</name><defaultValue>main</defaultValue></hudson.model.StringParameterDefinition>\
         </parameterDefinitions></hudson.model.ParametersDefinitionProperty></propertie></project>";
    let post_root_decl_xml = "<project><properties/></project><?xml version='1.0'?>";

    for (idx, (response, extra_env)) in [
        (
            MockResponse::ok(format!("<!DOCTYPE html><html><body>{secret}</body></html>"))
                .with_header("Content-Type", "text/html; charset=utf-8"),
            &[][..],
        ),
        (
            MockResponse::ok(format!("<error><detail>{secret}</detail></error>")),
            &[("JENKINS_DEBUG", "1")][..],
        ),
        (MockResponse::ok(truncated_mid_xml), &[("JENKINS_DEBUG", "1")][..]),
        (MockResponse::ok(misspelled_property_xml), &[][..]),
        (MockResponse::ok(misspelled_property_xml), &[("JENKINS_DEBUG", "1")][..]),
        (MockResponse::ok(misspelled_properties_xml), &[][..]),
        (MockResponse::ok(post_root_decl_xml), &[][..]),
        (MockResponse::ok_bytes(bad_utf8), &[("JENKINS_DEBUG", "1")][..]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut server = MockJenkinsServer::start().await;
        let root = server.url().to_string();
        let home = IsolatedHome::new();
        let job_url = seed_config_history_and_presets(&home, &root, "example", true);
        let original_history = fs::read_to_string(home.data_dir().join("history.toml")).unwrap();
        let original_presets = fs::read_to_string(home.presets_path()).unwrap();

        let root_clone = root.clone();
        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], extra_env)
            .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root_clone, "example")),
                    ("GET", "/job/example/config.xml") => response.clone(),
                    _ => MockResponse::status("500 Internal Server Error", "unexpected request"),
                }
            })
            .await;

        let stdout = output.stdout_plain();
        let stderr = output.stderr_plain();
        assert!(output.status_code == Some(1), "case {idx}: expected exit code 1");
        assert!(!stderr.contains("panicked at"), "case {idx}: must not panic");
        assert!(
            stderr.matches("Failed to get job parameters").count() == 1,
            "case {idx}: expected single parameter error"
        );
        assert!(
            !stdout.contains(secret) && !stderr.contains(secret),
            "case {idx}: output leaked secret"
        );
        let req_seq: Vec<(&str, &str)> = recorded.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect();
        assert!(
            req_seq == vec![("GET", "/job/example/api/json"), ("GET", "/job/example/config.xml")],
            "case {idx}: must not fall back to JSON or issue build POST"
        );
        assert!(
            fs::read_to_string(home.data_dir().join("history.toml")).unwrap() == original_history,
            "case {idx}: history.toml must stay unchanged"
        );
        assert!(
            fs::read_to_string(home.presets_path()).unwrap() == original_presets,
            "case {idx}: presets.toml must stay unchanged"
        );
    }
}

#[tokio::test]
async fn cli_403_json_fallback_rejects_bad_metadata_with_history_enabled_and_disabled() {
    let secret = "BAD_JSON_FALLBACK_SECRET_中文";
    let expected_json_path = "/job/example/api/json?tree=property[_class,parameterDefinitions[name,description,defaultParameterValue[value],choices,trim,credentialType,required,projectName,filter,_class,type]]";

    for (idx, (enable_history, extra_env, json_body)) in [
        (true, &[][..], format!(r#"{{"error":"{secret}"}}"#)),
        (
            false,
            &[("JENKINS_DEBUG", "1")][..],
            format!(r#"{{"error":"{secret}","property":[]}}"#),
        ),
        (true, &[][..], format!(r#"{{"property":[{{"error":"{secret}"}}]}}"#)),
        (
            true,
            &[("JENKINS_DEBUG", "1")][..],
            r#"{"property":[{"_class":"hudson.model.ParametersDefinitionProper","parameterDefinitions":[{"_class":"hudson.model.StringParameterDefinition","name":"GIT_BRANCH"}]}]}"#.to_string(),
        ),
        (
            true,
            &[][..],
            format!(r#"{{"property":[{{"_class":"hudson.model.ParametersDefinitionProperty","parameterDefinitions":[{{"_class":"hudson.model.StringParameterDefinition","name":"GIT_BRANCH","error":"{secret}"}}]}}]}}"#),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut server = MockJenkinsServer::start().await;
        let root = server.url().to_string();
        let home = IsolatedHome::new();
        let job_url = seed_config_history_and_presets(&home, &root, "example", enable_history);
        let original_history =
            enable_history.then(|| fs::read_to_string(home.data_dir().join("history.toml")).unwrap());
        let original_presets = fs::read_to_string(home.presets_path()).unwrap();

        let root_clone = root.clone();
        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], extra_env)
            .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root_clone, "example")),
                    ("GET", "/job/example/config.xml") => MockResponse::status("403 Forbidden", "no read config"),
                    ("GET", path) if path == expected_json_path => MockResponse::ok(json_body.clone()),
                    _ => MockResponse::status("500 Internal Server Error", "unexpected request"),
                }
            })
            .await;

        let stdout = output.stdout_plain();
        let stderr = output.stderr_plain();
        assert!(output.status_code == Some(1), "case {idx}: expected exit code 1");
        assert!(!stderr.contains("panicked at"), "case {idx}: must not panic");
        assert!(
            stderr.matches("Failed to get job parameters").count() == 1,
            "case {idx}: expected single parameter error"
        );
        assert!(
            !stderr.contains(secret) && !stdout.contains(secret),
            "case {idx}: output leaked secret"
        );
        let req_seq: Vec<(&str, &str)> = recorded.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect();
        assert!(
            req_seq
                == vec![
                    ("GET", "/job/example/api/json"),
                    ("GET", "/job/example/config.xml"),
                    ("GET", expected_json_path),
                ],
            "case {idx}: expected exact 403 fallback GET sequence and zero build POSTs"
        );
        assert!(
            fs::read_to_string(home.presets_path()).unwrap() == original_presets,
            "case {idx}: presets.toml must stay unchanged"
        );
        if let Some(expected_history) = original_history {
            assert!(
                fs::read_to_string(home.data_dir().join("history.toml")).unwrap() == expected_history,
                "case {idx}: history.toml must stay unchanged"
            );
        } else {
            assert!(!home.data_dir().join("history.toml").exists());
            assert!(!home.data_dir().join(".history.toml.lock").exists());
        }
    }
}

#[tokio::test]
async fn cli_accepts_valid_self_closing_empty_job_and_403_json_fallback() {
    // 1. Valid self-closing `<flow-definition/>` triggers parameterless `/build`.
    {
        let mut server = MockJenkinsServer::start().await;
        let root = server.url().to_string();
        let home = IsolatedHome::new();
        let job_url = seed_config_history_and_presets(&home, &root, "plain", false);
        let root_clone = root.clone();

        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/job/plain/api/json") => MockResponse::ok(job_metadata_json(&root_clone, "plain")),
                    ("GET", "/job/plain/config.xml") => MockResponse::ok("<flow-definition/>"),
                    ("POST", "/job/plain/build") => {
                        MockResponse::status("500 Internal Server Error", "stop after trigger")
                    }
                    _ => MockResponse::status("500 Internal Server Error", "unexpected request"),
                }
            })
            .await;

        assert!(output.status_code == Some(1));
        assert!(output.stderr_plain().contains("Failed to trigger build"));
        let req_seq: Vec<(&str, &str)> = recorded.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect();
        assert!(
            req_seq
                == vec![
                    ("GET", "/job/plain/api/json"),
                    ("GET", "/job/plain/config.xml"),
                    ("POST", "/job/plain/build"),
                ]
        );
    }

    // 2. Valid 403 -> `/api/json` fallback merges preset and submits expected form parameters.
    {
        let expected_json_path = "/job/example/api/json?tree=property[_class,parameterDefinitions[name,description,defaultParameterValue[value],choices,trim,credentialType,required,projectName,filter,_class,type]]";
        let mut server = MockJenkinsServer::start().await;
        let root = server.url().to_string();
        let home = IsolatedHome::new();
        let job_url = seed_config_history_and_presets(&home, &root, "example", false);
        let root_clone = root.clone();

        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
                match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root_clone, "example")),
                    ("GET", "/job/example/config.xml") => MockResponse::status("403 Forbidden", "no read config"),
                    ("GET", path) if path == expected_json_path => MockResponse::ok(JOB_PARAMETERS_API_JSON),
                    ("POST", "/job/example/buildWithParameters") => {
                        MockResponse::status("500 Internal Server Error", "stop after trigger")
                    }
                    _ => MockResponse::status("500 Internal Server Error", "unexpected request"),
                }
            })
            .await;

        assert!(output.status_code == Some(1));
        assert!(output.stderr_plain().contains("Failed to trigger build"));
        let post = recorded
            .iter()
            .find(|r| r.method == "POST" && r.path == "/job/example/buildWithParameters")
            .expect("expected POST /buildWithParameters");
        let pairs = parse_form_body(&post.body);
        assert!(pairs.contains(&("GIT_BRANCH".to_string(), "release/2.0".to_string())));
        assert!(pairs.iter().all(|(k, _)| k != "PASSWORD"));
    }
}
