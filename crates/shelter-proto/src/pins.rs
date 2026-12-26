//! Shared validated source pin extraction from `flake.lock` and `.tack/pins.lock.json`.
//!
//! Used by both `shelter-server` and `shelter-runner` so host-side and remote-runner pin
//! extraction enforce identical reachability, `follows`, validation, and limit rules.
//!
//! Supported pin kinds:
//! - Exact GitHub pins (`type = "github"`, 40-char lowercase hex `rev`, SHA-256 SRI `narHash`)
//! - Allowlisted HTTPS tarball pins (`type = "tarball"` in Tack locks)
//! - Shelter-hosted Git pins (`type = "git"` whose URL matches the configured Shelter origin's
//!   `/{owner}/{name}[.git]`, refusing `submodules`, `lfs`, `exportIgnore`, and unknown attrs)

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use toml::Value as TomlValue;

use crate::ids::is_lower_hex;

/// Maximum lockfile size read from disk (2 MiB, matching `MAX_FLAKE_FILE`).
pub const MAX_LOCK_FILE_BYTES: usize = 2 << 20;

/// Most distinct network-fetched source pins (GitHub and tarball together) one checkout may need.
pub const MAX_SOURCE_PINS: usize = 256;

/// Most distinct Shelter-hosted pinned trees one checkout may need.
pub const MAX_SHELTER_PINS: usize = 16;

/// Maximum allowed tarball URL length.
pub const MAX_TARBALL_URL: usize = 2048;

/// Public tarball hosts allowed for unauthenticated fetch VMs.
pub const ALLOWED_TARBALL_HOSTS: &[&str] = &[
    "releases.nixos.org",
    "channels.nixos.org",
    "github.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Public HTTPS Git hosts allowed by default in source fetch VMs.
pub const ALLOWED_GIT_HOSTS: &[&str] = &[
    "github.com",
    "gitlab.com",
    "git.sr.ht",
    "codeberg.org",
    "bitbucket.org",
    "git.savannah.gnu.org",
    "git.kernel.org",
];

/// Default host for `type = "gitlab"` flake inputs.
pub const DEFAULT_GITLAB_HOST: &str = "gitlab.com";

/// Default host for `type = "sourcehut"` flake inputs.
pub const DEFAULT_SOURCEHUT_HOST: &str = "git.sr.ht";

/// Maximum extra fetch hosts a project may configure.
pub const MAX_EXTRA_FETCH_HOSTS: usize = 32;

const LOCK_VERSIONS: std::ops::RangeInclusive<i64> = 5..=7;
const FOLLOWS_CHECK_STEPS: usize = 1 << 18;
const TACK_RESERVED_NAMES: &[&str] = &["_meta", "_patched", "_nested", "$declared"];

const SRI_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// An exact immutable GitHub pin (40-hex commit + canonical padded SHA-256 SRI hash).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubPin {
    pub owner: String,
    pub repo: String,
    pub rev: String,
    pub nar_hash: String,
}

/// An exact allowlisted HTTPS tarball pin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TarballPin {
    pub url: String,
    pub nar_hash: String,
}

/// An exact pinned HTTPS Git input (`type = "git"`) on an allowlisted public or project-configured host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitPin {
    pub url: String,
    pub rev: String,
    pub nar_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
}

/// An exact pinned GitLab input (`type = "gitlab"`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitlabPin {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub rev: String,
    pub nar_hash: String,
}

/// An exact pinned SourceHut input (`type = "sourcehut"`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcehutPin {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub rev: String,
    pub nar_hash: String,
}

/// An extra HTTPS host allowlisted by a project for fetching locked source inputs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraFetchHost {
    /// Canonical lowercase `hostname` or `hostname:port` (port defaults to 443).
    pub host: String,
    /// Admin-approved permission to connect to private/CGNAT/ULA IPs for this host only.
    #[serde(default)]
    pub allow_private: bool,
}

/// An exact locked Git input hosted on this Shelter server, exported as a pinned tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShelterPin {
    /// Canonical project path `owner/name` (without trailing `.git`).
    pub project_path: String,
    /// 40-character lowercase hex commit ID.
    pub rev: String,
    /// Canonical padded SHA-256 SRI hash (`sha256-…=`).
    pub nar_hash: String,
    /// Optional validated relative subdirectory (`dir`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
}

/// Validated, sorted, deduplicated source pins extracted from `flake.lock` and
/// `.tack/pins.lock.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePins {
    pub github: Vec<GithubPin>,
    pub tarballs: Vec<TarballPin>,
    #[serde(default)]
    pub git: Vec<GitPin>,
    #[serde(default)]
    pub gitlab: Vec<GitlabPin>,
    #[serde(default)]
    pub sourcehut: Vec<SourcehutPin>,
    pub shelter: Vec<ShelterPin>,
}

/// Extracts all validated pins from `source/flake.lock` and `source/.tack/pins.lock.json`.
///
/// When `shelter_origin` is `Some(origin)` (e.g. `"https://shelter.example"`), locked `type = "git"`
/// inputs targeting `{origin}/{owner}/{name}[.git]` are extracted into [`SourcePins::shelter`]
/// and strictly validated (refusing `submodules`, `lfs`, `exportIgnore`, and unknown attributes).
pub fn extract_source_pins(
    source: &Path,
    shelter_origin: Option<&str>,
) -> anyhow::Result<SourcePins> {
    extract_source_pins_with_options(source, None, shelter_origin, &[])
}

/// Like [`extract_source_pins`], optionally restricting Tack pins to ungrouped inputs plus inputs
/// belonging to `groups` (when `Some`).
pub fn extract_source_pins_for_groups(
    source: &Path,
    groups: Option<&HashSet<String>>,
    shelter_origin: Option<&str>,
) -> anyhow::Result<SourcePins> {
    extract_source_pins_with_options(source, groups, shelter_origin, &[])
}

/// Like [`extract_source_pins_for_groups`], also permitting `extra_hosts` (project-configured
/// self-hosted Git/GitLab/SourceHut/tarball hosts).
pub fn extract_source_pins_with_options(
    source: &Path,
    groups: Option<&HashSet<String>>,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
) -> anyhow::Result<SourcePins> {
    ensure!(
        extra_hosts.len() <= MAX_EXTRA_FETCH_HOSTS,
        "at most {MAX_EXTRA_FETCH_HOSTS} extra fetch hosts are supported"
    );
    let normalized_origin = shelter_origin.and_then(normalize_origin);
    let mut github = BTreeMap::new();
    let mut tarballs = BTreeMap::new();
    let mut git = BTreeMap::new();
    let mut gitlab = BTreeMap::new();
    let mut sourcehut = BTreeMap::new();
    let mut shelter = BTreeMap::new();

    collect_flake_lock(
        source,
        normalized_origin.as_deref(),
        extra_hosts,
        &mut github,
        &mut tarballs,
        &mut git,
        &mut gitlab,
        &mut sourcehut,
        &mut shelter,
    )?;
    collect_tack_lock(
        source,
        groups,
        normalized_origin.as_deref(),
        extra_hosts,
        &mut github,
        &mut tarballs,
        &mut git,
        &mut gitlab,
        &mut sourcehut,
        &mut shelter,
    )?;

    let total_net = github
        .len()
        .saturating_add(tarballs.len())
        .saturating_add(git.len())
        .saturating_add(gitlab.len())
        .saturating_add(sourcehut.len());
    ensure!(
        total_net <= MAX_SOURCE_PINS,
        "lock files have {total_net} pinned source inputs, more than the {MAX_SOURCE_PINS} supported"
    );
    ensure!(
        shelter.len() <= MAX_SHELTER_PINS,
        "lock files have {} Shelter pinned trees, more than the {MAX_SHELTER_PINS} supported",
        shelter.len()
    );

    Ok(SourcePins {
        github: github
            .into_iter()
            .map(|((owner, repo, rev), nar_hash)| GithubPin {
                owner,
                repo,
                rev,
                nar_hash,
            })
            .collect(),
        tarballs: tarballs
            .into_iter()
            .map(|(url, nar_hash)| TarballPin { url, nar_hash })
            .collect(),
        git: git
            .into_iter()
            .map(|((url, rev, ref_name), nar_hash)| GitPin {
                url,
                rev,
                nar_hash,
                ref_name,
            })
            .collect(),
        gitlab: gitlab
            .into_iter()
            .map(|((host, owner, repo, rev), nar_hash)| GitlabPin {
                host,
                owner,
                repo,
                rev,
                nar_hash,
            })
            .collect(),
        sourcehut: sourcehut
            .into_iter()
            .map(|((host, owner, repo, rev), nar_hash)| SourcehutPin {
                host,
                owner,
                repo,
                rev,
                nar_hash,
            })
            .collect(),
        shelter: shelter
            .into_iter()
            .map(|((project_path, rev, dir), nar_hash)| ShelterPin {
                project_path,
                rev,
                nar_hash,
                dir,
            })
            .collect(),
    })
}

/// Matches a Git input URL against `shelter_origin`, returning the canonical project path
/// (`owner/name`, without trailing `.git`) when the URL targets this Shelter server.
///
/// Accepts `http://` or `https://` URLs with optional `git+` prefix (matching `shelter_origin`'s
/// scheme, host, and port), no userinfo, no query or fragment, and exactly two path segments.
pub fn match_shelter_git_url(raw_url: &str, shelter_origin: &str) -> Option<String> {
    let origin = normalize_origin(shelter_origin)?;
    match_shelter_git_url_normalized(raw_url, &origin)
}

fn match_shelter_git_url_normalized(raw_url: &str, origin: &str) -> Option<String> {
    let url = raw_url.strip_prefix("git+").unwrap_or(raw_url);
    let (scheme, rest) = url.split_once("://")?;
    let (authority, path) = rest.split_once('/')?;
    if authority.contains('@') || path.contains(['?', '#']) {
        return None;
    }
    let normalized = format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase()
    );
    if normalized != origin {
        return None;
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    if name.contains('/') || !valid_shelter_segment(owner) || !valid_shelter_project_name(name) {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

fn normalize_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme_lc = scheme.to_ascii_lowercase();
    if !matches!(scheme_lc.as_str(), "http" | "https") {
        return None;
    }
    let authority = rest.split('/').next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(format!("{scheme_lc}://{}", authority.to_ascii_lowercase()))
}

fn valid_shelter_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s != "."
        && s != ".."
        && s.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_shelter_project_name(s: &str) -> bool {
    // Allow embedded subprojects like `repo+wiki` alongside standard `repo` names.
    match s.split_once('+') {
        Some((base, sub)) => valid_shelter_segment(base) && valid_shelter_segment(sub),
        None => valid_shelter_segment(s),
    }
}

// ---------- flake.lock parsing & validation ----------

struct ParsedLockRef {
    kind: Option<String>,
    owner: Option<String>,
    repo: Option<String>,
    url: Option<String>,
    rev: Option<String>,
    ref_name: Option<String>,
    nar_hash: Option<String>,
    attrs: Vec<(String, String)>,
}

#[allow(clippy::too_many_arguments)]
fn collect_flake_lock(
    source: &Path,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
    github: &mut BTreeMap<(String, String, String), String>,
    tarballs: &mut BTreeMap<String, String>,
    git: &mut BTreeMap<(String, String, Option<String>), String>,
    gitlab: &mut BTreeMap<(String, String, String, String), String>,
    sourcehut: &mut BTreeMap<(String, String, String, String), String>,
    shelter: &mut BTreeMap<(String, String, Option<String>), String>,
) -> anyhow::Result<()> {
    let path = source.join("flake.lock");
    let Some(text) = read_lock(&path)? else {
        return Ok(());
    };
    let (root, nodes) = parse_reachable_flake_nodes(&text).map_err(|problem| {
        anyhow::anyhow!(
            "{} is not a supported flake lock file: {problem}",
            path.display()
        )
    })?;
    for (key, node_ref, child_nodes) in nodes {
        if key == root {
            continue;
        }
        ensure!(
            child_nodes.iter().all(|c| c != &root),
            "flake.lock input {key:?} refers back to the root node"
        );
        let Some(locked) = node_ref else {
            bail!("flake.lock input {key:?} has no locked reference");
        };
        let Some(kind) = locked.kind.as_deref() else {
            bail!("flake.lock input {key:?} has a locked reference without a type");
        };
        match kind {
            "github" => {
                let pin = extract_github_pin(&key, &locked, "flake.lock")?;
                insert_github_pin(github, pin, "flake.lock")?;
            }
            "tarball" => {
                let pin = extract_tarball_pin(&key, &locked, extra_hosts, "flake.lock")?;
                insert_tarball_pin(tarballs, pin, "flake.lock")?;
            }
            "git" => {
                if let Some(origin) = shelter_origin
                    && let Some(url) = locked.url.as_deref()
                    && let Some(project_path) = match_shelter_git_url_normalized(url, origin)
                {
                    let pin = extract_shelter_pin(&key, &locked, project_path, "flake.lock")?;
                    insert_shelter_pin(shelter, pin, "flake.lock")?;
                } else if let Some(url) = locked.url.as_deref()
                    && is_allowed_git_url(url, extra_hosts)
                {
                    let pin = extract_git_pin(&key, &locked, extra_hosts, "flake.lock")?;
                    insert_git_pin(git, pin, "flake.lock")?;
                }
            }
            "gitlab" => {
                let pin = extract_gitlab_pin(&key, &locked, extra_hosts, "flake.lock")?;
                insert_gitlab_pin(gitlab, pin, "flake.lock")?;
            }
            "sourcehut" => {
                let pin = extract_sourcehut_pin(&key, &locked, extra_hosts, "flake.lock")?;
                insert_sourcehut_pin(sourcehut, pin, "flake.lock")?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Parses `flake.lock` (versions 5..=7), checks all reachable nodes and `follows` paths, and
/// returns `(root, Vec<(node_key, Option<ParsedLockRef>, direct_child_node_keys)>)`.
#[allow(clippy::type_complexity)]
fn parse_reachable_flake_nodes(
    text: &str,
) -> Result<(String, Vec<(String, Option<ParsedLockRef>, Vec<String>)>), String> {
    let json: JsonValue =
        serde_json::from_str(text).map_err(|err| format!("is not valid JSON: {err}"))?;
    let object = json.as_object().ok_or("is not a JSON object")?;
    let version = match object.get("version") {
        Some(JsonValue::Number(n)) => n
            .as_i64()
            .ok_or_else(|| format!("has an invalid version {n}"))?,
        Some(other) => return Err(format!("has an invalid version {other}")),
        None => return Err("has no version".to_owned()),
    };
    if !LOCK_VERSIONS.contains(&version) {
        return Err(format!(
            "has version {version}, which is not supported (versions {} to {} are)",
            LOCK_VERSIONS.start(),
            LOCK_VERSIONS.end()
        ));
    }
    let root = object
        .get("root")
        .and_then(JsonValue::as_str)
        .ok_or("has no root node")?;
    let nodes = object
        .get("nodes")
        .and_then(JsonValue::as_object)
        .ok_or("has no nodes")?;
    if !nodes.contains_key(root) {
        return Err(format!("has no node for its root {root:?}"));
    }

    let mut problems: Vec<String> = Vec::new();
    let mut follows_paths: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut result = Vec::new();
    let mut seen = HashSet::from([root]);
    let mut queue = VecDeque::from([root]);

    while let Some(key) = queue.pop_front() {
        let Some(node) = nodes.get(key).and_then(JsonValue::as_object) else {
            problems.push(format!("references the missing node {key:?}"));
            continue;
        };
        let mut children = Vec::new();
        if let Some(inputs) = node.get("inputs").and_then(JsonValue::as_object) {
            for (name, value) in inputs {
                match value {
                    JsonValue::String(child) => {
                        children.push(child.clone());
                        if seen.insert(child.as_str()) {
                            queue.push_back(child.as_str());
                        }
                    }
                    JsonValue::Array(arr) => {
                        let path: Option<Vec<String>> = arr
                            .iter()
                            .map(|v| v.as_str().map(str::to_owned))
                            .collect();
                        match path {
                            Some(path) => follows_paths.push((key.to_owned(), name.clone(), path)),
                            None => problems.push(format!(
                                "input {name:?} of {key:?} follows a path that is not a list of names"
                            )),
                        }
                    }
                    other => problems.push(format!(
                        "input {name:?} of {key:?} is neither a node nor a follows path: {other}"
                    )),
                }
            }
        }
        let locked = if key == root {
            None
        } else {
            parse_lock_ref(node.get("locked"), node.get("info"))
        };
        result.push((key.to_owned(), locked, children));
    }

    // Validate follows paths (missing targets or cycles).
    let mut steps_left = FOLLOWS_CHECK_STEPS;
    for (node_key, input_name, path) in &follows_paths {
        match resolve_follows(nodes, root, path, &mut steps_left) {
            FollowResult::Target(_) => {}
            FollowResult::Missing => problems.push(format!(
                "input {input_name:?} of {node_key:?} follows {:?}, which does not exist",
                path.join("/")
            )),
            FollowResult::Cycle => problems.push(format!(
                "input {input_name:?} of {node_key:?} follows a cycle"
            )),
            FollowResult::BudgetExceeded => {
                problems.push("has follows paths too long to check".to_owned());
                break;
            }
        }
    }

    if !problems.is_empty() {
        return Err(format!("lock graph Nix cannot use: {}", problems.join("; ")));
    }
    Ok((root.to_owned(), result))
}

enum FollowResult<'a> {
    Target(&'a str),
    Missing,
    Cycle,
    BudgetExceeded,
}

fn resolve_follows<'a>(
    nodes: &'a JsonMap<String, JsonValue>,
    root: &'a str,
    path: &[String],
    steps_left: &mut usize,
) -> FollowResult<'a> {
    let mut active_paths: Vec<Vec<String>> = Vec::new();
    resolve_follows_inner(nodes, root, path, &mut active_paths, steps_left)
}

fn resolve_follows_inner<'a>(
    nodes: &'a JsonMap<String, JsonValue>,
    root: &'a str,
    path: &[String],
    active: &mut Vec<Vec<String>>,
    steps_left: &mut usize,
) -> FollowResult<'a> {
    if active.iter().any(|p| p.as_slice() == path) {
        return FollowResult::Cycle;
    }
    active.push(path.to_vec());
    let mut current = root;
    for seg in path {
        if *steps_left == 0 {
            active.pop();
            return FollowResult::BudgetExceeded;
        }
        *steps_left -= 1;
        let Some(inputs) = nodes
            .get(current)
            .and_then(JsonValue::as_object)
            .and_then(|n| n.get("inputs"))
            .and_then(JsonValue::as_object)
        else {
            active.pop();
            return FollowResult::Missing;
        };
        match inputs.get(seg.as_str()) {
            Some(JsonValue::String(next)) => {
                if !nodes.contains_key(next.as_str()) {
                    active.pop();
                    return FollowResult::Missing;
                }
                current = next.as_str();
            }
            Some(JsonValue::Array(arr)) => {
                let Some(next_path): Option<Vec<String>> =
                    arr.iter().map(|v| v.as_str().map(str::to_owned)).collect()
                else {
                    active.pop();
                    return FollowResult::Missing;
                };
                match resolve_follows_inner(nodes, root, &next_path, active, steps_left) {
                    FollowResult::Target(t) => current = t,
                    other => {
                        active.pop();
                        return other;
                    }
                }
            }
            _ => {
                active.pop();
                return FollowResult::Missing;
            }
        }
    }
    active.pop();
    FollowResult::Target(current)
}

fn parse_lock_ref(locked: Option<&JsonValue>, info: Option<&JsonValue>) -> Option<ParsedLockRef> {
    let locked_obj = locked.and_then(JsonValue::as_object)?;
    let info_obj = info.and_then(JsonValue::as_object);
    let mut merged: BTreeMap<String, &JsonValue> = BTreeMap::new();
    // Version 5 may keep lastModified/narHash in `info` beside `locked`.
    if let Some(info_map) = info_obj {
        for (k, v) in info_map {
            merged.insert(k.clone(), v);
        }
    }
    for (k, v) in locked_obj {
        merged.insert(k.clone(), v);
    }

    let mut parsed = ParsedLockRef {
        kind: None,
        owner: None,
        repo: None,
        url: None,
        rev: None,
        ref_name: None,
        nar_hash: None,
        attrs: Vec::new(),
    };
    for (k, v) in merged {
        match k.as_str() {
            "type" if v.is_string() => parsed.kind = v.as_str().map(str::to_owned),
            "owner" if v.is_string() => parsed.owner = v.as_str().map(str::to_owned),
            "repo" if v.is_string() => parsed.repo = v.as_str().map(str::to_owned),
            "url" if v.is_string() => parsed.url = v.as_str().map(str::to_owned),
            "rev" if v.is_string() => parsed.rev = v.as_str().map(str::to_owned),
            "ref" if v.is_string() => parsed.ref_name = v.as_str().map(str::to_owned),
            "narHash" if v.is_string() => parsed.nar_hash = v.as_str().map(str::to_owned),
            "lastModified" if v.is_i64() => {}
            other => {
                let rendered = match v {
                    JsonValue::String(s) => s.clone(),
                    JsonValue::Bool(b) => b.to_string(),
                    JsonValue::Number(n) => n.to_string(),
                    other_val => other_val.to_string(),
                };
                parsed.attrs.push((other.to_owned(), rendered));
            }
        }
    }
    Some(parsed)
}

// ---------- Tack lock parsing & validation ----------

#[allow(clippy::too_many_arguments)]
fn collect_tack_lock(
    source: &Path,
    groups: Option<&HashSet<String>>,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
    github: &mut BTreeMap<(String, String, String), String>,
    tarballs: &mut BTreeMap<String, String>,
    git: &mut BTreeMap<(String, String, Option<String>), String>,
    gitlab: &mut BTreeMap<(String, String, String, String), String>,
    sourcehut: &mut BTreeMap<(String, String, String, String), String>,
    shelter: &mut BTreeMap<(String, String, Option<String>), String>,
) -> anyhow::Result<()> {
    let tack_dir = source.join(".tack");
    match tack_dir.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                !meta.file_type().is_symlink(),
                "{} is a symbolic link, which is not followed",
                tack_dir.display()
            );
            if !meta.is_dir() {
                return Ok(());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("could not inspect {}", tack_dir.display()));
        }
    }
    let path = tack_dir.join("pins.lock.json");
    let Some(text) = read_lock(&path)? else {
        return Ok(());
    };
    let (omitted, declared_groups) = match read_lock(&tack_dir.join("pins.toml"))? {
        Some(toml_text) => parse_tack_groups_and_omits(&toml_text).unwrap_or_default(),
        None => (HashSet::new(), None),
    };

    let json: JsonValue = serde_json::from_str(&text)
        .map_err(|err| anyhow::anyhow!("{} is not a supported tack lock file: {err}", path.display()))?;
    let object = json.as_object().ok_or_else(|| {
        anyhow::anyhow!(
            "{} is not a supported tack lock file: is not a JSON object",
            path.display()
        )
    })?;

    for (name, value) in object {
        if name == "$declared" {
            ensure!(
                value.is_object(),
                "{} has lock entries Tack cannot use: $declared is not a JSON object",
                path.display()
            );
            continue;
        }
        let Some(entry_obj) = value.as_object() else {
            bail!(
                "{} has lock entries Tack cannot use: lock entry {name:?} is not a JSON object",
                path.display()
            );
        };
        if omitted.contains(name.as_str()) {
            continue;
        }
        if let Some(declared) = &declared_groups {
            let Some(pin_group) = declared.get(name.as_str()) else {
                continue;
            };
            if let (Some(allowed_groups), Some(group)) = (groups, pin_group.as_deref())
                && !allowed_groups.contains(group)
            {
                continue;
            }
        }
        let parsed = parse_tack_entry(entry_obj);
        match parsed.kind.as_deref() {
            Some("github") => {
                let pin = extract_github_pin(name, &parsed, ".tack/pins.lock.json")?;
                insert_github_pin(github, pin, ".tack/pins.lock.json")?;
            }
            Some("tarball") => {
                let pin = extract_tarball_pin(name, &parsed, extra_hosts, ".tack/pins.lock.json")?;
                insert_tarball_pin(tarballs, pin, ".tack/pins.lock.json")?;
            }
            Some("git") => {
                if let Some(origin) = shelter_origin
                    && let Some(url) = parsed.url.as_deref()
                    && let Some(project_path) = match_shelter_git_url_normalized(url, origin)
                {
                    let pin =
                        extract_shelter_pin(name, &parsed, project_path, ".tack/pins.lock.json")?;
                    insert_shelter_pin(shelter, pin, ".tack/pins.lock.json")?;
                } else if let Some(url) = parsed.url.as_deref()
                    && is_allowed_git_url(url, extra_hosts)
                {
                    let pin = extract_git_pin(name, &parsed, extra_hosts, ".tack/pins.lock.json")?;
                    insert_git_pin(git, pin, ".tack/pins.lock.json")?;
                }
            }
            Some("gitlab") => {
                let pin = extract_gitlab_pin(name, &parsed, extra_hosts, ".tack/pins.lock.json")?;
                insert_gitlab_pin(gitlab, pin, ".tack/pins.lock.json")?;
            }
            Some("sourcehut") => {
                let pin =
                    extract_sourcehut_pin(name, &parsed, extra_hosts, ".tack/pins.lock.json")?;
                insert_sourcehut_pin(sourcehut, pin, ".tack/pins.lock.json")?;
            }
            Some(_) => continue,
            None => bail!(
                ".tack/pins.lock.json input {name:?} has a locked reference without a type"
            ),
        }
    }
    Ok(())
}

type TackOmitAndGroups = (HashSet<String>, Option<BTreeMap<String, Option<String>>>);

fn parse_tack_groups_and_omits(toml_text: &str) -> Option<TackOmitAndGroups> {
    let val: TomlValue = toml::from_str(toml_text).ok()?;
    let root = val.as_table()?;
    let mut omitted = HashSet::new();
    if let Some(omit) = root.get("omit_inputs").and_then(TomlValue::as_table)
        && let Some(names) = omit.get("names").and_then(TomlValue::as_array)
    {
        for item in names {
            if let Some(s) = item.as_str() {
                omitted.insert(s.to_owned());
            }
        }
    }
    let mut declared: BTreeMap<String, Option<String>> = BTreeMap::new();
    if let Some(inputs) = root.get("inputs").and_then(TomlValue::as_table) {
        for (name, entry) in inputs {
            let Some(table) = entry.as_table() else {
                continue;
            };
            if is_tack_nested_group(table) {
                for (pin_name, pin_val) in table {
                    if pin_val.is_table() && !TACK_RESERVED_NAMES.contains(&pin_name.as_str()) {
                        declared.insert(pin_name.clone(), Some(name.clone()));
                    }
                }
            } else if !TACK_RESERVED_NAMES.contains(&name.as_str()) {
                let group = table
                    .get("group")
                    .and_then(TomlValue::as_str)
                    .map(str::to_owned);
                declared.insert(name.clone(), group);
            }
        }
    }
    Some((omitted, Some(declared)))
}

fn is_tack_nested_group(table: &toml::map::Map<String, TomlValue>) -> bool {
    const INPUT_KEYS: &[&str] = &[
        "url",
        "follows",
        "type",
        "flake",
        "group",
        "dir",
        "tag",
        "submodules",
        "frozen",
        "signers",
        "patches",
        "hash",
        "sha256",
        "unpack",
    ];
    !table.is_empty()
        && table
            .iter()
            .all(|(k, v)| v.is_table() && !INPUT_KEYS.contains(&k.as_str()))
}

fn parse_tack_entry(object: &JsonMap<String, JsonValue>) -> ParsedLockRef {
    let mut parsed = ParsedLockRef {
        kind: None,
        owner: None,
        repo: None,
        url: None,
        rev: None,
        ref_name: None,
        nar_hash: None,
        attrs: Vec::new(),
    };
    for (key, value) in object {
        match key.as_str() {
            "type" if value.is_string() => parsed.kind = value.as_str().map(str::to_owned),
            "owner" if value.is_string() => parsed.owner = value.as_str().map(str::to_owned),
            "repo" if value.is_string() => parsed.repo = value.as_str().map(str::to_owned),
            "url" if value.is_string() => parsed.url = value.as_str().map(str::to_owned),
            "rev" if value.is_string() => parsed.rev = value.as_str().map(str::to_owned),
            "ref" if value.is_string() => parsed.ref_name = value.as_str().map(str::to_owned),
            "narHash" if value.is_string() => parsed.nar_hash = value.as_str().map(str::to_owned),
            // Tack-specific non-fetch metadata fields that do not affect tree contents:
            "lastModified" | "public" | "tag" | "version" | "signedBy" | "patched" | "archive"
            | "sha256" => {}
            "submodules" if value.as_bool() == Some(false) => {}
            other => {
                let rendered = match value {
                    JsonValue::String(s) => s.clone(),
                    other_val => other_val.to_string(),
                };
                parsed.attrs.push((other.to_owned(), rendered));
            }
        }
    }
    parsed
}

// ---------- Pin validators & deduplicators ----------

fn extract_github_pin(
    node: &str,
    locked: &ParsedLockRef,
    origin: &str,
) -> anyhow::Result<GithubPin> {
    ensure!(
        locked.url.is_none(),
        "{origin} input {node:?} is a GitHub input with a URL"
    );
    ensure!(
        locked.ref_name.is_none(),
        "{origin} input {node:?} is a GitHub input with a ref"
    );
    let owner = locked
        .owner
        .as_deref()
        .filter(|owner| valid_owner(owner))
        .with_context(|| format!("{origin} input {node:?} has no usable GitHub owner"))?;
    let repo = locked
        .repo
        .as_deref()
        .filter(|repo| valid_repo(repo))
        .with_context(|| format!("{origin} input {node:?} has no usable GitHub repository"))?;
    let rev = locked
        .rev
        .as_deref()
        .filter(|rev| valid_rev(rev))
        .with_context(|| {
            format!("{origin} input {node:?} is not locked to an exact 40-character commit")
        })?;
    let nar_hash = locked
        .nar_hash
        .as_deref()
        .filter(|hash| valid_sha256_sri(hash))
        .with_context(|| format!("{origin} input {node:?} has no SRI SHA-256 narHash"))?;
    for (attr_name, attr_val) in &locked.attrs {
        match attr_name.as_str() {
            "dir" => ensure!(
                valid_dir(attr_val),
                "{origin} input {node:?} has an unsafe directory"
            ),
            "treeHash" => ensure!(
                valid_rev(attr_val),
                "{origin} input {node:?} has an invalid tree hash"
            ),
            "host" => bail!("{origin} input {node:?} is a GitHub input with a custom host"),
            other => bail!(
                "{origin} input {node:?} is a GitHub input with an unsupported attribute {other:?}"
            ),
        }
    }
    Ok(GithubPin {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        rev: rev.to_owned(),
        nar_hash: normalize_sha256_sri(nar_hash),
    })
}

fn extract_tarball_pin(
    name: &str,
    locked: &ParsedLockRef,
    extra_hosts: &[ExtraFetchHost],
    origin: &str,
) -> anyhow::Result<TarballPin> {
    let url = locked
        .url
        .as_deref()
        .filter(|url| valid_tarball_url_with(url, extra_hosts))
        .with_context(|| {
            format!(
                "{origin} input {name:?} is a tarball input with an unsupported or \
                 unallowlisted URL"
            )
        })?;
    let nar_hash = locked
        .nar_hash
        .as_deref()
        .filter(|hash| valid_sha256_sri(hash))
        .with_context(|| format!("{origin} input {name:?} has no SRI SHA-256 narHash"))?;
    Ok(TarballPin {
        url: url.to_owned(),
        nar_hash: normalize_sha256_sri(nar_hash),
    })
}

fn is_allowed_git_url(url: &str, extra_hosts: &[ExtraFetchHost]) -> bool {
    let Some((host, port)) = parse_https_url_host_port(url, false) else {
        return false;
    };
    (port == 443 && ALLOWED_GIT_HOSTS.contains(&host.as_str()))
        || extra_host_matches(extra_hosts, &host, port)
}

fn extract_git_pin(
    node: &str,
    locked: &ParsedLockRef,
    extra_hosts: &[ExtraFetchHost],
    origin: &str,
) -> anyhow::Result<GitPin> {
    let url = locked
        .url
        .as_deref()
        .filter(|u| is_allowed_git_url(u, extra_hosts))
        .with_context(|| {
            format!("{origin} input {node:?} is a git input with an unsupported URL")
        })?;
    let rev = locked
        .rev
        .as_deref()
        .filter(|rev| valid_rev(rev))
        .with_context(|| {
            format!("{origin} input {node:?} is not locked to an exact 40-character commit")
        })?;
    let nar_hash = locked
        .nar_hash
        .as_deref()
        .filter(|hash| valid_sha256_sri(hash))
        .with_context(|| format!("{origin} input {node:?} has no SRI SHA-256 narHash"))?;
    let ref_name = match locked.ref_name.as_deref() {
        Some(r) => {
            ensure!(
                valid_git_ref(r),
                "{origin} input {node:?} has an invalid git ref"
            );
            Some(r.to_owned())
        }
        None => None,
    };
    for (attr_name, attr_val) in &locked.attrs {
        match attr_name.as_str() {
            "revCount" => ensure!(
                attr_val.parse::<u64>().is_ok(),
                "{origin} input {node:?} has an invalid revCount"
            ),
            "dir" => ensure!(
                valid_dir(attr_val),
                "{origin} input {node:?} has an unsafe directory"
            ),
            "treeHash" => ensure!(
                valid_rev(attr_val),
                "{origin} input {node:?} has an invalid tree hash"
            ),
            "shallow" | "allRefs" => ensure!(
                matches!(attr_val.as_str(), "true" | "false"),
                "{origin} input {node:?} has invalid {attr_name}"
            ),
            "submodules" | "lfs" | "exportIgnore" => ensure!(
                attr_val == "false",
                "{origin} input {node:?} uses unsupported attribute {attr_name:?}"
            ),
            other => bail!(
                "{origin} input {node:?} is a git input with an unsupported attribute {other:?}"
            ),
        }
    }
    Ok(GitPin {
        url: url.to_owned(),
        rev: rev.to_owned(),
        nar_hash: normalize_sha256_sri(nar_hash),
        ref_name,
    })
}

fn extract_gitlab_pin(
    node: &str,
    locked: &ParsedLockRef,
    extra_hosts: &[ExtraFetchHost],
    origin: &str,
) -> anyhow::Result<GitlabPin> {
    let mut host = DEFAULT_GITLAB_HOST.to_owned();
    for (attr_name, attr_val) in &locked.attrs {
        match attr_name.as_str() {
            "host" => host = attr_val.clone(),
            "dir" => ensure!(
                valid_dir(attr_val),
                "{origin} input {node:?} has an unsafe directory"
            ),
            "treeHash" => ensure!(
                valid_rev(attr_val),
                "{origin} input {node:?} has an invalid tree hash"
            ),
            other => bail!(
                "{origin} input {node:?} is a GitLab input with an unsupported attribute {other:?}"
            ),
        }
    }
    let Some((parsed_host, port)) = parse_fetch_host_port(&host) else {
        bail!("{origin} input {node:?} has an invalid GitLab host {host:?}");
    };
    ensure!(
        (port == 443 && parsed_host == DEFAULT_GITLAB_HOST)
            || extra_host_matches(extra_hosts, &parsed_host, port),
        "{origin} input {node:?} targets unallowlisted GitLab host {host:?}"
    );
    let canonical_host = if port == 443 {
        parsed_host
    } else {
        format!("{parsed_host}:{port}")
    };
    let owner = locked
        .owner
        .as_deref()
        .filter(|o| valid_gitlab_owner(o))
        .with_context(|| format!("{origin} input {node:?} has no usable GitLab owner"))?;
    let repo = locked
        .repo
        .as_deref()
        .filter(|r| valid_repo(r))
        .with_context(|| format!("{origin} input {node:?} has no usable GitLab repository"))?;
    let rev = locked
        .rev
        .as_deref()
        .filter(|r| valid_rev(r))
        .with_context(|| {
            format!("{origin} input {node:?} is not locked to an exact 40-character commit")
        })?;
    let nar_hash = locked
        .nar_hash
        .as_deref()
        .filter(|h| valid_sha256_sri(h))
        .with_context(|| format!("{origin} input {node:?} has no SRI SHA-256 narHash"))?;
    Ok(GitlabPin {
        host: canonical_host,
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        rev: rev.to_owned(),
        nar_hash: normalize_sha256_sri(nar_hash),
    })
}

fn extract_sourcehut_pin(
    node: &str,
    locked: &ParsedLockRef,
    extra_hosts: &[ExtraFetchHost],
    origin: &str,
) -> anyhow::Result<SourcehutPin> {
    let mut host = DEFAULT_SOURCEHUT_HOST.to_owned();
    for (attr_name, attr_val) in &locked.attrs {
        match attr_name.as_str() {
            "host" => host = attr_val.clone(),
            "dir" => ensure!(
                valid_dir(attr_val),
                "{origin} input {node:?} has an unsafe directory"
            ),
            "treeHash" => ensure!(
                valid_rev(attr_val),
                "{origin} input {node:?} has an invalid tree hash"
            ),
            other => bail!(
                "{origin} input {node:?} is a SourceHut input with an unsupported attribute {other:?}"
            ),
        }
    }
    let Some((parsed_host, port)) = parse_fetch_host_port(&host) else {
        bail!("{origin} input {node:?} has an invalid SourceHut host {host:?}");
    };
    ensure!(
        (port == 443 && parsed_host == DEFAULT_SOURCEHUT_HOST)
            || extra_host_matches(extra_hosts, &parsed_host, port),
        "{origin} input {node:?} targets unallowlisted SourceHut host {host:?}"
    );
    let canonical_host = if port == 443 {
        parsed_host
    } else {
        format!("{parsed_host}:{port}")
    };
    let owner = locked
        .owner
        .as_deref()
        .filter(|o| valid_sourcehut_owner(o))
        .with_context(|| format!("{origin} input {node:?} has no usable SourceHut owner"))?;
    let repo = locked
        .repo
        .as_deref()
        .filter(|r| valid_repo(r))
        .with_context(|| format!("{origin} input {node:?} has no usable SourceHut repository"))?;
    let rev = locked
        .rev
        .as_deref()
        .filter(|r| valid_rev(r))
        .with_context(|| {
            format!("{origin} input {node:?} is not locked to an exact 40-character commit")
        })?;
    let nar_hash = locked
        .nar_hash
        .as_deref()
        .filter(|h| valid_sha256_sri(h))
        .with_context(|| format!("{origin} input {node:?} has no SRI SHA-256 narHash"))?;
    Ok(SourcehutPin {
        host: canonical_host,
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        rev: rev.to_owned(),
        nar_hash: normalize_sha256_sri(nar_hash),
    })
}

fn extract_shelter_pin(
    node: &str,
    locked: &ParsedLockRef,
    project_path: String,
    origin: &str,
) -> anyhow::Result<ShelterPin> {
    let rev = locked
        .rev
        .as_deref()
        .filter(|rev| valid_rev(rev))
        .with_context(|| {
            format!(
                "{origin} Shelter input {node:?} is not locked to an exact 40-character commit"
            )
        })?;
    let nar_hash = locked
        .nar_hash
        .as_deref()
        .filter(|hash| valid_sha256_sri(hash))
        .with_context(|| format!("{origin} Shelter input {node:?} has no SRI SHA-256 narHash"))?;
    let mut dir = None;
    for (attr_name, attr_val) in &locked.attrs {
        match attr_name.as_str() {
            "revCount" => ensure!(
                attr_val.parse::<u64>().is_ok(),
                "{origin} Shelter input {node:?} has an invalid revCount"
            ),
            "dir" => {
                ensure!(
                    valid_dir(attr_val),
                    "{origin} Shelter input {node:?} has an unsafe directory"
                );
                dir = Some(attr_val.clone());
            }
            "treeHash" => ensure!(
                valid_rev(attr_val),
                "{origin} Shelter input {node:?} has an invalid tree hash"
            ),
            "shallow" | "allRefs" => {
                // Nix records these booleans on some git inputs; commit + narHash still uniquely
                // determine the exported tree.
                ensure!(
                    matches!(attr_val.as_str(), "true" | "false"),
                    "{origin} Shelter input {node:?} has invalid {attr_name}"
                );
            }
            "submodules" | "lfs" | "exportIgnore" => {
                // Only allowed if explicitly false; true changes the tree compared to export.
                ensure!(
                    attr_val == "false",
                    "{origin} Shelter input {node:?} uses unsupported attribute {attr_name:?}"
                );
            }
            other => bail!(
                "{origin} Shelter input {node:?} has an unsupported attribute {other:?}"
            ),
        }
    }
    Ok(ShelterPin {
        project_path,
        rev: rev.to_owned(),
        nar_hash: normalize_sha256_sri(nar_hash),
        dir,
    })
}

fn insert_github_pin(
    pins: &mut BTreeMap<(String, String, String), String>,
    GithubPin {
        owner,
        repo,
        rev,
        nar_hash,
    }: GithubPin,
    origin: &str,
) -> anyhow::Result<()> {
    match pins.entry((owner, repo, rev)) {
        Entry::Vacant(entry) => {
            entry.insert(nar_hash);
        }
        Entry::Occupied(entry) => {
            let (owner, repo, rev) = entry.key();
            ensure!(
                *entry.get() == nar_hash,
                "{origin} locks {owner} {repo} at {rev} with two different hashes"
            );
        }
    }
    Ok(())
}

fn insert_tarball_pin(
    tarballs: &mut BTreeMap<String, String>,
    TarballPin { url, nar_hash }: TarballPin,
    origin: &str,
) -> anyhow::Result<()> {
    match tarballs.entry(url) {
        Entry::Vacant(entry) => {
            entry.insert(nar_hash);
        }
        Entry::Occupied(entry) => {
            let url = entry.key();
            ensure!(
                *entry.get() == nar_hash,
                "{origin} locks {url} with two different hashes"
            );
        }
    }
    Ok(())
}

fn insert_git_pin(
    git: &mut BTreeMap<(String, String, Option<String>), String>,
    GitPin {
        url,
        rev,
        nar_hash,
        ref_name,
    }: GitPin,
    origin: &str,
) -> anyhow::Result<()> {
    match git.entry((url, rev, ref_name)) {
        Entry::Vacant(entry) => {
            entry.insert(nar_hash);
        }
        Entry::Occupied(entry) => {
            let (url, rev, _) = entry.key();
            ensure!(
                *entry.get() == nar_hash,
                "{origin} locks {url} at {rev} with two different hashes"
            );
        }
    }
    Ok(())
}

fn insert_gitlab_pin(
    gitlab: &mut BTreeMap<(String, String, String, String), String>,
    GitlabPin {
        host,
        owner,
        repo,
        rev,
        nar_hash,
    }: GitlabPin,
    origin: &str,
) -> anyhow::Result<()> {
    match gitlab.entry((host, owner, repo, rev)) {
        Entry::Vacant(entry) => {
            entry.insert(nar_hash);
        }
        Entry::Occupied(entry) => {
            let (host, owner, repo, rev) = entry.key();
            ensure!(
                *entry.get() == nar_hash,
                "{origin} locks GitLab {host}/{owner}/{repo} at {rev} with two different hashes"
            );
        }
    }
    Ok(())
}

fn insert_sourcehut_pin(
    sourcehut: &mut BTreeMap<(String, String, String, String), String>,
    SourcehutPin {
        host,
        owner,
        repo,
        rev,
        nar_hash,
    }: SourcehutPin,
    origin: &str,
) -> anyhow::Result<()> {
    match sourcehut.entry((host, owner, repo, rev)) {
        Entry::Vacant(entry) => {
            entry.insert(nar_hash);
        }
        Entry::Occupied(entry) => {
            let (host, owner, repo, rev) = entry.key();
            ensure!(
                *entry.get() == nar_hash,
                "{origin} locks SourceHut {host}/{owner}/{repo} at {rev} with two different hashes"
            );
        }
    }
    Ok(())
}

fn insert_shelter_pin(
    shelter: &mut BTreeMap<(String, String, Option<String>), String>,
    ShelterPin {
        project_path,
        rev,
        nar_hash,
        dir,
    }: ShelterPin,
    origin: &str,
) -> anyhow::Result<()> {
    match shelter.entry((project_path, rev, dir)) {
        Entry::Vacant(entry) => {
            entry.insert(nar_hash);
        }
        Entry::Occupied(entry) => {
            let (project_path, rev, _) = entry.key();
            ensure!(
                *entry.get() == nar_hash,
                "{origin} locks Shelter project {project_path} at {rev} with two different hashes"
            );
        }
    }
    Ok(())
}

fn read_lock(path: &Path) -> anyhow::Result<Option<String>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            bail!(
                "{} is a symbolic link, which is not followed",
                path.display()
            )
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not open {}", path.display()));
        }
    };
    let meta = file
        .metadata()
        .with_context(|| format!("could not inspect {}", path.display()))?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    let mut bytes = Vec::new();
    file.take(MAX_LOCK_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read {}", path.display()))?;
    ensure!(
        bytes.len() <= MAX_LOCK_FILE_BYTES,
        "{} is larger than {MAX_LOCK_FILE_BYTES} bytes",
        path.display()
    );
    String::from_utf8(bytes)
        .map(Some)
        .with_context(|| format!("{} is not UTF-8 text", path.display()))
}

pub fn normalize_sha256_sri(nar_hash: &str) -> String {
    if nar_hash.ends_with('=') {
        nar_hash.to_owned()
    } else {
        format!("{nar_hash}=")
    }
}

pub fn valid_owner(value: &str) -> bool {
    value.len() <= 100
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && valid_segment(value)
}

pub fn valid_repo(value: &str) -> bool {
    value.len() <= 100
        && value
            .as_bytes()
            .first()
            .is_some_and(|first| first.is_ascii_alphanumeric() || matches!(first, b'.' | b'_'))
        && valid_segment(value)
}

fn valid_segment(value: &str) -> bool {
    value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub fn valid_rev(rev: &str) -> bool {
    rev.len() == 40 && is_lower_hex(rev)
}

pub fn valid_sha256_sri(value: &str) -> bool {
    value.strip_prefix("sha256-").is_some_and(|encoded| {
        SRI_BASE64
            .decode(encoded)
            .is_ok_and(|hash| hash.len() == 32)
    })
}

pub fn valid_dir(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.starts_with('/')
        && !value.contains('\\')
        && value.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.bytes().any(|byte| byte.is_ascii_control())
        })
}

/// Parses a fetch host spec (`hostname` or `hostname:port`, default port 443).
pub fn parse_fetch_host_port(raw: &str) -> Option<(String, u16)> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 259 {
        return None;
    }
    let (host, port) = match raw.rsplit_once(':') {
        Some((h, p)) => {
            let port: u16 = p.parse().ok()?;
            if port == 0 {
                return None;
            }
            (h, port)
        }
        None => (raw, 443),
    };
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('.')
        || host.ends_with('.')
        || host.starts_with('-')
        || host.ends_with('-')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return None;
    }
    Some((host.to_ascii_lowercase(), port))
}

fn extra_host_matches(extra_hosts: &[ExtraFetchHost], host: &str, port: u16) -> bool {
    extra_hosts
        .iter()
        .any(|e| parse_fetch_host_port(&e.host).is_some_and(|(eh, ep)| eh == host && ep == port))
}

pub fn valid_gitlab_owner(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value != "."
        && value != ".."
        && !value.contains("..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'%'))
}

pub fn valid_sourcehut_owner(value: &str) -> bool {
    let body = value.strip_prefix('~').unwrap_or(value);
    valid_owner(body)
}

pub fn valid_git_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.starts_with('-')
        && !value.starts_with('/')
        && !value.ends_with('/')
        && !value.contains("..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'@' | b'+' | b'-'))
}

fn parse_https_url_host_port(url: &str, allow_query: bool) -> Option<(String, u16)> {
    if url.len() > MAX_TARBALL_URL {
        return None;
    }
    let rest = url.strip_prefix("https://")?;
    if rest
        .bytes()
        .any(|b| !b.is_ascii() || b.is_ascii_control() || b == b' ')
    {
        return None;
    }
    if rest.contains(['#', '\\', '"', '\'', '$', '`', ';', '|', '<', '>']) {
        return None;
    }
    let (authority, path_and_query) = rest.split_once('/')?;
    if authority.contains('@') {
        return None;
    }
    let (host, port) = parse_fetch_host_port(authority)?;
    let (path, query) = match path_and_query.split_once('?') {
        Some((path, query)) => {
            if !allow_query {
                return None;
            }
            (path, Some(query))
        }
        None => (path_and_query, None),
    };
    if path.is_empty()
        || path.starts_with('/')
        || path.contains("//")
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        || path.bytes().any(|b| {
            !matches!(
                b,
                b'A'..=b'Z'
                    | b'a'..=b'z'
                    | b'0'..=b'9'
                    | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'&'
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b':'
                    | b'@'
                    | b'/'
                    | b'-'
                    | b'%'
            )
        })
    {
        return None;
    }
    if let Some(query) = query
        && (query.is_empty()
            || query.bytes().any(|b| {
                !matches!(
                    b,
                    b'A'..=b'Z'
                        | b'a'..=b'z'
                        | b'0'..=b'9'
                        | b'.'
                        | b'_'
                        | b'~'
                        | b':'
                        | b'/'
                        | b'?'
                        | b'&'
                        | b'='
                        | b'+'
                        | b'-'
                        | b'%'
                )
            }))
    {
        return None;
    }
    Some((host, port))
}

pub fn valid_tarball_url(url: &str) -> bool {
    valid_tarball_url_with(url, &[])
}

pub fn valid_tarball_url_with(url: &str, extra_hosts: &[ExtraFetchHost]) -> bool {
    let Some((host, port)) = parse_https_url_host_port(url, true) else {
        return false;
    };
    (port == 443 && ALLOWED_TARBALL_HOSTS.contains(&host.as_str()))
        || extra_host_matches(extra_hosts, &host, port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    const REV_A: &str = "c9fe7d12cd78d1adcd12dd15e24432dde5b155a0";
    const REV_B: &str = "f4a03c008967841f2a0b3cb7c436fc6fc31671f6";
    const HASH_A: &str = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";
    const HASH_B: &str = "sha256-ziZn2PvCJE5JEEpqTdxXwJpPB+L3YqoCpTAMCzyaP3U=";

    fn tree(lock: Option<&str>) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        if let Some(lock) = lock {
            fs::write(source.join("flake.lock"), lock).unwrap();
        }
        (temp, source)
    }

    #[test]
    fn matches_shelter_git_urls() {
        assert_eq!(
            match_shelter_git_url(
                "https://shelter.example/nea/api.git",
                "https://shelter.example"
            ),
            Some("nea/api".into())
        );
        assert_eq!(
            match_shelter_git_url(
                "git+https://SHELTER.EXAMPLE/nea/api",
                "https://shelter.example/"
            ),
            Some("nea/api".into())
        );
        assert_eq!(
            match_shelter_git_url(
                "http://127.0.0.1:7693/demo/api.git",
                "http://127.0.0.1:7693"
            ),
            Some("demo/api".into())
        );
        assert_eq!(
            match_shelter_git_url(
                "https://other.example/nea/api.git",
                "https://shelter.example"
            ),
            None
        );
        assert_eq!(
            match_shelter_git_url(
                "https://user@shelter.example/nea/api.git",
                "https://shelter.example"
            ),
            None
        );
        assert_eq!(
            match_shelter_git_url(
                "https://shelter.example/nea/api/extra.git",
                "https://shelter.example"
            ),
            None
        );
    }

    #[test]
    fn extracts_and_validates_shelter_pins() {
        let lock = format!(
            r#"{{
              "version": 7,
              "root": "root",
              "nodes": {{
                "root": {{"inputs": {{"api": "api", "ext": "ext"}}}},
                "api": {{
                  "locked": {{
                    "type": "git",
                    "url": "https://shelter.example/nea/api.git",
                    "ref": "refs/heads/main",
                    "rev": "{REV_A}",
                    "revCount": 5,
                    "lastModified": 1700000000,
                    "narHash": "{HASH_A}"
                  }}
                }},
                "ext": {{
                  "locked": {{
                    "type": "git",
                    "url": "https://other.example/x/y.git",
                    "rev": "{REV_B}",
                    "narHash": "{HASH_B}"
                  }}
                }}
              }}
            }}"#
        );
        let (_t, source) = tree(Some(&lock));
        let pins = extract_source_pins(&source, Some("https://shelter.example")).unwrap();
        assert_eq!(
            pins.shelter,
            vec![ShelterPin {
                project_path: "nea/api".into(),
                rev: REV_A.into(),
                nar_hash: HASH_A.into(),
                dir: None,
            }]
        );
    }

    #[test]
    fn refuses_shelter_pins_with_submodules_lfs_export_ignore_or_unknown_attrs() {
        for bad_attr in [
            r#""submodules": true"#,
            r#""lfs": true"#,
            r#""exportIgnore": true"#,
            r#""mystery": "value""#,
        ] {
            let lock = format!(
                r#"{{
                  "version": 7,
                  "root": "root",
                  "nodes": {{
                    "root": {{"inputs": {{"api": "api"}}}},
                    "api": {{
                      "locked": {{
                        "type": "git",
                        "url": "https://shelter.example/nea/api.git",
                        "rev": "{REV_A}",
                        "narHash": "{HASH_A}",
                        {bad_attr}
                      }}
                    }}
                  }}
                }}"#
            );
            let (_t, source) = tree(Some(&lock));
            assert!(
                extract_source_pins(&source, Some("https://shelter.example")).is_err(),
                "{bad_attr} should be refused"
            );
        }
    }

    #[test]
    fn refuses_more_than_max_shelter_pins() {
        let mut nodes = vec![];
        let mut inputs = vec![];
        for i in 0..=MAX_SHELTER_PINS {
            let rev = format!("{i:040x}");
            nodes.push(format!(
                r#""p{i}": {{"locked": {{"type": "git", "url": "https://shelter.example/nea/p{i}.git", "rev": "{rev}", "narHash": "{HASH_A}"}}}}"#
            ));
            inputs.push(format!(r#""p{i}": "p{i}""#));
        }
        let lock = format!(
            r#"{{"version": 7, "root": "root", "nodes": {{"root": {{"inputs": {{{}}}}}, {}}}}}"#,
            inputs.join(", "),
            nodes.join(", ")
        );
        let (_t, source) = tree(Some(&lock));
        let err = extract_source_pins(&source, Some("https://shelter.example"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Shelter pinned trees"), "{err}");
    }

    #[test]
    fn extracts_git_gitlab_sourcehut_tarball_and_extra_hosts() {
        let lock = format!(
            r#"{{
              "version": 7,
              "root": "root",
              "nodes": {{
                "root": {{"inputs": {{"cb": "cb", "gl": "gl", "sr": "sr", "tb": "tb", "corp": "corp"}}}},
                "cb": {{
                  "locked": {{
                    "type": "git",
                    "url": "https://codeberg.org/alice/lib.git",
                    "ref": "refs/heads/main",
                    "rev": "{REV_A}",
                    "narHash": "{HASH_A}"
                  }}
                }},
                "gl": {{
                  "locked": {{
                    "type": "gitlab",
                    "owner": "group%2Fsub",
                    "repo": "proj",
                    "rev": "{REV_A}",
                    "narHash": "{HASH_A}"
                  }}
                }},
                "sr": {{
                  "locked": {{
                    "type": "sourcehut",
                    "owner": "~alice",
                    "repo": "tools",
                    "rev": "{REV_B}",
                    "narHash": "{HASH_B}"
                  }}
                }},
                "tb": {{
                  "locked": {{
                    "type": "tarball",
                    "url": "https://releases.nixos.org/nixpkgs/nixpkgs-25.05/nixexprs.tar.xz",
                    "narHash": "{HASH_A}"
                  }}
                }},
                "corp": {{
                  "locked": {{
                    "type": "git",
                    "url": "https://git.corp.internal:8443/team/sdk.git",
                    "rev": "{REV_B}",
                    "narHash": "{HASH_B}"
                  }}
                }}
              }}
            }}"#
        );
        let (_t, source) = tree(Some(&lock));
        let extra = [ExtraFetchHost {
            host: "git.corp.internal:8443".into(),
            allow_private: true,
        }];
        let pins = extract_source_pins_with_options(&source, None, None, &extra).unwrap();
        assert_eq!(pins.git.len(), 2);
        assert_eq!(pins.gitlab.len(), 1);
        assert_eq!(pins.gitlab[0].host, "gitlab.com");
        assert_eq!(pins.sourcehut.len(), 1);
        assert_eq!(pins.sourcehut[0].host, "git.sr.ht");
        assert_eq!(pins.tarballs.len(), 1);
    }
}
