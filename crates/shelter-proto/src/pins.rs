//! Shared validated source pin extraction from `flake.lock` and `.tack/pins.lock.json`.
//!
//! Used by both `shelter-server` and `shelter-runner` so host-side and remote-runner pin
//! extraction enforce identical reachability, `follows`, validation, and limit rules.
//!
//! Supported pin kinds:
//! - Exact GitHub, GitLab, and SourceHut pins (40-char lowercase hex `rev`, SHA-256 SRI `narHash`)
//! - Tarballs and Git repositories at HTTPS URLs of allowed hosts
//! - Shelter-hosted Git pins (`type = "git"` whose URL matches the configured Shelter origin's
//!   `/{owner}/{name}[.git]`)
//!
//! Other inputs that Nix can use, such as one on another host or with `submodules`, are named in
//! [`SourcePins::unsupported`]. A pin that Nix wouldn't write is an error.
//!
//! Lock files come from anyone who can push, so everything here takes time near-linear in the file
//! and recurses on none of it. [`flake_lock_shelter_inputs`] and [`tack_lock_shelter_inputs`] list
//! the inputs that this server hosts, with their input paths.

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

use crate::follows::{self, Follows, Found};
use crate::host_pattern::normalize_host;
use crate::http::is_valid_project_path;
use crate::ids::is_lower_hex;

/// The largest lock file that anything reads, pages and jobs alike.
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

/// Most `follows` inputs that one `flake.lock` may have. Nix walks a chain of them recursively, so a
/// longer one could crash the Nix that reads the file.
pub const MAX_FOLLOWS: usize = 10_000;

/// How many inputs deep a lock file is searched for the ones that this server hosts.
pub const MAX_INPUT_DEPTH: usize = follows::MAX_PATH;

/// Most inputs hosted on this server that are listed of one lock file.
pub const MAX_LISTED_INPUTS: usize = 64;

/// Most problems of a lock file, and most inputs without support, that are named.
const MAX_NAMED: usize = 16;

pub const LOCK_VERSIONS: std::ops::RangeInclusive<i64> = 5..=7;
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
    /// The inputs that a check can't fetch, as a sentence each. A build that uses one fails inside
    /// Nix, whose message doesn't say why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<String>,
}

/// The pins of the lock files of one checkout, by what they fetch.
#[derive(Default)]
struct Collected {
    github: BTreeMap<(String, String, String), String>,
    tarballs: BTreeMap<String, String>,
    git: BTreeMap<(String, String, Option<String>), String>,
    gitlab: BTreeMap<(String, String, String, String), String>,
    sourcehut: BTreeMap<(String, String, String, String), String>,
    shelter: BTreeMap<(String, String, Option<String>), String>,
    unsupported: Vec<String>,
}

impl Collected {
    /// Records that a check can't fetch the input `name` of `file`: `what` says what it is, and why.
    fn unsupported(&mut self, file: &str, name: &str, what: &str) {
        // The names in a Tack lock file have no limit.
        let name: String = name.chars().take(200).collect();
        match self.unsupported.len().cmp(&MAX_NAMED) {
            std::cmp::Ordering::Less => self
                .unsupported
                .push(format!("{file} input {name:?} is {what}")),
            std::cmp::Ordering::Equal => self
                .unsupported
                .push("there are more inputs that checks cannot fetch".to_owned()),
            std::cmp::Ordering::Greater => {}
        }
    }
}

/// Extracts all validated pins from `source/flake.lock` and `source/.tack/pins.lock.json`.
///
/// When `shelter_origin` is `Some(origin)` (e.g. `"https://shelter.example"`), locked `type = "git"`
/// inputs targeting `{origin}/{owner}/{name}[.git]` are extracted into [`SourcePins::shelter`]
/// and strictly validated.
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
    let mut pins = Collected::default();
    collect_flake_lock(source, normalized_origin.as_deref(), extra_hosts, &mut pins)?;
    collect_tack_lock(
        source,
        groups,
        normalized_origin.as_deref(),
        extra_hosts,
        &mut pins,
    )?;
    let Collected {
        github,
        tarballs,
        git,
        gitlab,
        sourcehut,
        shelter,
        unsupported,
    } = pins;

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
        unsupported,
    })
}

/// The Git URL of a project on this server, as a lock file names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShelterGitUrl {
    /// `owner/name`, or `owner/name+slug` for a subproject, without `.git`.
    pub project_path: String,
    /// The `?dir=` that older versions of Nix leave in the URL, besides the `dir` attribute.
    pub dir: Option<String>,
}

/// Matches a Git input URL against `shelter_origin`, giving the project's path when the URL is of
/// this server ([`parse_shelter_git_url`]).
pub fn match_shelter_git_url(raw_url: &str, shelter_origin: &str) -> Option<String> {
    Some(parse_shelter_git_url(raw_url, shelter_origin)?.project_path)
}

/// Reads the URL of a project on the server at `shelter_origin`.
///
/// It is an `http://` or `https://` URL, with an optional `git+` prefix, the scheme, host, and port
/// of the origin, no userinfo and no fragment, and the path of a project. `dir` is the only query
/// parameter it may have.
pub fn parse_shelter_git_url(raw_url: &str, shelter_origin: &str) -> Option<ShelterGitUrl> {
    shelter_git_url(raw_url, &normalize_origin(shelter_origin)?)
}

fn shelter_git_url(raw_url: &str, origin: &str) -> Option<ShelterGitUrl> {
    let url = raw_url.strip_prefix("git+").unwrap_or(raw_url);
    let (url, dir) = split_dir_query(url)?;
    let (scheme, rest) = url.split_once("://")?;
    let (authority, path) = rest.split_once('/')?;
    if authority.contains('@') || path.contains('#') {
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
    is_valid_project_path(path).then(|| ShelterGitUrl {
        project_path: path.to_owned(),
        dir,
    })
}

/// Splits `?dir=…` off `url`; `None` if it has another query, or a directory that is unsafe.
fn split_dir_query(url: &str) -> Option<(&str, Option<String>)> {
    let Some((url, query)) = url.split_once('?') else {
        return Some((url, None));
    };
    let dir = percent_decode(query.strip_prefix("dir=")?)?;
    valid_dir(&dir).then_some((url, Some(dir)))
}

/// Decodes a query value; `None` if it isn't one value of valid UTF-8.
fn percent_decode(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut rest = value.bytes();
    while let Some(byte) = rest.next() {
        bytes.push(match byte {
            b'&' | b'#' | b'+' => return None,
            b'%' => {
                let digits = [rest.next()?, rest.next()?];
                u8::from_str_radix(std::str::from_utf8(&digits).ok()?, 16).ok()?
            }
            byte => byte,
        });
    }
    String::from_utf8(bytes).ok()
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

impl ParsedLockRef {
    /// Whether it is a `path` input that is part of the flake above it, and so of its tree.
    fn is_relative_path(&self) -> bool {
        self.attrs
            .iter()
            .any(|(name, value)| name == "path" && !value.starts_with('/'))
    }
}

fn collect_flake_lock(
    source: &Path,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
    pins: &mut Collected,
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
        collect_pin(
            &key,
            kind,
            &locked,
            shelter_origin,
            extra_hosts,
            "flake.lock",
            pins,
        )?;
    }
    Ok(())
}

/// Adds the pin of the input `name` of `file`, which is `locked` with the type `kind`. One that Nix
/// can use and a check can't fetch is only recorded: not every output needs every input.
fn collect_pin(
    name: &str,
    kind: &str,
    locked: &ParsedLockRef,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
    file: &str,
    pins: &mut Collected,
) -> anyhow::Result<()> {
    let url = locked.url.as_deref().unwrap_or_default();
    let of_shelter = (kind == "git")
        .then(|| shelter_git_url(url, shelter_origin?))
        .flatten();
    if let Some(what) = unfetchable(kind, locked, of_shelter.is_some(), extra_hosts) {
        pins.unsupported(file, name, &what);
        return Ok(());
    }
    match (kind, of_shelter) {
        ("github", _) => {
            let pin = extract_github_pin(name, locked, file)?;
            insert_github_pin(&mut pins.github, pin, file)
        }
        ("tarball", _) => {
            let pin = extract_tarball_pin(name, locked, extra_hosts, file)?;
            insert_tarball_pin(&mut pins.tarballs, pin, file)
        }
        ("git", Some(found)) => {
            let pin = extract_shelter_pin(name, locked, found, file)?;
            insert_shelter_pin(&mut pins.shelter, pin, file)
        }
        ("git", None) => {
            let pin = extract_git_pin(name, locked, extra_hosts, file)?;
            insert_git_pin(&mut pins.git, pin, file)
        }
        ("gitlab", _) => {
            let pin = extract_gitlab_pin(name, locked, extra_hosts, file)?;
            insert_gitlab_pin(&mut pins.gitlab, pin, file)
        }
        ("sourcehut", _) => {
            let pin = extract_sourcehut_pin(name, locked, extra_hosts, file)?;
            insert_sourcehut_pin(&mut pins.sourcehut, pin, file)
        }
        // A directory of the source itself.
        _ => Ok(()),
    }
}

/// What an input of the type `kind` is if checks can't fetch it, and why they can't.
fn unfetchable(
    kind: &str,
    locked: &ParsedLockRef,
    of_shelter: bool,
    extra_hosts: &[ExtraFetchHost],
) -> Option<String> {
    let cannot = |what: String| Some(format!("{what}, which checks cannot fetch"));
    let label = match kind {
        "github" => "a GitHub input",
        "gitlab" => "a GitLab input",
        "sourcehut" => "a SourceHut input",
        "git" => "a Git input",
        "tarball" => "a tarball",
        "path" if locked.is_relative_path() => return None,
        kind => {
            let kind: String = kind.chars().take(40).collect();
            return cannot(format!("a {kind:?} input"));
        }
    };
    let attr = |name: &str| {
        let mut attrs = locked.attrs.iter();
        attrs.find(|attr| attr.0 == name).map(|attr| &*attr.1)
    };
    let source = match kind {
        "git" if of_shelter => None,
        "git" => {
            let url = locked.url.as_deref().and_then(split_dir_query);
            let source = url.and_then(|(url, _)| parse_https_url_host_port(url, false));
            Some((source, ALLOWED_GIT_HOSTS))
        }
        "tarball" => {
            let url = locked.url.as_deref();
            let source = url.and_then(|url| parse_https_url_host_port(url, true));
            Some((source, ALLOWED_TARBALL_HOSTS))
        }
        "github" => match attr("host") {
            Some(host) if !host.eq_ignore_ascii_case("github.com") => {
                let host: String = host.chars().take(100).collect();
                return cannot(format!("{label} on the host {host:?}"));
            }
            _ => None,
        },
        "gitlab" => {
            let host = attr("host").unwrap_or(DEFAULT_GITLAB_HOST);
            Some((parse_fetch_host_port(host), &[DEFAULT_GITLAB_HOST][..]))
        }
        _ => {
            let host = attr("host").unwrap_or(DEFAULT_SOURCEHUT_HOST);
            Some((parse_fetch_host_port(host), &[DEFAULT_SOURCEHUT_HOST][..]))
        }
    };
    match source {
        Some((None, _)) if matches!(kind, "git" | "tarball") => {
            return cannot(format!("{label} without a plain HTTPS URL"));
        }
        Some((None, _)) => return cannot(format!("{label} on an invalid host")),
        Some((Some((host, port)), usual)) if !host_allowed(&host, port, usual, extra_hosts) => {
            return Some(format!(
                "{label} from {}, which is not an allowed host: a maintainer can add it to the \
                 \"Extra source fetch hosts\" in the project's settings",
                host_with_port(&host, port)
            ));
        }
        _ => {}
    }
    if kind == "git"
        && !of_shelter
        && locked
            .ref_name
            .as_deref()
            .is_some_and(|r| !valid_git_ref(r))
    {
        let name = locked.ref_name.iter().flat_map(|name| name.chars());
        let name: String = name.take(100).collect();
        return cannot(format!("{label} on the ref {name:?}"));
    }
    // The tree of a tarball depends on nothing but its URL.
    let changes_tree = |(name, value): &&(String, String)| match name.as_str() {
        "dir" | "treeHash" => false,
        "host" => kind == "git",
        "revCount" | "shallow" | "allRefs" => kind != "git",
        "submodules" | "lfs" | "exportIgnore" => kind != "git" || value != "false",
        _ => true,
    };
    let (name, _) = locked
        .attrs
        .iter()
        .filter(|_| kind != "tarball")
        .find(changes_tree)?;
    let name: String = name.chars().take(40).collect();
    cannot(format!("{label} with the attribute {name:?}"))
}

fn host_allowed(host: &str, port: u16, usual: &[&str], extra_hosts: &[ExtraFetchHost]) -> bool {
    (port == 443 && usual.contains(&host)) || extra_host_matches(extra_hosts, host, port)
}

/// `host`, with `port` unless that is the one of HTTPS.
fn host_with_port(host: &str, port: u16) -> String {
    if port == 443 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    }
}

/// Whether Nix can use the `flake.lock` in `text`: `Err` says what is wrong with it, e.g. an input
/// that follows one that doesn't exist.
pub fn check_flake_lock(text: &str) -> Result<(), String> {
    parse_reachable_flake_nodes(text).map(|_| ())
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
    follows::check_sizes(nodes)?;
    if !nodes.contains_key(root) {
        return Err(format!("has no node for its root {root:?}"));
    }

    let mut problems = Problems::default();
    let mut follows = Follows::new(nodes, root);
    let mut followers: Vec<(&str, &str, usize)> = Vec::new();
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
                        let path: Option<Vec<String>> =
                            arr.iter().map(|v| v.as_str().map(str::to_owned)).collect();
                        match path {
                            Some(path) if followers.len() < MAX_FOLLOWS => {
                                followers.push((key, name.as_str(), follows.path(&path)));
                            }
                            Some(_) => {
                                return Err(format!(
                                    "has more than {MAX_FOLLOWS} inputs that follow another"
                                ));
                            }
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
    follows.resolve();
    let mut steps = follows::CHECK_STEPS;
    for (node, input, id) in followers {
        match follows.find(id, &mut steps) {
            (_, false) => return Err("has follows paths too long to check".to_owned()),
            (Found::At(Some(_)), true) => {}
            (Found::At(None), true) => problems.push(format!(
                "input {input:?} of {node:?} follows {:?}, which does not exist",
                follows.names(id).join("/")
            )),
            (Found::Cycle(cycle), true) => problems.push(format!(
                "input {input:?} of {node:?} follows a cycle: {}",
                cycle.unwrap_or_default()
            )),
        }
    }
    problems.check()?;
    Ok((root.to_owned(), result))
}

/// What is wrong with a lock file. Only the first [`MAX_NAMED`] problems are named.
#[derive(Default)]
struct Problems {
    named: Vec<String>,
    more: usize,
}

impl Problems {
    fn push(&mut self, problem: String) {
        if self.named.len() < MAX_NAMED {
            self.named.push(problem);
        } else {
            self.more += 1;
        }
    }

    fn check(self) -> Result<(), String> {
        if self.named.is_empty() {
            return Ok(());
        }
        let more = match self.more {
            0 => String::new(),
            more => format!("; and {more} more"),
        };
        Err(format!(
            "lock graph Nix cannot use: {}{more}",
            self.named.join("; ")
        ))
    }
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

fn collect_tack_lock(
    source: &Path,
    groups: Option<&HashSet<String>>,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
    pins: &mut Collected,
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
    let config = match read_lock(&tack_dir.join("pins.toml"))? {
        Some(toml_text) => crate::toml_text::parse(&toml_text).ok(),
        None => None,
    };
    let (omitted, declared_groups) = config
        .as_ref()
        .map(tack_groups_and_omits)
        .unwrap_or_default();

    let json: JsonValue = serde_json::from_str(&text).map_err(|err| {
        anyhow::anyhow!(
            "{} is not a supported tack lock file: {err}",
            path.display()
        )
    })?;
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
            if let (Some(allowed_groups), Some(group)) = (groups, *pin_group)
                && !allowed_groups.contains(group)
            {
                continue;
            }
        }
        let parsed = parse_tack_entry(entry_obj);
        let kind = parsed.kind.as_deref().with_context(|| {
            format!(".tack/pins.lock.json input {name:?} has a locked reference without a type")
        })?;
        collect_pin(
            name,
            kind,
            &parsed,
            shelter_origin,
            extra_hosts,
            ".tack/pins.lock.json",
            pins,
        )?;
    }
    Ok(())
}

/// The names of the inputs that `pins.toml` leaves out, and the group of each that it declares. They
/// borrow from it: a group can have as many inputs as fit in the file.
type TackOmitAndGroups<'a> = (HashSet<&'a str>, Option<BTreeMap<&'a str, Option<&'a str>>>);

fn tack_groups_and_omits(root: &toml::Table) -> TackOmitAndGroups<'_> {
    let omitted = root
        .get("omit_inputs")
        .and_then(TomlValue::as_table)
        .and_then(|omit| omit.get("names"))
        .and_then(TomlValue::as_array);
    let omitted = omitted
        .into_iter()
        .flatten()
        .filter_map(TomlValue::as_str)
        .collect();
    let mut declared: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    if let Some(inputs) = root.get("inputs").and_then(TomlValue::as_table) {
        for (name, entry) in inputs {
            let Some(table) = entry.as_table() else {
                continue;
            };
            if is_tack_nested_group(table) {
                for (pin_name, pin_val) in table {
                    if pin_val.is_table() && !TACK_RESERVED_NAMES.contains(&pin_name.as_str()) {
                        declared.insert(pin_name, Some(name));
                    }
                }
            } else if !TACK_RESERVED_NAMES.contains(&name.as_str()) {
                declared.insert(name, table.get("group").and_then(TomlValue::as_str));
            }
        }
    }
    (omitted, Some(declared))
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
            // [`unfetchable`] has checked the others.
            _ => {}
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

/// `url` without the `?dir=` that older versions of Nix leave in it, if its host is allowed.
fn allowed_git_url<'a>(url: &'a str, extra_hosts: &[ExtraFetchHost]) -> Option<&'a str> {
    let (url, _) = split_dir_query(url)?;
    let (host, port) = parse_https_url_host_port(url, false)?;
    host_allowed(&host, port, ALLOWED_GIT_HOSTS, extra_hosts).then_some(url)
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
        .and_then(|url| allowed_git_url(url, extra_hosts))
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
            // [`unfetchable`] has checked the others.
            _ => {}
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
            // [`unfetchable`] has checked the others.
            _ => {}
        }
    }
    let Some((parsed_host, port)) = parse_fetch_host_port(&host) else {
        bail!("{origin} input {node:?} has an invalid GitLab host {host:?}");
    };
    ensure!(
        host_allowed(&parsed_host, port, &[DEFAULT_GITLAB_HOST], extra_hosts),
        "{origin} input {node:?} targets unallowlisted GitLab host {host:?}"
    );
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
        host: host_with_port(&parsed_host, port),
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
            // [`unfetchable`] has checked the others.
            _ => {}
        }
    }
    let Some((parsed_host, port)) = parse_fetch_host_port(&host) else {
        bail!("{origin} input {node:?} has an invalid SourceHut host {host:?}");
    };
    ensure!(
        host_allowed(&parsed_host, port, &[DEFAULT_SOURCEHUT_HOST], extra_hosts),
        "{origin} input {node:?} targets unallowlisted SourceHut host {host:?}"
    );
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
        host: host_with_port(&parsed_host, port),
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        rev: rev.to_owned(),
        nar_hash: normalize_sha256_sri(nar_hash),
    })
}

fn extract_shelter_pin(
    node: &str,
    locked: &ParsedLockRef,
    url: ShelterGitUrl,
    origin: &str,
) -> anyhow::Result<ShelterPin> {
    let rev = locked
        .rev
        .as_deref()
        .filter(|rev| valid_rev(rev))
        .with_context(|| {
            format!("{origin} Shelter input {node:?} is not locked to an exact 40-character commit")
        })?;
    let nar_hash = locked
        .nar_hash
        .as_deref()
        .filter(|hash| valid_sha256_sri(hash))
        .with_context(|| format!("{origin} Shelter input {node:?} has no SRI SHA-256 narHash"))?;
    let mut dir = url.dir;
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
            // [`unfetchable`] has checked the others.
            _ => {}
        }
    }
    Ok(ShelterPin {
        project_path: url.project_path,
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

// ---------- Inputs hosted on this server ----------

/// An input of a lock file that this server hosts, at an exact commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockedShelterInput {
    /// The names of the inputs from the root to it, e.g. `["api", "core"]`.
    pub path: Vec<String>,
    /// The path of the project that it is of.
    pub project_path: String,
    /// 40-character lowercase hex commit ID.
    pub rev: String,
    /// The flake itself names the commit (`original.rev`), so the lock file can't move it.
    pub fixed: bool,
    /// An input that this server hosts, too, brings it.
    pub inherited: bool,
}

/// The inputs of a lock file that this server hosts, by path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockedShelterInputs {
    /// At most [`MAX_LISTED_INPUTS`], each at most [`MAX_INPUT_DEPTH`] inputs deep.
    pub inputs: Vec<LockedShelterInput>,
    /// The file may have more of them.
    pub more: bool,
}

/// Lists the inputs of the `flake.lock` in `text` that the server at `origin` hosts. An input that
/// several others share is listed once, at its shortest path, and one that follows another isn't.
/// `Err` says what the file is instead of a lock file.
pub fn flake_lock_shelter_inputs(text: &str, origin: &str) -> Result<LockedShelterInputs, String> {
    struct Reached<'a> {
        key: &'a str,
        /// The input above it in the list, and its name there.
        above: Option<(usize, &'a str)>,
        depth: usize,
        inherited: bool,
    }
    let json: JsonValue =
        serde_json::from_str(text).map_err(|err| format!("is not valid JSON: {err}"))?;
    let root = json
        .get("root")
        .and_then(JsonValue::as_str)
        .ok_or("has no root node")?;
    let nodes = json
        .get("nodes")
        .and_then(JsonValue::as_object)
        .ok_or("has no nodes")?;
    follows::check_sizes(nodes)?;
    let origin = normalize_origin(origin).unwrap_or_default();

    let mut found = LockedShelterInputs::default();
    let mut seen = HashSet::from([root]);
    let mut reached = vec![Reached {
        key: root,
        above: None,
        depth: 0,
        inherited: false,
    }];
    let mut next = 0;
    while next < reached.len() {
        let at = next;
        next += 1;
        let Reached {
            key,
            depth,
            mut inherited,
            ..
        } = reached[at];
        let Some(node) = nodes.get(key).and_then(JsonValue::as_object) else {
            continue;
        };
        let locked = node.get("locked").and_then(JsonValue::as_object);
        if at != 0
            && let Some((project_path, rev)) =
                locked.and_then(|locked| shelter_rev(locked, &origin))
        {
            if found.inputs.len() == MAX_LISTED_INPUTS {
                found.more = true;
                break;
            }
            let mut path = Vec::with_capacity(depth);
            let mut above = reached[at].above;
            while let Some((parent, name)) = above {
                path.push(name.to_owned());
                above = reached[parent].above;
            }
            path.reverse();
            found.inputs.push(LockedShelterInput {
                path,
                project_path,
                rev,
                fixed: node.get("original").and_then(|it| it.get("rev")).is_some(),
                inherited,
            });
            inherited = true;
        }
        let children = (node.get("inputs").and_then(JsonValue::as_object))
            .into_iter()
            .flatten()
            .filter_map(|(name, child)| Some((name.as_str(), child.as_str()?)));
        for (name, child) in children {
            if depth == MAX_INPUT_DEPTH {
                found.more = true;
                break;
            }
            if seen.insert(child) {
                reached.push(Reached {
                    key: child,
                    above: Some((at, name)),
                    depth: depth + 1,
                    inherited,
                });
            }
        }
    }
    found.inputs.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// [`flake_lock_shelter_inputs`] of the Tack lock file in `text`, whose inputs are all direct ones.
pub fn tack_lock_shelter_inputs(text: &str, origin: &str) -> Result<LockedShelterInputs, String> {
    let json: JsonValue =
        serde_json::from_str(text).map_err(|err| format!("is not valid JSON: {err}"))?;
    let entries = json.as_object().ok_or("is not a JSON object")?;
    let origin = normalize_origin(origin).unwrap_or_default();
    let mut found = LockedShelterInputs::default();
    for (name, entry) in entries {
        if TACK_RESERVED_NAMES.contains(&name.as_str()) {
            continue;
        }
        let Some((project_path, rev)) = entry
            .as_object()
            .and_then(|locked| shelter_rev(locked, &origin))
        else {
            continue;
        };
        if found.inputs.len() == MAX_LISTED_INPUTS {
            found.more = true;
            break;
        }
        found.inputs.push(LockedShelterInput {
            path: vec![name.clone()],
            project_path,
            rev,
            fixed: false,
            inherited: false,
        });
    }
    Ok(found)
}

/// The project and the commit of a `locked` Git input that the server at `origin` hosts.
fn shelter_rev(locked: &JsonMap<String, JsonValue>, origin: &str) -> Option<(String, String)> {
    let text = |name: &str| locked.get(name).and_then(JsonValue::as_str);
    let rev = text("rev").filter(|rev| valid_rev(rev))?;
    let url = text("url").filter(|_| text("type") == Some("git"))?;
    Some((shelter_git_url(url, origin)?.project_path, rev.to_owned()))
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

/// Whether `value` names a directory of the source without `..`. Nix writes it to a lock file as it
/// got it, such as `./sub/`.
pub fn valid_dir(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.starts_with('/')
        && !value.contains(|c: char| c == '\\' || c.is_ascii_control())
        && value.split('/').all(|part| part != "..")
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
    if host.starts_with(['-', '['])
        || host.ends_with(['-', '.'])
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return None;
    }
    Some((normalize_host(host)?, port))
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
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'@' | b'+' | b'-')
        })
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
    host_allowed(&host, port, ALLOWED_TARBALL_HOSTS, extra_hosts)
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

    /// The lock file of a flake with one input, locked as `locked`.
    fn lock_of(locked: &str) -> String {
        format!(
            r#"{{"version": 7, "root": "root", "nodes": {{
                "root": {{"inputs": {{"it": "it"}}}}, "it": {{"locked": {{{locked}}}}}
            }}}}"#
        )
    }

    /// One input that a check can't fetch fails no job, and the log says which it is and why.
    #[test]
    fn inputs_that_checks_cannot_fetch_are_named() {
        let pin = format!(r#""rev": "{REV_A}", "narHash": "{HASH_A}""#);
        let setting = "which is not an allowed host: a maintainer can add it to the \
                       \"Extra source fetch hosts\" in the project's settings";
        let cannot = "which checks cannot fetch";
        let own = r#""type": "git", "url": "https://shelter.example/nea/api.git""#;
        let git = r#""type": "git", "url": "https://github.com/o/r""#;
        let cases = [
            (
                r#""type": "tarball", "url": "https://api.flakehub.com/f/x.tar.gz?rev=1&revCount=2""#,
                format!("a tarball from api.flakehub.com, {setting}"),
            ),
            (
                r#""type": "tarball", "url": "http://releases.nixos.org/x.tar.gz""#,
                format!("a tarball without a plain HTTPS URL, {cannot}"),
            ),
            (
                r#""type": "git", "url": "https://git.corp.example:8443/x""#,
                format!("a Git input from git.corp.example:8443, {setting}"),
            ),
            (
                r#""type": "git", "url": "ssh://git@github.com/o/r""#,
                format!("a Git input without a plain HTTPS URL, {cannot}"),
            ),
            (
                r##""type": "git", "url": "https://github.com/o/r", "ref": "refs/heads/fix/#12""##,
                format!("a Git input on the ref \"refs/heads/fix/#12\", {cannot}"),
            ),
            (
                r#""type": "gitlab", "owner": "o", "repo": "r", "host": "gitlab.gnome.org""#,
                format!("a GitLab input from gitlab.gnome.org, {setting}"),
            ),
            (
                r#""type": "sourcehut", "owner": "~o", "repo": "r", "host": "hut.example""#,
                format!("a SourceHut input from hut.example, {setting}"),
            ),
            (
                r#""type": "github", "owner": "o", "repo": "r", "host": "ghe.example""#,
                format!("a GitHub input on the host \"ghe.example\", {cannot}"),
            ),
            (
                r#""type": "hg", "url": "https://hg.example/x""#,
                format!("a \"hg\" input, {cannot}"),
            ),
            (
                r#""type": "path", "path": "/home/o/r""#,
                format!("a \"path\" input, {cannot}"),
            ),
        ];
        let unsupported = |locked: &str| {
            let (_t, source) = tree(Some(&lock_of(&format!("{locked}, {pin}"))));
            let pins = extract_source_pins(&source, Some("https://shelter.example")).unwrap();
            let [named] = &pins.unsupported[..] else {
                panic!("{locked}: {pins:?}")
            };
            let only = SourcePins {
                unsupported: pins.unsupported.clone(),
                ..SourcePins::default()
            };
            assert_eq!(pins, only);
            named.clone()
        };
        for (locked, what) in cases {
            assert_eq!(
                unsupported(locked),
                format!("flake.lock input \"it\" is {what}")
            );
        }
        for source in [own, git] {
            for (name, value) in [
                ("submodules", "true"),
                ("lfs", "true"),
                ("exportIgnore", "true"),
                ("mystery", "\"x\""),
            ] {
                let named = unsupported(&format!("{source}, \"{name}\": {value}"));
                let what = format!("a Git input with the attribute \"{name}\", {cannot}");
                assert_eq!(named, format!("flake.lock input \"it\" is {what}"));
            }
        }
        // What Nix writes for the usual host and without submodules is a pin.
        for locked in [
            format!("{git}, \"submodules\": false"),
            r#""type": "github", "owner": "o", "repo": "r", "host": "github.com""#.to_owned(),
        ] {
            let (_t, source) = tree(Some(&lock_of(&format!("{locked}, {pin}"))));
            let pins = extract_source_pins(&source, None).unwrap();
            assert_eq!(
                (pins.github.len() + pins.git.len(), pins.unsupported.len()),
                (1, 0)
            );
        }
        // Shelter exports the commit of its own projects, whatever the ref. Nix writes `dir` as it is.
        let accepted = |locked: &str| {
            let (_t, source) = tree(Some(&lock_of(&format!("{locked}, {pin}"))));
            let pins = extract_source_pins(&source, Some("https://shelter.example"));
            pins.map(|pins| {
                (
                    pins.git.len() + pins.shelter.len() + pins.github.len(),
                    pins.unsupported.len(),
                )
            })
        };
        let forge = r#""type": "github", "owner": "o", "repo": "r""#;
        assert_eq!(
            accepted(&format!("{own}, \"ref\": \"refs/heads/fix/#12\"")).unwrap(),
            (1, 0)
        );
        for source in [own, git, forge] {
            for dir in ["./sub", "sub/", ".", "a//b", "a/./b"] {
                let locked = format!("{source}, \"dir\": \"{dir}\"");
                assert_eq!(accepted(&locked).unwrap(), (1, 0), "{locked}");
            }
            for dir in ["", "/a", "..", "./../a", "a/../b", "a\\\\b"] {
                let locked = format!("{source}, \"dir\": \"{dir}\"");
                assert!(accepted(&locked).is_err(), "{locked}");
            }
        }
        // With its host allowed, too.
        let extra = [ExtraFetchHost {
            host: "api.flakehub.com".into(),
            allow_private: false,
        }];
        let (_t, source) = tree(Some(&lock_of(&format!(
            r#""type": "tarball", "url": "https://api.flakehub.com/f/x.tar.gz", {pin}"#
        ))));
        let pins = extract_source_pins_with_options(&source, None, None, &extra).unwrap();
        assert_eq!((pins.tarballs.len(), pins.unsupported.len()), (1, 0));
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

    /// Runs `work` on a thread with the stack of a Tokio worker, which must end soon.
    fn on_small_stack<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let start = std::time::Instant::now();
        let thread = std::thread::Builder::new().stack_size(2 << 20);
        let done = thread.spawn(work).unwrap().join().unwrap();
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
        done
    }

    /// A lock file whose root has the inputs `a0` to `a{hops - 1}`, each following the next one.
    fn follows_chain(hops: usize) -> String {
        let inputs: Vec<String> = (0..hops)
            .map(|at| format!(r#""a{at}":["a{}"]"#, at + 1))
            .collect();
        format!(
            r#"{{"version":7,"root":"r","nodes":{{"r":{{"inputs":{{{}}}}}}}}}"#,
            inputs.join(",")
        )
    }

    #[test]
    fn a_follows_chain_as_long_as_the_file_is_an_error() {
        let lock = follows_chain(100_000);
        assert!(lock.len() <= MAX_LOCK_FILE_BYTES);
        let error = on_small_stack(move || {
            let (_t, source) = tree(Some(&lock));
            extract_source_pins(&source, None).unwrap_err().to_string()
        });
        assert!(error.contains("inputs that follow another"), "{error}");

        // The file limit aside, neither a longer chain nor the longest allowed one recurses.
        for hops in [150_000, MAX_FOLLOWS] {
            let lock = follows_chain(hops);
            let error = on_small_stack(move || parse_reachable_flake_nodes(&lock).err());
            let error = error.expect("the last input follows one that doesn't exist");
            assert!(error.len() < 4096, "{error}");
        }
    }

    #[test]
    fn hostile_tack_files_take_little_time_and_stack() {
        let read = |toml: String, lock: String| {
            on_small_stack(move || {
                let (_t, source) = tree(None);
                std::fs::create_dir_all(source.join(".tack")).unwrap();
                std::fs::write(source.join(".tack/pins.toml"), toml).unwrap();
                std::fs::write(source.join(".tack/pins.lock.json"), lock).unwrap();
                extract_source_pins(&source, None)
            })
        };
        let lines: String = (0..150_000).map(|at| format!("a{at}={{}}\n")).collect();
        let key = vec!["a"; 80].join(".");
        for toml in [
            // The name of a group with many inputs.
            format!("[inputs.{}]\n{lines}", "g".repeat(400_000)),
            format!("[inputs.{}]\n{lines}", "g".repeat(200)),
            // Thousands of levels.
            format!("{}a=1{}", format!("{key}={{").repeat(80), "}".repeat(80)),
        ] {
            assert!(toml.len() <= MAX_LOCK_FILE_BYTES);
            assert_eq!(read(toml, "{}".to_owned()).unwrap(), SourcePins::default());
        }
        let name = "n".repeat(100_000);
        let entries: Vec<String> = (0..19)
            .map(|at| format!(r#""{name}{at}":{{"type":"other"}}"#))
            .collect();
        let pins = read(String::new(), format!("{{{}}}", entries.join(",")));
        let named: usize = pins.unwrap().unsupported.iter().map(String::len).sum();
        assert!(named < 10_000, "{named}");
    }

    #[test]
    fn long_paths_and_names_are_refused_before_they_are_walked() {
        let list = |names: &[&str], len: usize| {
            let names: Vec<String> = (0..len)
                .map(|at| format!("{:?}", names[at % names.len()]))
                .collect();
            names.join(",")
        };
        let lock = |a: usize, b: usize| {
            format!(
                r#"{{"version":7,"root":"r","nodes":{{
                    "r":{{"inputs":{{"n":"n","x":[{}],"q":[{}]}}}},
                    "n":{{"inputs":{{"r":"n"}},"locked":{{"type":"path","path":"./n"}}}}
                }}}}"#,
                format!(r#""n",{}"#, list(&["r"], a)),
                format!(r#""x",{}"#, list(&["r"], b))
            )
        };
        let read = |lock: String| {
            on_small_stack(move || {
                let listed = flake_lock_shelter_inputs(&lock, "https://x.example").err();
                (parse_reachable_flake_nodes(&lock).err(), listed)
            })
        };
        // Each step of `q` would walk all of `x`.
        let start = std::time::Instant::now();
        let long = lock(200_000, 200_000);
        assert!(long.len() <= MAX_LOCK_FILE_BYTES);
        let (error, listed) = read(long);
        assert!(error.unwrap().contains("more than 64 names"));
        assert!(listed.unwrap().contains("more than 64 names"));
        let most = MAX_INPUT_DEPTH - 1;
        assert_eq!(read(lock(most, most)).0, None);

        let name = "n".repeat(1_000_000);
        for inputs in [
            format!(r#""{name}":"n""#),
            format!(r#""a":"{name}""#),
            format!(r#""a":["{name}"]"#),
        ] {
            let lock = format!(
                r#"{{"version":7,"root":"r","nodes":{{"r":{{"inputs":{{{inputs}}}}},"n":{{}}}}}}"#
            );
            let (error, listed) = read(lock);
            assert!(error.unwrap().contains("bytes") && listed.unwrap().contains("bytes"));
        }

        // The most that the limits allow: many long paths, each through another one.
        let path = list(&["r"], most);
        let inputs: Vec<String> = (0..5_000)
            .map(|at| format!(r#""a{at}":["a{}",{path}]"#, at + 1))
            .chain([r#""a5000":"n","n":"n""#.to_owned()])
            .collect();
        let lock = format!(
            r#"{{"version":7,"root":"r","nodes":{{"r":{{"inputs":{{{}}}}},"n":{{"inputs":{{"r":"n"}}}}}}}}"#,
            inputs.join(",")
        );
        assert!(lock.len() <= MAX_LOCK_FILE_BYTES);
        assert_eq!(read(lock).0, None);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn follows_lead_through_other_follows_and_name_cycles() {
        let lock = |inputs: &str| {
            format!(
                r#"{{"version":7,"root":"r","nodes":{{
                    "r":{{"inputs":{inputs}}},
                    "a":{{"inputs":{{"n":["b","n"]}},"locked":{{"type":"path","path":"./a"}}}},
                    "b":{{"inputs":{{"n":"n"}},"locked":{{"type":"path","path":"./b"}}}},
                    "n":{{"locked":{{"type":"path","path":"./n"}}}}
                }}}}"#
            )
        };
        let read = |inputs: &str| parse_reachable_flake_nodes(&lock(inputs)).map(|_| ());
        assert_eq!(read(r#"{"a":"a","b":"b","c":["a","n"],"d":["c"]}"#), Ok(()));
        let cycle = read(r#"{"a":"a","b":"b","c":["d"],"d":["c"]}"#).unwrap_err();
        assert!(cycle.contains("follows a cycle: d -> c -> d"), "{cycle}");
        let missing = read(r#"{"a":"a","b":"b","c":["a","x"]}"#).unwrap_err();
        assert!(missing.contains(r#"follows "a/x", which does not exist"#));
    }

    #[test]
    fn urls_of_this_server_may_name_a_directory_and_any_valid_project() {
        let origin = "https://shelter.example";
        let read = |url: &str| {
            parse_shelter_git_url(url, origin).map(|found| (found.project_path, found.dir))
        };
        let url = |rest: &str| format!("{origin}/{rest}");
        assert_eq!(
            read(&url("nea/api.git?dir=nix%2Fsub")),
            Some(("nea/api".into(), Some("nix/sub".into())))
        );
        assert_eq!(read(&url("_nea/-api")), Some(("_nea/-api".into(), None)));
        assert_eq!(
            read(&url("nea/api+wiki.git")),
            Some(("nea/api+wiki".into(), None))
        );
        for bad in [
            "nea/api?dir=..%2Fup",
            "nea/api?ref=main",
            "nea/api?dir=a&ref=b",
            "nea/.api",
            "nea/api#x",
        ] {
            assert_eq!(read(&url(bad)), None, "{bad}");
        }

        let lock = format!(
            r#"{{"version":7,"root":"root","nodes":{{
                "root":{{"inputs":{{"api":"api"}}}},
                "api":{{"locked":{{"type":"git","url":"{origin}/nea/api.git?dir=sub","rev":"{REV_A}","narHash":"{HASH_A}"}}}}
            }}}}"#
        );
        let (_t, source) = tree(Some(&lock));
        let pins = extract_source_pins(&source, Some(origin)).unwrap();
        assert_eq!(pins.shelter[0].project_path, "nea/api");
        assert_eq!(pins.shelter[0].dir.as_deref(), Some("sub"));
    }

    #[test]
    fn listing_the_inputs_of_this_server_is_bounded() {
        let origin = "https://shelter.example";
        let node = |inputs: String, project: &str| {
            format!(
                r#"{{"inputs":{{{inputs}}},"locked":{{"type":"git","url":"{origin}/{project}","rev":"{REV_A}"}}}}"#
            )
        };
        // api, api/core, and a GitHub input between two of them.
        let lock = format!(
            r#"{{"root":"root","nodes":{{
                "root":{{"inputs":{{"api":"api","hub":"hub","same":["api"]}}}},
                "api":{},
                "core":{},
                "hub":{{"inputs":{{"lib":"lib"}},"locked":{{"type":"github"}}}},
                "lib":{}
            }}}}"#,
            node(r#""core":"core""#.into(), "nea/api"),
            node(String::new(), "nea/core"),
            node(String::new(), "nea/lib")
        );
        let found = flake_lock_shelter_inputs(&lock, origin).unwrap();
        let listed: Vec<_> = (found.inputs.iter())
            .map(|input| (input.path.join("/"), &*input.project_path, input.inherited))
            .collect();
        assert_eq!(
            listed,
            [
                ("api".into(), "nea/api", false),
                ("api/core".into(), "nea/core", true),
                ("hub/lib".into(), "nea/lib", false),
            ]
        );
        assert!(!found.more);

        // A chain of 30,000 inputs, each hosted here.
        let hops = 30_000;
        let chain: Vec<String> = (0..hops)
            .map(|at| {
                let next = (at + 1) % hops;
                format!(r#""n{at}":{{"inputs":{{"i":"n{next}"}},"locked":{{"type":"x"}}}}"#)
            })
            .collect();
        let lock = format!(r#"{{"root":"n0","nodes":{{{}}}}}"#, chain.join(","));
        let found =
            on_small_stack(move || flake_lock_shelter_inputs(&lock, "https://x.example").unwrap());
        assert!(found.inputs.is_empty() && found.more);
    }

    #[test]
    fn lists_the_entries_of_a_tack_lock() {
        let origin = "https://shelter.example";
        let lock = format!(
            r#"{{"$declared":{{"lib":"shelter:nea/lib"}},
                "lib":{{"type":"git","url":"{origin}/nea/lib.git","rev":"{REV_A}"}},
                "nixpkgs":{{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"{REV_B}"}}}}"#
        );
        let found = tack_lock_shelter_inputs(&lock, origin).unwrap();
        assert_eq!(found.inputs.len(), 1);
        assert_eq!(found.inputs[0].path, ["lib"]);
        assert_eq!(found.inputs[0].project_path, "nea/lib");
    }
}
