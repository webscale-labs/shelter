//! Apache-2.0 structural Nix derivation differ (in-browser `nix-diff`).
//!
//! Compares two bounded [`DrvSnapshot`] records (captured from `nix derivation show` JSON) to
//! explain *why* a derivation hash changed: builder or argument changes, environment variable
//! edits, input derivation version/hash changes, and source store path changes.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::server::nix_diff::split_drv_name;
use crate::server::nix_store;

const MAX_ENV_KEYS: usize = 128;
const MAX_ENV_VALUE_BYTES: usize = 512;
const MAX_DIFF_ROWS: usize = 64;

/// Environment variables whose values always change when the output hash changes (noisy self-refs).
const SELF_NOISE_ENV_KEYS: &[&str] = &["out", "bin", "dev", "doc", "lib", "man", "outputs"];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrvSnapshot {
    pub drv_path: String,
    pub name: String,
    pub system: String,
    pub builder: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub input_drvs: BTreeMap<String, Vec<String>>,
    pub input_srcs: Vec<String>,
}

impl DrvSnapshot {
    /// Parses one derivation object from `nix derivation show` JSON (supporting both legacy
    /// `inputDrvs: { path: [...] }` and Nix 2.34+ `inputs.drvs` shapes).
    pub fn from_nix_json(drv_path: &str, obj: &JsonValue) -> Option<Self> {
        let map = obj.as_object()?;
        let system = map
            .get("platform")
            .or_else(|| map.get("system"))
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let builder = map
            .get("builder")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let args = map
            .get("args")
            .and_then(JsonValue::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(JsonValue::as_str)
                    .take(64)
                    .map(|s| truncate_str(s, MAX_ENV_VALUE_BYTES))
                    .collect()
            })
            .unwrap_or_default();

        let mut env = BTreeMap::new();
        if let Some(env_map) = map.get("env").and_then(JsonValue::as_object) {
            for (k, v) in env_map.iter().take(MAX_ENV_KEYS) {
                if let Some(val) = v.as_str() {
                    env.insert(k.clone(), truncate_str(val, MAX_ENV_VALUE_BYTES));
                }
            }
        }
        let name = map
            .get("name")
            .and_then(JsonValue::as_str)
            .or_else(|| env.get("name").map(String::as_str))
            .unwrap_or_else(|| drv_short_name(drv_path))
            .to_owned();

        let mut input_drvs = BTreeMap::new();
        if let Some(drvs) = map.get("inputDrvs").and_then(JsonValue::as_object) {
            for (path, val) in drvs {
                let outs = val
                    .as_array()
                    .or_else(|| val.get("outputs").and_then(JsonValue::as_array))
                    .map(|arr| {
                        arr.iter()
                            .filter_map(JsonValue::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                input_drvs.insert(normalize_drv_key(path), outs);
            }
        } else if let Some(drvs) = map
            .get("inputs")
            .and_then(|i| i.get("drvs"))
            .and_then(JsonValue::as_object)
        {
            for (path, val) in drvs {
                let outs = val
                    .get("outputs")
                    .and_then(JsonValue::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(JsonValue::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                input_drvs.insert(normalize_drv_key(path), outs);
            }
        }

        let mut input_srcs: Vec<String> = map
            .get("inputSrcs")
            .or_else(|| map.get("inputs").and_then(|i| i.get("srcs")))
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(normalize_store_key)
                    .collect()
            })
            .unwrap_or_default();
        input_srcs.sort();
        input_srcs.dedup();

        Some(Self {
            drv_path: drv_path.to_owned(),
            name,
            system,
            builder,
            args,
            env,
            input_drvs,
            input_srcs,
        })
    }
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrvChangeKind {
    Added,
    Removed,
    Changed,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrvEnvChange {
    pub key: String,
    pub kind: DrvChangeKind,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrvInputChange {
    pub name: String,
    pub kind: DrvChangeKind,
    pub old_version: Option<String>,
    pub new_version: Option<String>,
    pub old_drv: Option<String>,
    pub new_drv: Option<String>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrvDiff {
    pub old_drv: String,
    pub new_drv: String,
    pub builder_changed: bool,
    pub old_builder: Option<String>,
    pub new_builder: Option<String>,
    pub args_changed: bool,
    pub env_changes: Vec<DrvEnvChange>,
    pub input_drv_changes: Vec<DrvInputChange>,
    pub added_srcs: Vec<String>,
    pub removed_srcs: Vec<String>,
}

impl DrvDiff {
    /// Computes a structural build-input diff between `before` and `after`.
    pub fn between(before: &DrvSnapshot, after: &DrvSnapshot) -> Self {
        let builder_changed = before.builder != after.builder;
        let args_changed = before.args != after.args;

        let mut env_keys: BTreeSet<&str> = BTreeSet::new();
        env_keys.extend(before.env.keys().map(String::as_str));
        env_keys.extend(after.env.keys().map(String::as_str));
        let mut env_changes = Vec::new();
        for key in env_keys {
            if SELF_NOISE_ENV_KEYS.contains(&key) {
                continue;
            }
            let old = before.env.get(key);
            let new = after.env.get(key);
            if old == new {
                continue;
            }
            let kind = match (old, new) {
                (None, Some(_)) => DrvChangeKind::Added,
                (Some(_), None) => DrvChangeKind::Removed,
                (Some(_), Some(_)) => DrvChangeKind::Changed,
                (None, None) => continue,
            };
            if env_changes.len() < MAX_DIFF_ROWS {
                env_changes.push(DrvEnvChange {
                    key: key.to_owned(),
                    kind,
                    old_value: old.cloned(),
                    new_value: new.cloned(),
                });
            }
        }

        let old_inputs = group_input_drvs(&before.input_drvs);
        let new_inputs = group_input_drvs(&after.input_drvs);
        let mut names: BTreeSet<&str> = BTreeSet::new();
        names.extend(old_inputs.keys().map(String::as_str));
        names.extend(new_inputs.keys().map(String::as_str));
        let mut input_drv_changes = Vec::new();
        for name in names {
            let old = old_inputs.get(name);
            let new = new_inputs.get(name);
            if old == new {
                continue;
            }
            let item = match (old, new) {
                (None, Some((ver, drv))) => DrvInputChange {
                    name: name.to_owned(),
                    kind: DrvChangeKind::Added,
                    old_version: None,
                    new_version: ver.clone(),
                    old_drv: None,
                    new_drv: Some(drv.clone()),
                },
                (Some((ver, drv)), None) => DrvInputChange {
                    name: name.to_owned(),
                    kind: DrvChangeKind::Removed,
                    old_version: ver.clone(),
                    new_version: None,
                    old_drv: Some(drv.clone()),
                    new_drv: None,
                },
                (Some((ov, od)), Some((nv, nd))) => DrvInputChange {
                    name: name.to_owned(),
                    kind: DrvChangeKind::Changed,
                    old_version: ov.clone(),
                    new_version: nv.clone(),
                    old_drv: Some(od.clone()),
                    new_drv: Some(nd.clone()),
                },
                (None, None) => continue,
            };
            if input_drv_changes.len() < MAX_DIFF_ROWS {
                input_drv_changes.push(item);
            }
        }

        let old_srcs: BTreeSet<&str> = before.input_srcs.iter().map(String::as_str).collect();
        let new_srcs: BTreeSet<&str> = after.input_srcs.iter().map(String::as_str).collect();
        let added_srcs = new_srcs
            .difference(&old_srcs)
            .take(MAX_DIFF_ROWS)
            .map(|s| (*s).to_owned())
            .collect();
        let removed_srcs = old_srcs
            .difference(&new_srcs)
            .take(MAX_DIFF_ROWS)
            .map(|s| (*s).to_owned())
            .collect();

        Self {
            old_drv: before.drv_path.clone(),
            new_drv: after.drv_path.clone(),
            builder_changed,
            old_builder: builder_changed.then(|| before.builder.clone()),
            new_builder: builder_changed.then(|| after.builder.clone()),
            args_changed,
            env_changes,
            input_drv_changes,
            added_srcs,
            removed_srcs,
        }
    }
}

fn group_input_drvs(
    drvs: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, (Option<String>, String)> {
    let mut map = BTreeMap::new();
    for drv_path in drvs.keys() {
        let short = drv_short_name(drv_path);
        let (name, version) = split_drv_name(short);
        let ver = (!version.is_empty()).then(|| version.to_owned());
        map.entry(name.to_owned())
            .or_insert_with(|| (ver, drv_path.clone()));
    }
    map
}

fn drv_short_name(drv_path: &str) -> &str {
    let base = drv_path.strip_prefix("/nix/store/").unwrap_or(drv_path);
    let without_hash = base.get(33..).unwrap_or(base);
    without_hash.strip_suffix(".drv").unwrap_or(without_hash)
}

fn normalize_drv_key(raw: &str) -> String {
    if nix_store::is_drv_path(raw) {
        raw.to_owned()
    } else if raw.starts_with("/nix/store/") {
        raw.to_owned()
    } else {
        format!("/nix/store/{raw}")
    }
}

fn normalize_store_key(raw: &str) -> String {
    if raw.starts_with("/nix/store/") {
        raw.to_owned()
    } else {
        format!("/nix/store/{raw}")
    }
}

fn truncate_str(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_derivation_env_builder_inputs_and_srcs() {
        let before_json = serde_json::json!({
            "platform": "x86_64-linux",
            "builder": "/nix/store/00000000000000000000000000000000-bash/bin/bash",
            "args": ["-e", "builder.sh"],
            "env": {
                "name": "app-1.0",
                "out": "/nix/store/00000000000000000000000000000000-app-1.0",
                "NIX_CFLAGS_COMPILE": "-O2",
                "OLD_FLAG": "1"
            },
            "inputs": {
                "drvs": {
                    "00000000000000000000000000000000-rustc-1.94.0.drv": { "outputs": ["out"] }
                },
                "srcs": ["00000000000000000000000000000000-source"]
            }
        });
        let after_json = serde_json::json!({
            "platform": "x86_64-linux",
            "builder": "/nix/store/00000000000000000000000000000000-bash/bin/bash",
            "args": ["-e", "builder.sh", "--strict"],
            "env": {
                "name": "app-1.0",
                "out": "/nix/store/11111111111111111111111111111111-app-1.0",
                "NIX_CFLAGS_COMPILE": "-O3",
                "NEW_FLAG": "yes"
            },
            "inputs": {
                "drvs": {
                    "11111111111111111111111111111111-rustc-1.95.0.drv": { "outputs": ["out"] },
                    "22222222222222222222222222222222-pkg-config-0.29.drv": { "outputs": ["out"] }
                },
                "srcs": ["11111111111111111111111111111111-source"]
            }
        });

        let before = DrvSnapshot::from_nix_json(
            "/nix/store/00000000000000000000000000000000-app-1.0.drv",
            &before_json,
        )
        .unwrap();
        let after = DrvSnapshot::from_nix_json(
            "/nix/store/11111111111111111111111111111111-app-1.0.drv",
            &after_json,
        )
        .unwrap();

        let diff = DrvDiff::between(&before, &after);
        assert!(!diff.builder_changed);
        assert!(diff.args_changed);
        // `out` noise is filtered; 3 real env changes remain.
        assert_eq!(diff.env_changes.len(), 3);
        let cflags = diff
            .env_changes
            .iter()
            .find(|c| c.key == "NIX_CFLAGS_COMPILE")
            .unwrap();
        assert_eq!(cflags.old_value.as_deref(), Some("-O2"));
        assert_eq!(cflags.new_value.as_deref(), Some("-O3"));

        let rustc = diff
            .input_drv_changes
            .iter()
            .find(|c| c.name == "rustc")
            .unwrap();
        assert_eq!(rustc.old_version.as_deref(), Some("1.94.0"));
        assert_eq!(rustc.new_version.as_deref(), Some("1.95.0"));
        assert!(
            diff.input_drv_changes
                .iter()
                .any(|c| c.name == "pkg-config" && c.kind == DrvChangeKind::Added)
        );
        assert_eq!(diff.added_srcs.len(), 1);
        assert_eq!(diff.removed_srcs.len(), 1);
    }
}
