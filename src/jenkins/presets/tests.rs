use super::*;
use crate::persistence::lock::{derive_lock_path, FileLock};
use std::fs;
use tempfile::tempdir;

const SERVICE_URL: &str = "http://example.com";
const JOB_URL: &str = "http://example.com/job/frontend";

fn id(job_url: &str, name: &str) -> JobPresetIdentity {
    JobPresetIdentity {
        service_url: SERVICE_URL.to_string(),
        job_url: job_url.to_string(),
        job_name: name.to_string(),
        display_name: Some(name.to_string()),
    }
}

fn params(env: &str, secret: Option<&str>) -> HashMap<String, ParamInfo> {
    let mut map = HashMap::from([(
        "ENV".to_string(),
        ParamInfo {
            value: env.to_string(),
            r#type: ParamType::Choice,
        },
    )]);
    if let Some(tok) = secret {
        map.insert(
            "TOKEN".to_string(),
            ParamInfo {
                value: tok.to_string(),
                r#type: ParamType::Password,
            },
        );
    }
    map
}

#[test]
fn snapshot_normalizes_param_types_and_order_while_detecting_password_description_and_created_at_changes() {
    let job = id(JOB_URL, "frontend");
    let v1_preset = ParameterPreset {
        name: " release ".to_string(),
        description: Some("prod deploy".to_string()),
        params: HashMap::from([
            (
                "ENV".to_string(),
                ParamInfo {
                    value: "prod".to_string(),
                    r#type: ParamType::Choice,
                },
            ),
            (
                "TOKEN".to_string(),
                ParamInfo {
                    value: "s1".to_string(),
                    r#type: ParamType::Password,
                },
            ),
        ]),
        created_at: Some(100),
        updated_at: Some(100),
        last_used_at: None,
    };
    let snap = PresetSnapshot::from_preset(&job, &v1_preset);
    // Must keep raw name without trimming so hand-edited names never alias.
    assert_eq!(snap.name, " release ");

    // Different non-password ParamType (v1 Choice -> v2 String), updated_at, and last_used_at are equivalent.
    let v2_preset = ParameterPreset {
        name: " release ".to_string(),
        description: Some("prod deploy".to_string()),
        params: HashMap::from([
            (
                "TOKEN".to_string(),
                ParamInfo {
                    value: "s1".to_string(),
                    r#type: ParamType::Password,
                },
            ),
            (
                "ENV".to_string(),
                ParamInfo {
                    value: "prod".to_string(),
                    r#type: ParamType::String,
                },
            ),
        ]),
        created_at: Some(100),
        updated_at: Some(999),
        last_used_at: Some(2000),
    };
    assert_eq!(snap, PresetSnapshot::from_preset(&job, &v2_preset));

    // Changing Password flag, description, or created_at (delete + recreate) must differ.
    let mut pwd_changed = v2_preset.clone();
    pwd_changed.params.get_mut("TOKEN").unwrap().r#type = ParamType::String;
    assert_ne!(snap, PresetSnapshot::from_preset(&job, &pwd_changed));

    let mut desc_changed = v2_preset.clone();
    desc_changed.description = Some("changed".to_string());
    assert_ne!(snap, PresetSnapshot::from_preset(&job, &desc_changed));

    let mut recreated = v2_preset;
    recreated.created_at = Some(101);
    assert_ne!(snap, PresetSnapshot::from_preset(&job, &recreated));
}

#[test]
fn concurrent_stores_merge_distinct_presets_and_guard_conflicts_and_rechecks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(PRESETS_FILE);
    let job = id(JOB_URL, "frontend");
    let other_job = id("http://example.com/job/backend", "backend");

    // Direct empty struct literal with `version: Some(2)` supports initial public `upsert_preset`.
    let mut s1 = PresetStore {
        jobs: vec![],
        file_path: path.clone(),
        version: Some(2),
    };
    s1.upsert_preset(&job, "release", params("prod", Some("pw1"))).unwrap();

    let mut s2 = PresetStore {
        jobs: vec![],
        file_path: path.clone(),
        version: None,
    };
    s2.load_presets().unwrap();

    let base_release = s1.find_preset(&job, "release").unwrap();
    let base_snap = PresetSnapshot::from_preset(&job, &base_release);

    // 1. s2 creates a preset on another job AND marks `release` used; s1's guarded update still succeeds
    //    (usage timestamp is ignored for conflict detection and preserved on disk!).
    assert!(matches!(
        s2.create_preset_if_absent(&other_job, "staging", params("sit", None))
            .unwrap(),
        PresetCreateOutcome::Created(_)
    ));
    assert!(s2.mark_preset_used_if_unchanged(&job, &base_snap).unwrap());
    let used_ts = s2.find_preset(&job, "release").unwrap().last_used_at.unwrap();

    let updated = match s1
        .update_preset_if_unchanged(&job, &base_snap, params("uat", Some("pw1")))
        .unwrap()
    {
        PresetUpdateOutcome::Updated(p) => p,
        other => panic!("expected Updated, got {other:?}"),
    };
    assert_eq!(updated.params["ENV"].value, "uat");
    assert_eq!(updated.last_used_at, Some(used_ts), "must preserve latest last_used_at");
    assert!(s1.find_preset(&other_job, "staging").is_some());

    // 2. s2 still holds stale `base_snap`: guarded update/delete/rename/mark all detect ConflictModified!
    assert!(matches!(
        s2.update_preset_if_unchanged(&job, &base_snap, params("dev", None))
            .unwrap(),
        PresetUpdateOutcome::ConflictModified { .. }
    ));
    assert!(matches!(
        s2.delete_preset_if_unchanged(&job, &base_snap).unwrap(),
        PresetDeleteOutcome::ConflictModified { .. }
    ));
    assert!(matches!(
        s2.rename_preset_if_unchanged(&job, &base_snap, "renamed").unwrap(),
        PresetRenameOutcome::ConflictModified { .. }
    ));
    assert!(
        !s2.mark_preset_used_if_unchanged(&job, &base_snap).unwrap(),
        "mark_preset_used_if_unchanged must skip when content changed"
    );

    // 3. `create_preset_if_absent` rejects concurrent duplicate name without overwriting.
    assert!(matches!(
        s2.create_preset_if_absent(&job, "release", params("overwrite-attempt", None))
            .unwrap(),
        PresetCreateOutcome::AlreadyExists(_)
    ));
    assert_eq!(s2.find_preset(&job, "release").unwrap().params["ENV"].value, "uat");

    // 4. Delete preset via s1 -> s2 guarded update sees ConflictMissing and does NOT recreate it.
    let latest_snap = PresetSnapshot::from_preset(&job, &updated);
    assert!(matches!(
        s1.delete_preset_if_unchanged(&job, &latest_snap).unwrap(),
        PresetDeleteOutcome::Deleted
    ));
    assert!(matches!(
        s2.update_preset_if_unchanged(&job, &latest_snap, params("ghost", None))
            .unwrap(),
        PresetUpdateOutcome::ConflictMissing
    ));
    assert!(s1.find_preset(&job, "release").is_none());
}

#[test]
fn v1_presets_upgrade_without_false_conflict_and_read_only_load_stays_lock_free() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(PRESETS_FILE);
    let lock_path = derive_lock_path(&path).unwrap();
    let job = id(JOB_URL, "frontend");

    fs::write(
        &path,
        r#"version = 1

[[jobs]]
service_url = "http://example.com"
job_url = "http://example.com/job/frontend"
job_name = "frontend"

[[jobs.presets]]
name = "legacy"
created_at = 100

[jobs.presets.params.ENV]
value = "sit"
type = "choice"

[[jobs.presets]]
name = "other"
created_at = 100

[jobs.presets.params.ENV]
value = "dev"
type = "string"
"#,
    )
    .unwrap();

    // Normal read must NOT create `.presets.toml.lock`.
    let mut s1 = PresetStore {
        jobs: vec![],
        file_path: path.clone(),
        version: None,
    };
    s1.load_presets().unwrap();
    assert!(!lock_path.exists(), "normal load_presets must remain lock-free");

    let legacy_snap = PresetSnapshot::from_preset(&job, &s1.find_preset(&job, "legacy").unwrap());

    // s2 writes `other`, normalizing the file from v1 (Choice) to v2 (String).
    let mut s2 = PresetStore {
        jobs: vec![],
        file_path: path.clone(),
        version: None,
    };
    s2.load_presets().unwrap();
    s2.mark_preset_used(&job, "other").unwrap();
    assert!(fs::read_to_string(&path).unwrap().starts_with("version = 2\n"));

    // s1's guarded update on `legacy` must NOT false-conflict on v1->v2 Choice->String normalization.
    assert!(matches!(
        s1.update_preset_if_unchanged(&job, &legacy_snap, params("prod", None))
            .unwrap(),
        PresetUpdateOutcome::Updated(_)
    ));
}

#[test]
fn missing_corrupt_future_or_locked_presets_refuse_overwrite_and_preserve_memory() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(PRESETS_FILE);
    let job = id(JOB_URL, "frontend");

    let mut store = PresetStore {
        jobs: vec![],
        file_path: path.clone(),
        version: Some(2),
    };
    store.upsert_preset(&job, "release", params("prod", None)).unwrap();
    let snap = PresetSnapshot::from_preset(&job, &store.find_preset(&job, "release").unwrap());

    // 1. Deleted mid-run -> all mutations (including guarded create) refuse to recreate from stale snapshot.
    fs::remove_file(&path).unwrap();
    assert!(store.upsert_preset(&job, "other", params("dev", None)).is_err());
    assert!(store
        .create_preset_if_absent(&job, "other", params("dev", None))
        .is_err());
    assert!(store
        .update_preset_if_unchanged(&job, &snap, params("uat", None))
        .is_err());
    assert!(store.mark_preset_used_if_unchanged(&job, &snap).is_err());
    assert!(!path.exists(), "deleted presets.toml must not be recreated");

    // 2. Corrupt or future version -> refused without overwriting (including explicit `save_presets`), no secret leak.
    let secret = "PRESET_SECRET_CANARY_999";
    for (label, bad) in [
        (
            "corrupt",
            format!("version = 2\n[[jobs]]\njob_name = \"{secret}\"\nbad = ["),
        ),
        ("future", "version = 99\njobs = []\n".to_string()),
    ] {
        fs::write(&path, &bad).unwrap();
        let err = store
            .upsert_preset(&job, "other", params("dev", None))
            .expect_err(&format!("[{label}] upsert should fail"))
            .to_string();
        assert!(!err.contains(secret), "[{label}] leaked secret: {err}");
        assert!(
            store.save_presets().is_err(),
            "[{label}] save_presets must reject corrupt/future file"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), bad, "[{label}]");
    }

    // 3. Contended `.presets.toml.lock` times out cleanly without lockless fallback.
    fs::write(&path, "").unwrap();
    store.load_presets().unwrap();
    let _held = FileLock::acquire(&path).unwrap();
    let err = store
        .create_preset_if_absent(&job, "blocked", params("dev", None))
        .expect_err("held lock must fail with timeout")
        .to_string();
    assert!(err.contains("Timed out waiting for lock"), "{err}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "");
}
