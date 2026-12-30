use super::persistence::HistoryFile;
use super::*;
use crate::migrations::CURRENT_HISTORY_VERSION;
use std::fs;
use tempfile::tempdir;

fn make_entry(job_url: &str, name: &str, branch: &str) -> HistoryEntry {
    let mut params = HashMap::new();
    params.insert(
        "BRANCH".to_string(),
        ParamInfo {
            value: branch.to_string(),
            r#type: ParamType::String,
        },
    );
    HistoryEntry {
        job_url: job_url.to_string(),
        name: name.to_string(),
        display_name: Some(name.to_string()),
        params: Some(params),
        created_at: Some(0),
        completed_at: Some(0),
    }
}

#[test]
fn interleaved_different_jobs_preserve_each_other_and_other_run_ids() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(HISTORY_FILE);

    let mut h1 = History {
        entries: vec![],
        file_path: path.clone(),
        version: None,
    };
    let mut h2 = History {
        entries: vec![],
        file_path: path.clone(),
        version: None,
    };

    let mut alpha = make_entry("http://example.com/job/alpha", "alpha", "main");
    let receipt_a = h1.record_build_start(&mut alpha).unwrap();
    assert_eq!(receipt_a.run_id.len(), 32);

    // Second instance triggers beta and finishes before alpha completes.
    let mut beta = make_entry("http://example.com/job/beta", "beta", "release");
    let receipt_b = h2.record_build_start(&mut beta).unwrap();
    assert_ne!(receipt_a.run_id, receipt_b.run_id);
    assert!(h2.record_build_completed(&receipt_b, 2000).unwrap());

    // First instance completes alpha; beta and beta's run_id must survive untouched.
    assert!(h1.record_build_completed(&receipt_a, 3000).unwrap());

    let disk: HistoryFile = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(disk.version, Some(CURRENT_HISTORY_VERSION));
    assert_eq!(disk.entries.len(), 2);

    let disk_a = disk.entries.iter().find(|e| e.entry.name == "alpha").unwrap();
    let disk_b = disk.entries.iter().find(|e| e.entry.name == "beta").unwrap();
    assert_eq!(disk_a.entry.completed_at, Some(3000));
    assert_eq!(disk_a.run_id.as_deref(), Some(receipt_a.run_id.as_str()));
    assert_eq!(disk_b.entry.completed_at, Some(2000));
    assert_eq!(disk_b.run_id.as_deref(), Some(receipt_b.run_id.as_str()));

    // Public update_field on beta must preserve alpha's run_id and beta's run_id too.
    h2.update_field(&beta, |e| e.display_name = Some("Beta Renamed".to_string()))
        .unwrap();
    let disk_after: HistoryFile = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        disk_after
            .entries
            .iter()
            .find(|e| e.entry.name == "alpha")
            .unwrap()
            .run_id
            .as_deref(),
        Some(receipt_a.run_id.as_str())
    );
    assert_eq!(
        disk_after
            .entries
            .iter()
            .find(|e| e.entry.name == "beta")
            .unwrap()
            .run_id
            .as_deref(),
        Some(receipt_b.run_id.as_str())
    );
}

#[test]
fn same_job_same_second_identical_params_uses_run_id_to_prevent_stale_completed_at() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(HISTORY_FILE);

    let mut h1 = History {
        entries: vec![],
        file_path: path.clone(),
        version: None,
    };
    let mut h2 = History {
        entries: vec![],
        file_path: path.clone(),
        version: None,
    };

    let mut run1 = make_entry("http://example.com/job/same", "same", "main");
    let receipt1 = h1.record_build_start(&mut run1).unwrap();

    let mut run2 = make_entry("http://example.com/job/same", "same", "main");
    let receipt2 = h2.record_build_start(&mut run2).unwrap();
    assert_ne!(receipt1.run_id, receipt2.run_id);

    // Force the on-disk timestamps to coincide even when the wall clock ticks between starts.
    let mut disk: HistoryFile = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    disk.entries[0].entry.created_at = run1.created_at;
    assert_eq!(disk.entries[0].entry.params, run1.params);
    let before = toml::to_string(&disk).unwrap();
    fs::write(&path, &before).unwrap();

    // Run 1 finishes first: must skip updating completed_at because run2's run_id owns disk entry.
    assert!(!h1.record_build_completed(&receipt1, 5000).unwrap());
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    let disk_mid: HistoryFile = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(disk_mid.entries[0].entry.completed_at, Some(0));
    assert_eq!(disk_mid.entries[0].run_id.as_deref(), Some(receipt2.run_id.as_str()));

    // Run 2 finishes: receipt2 matches and writes completed_at.
    assert!(h2.record_build_completed(&receipt2, 6000).unwrap());
    let disk_final: HistoryFile = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(disk_final.entries[0].entry.completed_at, Some(6000));
    assert_eq!(disk_final.entries[0].run_id.as_deref(), Some(receipt2.run_id.as_str()));
}

#[test]
fn runtime_disk_deletion_corruption_future_legacy_or_mixed_format_refuses_overwrite() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(HISTORY_FILE);

    let mut h = History {
        entries: vec![],
        file_path: path.clone(),
        version: None,
    };
    let mut initial = make_entry("http://example.com/job/alpha", "alpha", "main");
    let receipt = h.record_build_start(&mut initial).unwrap();
    assert_eq!(h.version, Some(CURRENT_HISTORY_VERSION));

    // 1. Deleted on disk mid-run -> must NOT recreate from stale in-memory snapshot.
    fs::remove_file(&path).unwrap();
    let mut beta = make_entry("http://example.com/job/beta", "beta", "dev");
    assert!(h.upsert_history(&mut beta).is_err());
    assert!(h.record_build_completed(&receipt, 1234).is_err());
    assert!(
        !path.exists(),
        "deleted history.toml must not be recreated from stale snapshot"
    );

    // 2. Corrupt, future version, legacy v0, mixed v1+user_params, wrong run_id type ->
    //    all refused without overwriting disk bytes or mutating in-memory entries.
    for (label, bad_content) in [
        ("corrupt_toml", "version = 1\n[[entries]]\nname = \"secret_val\"\nbroken = ["),
        ("future_version", "version = 99\nentries = []\n"),
        (
            "legacy_v0",
            "version = 0\n\n[[entries]]\njob_url = \"http://example.com/job/a\"\nname = \"a\"\n[entries.params]\nBRANCH = \"main\"\n",
        ),
        (
            "mixed_v1_user_params",
            "version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/a\"\nname = \"a\"\n[entries.user_params]\nBRANCH = \"main\"\n",
        ),
        (
            "invalid_run_id_type",
            "version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/a\"\nname = \"a\"\nrun_id = 12345\n",
        ),
    ] {
        fs::write(&path, bad_content).unwrap();
        let prev_len = h.entries.len();
        let err = h
            .upsert_history(&mut beta)
            .expect_err(&format!("[{label}] upsert should fail"))
            .to_string();
        assert!(!err.contains("secret_val"), "[{label}] leaked raw value: {err}");
        assert!(
            h.record_build_completed(&receipt, 9999).is_err(),
            "[{label}] completed_at should fail"
        );
        assert_eq!(h.entries.len(), prev_len, "[{label}] must not mutate memory");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            bad_content,
            "[{label}] must not overwrite disk file"
        );
    }
}

#[test]
fn valid_history_startup_read_stays_lock_free() {
    let dir = tempdir().unwrap();
    let history_path = dir.path().join(HISTORY_FILE);
    let yaml_path = dir.path().join(".jenkins_history.yaml");
    let old_toml_path = dir.path().join(".jenkins_history.toml");
    let lock_path = crate::persistence::lock::derive_lock_path(&history_path).unwrap();

    fs::write(
        &history_path,
        "version = 1\n\n[[entries]]\njob_url = \"http://example.com/job/a\"\nname = \"a\"\nrun_id = \"0123456789abcdef0123456789abcdef\"\n",
    )
    .unwrap();

    assert!(is_history_ready_without_lock(&history_path, &yaml_path, &old_toml_path).unwrap());
    let mut loaded = History {
        entries: vec![],
        file_path: history_path,
        version: None,
    };
    loaded.load_history().unwrap();
    assert_eq!(loaded.entries.len(), 1);
    assert!(
        !lock_path.exists(),
        "valid read-only load must not create sidecar lock file"
    );
}
