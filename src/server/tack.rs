//! A static read of a Tack pinset: `.tack/pins.toml` and `.tack/pins.lock.json`.
//!
//! Nothing is evaluated or fetched. Both [`parse_pins_toml`] and [`parse_pins_lock`] are pure
//! functions that take time near-linear in their input and report non-fatal schema issues as
//! human-readable problems beside the parsed data.

use std::collections::{BTreeMap, HashSet};

use anyhow::{bail, ensure};
use serde_json::{Map as JsonMap, Value as JsonValue};
use shelter_proto::ids::is_lower_hex;
use toml::Value as TomlValue;

/// Names reserved by Tack's lockfile and Nix resolver.
const RESERVED_NAMES: &[&str] = &["_meta", "_patched", "_nested", "$declared"];

/// Combined static view of `.tack/pins.toml` and `.tack/pins.lock.json`.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TackView {
    /// `.tack/pins.toml`, when present and syntactically valid TOML.
    pub config: Option<TackConfig>,
    /// `.tack/pins.lock.json`, when present and valid JSON object.
    pub lock: Option<TackLock>,
}

/// The declarative configuration from `.tack/pins.toml`.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TackConfig {
    /// Default pin type from `[tack].type` (`flake`, `fetch`, or `fixed`; defaults to `flake`).
    pub default_type: String,
    /// Default fetch mode from `[tack].fetch_mode` (`eval` or `build`; defaults to `eval`).
    pub fetch_mode: String,
    /// Whether downstream Tack instances can override pins (`[tack].recomposable`).
    pub recomposable: bool,
    /// User-defined URL schemes from `[shorturls]`.
    pub shorturls: Vec<TackKeyValue>,
    /// Treewide follow rules from `[all_follow]`.
    pub all_follow: Vec<TackAllFollow>,
    /// Global omitted input names from `[omit_inputs].names`.
    pub omit_inputs: Vec<String>,
    /// Signer names defined under `[signers]`.
    pub signers: Vec<String>,
    /// Named groups declared under `[groups.*]` or via nested `[inputs.<group>.*]` tables.
    pub groups: Vec<String>,
    /// Declared inputs (flat and nested inside groups), sorted by name.
    pub inputs: Vec<TackInput>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TackKeyValue {
    pub key: String,
    pub value: String,
}

/// One rule from `[all_follow]`: every input matching `aliases` follows `target`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TackAllFollow {
    pub target: String,
    pub aliases: Vec<String>,
}

/// One declared input from `[inputs.<name>]` or `[inputs.<group>.<name>]`.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TackInput {
    pub name: String,
    /// Source URL (or shorturl). `None` for a top-level follow (`follows = "other/pin"`).
    pub url: Option<String>,
    /// Effective pin type: `flake`, `fetch`, or `fixed`.
    pub pin_type: String,
    /// Group name, from `group = "..."` or nested `[inputs.<group>.<name>]`.
    pub group: Option<String>,
    /// For a top-level follow (`follows = "a/b"`), the target path it points to.
    pub top_follows: Option<String>,
    /// Per-input `follows = { child = "target" }` overrides.
    pub follows: Vec<TackKeyValue>,
    /// `dir` subdirectory when set.
    pub dir: Option<String>,
    /// `tag` version template when set.
    pub tag: Option<String>,
    /// Whether `submodules = true` is set.
    pub submodules: bool,
    /// `frozen = true` (stored as `"true"`) or a pinned commit rev when frozen.
    pub frozen: Option<String>,
    /// Signer names required to sign commits for this pin.
    pub signers: Vec<String>,
    /// Patch sources configured for this pin.
    pub patches: Vec<String>,
    /// Canonical `owner/name` when this input targets a project hosted on this Shelter server.
    pub shelter_project: Option<String>,
}

/// The resolved lockfile from `.tack/pins.lock.json`.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TackLock {
    /// Original declared URLs recorded in `$declared`.
    pub declared: Vec<TackKeyValue>,
    /// Locked pin entries, sorted by name.
    pub entries: Vec<TackLockEntry>,
}

/// One locked entry in `.tack/pins.lock.json`.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TackLockEntry {
    pub name: String,
    /// The `type` field: `github`, `gitlab`, `git`, `tarball`, `fixed`, `indirect`, `path`, …
    pub kind: Option<String>,
    pub owner: Option<String>,
    pub repo: Option<String>,
    pub host: Option<String>,
    pub url: Option<String>,
    pub rev: Option<String>,
    /// The `ref` attribute: a branch or tag.
    pub ref_name: Option<String>,
    pub nar_hash: Option<String>,
    /// Used by `fixed` pins.
    pub sha256: Option<String>,
    /// Seconds since the Unix epoch.
    pub last_modified: Option<i64>,
    pub public: bool,
    pub submodules: bool,
    pub tag: Option<String>,
    pub version: Option<String>,
    /// Signer name from `signedBy.signer`, when verified.
    pub signed_by: Option<String>,
    /// Whether Tack recorded a `patched` tree alongside this entry.
    pub patched: bool,
    /// Other scalar/JSON attributes (`path`, `id`, `unpack`, `dir`, …).
    pub attrs: Vec<TackKeyValue>,
}

const MAX_SHORTURLS: usize = 64;

/// About how much memory a copy of `value` takes: an empty string or table takes some, too.
fn weight(value: &TomlValue) -> usize {
    32 + match value {
        TomlValue::String(text) => text.len(),
        TomlValue::Array(items) => items.iter().map(weight).sum(),
        TomlValue::Table(table) => weight_of(table),
        _ => 0,
    }
}

fn weight_of(table: &toml::Table) -> usize {
    table
        .iter()
        .map(|(name, value)| name.len() + weight(value))
        .sum()
}

/// Parses `.tack/pins.toml`. Syntactically invalid TOML is an error; per-field schema issues are
/// returned in `problems` alongside the rest of the parsed configuration.
pub fn parse_pins_toml(text: &str) -> Result<(TackConfig, Vec<String>), String> {
    let root = shelter_proto::toml_text::parse(text)?;
    let mut problems = Vec::new();
    let mut config = TackConfig {
        default_type: "flake".to_owned(),
        fetch_mode: "eval".to_owned(),
        ..TackConfig::default()
    };

    if let Some(tack_item) = root.get("tack") {
        if let Some(tack) = tack_item.as_table() {
            if let Some(pin_type) = tack.get("type") {
                match pin_type.as_str() {
                    Some(kind @ ("flake" | "fetch" | "fixed")) => {
                        config.default_type = kind.to_owned();
                    }
                    Some(other) => problems.push(format!(
                        "[tack].type has unknown value {other:?} (expected flake, fetch, or fixed)"
                    )),
                    None => problems.push("[tack].type must be a string".to_owned()),
                }
            }
            if let Some(mode) = tack.get("fetch_mode") {
                match mode.as_str() {
                    Some(mode @ ("eval" | "build")) => config.fetch_mode = mode.to_owned(),
                    Some(other) => problems.push(format!(
                        "[tack].fetch_mode has unknown value {other:?} (expected eval or build)"
                    )),
                    None => problems.push("[tack].fetch_mode must be a string".to_owned()),
                }
            }
            if let Some(recomposable) = tack.get("recomposable") {
                match recomposable.as_bool() {
                    Some(flag) => config.recomposable = flag,
                    None => problems.push("[tack].recomposable must be a boolean".to_owned()),
                }
            }
        } else {
            problems.push("[tack] must be a table".to_owned());
        }
    }

    if let Some(shorturls) = root.get("shorturls") {
        if let Some(table) = shorturls.as_table() {
            // Each input looks for its own among them.
            if table.len() > MAX_SHORTURLS {
                return Err(format!("has more than {MAX_SHORTURLS} shorturls"));
            }
            for (key, value) in table {
                match value.as_str() {
                    Some(template) => config.shorturls.push(TackKeyValue {
                        key: key.clone(),
                        value: template.to_owned(),
                    }),
                    None => problems.push(format!("shorturl {key:?} must be a string")),
                }
            }
        } else {
            problems.push("[shorturls] must be a table".to_owned());
        }
    }

    if let Some(all_follow) = root.get("all_follow") {
        if let Some(table) = all_follow.as_table() {
            for (key, value) in table {
                match value {
                    TomlValue::String(target) => config.all_follow.push(TackAllFollow {
                        target: target.clone(),
                        aliases: vec![key.clone()],
                    }),
                    TomlValue::Array(items) => {
                        let mut aliases = Vec::with_capacity(items.len());
                        let mut ok = true;
                        for item in items {
                            if let Some(alias) = item.as_str() {
                                aliases.push(alias.to_owned());
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            config.all_follow.push(TackAllFollow {
                                target: key.clone(),
                                aliases,
                            });
                        } else {
                            problems.push(format!(
                                "[all_follow].{key} array must contain only strings"
                            ));
                        }
                    }
                    _ => problems.push(format!(
                        "[all_follow].{key} must be a string or an array of strings"
                    )),
                }
            }
        } else {
            problems.push("[all_follow] must be a table".to_owned());
        }
    }

    if let Some(omit) = root.get("omit_inputs") {
        if let Some(table) = omit.as_table() {
            if let Some(names) = table.get("names") {
                config.omit_inputs = string_list(names, "[omit_inputs].names", &mut problems);
            }
        } else {
            problems.push("[omit_inputs] must be a table".to_owned());
        }
    }

    if let Some(signers) = root.get("signers") {
        if let Some(table) = signers.as_table() {
            config.signers = table.keys().cloned().collect();
        } else {
            problems.push("[signers] must be a table".to_owned());
        }
    }

    let mut group_defaults: BTreeMap<String, &toml::map::Map<String, TomlValue>> = BTreeMap::new();
    let mut group_names: HashSet<String> = HashSet::new();
    if let Some(groups) = root.get("groups") {
        if let Some(table) = groups.as_table() {
            for (name, value) in table {
                if let Some(defaults) = value.as_table() {
                    group_defaults.insert(name.clone(), defaults);
                    group_names.insert(name.clone());
                } else {
                    problems.push(format!("[groups.{name}] must be a table"));
                }
            }
        } else {
            problems.push("[groups] must be a table".to_owned());
        }
    }

    // Each input of a group gets its name and defaults, which can be as long as the file.
    let sizes: BTreeMap<&str, usize> = (group_defaults.iter())
        .map(|(name, defaults)| (name.as_str(), weight_of(defaults)))
        .collect();
    let mut left = text.len().saturating_mul(4).saturating_add(64 << 10);
    let mut inherit = |group: Option<&str>| {
        let Some(group) = group else { return Ok(()) };
        let size = group.len() + sizes.get(group).copied().unwrap_or_default();
        left =
            (left.checked_sub(size)).ok_or("has too many inputs in groups with long defaults")?;
        Ok::<_, String>(())
    };

    let mut seen_inputs: HashSet<String> = HashSet::new();
    if let Some(inputs_item) = root.get("inputs") {
        if let Some(inputs_table) = inputs_item.as_table() {
            for (name, entry) in inputs_table {
                let Some(table) = entry.as_table() else {
                    problems.push(format!("input {name:?} must be a table"));
                    continue;
                };
                if is_nested_group(table) {
                    group_names.insert(name.clone());
                    for (pin_name, pin_value) in table {
                        inherit(Some(name))?;
                        let Some(pin_table) = pin_value.as_table() else {
                            problems.push(format!(
                                "input {pin_name:?} in group {name:?} must be a table"
                            ));
                            continue;
                        };
                        if pin_table.contains_key("group") {
                            problems.push(format!(
                                "input {pin_name:?} sits under [inputs.{name}], so it cannot also set group"
                            ));
                        }
                        if let Some(input) = parse_input(
                            pin_name,
                            pin_table,
                            Some(name.as_str()),
                            group_defaults.get(name.as_str()).copied(),
                            &config.default_type,
                            &mut seen_inputs,
                            &mut problems,
                        ) {
                            config.inputs.push(input);
                        }
                    }
                } else {
                    let explicit_group = table
                        .get("group")
                        .and_then(TomlValue::as_str)
                        .map(str::to_owned);
                    inherit(explicit_group.as_deref())?;
                    if let Some(group) = &explicit_group {
                        group_names.insert(group.clone());
                    }
                    let defaults = explicit_group
                        .as_deref()
                        .and_then(|group| group_defaults.get(group).copied());
                    if let Some(input) = parse_input(
                        name,
                        table,
                        explicit_group.as_deref(),
                        defaults,
                        &config.default_type,
                        &mut seen_inputs,
                        &mut problems,
                    ) {
                        config.inputs.push(input);
                    }
                }
            }
        } else {
            problems.push("[inputs] must be a table".to_owned());
        }
    }

    let mut groups: Vec<String> = group_names.into_iter().collect();
    groups.sort();
    config.groups = groups;
    config.inputs.sort_by(|a, b| a.name.cmp(&b.name));

    Ok((config, problems))
}

/// Matches Tack's own `isPinGroup` rule from `.tack/default.nix`: a table under `[inputs]` with
/// no `url` key whose entries are all tables and at least one of them sets `url`.
fn is_nested_group(table: &toml::map::Map<String, TomlValue>) -> bool {
    !table.contains_key("url")
        && !table.is_empty()
        && table.values().all(TomlValue::is_table)
        && table.values().any(|entry| {
            entry
                .as_table()
                .is_some_and(|inner| inner.contains_key("url"))
        })
}

fn parse_input(
    name: &str,
    table: &toml::map::Map<String, TomlValue>,
    group: Option<&str>,
    defaults: Option<&toml::map::Map<String, TomlValue>>,
    default_type: &str,
    seen: &mut HashSet<String>,
    problems: &mut Vec<String>,
) -> Option<TackInput> {
    if RESERVED_NAMES.contains(&name) {
        problems.push(format!("input name {name:?} is reserved by tack"));
        return None;
    }
    if !seen.insert(name.to_owned()) {
        problems.push(format!("input {name:?} is defined more than once"));
        return None;
    }

    let get = |key: &str| table.get(key).or_else(|| defaults.and_then(|d| d.get(key)));

    // Top-level follow: `[inputs.foo]` with `follows = "bar/baz"` and no `url`.
    if let Some(TomlValue::String(target)) = table.get("follows") {
        if table.len() > 1 {
            problems.push(format!(
                "top-level follow input {name:?} cannot set attributes other than follows"
            ));
        }
        return Some(TackInput {
            name: name.to_owned(),
            pin_type: default_type.to_owned(),
            group: group.map(str::to_owned),
            top_follows: Some(target.clone()),
            ..TackInput::default()
        });
    }

    let url = match table.get("url") {
        Some(TomlValue::String(url)) => Some(url.clone()),
        Some(_) => {
            problems.push(format!("input {name:?}: url must be a string"));
            None
        }
        None => {
            problems.push(format!("input {name:?} has no url"));
            None
        }
    };

    let pin_type = match (get("type"), get("flake")) {
        (Some(TomlValue::String(kind)), _) => kind.clone(),
        (Some(_), _) => {
            problems.push(format!("input {name:?}: type must be a string"));
            default_type.to_owned()
        }
        (None, Some(TomlValue::Boolean(false))) => "fetch".to_owned(),
        (None, Some(TomlValue::Boolean(true)) | None) => default_type.to_owned(),
        (None, Some(_)) => {
            problems.push(format!("input {name:?}: flake must be a boolean"));
            default_type.to_owned()
        }
    };

    let mut follows = Vec::new();
    if let Some(follows_val) = get("follows") {
        if let Some(map) = follows_val.as_table() {
            for (child, target) in map {
                if let Some(target) = target.as_str() {
                    follows.push(TackKeyValue {
                        key: child.clone(),
                        value: target.to_owned(),
                    });
                } else {
                    problems.push(format!("input {name:?}: follows.{child} must be a string"));
                }
            }
        } else {
            problems.push(format!("input {name:?}: follows must be a table"));
        }
    }

    let dir = get("dir").and_then(|v| match v.as_str() {
        Some(s) => Some(s.to_owned()),
        None => {
            problems.push(format!("input {name:?}: dir must be a string"));
            None
        }
    });

    let tag = get("tag").and_then(|v| match v.as_str() {
        Some(s) => Some(s.to_owned()),
        None => {
            problems.push(format!("input {name:?}: tag must be a string"));
            None
        }
    });

    let submodules = match get("submodules") {
        Some(TomlValue::Boolean(b)) => *b,
        Some(_) => {
            problems.push(format!("input {name:?}: submodules must be a boolean"));
            false
        }
        None => false,
    };

    let frozen = match table.get("frozen") {
        Some(TomlValue::Boolean(true)) => Some("true".to_owned()),
        Some(TomlValue::Boolean(false)) | None => None,
        Some(TomlValue::String(rev)) => Some(rev.clone()),
        Some(_) => {
            problems.push(format!(
                "input {name:?}: frozen must be a boolean or commit rev"
            ));
            None
        }
    };

    let signers = get("signers")
        .map(|v| string_list(v, &format!("input {name:?}: signers"), problems))
        .unwrap_or_default();
    let patches = get("patches")
        .map(|v| string_list(v, &format!("input {name:?}: patches"), problems))
        .unwrap_or_default();

    Some(TackInput {
        name: name.to_owned(),
        url,
        pin_type,
        group: group.map(str::to_owned),
        top_follows: None,
        follows,
        dir,
        tag,
        submodules,
        frozen,
        signers,
        patches,
        shelter_project: None,
    })
}

fn string_list(value: &TomlValue, context: &str, problems: &mut Vec<String>) -> Vec<String> {
    let Some(array) = value.as_array() else {
        problems.push(format!("{context} must be an array of strings"));
        return Vec::new();
    };
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        if let Some(text) = item.as_str() {
            out.push(text.to_owned());
        } else {
            problems.push(format!("{context} must contain only strings"));
            break;
        }
    }
    out
}

/// Parses `.tack/pins.lock.json`. Non-JSON or a non-object root is an error; individual malformed
/// entries are reported in `problems` alongside the valid entries.
pub fn parse_pins_lock(text: &str) -> Result<(TackLock, Vec<String>), String> {
    let json: JsonValue =
        serde_json::from_str(text).map_err(|err| format!("is not valid JSON: {err}"))?;
    let object = json.as_object().ok_or("is not a JSON object")?;
    let mut lock = TackLock::default();
    let mut problems = Vec::new();

    for (name, value) in object {
        if name == "$declared" {
            if let Some(map) = value.as_object() {
                for (pin, url) in map {
                    if let Some(url) = url.as_str() {
                        lock.declared.push(TackKeyValue {
                            key: pin.clone(),
                            value: url.to_owned(),
                        });
                    } else {
                        problems.push(format!("$declared.{pin} is not a string"));
                    }
                }
            } else {
                problems.push("$declared is not a JSON object".to_owned());
            }
            continue;
        }

        let Some(entry_obj) = value.as_object() else {
            problems.push(format!("lock entry {name:?} is not a JSON object"));
            continue;
        };
        lock.entries.push(parse_lock_entry(name, entry_obj));
    }

    lock.declared.sort_by(|a, b| a.key.cmp(&b.key));
    lock.entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((lock, problems))
}

fn parse_lock_entry(name: &str, object: &JsonMap<String, JsonValue>) -> TackLockEntry {
    let mut entry = TackLockEntry {
        name: name.to_owned(),
        ..TackLockEntry::default()
    };
    let mut attrs: BTreeMap<String, String> = BTreeMap::new();

    for (key, value) in object {
        match key.as_str() {
            "type" if value.is_string() => entry.kind = value.as_str().map(str::to_owned),
            "owner" if value.is_string() => entry.owner = value.as_str().map(str::to_owned),
            "repo" if value.is_string() => entry.repo = value.as_str().map(str::to_owned),
            "host" if value.is_string() => entry.host = value.as_str().map(str::to_owned),
            "url" if value.is_string() => entry.url = value.as_str().map(str::to_owned),
            "rev" if value.is_string() => entry.rev = value.as_str().map(str::to_owned),
            "ref" if value.is_string() => entry.ref_name = value.as_str().map(str::to_owned),
            "narHash" if value.is_string() => entry.nar_hash = value.as_str().map(str::to_owned),
            "sha256" if value.is_string() => entry.sha256 = value.as_str().map(str::to_owned),
            "lastModified" if value.as_i64().is_some() => entry.last_modified = value.as_i64(),
            "public" if value.is_boolean() => entry.public = value.as_bool().unwrap_or(false),
            "submodules" if value.is_boolean() => {
                entry.submodules = value.as_bool().unwrap_or(false);
            }
            "tag" if value.is_string() => entry.tag = value.as_str().map(str::to_owned),
            "version" if value.is_string() => entry.version = value.as_str().map(str::to_owned),
            "signedBy" => {
                if let Some(signer) = value.get("signer").and_then(JsonValue::as_str) {
                    entry.signed_by = Some(signer.to_owned());
                }
            }
            "patched" => {
                entry.patched = value.is_object();
            }
            "archive" => {
                // Internal build-time fetch cache hint; omitted from extra attrs.
            }
            other => {
                let rendered = match value {
                    JsonValue::String(text) => text.clone(),
                    other => other.to_string(),
                };
                attrs.insert(other.to_owned(), rendered);
            }
        }
    }

    entry.attrs = attrs
        .into_iter()
        .map(|(key, value)| TackKeyValue { key, value })
        .collect();
    entry
}

/// Longest URL that a short one may expand to, and most templates that it may use on the way: each
/// can have the path several times, which doubles the URL again and again.
const MAX_EXPANDED_URL: usize = 8192;
const MAX_EXPANSIONS: usize = 16;

/// Expands a Tack URL using `[shorturls]` templates (`scheme:rest` -> `template.replace("{path}", rest)`),
/// detecting cycles and normalizing trailing Git ref segments (`git+https://host/o/r/ref` -> `?ref=ref`)
/// to match Tack's own `ShortUrls::expand`.
pub fn expand_shorturl(url: &str, shorturls: &[TackKeyValue]) -> Result<String, String> {
    let mut expanded = url.to_owned();
    let mut chain: Vec<&str> = Vec::new();
    while let Some((scheme, rest)) = expanded.split_once(':') {
        let found = shorturls.iter().find(|entry| entry.key == scheme);
        let Some((name, template)) = found.map(|it| (it.key.as_str(), it.value.as_str())) else {
            break;
        };
        if chain.contains(&name) {
            chain.push(name);
            return Err(format!(
                "shorturl cycle {} while expanding '{url}'",
                chain.join(" -> ")
            ));
        }
        chain.push(name);
        if chain.len() > MAX_EXPANSIONS || template.len() > MAX_EXPANDED_URL {
            return Err("shorturls expand to too long a URL".to_owned());
        }
        let paths = template.matches("{path}").count();
        let len = paths
            .saturating_mul(rest.len())
            .saturating_add(template.len());
        if len > MAX_EXPANDED_URL {
            return Err("shorturls expand to too long a URL".to_owned());
        }
        expanded = template.replace("{path}", rest);
    }
    if !chain.is_empty() {
        Ok(normalize_git_ref(&expanded))
    } else {
        Ok(expanded)
    }
}

fn normalize_git_ref(url: &str) -> String {
    if !url.starts_with("git+") || url.contains('?') {
        return url.to_owned();
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.len() < 4 {
        return url.to_owned();
    }
    let (base, reff) = segs.split_at(segs.len() - 1);
    format!("{scheme}://{}?ref={}", base.join("/"), reff[0])
}

/// Extracts `owner/name` when `url` refers to a project hosted on `origin` (with optional `git+`
/// prefix, `.git` suffix, query parameters, or fragment). Returns `None` for other origins or
/// non-project paths.
pub fn shelter_project_from_url(url: &str, origin: &str) -> Option<String> {
    let origin = origin.trim().trim_end_matches('/');
    if origin.is_empty() {
        return None;
    }
    let bare = url.strip_prefix("git+").unwrap_or(url);
    let bare = bare.split(['?', '#']).next().unwrap_or(bare);
    let rest = bare.strip_prefix(origin)?;
    let rest = rest.strip_prefix('/')?;
    let rest = rest.trim_end_matches('/');
    let mut segments = rest.split('/');
    let owner = segments.next()?;
    let raw_name = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let name = raw_name.strip_suffix(".git").unwrap_or(raw_name);
    if !valid_project_segment(owner) || !valid_project_segment(name) {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

fn valid_project_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment.len() <= 100
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Annotates every input in `view.config` that points to a project hosted on `origin` (whether
/// declared via a `[shorturls]` alias, direct Git URL, or locked URL).
pub fn resolve_shelter_projects(view: &mut TackView, origin: &str) {
    let origin = origin.trim().trim_end_matches('/');
    if origin.is_empty() {
        return;
    }
    let lock_urls: BTreeMap<String, String> = view
        .lock
        .as_ref()
        .map(|lock| {
            lock.entries
                .iter()
                .filter_map(|entry| Some((entry.name.clone(), entry.url.clone()?)))
                .collect()
        })
        .unwrap_or_default();
    let Some(config) = view.config.as_mut() else {
        return;
    };
    let shorturls = config.shorturls.clone();
    for input in &mut config.inputs {
        if input.top_follows.is_some() {
            input.shelter_project = None;
            continue;
        }
        let from_declared = input
            .url
            .as_deref()
            .and_then(|url| expand_shorturl(url, &shorturls).ok())
            .and_then(|expanded| shelter_project_from_url(&expanded, origin));
        let from_lock = lock_urls
            .get(&input.name)
            .and_then(|url| shelter_project_from_url(url, origin));
        input.shelter_project = from_declared.or(from_lock);
    }
}

/// Returns the sorted Tack pin names in `view` that directly target `project_path` (`owner/name`)
/// hosted on `origin`, skipping top-level `follows` pins so lock rewrites never break `follows`.
pub fn matching_shelter_pins(view: &TackView, origin: &str, project_path: &str) -> Vec<String> {
    let mut resolved = view.clone();
    resolve_shelter_projects(&mut resolved, origin);
    let mut matches: Vec<String> = resolved
        .config
        .as_ref()
        .map(|config| {
            config
                .inputs
                .iter()
                .filter(|input| {
                    input.top_follows.is_none()
                        && input.shelter_project.as_deref() == Some(project_path)
                })
                .map(|input| input.name.clone())
                .collect()
        })
        .unwrap_or_default();
    if matches.is_empty()
        && let Some(lock) = &view.lock
    {
        for entry in &lock.entries {
            if entry
                .url
                .as_deref()
                .and_then(|url| shelter_project_from_url(url, origin))
                .as_deref()
                == Some(project_path)
            {
                matches.push(entry.name.clone());
            }
        }
    }
    matches.sort();
    matches.dedup();
    matches
}

/// A host-validated replacement for one pin entry in `.tack/pins.lock.json` (used for combined
/// checks and post-merge lock updates without booting a Nix VM to run `nix flake lock`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TackLockOverride {
    pub pin_name: String,
    pub rev: String,
    pub nar_hash: String,
    pub last_modified: i64,
    /// Optional replacement `url`; keeps the existing entry's `url` when `None`.
    pub url: Option<String>,
    /// Optional replacement `ref`; keeps the existing entry's `ref` when `None`.
    pub ref_name: Option<String>,
}

/// Rewrites only the specified entries in `.tack/pins.lock.json` on the host, verifying that
/// `$declared` and every untouched pin entry remain identical and refusing entries whose tree
/// can differ from a plain exported commit (`submodules`, `lfs`, or `patched`).
pub fn rewrite_pins_lock(
    raw_lock_json: &str,
    overrides: &[TackLockOverride],
) -> anyhow::Result<String> {
    let original: JsonValue = serde_json::from_str(raw_lock_json)
        .map_err(|err| anyhow::anyhow!("invalid JSON: {err}"))?;
    let Some(orig_root) = original.as_object() else {
        bail!(".tack/pins.lock.json is not a JSON object");
    };
    let mut updated = orig_root.clone();
    let mut touched = HashSet::with_capacity(overrides.len());

    for ov in overrides {
        ensure!(
            !RESERVED_NAMES.contains(&ov.pin_name.as_str()),
            "cannot override reserved lock key {:?}",
            ov.pin_name
        );
        ensure!(
            touched.insert(ov.pin_name.as_str()),
            "duplicate override for Tack pin {:?}",
            ov.pin_name
        );
        ensure!(
            ov.rev.len() == 40 && is_lower_hex(&ov.rev),
            "override for {:?} has an invalid commit revision",
            ov.pin_name
        );
        ensure!(
            valid_padded_sri_sha256(&ov.nar_hash),
            "override for {:?} has an invalid SRI SHA-256 narHash",
            ov.pin_name
        );
        ensure!(
            ov.last_modified >= 0,
            "override for {:?} has a negative lastModified timestamp",
            ov.pin_name
        );

        let Some(entry_val) = updated.get_mut(&ov.pin_name) else {
            bail!("Tack lock file has no entry for pin {:?}", ov.pin_name);
        };
        let Some(entry) = entry_val.as_object_mut() else {
            bail!("Tack lock entry for {:?} is not a JSON object", ov.pin_name);
        };
        if entry.get("submodules").and_then(JsonValue::as_bool) == Some(true) {
            bail!(
                "Tack pin {:?} uses git submodules and cannot be overridden safely",
                ov.pin_name
            );
        }
        if entry.get("lfs").and_then(JsonValue::as_bool) == Some(true) {
            bail!(
                "Tack pin {:?} uses Git LFS and cannot be overridden safely",
                ov.pin_name
            );
        }
        if entry.contains_key("patched") {
            bail!(
                "Tack pin {:?} carries local patches and cannot be overridden safely",
                ov.pin_name
            );
        }
        let kind = entry.get("type").and_then(JsonValue::as_str).unwrap_or("");
        ensure!(
            kind == "git",
            "Tack pin {:?} has type {kind:?}; only git pins can be rewritten for Shelter combined checks",
            ov.pin_name
        );

        entry.insert("rev".to_owned(), JsonValue::String(ov.rev.clone()));
        entry.insert("narHash".to_owned(), JsonValue::String(ov.nar_hash.clone()));
        entry.insert(
            "lastModified".to_owned(),
            JsonValue::Number(ov.last_modified.into()),
        );
        if let Some(url) = &ov.url {
            entry.insert("url".to_owned(), JsonValue::String(url.clone()));
        }
        if let Some(ref_name) = &ov.ref_name {
            entry.insert("ref".to_owned(), JsonValue::String(ref_name.clone()));
        }
        // Clear any stale signature metadata or archive cache hints for the old commit.
        entry.remove("signedBy");
        entry.remove("archive");
    }

    verify_lock_rewrite(orig_root, &updated, &touched)?;
    serde_json::to_string_pretty(&JsonValue::Object(updated))
        .map_err(|err| anyhow::anyhow!("failed to serialize rewritten pins.lock.json: {err}"))
}

fn verify_lock_rewrite(
    before: &JsonMap<String, JsonValue>,
    after: &JsonMap<String, JsonValue>,
    allowed: &HashSet<&str>,
) -> anyhow::Result<()> {
    ensure!(
        before.len() == after.len(),
        "rewritten lock changed top-level key count"
    );
    for (key, before_val) in before {
        let Some(after_val) = after.get(key) else {
            bail!("rewritten lock dropped key {key:?}");
        };
        if !allowed.contains(key.as_str()) {
            ensure!(
                before_val == after_val,
                "rewritten lock unexpectedly modified key {key:?}"
            );
        }
    }
    Ok(())
}

fn valid_padded_sri_sha256(hash: &str) -> bool {
    let Some(body) = hash.strip_prefix("sha256-") else {
        return false;
    };
    body.len() == 44
        && body.ends_with('=')
        && body[..43]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_tack_pins_toml_and_lock() {
        let toml = r#"
[tack]
recomposable = true

[shorturls]
gh = "github:{path}"

[all_follow]
nixpkgs = ["nixpkgs-unstable", "nixpkgs-stable"]
systems = "systems"

[groups.desktop]
follows = { nixpkgs = "nixpkgs" }
signers = ["alice"]

[signers]
alice = "ssh-ed25519 AAAA"

[inputs.nixpkgs]
url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst"

[inputs.fenix]
follows = { nixpkgs = "nixpkgs" }
url = "github:nix-community/fenix"

[inputs.desktop.niri]
url = "gh:niri-wm/niri"
tag = "v{version}"

[inputs.hyprlang]
follows = "niri/hyprlang"
"#;
        let (config, problems) = parse_pins_toml(toml).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(config.recomposable);
        assert_eq!(config.default_type, "flake");
        assert_eq!(config.fetch_mode, "eval");
        assert_eq!(config.groups, ["desktop"]);
        assert_eq!(config.signers, ["alice"]);
        assert_eq!(config.shorturls.len(), 1);
        assert_eq!(config.all_follow.len(), 2);

        let by_name: BTreeMap<&str, &TackInput> = config
            .inputs
            .iter()
            .map(|input| (input.name.as_str(), input))
            .collect();
        assert_eq!(by_name["niri"].group.as_deref(), Some("desktop"));
        assert_eq!(by_name["niri"].signers, ["alice"]);
        assert_eq!(by_name["niri"].follows[0].key, "nixpkgs");
        assert_eq!(by_name["niri"].tag.as_deref(), Some("v{version}"));
        assert_eq!(
            by_name["hyprlang"].top_follows.as_deref(),
            Some("niri/hyprlang")
        );
        assert!(by_name["hyprlang"].url.is_none());

        let lock_json = r#"{
          "$declared": {
            "fenix": "github:nix-community/fenix",
            "nixpkgs": "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst"
          },
          "fenix": {
            "type": "github",
            "owner": "nix-community",
            "repo": "fenix",
            "rev": "2fc69d738d83bb152abe53341709d49952ab45d5",
            "narHash": "sha256-JqUYy8/hjsHZw/HnCyY3TcjUrsUdadkoZ2YZ3ap54ZA=",
            "lastModified": 1797864182,
            "public": true,
            "signedBy": { "signer": "alice", "since": "abc" }
          },
          "nixpkgs": {
            "type": "tarball",
            "url": "https://releases.nixos.org/nixpkgs/nixpkgs-27.05/nixexprs.tar.zst",
            "rev": "1e69be93f90631933f1b6cb823bc985c152d2575",
            "narHash": "sha256-TqYGLvvevR9E1EF4SG3Juq2yTNZ3bhzbSDR5BchNoX4=",
            "lastModified": 1797493581
          }
        }"#;
        let (lock, lock_problems) = parse_pins_lock(lock_json).unwrap();
        assert!(lock_problems.is_empty(), "{lock_problems:?}");
        assert_eq!(lock.declared.len(), 2);
        assert_eq!(lock.entries.len(), 2);
        assert_eq!(lock.entries[0].name, "fenix");
        assert!(lock.entries[0].public);
        assert_eq!(lock.entries[0].signed_by.as_deref(), Some("alice"));
        assert_eq!(lock.entries[1].kind.as_deref(), Some("tarball"));
    }

    #[test]
    fn reports_reserved_and_duplicate_pins_as_problems() {
        let toml = r#"
[inputs._meta]
url = "github:a/b"

[inputs.dup]
url = "github:a/b"

[inputs.grp.dup]
url = "github:c/d"
group = "grp"
"#;
        let (config, problems) = parse_pins_toml(toml).unwrap();
        assert_eq!(config.inputs.len(), 1);
        assert_eq!(config.inputs[0].name, "dup");
        assert!(problems.iter().any(|p| p.contains("reserved")));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("defined more than once"))
        );
        assert!(problems.iter().any(|p| p.contains("cannot also set group")));
    }

    #[test]
    fn rejects_invalid_syntax_and_non_object_lock() {
        assert!(parse_pins_toml("not = [valid").is_err());
        assert!(parse_pins_lock("[]").is_err());
        assert!(parse_pins_lock("{bad}").is_err());
    }

    #[test]
    fn expands_shorturls_and_matches_shelter_projects() {
        let shorturls = vec![
            TackKeyValue {
                key: "shelter".into(),
                value: "git+https://shelter.example/{path}.git".into(),
            },
            TackKeyValue {
                key: "mine".into(),
                value: "shelter:nea/{path}".into(),
            },
            TackKeyValue {
                key: "loop_a".into(),
                value: "loop_b:{path}".into(),
            },
            TackKeyValue {
                key: "loop_b".into(),
                value: "loop_a:{path}".into(),
            },
        ];
        assert_eq!(
            expand_shorturl("shelter:nea/api", &shorturls).unwrap(),
            "git+https://shelter.example/nea/api.git"
        );
        assert_eq!(
            expand_shorturl("mine:core", &shorturls).unwrap(),
            "git+https://shelter.example/nea/core.git"
        );
        assert_eq!(
            expand_shorturl("shelter:nea/api/main", &shorturls).unwrap(),
            "git+https://shelter.example/nea/api?ref=main.git"
        );
        assert!(
            expand_shorturl("loop_a:foo", &shorturls)
                .unwrap_err()
                .contains("shorturl cycle")
        );

        assert_eq!(
            shelter_project_from_url(
                "git+https://shelter.example/nea/api.git?rev=0123456789abcdef",
                "https://shelter.example/"
            )
            .as_deref(),
            Some("nea/api")
        );
        assert_eq!(
            shelter_project_from_url("https://shelter.example/nea/api", "https://shelter.example")
                .as_deref(),
            Some("nea/api")
        );
        assert_eq!(
            shelter_project_from_url(
                "https://other.example/nea/api.git",
                "https://shelter.example"
            ),
            None
        );
        assert_eq!(
            shelter_project_from_url(
                "https://shelter.example/nea/api/extra",
                "https://shelter.example"
            ),
            None
        );
    }

    #[test]
    fn resolves_and_rewrites_shelter_pins_in_tack_lock() {
        let toml = r#"
[shorturls]
shelter = "git+https://shelter.example/{path}.git"

[inputs.api]
url = "shelter:nea/api"

[inputs.api_alias]
follows = "api"

[inputs.nixpkgs]
url = "github:NixOS/nixpkgs/nixpkgs-unstable"
"#;
        let lock_json = r#"{
  "$declared": {
    "api": "shelter:nea/api",
    "nixpkgs": "github:NixOS/nixpkgs/nixpkgs-unstable"
  },
  "api": {
    "type": "git",
    "url": "https://shelter.example/nea/api.git",
    "ref": "refs/heads/main",
    "rev": "1111111111111111111111111111111111111111",
    "narHash": "sha256-JqUYy8/hjsHZw/HnCyY3TcjUrsUdadkoZ2YZ3ap54ZA=",
    "lastModified": 1700000000,
    "signedBy": { "signer": "alice" }
  },
  "nixpkgs": {
    "type": "github",
    "owner": "NixOS",
    "repo": "nixpkgs",
    "rev": "2222222222222222222222222222222222222222",
    "narHash": "sha256-TqYGLvvevR9E1EF4SG3Juq2yTNZ3bhzbSDR5BchNoX4=",
    "lastModified": 1700000001
  }
}"#;
        let (config, _) = parse_pins_toml(toml).unwrap();
        let (lock, _) = parse_pins_lock(lock_json).unwrap();
        let mut view = TackView {
            config: Some(config),
            lock: Some(lock),
        };
        resolve_shelter_projects(&mut view, "https://shelter.example");
        assert_eq!(
            matching_shelter_pins(&view, "https://shelter.example", "nea/api"),
            vec!["api".to_owned()]
        );

        let rewritten = rewrite_pins_lock(
            lock_json,
            &[TackLockOverride {
                pin_name: "api".into(),
                rev: "3333333333333333333333333333333333333333".into(),
                nar_hash: "sha256-TqYGLvvevR9E1EF4SG3Juq2yTNZ3bhzbSDR5BchNoX4=".into(),
                last_modified: 1700000999,
                url: None,
                ref_name: None,
            }],
        )
        .unwrap();
        let parsed: JsonValue = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(
            parsed["api"]["rev"],
            "3333333333333333333333333333333333333333"
        );
        assert!(parsed["api"].get("signedBy").is_none());
        // Untouched pins and $declared remain identical.
        let orig: JsonValue = serde_json::from_str(lock_json).unwrap();
        assert_eq!(parsed["nixpkgs"], orig["nixpkgs"]);
        assert_eq!(parsed["$declared"], orig["$declared"]);

        // Refuses submodules / patched / non-git / reserved keys.
        let with_submodules =
            lock_json.replace(r#""type": "git","#, r#""type": "git", "submodules": true,"#);
        assert!(
            rewrite_pins_lock(
                &with_submodules,
                &[TackLockOverride {
                    pin_name: "api".into(),
                    rev: "3333333333333333333333333333333333333333".into(),
                    nar_hash: "sha256-TqYGLvvevR9E1EF4SG3Juq2yTNZ3bhzbSDR5BchNoX4=".into(),
                    last_modified: 1700000999,
                    url: None,
                    ref_name: None,
                }]
            )
            .unwrap_err()
            .to_string()
            .contains("submodules")
        );
        assert!(
            rewrite_pins_lock(
                lock_json,
                &[TackLockOverride {
                    pin_name: "$declared".into(),
                    rev: "3333333333333333333333333333333333333333".into(),
                    nar_hash: "sha256-TqYGLvvevR9E1EF4SG3Juq2yTNZ3bhzbSDR5BchNoX4=".into(),
                    last_modified: 1700000999,
                    url: None,
                    ref_name: None,
                }]
            )
            .is_err()
        );
    }

    #[test]
    fn copies_of_defaults_and_short_urls_are_bounded() {
        let started = std::time::Instant::now();
        // Defaults of 500 kB for 10,000 inputs.
        let long = "x".repeat(500_000);
        let inputs: String = (0..10_000)
            .map(|at| format!("[inputs.g.a{at}]\nurl = \"u\"\n"))
            .collect();
        let error =
            parse_pins_toml(&format!("[groups.g]\ndir = \"{long}\"\n{inputs}")).unwrap_err();
        assert!(error.contains("too many inputs"), "{error}");
        let named = inputs.replace("inputs.g", &format!("inputs.{}", "g".repeat(100)));
        assert_eq!(parse_pins_toml(&named).unwrap().0.inputs.len(), 10_000);

        // Each one doubles the URL.
        let doubling: Vec<TackKeyValue> = (0..60)
            .map(|at| TackKeyValue {
                key: format!("s{at}"),
                value: format!("s{}:{{path}}{{path}}", at + 1),
            })
            .collect();
        let error = expand_shorturl("s0:abcdef", &doubling).unwrap_err();
        assert!(error.contains("too long"), "{error}");
        // A template as long as the file, for many inputs.
        let long = [TackKeyValue {
            key: "s".into(),
            value: "x".repeat(1_000_000),
        }];
        for _ in 0..100_000 {
            assert!(expand_shorturl("s:a", &long).is_err());
        }
        // Tables that TOML writes with the names of all above them.
        let empty: String = (0..75_000).map(|at| format!("a{at}={{}}\n")).collect();
        let input = "[inputs.g.x]\nurl = \"u\"\n";
        assert!(
            parse_pins_toml(&format!(
                "[groups.g.{}]\n{empty}{input}",
                "k".repeat(500_000)
            ))
            .is_err()
        );
        let (config, _) =
            parse_pins_toml(&format!("[groups.g.{}]\n{empty}{input}", "k".repeat(200))).unwrap();
        assert_eq!(config.inputs.len(), 1);
        // Many empty defaults for many inputs.
        let empty = "\"\",".repeat(300_000);
        let error = parse_pins_toml(&format!("[groups.g]\nsigners = [{empty}]\n{inputs}"));
        assert!(error.unwrap_err().contains("too many inputs"));
        let many: String = (0..1_000).map(|at| format!("s{at} = \"x\"\n")).collect();
        assert!(parse_pins_toml(&format!("[shorturls]\n{many}")).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
