use super::*;
use std::fs;
use tempfile::tempdir;

fn service(name: &str, url: &str) -> JenkinsConfig {
    JenkinsConfig {
        name: name.to_string(),
        url: url.to_string(),
        ..Default::default()
    }
}

#[test]
fn matches_exact_job_url_over_base_service_and_never_inherits_parent_folder() {
    let base = service("base", "https://ci.example.com/jenkins");
    let folder = service("folder", "https://ci.example.com/jenkins/job/team");
    let exact = service("exact", "https://ci.example.com/jenkins/job/team/job/app");

    // Exact job URL wins even when placed after base and folder entries.
    let ordered = vec![base.clone(), folder.clone(), exact.clone()];
    let (idx, matched) =
        find_matching_service(&ordered, "https://CI.EXAMPLE.COM:443/jenkins/job/team/job/app/").unwrap();
    assert_eq!(idx, 2);
    assert_eq!(matched.name, "exact");

    // Nested job under a configured folder must NOT inherit the folder entry's credentials;
    // it falls back to the full Jenkins service base before the first `/job/`.
    let (idx, matched) = find_matching_service(&ordered, "https://ci.example.com/jenkins/job/team/job/other").unwrap();
    assert_eq!(idx, 0);
    assert_eq!(matched.name, "base");

    // When only the folder job entry is configured (no service base), a child job must not match.
    let folder_only = vec![folder.clone()];
    assert!(find_matching_service(&folder_only, "https://ci.example.com/jenkins/job/team/job/other").is_none());

    // Direct base URL matches exact base service rather than any job entry.
    let reversed = vec![exact, folder, base];
    let (idx, matched) = find_matching_service(&reversed, "https://ci.example.com/jenkins/").unwrap();
    assert_eq!(idx, 2);
    assert_eq!(matched.name, "base");

    // Equal specificity preserves first-match order in config.
    let duplicates = vec![
        service("first", "http://127.0.0.1:8080/jenkins"),
        service("second", "http://127.0.0.1:8080/jenkins/"),
    ];
    let (idx, matched) = find_matching_service(&duplicates, "http://127.0.0.1:8080/jenkins/job/app").unwrap();
    assert_eq!(idx, 0);
    assert_eq!(matched.name, "first");
}

#[test]
fn rejects_sibling_prefix_different_context_cross_scheme_port_and_protocol_stripping() {
    let services = vec![
        service("root", "http://127.0.0.1:8080"),
        service("ctx", "http://127.0.0.1:8080/jenkins"),
        service("job", "http://127.0.0.1:8080/jenkins/job/app"),
        service("https-only", "https://ci.example.com/jenkins"),
        service("unparseable-https", "https://[bad-host/jenkins"),
    ];

    // Sibling context prefix must never match `/jenkins`.
    assert!(find_matching_service(&services, "http://127.0.0.1:8080/jenkins-evil/job/app").is_none());
    // Nested unknown context under `/jenkins` must not match `/jenkins`.
    assert!(find_matching_service(&services, "http://127.0.0.1:8080/jenkins/extra/job/app").is_none());
    // Different context path must not fall back to root `/`.
    assert!(find_matching_service(&services, "http://127.0.0.1:8080/other/job/app").is_none());
    // Sibling job name must not match `/jenkins/job/app` (falls back to `/jenkins` base).
    let (idx, matched) = find_matching_service(&services, "http://127.0.0.1:8080/jenkins/job/app-prod").unwrap();
    assert_eq!(idx, 1);
    assert_eq!(matched.name, "ctx");
    // Scheme and port mismatches must never share credentials.
    assert!(find_matching_service(&services, "http://ci.example.com/jenkins/job/app").is_none());
    assert!(find_matching_service(&services, "http://127.0.0.1:9090/jenkins/job/app").is_none());
    // Unparseable URLs must never strip scheme to widen credential matching.
    assert!(find_matching_service(&services, "http://[bad-host/jenkins").is_none());
}

#[test]
fn matches_nested_jobs_and_encoded_segments_under_context_path() {
    let services = vec![
        service("unrelated", "http://127.0.0.1:8080/jenkins-other"),
        service("ctx", "http://127.0.0.1:8080/jenkins/"),
    ];
    let (idx, matched) = find_matching_service(
        &services,
        "http://127.0.0.1:8080/jenkins/job/my%20folder/job/nested%20app/",
    )
    .unwrap();
    assert_eq!(idx, 1);
    assert_eq!(matched.name, "ctx");
}

#[test]
fn persist_cookie_updates_merges_allowed_keys_and_preserves_other_keys_and_entries() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join(CONFIG_FILE);
    fs::write(
        &config_path,
        r#"[config]
locale = "en-US"

[[jenkins]]
name = "unrelated"
url = "http://127.0.0.1:8080/other"
cookie = "jwt_token=keep-other"

[[jenkins]]
name = "base"
url = "http://127.0.0.1:8080"
user = "base-user"
cookie = "jwt_token=base-old; other=keep-base"

[[jenkins]]
name = "exact-job"
url = "http://127.0.0.1:8080/job/example"
user = "job-user"
cookie = "jwt_token=job-old; other=keep-job"
"#,
    )
    .unwrap();

    let target = CookiePersistTarget {
        index: 2,
        url: "http://127.0.0.1:8080/job/example".to_string(),
        name: "exact-job".to_string(),
        user: "job-user".to_string(),
        allowed_keys: Some(HashSet::from(["jwt_token".to_string()])),
    };

    assert!(persist_cookie_updates_in_file(
        &config_path,
        &target,
        &[("jwt_token".to_string(), "job-fresh".to_string())]
    )
    .unwrap());

    let updated: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    let entries = updated["jenkins"].as_array().unwrap();
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=keep-other"));
    assert_eq!(
        entries[1]["cookie"].as_str(),
        Some("jwt_token=base-old; other=keep-base")
    );
    assert_eq!(entries[1]["user"].as_str(), Some("base-user"));
    assert_eq!(
        entries[2]["cookie"].as_str(),
        Some("jwt_token=job-fresh; other=keep-job")
    );
    assert_eq!(entries[2]["user"].as_str(), Some("job-user"));

    // Public URL-based persistence still enforces exact scheme/port boundaries.
    assert!(
        !persist_cookie_by_url_in_file(&config_path, "http://127.0.0.1:8080/jenkins-evil", "jwt_token=never").unwrap()
    );
    assert!(
        !persist_cookie_by_url_in_file(&config_path, "https://127.0.0.1:8080/job/example", "jwt_token=never").unwrap()
    );
    assert!(
        !persist_cookie_by_url_in_file(&config_path, "http://127.0.0.1:9090/job/example", "jwt_token=never").unwrap()
    );
}

#[test]
fn persist_cookie_skips_when_source_entry_deleted_and_same_url_account_shifts_into_index() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join(CONFIG_FILE);

    // Initially two entries share the same URL with different names/users.
    fs::write(
        &config_path,
        r#"[[jenkins]]
name = "acct-a"
url = "http://127.0.0.1:8080/jenkins"
user = "alice"
cookie = "jwt_token=alice-old"

[[jenkins]]
name = "acct-b"
url = "http://127.0.0.1:8080/jenkins"
user = "bob"
cookie = "jwt_token=bob-old"
"#,
    )
    .unwrap();

    // Selecting the second duplicate-URL account updates only index 1.
    let bob_target = CookiePersistTarget {
        index: 1,
        url: "http://127.0.0.1:8080/jenkins".to_string(),
        name: "acct-b".to_string(),
        user: "bob".to_string(),
        allowed_keys: Some(HashSet::from(["jwt_token".to_string()])),
    };
    assert!(persist_cookie_updates_in_file(
        &config_path,
        &bob_target,
        &[("jwt_token".to_string(), "bob-fresh".to_string())]
    )
    .unwrap());

    let updated: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    let entries = updated["jenkins"].as_array().unwrap();
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=alice-old"));
    assert_eq!(entries[1]["cookie"].as_str(), Some("jwt_token=bob-fresh"));

    // Simulate deleting acct-a before alice's in-flight refresh finishes: acct-b shifts to index 0
    // with the exact same URL. Persistence must verify source identity (name/user) and skip.
    let alice_target = CookiePersistTarget {
        index: 0,
        url: "http://127.0.0.1:8080/jenkins".to_string(),
        name: "acct-a".to_string(),
        user: "alice".to_string(),
        allowed_keys: Some(HashSet::from(["jwt_token".to_string()])),
    };
    fs::write(
        &config_path,
        r#"[[jenkins]]
name = "acct-b"
url = "http://127.0.0.1:8080/jenkins"
user = "bob"
cookie = "jwt_token=bob-fresh"
"#,
    )
    .unwrap();

    assert!(!persist_cookie_updates_in_file(
        &config_path,
        &alice_target,
        &[("jwt_token".to_string(), "alice-fresh".to_string())]
    )
    .unwrap());

    let after_skip: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    let entries = after_skip["jenkins"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"].as_str(), Some("acct-b"));
    assert_eq!(entries[0]["user"].as_str(), Some("bob"));
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=bob-fresh"));
}

#[test]
fn resolve_enable_history_follows_service_then_global_then_default_true() {
    let default_svc = JenkinsConfig::default();
    let enabled_svc = JenkinsConfig {
        enable_history: Some(true),
        ..Default::default()
    };
    let disabled_svc = JenkinsConfig {
        enable_history: Some(false),
        ..Default::default()
    };
    let global_none = GlobalConfig::default();
    let global_true = GlobalConfig {
        enable_history: Some(true),
        ..Default::default()
    };
    let global_false = GlobalConfig {
        enable_history: Some(false),
        ..Default::default()
    };

    assert!(resolve_enable_history(&default_svc, None));
    assert!(resolve_enable_history(&default_svc, Some(&global_none)));
    assert!(resolve_enable_history(&default_svc, Some(&global_true)));
    assert!(!resolve_enable_history(&default_svc, Some(&global_false)));
    assert!(resolve_enable_history(&enabled_svc, Some(&global_false)));
    assert!(!resolve_enable_history(&disabled_svc, Some(&global_true)));
}

#[test]
fn load_config_from_path_rejects_corrupt_type_error_and_failed_yaml_without_leaking_secrets() {
    // 1. Corrupt TOML returns Err without echoing secret token/cookie.
    {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join(CONFIG_FILE);
        let broken = r#"[config]
locale = "en-US"

[[jenkins]]
token = "very-secret-token"
cookie = "jwt_token=very-secret-cookie"
url = [unclosed
"#;
        fs::write(&config_path, broken).unwrap();
        let err = load_config_from_path(&config_path).unwrap_err().to_string();
        assert!(!err.contains("very-secret-token"), "error leaked token: {err}");
        assert!(!err.contains("very-secret-cookie"), "error leaked cookie: {err}");
        assert_eq!(fs::read_to_string(&config_path).unwrap(), broken);
    }

    // 2. Wrong field type in [config] or [[jenkins]] fails instead of silently falling back to default.
    for invalid in [
        "[config]\nenable_history = \"false\"\n",
        "[config]\ntimeout = \"30\"\n",
        "[[jenkins]]\nname = \"a\"\nurl = \"http://127.0.0.1\"\nincludes = \"not-an-array\"\n",
    ] {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join(CONFIG_FILE);
        fs::write(&config_path, invalid).unwrap();
        assert!(
            load_config_from_path(&config_path).is_err(),
            "expected type error for:\n{invalid}"
        );
    }

    // 3. Invalid legacy .jenkins.yaml fails without creating a blank .jenkins.toml.
    {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join(CONFIG_FILE);
        let yaml_path = config_path.with_extension("yaml");
        let bad_yaml = "- name: [unterminated\n";
        fs::write(&yaml_path, bad_yaml).unwrap();

        assert!(load_config_from_path(&config_path).is_err());
        assert!(
            !config_path.exists(),
            "must not create blank .jenkins.toml over failed YAML"
        );
        assert_eq!(fs::read_to_string(&yaml_path).unwrap(), bad_yaml);
    }

    // 4. Truly missing config creates default .jenkins.toml (0600 on Unix).
    {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join(CONFIG_FILE);
        let loaded = load_config_from_path(&config_path).unwrap();
        assert!(config_path.exists());
        assert_eq!(loaded.jenkins.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&config_path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}

#[test]
fn persist_cookie_updates_fails_cleanly_on_readonly_config_without_leaking_cookie() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join(CONFIG_FILE);
    let original = r#"[[jenkins]]
name = "primary"
url = "http://127.0.0.1:8080/jenkins"
user = "alice"
cookie = "jwt_token=old-secret"
"#;
    fs::write(&config_path, original).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o400)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(&config_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&config_path, perms).unwrap();
    }

    let target = CookiePersistTarget {
        index: 0,
        url: "http://127.0.0.1:8080/jenkins".to_string(),
        name: "primary".to_string(),
        user: "alice".to_string(),
        allowed_keys: Some(["jwt_token".to_string()].into_iter().collect()),
    };
    let err = persist_cookie_updates_in_file(
        &config_path,
        &target,
        &[("jwt_token".to_string(), "fresh-secret-cookie".to_string())],
    )
    .unwrap_err()
    .to_string();
    assert!(!err.contains("fresh-secret-cookie"), "error leaked cookie: {err}");
    assert_eq!(fs::read_to_string(&config_path).unwrap(), original);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(&config_path).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&config_path, perms).unwrap();
    }
}

#[test]
fn persist_cookie_updates_merges_with_concurrent_edit_made_while_lock_held() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join(CONFIG_FILE);
    fs::write(
        &config_path,
        r#"# keep header comment
[config]
locale = "en-US"

[[jenkins]]
# service A comment
name = "svc-a"
url = "http://127.0.0.1:8080/a"
user = "alice"
cookie = "jwt_token=old-a; keep_a=orig" # keep-inline-a

[[jenkins]]
name = "svc-b"
url = "http://127.0.0.1:8080/b"
user = "bob"
cookie = "jwt_token=old-b; keep_b=orig" # keep-inline-b
"#,
    )
    .unwrap();

    // Hold `.jenkins.toml.lock`, start a waiter updating svc-a, edit svc-b while lock is held,
    // then release so the waiter must re-read the updated file and merge cleanly.
    let lock = FileLock::acquire(&config_path).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_done_flag = worker_done.clone();
    let path_for_worker = config_path.clone();
    let handle = std::thread::spawn(move || {
        let target = CookiePersistTarget {
            index: 0,
            url: "http://127.0.0.1:8080/a".to_string(),
            name: "svc-a".to_string(),
            user: "alice".to_string(),
            allowed_keys: Some(["jwt_token".to_string()].into_iter().collect()),
        };
        tx.send(()).unwrap();
        let res = persist_cookie_updates_in_file(
            &path_for_worker,
            &target,
            &[("jwt_token".to_string(), "fresh-a".to_string())],
        );
        worker_done_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        res
    });

    rx.recv().unwrap();
    let modified = fs::read_to_string(&config_path)
        .unwrap()
        .replace("jwt_token=old-b; keep_b=orig", "jwt_token=fresh-b; keep_b=orig");
    atomic_write_file(&config_path, modified.as_bytes()).unwrap();
    assert!(!worker_done.load(std::sync::atomic::Ordering::SeqCst));
    drop(lock);

    assert!(handle.join().unwrap().unwrap());
    let rendered = fs::read_to_string(&config_path).unwrap();
    assert!(rendered.contains("# keep header comment"));
    assert!(rendered.contains("# service A comment"));
    assert!(
        rendered.contains(r#"cookie = "jwt_token=fresh-a; keep_a=orig" # keep-inline-a"#),
        "inline comment dropped on svc-a:\n{rendered}"
    );
    assert!(
        rendered.contains(r#"cookie = "jwt_token=fresh-b; keep_b=orig" # keep-inline-b"#),
        "inline comment dropped on svc-b:\n{rendered}"
    );
    let parsed: toml::Value = toml::from_str(&rendered).unwrap();
    let entries = parsed["jenkins"].as_array().unwrap();
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=fresh-a; keep_a=orig"));
    assert_eq!(entries[1]["cookie"].as_str(), Some("jwt_token=fresh-b; keep_b=orig"));

    // Public URL API shares the same lock, preserves inline decor, and keeps full replacement semantics.
    let lock = FileLock::acquire(&config_path).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_done_flag = worker_done.clone();
    let path_for_worker = config_path.clone();
    let handle = std::thread::spawn(move || {
        tx.send(()).unwrap();
        let res = persist_cookie_by_url_in_file(&path_for_worker, "http://127.0.0.1:8080/b", "jwt_token=replaced-b");
        worker_done_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        res
    });

    rx.recv().unwrap();
    let modified = fs::read_to_string(&config_path)
        .unwrap()
        .replace("jwt_token=fresh-a; keep_a=orig", "jwt_token=newer-a; keep_a=orig");
    atomic_write_file(&config_path, modified.as_bytes()).unwrap();
    assert!(!worker_done.load(std::sync::atomic::Ordering::SeqCst));
    drop(lock);

    assert!(handle.join().unwrap().unwrap());
    let rendered = fs::read_to_string(&config_path).unwrap();
    assert!(
        rendered.contains(r#"cookie = "jwt_token=replaced-b" # keep-inline-b"#),
        "inline comment dropped by URL API:\n{rendered}"
    );
    let parsed: toml::Value = toml::from_str(&rendered).unwrap();
    let entries = parsed["jenkins"].as_array().unwrap();
    assert_eq!(entries[0]["cookie"].as_str(), Some("jwt_token=newer-a; keep_a=orig"));
    assert_eq!(entries[1]["cookie"].as_str(), Some("jwt_token=replaced-b"));
}

#[test]
fn persist_cookie_updates_intersects_startup_and_latest_allowed_keys_and_supports_first_time_cookie_updates() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join(CONFIG_FILE);

    // 1. User removed `sid` from on-disk `cookie` mid-run -> only `jwt_token` may be written.
    fs::write(
        &config_path,
        r#"[[jenkins]]
name = "primary"
url = "http://127.0.0.1:8080/jenkins"
user = "alice"
cookie = "jwt_token=old-jwt; other=keep"
"#,
    )
    .unwrap();
    let target = CookiePersistTarget {
        index: 0,
        url: "http://127.0.0.1:8080/jenkins".to_string(),
        name: "primary".to_string(),
        user: "alice".to_string(),
        allowed_keys: Some(["jwt_token".to_string(), "sid".to_string()].into_iter().collect()),
    };
    let updated = persist_cookie_updates_in_file(
        &config_path,
        &target,
        &[
            ("jwt_token".to_string(), "new-jwt".to_string()),
            ("sid".to_string(), "revoked-sid".to_string()),
            ("other".to_string(), "cli-override".to_string()),
        ],
    )
    .unwrap();
    assert!(updated);
    let parsed: toml::Value = toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(
        parsed["jenkins"][0]["cookie"].as_str(),
        Some("jwt_token=new-jwt; other=keep")
    );

    // 2. First-time write when `[jenkins.cookie_refresh.cookie_updates]` is configured without an initial `cookie`.
    let first_time_dir = tempdir().unwrap();
    let first_time_path = first_time_dir.path().join(CONFIG_FILE);
    fs::write(
        &first_time_path,
        r#"[[jenkins]]
name = "primary"
url = "http://127.0.0.1:8080/jenkins"
user = "alice"

[jenkins.cookie_refresh]
url = "http://127.0.0.1:8080/auth/refresh"

[jenkins.cookie_refresh.cookie_updates]
jwt_token = "body.json:token"
"#,
    )
    .unwrap();
    let first_target = CookiePersistTarget {
        index: 0,
        url: "http://127.0.0.1:8080/jenkins".to_string(),
        name: "primary".to_string(),
        user: "alice".to_string(),
        allowed_keys: Some(["jwt_token".to_string(), "sid".to_string()].into_iter().collect()),
    };
    assert!(persist_cookie_updates_in_file(
        &first_time_path,
        &first_target,
        &[
            ("jwt_token".to_string(), "first-jwt".to_string()),
            ("sid".to_string(), "not-in-latest-cookie-updates".to_string()),
        ],
    )
    .unwrap());
    let parsed: toml::Value = toml::from_str(&fs::read_to_string(&first_time_path).unwrap()).unwrap();
    assert_eq!(parsed["jenkins"][0]["cookie"].as_str(), Some("jwt_token=first-jwt"));

    // 3. User removed both `cookie` and `cookie_refresh` -> revocation respected, nothing written.
    let revoked_content = r#"[[jenkins]]
name = "primary"
url = "http://127.0.0.1:8080/jenkins"
user = "alice"
"#;
    fs::write(&config_path, revoked_content).unwrap();
    assert!(!persist_cookie_updates_in_file(
        &config_path,
        &target,
        &[("jwt_token".to_string(), "should-not-write".to_string())],
    )
    .unwrap());
    assert_eq!(fs::read_to_string(&config_path).unwrap(), revoked_content);

    // 4. Disallowed-only update (e.g. CLI `-c` temporary key) skips before acquiring any lock.
    let no_lock_dir = tempdir().unwrap();
    let no_lock_path = no_lock_dir.path().join(CONFIG_FILE);
    let no_lock_content = r#"[[jenkins]]
name = "primary"
url = "http://127.0.0.1:8080/jenkins"
user = "alice"
cookie = "jwt_token=keep; extra=file"
"#;
    fs::write(&no_lock_path, no_lock_content).unwrap();
    let narrow_target = CookiePersistTarget {
        index: 0,
        url: "http://127.0.0.1:8080/jenkins".to_string(),
        name: "primary".to_string(),
        user: "alice".to_string(),
        allowed_keys: Some(["jwt_token".to_string()].into_iter().collect()),
    };
    assert!(!persist_cookie_updates_in_file(
        &no_lock_path,
        &narrow_target,
        &[("extra".to_string(), "cli-temp".to_string())],
    )
    .unwrap());
    assert_eq!(fs::read_to_string(&no_lock_path).unwrap(), no_lock_content);
    assert!(!no_lock_dir.path().join(".jenkins.toml.lock").exists());
}

#[test]
fn persist_cookie_rejects_corrupt_type_error_and_missing_config_without_overwriting() {
    let target = CookiePersistTarget {
        index: 0,
        url: "http://127.0.0.1:8080/jenkins".to_string(),
        name: "primary".to_string(),
        user: "alice".to_string(),
        allowed_keys: Some(["jwt_token".to_string()].into_iter().collect()),
    };
    let secret = "SUPER_SECRET_COOKIE_VALUE";

    for broken in [
        "[[jenkins]]\nname = [unterminated\n",
        "[config]\ntimeout = \"not-an-int\"\n\n[[jenkins]]\nname = \"primary\"\nurl = \"http://127.0.0.1:8080/jenkins\"\nuser = \"alice\"\ncookie = \"jwt_token=old\"\n",
        "[[jenkins]]\nname = \"primary\"\nurl = \"http://127.0.0.1:8080/jenkins\"\nuser = \"alice\"\ncookie = 12345\n",
    ] {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join(CONFIG_FILE);
        fs::write(&config_path, broken).unwrap();

        let err = persist_cookie_updates_in_file(
            &config_path,
            &target,
            &[("jwt_token".to_string(), secret.to_string())],
        )
        .unwrap_err()
        .to_string();
        assert!(!err.contains(secret), "error leaked cookie: {err}");
        assert_eq!(fs::read_to_string(&config_path).unwrap(), broken);

        let url_err = persist_cookie_by_url_in_file(
            &config_path,
            "http://127.0.0.1:8080/jenkins",
            &format!("jwt_token={secret}"),
        )
        .unwrap_err()
        .to_string();
        assert!(!url_err.contains(secret), "error leaked cookie: {url_err}");
        assert_eq!(fs::read_to_string(&config_path).unwrap(), broken);
    }

    // Missing file: returns Ok(false), never recreates config, never creates lock file.
    let missing_dir = tempdir().unwrap();
    let missing_path = missing_dir.path().join(CONFIG_FILE);
    assert!(
        !persist_cookie_updates_in_file(&missing_path, &target, &[("jwt_token".to_string(), secret.to_string())],)
            .unwrap()
    );
    assert!(!persist_cookie_by_url_in_file(
        &missing_path,
        "http://127.0.0.1:8080/jenkins",
        &format!("jwt_token={secret}"),
    )
    .unwrap());
    assert!(!missing_path.exists());
    assert!(!missing_dir.path().join(".jenkins.toml.lock").exists());
}

#[test]
fn persist_cookie_lock_timeout_fails_without_lockless_fallback_and_read_creates_no_lock() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join(CONFIG_FILE);
    let lock_path = dir.path().join(".jenkins.toml.lock");
    let original = r#"[config]
locale = "en-US"

[[jenkins]]
name = "primary"
url = "http://127.0.0.1:8080/jenkins"
user = "alice"
cookie = "jwt_token=old-secret"
"#;
    fs::write(&config_path, original).unwrap();

    // Normal read and empty/no-allowed-keys writes must not create `.jenkins.toml.lock`.
    let loaded = load_config_from_path(&config_path).unwrap();
    assert_eq!(loaded.jenkins.len(), 1);
    assert!(!lock_path.exists());

    let empty_target = CookiePersistTarget {
        index: 0,
        url: "http://127.0.0.1:8080/jenkins".to_string(),
        name: "primary".to_string(),
        user: "alice".to_string(),
        allowed_keys: None,
    };
    assert!(!persist_cookie_updates_in_file(
        &config_path,
        &empty_target,
        &[("jwt_token".to_string(), "fresh".to_string())],
    )
    .unwrap());
    assert!(!lock_path.exists());

    // Hold lock: both persistence entry points must time out cleanly without falling back to lockless write.
    let _guard = FileLock::acquire(&config_path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "lock file mode should be 0600, got {:o}", mode);
    }

    let target = CookiePersistTarget {
        index: 0,
        url: "http://127.0.0.1:8080/jenkins".to_string(),
        name: "primary".to_string(),
        user: "alice".to_string(),
        allowed_keys: Some(["jwt_token".to_string()].into_iter().collect()),
    };
    let secret = "FRESH_TIMEOUT_SECRET";
    let err = persist_cookie_updates_in_file(&config_path, &target, &[("jwt_token".to_string(), secret.to_string())])
        .unwrap_err()
        .to_string();
    assert!(err.contains("Timed out waiting for lock"), "unexpected error: {err}");
    assert!(!err.contains(secret), "error leaked cookie: {err}");
    assert_eq!(fs::read_to_string(&config_path).unwrap(), original);

    let url_err = persist_cookie_by_url_in_file(
        &config_path,
        "http://127.0.0.1:8080/jenkins",
        &format!("jwt_token={secret}"),
    )
    .unwrap_err()
    .to_string();
    assert!(
        url_err.contains("Timed out waiting for lock"),
        "unexpected error: {url_err}"
    );
    assert!(!url_err.contains(secret), "error leaked cookie: {url_err}");
    assert_eq!(fs::read_to_string(&config_path).unwrap(), original);
}
