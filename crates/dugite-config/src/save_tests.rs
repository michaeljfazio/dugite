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

fn set_hard_limit(config: &mut LoadedConfig, value: &str) {
    entry(config, "AcceptedConnectionsLimit")
        .apply_edit_at(&["hardLimit".to_string()], value)
        .unwrap();
}

/// cardano-node reads a flat file's limits only when all three are there, and
/// an envelope's with the others at their defaults.
#[test]
fn the_limits_are_written_as_cardano_node_reads_them() {
    for text in [
        r#"{"MetricsPort": 1}"#,
        r#"{"MetricsPort": 1, "AcceptedConnectionsLimit": {"hardLimit": 700}}"#,
    ] {
        let (_dir, path, mut config) = open(text);
        set_hard_limit(&mut config, "600");
        save_config(&mut config).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&saved).unwrap(),
            serde_json::json!({ "MetricsPort": 1, "AcceptedConnectionsLimit":
                                { "hardLimit": 600, "softLimit": 384, "delay": 5.0 } })
        );
    }

    let (_dir, path, mut config) = open(r#"{"Configuration": {"Network": {}}}"#);
    set_hard_limit(&mut config, "600");
    save_config(&mut config).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&saved).unwrap(),
        serde_json::json!({ "Configuration": { "Network":
                            { "AcceptedConnectionsLimit": { "HardLimit": 600 } } } })
    );
}

/// A file made again would be private to whoever runs the editor.
#[test]
fn a_file_deleted_since_the_load_is_not_made_again() {
    let (_dir, path, mut config) = open(NULLS);
    fs::remove_file(&path).unwrap();
    entry(&mut config, "MetricsPort").apply_edit("2").unwrap();
    let e = format!("{:#}", save_config(&mut config).unwrap_err());
    assert!(e.contains("it is gone since the editor read it"), "{e}");
    assert!(!path.exists());
    // Put back, it can be saved.
    fs::write(&path, NULLS).unwrap();
    save_config(&mut config).unwrap();
}

/// What the TUI has on its screen, 70 columns wide, line breaks taken out.
fn screen(app: &crate::app::App) -> String {
    screen_of(app, 70, 30)
}

/// The same on a terminal of the given size.
fn screen_of(app: &crate::app::App, width: u16, height: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
    let cells = terminal.backend().buffer().content();
    let rows = cells.chunks(width as usize).map(|row| {
        let row: String = row.iter().map(|c| c.symbol()).collect();
        row.trim().to_string()
    });
    rows.collect::<Vec<_>>().join(" ")
}

#[test]
fn the_tui_shows_why_a_save_was_refused() {
    let (_dir, path, config) = open(NULLS);
    let mut app = crate::app::App::new(config);
    fs::write(&path, "{}").unwrap();
    app.save();
    let screen = screen(&app);
    assert!(
        screen.contains("it has changed since the editor read it; open it again"),
        "{screen}"
    );
}

/// The reason ends the message, after a path that can be longer than the
/// terminal is wide.
#[test]
fn a_refused_save_shows_its_reason_after_a_long_path() {
    let dir = tempfile::tempdir().unwrap();
    let deep = (0..4).fold(dir.path().to_path_buf(), |path, i| {
        path.join(format!(
            "a-long-directory-name-number-{i}-of-the-configuration"
        ))
    });
    fs::create_dir_all(&deep).unwrap();
    let path = deep.join("config.json");
    fs::write(&path, NULLS).unwrap();
    let mut app = crate::app::App::new(load_config(&path).unwrap());
    fs::write(&path, "{}").unwrap();
    app.save();
    for (width, height) in [(80, 24), (40, 12)] {
        let shown = screen_of(&app, width, height);
        for part in ["Save failed", "it has changed since", "open it again"] {
            assert!(shown.contains(part), "{width}x{height} {part}: {shown}");
        }
        // The body keeps rows of its own: the tree's first section is drawn.
        assert!(shown.contains("v Network"), "{width}x{height}: {shown}");
    }
}

/// Ctrl+R on a node found by discovery signals its PID, not a PID file's.
#[test]
fn a_save_that_signals_a_discovered_node_warns_of_refused_limits() {
    let (_dir, _path, config) = open(r#"{"Configuration": {}}"#);
    let mut app = crate::app::App::new(config);
    set_hard_limit(&mut app.config, "99");
    // No process has this PID, so the signal goes nowhere.
    app.save_and_signal_pid(i32::MAX as u32);
    let message = app.feedback.unwrap();
    assert!(
        message.contains("soft limit (384) is above its"),
        "{message}"
    );
}

#[test]
fn the_tui_warns_of_limits_cardano_node_refuses() {
    let flat = r#"{"MetricsPort": 1, "AcceptedConnectionsLimit": {"hardLimit": 600}}"#;
    let app = |text| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, text).unwrap();
        (dir, crate::app::App::new(load_config(&path).unwrap()))
    };
    let (_dir, partial) = app(flat);
    let shown = screen(&partial);
    assert!(shown.contains("does not give softLimit, delay"), "{shown}");

    let (_dir, mut envelope) = app(r#"{"Configuration": {}}"#);
    assert!(!screen(&envelope).contains("cardano-node refuses"));
    set_hard_limit(&mut envelope.config, "99");
    envelope.save();
    let shown = screen(&envelope);
    assert!(shown.contains("soft limit (384) is above its"), "{shown}");
    // A save that also signals the node says it too, and once.
    envelope.save_and_reload(std::path::Path::new("/nonexistent/node.pid"));
    let message = envelope.feedback.unwrap();
    assert!(message.contains("SIGHUP skipped"), "{message}");
    assert_eq!(
        message.matches("cardano-node refuses").count(),
        1,
        "{message}"
    );
}
