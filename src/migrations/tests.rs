use super::recovery::{
    backup_path_for, commit_cross_file_migration, commit_in_place_upgrade, finalize_cross_file_cleanup,
    format_in_place_sync_warning, verify_in_place_source_unchanged,
};
use super::*;
use std::fs;
use std::io::{self, ErrorKind};
use tempfile::tempdir;

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn config_yaml_toml_edit_escapes_special_chars_and_handles_nullable_fields_strictly() {
    let dir = tempdir().unwrap();
    let cfg = dir.path().join(".jenkins.toml");
    let yml = dir.path().join(".jenkins.yaml");
    let yaml_content = concat!(
        "- name: \"SIT \\\"quoted\\\"\\\\slash\\r\\nline2\\tindented\\x7fend\"\n",
        "  url: \"http://jenkins.example.com\"\n",
        "  \"custom.key name\": \"v\\\"1\\\\2\"\n",
        "  user: null\n",
        "  token: ~\n",
        "  cookie:\n",
        "  includes: null\n",
        "  excludes: null\n",
        "  enable_history: null\n",
        "  cookie_refresh: null\n",
    );
    fs::write(&yml, yaml_content).unwrap();

    migrate_config_yaml_to_toml(&cfg).unwrap();

    assert!(!yml.exists());
    let bak = backup_path_for(&yml);
    assert_eq!(fs::read(&bak).unwrap(), yaml_content.as_bytes());
    #[cfg(unix)]
    {
        assert_eq!(file_mode(&bak), 0o600);
        assert_eq!(file_mode(&cfg), 0o600);
    }

    let rendered = fs::read_to_string(&cfg).unwrap();
    validate_config_toml(&cfg, &rendered).unwrap();
    let parsed: toml::Value = toml::from_str(&rendered).unwrap();
    let entry = &parsed["jenkins"].as_array().unwrap()[0];
    assert_eq!(
        entry["name"].as_str(),
        Some("SIT \"quoted\"\\slash\r\nline2\tindented\u{007F}end")
    );
    assert_eq!(entry["url"].as_str(), Some("http://jenkins.example.com"));
    assert_eq!(entry["custom.key name"].as_str(), Some("v\"1\\2"));
    assert!(entry.get("user").is_none());
    assert!(entry.get("token").is_none());
    assert!(entry.get("includes").is_none());

    // Unknown or non-nullable fields set to null must be rejected without leaking secrets or creating backup.
    let secret = "TOP_SECRET_YAML_TOKEN_98765";
    for (label, bad_yaml) in [
        (
            "unknown_null",
            format!("- name: \"SIT\"\n  url: \"http://jenkins.example.com\"\n  token: \"{secret}\"\n  unknown_field: null\n"),
        ),
        (
            "name_null",
            format!("- name: null\n  url: \"http://jenkins.example.com\"\n  token: \"{secret}\"\n"),
        ),
        (
            "url_null",
            format!("- name: \"SIT\"\n  url: null\n  token: \"{secret}\"\n"),
        ),
    ] {
        let bad_dir = tempdir().unwrap();
        let bad_cfg = bad_dir.path().join(".jenkins.toml");
        let bad_yml = bad_dir.path().join(".jenkins.yaml");
        fs::write(&bad_yml, &bad_yaml).unwrap();

        let err = migrate_config_yaml_to_toml(&bad_cfg)
            .expect_err(&format!("[{label}] expected error"))
            .to_string();
        assert!(!err.contains(secret), "[{label}] leaked secret: {err}");
        assert!(!bad_cfg.exists(), "[{label}] must not create target");
        assert!(!backup_path_for(&bad_yml).exists(), "[{label}] must not create backup");
        assert_eq!(fs::read_to_string(&bad_yml).unwrap(), bad_yaml, "[{label}]");
    }
}

#[test]
fn backup_reuses_identical_independent_copy_and_rejects_aliases_or_non_regular() {
    let dir = tempdir().unwrap();
    let cfg = dir.path().join(".jenkins.toml");
    let yml = dir.path().join(".jenkins.yaml");
    let bak = backup_path_for(&yml);
    let yaml_content = "- name: \"SIT\"\n  url: \"http://jenkins1.com\"\n";

    // 1. Interrupted crash recovery: identical independent `.bak` already exists -> reused cleanly.
    fs::write(&yml, yaml_content).unwrap();
    fs::write(&bak, yaml_content).unwrap();
    migrate_config_yaml_to_toml(&cfg).unwrap();
    assert!(!yml.exists());
    assert!(cfg.exists());
    assert_eq!(fs::read_to_string(&bak).unwrap(), yaml_content);

    // 2. Non-regular backup (directory) is rejected.
    let dir2 = tempdir().unwrap();
    let cfg2 = dir2.path().join(".jenkins.toml");
    let yml2 = dir2.path().join(".jenkins.yaml");
    let bak2 = backup_path_for(&yml2);
    fs::write(&yml2, yaml_content).unwrap();
    fs::create_dir(&bak2).unwrap();
    assert!(migrate_config_yaml_to_toml(&cfg2).is_err());
    assert!(!cfg2.exists());
    assert_eq!(fs::read_to_string(&yml2).unwrap(), yaml_content);

    // 3. Symlink and hard-link aliases (Unix) are rejected.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let dir3 = tempdir().unwrap();
        let cfg3 = dir3.path().join(".jenkins.toml");
        let yml3 = dir3.path().join(".jenkins.yaml");
        let bak3 = backup_path_for(&yml3);
        fs::write(&yml3, yaml_content).unwrap();
        symlink(&yml3, &bak3).unwrap();
        assert!(migrate_config_yaml_to_toml(&cfg3).is_err());
        assert!(!cfg3.exists());
        assert_eq!(fs::read_to_string(&yml3).unwrap(), yaml_content);

        let dir4 = tempdir().unwrap();
        let cfg4 = dir4.path().join(".jenkins.toml");
        let yml4 = dir4.path().join(".jenkins.yaml");
        let bak4 = backup_path_for(&yml4);
        fs::write(&yml4, yaml_content).unwrap();
        fs::hard_link(&yml4, &bak4).unwrap();
        assert!(migrate_config_yaml_to_toml(&cfg4).is_err());
        assert!(!cfg4.exists());
        assert_eq!(fs::read_to_string(&yml4).unwrap(), yaml_content);

        // FIFO backup must be rejected without hanging.
        let dir5 = tempdir().unwrap();
        let cfg5 = dir5.path().join(".jenkins.toml");
        let yml5 = dir5.path().join(".jenkins.yaml");
        let bak5 = backup_path_for(&yml5);
        fs::write(&yml5, yaml_content).unwrap();
        let c_path = std::ffi::CString::new(bak5.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(migrate_config_yaml_to_toml(&cfg5).is_err());
        assert!(!cfg5.exists());
        assert_eq!(fs::read_to_string(&yml5).unwrap(), yaml_content);
    }
}

#[test]
fn pre_commit_failure_and_already_exists_preserve_source_and_backup_for_retry() {
    let dir = tempdir().unwrap();
    let src = dir.path().join(".jenkins.yaml");
    let bak = backup_path_for(&src);
    let src_bytes = b"- name: \"SIT\"\n  url: \"http://jenkins.example.com\"\n";
    let dst_bytes = b"[config]\n\n[[jenkins]]\nname = \"SIT\"\nurl = \"http://jenkins.example.com\"\n";
    fs::write(&src, src_bytes).unwrap();

    // 1. Pre-commit target failure (target parent is a regular file) preserves source and created backup.
    let blocker = dir.path().join("not-a-dir");
    fs::write(&blocker, b"blocker").unwrap();
    let blocked_dst = blocker.join(".jenkins.toml");
    assert!(commit_cross_file_migration(&src, &blocked_dst, src_bytes, dst_bytes).is_err());
    assert_eq!(fs::read(&src).unwrap(), src_bytes);
    assert_eq!(fs::read(&bak).unwrap(), src_bytes);

    // 2. Target AlreadyExists must fail (never treated as creation success) and preserve source + backup.
    let existing_dst = dir.path().join("existing.toml");
    fs::write(&existing_dst, b"# already-present\n").unwrap();
    let err =
        commit_cross_file_migration(&src, &existing_dst, src_bytes, dst_bytes).expect_err("AlreadyExists must fail");
    assert!(err.to_string().contains("already exists"));
    assert_eq!(fs::read(&existing_dst).unwrap(), b"# already-present\n");
    assert_eq!(fs::read(&src).unwrap(), src_bytes);
    assert_eq!(fs::read(&bak).unwrap(), src_bytes);

    // 3. Subsequent retry to a fresh target reuses identical backup and completes migration cleanly.
    let dst = dir.path().join(".jenkins.toml");
    commit_cross_file_migration(&src, &dst, src_bytes, dst_bytes).unwrap();
    assert!(!src.exists());
    assert_eq!(fs::read(&dst).unwrap(), dst_bytes);
    assert_eq!(fs::read(&bak).unwrap(), src_bytes);
}

#[test]
fn post_commit_sync_source_change_and_cleanup_failures_keep_target_and_recovery_copies() {
    let secret = "SECRET_VALUE_MUST_NOT_LEAK";
    let src_bytes = format!("- name: \"SIT\"\n  token: \"{secret}\"\n").into_bytes();
    let dst_bytes = format!("[config]\n\n[[jenkins]]\nname = \"SIT\"\ntoken = \"{secret}\"\n").into_bytes();

    // 1. Directory sync uncertain -> keeps target, source, and backup; sanitized warning.
    {
        let dir = tempdir().unwrap();
        let src = dir.path().join(".jenkins.yaml");
        let dst = dir.path().join(".jenkins.toml");
        let bak = backup_path_for(&src);
        fs::write(&src, &src_bytes).unwrap();
        fs::write(&dst, &dst_bytes).unwrap();
        fs::write(&bak, &src_bytes).unwrap();

        let warn = finalize_cross_file_cleanup(&src, &dst, &bak, &src_bytes, true, |p| fs::remove_file(p))
            .expect("expected sync uncertainty warning");
        assert_eq!(fs::read(&dst).unwrap(), dst_bytes);
        assert_eq!(fs::read(&src).unwrap(), src_bytes);
        assert_eq!(fs::read(&bak).unwrap(), src_bytes);
        assert!(warn.contains("directory sync"));
        assert!(!warn.contains(secret));
    }

    // 2. Source changed before cleanup -> keeps target, modified source, and original backup.
    {
        let dir = tempdir().unwrap();
        let src = dir.path().join(".jenkins.yaml");
        let dst = dir.path().join(".jenkins.toml");
        let bak = backup_path_for(&src);
        let modified_src = b"# edited concurrently\n";
        fs::write(&src, modified_src).unwrap();
        fs::write(&dst, &dst_bytes).unwrap();
        fs::write(&bak, &src_bytes).unwrap();

        let warn = finalize_cross_file_cleanup(&src, &dst, &bak, &src_bytes, false, |p| fs::remove_file(p))
            .expect("expected source-changed warning");
        assert_eq!(fs::read(&dst).unwrap(), dst_bytes);
        assert_eq!(fs::read(&src).unwrap(), modified_src);
        assert_eq!(fs::read(&bak).unwrap(), src_bytes);
        assert!(warn.contains("source changed"));
        assert!(!warn.contains(secret));
    }

    // 3. Post-commit source removal failure -> keeps target, source, and backup; sanitized warning.
    {
        let dir = tempdir().unwrap();
        let src = dir.path().join(".jenkins.yaml");
        let dst = dir.path().join(".jenkins.toml");
        let bak = backup_path_for(&src);
        fs::write(&src, &src_bytes).unwrap();
        fs::write(&dst, &dst_bytes).unwrap();
        fs::write(&bak, &src_bytes).unwrap();

        let warn = finalize_cross_file_cleanup(&src, &dst, &bak, &src_bytes, false, |_| {
            Err(io::Error::new(ErrorKind::PermissionDenied, "denied"))
        })
        .expect("expected cleanup failure warning");
        assert_eq!(fs::read(&dst).unwrap(), dst_bytes);
        assert_eq!(fs::read(&src).unwrap(), src_bytes);
        assert_eq!(fs::read(&bak).unwrap(), src_bytes);
        assert!(warn.contains("failed to remove legacy source"));
        assert!(!warn.contains(secret));
    }
}

#[test]
fn in_place_history_upgrade_handles_readonly_retry_source_change_and_sync_warning() {
    let dir = tempdir().unwrap();
    let history_path = dir.path().join(HISTORY_FILE);
    let bak_path = backup_path_for(&history_path);
    let v0 = b"version = 0\n\n[[entries]]\njob_url = \"http://example.com/job/a\"\nname = \"a\"\n\n[entries.params]\nBRANCH = \"main\"\n";
    let v1 = b"version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/a\"\nname = \"a\"\n\n[entries.params.BRANCH]\nvalue = \"main\"\ntype = \"string\"\n";

    // 1. Source changed before replace -> verify_in_place_source_unchanged rejects overwrite.
    fs::write(&history_path, b"# changed-before-replace\n").unwrap();
    let err = verify_in_place_source_unchanged(&history_path, &bak_path, v0)
        .expect_err("changed source must abort in-place upgrade");
    assert!(err.to_string().contains("changed before in-place upgrade"));

    // 2. Pre-commit readonly failure creates backup and preserves original v0; retry reuses backup and succeeds.
    fs::write(&history_path, v0).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&history_path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(commit_in_place_upgrade(&history_path, v0, v1).is_err());
        assert_eq!(fs::read(&history_path).unwrap(), v0);
        assert_eq!(fs::read(&bak_path).unwrap(), v0);
        assert_eq!(file_mode(&bak_path), 0o600);
        fs::set_permissions(&history_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    commit_in_place_upgrade(&history_path, v0, v1).unwrap();
    assert_eq!(fs::read(&history_path).unwrap(), v1);
    assert_eq!(fs::read(&bak_path).unwrap(), v0);

    // 3. In-place sync warning stays sanitized and references backup path.
    let warn = format_in_place_sync_warning(&history_path, &bak_path);
    assert!(warn.contains("directory sync"));
    assert!(warn.contains(&bak_path.display().to_string()));
}

#[test]
fn one_step_cli_history_migrations_and_public_location_semantics_stay_consistent() {
    // 1. CLI YAML -> v1 directly (single target write, `<file>.bak` created with 0600 and original bytes).
    let dir = tempdir().unwrap();
    let yaml_path = dir.path().join(".jenkins_history.yaml");
    let history_path = dir.path().join(HISTORY_FILE);
    let yaml_content = concat!(
        "- job_url: \"http://example.com/job/a\"\n",
        "  name: \"a\"\n",
        "  user_params:\n",
        "    BRANCH: \"main\"\n",
        "    API_TOKEN: \"s3cr3t\"\n",
    );
    fs::write(&yaml_path, yaml_content).unwrap();

    migrate_history_yaml_impl(&yaml_path, &history_path, true).unwrap();
    assert!(!yaml_path.exists());
    let yaml_bak = backup_path_for(&yaml_path);
    assert_eq!(fs::read(&yaml_bak).unwrap(), yaml_content.as_bytes());
    #[cfg(unix)]
    {
        assert_eq!(file_mode(&yaml_bak), 0o600);
        assert_eq!(file_mode(&history_path), 0o600);
    }
    let parsed: History = toml::from_str(&fs::read_to_string(&history_path).unwrap()).unwrap();
    assert_eq!(parsed.version, Some(CURRENT_HISTORY_VERSION));
    assert_eq!(parsed.entries.len(), 1);
    assert_eq!(parsed.entries[0].params.as_ref().unwrap()["BRANCH"].value, "main");
    assert_eq!(
        parsed.entries[0].params.as_ref().unwrap()["API_TOKEN"].r#type,
        ParamType::Password
    );

    // 2. CLI location migration converts empty legacy TOML -> canonical non-empty v1 (`version = 1`, `entries = []`).
    let dir2 = tempdir().unwrap();
    let old_toml = dir2.path().join(".jenkins_history.toml");
    let history_path2 = dir2.path().join(HISTORY_FILE);
    fs::write(&old_toml, "   \n").unwrap();

    migrate_history_location_from(&old_toml, &history_path2, true).unwrap();
    assert!(!old_toml.exists());
    let old_bak = backup_path_for(&old_toml);
    assert_eq!(fs::read(&old_bak).unwrap(), b"   \n");
    let raw_v1 = fs::read_to_string(&history_path2).unwrap();
    assert!(!raw_v1.trim().is_empty());
    let parsed2: History = toml::from_str(&raw_v1).unwrap();
    assert_eq!(parsed2.version, Some(CURRENT_HISTORY_VERSION));
    assert!(parsed2.entries.is_empty());

    // 3. Public location migration (`upgrade_to_v1 = false`) moves file while preserving original v0 content.
    let dir3 = tempdir().unwrap();
    let old_v0 = dir3.path().join(".jenkins_history.toml");
    let moved_path = dir3.path().join(HISTORY_FILE);
    let v0_content = "version = 0\n\n[[entries]]\njob_url = \"http://example.com/job/a\"\nname = \"a\"\n\n[entries.params]\nBRANCH = \"main\"\n";
    fs::write(&old_v0, v0_content).unwrap();

    migrate_history_location_from(&old_v0, &moved_path, false).unwrap();
    assert!(!old_v0.exists());
    assert_eq!(fs::read_to_string(&moved_path).unwrap(), v0_content);
    assert_eq!(fs::read_to_string(backup_path_for(&old_v0)).unwrap(), v0_content);
}

#[test]
fn migration_rejects_target_coinciding_with_backup_path_including_parent_alias_without_creating_target() {
    let dir = tempdir().unwrap();
    let real_dir = dir.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let yaml_path = real_dir.join("in.yaml");
    let bak_path = backup_path_for(&yaml_path);
    let yaml_content = "- job_url: \"http://example.com/job/a\"\n  name: \"a\"\n";
    fs::write(&yaml_path, yaml_content).unwrap();

    // 1. Direct target == `<source>.bak` must fail before creating backup or target.
    let err =
        migrate_history_yaml_to_toml(&yaml_path, &bak_path).expect_err("target coinciding with backup path must fail");
    assert!(err.to_string().contains("coincides with backup path"));
    assert!(!bak_path.exists(), "must not create target/backup file");
    assert_eq!(fs::read_to_string(&yaml_path).unwrap(), yaml_content);

    // Reject case variants and parent aliases before creating either file.
    let case_variant = real_dir.join("in.yaml.BAK");
    assert!(migrate_history_yaml_to_toml(&yaml_path, &case_variant).is_err());
    assert!(!case_variant.exists());
    let dotted_target = real_dir.join("../real/in.yaml.bak");
    assert!(migrate_history_yaml_to_toml(&yaml_path, &dotted_target).is_err());
    assert!(!bak_path.exists());

    // 3. Symlinked parent directory alias (Unix) must also be rejected before creating backup or target.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let alias_dir = dir.path().join("alias");
        symlink(&real_dir, &alias_dir).unwrap();
        let aliased_target = alias_dir.join("in.yaml.bak");

        assert!(migrate_history_yaml_to_toml(&yaml_path, &aliased_target).is_err());
        assert!(!bak_path.exists());
        assert!(!aliased_target.exists());
        assert_eq!(fs::read_to_string(&yaml_path).unwrap(), yaml_content);
    }
}

#[cfg(unix)]
#[test]
fn in_place_upgrade_never_replaces_the_backup_through_a_symlink() {
    let dir = tempdir().unwrap();
    let history = dir.path().join(HISTORY_FILE);
    let backup = backup_path_for(&history);
    let original = b"version = 0\nentries = []\n";
    fs::write(&backup, original).unwrap();
    std::os::unix::fs::symlink(&backup, &history).unwrap();
    assert!(commit_in_place_upgrade(&history, original, b"version = 1\nentries = []\n").is_err());
    assert!(history.is_symlink());
    assert_eq!(fs::read(backup).unwrap(), original);
}
