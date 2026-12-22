//! What a save writes, starting from the state the TUI has: a loaded file with
//! the schema's defaults filled in.

use std::fs;
use std::path::PathBuf;

use crate::config::{load_config, save_config, ConfigEntry, LoadedConfig};

fn open(text: &str) -> (tempfile::TempDir, PathBuf, LoadedConfig) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    fs::write(&path, text).unwrap();
    let mut config = load_config(&path).unwrap();
    config.inject_schema_defaults();
    (dir, path, config)
}

fn entry<'a>(config: &'a mut LoadedConfig, key: &str) -> &'a mut ConfigEntry {
    let found = config.entries.iter_mut().find(|e| e.key == key);
    found.unwrap_or_else(|| panic!("no '{key}'"))
}

const NULLS: &str = r#"{"Rpc": {"Tls": null, "Port": 5}, "Storage": null, "MetricsPort": 1}"#;

#[test]
fn a_null_nobody_touched_stays_null() {
    let (_dir, path, mut config) = open(NULLS);
    save_config(&mut config).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), NULLS);

    // Another parameter is edited, then another member of the same one.
    entry(&mut config, "MetricsPort").apply_edit("2").unwrap();
    save_config(&mut config).unwrap();
    let expected = NULLS.replace("\"MetricsPort\": 1", "\"MetricsPort\": 2");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    entry(&mut config, "Rpc")
        .apply_edit_at(&["Port".to_string()], "6")
        .unwrap();
    save_config(&mut config).unwrap();
    // The first save's edit is still there.
    let expected = expected.replace("\"Port\": 5", "\"Port\": 6");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
}

#[test]
fn a_member_set_inside_a_null_is_written() {
    let (_dir, path, mut config) = open(NULLS);
    let tls = ["Tls".to_string(), "CertPath".to_string()];
    entry(&mut config, "Rpc")
        .apply_edit_at(&tls, "c.pem")
        .unwrap();
    let profile = ["profile".to_string()];
    entry(&mut config, "Storage")
        .apply_edit_at(&profile, "low-memory")
        .unwrap();
    save_config(&mut config).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap(),
        serde_json::json!({ "Rpc": { "Tls": { "CertPath": "c.pem" }, "Port": 5 },
                            "Storage": { "profile": "low-memory" }, "MetricsPort": 1 })
    );
}

#[test]
fn a_removed_member_leaves_the_file_and_a_default_never_enters_it() {
    let text = r#"{"TraceOptions": {"a": 1, "b": 2}, "Rpc": {"Port": 5, "Mine": 1}}"#;
    let (_dir, path, mut config) = open(text);
    entry(&mut config, "TraceOptions")
        .apply_edit(r#"{"a": 1}"#)
        .unwrap();
    let rpc = &mut entry(&mut config, "Rpc").value;
    assert!(rpc.as_object().unwrap().len() > 2, "has the defaults");
    entry(&mut config, "Rpc")
        .apply_edit_at(&["Port".to_string()], "6")
        .unwrap();
    save_config(&mut config).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        r#"{"TraceOptions": {"a": 1}, "Rpc": {"Port": 6, "Mine": 1}}"#
    );
}

#[test]
fn a_null_number_is_edited_as_a_number() {
    let (_dir, path, mut config) = open(r#"{"MetricsPort": null, "Rpc": {"Port": null}}"#);
    entry(&mut config, "MetricsPort").apply_edit("5").unwrap();
    entry(&mut config, "Rpc")
        .apply_edit_at(&["Port".to_string()], "6")
        .unwrap();
    save_config(&mut config).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        r#"{"MetricsPort": 5, "Rpc": {"Port": 6}}"#
    );
}
