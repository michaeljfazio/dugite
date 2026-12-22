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

/// A backup through a link would write the config over the link's target.
#[cfg(unix)]
#[test]
fn a_link_at_the_backups_name_is_replaced_and_not_followed() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, path, mut config) = open(NULLS);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let other = dir.path().join("other");
    fs::write(&other, "not the editor's").unwrap();
    let bak = dir.path().join("config.json.bak");
    std::os::unix::fs::symlink(&other, &bak).unwrap();
    entry(&mut config, "MetricsPort").apply_edit("2").unwrap();
    save_config(&mut config).unwrap();
    assert_eq!(fs::read_to_string(&other).unwrap(), "not the editor's");
    let meta = fs::symlink_metadata(&bak).unwrap();
    assert!(meta.is_file(), "the link is gone");
    assert_eq!(meta.permissions().mode() & 0o777, 0o640);
    assert_eq!(fs::read_to_string(&bak).unwrap(), NULLS);
}

/// Whoever controls the directory can turn the config into a link while it is
/// open in the editor.
#[cfg(unix)]
#[test]
fn a_link_made_since_the_load_is_not_followed() {
    let (dir, path, mut config) = open(NULLS);
    let other = dir.path().join("other");
    fs::write(&other, NULLS).unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&other, &path).unwrap();
    entry(&mut config, "MetricsPort").apply_edit("2").unwrap();
    save_config(&mut config).unwrap();
    assert_eq!(fs::read_to_string(&other).unwrap(), NULLS);
    assert!(fs::symlink_metadata(&path).unwrap().is_file());
}

#[test]
fn a_file_changed_since_the_load_is_not_overwritten() {
    let (dir, path, mut config) = open(NULLS);
    let bak = dir.path().join("config.json.bak");
    entry(&mut config, "MetricsPort").apply_edit("2").unwrap();
    // The editor's own save is no such change.
    save_config(&mut config).unwrap();
    entry(&mut config, "MetricsPort").apply_edit("3").unwrap();
    save_config(&mut config).unwrap();
    let backup = fs::read_to_string(&bak).unwrap();

    let theirs = r#"{"MetricsPort": 9}"#;
    fs::write(&path, theirs).unwrap();
    entry(&mut config, "MetricsPort").apply_edit("4").unwrap();
    let e = format!("{:#}", save_config(&mut config).unwrap_err());
    assert!(e.contains("changed since the editor read it"), "{e}");
    assert_eq!(fs::read_to_string(&path).unwrap(), theirs);
    // A refused save does not cost the backup either.
    assert_eq!(fs::read_to_string(&bak).unwrap(), backup);
    assert!(config.is_modified());
}

/// The node exits on `"Tls": {"CertPath": "", "KeyPath": ""}`.
#[test]
fn of_an_object_the_file_lacks_only_what_was_set_is_written() {
    let text = r#"{"MetricsPort": 1}"#;
    let (_dir, path, mut config) = open(text);
    let enabled = ["Enabled".to_string()];
    entry(&mut config, "Rpc").toggle_bool_at(&enabled).unwrap();
    entry(&mut config, "LowLevelGenesisOptions")
        .apply_edit_at(&["BucketRate".to_string()], "7")
        .unwrap();
    save_config(&mut config).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&saved).unwrap(),
        serde_json::json!({ "MetricsPort": 1, "Rpc": { "Enabled": true },
                            "LowLevelGenesisOptions": { "BucketRate": 7 } })
    );

    // Back to the default, and the object is gone again.
    let (_dir, path, mut config) = open(text);
    entry(&mut config, "Rpc").toggle_bool_at(&enabled).unwrap();
    entry(&mut config, "Rpc").toggle_bool_at(&enabled).unwrap();
    save_config(&mut config).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn a_null_boolean_is_toggled_from_its_default() {
    let (_dir, path, mut config) =
        open(r#"{"PeerSharing": null, "TurnOnLogMetrics": null, "Rpc": {"Enabled": null}}"#);
    entry(&mut config, "PeerSharing").toggle_bool().unwrap();
    entry(&mut config, "TurnOnLogMetrics")
        .toggle_bool()
        .unwrap();
    entry(&mut config, "Rpc")
        .toggle_bool_at(&["Enabled".to_string()])
        .unwrap();
    assert!(entry(&mut config, "MetricsPort").toggle_bool().is_err());
    save_config(&mut config).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        r#"{"PeerSharing": true, "TurnOnLogMetrics": false, "Rpc": {"Enabled": true}}"#
    );
}
