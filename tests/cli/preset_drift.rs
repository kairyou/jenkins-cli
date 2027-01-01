use std::fs;
use std::time::Duration;

use super::{assert_none_present, job_metadata_json, parse_form_body, CliOutput, IsolatedHome};
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};

const SHORT_TIMEOUT: Duration = Duration::from_secs(8);
const PARAMETERS_API_TREE_PATH: &str = "/job/example/api/json?tree=property[_class,parameterDefinitions[name,description,defaultParameterValue[value],choices,trim,credentialType,required,projectName,filter,_class,type]]";

fn xml_project(defs: &str) -> String {
    format!(
        "<project><properties><hudson.model.ParametersDefinitionProperty>\
         <parameterDefinitions>{defs}</parameterDefinitions>\
         </hudson.model.ParametersDefinitionProperty></properties></project>"
    )
}

fn seed_home(root: &str, preset_params_block: &str) -> (IsolatedHome, String, String, String) {
    let home = IsolatedHome::new();
    let job_url = format!("{root}/job/example");
    home.write_config(&format!(
        r#"[config]
locale = "en-US"
check_update = false
enable_history = true

[[jenkins]]
name = "primary"
url = "{root}"
user = "alice"
token = "api-token"
"#
    ));

    let presets_toml = format!(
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

{preset_params_block}
"#
    );
    home.write_presets(&presets_toml);

    let history_toml = format!(
        r#"version = 1

[[entries]]
job_url = "{job_url}/"
name = "example"
created_at = 100
completed_at = 150

[entries.params.BRANCH]
value = "previous-good-branch"
type = "string"
"#
    );
    fs::write(home.history_path(), &history_toml).expect("seed history.toml");
    (home, job_url, presets_toml, history_toml)
}

async fn run_preset_mock(
    preset_params_block: &str,
    config_xml: Option<String>,
    api_json: Option<&str>,
    allow_post: bool,
) -> (IsolatedHome, String, String, CliOutput, Vec<CapturedRequest>) {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let (home, job_url, original_presets, original_history) = seed_home(&root, preset_params_block);
    let root_clone = root.clone();
    let json_body = api_json.map(str::to_string);

    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, SHORT_TIMEOUT, move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/job/example/api/json") => MockResponse::ok(job_metadata_json(&root_clone, "example")),
                ("GET", "/job/example/config.xml") => match &config_xml {
                    Some(xml) => MockResponse::ok(xml.clone()),
                    None => MockResponse::status("403 Forbidden", "no read config"),
                },
                ("GET", path) if path == PARAMETERS_API_TREE_PATH => match &json_body {
                    Some(json) => MockResponse::ok(json.clone()),
                    None => MockResponse::status("500 Internal Server Error", "unexpected json fallback"),
                },
                ("POST", "/job/example/buildWithParameters") if allow_post => {
                    MockResponse::status("500 Internal Server Error", "stop after trigger")
                }
                _ => MockResponse::status("500 Internal Server Error", "unexpected request"),
            }
        })
        .await;

    (home, original_presets, original_history, output, recorded)
}

#[tokio::test]
async fn cli_preset_rejects_blocking_parameter_drift_in_xml_and_json_without_side_effects() {
    struct Case<'a> {
        label: &'a str,
        preset_block: &'a str,
        xml_defs: Option<&'a str>,
        api_json: Option<&'a str>,
        expected_stderr: &'a [&'a str],
        forbidden_values: &'a [&'a str],
    }

    let cases = [
        Case {
            label: "xml_invalid_choice",
            preset_block: "[jobs.presets.params]\nENV = \"legacy-choice-canary\"",
            xml_defs: Some(
                "<hudson.model.ChoiceParameterDefinition><name>ENV</name>\
                 <choices><a class=\"string-array\"><string>dev-choice-canary</string>\
                 <string>prod-choice-canary</string></a></choices></hudson.model.ChoiceParameterDefinition>",
            ),
            api_json: None,
            expected_stderr: &["ENV", "saved choice is no longer valid"],
            forbidden_values: &["legacy-choice-canary", "dev-choice-canary", "prod-choice-canary"],
        },
        Case {
            label: "xml_invalid_boolean",
            preset_block: "[jobs.presets.params]\nDRY_RUN = \"maybe-bool-canary\"",
            xml_defs: Some(
                "<hudson.model.BooleanParameterDefinition><name>DRY_RUN</name>\
                 <defaultValue>false</defaultValue></hudson.model.BooleanParameterDefinition>",
            ),
            api_json: None,
            expected_stderr: &["DRY_RUN", "not a valid boolean"],
            forbidden_values: &["maybe-bool-canary"],
        },
        Case {
            label: "xml_password_downgraded_secret",
            preset_block: "[jobs.presets.params]\nAPI_SECRET = \"TOP_SECRET_VALUE_CANARY\"\n\n\
                           [jobs.presets.param_types]\nAPI_SECRET = \"password\"",
            xml_defs: Some(
                "<hudson.model.StringParameterDefinition><name>API_SECRET</name>\
                 <defaultValue>public-default-canary</defaultValue></hudson.model.StringParameterDefinition>",
            ),
            api_json: None,
            expected_stderr: &["API_SECRET", "no longer a password parameter"],
            forbidden_values: &["TOP_SECRET_VALUE_CANARY", "public-default-canary"],
        },
        Case {
            label: "xml_password_downgraded_default_placeholder",
            preset_block: "[jobs.presets.params]\nAPI_SECRET = \"<DEFAULT>\"\n\n\
                           [jobs.presets.param_types]\nAPI_SECRET = \"password\"",
            xml_defs: Some(
                "<hudson.model.StringParameterDefinition><name>API_SECRET</name>\
                 <defaultValue>public-default-canary</defaultValue></hudson.model.StringParameterDefinition>",
            ),
            api_json: None,
            expected_stderr: &["API_SECRET", "no longer a password parameter"],
            forbidden_values: &["<DEFAULT>", "public-default-canary"],
        },
        Case {
            label: "json_403_fallback_multiple_blocking_issues",
            preset_block:
                "[jobs.presets.params]\nENV = \"retired-env-canary\"\nDRY_RUN = \"yes-canary\"\n\
                           API_SECRET = \"JSON_SECRET_CANARY\"\n\n[jobs.presets.param_types]\nAPI_SECRET = \"password\"",
            xml_defs: None,
            api_json: Some(
                r#"{"property":[{"_class":"hudson.model.ParametersDefinitionProperty","parameterDefinitions":[
                    {"_class":"hudson.model.ChoiceParameterDefinition","name":"ENV","choices":["dev-json-canary","prod-json-canary"],"defaultParameterValue":{"value":"prod-json-canary"}},
                    {"_class":"hudson.model.BooleanParameterDefinition","name":"DRY_RUN","defaultParameterValue":{"value":false}},
                    {"_class":"hudson.model.StringParameterDefinition","name":"API_SECRET","defaultParameterValue":{"value":"json-default-canary"}}
                ]}]}"#,
            ),
            expected_stderr: &[
                "ENV",
                "saved choice is no longer valid",
                "DRY_RUN",
                "not a valid boolean",
                "API_SECRET",
                "no longer a password parameter",
            ],
            forbidden_values: &[
                "retired-env-canary",
                "yes-canary",
                "JSON_SECRET_CANARY",
                "dev-json-canary",
                "prod-json-canary",
                "json-default-canary",
            ],
        },
    ];

    for case in cases {
        let (home, original_presets, original_history, output, recorded) =
            run_preset_mock(case.preset_block, case.xml_defs.map(xml_project), case.api_json, false).await;

        assert!(
            output.status_code == Some(1),
            "[{}] expected exit 1, got {:?}",
            case.label,
            output.status_code
        );
        let stdout = output.stdout_plain();
        let stderr = output.stderr_plain();
        assert!(!stderr.contains("panicked at"), "[{}] must not panic", case.label);
        for marker in case.expected_stderr {
            assert!(
                stderr.contains(marker),
                "[{}] expected stderr to contain {marker:?}",
                case.label
            );
        }
        assert_none_present(&format!("{} stdout", case.label), &stdout, case.forbidden_values);
        assert_none_present(&format!("{} stderr", case.label), &stderr, case.forbidden_values);

        assert!(
            recorded.iter().all(|req| req.method == "GET"),
            "[{}] blocking drift must issue zero mutating requests: {:?}",
            case.label,
            recorded.iter().map(|r| (&r.method, &r.path)).collect::<Vec<_>>()
        );
        assert!(
            fs::read_to_string(home.presets_path()).unwrap() == original_presets,
            "[{}] presets.toml must remain untouched",
            case.label
        );
        assert!(
            fs::read_to_string(home.history_path()).unwrap() == original_history,
            "[{}] history.toml must remain untouched",
            case.label
        );
    }
}

#[tokio::test]
async fn cli_preset_warns_on_added_or_removed_params_and_keeps_matching_preset_silent() {
    // 1. Added (with/without default) + removed via XML -> stderr warning without values, form filtering preserved.
    {
        let (home, _, _, output, recorded) = run_preset_mock(
            r#"[jobs.presets.params]
BRANCH = "release-branch-canary"
API_SECRET = "<DEFAULT>"
OBSOLETE_KEY = "obsolete-plain-canary"
OBSOLETE_PWD = "obsolete-pwd-canary"

[jobs.presets.param_types]
API_SECRET = "password"
OBSOLETE_PWD = "password""#,
            Some(xml_project(
                "<hudson.model.StringParameterDefinition><name>BRANCH</name><defaultValue>main</defaultValue></hudson.model.StringParameterDefinition>\
                 <hudson.model.PasswordParameterDefinition><name>API_SECRET</name><defaultValue>{enc}</defaultValue></hudson.model.PasswordParameterDefinition>\
                 <hudson.model.StringParameterDefinition><name>REGION</name><defaultValue>us-east-default-canary</defaultValue></hudson.model.StringParameterDefinition>\
                 <hudson.model.StringParameterDefinition><name>OPTIONAL_NOTE</name></hudson.model.StringParameterDefinition>",
            )),
            None,
            true,
        )
        .await;

        assert!(output.status_code == Some(1));
        let stdout = output.stdout_plain();
        let stderr = output.stderr_plain();
        assert!(stderr.contains("Warning: parameter preset \"release\" differs"));
        assert!(stderr.contains("added: REGION, OPTIONAL_NOTE"));
        assert!(stderr.contains("removed: OBSOLETE_KEY, OBSOLETE_PWD"));
        assert!(stderr.contains("Failed to trigger build"));
        let forbidden = [
            "release-branch-canary",
            "obsolete-plain-canary",
            "obsolete-pwd-canary",
            "us-east-default-canary",
            "<DEFAULT>",
        ];
        assert_none_present("added/removed stdout", &stdout, &forbidden);
        assert_none_present("added/removed stderr", &stderr, &forbidden);

        let post = recorded
            .iter()
            .find(|r| r.method == "POST" && r.path == "/job/example/buildWithParameters")
            .expect("expected buildWithParameters POST");
        assert_eq!(
            parse_form_body(&post.body),
            vec![
                ("BRANCH".to_string(), "release-branch-canary".to_string()),
                ("REGION".to_string(), "us-east-default-canary".to_string()),
            ]
        );
        let presets_toml: toml::Value = toml::from_str(&fs::read_to_string(home.presets_path()).unwrap()).unwrap();
        assert!(
            presets_toml["jobs"][0]["presets"][0]["last_used_at"]
                .as_integer()
                .unwrap_or(0)
                > 200
        );
    }

    // 2. Added/removed via 403 -> JSON API fallback also warns without leaking values.
    {
        let (_, _, _, output, recorded) = run_preset_mock(
            "[jobs.presets.params]\nBRANCH = \"json-branch-canary\"\nREMOVED_PARAM = \"removed-json-canary\"",
            None,
            Some(
                r#"{"property":[{"_class":"hudson.model.ParametersDefinitionProperty","parameterDefinitions":[
                    {"_class":"hudson.model.StringParameterDefinition","name":"BRANCH","defaultParameterValue":{"value":"main"}},
                    {"_class":"hudson.model.StringParameterDefinition","name":"EXTRA_FLAG","defaultParameterValue":{"value":"extra-json-canary"}}
                ]}]}"#,
            ),
            true,
        )
        .await;

        assert!(output.status_code == Some(1));
        let stderr = output.stderr_plain();
        assert!(stderr.contains("added: EXTRA_FLAG"));
        assert!(stderr.contains("removed: REMOVED_PARAM"));
        assert_none_present(
            "403 json drift stderr",
            &stderr,
            &["json-branch-canary", "removed-json-canary", "extra-json-canary"],
        );
        let post = recorded
            .iter()
            .find(|r| r.method == "POST" && r.path == "/job/example/buildWithParameters")
            .expect("expected buildWithParameters POST");
        assert_eq!(
            parse_form_body(&post.body),
            vec![
                ("BRANCH".to_string(), "json-branch-canary".to_string()),
                ("EXTRA_FLAG".to_string(), "extra-json-canary".to_string()),
            ]
        );
    }

    // 3. Matching preset (v2 Choice/Boolean, <DEFAULT> password, plain -> Password promotion) stays silent.
    {
        let (home, _, _, output, recorded) = run_preset_mock(
            r#"[jobs.presets.params]
BRANCH = "release/2.0"
ENV = "prod"
DRY_RUN = "false"
API_SECRET = "<DEFAULT>"
ROTATED_TOKEN = "PROMOTED_SECRET_CANARY"

[jobs.presets.param_types]
API_SECRET = "password""#,
            Some(xml_project(
                "<hudson.model.StringParameterDefinition><name>BRANCH</name><defaultValue>main</defaultValue></hudson.model.StringParameterDefinition>\
                 <hudson.model.ChoiceParameterDefinition><name>ENV</name><choices><a class=\"string-array\"><string>dev</string><string>prod</string></a></choices></hudson.model.ChoiceParameterDefinition>\
                 <hudson.model.BooleanParameterDefinition><name>DRY_RUN</name><defaultValue>true</defaultValue></hudson.model.BooleanParameterDefinition>\
                 <hudson.model.PasswordParameterDefinition><name>API_SECRET</name><defaultValue>{enc}</defaultValue></hudson.model.PasswordParameterDefinition>\
                 <hudson.model.PasswordParameterDefinition><name>ROTATED_TOKEN</name><defaultValue>{enc2}</defaultValue></hudson.model.PasswordParameterDefinition>",
            )),
            None,
            true,
        )
        .await;

        assert!(output.status_code == Some(1));
        let stdout = output.stdout_plain();
        let stderr = output.stderr_plain();
        assert!(!stderr.contains("Warning:") && !stderr.contains("differs"));
        assert!(stderr.contains("Failed to trigger build"));
        assert_none_present("normal preset stdout", &stdout, &["PROMOTED_SECRET_CANARY"]);
        assert_none_present("normal preset stderr", &stderr, &["PROMOTED_SECRET_CANARY"]);

        let post = recorded
            .iter()
            .find(|r| r.method == "POST" && r.path == "/job/example/buildWithParameters")
            .expect("expected buildWithParameters POST");
        assert_eq!(
            parse_form_body(&post.body),
            vec![
                ("BRANCH".to_string(), "release/2.0".to_string()),
                ("DRY_RUN".to_string(), "false".to_string()),
                ("ENV".to_string(), "prod".to_string()),
                ("ROTATED_TOKEN".to_string(), "PROMOTED_SECRET_CANARY".to_string()),
            ]
        );

        let history_toml: toml::Value = toml::from_str(&fs::read_to_string(home.history_path()).unwrap()).unwrap();
        assert_eq!(
            history_toml["entries"][0]["params"]["ROTATED_TOKEN"]["type"].as_str(),
            Some("password")
        );
    }
}
