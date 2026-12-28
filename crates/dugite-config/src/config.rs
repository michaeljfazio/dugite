//! Config file I/O — load, save, and backup Cardano node configuration files.
//!
//! A file is either flat (every parameter a top-level key) or a
//! `cardano-config` envelope (see [`crate::layout`]). Both are presented as one
//! list of [`ConfigEntry`], under the flat names the schema uses.
//!
//! # Saving
//!
//! The original file is first copied to `<path>.bak` (one level of backup; the
//! previous `.bak` is silently overwritten). Only the values that changed are
//! then written into the file's own text (see [`crate::document`]): its key
//! order, its formatting and everything the editor does not know stay as they
//! were.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;
use tempfile::NamedTempFile;

use crate::document::Document;
use crate::layout::Layout;
use crate::path::path_to_json_pointer;
use crate::schema::ParamType;
use crate::schema::{SubParamDef, KNOWN_PARAMS};

// ---------------------------------------------------------------------------
// Flat key-value entry (the TUI's working unit)
// ---------------------------------------------------------------------------

/// A single key-value pair extracted from the top-level JSON object, or
/// synthesised from the schema's default for a key the file does not pin.
///
/// The TUI works exclusively with this type — it never manipulates the raw
/// JSON `Value` tree directly after the initial parse.
#[derive(Debug, Clone)]
pub struct ConfigEntry {
    /// The JSON key exactly as found in the file (or the schema key for
    /// synthetic entries).
    pub key: String,
    /// Current value as a JSON `Value`.
    pub value: Value,
    /// Whether this entry has been modified since the file was loaded.
    pub modified: bool,
    /// True if this entry came from the file on disk; false if it was
    /// synthesised from the schema's default because the key was absent.
    /// Synthetic entries are only persisted when their value differs from
    /// the schema default.
    pub present_in_file: bool,
    /// For Object entries: JSON-pointer paths (e.g. "/Tls/CertPath") that were
    /// synthesised during `inject_schema_defaults`. Empty for non-Object
    /// entries and for sub-keys that were present in the on-disk file.
    /// Used by `save_config` to decide which synthetic leaves to prune.
    pub synthetic_paths: std::collections::HashSet<String>,
}

impl ConfigEntry {
    /// Return the current value formatted as a concise display string.
    ///
    /// - Booleans render as `true` / `false`.
    /// - Numbers render without quotes.
    /// - Strings render without surrounding quotes.
    /// - Anything else renders as compact JSON.
    pub fn display_value(&self) -> String {
        match &self.value {
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    }

    /// Apply a string edit to this entry's value, coercing to the appropriate
    /// JSON type: the one the schema gives the parameter, or for a parameter
    /// it does not have, that of the existing value.
    ///
    /// - Existing bool: parses "true"/"false".
    /// - Existing number: tries integer parse then float.
    /// - Existing string: stores as-is.
    /// - Existing object or array: parses JSON of the same kind.
    ///
    /// The new value is wholly the user's: no part of it is a default to leave
    /// out of the file.
    ///
    /// Returns `Err` if the parse fails.
    pub fn apply_edit(&mut self, raw: &str) -> Result<()> {
        self.value = coerce(&self.value, schema_type(&self.key, &[]), raw)?;
        self.modified = true;
        self.synthetic_paths.clear();
        Ok(())
    }

    /// Toggle a boolean value in place. A `null` counts as the default.
    ///
    /// Returns `Err` if the current value is not a boolean.
    pub fn toggle_bool(&mut self) -> Result<()> {
        match &self.value {
            Value::Bool(b) => {
                self.value = Value::Bool(!b);
                self.modified = true;
                Ok(())
            }
            Value::Null => {
                self.value = toggled_null(&self.key, &[])?;
                self.modified = true;
                Ok(())
            }
            _ => anyhow::bail!("cannot toggle non-boolean value"),
        }
    }

    /// Cycle an enum value forward through the provided list of choices.
    ///
    /// If the current value is not in `choices`, it is set to `choices[0]`.
    pub fn cycle_enum(&mut self, choices: &[&str]) {
        if choices.is_empty() {
            return;
        }
        let current = self.display_value();
        let next = choices
            .iter()
            .position(|c| *c == current.as_str())
            .map(|i| choices[(i + 1) % choices.len()])
            .unwrap_or(choices[0]);
        self.value = Value::String(next.to_string());
        self.modified = true;
    }

    /// Apply a string edit at the given path inside this entry's value, using
    /// the existing-value's type to choose a parse strategy (same rules as
    /// [`apply_edit`]). When `path` is empty, behaves identically to
    /// `apply_edit`.
    ///
    /// On success, marks the entry `modified` and removes the path's pointer
    /// from `synthetic_paths`.
    pub fn apply_edit_at(&mut self, path: &[String], raw: &str) -> Result<()> {
        if path.is_empty() {
            return self.apply_edit(raw);
        }
        let pointer = crate::path::path_to_json_pointer(path);
        let slot = self
            .value
            .pointer_mut(&pointer)
            .with_context(|| format!("no value at '{pointer}'"))?;
        *slot = coerce(slot, schema_type(&self.key, path), raw)?;
        self.modified = true;
        self.synthetic_paths.remove(&pointer);
        Ok(())
    }

    /// Toggle a boolean at the given path. Empty path operates on the whole entry.
    pub fn toggle_bool_at(&mut self, path: &[String]) -> Result<()> {
        if path.is_empty() {
            return self.toggle_bool();
        }
        let pointer = crate::path::path_to_json_pointer(path);
        let slot = self
            .value
            .pointer_mut(&pointer)
            .with_context(|| format!("no value at '{pointer}'"))?;
        match slot {
            Value::Bool(b) => {
                *slot = Value::Bool(!*b);
                self.modified = true;
                self.synthetic_paths.remove(&pointer);
                Ok(())
            }
            Value::Null => {
                *slot = toggled_null(&self.key, path)?;
                self.modified = true;
                self.synthetic_paths.remove(&pointer);
                Ok(())
            }
            _ => anyhow::bail!("cannot toggle non-boolean at '{pointer}'"),
        }
    }

    /// Cycle an enum value at the given path through `choices`.
    pub fn cycle_enum_at(&mut self, path: &[String], choices: &[&str]) {
        if path.is_empty() {
            return self.cycle_enum(choices);
        }
        if choices.is_empty() {
            return;
        }
        let pointer = crate::path::path_to_json_pointer(path);
        let Some(slot) = self.value.pointer_mut(&pointer) else {
            return;
        };
        let current = match slot {
            Value::String(s) => s.clone(),
            ref other => other.to_string(),
        };
        let next = choices
            .iter()
            .position(|c| *c == current.as_str())
            .map(|i| choices[(i + 1) % choices.len()])
            .unwrap_or(choices[0]);
        *slot = Value::String(next.to_string());
        self.modified = true;
        self.synthetic_paths.remove(&pointer);
    }

    /// Return a display string for the value at the given path. Empty path
    /// returns the same as `display_value`.
    pub fn display_value_at(&self, path: &[String]) -> String {
        if path.is_empty() {
            return self.display_value();
        }
        let pointer = crate::path::path_to_json_pointer(path);
        match self.value.pointer(&pointer) {
            Some(Value::Bool(b)) => b.to_string(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        }
    }
}

/// What the schema says of the parameter `key`, or of the member at `path` in
/// it: its type and its default.
fn schema_of(key: &str, path: &[String]) -> Option<(&'static ParamType, &'static str)> {
    let def = KNOWN_PARAMS.iter().find(|d| d.key == key)?;
    let mut found = (&def.param_type, def.default);
    for step in path {
        let ParamType::Object { fields } = found.0 else {
            return None;
        };
        let field = fields.iter().find(|f| f.key == step)?;
        found = (&field.param_type, field.default);
    }
    Some(found)
}

fn schema_type(key: &str, path: &[String]) -> Option<&'static ParamType> {
    schema_of(key, path).map(|(param_type, _)| param_type)
}

/// The opposite of what a boolean given as `null` stands for, its default.
fn toggled_null(key: &str, path: &[String]) -> Result<Value> {
    match schema_of(key, path) {
        Some((ParamType::Bool, default)) => Ok(Value::Bool(default != "true")),
        _ => anyhow::bail!("cannot toggle non-boolean value"),
    }
}

/// Read `raw` as a value of the schema's type, or without one, of the same JSON
/// type as `existing`. A scalar in the file does not decide the type of a known
/// parameter: it may be `null`, or a number someone wrote as a string.
fn coerce(existing: &Value, param_type: Option<&ParamType>, raw: &str) -> Result<Value> {
    let like = match param_type {
        Some(_) if existing.is_object() || existing.is_array() => existing.clone(),
        Some(ParamType::Bool) => Value::Bool(false),
        Some(ParamType::U64 { .. } | ParamType::F64 { .. }) => Value::from(0),
        Some(ParamType::Object { .. }) => Value::Object(serde_json::Map::new()),
        Some(ParamType::String | ParamType::Path | ParamType::Enum { .. }) => Value::Null,
        None => existing.clone(),
    };
    Ok(match like {
        Value::Bool(_) => raw
            .parse::<bool>()
            .map(Value::Bool)
            .with_context(|| format!("'{raw}' is not a valid boolean"))?,
        Value::Number(_) => {
            if let Ok(i) = raw.parse::<i64>() {
                Value::Number(serde_json::Number::from(i))
            } else if let Ok(f) = raw.parse::<f64>() {
                Value::Number(
                    serde_json::Number::from_f64(f)
                        .with_context(|| format!("'{raw}' is not finite"))?,
                )
            } else {
                anyhow::bail!("'{raw}' is not a valid number")
            }
        }
        Value::Object(_) => match serde_json::from_str(raw) {
            Ok(v @ Value::Object(_)) => v,
            _ => anyhow::bail!("'{raw}' is not a JSON object"),
        },
        Value::Array(_) => match serde_json::from_str(raw) {
            Ok(v @ Value::Array(_)) => v,
            _ => anyhow::bail!("'{raw}' is not a JSON array"),
        },
        Value::String(_) | Value::Null => Value::String(raw.to_string()),
    })
}

// ---------------------------------------------------------------------------
// Object sub-field hydration
// ---------------------------------------------------------------------------

/// Recursively ensure every schema-known leaf in `fields` is present in
/// `value`. Records every inserted path in `synthetic_paths`. The pointer
/// strings recorded use RFC 6901 form (see `path::path_to_json_pointer`).
///
/// Pre-condition: `value` is a `Value::Object` (or `Value::Null`, which is
/// promoted to an empty object before walking and recorded as inserted, so that
/// [`restore_nulls`] can put it back).
pub(crate) fn hydrate_object(
    value: &mut Value,
    fields: &[SubParamDef],
    path: &mut Vec<String>,
    synthetic_paths: &mut std::collections::HashSet<String>,
) {
    if value.is_null() {
        *value = Value::Object(serde_json::Map::new());
        synthetic_paths.insert(path_to_json_pointer(path));
    }
    let Some(map) = value.as_object_mut() else {
        return; // Type mismatch — leave the user's value alone.
    };

    for sub in fields {
        path.push(sub.key.to_string());

        match &sub.param_type {
            ParamType::Object {
                fields: inner_fields,
            } => {
                // Create the nested object if absent and record it as synthetic.
                let inserted = !map.contains_key(sub.key);
                let entry = map
                    .entry(sub.key.to_string())
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                if inserted {
                    synthetic_paths.insert(path_to_json_pointer(path));
                }
                hydrate_object(entry, inner_fields, path, synthetic_paths);
            }
            _ => {
                if !map.contains_key(sub.key) {
                    if let Some(default_value) = sub.default_as_json() {
                        map.insert(sub.key.to_string(), default_value);
                        synthetic_paths.insert(path_to_json_pointer(path));
                    }
                }
            }
        }

        path.pop();
    }
}

// ---------------------------------------------------------------------------
// Synthetic-default prune walker
// ---------------------------------------------------------------------------

/// Walk `value` against `fields`, removing any leaf at a path in
/// `synthetic_paths` whose value equals the schema default. Cascade-prune any
/// sub-object that becomes empty AND whose path is itself in
/// `synthetic_paths` (i.e. the parent object was also synthetically created).
///
/// Unknown sub-keys (present in `value` but absent from `fields`) are left
/// untouched.
pub(crate) fn prune_synthetic_defaults(
    value: &mut Value,
    fields: &[SubParamDef],
    path: &mut Vec<String>,
    synthetic_paths: &std::collections::HashSet<String>,
) {
    let Some(map) = value.as_object_mut() else {
        return;
    };

    for sub in fields {
        path.push(sub.key.to_string());
        let pointer = path_to_json_pointer(path);

        match &sub.param_type {
            ParamType::Object {
                fields: inner_fields,
            } => {
                if let Some(child) = map.get_mut(sub.key) {
                    prune_synthetic_defaults(child, inner_fields, path, synthetic_paths);
                    // After child-pruning, drop the now-empty synthetic parent.
                    if synthetic_paths.contains(&pointer) {
                        if let Some(child_map) = child.as_object() {
                            if child_map.is_empty() {
                                map.remove(sub.key);
                            }
                        }
                    }
                }
            }
            _ => {
                if synthetic_paths.contains(&pointer) {
                    if let Some(current) = map.get(sub.key) {
                        if let Some(default_value) = sub.default_as_json() {
                            if current == &default_value {
                                map.remove(sub.key);
                            }
                        }
                    }
                }
            }
        }

        path.pop();
    }
}

/// Put back each `null` of `original` that hydration replaced with an object
/// and that pruning emptied again: the node reads `"Tls": null` as no TLS, and
/// refuses `"Tls": {}`.
fn restore_nulls(value: &mut Value, original: &Value, synthetic_paths: &HashSet<String>) {
    // The outer ones first: one inside a restored null has nowhere to go.
    let mut pointers: Vec<&String> = synthetic_paths.iter().collect();
    pointers.sort();
    for pointer in pointers {
        if !original.pointer(pointer).is_some_and(Value::is_null) {
            continue;
        }
        match pointer.rsplit_once('/') {
            None if value.as_object().is_some_and(|o| o.is_empty()) => *value = Value::Null,
            None => {}
            Some((parent, key)) => {
                // A key of the schema, which has nothing to unescape.
                if let Some(Value::Object(o)) = value.pointer_mut(parent) {
                    o.entry(key).or_insert(Value::Null);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Loaded config
// ---------------------------------------------------------------------------

/// The full config file loaded into memory as an ordered list of entries.
///
/// Order is preserved from the original file so that save round-trips produce
/// minimal diffs.
#[derive(Debug)]
pub struct LoadedConfig {
    /// Absolute path of the file on disk.
    pub path: PathBuf,
    /// The file `path` named when it was loaded, every symbolic link followed.
    /// A save goes there: resolving `path` again could lead to another file, one
    /// that whoever controls the directory chose since.
    target: PathBuf,
    /// All key-value entries in file order.
    pub entries: Vec<ConfigEntry>,
    /// Flat file or envelope.
    pub layout: Layout,
    /// The file as it was loaded. Every save starts from it, so a default that
    /// was edited, saved and edited back leaves no trace.
    document: Document,
    /// Where each parameter the file has sits in it.
    places: HashMap<String, Vec<String>>,
    /// What the editor last saw in the file: the text it loaded or saved.
    on_disk: String,
    /// The parameters some save since the load has written. `modified` starts
    /// again with each save, but every save starts from the file as loaded.
    written: HashSet<String>,
}

impl LoadedConfig {
    /// Return `true` if any entry has been modified since load (or last save).
    pub fn is_modified(&self) -> bool {
        self.entries.iter().any(|e| e.modified)
    }

    /// Clear the `modified` flag on every entry.
    pub fn mark_clean(&mut self) {
        for entry in &mut self.entries {
            entry.modified = false;
        }
    }

    /// What cardano-node has against the file's `AcceptedConnectionsLimit`.
    /// dugite-node refuses the same two forms at startup. `None` if there is
    /// nothing.
    ///
    /// - A flat file must give all three members (ouroboros-network 2.1.1.0
    ///   `OrphanInstances.hs` L303-308, read by cardano-node 11.2.4 `POM.hs`
    ///   L377). An envelope may leave some to the defaults.
    /// - In an envelope the soft limit must not be above the hard one, defaults
    ///   included (cardano-config 2.2.3.0 `Configuration.hs` L305-314). The
    ///   flat reader has no such check.
    pub fn limits_cardano_node_refuses(&self) -> Option<String> {
        let document = Document::new(self.on_disk.clone()).ok()?;
        let place = match self.places.get(LIMITS) {
            Some(place) => place.clone(),
            None => self.layout.place(&self.document, LIMITS).ok()?,
        };
        let limits = self.layout.read(LIMITS, document.get(&place)?);
        let limits = limits.as_object()?;
        if self.layout == Layout::Flat {
            let missing: Vec<&str> = limit_defaults()
                .map(|(member, _)| member)
                .filter(|member| !limits.contains_key(*member))
                .collect();
            return (!missing.is_empty()).then(|| {
                format!(
                    "cardano-node refuses a flat file whose {LIMITS} does not give {}, \
                     and so does dugite-node",
                    missing.join(", ")
                )
            });
        }
        let limit = |name: &str| {
            let (_, default) = limit_defaults().find(|(member, _)| *member == name)?;
            limits.get(name).unwrap_or(&default).as_u64()
        };
        let (soft, hard) = (limit("softLimit")?, limit("hardLimit")?);
        (soft > hard).then(|| {
            format!(
                "cardano-node refuses an {LIMITS} whose soft limit ({soft}) is above its hard \
                 limit ({hard}), defaults included, and so does dugite-node"
            )
        })
    }

    /// Append a synthetic entry for every schema parameter not already present
    /// in the file, using the schema's documented default value. Synthetic
    /// entries carry `present_in_file: false` so [`save_config`] can omit them
    /// when their value matches the default — preserving minimal file diffs
    /// while letting the TUI surface every parameter for editing.
    ///
    /// Parameters whose schema default cannot be represented (no default
    /// available for the parameter's type) are skipped.
    pub fn inject_schema_defaults(&mut self) {
        // Pass 1 — append synthetic top-level entries for every schema key not
        // already present in the file.
        let present: HashSet<String> = self.entries.iter().map(|e| e.key.clone()).collect();
        for def in KNOWN_PARAMS {
            if present.contains(def.key) || !self.layout.has(def.key) {
                continue;
            }
            // An object starts empty: pass 2 fills it, and records what it adds
            // so that a save writes only the members that were set.
            let value = match &def.param_type {
                ParamType::Object { .. } => Some(Value::Object(serde_json::Map::new())),
                _ => def.default_as_json(),
            };
            if let Some(value) = value {
                self.entries.push(ConfigEntry {
                    key: def.key.to_string(),
                    value,
                    modified: false,
                    present_in_file: false,
                    synthetic_paths: HashSet::new(),
                });
            }
        }

        // Pass 2 — for every entry whose schema is `ParamType::Object`, recursively
        // hydrate each missing leaf and record the path in `synthetic_paths`.
        let lookup: std::collections::HashMap<&str, &'static crate::schema::ParamDef> =
            KNOWN_PARAMS.iter().map(|d| (d.key, d)).collect();
        for entry in self.entries.iter_mut() {
            let Some(def) = lookup.get(entry.key.as_str()).copied() else {
                continue;
            };
            if let ParamType::Object { fields } = &def.param_type {
                let mut path: Vec<String> = Vec::new();
                hydrate_object(
                    &mut entry.value,
                    fields,
                    &mut path,
                    &mut entry.synthetic_paths,
                );
            }
        }
    }
}

const LIMITS: &str = "AcceptedConnectionsLimit";

/// The members of `AcceptedConnectionsLimit` with their defaults.
fn limit_defaults() -> impl Iterator<Item = (&'static str, Value)> {
    let fields = match schema_type(LIMITS, &[]) {
        Some(ParamType::Object { fields }) => *fields,
        _ => &[],
    };
    fields
        .iter()
        .filter_map(|f| Some((f.key, f.default_as_json()?)))
}

/// Give an `AcceptedConnectionsLimit` for a flat file all its members if it has
/// one: cardano-node refuses it otherwise (see
/// [`LoadedConfig::limits_cardano_node_refuses`]). The older names dugite-node
/// also reads are left alone, since it refuses a member given under both.
fn complete_limits(value: &mut Value) {
    let Some(limits) = value.as_object_mut() else {
        return;
    };
    let older = limits.keys().any(|k| k.starts_with("acceptedConnections"));
    if older || !limit_defaults().any(|(member, _)| limits.contains_key(member)) {
        return;
    }
    for (member, default) in limit_defaults() {
        limits.entry(member).or_insert(default);
    }
}

// ---------------------------------------------------------------------------
// Load
// ---------------------------------------------------------------------------

/// Load a Cardano node configuration JSON file from `path`.
///
/// The file must be a JSON object (`{...}`) at its top level. Entries are in
/// file order.
pub fn load_config(path: &Path) -> Result<LoadedConfig> {
    let reading = || format!("reading config file '{}'", path.display());
    let target = fs::canonicalize(path).with_context(reading)?;
    let raw = fs::read_to_string(&target).with_context(reading)?;
    let document = Document::new(raw)
        .with_context(|| format!("parsing config file '{}' as JSON", path.display()))?;
    if !document.get(&[]).is_some_and(|v| v.is_object()) {
        anyhow::bail!(
            "config file '{}' must be a JSON object at the top level",
            path.display()
        );
    }

    let on_disk = document.text().to_string();
    let layout = Layout::of(&document)?;
    let parameters = layout.parameters(&document)?;
    let entries = parameters
        .iter()
        .filter_map(|(key, place)| {
            Some(ConfigEntry {
                key: key.clone(),
                value: layout.read(key, document.get(place)?),
                modified: false,
                present_in_file: true,
                synthetic_paths: HashSet::new(),
            })
        })
        .collect();

    Ok(LoadedConfig {
        path: path.to_path_buf(),
        target,
        entries,
        layout,
        document,
        places: parameters.into_iter().collect(),
        written: HashSet::new(),
        on_disk,
    })
}

// ---------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------

/// Save `config` back to its original file path.
///
/// Steps:
/// 1. Read the current file, and refuse to go on if it is not what the editor
///    last saw: someone else has changed it, and their change would be lost.
///    A change made between this check and step 5 is not noticed. A file that is
///    gone is not made again: the owner and the mode it had are gone with it.
/// 2. Write each changed value into the text the file had when it was loaded.
/// 3. Prepare the new file: a temp file in the same directory. A symbolic link
///    was followed at the load: the file it named is the one replaced.
/// 4. Copy the current file to `<path>.bak` (replacing any existing backup).
/// 5. Rename the temp file into place.
///
/// If any step fails, the original file is left untouched, and until step 4 the
/// existing backup is too.
pub fn save_config(config: &mut LoadedConfig) -> Result<()> {
    let path = config.target.clone();
    let unchanged = || format!("'{}' was not changed", path.display());

    // Step 1 — the file as it is now.
    let file = CurrentFile::read(&path).with_context(unchanged)?;
    if file.content != config.on_disk.as_bytes() {
        return Err(anyhow::anyhow!(
            "it has changed since the editor read it; open it again and repeat the edit"
        ))
        .with_context(unchanged);
    }

    // Step 2 — edit the text, skipping synthetic entries that still hold the
    // schema default (keeps the file's diff minimal).
    let lookup: std::collections::HashMap<&str, &'static crate::schema::ParamDef> =
        KNOWN_PARAMS.iter().map(|d| (d.key, d)).collect();
    let schema_defaults: std::collections::HashMap<&str, Value> = KNOWN_PARAMS
        .iter()
        .filter_map(|d| d.default_as_json().map(|v| (d.key, v)))
        .collect();

    let mut document = config.document.clone();
    let changed = config.entries.iter().filter(|e| e.modified);
    let changed: Vec<String> = changed.map(|e| e.key.clone()).collect();
    config.written.extend(changed);
    for entry in &config.entries {
        if !config.written.contains(&entry.key) {
            continue;
        }
        // Per-Object sub-field prune (operates on a clone — entry stays hydrated
        // so the UI keeps its current view after save).
        let mut emit_value = entry.value.clone();
        if let Some(def) = lookup.get(entry.key.as_str()).copied() {
            if let ParamType::Object { fields } = &def.param_type {
                let mut p: Vec<String> = Vec::new();
                prune_synthetic_defaults(&mut emit_value, fields, &mut p, &entry.synthetic_paths);
            }
        }

        // Top-level synthetic+default prune (existing behaviour).
        if !entry.present_in_file {
            if let Some(default) = schema_defaults.get(entry.key.as_str()) {
                let nothing_set = emit_value.as_object().is_some_and(|o| o.is_empty());
                if nothing_set || &entry.value == default {
                    continue;
                }
            }
        }
        let place = match config.places.get(&entry.key) {
            Some(place) => place.clone(),
            None => config.layout.place(&config.document, &entry.key)?,
        };
        let current = config.document.get(&place);
        if let Some(current) = &current {
            let original = config.layout.read(&entry.key, current.clone());
            restore_nulls(&mut emit_value, &original, &entry.synthetic_paths);
        }
        if config.layout == Layout::Flat && entry.key == LIMITS {
            complete_limits(&mut emit_value);
        }
        let value = config
            .layout
            .write(&entry.key, emit_value, current.as_ref());
        document
            .set(&place, &value)
            .with_context(|| format!("writing '{}'", entry.key))?;
    }

    // Steps 3 to 5. The backup comes last before the rename, so that a save that
    // is refused does not cost the backup there is.
    let new = Replacement::prepare(&path, document.text().as_bytes(), &file.metadata)
        .with_context(unchanged)?;
    let bak = PathBuf::from(format!("{}.bak", config.path.display()));
    Replacement::prepare(&bak, &file.content, &file.metadata)
        .and_then(Replacement::commit)
        .with_context(|| format!("creating backup '{}'", bak.display()))
        .with_context(unchanged)?;
    new.commit().with_context(unchanged)?;
    config.on_disk = document.text().to_string();

    // Mark all entries clean now that the file is on disk.
    config.mark_clean();

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The config file as it is on disk, from one open file, so that a backup is
/// never easier to read than the file its content came from.
struct CurrentFile {
    content: Vec<u8>,
    metadata: fs::Metadata,
}

impl CurrentFile {
    fn read(path: &Path) -> Result<Self> {
        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
                "it is gone since the editor read it, and a new file would not have its owner \
                 and mode; put it back and save again"
            ),
            Err(e) => return Err(e).context("reading it again"),
        };
        let metadata = file.metadata()?;
        let mut content = Vec::new();
        file.read_to_end(&mut content)?;
        Ok(Self { content, metadata })
    }
}

/// A file about to be renamed into place, with the content, the owner, the
/// group and the mode it is to have. What is at `path` is replaced, a symbolic
/// link too: it is not followed.
///
/// `NamedTempFile::new_in(dir)` produces an OS-randomised path so concurrent
/// `save_config` calls (across cargo-test workers sharing `/tmp` and, in
/// principle, two long-running dugite-config instances editing different files
/// on the same volume) do not clobber each other's temp file before the rename
/// — observed as a CI flake in `test_save_*` (2026-05-17). The previous
/// hardcoded `.dugite-config.tmp` filename meant the second writer overwrote
/// the first, then the first's rename ENOENT'd.
///
/// # Root in a directory of the node's user
///
/// That user can put something else at the temp file's name at any time. So the
/// content, the owner and the mode are set on the open file and never by name:
/// done by name, root would give away or open up a file of that user's choice.
/// The rename has to go by name, and may put into place what the user put
/// there. That gives them nothing: they can replace the config in their own
/// directory anyway, and a rename changes no file outside it. A user who
/// controls a directory further up the path can redirect the rename to another
/// directory; only the file with the config's name (or its `.bak`) can be
/// replaced there.
struct Replacement<'a> {
    path: &'a Path,
    dir: &'a Path,
    tmp: NamedTempFile,
}

impl<'a> Replacement<'a> {
    fn prepare(path: &'a Path, content: &[u8], original: &fs::Metadata) -> Result<Self> {
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let mut tmp = NamedTempFile::new_in(dir).with_context(|| {
            format!("creating temp file for atomic write in '{}'", dir.display())
        })?;
        let name = tmp.path().display().to_string();
        let file = tmp.as_file_mut();
        file.write_all(content)
            .with_context(|| format!("writing temp file '{name}'"))?;
        // A temp file is private to whoever runs the editor; the config keeps
        // the owner and the mode it had, or the node may not be able to read it.
        #[cfg(unix)]
        keep_owner(file, original)?;
        file.set_permissions(kept_permissions(original))
            .with_context(|| format!("setting the mode of '{name}'"))?;
        file.sync_all()
            .with_context(|| format!("fsync temp file '{name}'"))?;
        Ok(Self { path, dir, tmp })
    }

    fn commit(self) -> Result<()> {
        self.tmp
            .persist(self.path)
            .map_err(|e| e.error)
            .with_context(|| format!("renaming temp file to '{}'", self.path.display()))?;
        // Make the rename itself durable. The new file is in place by now, so a
        // file system that cannot sync a directory is no reason to report failure.
        #[cfg(unix)]
        let _ = fs::File::open(self.dir).and_then(|d| d.sync_all());
        Ok(())
    }
}

/// The read, write and execute bits of `original`. Not set-user-ID and the
/// like, which mean nothing on a config and something on a file put in its place.
fn kept_permissions(original: &fs::Metadata) -> fs::Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::Permissions::from_mode(original.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    original.permissions()
}

/// Give `new` the owner and the group of the file it is about to replace.
///
/// It takes the open file, so no link at the file's name can lead it elsewhere.
///
/// Fails when the owner cannot be kept, or a group that the file's mode gives
/// more access than it gives everyone: the node may be running as that user or
/// in that group.
#[cfg(unix)]
fn keep_owner(new: &fs::File, original: &fs::Metadata) -> Result<()> {
    use std::os::unix::fs::{fchown, MetadataExt};
    let now = new.metadata()?;
    let (uid, gid) = (original.uid(), original.gid());
    if now.gid() != gid {
        let kept = fchown(new, None, Some(gid));
        let mode = original.mode();
        if (mode >> 3) & 0o7 & !mode != 0 {
            kept.with_context(|| {
                format!(
                    "saving would take the file from group {gid} and could leave dugite-node \
                     unable to read it; run dugite-config as root or as a member of that group"
                )
            })?;
        }
    }
    if now.uid() != uid {
        fchown(new, Some(uid), None).with_context(|| {
            format!(
                "saving would take the file from its owner, user {uid}, and could leave \
                 dugite-node unable to read it; run dugite-config as that user or as root"
            )
        })?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn write_temp(content: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f.flush().unwrap();
        f
    }

    #[test]
    fn test_load_simple_config() {
        let f = write_temp(r#"{"EnableP2P": true, "NetworkMagic": 2}"#);
        let config = load_config(f.path()).unwrap();
        assert_eq!(config.entries.len(), 2);
        assert_eq!(config.entries[0].key, "EnableP2P");
        assert_eq!(config.entries[0].value, Value::Bool(true));
        assert_eq!(config.entries[1].key, "NetworkMagic");
        assert_eq!(config.entries[1].value, Value::Number(2.into()));
    }

    #[test]
    fn test_load_rejects_non_object() {
        let f = write_temp(r#"[1, 2, 3]"#);
        assert!(load_config(f.path()).is_err());
    }

    #[test]
    fn test_load_rejects_invalid_json() {
        let f = write_temp(r#"{invalid"#);
        assert!(load_config(f.path()).is_err());
    }

    #[test]
    fn test_display_value_formats() {
        let mut entry = ConfigEntry {
            key: "k".into(),
            value: Value::Bool(true),
            modified: false,
            present_in_file: true,
            synthetic_paths: HashSet::new(),
        };
        assert_eq!(entry.display_value(), "true");

        entry.value = Value::Number(42.into());
        assert_eq!(entry.display_value(), "42");

        entry.value = Value::String("hello".into());
        assert_eq!(entry.display_value(), "hello");
    }

    #[test]
    fn test_apply_edit_bool() {
        let mut entry = ConfigEntry {
            key: "k".into(),
            value: Value::Bool(true),
            modified: false,
            present_in_file: true,
            synthetic_paths: HashSet::new(),
        };
        entry.apply_edit("false").unwrap();
        assert_eq!(entry.value, Value::Bool(false));
        assert!(entry.modified);
    }

    #[test]
    fn test_apply_edit_number() {
        let mut entry = ConfigEntry {
            key: "k".into(),
            value: Value::Number(1.into()),
            modified: false,
            present_in_file: true,
            synthetic_paths: HashSet::new(),
        };
        entry.apply_edit("99").unwrap();
        assert_eq!(entry.value, Value::Number(99.into()));
        assert!(entry.modified);
    }

    #[test]
    fn test_apply_edit_string() {
        let mut entry = ConfigEntry {
            key: "k".into(),
            value: Value::String("old".into()),
            modified: false,
            present_in_file: true,
            synthetic_paths: HashSet::new(),
        };
        entry.apply_edit("new").unwrap();
        assert_eq!(entry.value, Value::String("new".into()));
        assert!(entry.modified);
    }

    #[test]
    fn test_toggle_bool() {
        let mut entry = ConfigEntry {
            key: "k".into(),
            value: Value::Bool(false),
            modified: false,
            present_in_file: true,
            synthetic_paths: HashSet::new(),
        };
        entry.toggle_bool().unwrap();
        assert_eq!(entry.value, Value::Bool(true));
        assert!(entry.modified);
    }

    #[test]
    fn test_toggle_bool_on_non_bool_errors() {
        let mut entry = ConfigEntry {
            key: "k".into(),
            value: Value::Number(1.into()),
            modified: false,
            present_in_file: true,
            synthetic_paths: HashSet::new(),
        };
        assert!(entry.toggle_bool().is_err());
    }

    #[test]
    fn test_cycle_enum() {
        let choices = ["A", "B", "C"];
        let mut entry = ConfigEntry {
            key: "k".into(),
            value: Value::String("A".into()),
            modified: false,
            present_in_file: true,
            synthetic_paths: HashSet::new(),
        };
        entry.cycle_enum(&choices);
        assert_eq!(entry.display_value(), "B");
        entry.cycle_enum(&choices);
        assert_eq!(entry.display_value(), "C");
        entry.cycle_enum(&choices);
        assert_eq!(entry.display_value(), "A"); // wraps
    }

    #[test]
    fn test_is_modified_and_mark_clean() {
        let f = write_temp(r#"{"k": true}"#);
        let mut config = load_config(f.path()).unwrap();
        assert!(!config.is_modified());
        config.entries[0].modified = true;
        assert!(config.is_modified());
        config.mark_clean();
        assert!(!config.is_modified());
    }

    #[test]
    fn test_save_roundtrip() {
        let f = write_temp(r#"{"EnableP2P": true, "NetworkMagic": 2}"#);
        let path = f.path().to_path_buf();
        // Keep the NamedTempFile alive but we need to persist it.
        let persist = f.into_temp_path();

        let mut config = load_config(&path).unwrap();
        config.entries[0].toggle_bool().unwrap(); // EnableP2P -> false
        save_config(&mut config).unwrap();

        // Reload and verify.
        let config2 = load_config(&path).unwrap();
        assert_eq!(config2.entries[0].value, Value::Bool(false));
        assert_eq!(config2.entries[1].value, Value::Number(2.into()));
        assert!(!config2.is_modified());

        // Backup should exist.
        let bak = PathBuf::from(format!("{}.bak", path.display()));
        assert!(bak.exists());

        // Cleanup.
        let _ = std::fs::remove_file(&bak);
        drop(persist);
    }

    #[test]
    fn test_inject_schema_defaults_adds_missing_keys() {
        // Minimal file with only one key; injection should add many schema keys.
        let f = write_temp(r#"{"MinSeverity": "Info"}"#);
        let mut config = load_config(f.path()).unwrap();
        let original_len = config.entries.len();
        assert_eq!(original_len, 1);

        config.inject_schema_defaults();
        assert!(
            config.entries.len() > original_len,
            "injection should add synthetic entries"
        );

        // The file-loaded entry retains its provenance.
        let min_sev = config
            .entries
            .iter()
            .find(|e| e.key == "MinSeverity")
            .unwrap();
        assert!(min_sev.present_in_file);
        assert!(!min_sev.modified);

        // A synthetic entry takes the schema default and is flagged not-present.
        let protocol = config.entries.iter().find(|e| e.key == "Protocol").unwrap();
        assert!(!protocol.present_in_file);
        assert!(!protocol.modified);
        assert_eq!(protocol.value, Value::String("Cardano".into()));
    }

    #[test]
    fn test_inject_schema_defaults_is_idempotent() {
        let f = write_temp(r#"{"MinSeverity": "Info"}"#);
        let mut config = load_config(f.path()).unwrap();
        config.inject_schema_defaults();
        let after_first = config.entries.len();
        config.inject_schema_defaults();
        assert_eq!(after_first, config.entries.len());
    }

    #[test]
    fn test_save_skips_unmodified_synthetic_entries() {
        // Pre-injection file has only MinSeverity; after injection many synthetic
        // entries exist but none have been touched. Save must not bloat the file.
        let f = write_temp(r#"{"MinSeverity": "Info"}"#);
        let path = f.path().to_path_buf();
        let persist = f.into_temp_path();

        let mut config = load_config(&path).unwrap();
        config.inject_schema_defaults();
        save_config(&mut config).unwrap();

        // Reload from disk and confirm only the original key persists.
        let reloaded = load_config(&path).unwrap();
        assert_eq!(reloaded.entries.len(), 1);
        assert_eq!(reloaded.entries[0].key, "MinSeverity");

        let bak = PathBuf::from(format!("{}.bak", path.display()));
        let _ = std::fs::remove_file(&bak);
        drop(persist);
    }

    #[test]
    fn test_save_persists_synthetic_entry_when_value_diverges() {
        let f = write_temp(r#"{"MinSeverity": "Info"}"#);
        let path = f.path().to_path_buf();
        let persist = f.into_temp_path();

        let mut config = load_config(&path).unwrap();
        config.inject_schema_defaults();

        // Mutate a synthetic entry away from its default.
        let protocol = config
            .entries
            .iter_mut()
            .find(|e| e.key == "Protocol")
            .unwrap();
        assert!(!protocol.present_in_file);
        protocol.apply_edit("TPraos").unwrap();

        save_config(&mut config).unwrap();

        let reloaded = load_config(&path).unwrap();
        let protocol_on_disk = reloaded.entries.iter().find(|e| e.key == "Protocol");
        assert!(protocol_on_disk.is_some(), "drifted entry should be saved");
        assert_eq!(
            protocol_on_disk.unwrap().value,
            Value::String("TPraos".into())
        );

        let bak = PathBuf::from(format!("{}.bak", path.display()));
        let _ = std::fs::remove_file(&bak);
        drop(persist);
    }

    #[test]
    fn test_save_drops_synthetic_entry_reverted_to_default() {
        // Touching a synthetic entry but landing back on the default value must
        // not bloat the file — the "minimal diff" guarantee.
        let f = write_temp(r#"{"MinSeverity": "Info"}"#);
        let path = f.path().to_path_buf();
        let persist = f.into_temp_path();

        let mut config = load_config(&path).unwrap();
        config.inject_schema_defaults();

        let protocol = config
            .entries
            .iter_mut()
            .find(|e| e.key == "Protocol")
            .unwrap();
        protocol.apply_edit("TPraos").unwrap();
        protocol.apply_edit("Cardano").unwrap(); // back to default

        save_config(&mut config).unwrap();
        let reloaded = load_config(&path).unwrap();
        assert!(reloaded.entries.iter().all(|e| e.key != "Protocol"));

        let bak = PathBuf::from(format!("{}.bak", path.display()));
        let _ = std::fs::remove_file(&bak);
        drop(persist);
    }

    #[test]
    fn test_config_entry_has_empty_synthetic_paths_by_default() {
        let f = write_temp(r#"{"EnableP2P": true}"#);
        let config = load_config(f.path()).unwrap();
        assert!(config.entries[0].synthetic_paths.is_empty());
    }

    #[test]
    fn test_inject_hydrates_object_subfields_when_object_empty() {
        use crate::schema::{ParamType, Reloadability, SubParamDef};
        const FIELDS: &[SubParamDef] = &[
            SubParamDef {
                key: "a",
                param_type: ParamType::U64 { min: 0, max: 100 },
                default: "7",
                description: "",
                tuning_hint: "",
                reloadability: Reloadability::Restart,
            },
            SubParamDef {
                key: "b",
                param_type: ParamType::Bool,
                default: "true",
                description: "",
                tuning_hint: "",
                reloadability: Reloadability::Restart,
            },
        ];

        let mut value = serde_json::json!({});
        let mut paths: std::collections::HashSet<String> = std::collections::HashSet::new();
        hydrate_object(&mut value, FIELDS, &mut Vec::new(), &mut paths);

        assert_eq!(value, serde_json::json!({ "a": 7, "b": true }));
        assert!(paths.contains("/a"));
        assert!(paths.contains("/b"));
        assert_eq!(paths.len(), 2);
    }

    #[test]
    fn test_inject_object_subfields_idempotent() {
        use crate::schema::{ParamType, Reloadability, SubParamDef};
        const FIELDS: &[SubParamDef] = &[SubParamDef {
            key: "a",
            param_type: ParamType::U64 { min: 0, max: 100 },
            default: "7",
            description: "",
            tuning_hint: "",
            reloadability: Reloadability::Restart,
        }];

        let mut value = serde_json::json!({});
        let mut paths: std::collections::HashSet<String> = std::collections::HashSet::new();
        hydrate_object(&mut value, FIELDS, &mut Vec::new(), &mut paths);
        hydrate_object(&mut value, FIELDS, &mut Vec::new(), &mut paths);

        assert_eq!(value, serde_json::json!({ "a": 7 }));
        assert_eq!(paths.len(), 1);
    }

    #[test]
    fn test_inject_does_not_hydrate_present_subkey() {
        use crate::schema::{ParamType, Reloadability, SubParamDef};
        const FIELDS: &[SubParamDef] = &[SubParamDef {
            key: "a",
            param_type: ParamType::U64 { min: 0, max: 100 },
            default: "7",
            description: "",
            tuning_hint: "",
            reloadability: Reloadability::Restart,
        }];

        let mut value = serde_json::json!({ "a": 42 });
        let mut paths: std::collections::HashSet<String> = std::collections::HashSet::new();
        hydrate_object(&mut value, FIELDS, &mut Vec::new(), &mut paths);

        assert_eq!(value, serde_json::json!({ "a": 42 }));
        assert!(
            paths.is_empty(),
            "user-provided value must not be synthetic"
        );
    }

    #[test]
    fn test_inject_recurses_into_nested_object() {
        use crate::schema::{ParamType, Reloadability, SubParamDef};
        const INNER: &[SubParamDef] = &[SubParamDef {
            key: "y",
            param_type: ParamType::Bool,
            default: "true",
            description: "",
            tuning_hint: "",
            reloadability: Reloadability::Restart,
        }];
        const OUTER: &[SubParamDef] = &[SubParamDef {
            key: "inner",
            param_type: ParamType::Object { fields: INNER },
            default: "",
            description: "",
            tuning_hint: "",
            reloadability: Reloadability::Restart,
        }];

        let mut value = serde_json::json!({});
        let mut paths: std::collections::HashSet<String> = std::collections::HashSet::new();
        hydrate_object(&mut value, OUTER, &mut Vec::new(), &mut paths);

        assert_eq!(value, serde_json::json!({ "inner": { "y": true } }));
        assert!(
            paths.contains("/inner"),
            "intermediate object node is synthetic"
        );
        assert!(paths.contains("/inner/y"));
    }

    #[test]
    fn test_save_prunes_synthetic_default_subleaf() {
        use crate::schema::{ParamType, Reloadability, SubParamDef};
        use std::collections::HashSet;

        const FIELDS: &[SubParamDef] = &[
            SubParamDef {
                key: "a",
                param_type: ParamType::U64 { min: 0, max: 100 },
                default: "7",
                description: "",
                tuning_hint: "",
                reloadability: Reloadability::Restart,
            },
            SubParamDef {
                key: "b",
                param_type: ParamType::U64 { min: 0, max: 100 },
                default: "9",
                description: "",
                tuning_hint: "",
                reloadability: Reloadability::Restart,
            },
        ];

        let mut value = serde_json::json!({ "a": 7, "b": 42 });
        let paths: HashSet<String> = ["/a", "/b"].iter().map(|s| s.to_string()).collect();
        prune_synthetic_defaults(&mut value, FIELDS, &mut Vec::new(), &paths);

        // 'a' is synthetic + still default → pruned. 'b' is synthetic but not default → kept.
        assert_eq!(value, serde_json::json!({ "b": 42 }));
    }

    #[test]
    fn test_save_prunes_keeps_user_set_leaf_even_if_at_default() {
        use crate::schema::{ParamType, Reloadability, SubParamDef};

        const FIELDS: &[SubParamDef] = &[SubParamDef {
            key: "a",
            param_type: ParamType::U64 { min: 0, max: 100 },
            default: "7",
            description: "",
            tuning_hint: "",
            reloadability: Reloadability::Restart,
        }];

        // Value equals default, but path is NOT in synthetic_paths → user touched
        // it (or it was in the original file). Must be retained.
        let mut value = serde_json::json!({ "a": 7 });
        let paths = std::collections::HashSet::new();
        prune_synthetic_defaults(&mut value, FIELDS, &mut Vec::new(), &paths);

        assert_eq!(value, serde_json::json!({ "a": 7 }));
    }

    #[test]
    fn test_save_prunes_nested_empty_object() {
        use crate::schema::{ParamType, Reloadability, SubParamDef};
        use std::collections::HashSet;

        const INNER: &[SubParamDef] = &[SubParamDef {
            key: "y",
            param_type: ParamType::Bool,
            default: "true",
            description: "",
            tuning_hint: "",
            reloadability: Reloadability::Restart,
        }];
        const OUTER: &[SubParamDef] = &[SubParamDef {
            key: "inner",
            param_type: ParamType::Object { fields: INNER },
            default: "",
            description: "",
            tuning_hint: "",
            reloadability: Reloadability::Restart,
        }];

        let mut value = serde_json::json!({ "inner": { "y": true } });
        let paths: HashSet<String> = ["/inner", "/inner/y"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        prune_synthetic_defaults(&mut value, OUTER, &mut Vec::new(), &paths);

        // Inner y is synthetic + default → pruned. Inner is now empty + synthetic → pruned too.
        assert_eq!(value, serde_json::json!({}));
    }

    #[test]
    fn test_save_prunes_keeps_unknown_subkey() {
        use crate::schema::{ParamType, Reloadability, SubParamDef};
        use std::collections::HashSet;

        const FIELDS: &[SubParamDef] = &[SubParamDef {
            key: "a",
            param_type: ParamType::U64 { min: 0, max: 100 },
            default: "7",
            description: "",
            tuning_hint: "",
            reloadability: Reloadability::Restart,
        }];

        let mut value = serde_json::json!({ "a": 7, "NewFeature": "preserve me" });
        let paths: HashSet<String> = ["/a"].iter().map(|s| s.to_string()).collect();
        prune_synthetic_defaults(&mut value, FIELDS, &mut Vec::new(), &paths);

        assert_eq!(value, serde_json::json!({ "NewFeature": "preserve me" }));
    }

    // ── The shipped files, and the envelope ─────────────────────────────────

    fn shipped(file: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config")
            .join(file)
    }

    /// Every node configuration under `config/`: a JSON file with a
    /// `ByronGenesisFile`.
    fn every_shipped_config() -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut dirs = vec![shipped("")];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "json")
                    && fs::read_to_string(&path)
                        .unwrap()
                        .contains("\"ByronGenesisFile\"")
                {
                    found.push(path);
                }
            }
        }
        found.sort();
        found
    }

    /// A copy of `file` in its own directory.
    fn copy_of(file: &Path) -> (tempfile::TempDir, PathBuf, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::copy(file, &path).unwrap();
        (dir, path, fs::read_to_string(file).unwrap())
    }

    fn entry<'a>(config: &'a mut LoadedConfig, key: &str) -> &'a mut ConfigEntry {
        let found = config.entries.iter_mut().find(|e| e.key == key);
        found.unwrap_or_else(|| panic!("no '{key}'"))
    }

    /// The lines `after` has and `before` has not, and the reverse.
    fn changed_lines(before: &str, after: &str) -> (Vec<String>, Vec<String>) {
        let only = |a: &str, b: &str| {
            let b: Vec<&str> = b.lines().collect();
            let lines = a.lines().filter(|l| !b.contains(l));
            lines.map(|l| l.trim().to_string()).collect()
        };
        (only(before, after), only(after, before))
    }

    #[test]
    fn every_shipped_config_opens_and_a_save_changes_only_what_was_edited() {
        let files = every_shipped_config();
        for expected in [
            "mainnet/config.json",
            "mainnet/config-csj.json",
            "preview/config.json",
            "preprod/config.json",
            "bp-pair/dugite-bp.config.json",
        ] {
            assert!(files.contains(&shipped(expected)), "{expected}: {files:?}");
        }
        for file in files {
            let name = file.display();
            let (_dir, path, original) = copy_of(&file);

            // Open in the editor (which adds the defaults), save untouched.
            let mut config = load_config(&path).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            config.inject_schema_defaults();
            save_config(&mut config).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), original, "{name}");

            // Edit one value the file has.
            let hash = entry(&mut config, "ByronGenesisHash");
            assert!(hash.present_in_file, "{name}");
            let old = hash.display_value();
            hash.apply_edit("00ff").unwrap();
            save_config(&mut config).unwrap();
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                original.replace(&old, "00ff"),
                "{name}"
            );
        }
    }

    #[test]
    fn an_envelope_is_shown_under_the_names_of_the_schema() {
        let f = write_temp(
            r#"{ "$schema": "s", "Version": 2, "Configuration": {
                 "Network": { "DeadlineTargetNumberOfActivePeers": 7, "PeerSharing": true,
                              "TxSubmissionLogicVersion": 1,
                              "AcceptedConnectionsLimit": { "HardLimit": 3, "SoftLimit": 2 } },
                 "HermodTracing": { "TraceOptions": {} },
                 "Storage": { "LedgerDB": { "Backend": "V2InMemory" } },
                 "MetricsPort": 12800 } }"#,
        );
        let config = load_config(f.path()).unwrap();
        let entries: Vec<(&str, String)> = config
            .entries
            .iter()
            .map(|e| (e.key.as_str(), e.value.to_string()))
            .collect();
        assert_eq!(
            entries,
            [
                ("TargetNumberOfActivePeers", "7".to_string()),
                ("PeerSharing", "true".to_string()),
                // The node does not read this one.
                ("Network.TxSubmissionLogicVersion", "1".to_string()),
                (
                    "AcceptedConnectionsLimit",
                    r#"{"hardLimit":3,"softLimit":2}"#.to_string()
                ),
                ("HermodTracing", r#"{"TraceOptions":{}}"#.to_string()),
                (
                    "Storage",
                    r#"{"LedgerDB":{"Backend":"V2InMemory"}}"#.to_string()
                ),
                ("MetricsPort", "12800".to_string()),
            ]
        );
    }

    #[test]
    fn edits_go_to_the_section_that_owns_them() {
        let (_dir, path, original) = copy_of(&shipped("mainnet/config.json"));
        let mut config = load_config(&path).unwrap();
        config.inject_schema_defaults();
        entry(&mut config, "TargetNumberOfActivePeers")
            .apply_edit("33")
            .unwrap();
        entry(&mut config, "AcceptedConnectionsLimit")
            .apply_edit_at(&["hardLimit".to_string()], "600")
            .unwrap();
        entry(&mut config, "Storage")
            .apply_edit_at(&["profile".to_string()], "low-memory")
            .unwrap();
        entry(&mut config, "MetricsPort").apply_edit("1").unwrap();
        save_config(&mut config).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let doc: Value = serde_json::from_str(&text).unwrap();
        let body = &doc["Configuration"];
        assert_eq!(
            body["Network"],
            serde_json::json!({ "DeadlineTargetNumberOfActivePeers": 33,
                                // Of a new object, only what was set.
                                "AcceptedConnectionsLimit": { "HardLimit": 600 } })
        );
        assert_eq!(body["Storage"]["profile"], "low-memory");
        assert_eq!(body["MetricsPort"], 1);
        // A new section goes in key order, and nothing else moves.
        assert!(text.contains("\"MetricsPort\": 1,\n    \"Network\": {\n      \"Acc"));
        let (removed, _) = changed_lines(&original, &text);
        assert_eq!(removed, ["\"MetricsPort\": 12800,"]);

        // Back to the defaults: the file is the original again.
        entry(&mut config, "MetricsPort")
            .apply_edit("12800")
            .unwrap();
        config.entries.retain(|e| e.present_in_file);
        entry(&mut config, "Storage")
            .value
            .as_object_mut()
            .unwrap()
            .remove("profile");
        save_config(&mut config).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    /// The editor's table of sections and names against the node's own reader:
    /// a parameter written here must be the one the node reads. Starting from an
    /// envelope that has the sections, one that has only the geneses, and one
    /// with the older section names.
    #[test]
    fn the_node_reads_every_parameter_where_the_editor_writes_it() {
        let geneses = r#"{"ByronGenesisFile": "b", "ByronGenesisHash": "0",
            "ShelleyGenesisFile": "s", "ShelleyGenesisHash": "0", "AlonzoGenesisFile": "a",
            "AlonzoGenesisHash": "0", "ConwayGenesisFile": "c", "ConwayGenesisHash": "0",
            "DijkstraGenesisFile": "d", "DijkstraGenesisHash": "0"}"#;
        let bases = [
            fs::read_to_string(shipped("mainnet/config.json")).unwrap(),
            format!(r#"{{"Version": 2, "Configuration": {{"Protocol": {geneses}}}}}"#),
            format!(
                r#"{{"Configuration": {{"ProtocolConfig": {geneses}, "NetworkConfig": {{}}}}}}"#
            ),
        ];
        for base in bases {
            let f = write_temp(&base);
            let mut config = load_config(f.path()).unwrap();
            let mut wanted = Vec::new();
            for def in KNOWN_PARAMS {
                if !config.layout.has(def.key) {
                    continue;
                }
                let value = match &def.param_type {
                    ParamType::Bool => Value::Bool(true),
                    ParamType::U64 { max, .. } => Value::from(*max),
                    ParamType::F64 { max, .. } => Value::from(*max),
                    ParamType::Enum { values } => Value::from(*values.last().unwrap()),
                    ParamType::String | ParamType::Path => Value::from(def.key),
                    ParamType::Object { .. } => def.default_as_json().unwrap(),
                };
                let value = match def.key {
                    "ConsensusMode" => Value::from("GenesisMode"),
                    "RequiresNetworkMagic" => Value::from("RequiresMagic"),
                    "AcceptedConnectionsLimit" => {
                        serde_json::json!({ "hardLimit": 3, "softLimit": 2, "delay": 1.5 })
                    }
                    _ => value,
                };
                wanted.push((def.key, value.clone()));
                config.entries.retain(|e| e.key != def.key);
                config.entries.push(ConfigEntry {
                    key: def.key.to_string(),
                    value,
                    modified: true,
                    present_in_file: true,
                    synthetic_paths: HashSet::new(),
                });
            }
            assert!(wanted.len() > 40, "{}", wanted.len());
            save_config(&mut config).unwrap();

            let doc: Value = serde_json::from_str(&fs::read_to_string(f.path()).unwrap()).unwrap();
            let read = dugite_node::config_envelope::read_envelope(&doc).unwrap();
            for (key, value) in wanted {
                let node = &read.flat[key];
                match (node.as_object(), value.as_object()) {
                    // The shipped file's `Storage` has more in it.
                    (Some(node), Some(value)) => {
                        for (k, v) in value {
                            assert_eq!(node.get(k), Some(v), "{key}.{k}");
                        }
                    }
                    _ => assert_eq!(*node, value, "{key}"),
                }
            }
            assert!(
                !read.warnings.iter().any(|w| w.contains("unrecognised")),
                "{:?}",
                read.warnings
            );
            let _ = fs::remove_file(format!("{}.bak", f.path().display()));
        }
    }

    #[test]
    fn an_envelope_the_node_would_not_read_as_shown_is_refused() {
        let refused = |text: &str| {
            let f = write_temp(text);
            format!("{:#}", load_config(f.path()).unwrap_err())
        };
        let e = refused(r#"{"Version": 6, "Configuration": {}}"#);
        assert!(e.contains("unsupported configuration version 6"), "{e}");
        let e = refused(
            r#"{"Version": 2, "PeerSharing": true, "Configuration": {"Network": {"PeerSharing": false}}}"#,
        );
        assert!(
            e.contains("given twice, at PeerSharing and at Configuration.Network.PeerSharing"),
            "{e}"
        );

        // The network comes from the genesis files there.
        let f = write_temp(r#"{"Version": 2, "Configuration": {}}"#);
        let mut config = load_config(f.path()).unwrap();
        config.inject_schema_defaults();
        for key in ["Network", "NetworkMagic", "Protocol"] {
            assert!(config.entries.iter().all(|e| e.key != key), "{key}");
            assert!(config.layout.place(&config.document, key).is_err());
        }
    }

    #[test]
    fn a_nested_value_is_edited_as_json_or_not_at_all() {
        let f = write_temp(r#"{"TraceOptions": {"a": 1}, "l": [1]}"#);
        let mut config = load_config(f.path()).unwrap();
        assert!(config.entries[0].apply_edit("text").is_err());
        assert!(config.entries[1].apply_edit("{}").is_err());
        assert!(!config.is_modified());
        config.entries[0].apply_edit(r#"{"a": 2}"#).unwrap();
        config.entries[1].apply_edit("[2]").unwrap();
        assert_eq!(config.entries[0].value, serde_json::json!({ "a": 2 }));
    }

    #[cfg(unix)]
    #[test]
    fn a_save_keeps_the_mode_of_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, path, _) = copy_of(&shipped("preview/config.json"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let mut config = load_config(&path).unwrap();
        save_config(&mut config).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }

    /// Without root a file cannot be given to someone else, so this takes the
    /// metadata of one that belongs to root.
    #[cfg(unix)]
    #[test]
    fn a_file_whose_owner_cannot_be_kept_is_not_replaced() {
        use std::os::unix::fs::MetadataExt;
        let f = write_temp("{}");
        let root = fs::metadata("/").unwrap();
        if fs::metadata(f.path()).unwrap().uid() == root.uid() {
            eprintln!("skipped: running as root, who can keep every owner");
            return;
        }
        let e = format!("{:#}", keep_owner(f.as_file(), &root).unwrap_err());
        assert!(e.contains("run dugite-config as"), "{e}");
        let own = fs::metadata(f.path()).unwrap();
        keep_owner(f.as_file(), &own).unwrap();
    }
}
