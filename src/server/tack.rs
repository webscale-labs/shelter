//! A static read of a Tack pinset: `.tack/pins.toml` and `.tack/pins.lock.json`.
//!
//! Nothing is evaluated or fetched. Both [`parse_pins_toml`] and [`parse_pins_lock`] are pure
//! functions that take time near-linear in their input and report non-fatal schema issues as
//! human-readable problems beside the parsed data.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{Map as JsonMap, Value as JsonValue};
use shelter_proto::flake_lock::LockRef;
use shelter_proto::pins::{TACK_RESERVED_NAMES, is_tack_group, match_shelter_git_url};
use toml::Value as TomlValue;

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

impl TackInput {
    /// Why only `tack update` moves this pin, which does more than to lock the newest commit; `None`
    /// if nothing else is to do. Whoever else moves it has to leave it alone.
    pub fn hold(&self) -> Option<String> {
        if !self.signers.is_empty() {
            // The keys are in files of the project and of GPG, and each commit since the last verified
            // one counts.
            return Some(format!(
                "needs a signature of {}, which Shelter can't verify",
                self.signers.join(" or ")
            ));
        }
        if self.frozen.is_some() {
            return Some("frozen".to_owned());
        }
        if let Some(tag) = &self.tag {
            return Some(format!("follows the tags {tag:?}"));
        }
        if !self.patches.is_empty() {
            return Some("has patches".to_owned());
        }
        if self.submodules {
            return Some("has submodules".to_owned());
        }
        if self.pin_type == "fixed" {
            return Some("is a fixed download".to_owned());
        }
        self.top_follows
            .as_ref()
            .map(|target| format!("follows {target}"))
    }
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
    /// `signedBy.signer`: who signed the commit according to the lock file. Shelter does not verify it.
    pub claimed_signer: Option<String>,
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

    if let Some(tack) = section(&root, "tack", &mut problems) {
        let mut choose = |name: &str, known: &[&str], expected: &str, chosen: &mut String| {
            let Some(value) = tack.get(name) else { return };
            match value.as_str() {
                Some(value) if known.contains(&value) => *chosen = value.to_owned(),
                Some(other) => problems.push(format!(
                    "[tack].{name} has unknown value {other:?} (expected {expected})"
                )),
                None => problems.push(format!("[tack].{name} must be a string")),
            }
        };
        choose(
            "type",
            &["flake", "fetch", "fixed"],
            "flake, fetch, or fixed",
            &mut config.default_type,
        );
        choose(
            "fetch_mode",
            &["eval", "build"],
            "eval or build",
            &mut config.fetch_mode,
        );
        let recomposable = tack.get("recomposable");
        config.recomposable = typed(recomposable, TomlValue::as_bool, &mut problems, || {
            "[tack].recomposable must be a boolean".to_owned()
        })
        .unwrap_or_default();
    }

    if let Some(shorturls) = section(&root, "shorturls", &mut problems) {
        // Each input looks for its own among them.
        if shorturls.len() > MAX_SHORTURLS {
            return Err(format!("has more than {MAX_SHORTURLS} shorturls"));
        }
        config.shorturls = key_values(shorturls, &mut problems, |key| {
            format!("shorturl {key:?} must be a string")
        });
    }

    for (key, value) in section(&root, "all_follow", &mut problems)
        .into_iter()
        .flatten()
    {
        let (target, aliases) = match value {
            TomlValue::String(target) => (target, Some(vec![key.clone()])),
            TomlValue::Array(items) => {
                let aliases = items.iter().map(|it| it.as_str().map(str::to_owned));
                (key, aliases.collect())
            }
            _ => {
                problems.push(format!(
                    "[all_follow].{key} must be a string or an array of strings"
                ));
                continue;
            }
        };
        match aliases {
            Some(aliases) => config.all_follow.push(TackAllFollow {
                target: target.clone(),
                aliases,
            }),
            None => problems.push(format!(
                "[all_follow].{key} array must contain only strings"
            )),
        }
    }

    if let Some(names) =
        section(&root, "omit_inputs", &mut problems).and_then(|omit| omit.get("names"))
    {
        config.omit_inputs = string_list(names, "[omit_inputs].names", &mut problems);
    }
    if let Some(signers) = section(&root, "signers", &mut problems) {
        config.signers = signers.keys().cloned().collect();
    }

    let mut defaults: HashMap<&str, &toml::Table> = HashMap::new();
    let mut groups: BTreeSet<&str> = BTreeSet::new();
    for (name, value) in section(&root, "groups", &mut problems)
        .into_iter()
        .flatten()
    {
        let Some(table) = value.as_table() else {
            problems.push(format!("[groups.{name}] must be a table"));
            continue;
        };
        for key in ["url", "group", "frozen"] {
            if table.contains_key(key) {
                problems.push(format!("[groups.{name}] cannot set {key}"));
            }
        }
        defaults.insert(name, table);
        groups.insert(name);
    }

    // Each input of a group gets its name and defaults, which can be as long as the file.
    let sizes: HashMap<&str, usize> = (defaults.iter())
        .map(|(name, defaults)| (*name, weight_of(defaults)))
        .collect();
    let mut left = text.len().saturating_mul(4).saturating_add(64 << 10);
    let mut inherit = |group: &str| {
        let size = group.len() + sizes.get(group).copied().unwrap_or_default();
        left =
            (left.checked_sub(size)).ok_or("has too many inputs in groups with long defaults")?;
        Ok::<_, String>(defaults.get(group).copied())
    };

    let mut seen: HashSet<&str> = HashSet::new();
    for (name, entry) in section(&root, "inputs", &mut problems)
        .into_iter()
        .flatten()
    {
        let Some(table) = entry.as_table() else {
            problems.push(format!("input {name:?} must be a table"));
            continue;
        };
        if !is_tack_group(table) {
            let group = table.get("group").and_then(TomlValue::as_str);
            let inherited = group.map(&mut inherit).transpose()?.flatten();
            groups.extend(group);
            let input = parse_input(
                name,
                table,
                group,
                inherited,
                &config,
                &mut seen,
                &mut problems,
            );
            config.inputs.extend(input);
            continue;
        }
        groups.insert(name);
        for (pin, value) in table {
            let inherited = inherit(name)?;
            let Some(table) = value.as_table() else {
                continue;
            };
            if table.contains_key("group") {
                problems.push(format!(
                    "input {pin:?} sits under [inputs.{name}], so it cannot also set group"
                ));
            }
            let group = Some(name.as_str());
            let input = parse_input(
                pin,
                table,
                group,
                inherited,
                &config,
                &mut seen,
                &mut problems,
            );
            config.inputs.extend(input);
        }
    }

    config.groups = groups.into_iter().map(str::to_owned).collect();
    config.inputs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((config, problems))
}

/// The table `[name]`, if there is one.
fn section<'a>(
    root: &'a toml::Table,
    name: &str,
    problems: &mut Vec<String>,
) -> Option<&'a toml::Table> {
    typed(root.get(name), TomlValue::as_table, problems, || {
        format!("[{name}] must be a table")
    })
}

/// `value` as `read` gives it, with `problem` if that is `None`.
fn typed<'a, T>(
    value: Option<&'a TomlValue>,
    read: impl Fn(&'a TomlValue) -> Option<T>,
    problems: &mut Vec<String>,
    problem: impl FnOnce() -> String,
) -> Option<T> {
    let read = read(value?);
    if read.is_none() {
        problems.push(problem());
    }
    read
}

/// The strings in `table` by their keys, with a `problem` for each other value.
fn key_values(
    table: &toml::Table,
    problems: &mut Vec<String>,
    problem: impl Fn(&str) -> String,
) -> Vec<TackKeyValue> {
    let mut found = Vec::new();
    for (key, value) in table {
        match value.as_str() {
            Some(value) => found.push(TackKeyValue {
                key: key.clone(),
                value: value.to_owned(),
            }),
            None => problems.push(problem(key)),
        }
    }
    found
}

/// Reads the input `name` of `group`, whose `defaults` it inherits; `None` if Tack has no such
/// input.
fn parse_input<'a>(
    name: &'a str,
    table: &toml::Table,
    group: Option<&str>,
    defaults: Option<&toml::Table>,
    config: &TackConfig,
    seen: &mut HashSet<&'a str>,
    problems: &mut Vec<String>,
) -> Option<TackInput> {
    if TACK_RESERVED_NAMES.contains(&name) {
        problems.push(format!("input name {name:?} is reserved by tack"));
        return None;
    }
    if !seen.insert(name) {
        problems.push(format!("input {name:?} is defined more than once"));
        return None;
    }
    let input = TackInput {
        name: name.to_owned(),
        pin_type: config.default_type.clone(),
        group: group.map(str::to_owned),
        ..TackInput::default()
    };

    // Top-level follow: `[inputs.foo]` with `follows = "bar/baz"` and no `url`.
    if let Some(TomlValue::String(target)) = table.get("follows") {
        if table.len() > 1 {
            problems.push(format!(
                "top-level follow input {name:?} cannot set attributes other than follows"
            ));
        }
        return Some(TackInput {
            top_follows: Some(target.clone()),
            ..input
        });
    }

    let get = |key: &str| table.get(key).or_else(|| defaults?.get(key));
    let text = |value: Option<&TomlValue>, key: &str, problems: &mut Vec<String>| {
        let read = |value: &TomlValue| Some(value.as_str()?.to_owned());
        typed(value, read, problems, || {
            format!("input {name:?}: {key} must be a string")
        })
    };
    let flag = |key: &str, problems: &mut Vec<String>| {
        typed(get(key), TomlValue::as_bool, problems, || {
            format!("input {name:?}: {key} must be a boolean")
        })
    };
    let list = |key: &str, problems: &mut Vec<String>| {
        let read = |list| string_list(list, &format!("input {name:?}: {key}"), problems);
        get(key).map(read).unwrap_or_default()
    };

    if !table.contains_key("url") {
        problems.push(format!("input {name:?} has no url"));
    }
    let url = text(table.get("url"), "url", problems);
    let pin_type = if get("type").is_some() {
        text(get("type"), "type", problems)
    } else {
        (flag("flake", problems) == Some(false)).then(|| "fetch".to_owned())
    };
    let follows = typed(get("follows"), TomlValue::as_table, problems, || {
        format!("input {name:?}: follows must be a table")
    });
    Some(TackInput {
        url,
        pin_type: pin_type.unwrap_or(input.pin_type),
        follows: follows
            .map(|follows| {
                key_values(follows, problems, |child| {
                    format!("input {name:?}: follows.{child} must be a string")
                })
            })
            .unwrap_or_default(),
        dir: text(get("dir"), "dir", problems),
        tag: text(get("tag"), "tag", problems),
        submodules: flag("submodules", problems).unwrap_or_default(),
        frozen: match table.get("frozen") {
            Some(TomlValue::Boolean(true)) => Some("true".to_owned()),
            Some(TomlValue::Boolean(false)) | None => None,
            Some(TomlValue::String(rev)) => Some(rev.clone()),
            Some(_) => {
                problems.push(format!(
                    "input {name:?}: frozen must be a boolean or commit rev"
                ));
                None
            }
        },
        signers: list("signers", problems),
        patches: list("patches", problems),
        ..input
    })
}

fn string_list(value: &TomlValue, context: &str, problems: &mut Vec<String>) -> Vec<String> {
    let Some(array) = value.as_array() else {
        problems.push(format!("{context} must be an array of strings"));
        return Vec::new();
    };
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        let Some(text) = item.as_str() else {
            problems.push(format!("{context} must contain only strings"));
            break;
        };
        out.push(text.to_owned());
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
    let text = |name: &str| Some(object.get(name)?.as_str()?.to_owned());
    let flag = |name: &str| object.get(name)?.as_bool();
    let locked = LockRef::read(object, None);
    let other = |name: &str| match name {
        "host" | "sha256" | "tag" | "version" => text(name).is_none(),
        "public" | "submodules" => flag(name).is_none(),
        // The last one is a hint for Tack's own cache.
        "signedBy" | "patched" | "archive" => false,
        _ => true,
    };
    TackLockEntry {
        name: name.to_owned(),
        kind: locked.kind,
        owner: locked.owner,
        repo: locked.repo,
        host: text("host"),
        url: locked.url,
        rev: locked.rev,
        ref_name: locked.ref_name,
        nar_hash: locked.nar_hash,
        sha256: text("sha256"),
        last_modified: locked.last_modified,
        public: flag("public").unwrap_or_default(),
        submodules: flag("submodules").unwrap_or_default(),
        tag: text("tag"),
        version: text("version"),
        claimed_signer: (object.get("signedBy"))
            .and_then(|signed| Some(signed.get("signer")?.as_str()?.to_owned())),
        patched: object.get("patched").is_some_and(JsonValue::is_object),
        attrs: (locked.attrs.into_iter())
            .filter(|(name, _)| other(name))
            .map(|(key, value)| TackKeyValue { key, value })
            .collect(),
    }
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

/// The path of the project on the server at `origin` that `url` is of, whatever its query says.
pub fn shelter_project_from_url(url: &str, origin: &str) -> Option<String> {
    match_shelter_git_url(url.split(['?', '#']).next()?, origin)
}

/// Annotates every input in `view.config` that points to a project hosted on `origin` (whether
/// declared via a `[shorturls]` alias, direct Git URL, or locked URL).
pub fn resolve_shelter_projects(view: &mut TackView, origin: &str) {
    let Some(config) = &mut view.config else {
        return;
    };
    let locked: HashMap<&str, &str> = (view.lock.iter())
        .flat_map(|lock| &lock.entries)
        .filter_map(|entry| Some((entry.name.as_str(), entry.url.as_deref()?)))
        .collect();
    for input in &mut config.inputs {
        if input.top_follows.is_some() {
            continue;
        }
        let declared = input.url.as_deref();
        let declared = declared.and_then(|url| expand_shorturl(url, &config.shorturls).ok());
        input.shelter_project = declared
            .and_then(|url| shelter_project_from_url(&url, origin))
            .or_else(|| shelter_project_from_url(locked.get(input.name.as_str())?, origin));
    }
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

        let by_name: HashMap<&str, &TackInput> = config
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
        assert_eq!(lock.entries[0].claimed_signer.as_deref(), Some("alice"));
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
    fn resolves_shelter_pins() {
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
        let config = view.config.unwrap();
        let resolved: Vec<_> = (config.inputs.iter())
            .map(|input| (input.name.as_str(), input.shelter_project.as_deref()))
            .collect();
        assert_eq!(
            resolved,
            [
                ("api", Some("nea/api")),
                ("api_alias", None),
                ("nixpkgs", None)
            ]
        );
    }

    #[test]
    fn pins_that_only_tack_moves_are_held() {
        let toml = r#"
[signers]
alice = "ssh-ed25519 AAAA"
[groups.signed]
signers = ["alice"]
[groups.followed]
tag = "v{version}"
patches = ["fix.patch"]
[inputs.free]
url = "github:a/b"
[inputs.signed.group]
url = "github:a/b"
[inputs.joined]
url = "github:a/b"
group = "signed"
[inputs.overridden]
url = "github:a/b"
group = "signed"
signers = []
[inputs.held]
url = "github:a/b"
frozen = true
[inputs.at]
url = "github:a/b"
frozen = "1111111111111111111111111111111111111111"
[inputs.tagged]
url = "github:a/b"
group = "followed"
[inputs.patched]
url = "github:a/b"
patches = ["x.patch"]
"#;
        let (config, problems) = parse_pins_toml(toml).unwrap();
        assert_eq!(problems, Vec::<String>::new());
        let held: Vec<_> = (config.inputs.iter())
            .filter_map(|input| Some((input.name.as_str(), input.hold()?)))
            .collect();
        let signature = "needs a signature of alice, which Shelter can't verify";
        let held: Vec<_> = held.iter().map(|(name, why)| (*name, &**why)).collect();
        assert_eq!(
            held,
            [
                ("at", "frozen"),
                ("group", signature),
                ("held", "frozen"),
                ("joined", signature),
                ("patched", "has patches"),
                ("tagged", "follows the tags \"v{version}\""),
            ]
        );
        // Tack refuses this file, so nobody may take its inputs for free ones.
        let (_, problems) =
            parse_pins_toml("[groups.g]\nfrozen = true\n[inputs.g.a]\nurl = \"u\"\n").unwrap();
        assert_eq!(problems, ["[groups.g] cannot set frozen"]);
    }

    #[test]
    fn copies_of_defaults_and_short_urls_are_bounded() {
        let started = shelter_testing::thread_time();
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
        assert!(shelter_testing::thread_time() - started < std::time::Duration::from_secs(5));
    }
}
