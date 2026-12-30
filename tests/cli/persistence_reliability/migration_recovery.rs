use super::{
    run_example_build, write_basic_service_config, write_release_preset, IsolatedHome, MockJenkinsServer, MockResponse,
    LEAK_CANARY, SHORT_TIMEOUT,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const HISTORY_WARNING: &str = "Warning: failed to load build history";

fn configured_home(server: &MockJenkinsServer, settings: &str) -> IsolatedHome {
    let home = IsolatedHome::new();
    let root = server.url().to_string();
    write_basic_service_config(&home, &root, settings);
    write_release_preset(&home, &root, &format!("{root}/job/example"));
    home
}

// The mock intentionally rejects the build POST after the CLI has saved its history.
async fn run_release(home: &IsolatedHome, server: &mut MockJenkinsServer) -> String {
    let job = format!("{}/job/example", server.url());
    let (output, recorded) = run_example_build(home, server, &["-U", &job, "--preset", "release"], false, false).await;
    let stderr = output.stderr_plain();
    assert!(!stderr.contains(LEAK_CANARY) && !output.stdout_plain().contains(LEAK_CANARY));
    assert_eq!(recorded.len(), 3, "{stderr}");
    assert_eq!(recorded[2].method, "POST");
    stderr
}

fn assert_private(path: &Path) {
    assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
}

#[tokio::test]
async fn cli_legacy_yaml_creates_one_private_backup_and_restarts_without_an_extra_upgrade() {
    let mut server = MockJenkinsServer::start().await;
    let home = configured_home(&server, "");
    let yaml = format!(
        "- job_url: \"{}/job/old\"\r\n  name: old\r\n  user_params:\r\n    BRANCH: main\r\n",
        server.url()
    );
    let src = home.path().join(".jenkins_history.yaml");
    let bak = home.path().join(".jenkins_history.yaml.bak");
    fs::write(&src, &yaml).unwrap();

    for _ in 0..2 {
        assert!(!run_release(&home, &mut server).await.contains(HISTORY_WARNING));
        assert!(!src.exists());
        assert_eq!(fs::read(&bak).unwrap(), yaml.as_bytes());
        assert_private(&bak);
        assert_private(&home.history_path());
        let history = fs::read_to_string(home.history_path()).unwrap();
        assert!(history.contains("version = 1"));
        assert!(history.contains("value = \"main\""));
        assert!(history.contains("name = \"example\""));
        assert!(!home.data_dir().join("history.toml.bak").exists());
    }
}

#[tokio::test]
async fn cli_empty_legacy_toml_is_backed_up_and_accepts_new_history() {
    let mut server = MockJenkinsServer::start().await;
    let home = configured_home(&server, "");
    let src = home.path().join(".jenkins_history.toml");
    let bak = home.path().join(".jenkins_history.toml.bak");
    fs::write(&src, "").unwrap();

    assert!(!run_release(&home, &mut server).await.contains(HISTORY_WARNING));
    assert!(!src.exists());
    assert_eq!(fs::read(&bak).unwrap(), b"");
    assert_private(&bak);
    let history = fs::read_to_string(home.history_path()).unwrap();
    assert!(history.contains("version = 1"));
    assert!(history.contains("name = \"example\""));
}

#[tokio::test]
async fn cli_in_place_upgrade_requires_a_matching_backup_to_resume() {
    let mut server = MockJenkinsServer::start().await;
    let home = configured_home(&server, "");
    let v0 = format!(
        "version = 0\n[[entries]]\njob_url = \"{}/job/old\"\nname = \"old\"\n[entries.params]\nBRANCH = \"main\"\n",
        server.url()
    );
    let bak = home.data_dir().join("history.toml.bak");
    fs::write(home.history_path(), &v0).unwrap();
    fs::write(&bak, "# conflicting backup\n").unwrap();

    assert_eq!(
        run_release(&home, &mut server).await.matches(HISTORY_WARNING).count(),
        1
    );
    assert_eq!(fs::read_to_string(home.history_path()).unwrap(), v0);
    assert_eq!(fs::read_to_string(&bak).unwrap(), "# conflicting backup\n");

    fs::write(&bak, &v0).unwrap();
    assert!(!run_release(&home, &mut server).await.contains(HISTORY_WARNING));
    let history = fs::read_to_string(home.history_path()).unwrap();
    assert!(history.contains("version = 1"));
    assert!(history.contains("value = \"main\""));
    assert_eq!(fs::read_to_string(&bak).unwrap(), v0);
}

#[tokio::test]
async fn cli_disabled_history_does_not_create_migration_backups() {
    let mut server = MockJenkinsServer::start().await;
    let home = configured_home(&server, "enable_history = false\n");
    let yaml = "- job_url: \"http://example.com/job/old\"\n  name: \"old\"\n";
    let src = home.path().join(".jenkins_history.yaml");
    fs::write(&src, yaml).unwrap();

    assert!(!run_release(&home, &mut server).await.contains(HISTORY_WARNING));
    assert_eq!(fs::read_to_string(src).unwrap(), yaml);
    assert!(!home.path().join(".jenkins_history.yaml.bak").exists());
    assert!(!home.history_path().exists());
}

#[tokio::test]
async fn cli_config_recovers_from_identical_backup_and_rejects_conflicts_without_leaking_secrets() {
    let mut server = MockJenkinsServer::start().await;
    let root = server.url().to_string();
    let job_url = format!("{root}/job/example");
    let yaml = format!(
        r#"- name: "SIT\nline2"
  url: "{root}"
  user: "ci-user"
  token: "{LEAK_CANARY}"
  cookie: null
  enable_history: false
"#
    );
    let home = IsolatedHome::new();
    let src = home.path().join(".jenkins.yaml");
    let bak = home.path().join(".jenkins.yaml.bak");
    fs::write(&src, &yaml).unwrap();
    fs::write(&bak, "# older backup\n").unwrap();

    let (output, recorded) = home
        .spawn_cli(&["-U", &job_url, "--preset", "release"], &[])
        .run_with_mock(&mut server, SHORT_TIMEOUT, |_| MockResponse::ok("{}"))
        .await;
    assert_eq!(output.status_code, Some(1));
    assert!(recorded.is_empty());
    assert!(!output.stderr_plain().contains(LEAK_CANARY) && !output.stdout_plain().contains(LEAK_CANARY));
    assert!(!home.config_path().exists());
    assert_eq!(fs::read_to_string(&src).unwrap(), yaml);
    assert_eq!(fs::read_to_string(&bak).unwrap(), "# older backup\n");

    write_release_preset(&home, &root, &job_url);
    // The migrated config defaults to automatic update checks. Keep this test offline.
    fs::write(home.data_dir().join("update_check"), u64::MAX.to_string()).unwrap();
    fs::write(&bak, &yaml).unwrap();
    run_release(&home, &mut server).await;
    assert!(!src.exists());
    assert_eq!(fs::read_to_string(&bak).unwrap(), yaml);
    assert_private(&home.config_path());
    assert!(!home.history_path().exists());
}
