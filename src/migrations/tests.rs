use super::*;
use std::fs;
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
    let bak = yml.with_extension("yaml.bak");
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
        assert!(!bad_yml.with_extension("yaml.bak").exists(), "[{label}] must not create backup");
        assert_eq!(fs::read_to_string(&bad_yml).unwrap(), bad_yaml, "[{label}]");
    }
}
