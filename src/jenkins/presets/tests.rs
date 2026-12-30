use super::*;
use crate::persistence::lock::FileLock;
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

    // 1. Deleted mid-run -> all mutations (including guarded usage updates) refuse to recreate from stale snapshot.
    fs::remove_file(&path).unwrap();
    assert!(store.upsert_preset(&job, "other", params("dev", None)).is_err());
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
        .upsert_preset(&job, "blocked", params("dev", None))
        .expect_err("held lock must fail with timeout")
        .to_string();
    assert!(err.contains("Timed out waiting for lock"), "{err}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "");
}
