mod migration_recovery;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use super::{parse_cookie_header, IsolatedHome};
use crate::common::fixtures::{
    BUILD_11_RUNNING_JSON, BUILD_11_SUCCESS_JSON, QUEUE_99_API_PATH, QUEUE_99_EXECUTABLE_11_JSON,
};
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};

const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
const BUILD_TIMEOUT: Duration = Duration::from_secs(15);
const LEAK_CANARY: &str = "NOT_A_REAL_VALUE";
const SINGLE_ENV_CONFIG_XML: &str = r#"<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
    <hudson.model.StringParameterDefinition><name>ENV</name><defaultValue>dev</defaultValue></hudson.model.StringParameterDefinition>
</parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>"#;

fn write_release_preset(home: &IsolatedHome, service_url: &str, job_url: &str) {
    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{service_url}"
job_url = "{job_url}"
job_name = "example"

[[jobs.presets]]
name = "release"

[jobs.presets.params]
ENV = "prod"
"#
    ));
}

fn write_basic_service_config(home: &IsolatedHome, root: &str, extra_config: &str) {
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

fn make_fifo(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed for {}", path.display());
}

async fn run_example_build(
    home: &IsolatedHome,
    server: &mut MockJenkinsServer,
    args: &[&str],
    complete_build: bool,
    rotate_cookie: bool,
) -> (super::CliOutput, Vec<CapturedRequest>) {
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let job_body = serde_json::json!({
        "name": "example",
        "displayName": "Example Job",
        "url": format!("{job_url}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string();

    let mut build_polls = 0usize;
    let wait = if complete_build { BUILD_TIMEOUT } else { SHORT_TIMEOUT };
    home.spawn_cli(args, &[])
        .run_with_mock(server, wait, |req| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/job/example/api/json") => {
                let resp = MockResponse::ok(job_body.clone());
                if rotate_cookie {
                    resp.with_header("Set-Cookie", "jwt_token=rotated-in-memory; Path=/")
                } else {
                    resp
                }
            }
            ("GET", "/job/example/config.xml") => MockResponse::ok(SINGLE_ENV_CONFIG_XML),
            ("POST", "/job/example/buildWithParameters") => {
                if complete_build {
                    MockResponse::created("/queue/item/99/")
                } else {
                    MockResponse::status("500 Internal Server Error", "controlled exit")
                }
            }
            ("GET", QUEUE_99_API_PATH) if complete_build => MockResponse::ok(QUEUE_99_EXECUTABLE_11_JSON),
            ("GET", "/job/example/11/api/json") if complete_build => {
                build_polls += 1;
                if build_polls == 1 {
                    MockResponse::ok(BUILD_11_RUNNING_JSON)
                } else {
                    MockResponse::ok(BUILD_11_SUCCESS_JSON)
                }
            }
            ("GET", "/job/example/11/logText/progressiveHtml?start=0") if complete_build => {
                MockResponse::console("build step ok\n", 14)
            }
            ("GET", "/job/example/11/logText/progressiveHtml?start=14") if complete_build => {
                MockResponse::console("done\n", 19)
            }
            _ => MockResponse::status(
                "500 Internal Server Error",
                format!("unexpected request: {}", req.request_line),
            ),
        })
        .await
}

#[tokio::test]
async fn cli_config_errors_type_errors_yaml_and_data_dir_conflict_exit_1_without_leaking_values() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    // 1. Corrupt .jenkins.toml + field type errors (config timeout & service enable_history):
    //    all must exit 1 even with -U, make zero requests, preserve file, and never leak raw values.
    for (label, bad_config) in [
        (
            "corrupt_toml",
            format!(
                "[config]\nlocale = \"en-US\"\ncheck_update = false\n\n[[jenkins]]\ntoken = \"{LEAK_CANARY}\"\nurl = [unclosed\n"
            ),
        ),
        (
            "global_timeout_type_error",
            format!("[config]\nlocale = \"en-US\"\ncheck_update = false\ntimeout = \"{LEAK_CANARY}\"\n"),
        ),
        (
            "service_enable_history_type_error",
            format!(
                "[config]\nlocale = \"en-US\"\ncheck_update = false\n\n[[jenkins]]\nname = \"primary\"\nurl = \"{root}\"\nenable_history = \"{LEAK_CANARY}\"\n"
            ),
        ),
    ] {
        let home = IsolatedHome::new();
        home.write_config(&bad_config);

        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
                MockResponse::status("500 Internal Server Error", req.request_line.clone())
            })
            .await;

        assert_eq!(output.status_code, Some(1), "[{label}]");
        assert!(recorded.is_empty(), "[{label}]");
        let stderr = output.stderr_plain();
        assert!(stderr.contains("Failed to initialize configuration"), "[{label}] stderr:\n{stderr}");
        assert!(!stderr.contains(LEAK_CANARY), "[{label}] stderr leaked raw value:\n{stderr}");
        assert_eq!(fs::read_to_string(home.config_path()).unwrap(), bad_config);
    }

    // 2. Invalid legacy .jenkins.yaml containing canary value must exit 1 without creating blank
    //    .jenkins.toml or leaking raw YAML content.
    {
        let home = IsolatedHome::new();
        let yaml_path = home.path().join(".jenkins.yaml");
        let bad_yaml = format!("- name: \"{LEAK_CANARY}\"\n  url: [broken\n");
        fs::write(&yaml_path, &bad_yaml).expect("write bad .jenkins.yaml");

        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
                MockResponse::status("500 Internal Server Error", req.request_line.clone())
            })
            .await;

        assert_eq!(output.status_code, Some(1));
        assert!(recorded.is_empty());
        assert!(!home.config_path().exists(), "blank .jenkins.toml must not be created");
        assert!(
            !output.stderr_plain().contains(LEAK_CANARY),
            "stderr:\n{}",
            output.stderr_plain()
        );
        assert_eq!(fs::read_to_string(&yaml_path).unwrap(), bad_yaml);
    }

    // 3. DATA_DIR blocked by regular file must exit 1 cleanly (no panic) after loading valid config.
    {
        let home = IsolatedHome::new();
        home.write_config("[config]\nlocale = \"en-US\"\ncheck_update = false\n");
        fs::write(home.data_dir(), "blocking-file").expect("create file at .jenkins-cli");

        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
                MockResponse::status("500 Internal Server Error", req.request_line.clone())
            })
            .await;

        assert_eq!(output.status_code, Some(1));
        assert!(recorded.is_empty());
        let stderr = output.stderr_plain();
        assert!(
            stderr.contains("Failed to initialize configuration"),
            "stderr:\n{stderr}"
        );
        assert!(!stderr.contains("panicked"), "must not panic:\n{stderr}");
    }
}

#[tokio::test]
async fn cli_fifo_config_presets_and_history_fail_fast_without_hanging() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    // 1. FIFO at .jenkins.toml -> exits 1 immediately without hanging.
    {
        let home = IsolatedHome::new();
        make_fifo(&home.config_path());
        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
                MockResponse::status("500 Internal Server Error", req.request_line.clone())
            })
            .await;
        assert_eq!(output.status_code, Some(1));
        assert!(recorded.is_empty());
        assert!(
            output.stderr_plain().contains("non-regular file"),
            "stderr:\n{}",
            output.stderr_plain()
        );
    }

    // 2. FIFO at presets.toml -> exits 1 immediately without hanging.
    {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "enable_history = false\n");
        make_fifo(&home.data_dir().join("presets.toml"));
        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
                MockResponse::status("500 Internal Server Error", req.request_line.clone())
            })
            .await;
        assert_eq!(output.status_code, Some(1));
        assert!(recorded.is_empty());
        assert!(
            output.stderr_plain().contains("Failed to load parameter presets"),
            "stderr:\n{}",
            output.stderr_plain()
        );
    }

    // 3. FIFO at history.toml -> warns once, degrades history without hanging, proceeds to trigger.
    {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "");
        write_release_preset(&home, &root, &job_url);
        make_fifo(&home.data_dir().join("history.toml"));
        let (output, recorded) = run_example_build(
            &home,
            &mut server,
            &["-U", &job_url, "--preset", "release"],
            false,
            false,
        )
        .await;
        assert_eq!(output.status_code, Some(1));
        assert_eq!(recorded.len(), 3);
        assert_eq!(
            output
                .stderr_plain()
                .matches("Warning: failed to load build history")
                .count(),
            1,
            "stderr:\n{}",
            output.stderr_plain()
        );
    }
}

#[tokio::test]
async fn cli_corrupt_type_error_or_future_presets_exit_1_without_building_or_leaking_values() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    for (label, presets_content) in [
        (
            "corrupt_presets",
            format!("version = 2\n[[jobs]]\njob_name = \"{LEAK_CANARY}\"\nbad = ["),
        ),
        (
            "presets_jobs_type_error",
            format!("version = 2\njobs = [\"{LEAK_CANARY}\"]\n"),
        ),
        ("future_presets", "version = 99\njobs = []\n".to_string()),
    ] {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "enable_history = false\n");
        home.write_presets(&presets_content);

        let (output, recorded) = home
            .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
            .run_with_mock(&mut server, SHORT_TIMEOUT, |req| {
                MockResponse::status("500 Internal Server Error", req.request_line.clone())
            })
            .await;

        assert_eq!(
            output.status_code,
            Some(1),
            "[{label}] stderr:\n{}",
            output.stderr_plain()
        );
        assert!(recorded.is_empty(), "[{label}]");
        let stderr = output.stderr_plain();
        assert!(
            stderr.contains("Failed to load parameter presets"),
            "[{label}] stderr:\n{stderr}"
        );
        assert!(
            !stderr.contains(LEAK_CANARY),
            "[{label}] leaked preset value:\n{stderr}"
        );
        assert_eq!(
            fs::read_to_string(home.data_dir().join("presets.toml")).unwrap(),
            presets_content
        );
    }
}

#[tokio::test]
async fn cli_invalid_history_variants_are_preserved_untouched_and_unversioned_v1_is_not_corrupted() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    // 1. All invalid/corrupt/unsupported history.toml variants must warn once, never leak values,
    //    never overwrite original bytes (even with `version = 1`), and still reach build trigger.
    for (label, bad_history) in [
        ("version_string", "version = \"invalid\"\nentries = []\n".to_string()),
        ("version_negative", "version = -1\nentries = []\n".to_string()),
        ("entries_string", "entries = \"oops\"\n".to_string()),
        ("missing_entries", "other = 1\n".to_string()),
        (
            "entries_type_error",
            format!("version = 1\nentries = [\"{LEAK_CANARY}\"]\n"),
        ),
        (
            "corrupt_toml",
            format!("version = 1\n[[entries]]\nname = \"{LEAK_CANARY}\"\nbroken = ["),
        ),
        (
            "v1_with_legacy_user_params",
            format!(
                "version = 1\n[[entries]]\njob_url = \"{root}/job/a\"\nname = \"a\"\n[entries.user_params]\nBRANCH = \"main\"\n"
            ),
        ),
        (
            "params_and_user_params_conflict",
            format!(
                "[[entries]]\njob_url = \"{root}/job/a\"\nname = \"a\"\n[entries.user_params]\nBRANCH = \"old\"\n[entries.params.BRANCH]\nvalue = \"new\"\ntype = \"string\"\n"
            ),
        ),
    ] {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "");
        write_release_preset(&home, &root, &job_url);
        fs::write(home.data_dir().join("history.toml"), &bad_history).unwrap();

        let (output, recorded) = run_example_build(
            &home,
            &mut server,
            &["-U", &job_url, "--preset", "release"],
            false,
            false,
        )
        .await;

        assert_eq!(recorded.len(), 3, "[{label}] build trigger should still be reached");
        let stderr = output.stderr_plain();
        assert_eq!(
            stderr.matches("Warning: failed to load build history").count(),
            1,
            "[{label}] expected single history warning:\n{stderr}"
        );
        assert!(
            !stderr.contains(LEAK_CANARY),
            "[{label}] leaked raw history value:\n{stderr}"
        );
        assert_eq!(
            fs::read_to_string(home.data_dir().join("history.toml")).unwrap(),
            bad_history,
            "[{label}] history.toml must remain byte-for-byte untouched"
        );
    }

    // 2. Unversioned file with valid current ParamInfo structure must NOT have its value wiped to "".
    {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "");
        write_release_preset(&home, &root, &job_url);
        let unversioned_v1 = format!(
            r#"[[entries]]
job_url = "{root}/job/other"
name = "other"
created_at = 1000

[entries.params.BRANCH]
value = "main"
type = "string"
"#
        );
        fs::write(home.data_dir().join("history.toml"), &unversioned_v1).unwrap();

        let (output, recorded) = run_example_build(
            &home,
            &mut server,
            &["-U", &job_url, "--preset", "release"],
            false,
            false,
        )
        .await;

        assert_eq!(recorded.len(), 3);
        assert!(
            !output.stderr_plain().contains("Warning: failed to load build history"),
            "valid unversioned v1 history should load without warning:\n{}",
            output.stderr_plain()
        );
        let after = fs::read_to_string(home.data_dir().join("history.toml")).unwrap();
        assert!(
            after.contains("value = \"main\""),
            "unversioned v1 ParamInfo value must be preserved, not wiped to empty:\n{after}"
        );
    }

    // 3. Unversioned file with legacy `[entries.user_params]` must upgrade to v1 ParamInfo
    //    rather than silently dropping `user_params` on serde deserialization.
    {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "");
        write_release_preset(&home, &root, &job_url);
        let unversioned_legacy = format!(
            r#"[[entries]]
job_url = "{root}/job/other"
name = "other"
created_at = 1000

[entries.user_params]
BRANCH = "main"
"#
        );
        fs::write(home.data_dir().join("history.toml"), &unversioned_legacy).unwrap();

        let (output, recorded) = run_example_build(
            &home,
            &mut server,
            &["-U", &job_url, "--preset", "release"],
            false,
            false,
        )
        .await;

        assert_eq!(recorded.len(), 3);
        assert!(
            !output.stderr_plain().contains("Warning: failed to load build history"),
            "valid legacy user_params history should upgrade without warning:\n{}",
            output.stderr_plain()
        );
        let after = fs::read_to_string(home.data_dir().join("history.toml")).unwrap();
        assert!(after.contains("version = 1"), "{after}");
        assert!(after.contains("value = \"main\""), "{after}");
        assert!(!after.contains("user_params"), "{after}");
    }
}

#[tokio::test]
async fn cli_history_migration_prefers_valid_current_file_and_protects_corrupt_or_conflicting_legacy_sources() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");

    // 1. Valid existing history.toml + leftover HOME/.jenkins_history.toml:
    //    CLI prefers existing valid history.toml (no warning, records new build) and keeps legacy file untouched.
    {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "");
        write_release_preset(&home, &root, &job_url);
        let current_history = "version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/cur\"\nname = \"cur\"\n";
        let legacy_history = "version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/old\"\nname = \"old\"\n";
        fs::write(home.data_dir().join("history.toml"), current_history).unwrap();
        fs::write(home.path().join(".jenkins_history.toml"), legacy_history).unwrap();

        let (output, _recorded) = run_example_build(
            &home,
            &mut server,
            &["-U", &job_url, "--preset", "release"],
            true,
            false,
        )
        .await;

        assert_eq!(output.status_code, Some(0), "stderr:\n{}", output.stderr_plain());
        assert!(
            !output.stderr_plain().contains("Warning: failed to load build history"),
            "valid current history.toml must stay enabled despite leftover legacy file:\n{}",
            output.stderr_plain()
        );
        let updated = fs::read_to_string(home.data_dir().join("history.toml")).unwrap();
        assert!(
            updated.contains("name = \"cur\"") && updated.contains("name = \"example\""),
            "{updated}"
        );
        assert_eq!(
            fs::read_to_string(home.path().join(".jenkins_history.toml")).unwrap(),
            legacy_history
        );
    }

    // 2. No current history.toml + corrupt HOME/.jenkins_history.toml:
    //    warns once, does NOT move corrupt legacy file into history.toml, preserves original legacy file.
    {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "");
        write_release_preset(&home, &root, &job_url);
        let bad_legacy = format!("entries = [\"{LEAK_CANARY}\"]\n");
        fs::write(home.path().join(".jenkins_history.toml"), &bad_legacy).unwrap();

        let (output, recorded) = run_example_build(
            &home,
            &mut server,
            &["-U", &job_url, "--preset", "release"],
            false,
            false,
        )
        .await;

        assert_eq!(recorded.len(), 3);
        let stderr = output.stderr_plain();
        assert_eq!(
            stderr.matches("Warning: failed to load build history").count(),
            1,
            "{stderr}"
        );
        assert!(!stderr.contains(LEAK_CANARY), "{stderr}");
        assert!(
            !home.data_dir().join("history.toml").exists(),
            "must not create broken history.toml"
        );
        assert_eq!(
            fs::read_to_string(home.path().join(".jenkins_history.toml")).unwrap(),
            bad_legacy
        );
    }

    // 3. No current history.toml + BOTH legacy YAML and TOML exist:
    //    warns once, degrades history, preserves both legacy files untouched.
    {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "");
        write_release_preset(&home, &root, &job_url);
        let legacy_yaml = "- job_url: \"http://example.com/job/a\"\n  name: \"a\"\n";
        let legacy_toml = "version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/b\"\nname = \"b\"\n";
        fs::write(home.path().join(".jenkins_history.yaml"), legacy_yaml).unwrap();
        fs::write(home.path().join(".jenkins_history.toml"), legacy_toml).unwrap();

        let (output, recorded) = run_example_build(
            &home,
            &mut server,
            &["-U", &job_url, "--preset", "release"],
            false,
            false,
        )
        .await;

        assert_eq!(recorded.len(), 3);
        assert_eq!(
            output
                .stderr_plain()
                .matches("Warning: failed to load build history")
                .count(),
            1,
            "stderr:\n{}",
            output.stderr_plain()
        );
        assert!(!home.data_dir().join("history.toml").exists());
        assert_eq!(
            fs::read_to_string(home.path().join(".jenkins_history.yaml")).unwrap(),
            legacy_yaml
        );
        assert_eq!(
            fs::read_to_string(home.path().join(".jenkins_history.toml")).unwrap(),
            legacy_toml
        );
    }

    // 4. Existing empty (0-byte) history.toml + legacy HOME/.jenkins_history.toml:
    //    warns once, disables history for this run, and preserves both files untouched.
    {
        let home = IsolatedHome::new();
        write_basic_service_config(&home, &root, "");
        write_release_preset(&home, &root, &job_url);
        let legacy_toml = "version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/old\"\nname = \"old\"\n";
        fs::write(home.data_dir().join("history.toml"), "").unwrap();
        fs::write(home.path().join(".jenkins_history.toml"), legacy_toml).unwrap();

        let (output, recorded) = run_example_build(
            &home,
            &mut server,
            &["-U", &job_url, "--preset", "release"],
            false,
            false,
        )
        .await;

        assert_eq!(recorded.len(), 3);
        assert_eq!(
            output
                .stderr_plain()
                .matches("Warning: failed to load build history")
                .count(),
            1,
            "stderr:\n{}",
            output.stderr_plain()
        );
        assert_eq!(fs::read_to_string(home.data_dir().join("history.toml")).unwrap(), "");
        assert_eq!(
            fs::read_to_string(home.path().join(".jenkins_history.toml")).unwrap(),
            legacy_toml
        );
    }
}

#[tokio::test]
async fn cli_readonly_history_skips_stale_completed_at_and_readonly_config_warns_while_keeping_cookie_in_memory() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let home = IsolatedHome::new();

    let original_config = format!(
        r#"[config]
locale = "en-US"
check_update = false

[[jenkins]]
name = "primary"
url = "{root}"
cookie = "jwt_token=initial-cookie"
"#
    );
    home.write_config(&original_config);
    write_release_preset(&home, &root, &job_url);

    let stale_history = format!(
        r#"version = 1

[[entries]]
job_url = "{job_url}/"
name = "example"
created_at = 1111
completed_at = 2222
"#
    );
    let history_path = home.data_dir().join("history.toml");
    fs::write(&history_path, &stale_history).expect("seed stale history.toml");

    fs::set_permissions(home.config_path(), fs::Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(&history_path, fs::Permissions::from_mode(0o400)).unwrap();

    let (output, recorded) =
        run_example_build(&home, &mut server, &["-U", &job_url, "--preset", "release"], true, true).await;

    fs::set_permissions(home.config_path(), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&history_path, fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(output.status_code, Some(0), "stderr:\n{}", output.stderr_plain());
    let stderr = output.stderr_plain();
    assert!(stderr.contains("Failed to update history"), "stderr:\n{stderr}");
    assert!(
        !stderr.contains("Failed to update completed_at"),
        "must not attempt updating stale completed_at after initial upsert failed:\n{stderr}"
    );
    assert!(
        stderr.contains("Warning: failed to persist updated cookie"),
        "expected normal-mode cookie write failure warning:\n{stderr}"
    );
    assert!(!stderr.contains("rotated-in-memory"), "leaked cookie value:\n{stderr}");
    assert!(!stderr.contains("initial-cookie"), "leaked initial cookie:\n{stderr}");

    assert!(recorded.len() >= 3);
    assert_eq!(
        parse_cookie_header(recorded[2].header("cookie").unwrap_or_default()),
        vec![("jwt_token".to_string(), "rotated-in-memory".to_string())]
    );
    assert_eq!(fs::read_to_string(home.config_path()).unwrap(), original_config);
    assert_eq!(fs::read_to_string(&history_path).unwrap(), stale_history);
}
