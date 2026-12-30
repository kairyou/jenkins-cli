use super::*;
use std::io::Write;
use std::process::Command;
use tempfile::tempdir;

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn lock_derives_shared_sidecar_across_aliases_preserves_content_and_sets_0600() {
    let dir = tempdir().unwrap();
    let real_dir = dir.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let target = real_dir.join("history.toml");
    fs::write(&target, "version = 1\nentries = []\n").unwrap();

    let expected_lock = fs::canonicalize(&real_dir).unwrap().join(".history.toml.lock");
    assert_eq!(derive_lock_path(&target).unwrap(), expected_lock);
    assert_eq!(
        derive_lock_path(&real_dir.join(".").join("history.toml")).unwrap(),
        expected_lock
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let alias_dir = dir.path().join("alias_dir");
        symlink(&real_dir, &alias_dir).unwrap();
        assert_eq!(
            derive_lock_path(&alias_dir.join("history.toml")).unwrap(),
            expected_lock
        );

        let file_link = dir.path().join("linked-history.toml");
        symlink(&target, &file_link).unwrap();
        assert_eq!(derive_lock_path(&file_link).unwrap(), expected_lock);
    }

    // Acquire lock, verify 0600 mode, and confirm lock file is retained without truncation.
    {
        let mut guard = FileLock::acquire(&target).unwrap();
        assert!(expected_lock.exists());
        #[cfg(unix)]
        assert_eq!(file_mode(&expected_lock), 0o600);
        guard.file.write_all(b"keep-me").unwrap();
    }
    assert!(expected_lock.exists(), "lock file must stay on disk after drop");
    assert_eq!(fs::read(&expected_lock).unwrap(), b"keep-me");

    // Re-acquiring must NOT truncate existing lock file contents.
    // Read after dropping the lock guard so Windows mandatory locking does not reject a second handle.
    {
        let _guard = FileLock::acquire(&target).unwrap();
    }
    assert_eq!(fs::read(&expected_lock).unwrap(), b"keep-me");
}

#[test]
fn lock_times_out_when_held_and_succeeds_after_release() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("history.toml");
    fs::write(&target, "").unwrap();

    let guard = FileLock::acquire(&target).unwrap();

    // Contention from a separate open file descriptor (same or another process).
    let start = Instant::now();
    let err = FileLock::acquire_with_timeout(&target, Duration::from_millis(80))
        .expect_err("second lock acquisition must time out");
    assert!(err.to_string().contains("Timed out waiting for lock"), "{err}");
    assert!(start.elapsed() >= Duration::from_millis(60));

    drop(guard);

    // Immediately succeeds once released.
    let _guard2 = FileLock::acquire_with_timeout(&target, Duration::from_millis(80)).unwrap();
}

#[test]
fn lock_rejects_non_regular_symlink_and_fifo_lock_or_target_paths() {
    // 1. Directory at lock path
    let dir = tempdir().unwrap();
    let target = dir.path().join("history.toml");
    fs::write(&target, "").unwrap();
    let lock_path = derive_lock_path(&target).unwrap();
    fs::create_dir(&lock_path).unwrap();
    assert!(FileLock::acquire(&target).is_err());

    // 2. Directory at target path
    let dir2 = tempdir().unwrap();
    let dir_target = dir2.path().join("history.toml");
    fs::create_dir(&dir_target).unwrap();
    assert!(FileLock::acquire(&dir_target).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // 3. Symlink at lock path
        let dir3 = tempdir().unwrap();
        let target3 = dir3.path().join("history.toml");
        let decoy = dir3.path().join("decoy.txt");
        fs::write(&target3, "").unwrap();
        fs::write(&decoy, "decoy").unwrap();
        symlink(&decoy, derive_lock_path(&target3).unwrap()).unwrap();
        assert!(FileLock::acquire(&target3).is_err());
        assert_eq!(fs::read_to_string(&decoy).unwrap(), "decoy");

        // 4. FIFO at lock path (must fail fast without hanging)
        let dir4 = tempdir().unwrap();
        let target4 = dir4.path().join("history.toml");
        fs::write(&target4, "").unwrap();
        let fifo_lock = derive_lock_path(&target4).unwrap();
        let c_path = std::ffi::CString::new(fifo_lock.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(FileLock::acquire(&target4).is_err());

        // 5. Dangling symlink at target path
        let dir5 = tempdir().unwrap();
        let dangling = dir5.path().join("history.toml");
        symlink(dir5.path().join("missing.toml"), &dangling).unwrap();
        assert!(FileLock::acquire(&dangling).is_err());

        // 6. Hard-linked lock file is rejected on Unix (nlink > 1)
        let dir6 = tempdir().unwrap();
        let target6 = dir6.path().join("history.toml");
        fs::write(&target6, "").unwrap();
        let lock6 = derive_lock_path(&target6).unwrap();
        fs::write(&lock6, "").unwrap();
        fs::hard_link(&lock6, dir6.path().join("extra-link")).unwrap();
        assert!(FileLock::acquire(&target6).is_err());
    }
}

#[cfg(unix)]
#[test]
fn lock_rejects_symlink_retarget_or_lock_replacement_while_waiting() {
    use std::os::unix::fs::symlink;

    // Stop between opening the file and acquiring the lock, at a known point of contention.
    for retarget in [true, false] {
        let dir = tempdir().unwrap();
        let orig = dir.path().join("orig.toml");
        let other = dir.path().join("other.toml");
        let link = dir.path().join("history.toml");
        fs::write(&orig, "").unwrap();
        fs::write(&other, "").unwrap();
        symlink(&orig, &link).unwrap();

        let holder = FileLock::acquire(&orig).unwrap();
        let path = derive_lock_path(&link).unwrap();
        let waiter = open_lock_file(&path).unwrap();
        assert!(matches!(waiter.try_lock(), Err(TryLockError::WouldBlock)));
        if retarget {
            fs::remove_file(&link).unwrap();
            symlink(&other, &link).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
        let _new_holder = FileLock::acquire(&link).unwrap();
        drop(holder);

        let err = FileLock::lock_open_file(&link, &path, waiter, Duration::from_secs(1))
            .expect_err("the old handle must not authorize a write to the new target");
        let expected = if retarget {
            "changed while waiting"
        } else {
            "replaced, unlinked, or hard-linked"
        };
        assert!(err.to_string().contains(expected), "{err}");
    }
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn lock_released_after_child_abnormal_exit() {
    const CHILD_DIR: &str = "JENKINS_CLI_TEST_LOCK_HOLDER_DIR";
    if let Some(path) = std::env::var_os(CHILD_DIR) {
        let dir = PathBuf::from(path);
        let _guard = FileLock::acquire(&dir.join("history.toml")).unwrap();
        fs::write(dir.join("ready"), "locked").unwrap();
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    let dir = tempdir().unwrap();
    let target = dir.path().join("history.toml");
    let ready = dir.path().join("ready");
    fs::write(&target, "").unwrap();

    let exe = std::env::current_exe().unwrap();
    let child = Command::new(exe)
        .args([
            "--exact",
            "persistence::lock::tests::lock_released_after_child_abnormal_exit",
            "--nocapture",
        ])
        .env(CHILD_DIR, dir.path())
        .spawn()
        .expect("spawn lock holder subprocess");
    let mut child = KillOnDrop(child);

    // Wait for child to hold lock (bounded).
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "child did not acquire lock in time");
        std::thread::sleep(Duration::from_millis(10));
    }

    // While child is alive and holding lock, acquisition must fail with timeout.
    assert!(FileLock::acquire_with_timeout(&target, Duration::from_millis(60)).is_err());

    // Abruptly kill child (SIGKILL / TerminateProcess) and reap it.
    child.0.kill().unwrap();
    let _ = child.0.wait();

    // OS must release the file lock immediately; parent acquires cleanly.
    let _guard = FileLock::acquire_with_timeout(&target, Duration::from_millis(300)).unwrap();
}
