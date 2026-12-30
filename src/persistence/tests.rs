use super::*;
use tempfile::tempdir;

fn list_temp_files(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".jenkins-cli-tmp-"))
        .collect()
}

#[test]
fn atomic_write_creates_replaces_and_leaves_no_temp_files() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("state.toml");

    atomic_write_file(&target, b"v1\n").unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "v1\n");
    assert!(list_temp_files(dir.path()).is_empty());

    atomic_write_file(&target, b"v2\n").unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "v2\n");
    assert!(list_temp_files(dir.path()).is_empty());
}

#[test]
fn create_file_if_absent_does_not_overwrite_existing_file_or_leave_temps() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("config.toml");

    assert_eq!(
        create_file_if_absent(&target, b"initial\n").unwrap(),
        CreateOutcome::Created
    );
    assert_eq!(
        create_file_if_absent(&target, b"overwrite\n").unwrap(),
        CreateOutcome::AlreadyExists
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "initial\n");
    assert!(list_temp_files(dir.path()).is_empty());
}

#[test]
fn create_reports_directory_sync_failure_only_for_its_own_commit() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("history.toml");
    let created =
        create_file_if_absent_with_sync(&target, b"original", |_| Err(ErrorKind::Unsupported.into())).unwrap();
    assert_eq!(created.outcome, CreateOutcome::Created);
    assert_eq!(created.parent_sync_error.unwrap().kind(), ErrorKind::Unsupported);

    let retry = create_file_if_absent_with_sync(&target, b"replacement", |_| panic!("nothing was created")).unwrap();
    assert_eq!(retry.outcome, CreateOutcome::AlreadyExists);
    assert!(retry.parent_sync_error.is_none());
    assert_eq!(fs::read(&target).unwrap(), b"original");
    assert!(list_temp_files(dir.path()).is_empty());
}

#[test]
fn post_replace_parent_sync_failure_does_not_fail_or_roll_back_committed_write() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("state.toml");
    fs::write(&target, "before\n").unwrap();

    let outcome = atomic_write_file_with_sync(&target, b"after\n", |_parent| {
        Err(io::Error::new(ErrorKind::Unsupported, "simulated fsync dir failure"))
    })
    .unwrap();

    assert!(outcome.parent_sync_error.is_some());
    assert_eq!(fs::read_to_string(&target).unwrap(), "after\n");
    assert!(list_temp_files(dir.path()).is_empty());
}

#[test]
fn rejects_directory_and_readonly_target_preserving_original_contents() {
    let dir = tempdir().unwrap();
    let subdir = dir.path().join("as-dir");
    fs::create_dir(&subdir).unwrap();
    assert!(atomic_write_file(&subdir, b"data").is_err());
    assert!(subdir.is_dir());

    let readonly = dir.path().join("readonly.toml");
    fs::write(&readonly, "keep-me\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o400)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(&readonly).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&readonly, perms).unwrap();
    }

    assert!(atomic_write_file(&readonly, b"overwrite\n").is_err());
    assert_eq!(fs::read_to_string(&readonly).unwrap(), "keep-me\n");
    assert!(list_temp_files(dir.path()).is_empty());

    // Restore write permission so TempDir cleanup succeeds on Windows as well.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(&readonly).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&readonly, perms).unwrap();
    }
}

#[test]
fn format_toml_parse_error_omits_raw_secret_lines_and_preserves_original_line_numbers() {
    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    struct Sample {
        timeout: u64,
    }

    // Syntax error with secrets nearby must not echo secrets.
    let syntax_content = "\n\ntoken = \"super-secret-token-value\"\nbad = [\n";
    let syntax_err = toml::from_str::<toml::Value>(syntax_content).unwrap_err();
    let formatted_syntax = format_toml_parse_error(Path::new("/tmp/.jenkins.toml"), syntax_content, &syntax_err);
    assert!(formatted_syntax.contains("/tmp/.jenkins.toml"));
    assert!(
        formatted_syntax.contains("(line 4)"),
        "expected original line 4, got: {formatted_syntax}"
    );
    assert!(!formatted_syntax.contains("super-secret-token-value"));

    // Type error must not leak offending string value even though `err.message()` includes it,
    // and line number must reflect leading blank lines (not trimmed content).
    let type_content = "\n\n\ntimeout = \"NOT_A_REAL_VALUE\"\n";
    let type_err = toml::from_str::<Sample>(type_content).unwrap_err();
    let formatted_type = format_toml_parse_error(Path::new("/tmp/.jenkins.toml"), type_content, &type_err);
    assert!(
        formatted_type.contains("invalid field type or value"),
        "{formatted_type}"
    );
    assert!(
        formatted_type.contains("(line 4)"),
        "expected original line 4, got: {formatted_type}"
    );
    assert!(
        !formatted_type.contains("NOT_A_REAL_VALUE"),
        "error leaked raw value: {formatted_type}"
    );
}

#[cfg(unix)]
#[test]
fn unix_permissions_0700_dir_0600_new_file_and_preserve_existing_mode() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let private_dir = dir.path().join("private-data");
    ensure_private_dir(&private_dir).unwrap();
    assert_eq!(fs::metadata(&private_dir).unwrap().permissions().mode() & 0o777, 0o700);

    // Non-directory path must fail cleanly.
    let blocker = dir.path().join("not-a-dir");
    fs::write(&blocker, "file").unwrap();
    assert!(ensure_private_dir(&blocker).is_err());

    // Newly created sensitive file gets 0600.
    let secret = private_dir.join("secret.toml");
    atomic_write_file(&secret, b"a = 1\n").unwrap();
    assert_eq!(fs::metadata(&secret).unwrap().permissions().mode() & 0o777, 0o600);

    // Existing file with tighter/custom mode (0640) is preserved even under umask 077.
    let custom = private_dir.join("custom.toml");
    fs::write(&custom, "x = 1\n").unwrap();
    fs::set_permissions(&custom, fs::Permissions::from_mode(0o640)).unwrap();
    atomic_write_file(&custom, b"x = 2\n").unwrap();
    let mode = fs::metadata(&custom).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode & 0o007, 0, "other permissions must never be widened: {mode:o}");
    assert_eq!(mode, 0o640);
}

#[cfg(unix)]
#[test]
fn unix_symlink_updates_real_target_and_rejects_dangling_loop_and_fifo() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let real_dir = dir.path().join("real");
    let link_dir = dir.path().join("links");
    fs::create_dir(&real_dir).unwrap();
    fs::create_dir(&link_dir).unwrap();

    // Valid symlink: update real target and keep link itself as a symlink.
    let real_file = real_dir.join("config.toml");
    fs::write(&real_file, "old = true\n").unwrap();
    let link_file = link_dir.join("config.toml");
    symlink(&real_file, &link_file).unwrap();

    atomic_write_file(&link_file, b"new = true\n").unwrap();
    assert!(fs::symlink_metadata(&link_file).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(&real_file).unwrap(), "new = true\n");
    assert!(list_temp_files(&real_dir).is_empty());
    assert!(list_temp_files(&link_dir).is_empty());

    // Dangling symlink must be rejected without creating target or replacing link.
    let dangling_target = real_dir.join("does-not-exist.toml");
    let dangling_link = link_dir.join("dangling.toml");
    symlink(&dangling_target, &dangling_link).unwrap();
    assert!(atomic_write_file(&dangling_link, b"nope\n").is_err());
    assert!(fs::symlink_metadata(&dangling_link).unwrap().file_type().is_symlink());
    assert!(!dangling_target.exists());
    assert_eq!(
        create_file_if_absent(&dangling_link, b"nope\n").unwrap(),
        CreateOutcome::AlreadyExists
    );

    // Symlink loop must be rejected without replacing links.
    let loop_a = link_dir.join("loop-a.toml");
    let loop_b = link_dir.join("loop-b.toml");
    symlink(&loop_b, &loop_a).unwrap();
    symlink(&loop_a, &loop_b).unwrap();
    assert!(atomic_write_file(&loop_a, b"nope\n").is_err());
    assert!(fs::symlink_metadata(&loop_a).unwrap().file_type().is_symlink());

    // FIFO (non-regular file) must be rejected on both write AND read without hanging.
    let fifo_path = dir.path().join("pipe.toml");
    let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo should succeed");
    assert!(atomic_write_file(&fifo_path, b"nope\n").is_err());
    assert!(read_regular_file_to_string(&fifo_path).is_err());
    assert!(!fs::symlink_metadata(&fifo_path).unwrap().is_file());

    // Valid symlink reads cleanly, while dangling symlink and directory fail on read.
    assert_eq!(read_regular_file_to_string(&link_file).unwrap(), "new = true\n");
    assert!(read_regular_file_to_string(&dangling_link).is_err());
    assert!(read_regular_file_to_string(&real_dir).is_err());

    // `path_exists` distinguishes NotFound from non-directory parent errors (ENOTDIR).
    assert!(!path_exists(&real_dir.join("missing.toml")).unwrap());
    assert!(path_exists(&real_file.join("child.toml")).is_err());
}
