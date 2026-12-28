//! The source pins of `flake.lock` and `.tack/pins.lock.json`, which the server and `shelter-runner`
//! fetch before an offline check.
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
use std::collections::{BTreeMap, HashSet};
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

use crate::flake_lock::{FlakeLock, LockRef, MAX_INPUT_DEPTH};
use crate::host_pattern::normalize_host;
use crate::http::is_valid_project_path;
use crate::ids::is_lower_hex;

/// The largest lock file that anything reads, pages and jobs alike.
pub const MAX_LOCK_FILE_BYTES: usize = 2 << 20;

/// Most distinct pins that one checkout may fetch from other hosts.
const MAX_SOURCE_PINS: usize = 256;

/// Most distinct Shelter-hosted pinned trees one checkout may need.
const MAX_SHELTER_PINS: usize = 16;

/// Longest URL that a check fetches.
const MAX_URL: usize = 2048;

/// The hosts that tarballs may come from without a project's setting.
const ALLOWED_TARBALL_HOSTS: &[&str] = &[
    "releases.nixos.org",
    "channels.nixos.org",
    "github.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// The hosts that Git repositories may come from without a project's setting.
const ALLOWED_GIT_HOSTS: &[&str] = &[
    "github.com",
    "gitlab.com",
    "git.sr.ht",
    "codeberg.org",
    "bitbucket.org",
    "git.savannah.gnu.org",
    "git.kernel.org",
];

/// Maximum extra fetch hosts a project may configure.
pub const MAX_EXTRA_FETCH_HOSTS: usize = 32;

/// Most `follows` inputs that one `flake.lock` may have. Nix walks a chain of them recursively, so a
/// longer one could crash the Nix that reads the file.
const MAX_FOLLOWS: usize = 10_000;

/// Most inputs hosted on this server that are listed of one lock file.
pub const MAX_LISTED_INPUTS: usize = 64;

/// Most inputs without support that are named.
const MAX_NAMED: usize = 16;

/// Names that Tack's lock file and its Nix resolver keep for themselves.
pub const TACK_RESERVED_NAMES: &[&str] = &["_meta", "_patched", "_nested", "$declared"];

const TACK_LOCK: &str = ".tack/pins.lock.json";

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
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExtraFetchHost {
    /// Canonical lowercase `hostname` or `hostname:port` (port defaults to 443).
    pub host: String,
    /// Admin-approved permission to connect to private/CGNAT/ULA IPs for this host only.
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
    pub git: Vec<GitPin>,
    pub gitlab: Vec<GitlabPin>,
    pub sourcehut: Vec<SourcehutPin>,
    pub shelter: Vec<ShelterPin>,
    /// The inputs that a check can't fetch, as a sentence each. A build that uses one fails inside
    /// Nix, whose message doesn't say why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<String>,
}

/// The lock files of a checkout, and what Tack needs beside its own; `None` for one that isn't there.
#[derive(Default)]
pub struct LockFiles {
    pub flake_lock: Option<String>,
    pub tack_lock: Option<String>,
    pub tack_toml: Option<String>,
}

impl LockFiles {
    /// Reads those of the checkout `source`, whose files may be anything.
    fn read(source: &Path) -> anyhow::Result<Self> {
        let mut files = Self {
            flake_lock: read_lock(&source.join("flake.lock"))?,
            ..Self::default()
        };
        let tack = source.join(".tack");
        let kind = match tack.symlink_metadata() {
            Ok(meta) => meta.file_type(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(files),
            Err(error) => {
                return Err(error).with_context(|| format!("could not inspect {}", tack.display()));
            }
        };
        ensure!(
            !kind.is_symlink(),
            "{} is a symbolic link, which is not followed",
            tack.display()
        );
        if kind.is_dir() {
            files.tack_lock = read_lock(&tack.join("pins.lock.json"))?;
            if files.tack_lock.is_some() {
                files.tack_toml = read_lock(&tack.join("pins.toml"))?;
            }
        }
        Ok(files)
    }

    /// The validated pins, those of the server at `shelter_origin` apart. The project may allow
    /// `extra_hosts`.
    pub fn source_pins(
        &self,
        shelter_origin: Option<&str>,
        extra_hosts: &[ExtraFetchHost],
    ) -> anyhow::Result<SourcePins> {
        ensure!(
            extra_hosts.len() <= MAX_EXTRA_FETCH_HOSTS,
            "at most {MAX_EXTRA_FETCH_HOSTS} extra fetch hosts are supported"
        );
        let mut pins = Collector {
            shelter_origin: shelter_origin.and_then(normalize_origin),
            extra_hosts,
            github: BTreeMap::new(),
            tarballs: BTreeMap::new(),
            git: BTreeMap::new(),
            gitlab: BTreeMap::new(),
            sourcehut: BTreeMap::new(),
            shelter: BTreeMap::new(),
            unsupported: Vec::new(),
        };
        if let Some(text) = &self.flake_lock {
            pins.flake_lock(text)?;
        }
        if let Some(text) = &self.tack_lock {
            pins.tack_lock(text, self.tack_toml.as_deref())?;
        }
        pins.finish()
    }
}

/// The [`LockFiles::source_pins`] of the checkout `source`.
pub fn extract_source_pins(
    source: &Path,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
) -> anyhow::Result<SourcePins> {
    LockFiles::read(source)?.source_pins(shelter_origin, extra_hosts)
}

/// What a check fetches an input from, on a host that is allowed.
enum Source<'a> {
    Github,
    Gitlab {
        host: String,
    },
    Sourcehut {
        host: String,
    },
    Git {
        url: &'a str,
    },
    Shelter(ShelterGitUrl),
    Tarball {
        url: &'a str,
    },
    /// The tree of the flake that has the input.
    Part,
}

/// Collects the pins of the lock files of one checkout: the hash of each, by what it fetches.
struct Collector<'a> {
    /// As [`normalize_origin`] gives it.
    shelter_origin: Option<String>,
    extra_hosts: &'a [ExtraFetchHost],
    /// By owner, repository and commit.
    github: BTreeMap<(String, String, String), String>,
    tarballs: BTreeMap<String, String>,
    /// By URL, commit and ref.
    git: BTreeMap<(String, String, Option<String>), String>,
    /// By host, owner, repository and commit.
    gitlab: BTreeMap<(String, String, String, String), String>,
    sourcehut: BTreeMap<(String, String, String, String), String>,
    /// By project, commit and directory.
    shelter: BTreeMap<(String, String, Option<String>), String>,
    unsupported: Vec<String>,
}

impl Collector<'_> {
    fn flake_lock(&mut self, text: &str) -> anyhow::Result<()> {
        let lock = usable_flake_lock(text).map_err(|problem| {
            anyhow::anyhow!("flake.lock is not a supported flake lock file: {problem}")
        })?;
        let (root, inputs) = lock.nodes.split_first().context("flake.lock has no root")?;
        for node in inputs {
            let key = &node.key;
            ensure!(
                (node.inputs.iter()).all(|input| input.node.as_ref() != Some(&root.key)),
                "flake.lock input {key:?} refers back to the root node"
            );
            let locked = node.locked.as_ref();
            let locked = locked
                .with_context(|| format!("flake.lock input {key:?} has no locked reference"))?;
            self.pin("flake.lock", key, locked)?;
        }
        Ok(())
    }

    /// Adds the pins of the lock file `text` that `toml`, if it can be read, declares.
    fn tack_lock(&mut self, text: &str, toml: Option<&str>) -> anyhow::Result<()> {
        let json: JsonValue = serde_json::from_str(text).map_err(|err| {
            anyhow::anyhow!("{TACK_LOCK} is not a supported tack lock file: {err}")
        })?;
        let entries = json.as_object().with_context(|| {
            format!("{TACK_LOCK} is not a supported tack lock file: is not a JSON object")
        })?;
        let toml = toml.and_then(|toml| crate::toml_text::parse(toml).ok());
        let used = toml.as_ref().map(used_tack_inputs);
        for (name, entry) in entries {
            let entry = entry.as_object();
            if name == "$declared" {
                ensure!(
                    entry.is_some(),
                    "{TACK_LOCK} has lock entries Tack cannot use: $declared is not a JSON object"
                );
                continue;
            }
            let entry = entry.with_context(|| {
                format!(
                    "{TACK_LOCK} has lock entries Tack cannot use: lock entry {name:?} is not a \
                     JSON object"
                )
            })?;
            if used
                .as_ref()
                .is_none_or(|used| used.contains(name.as_str()))
            {
                self.pin(TACK_LOCK, name, &tack_reference(entry))?;
            }
        }
        Ok(())
    }

    /// Adds the pin of the input `name` of `file`. One that Nix can use and a check can't fetch is
    /// only recorded: not every output needs every input.
    fn pin(&mut self, file: &str, name: &str, locked: &LockRef) -> anyhow::Result<()> {
        let kind = locked.kind.as_deref().with_context(|| {
            format!("{file} input {name:?} has a locked reference without a type")
        })?;
        let source = match self.source(kind, locked) {
            Ok(source) => source,
            Err(what) => {
                self.unsupported(file, name, &what);
                return Ok(());
            }
        };
        let input = match source {
            Source::Part => return Ok(()),
            Source::Shelter(_) => format!("{file} Shelter input {name:?}"),
            _ => format!("{file} input {name:?}"),
        };
        if !matches!(source, Source::Tarball { .. }) {
            check_attributes(&input, locked)?;
        }
        let nar_hash = (locked.nar_hash.as_deref())
            .filter(|hash| valid_sha256_sri(hash))
            .with_context(|| format!("{input} has no SRI SHA-256 narHash"))?;
        let nar_hash = normalize_sha256_sri(nar_hash);
        let rev = || {
            let rev = locked.rev.clone().filter(|rev| valid_rev(rev));
            rev.with_context(|| format!("{input} is not locked to an exact 40-character commit"))
        };
        let usable = |what: &str, value: &Option<String>, valid: fn(&str) -> bool| {
            let value = value.clone().filter(|value| valid(value));
            value.with_context(|| format!("{input} has no usable {what}"))
        };
        match source {
            Source::Github => {
                ensure!(locked.url.is_none(), "{input} is a GitHub input with a URL");
                ensure!(
                    locked.ref_name.is_none(),
                    "{input} is a GitHub input with a ref"
                );
                let owner = usable("GitHub owner", &locked.owner, valid_owner)?;
                let repo = usable("GitHub repository", &locked.repo, valid_repo)?;
                let key = (owner, repo, rev()?);
                insert(&mut self.github, key, nar_hash, |(owner, repo, rev)| {
                    format!("{file} locks {owner} {repo} at {rev}")
                })
            }
            Source::Gitlab { host } => {
                let owner = usable("GitLab owner", &locked.owner, valid_gitlab_owner)?;
                let repo = usable("GitLab repository", &locked.repo, valid_repo)?;
                let key = (host, owner, repo, rev()?);
                insert(
                    &mut self.gitlab,
                    key,
                    nar_hash,
                    |(host, owner, repo, rev)| {
                        format!("{file} locks GitLab {host}/{owner}/{repo} at {rev}")
                    },
                )
            }
            Source::Sourcehut { host } => {
                let owner = usable("SourceHut owner", &locked.owner, valid_sourcehut_owner)?;
                let repo = usable("SourceHut repository", &locked.repo, valid_repo)?;
                let key = (host, owner, repo, rev()?);
                insert(
                    &mut self.sourcehut,
                    key,
                    nar_hash,
                    |(host, owner, repo, rev)| {
                        format!("{file} locks SourceHut {host}/{owner}/{repo} at {rev}")
                    },
                )
            }
            Source::Git { url } => {
                let key = (url.to_owned(), rev()?, locked.ref_name.clone());
                insert(&mut self.git, key, nar_hash, |(url, rev, _)| {
                    format!("{file} locks {url} at {rev}")
                })
            }
            Source::Shelter(url) => {
                let dir = locked.attr("dir").map(str::to_owned).or(url.dir);
                let key = (url.project_path, rev()?, dir);
                insert(&mut self.shelter, key, nar_hash, |(project, rev, _)| {
                    format!("{file} locks Shelter project {project} at {rev}")
                })
            }
            Source::Tarball { url } => {
                insert(&mut self.tarballs, url.to_owned(), nar_hash, |url| {
                    format!("{file} locks {url}")
                })
            }
            Source::Part => Ok(()),
        }
    }

    /// Where the input `locked` of the type `kind` comes from. `Err` says what it is and why checks
    /// can't fetch it.
    fn source<'l>(&self, kind: &str, locked: &'l LockRef) -> Result<Source<'l>, String> {
        let start = |text: &str, max: usize| text.chars().take(max).collect::<String>();
        let cannot = |what: String| format!("{what}, which checks cannot fetch");
        let allowed = |label: &str, (host, port): (String, u16), usual: &[&str]| {
            let named = host_with_port(&host, port);
            let extra = |extra: &ExtraFetchHost| {
                parse_fetch_host_port(&extra.host).is_some_and(|it| it == (host.clone(), port))
            };
            if (port == 443 && usual.contains(&&*host)) || self.extra_hosts.iter().any(extra) {
                return Ok(named);
            }
            Err(format!(
                "{label} from {named}, which is not an allowed host: a maintainer can add it to the \
                 \"Extra source fetch hosts\" in the project's settings"
            ))
        };
        let on_forge = |label: &str, usual: &str| {
            let host = parse_fetch_host_port(locked.attr("host").unwrap_or(usual));
            let host = host.ok_or_else(|| cannot(format!("{label} on an invalid host")))?;
            allowed(label, host, &[usual])
        };
        let url = locked.url.as_deref();
        let no_url = |label: &str| cannot(format!("{label} without a plain HTTPS URL"));
        let (label, source) = match kind {
            "github" => {
                let label = "a GitHub input";
                if let Some(host) = locked.attr("host")
                    && !host.eq_ignore_ascii_case("github.com")
                {
                    let host = start(host, 100);
                    return Err(cannot(format!("{label} on the host {host:?}")));
                }
                (label, Source::Github)
            }
            "gitlab" => {
                let label = "a GitLab input";
                let host = on_forge(label, "gitlab.com")?;
                (label, Source::Gitlab { host })
            }
            "sourcehut" => {
                let label = "a SourceHut input";
                let host = on_forge(label, "git.sr.ht")?;
                (label, Source::Sourcehut { host })
            }
            "git" => {
                let label = "a Git input";
                let origin = self.shelter_origin.as_deref();
                let source = if let (Some(url), Some(origin)) = (url, origin)
                    && let Some(found) = shelter_git_url(url, origin)
                {
                    Source::Shelter(found)
                } else {
                    let found = url
                        .and_then(split_dir_query)
                        .and_then(|(url, _)| Some((url, parse_https_url_host_port(url, false)?)));
                    let (url, host) = found.ok_or_else(|| no_url(label))?;
                    allowed(label, host, ALLOWED_GIT_HOSTS)?;
                    if let Some(name) = &locked.ref_name
                        && !valid_git_ref(name)
                    {
                        let name = start(name, 100);
                        return Err(cannot(format!("{label} on the ref {name:?}")));
                    }
                    Source::Git { url }
                };
                (label, source)
            }
            "tarball" => {
                let label = "a tarball";
                let found = url.and_then(|url| Some((url, parse_https_url_host_port(url, true)?)));
                let (url, host) = found.ok_or_else(|| no_url(label))?;
                allowed(label, host, ALLOWED_TARBALL_HOSTS)?;
                // Its tree depends on nothing but its URL.
                return Ok(Source::Tarball { url });
            }
            "path"
                if locked
                    .attr("path")
                    .is_some_and(|path| !path.starts_with('/')) =>
            {
                return Ok(Source::Part);
            }
            kind => return Err(cannot(format!("a {:?} input", start(kind, 40)))),
        };
        let git = matches!(source, Source::Git { .. } | Source::Shelter(_));
        let changes_tree = |(name, value): &&(String, String)| match name.as_str() {
            "dir" | "treeHash" => false,
            "host" => git,
            "revCount" | "shallow" | "allRefs" => !git,
            "submodules" | "lfs" | "exportIgnore" => !git || value != "false",
            _ => true,
        };
        match locked.attrs.iter().find(changes_tree) {
            Some((name, _)) => Err(cannot(format!(
                "{label} with the attribute {:?}",
                start(name, 40)
            ))),
            None => Ok(source),
        }
    }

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

    fn finish(self) -> anyhow::Result<SourcePins> {
        let fetched = self.github.len()
            + self.tarballs.len()
            + self.git.len()
            + self.gitlab.len()
            + self.sourcehut.len();
        ensure!(
            fetched <= MAX_SOURCE_PINS,
            "lock files have {fetched} pinned source inputs, more than the {MAX_SOURCE_PINS} supported"
        );
        ensure!(
            self.shelter.len() <= MAX_SHELTER_PINS,
            "lock files have {} Shelter pinned trees, more than the {MAX_SHELTER_PINS} supported",
            self.shelter.len()
        );
        let github = self.github.into_iter();
        let tarballs = self.tarballs.into_iter();
        let git = self.git.into_iter();
        let gitlab = self.gitlab.into_iter();
        let sourcehut = self.sourcehut.into_iter();
        let shelter = self.shelter.into_iter();
        Ok(SourcePins {
            github: github
                .map(|((owner, repo, rev), nar_hash)| GithubPin {
                    owner,
                    repo,
                    rev,
                    nar_hash,
                })
                .collect(),
            tarballs: tarballs
                .map(|(url, nar_hash)| TarballPin { url, nar_hash })
                .collect(),
            git: git
                .map(|((url, rev, ref_name), nar_hash)| GitPin {
                    url,
                    rev,
                    nar_hash,
                    ref_name,
                })
                .collect(),
            gitlab: gitlab
                .map(|((host, owner, repo, rev), nar_hash)| GitlabPin {
                    host,
                    owner,
                    repo,
                    rev,
                    nar_hash,
                })
                .collect(),
            sourcehut: sourcehut
                .map(|((host, owner, repo, rev), nar_hash)| SourcehutPin {
                    host,
                    owner,
                    repo,
                    rev,
                    nar_hash,
                })
                .collect(),
            shelter: shelter
                .map(|((project_path, rev, dir), nar_hash)| ShelterPin {
                    project_path,
                    rev,
                    nar_hash,
                    dir,
                })
                .collect(),
            unsupported: self.unsupported,
        })
    }
}

/// Adds the pin `key`. `locks` says that a file locks it, for one that is there with another hash.
fn insert<K: Ord>(
    pins: &mut BTreeMap<K, String>,
    key: K,
    nar_hash: String,
    locks: impl FnOnce(&K) -> String,
) -> anyhow::Result<()> {
    match pins.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(nar_hash);
        }
        Entry::Occupied(entry) => ensure!(
            *entry.get() == nar_hash,
            "{} with two different hashes",
            locks(entry.key())
        ),
    }
    Ok(())
}

/// Checks the attributes of `input` that change nothing about its tree, which no Nix writes otherwise.
fn check_attributes(input: &str, locked: &LockRef) -> anyhow::Result<()> {
    for (name, value) in &locked.attrs {
        match name.as_str() {
            "revCount" => ensure!(
                value.parse::<u64>().is_ok(),
                "{input} has an invalid revCount"
            ),
            "dir" => ensure!(valid_dir(value), "{input} has an unsafe directory"),
            "treeHash" => ensure!(valid_rev(value), "{input} has an invalid tree hash"),
            "shallow" | "allRefs" => ensure!(
                matches!(value.as_str(), "true" | "false"),
                "{input} has invalid {name}"
            ),
            // [`Collector::source`] has checked the others.
            _ => {}
        }
    }
    Ok(())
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
    usable_flake_lock(text).map(drop)
}

fn usable_flake_lock(text: &str) -> Result<FlakeLock, String> {
    let lock = FlakeLock::parse(text, MAX_FOLLOWS)?;
    if lock.unchecked {
        return Err("has follows paths too long to check".to_owned());
    }
    if lock.problems.is_empty() {
        return Ok(lock);
    }
    let more = match lock.more_problems {
        0 => String::new(),
        more => format!("; and {more} more"),
    };
    Err(format!(
        "lock graph Nix cannot use: {}{more}",
        lock.problems.join("; ")
    ))
}

/// The inputs that the `pins.toml` in `root` declares and doesn't omit. The others in the lock file
/// are stale.
fn used_tack_inputs(root: &toml::Table) -> HashSet<&str> {
    let mut used = HashSet::new();
    let inputs = root.get("inputs").and_then(TomlValue::as_table);
    for (name, entry) in inputs.into_iter().flatten() {
        let Some(table) = entry.as_table() else {
            continue;
        };
        if is_tack_group(table) {
            used.extend(table.keys().map(String::as_str));
        } else {
            used.insert(name);
        }
    }
    let omitted = root.get("omit_inputs").and_then(|omit| omit.get("names"));
    let omitted = omitted.and_then(TomlValue::as_array).into_iter().flatten();
    for name in omitted
        .filter_map(TomlValue::as_str)
        .chain(TACK_RESERVED_NAMES.iter().copied())
    {
        used.remove(name);
    }
    used
}

/// Whether the entry `table` of `[inputs]` is a group with inputs in it, by the rule of Tack
/// (`isPinGroup` in its `default.nix`).
pub fn is_tack_group(table: &toml::Table) -> bool {
    !table.contains_key("url")
        && table.values().all(TomlValue::is_table)
        && table.values().any(|entry| entry.get("url").is_some())
}

/// The reference that an entry of a Tack lock file has, without what Tack notes beside it and what
/// changes nothing about the tree.
fn tack_reference(entry: &JsonMap<String, JsonValue>) -> LockRef {
    let mut locked = LockRef::read(entry, None);
    locked.attrs.retain(|(name, _)| match name.as_str() {
        "lastModified" | "public" | "tag" | "version" | "signedBy" | "patched" | "archive"
        | "sha256" => false,
        "submodules" => entry.get("submodules") != Some(&JsonValue::Bool(false)),
        _ => true,
    });
    locked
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
    let lock = FlakeLock::parse(text, usize::MAX)?;
    let origin = normalize_origin(origin).unwrap_or_default();
    let mut found = LockedShelterInputs::default();
    // How deep each node is, and whether it or one above it is hosted here.
    let mut reached: Vec<(usize, bool)> = Vec::with_capacity(lock.nodes.len());
    for (at, node) in lock.nodes.iter().enumerate() {
        let (depth, inherited) = match &node.above {
            Some((above, _)) => (reached[*above].0 + 1, reached[*above].1),
            None => (0, false),
        };
        let hosted = node.locked.as_ref();
        let hosted = hosted.and_then(|locked| shelter_rev(locked, &origin));
        reached.push((depth, inherited || hosted.is_some()));
        // The nodes are breadth first, so those after a node that is too deep are, too.
        if depth > MAX_INPUT_DEPTH || (hosted.is_some() && found.inputs.len() == MAX_LISTED_INPUTS)
        {
            found.more = true;
            break;
        }
        if let Some((project_path, rev)) = hosted {
            found.inputs.push(LockedShelterInput {
                path: lock.path(at).into_iter().map(str::to_owned).collect(),
                project_path,
                rev,
                fixed: node.original.as_ref().is_some_and(|it| it.rev.is_some()),
                inherited,
            });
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
        let locked = entry.as_object().map(|entry| LockRef::read(entry, None));
        let Some((project_path, rev)) = locked.and_then(|locked| shelter_rev(&locked, &origin))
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
fn shelter_rev(locked: &LockRef, origin: &str) -> Option<(String, String)> {
    let rev = locked.rev.clone().filter(|rev| valid_rev(rev))?;
    let url = (locked.url.as_deref()).filter(|_| locked.kind.as_deref() == Some("git"))?;
    Some((shelter_git_url(url, origin)?.project_path, rev))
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

fn normalize_sha256_sri(nar_hash: &str) -> String {
    if nar_hash.ends_with('=') {
        nar_hash.to_owned()
    } else {
        format!("{nar_hash}=")
    }
}

fn valid_owner(value: &str) -> bool {
    valid_slug(value) && value.starts_with(|first: char| first.is_ascii_alphanumeric())
}

fn valid_repo(value: &str) -> bool {
    valid_slug(value) && !value.starts_with('-')
}

/// Whether `value` can be the name of an owner or a repository on a forge, as one part of a path.
pub fn valid_slug(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub fn valid_rev(rev: &str) -> bool {
    rev.len() == 40 && is_lower_hex(rev)
}

fn valid_sha256_sri(value: &str) -> bool {
    value.strip_prefix("sha256-").is_some_and(|encoded| {
        SRI_BASE64
            .decode(encoded)
            .is_ok_and(|hash| hash.len() == 32)
    })
}

/// Whether `value` names a directory of the source without `..`. Nix writes it to a lock file as it
/// got it, such as `./sub/`.
fn valid_dir(value: &str) -> bool {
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

fn valid_gitlab_owner(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value != "."
        && value != ".."
        && !value.contains("..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'%'))
}

fn valid_sourcehut_owner(value: &str) -> bool {
    let body = value.strip_prefix('~').unwrap_or(value);
    valid_owner(body)
}

fn valid_git_ref(value: &str) -> bool {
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
    if url.len() > MAX_URL {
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
    let plain = |b: u8, marks: &[u8]| b.is_ascii_alphanumeric() || marks.contains(&b);
    if !path.bytes().all(|b| plain(b, b"._~!&()*+,:@/-%"))
        || path
            .split('/')
            .any(|segment| matches!(segment, "" | "." | ".."))
    {
        return None;
    }
    if query
        .is_some_and(|query| query.is_empty() || !query.bytes().all(|b| plain(b, b"._~:/?&=+-%")))
    {
        return None;
    }
    Some((host, port))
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
        let temp = shelter_testing::temp_dir();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        if let Some(lock) = lock {
            fs::write(source.join("flake.lock"), lock).unwrap();
        }
        (temp, source)
    }

    fn tack_pins(toml: &str, lock: &str) -> SourcePins {
        let files = LockFiles {
            tack_lock: Some(lock.to_owned()),
            tack_toml: Some(toml.to_owned()),
            ..LockFiles::default()
        };
        files.source_pins(None, &[]).unwrap()
    }

    /// Nix lets it win in every version (`lockfile.cc`).
    #[test]
    fn the_info_of_an_input_wins_over_its_locked_reference() {
        for version in [5, 7] {
            let lock = format!(
                r#"{{"version": {version}, "root": "root", "nodes": {{
                    "root": {{"inputs": {{"a": "a"}}}},
                    "a": {{"locked": {{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_A}"}},
                          "info": {{"rev": "{REV_B}", "narHash": "{HASH_B}"}}}}
                }}}}"#
            );
            let (_t, source) = tree(Some(&lock));
            let pins = extract_source_pins(&source, None, &[]).unwrap();
            let [pin] = &pins.github[..] else {
                panic!("{pins:?}")
            };
            assert_eq!((&*pin.rev, &*pin.nar_hash), (REV_B, HASH_B));
        }
    }

    #[test]
    fn a_tack_group_may_have_an_input_named_like_a_setting() {
        let toml = "[inputs.g.follows]\nurl = \"github:o/follows\"\n\
                    [inputs.g.other]\nurl = \"github:o/other\"\n";
        let pin = |repo: &str| {
            format!(
                r#""{repo}": {{"type": "github", "owner": "o", "repo": "{repo}", "rev": "{REV_A}", "narHash": "{HASH_A}"}}"#
            )
        };
        let lock = format!("{{{}, {}, {}}}", pin("follows"), pin("other"), pin("stale"));
        let pins = tack_pins(toml, &lock);
        let repos: Vec<_> = pins.github.iter().map(|pin| &*pin.repo).collect();
        assert_eq!(repos, ["follows", "other"]);
    }

    #[test]
    fn only_a_boolean_tells_that_a_tack_pin_has_no_submodules() {
        let read = |submodules: &str| {
            let lock = format!(
                r#"{{"a": {{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_A}", "submodules": {submodules}}}}}"#
            );
            let pins = tack_pins("[inputs.a]\nurl = \"github:o/r\"\n", &lock);
            (pins.github.len(), pins.unsupported.len())
        };
        assert_eq!(read("false"), (1, 0));
        assert_eq!(read(r#""false""#), (0, 1));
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
        let pins = extract_source_pins(&source, Some("https://shelter.example"), &[]).unwrap();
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
            let pins = extract_source_pins(&source, Some("https://shelter.example"), &[]).unwrap();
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
            let pins = extract_source_pins(&source, None, &[]).unwrap();
            assert_eq!(
                (pins.github.len() + pins.git.len(), pins.unsupported.len()),
                (1, 0)
            );
        }
        // Shelter exports the commit of its own projects, whatever the ref. Nix writes `dir` as it is.
        let accepted = |locked: &str| {
            let (_t, source) = tree(Some(&lock_of(&format!("{locked}, {pin}"))));
            let pins = extract_source_pins(&source, Some("https://shelter.example"), &[]);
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
        let pins = extract_source_pins(&source, None, &extra).unwrap();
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
        let err = extract_source_pins(&source, Some("https://shelter.example"), &[])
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
        let pins = extract_source_pins(&source, None, &extra).unwrap();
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
            extract_source_pins(&source, None, &[])
                .unwrap_err()
                .to_string()
        });
        assert!(error.contains("inputs that follow another"), "{error}");

        // The file limit aside, neither a longer chain nor the longest allowed one recurses.
        for hops in [150_000, MAX_FOLLOWS] {
            let lock = follows_chain(hops);
            let error = on_small_stack(move || usable_flake_lock(&lock).err());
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
                extract_source_pins(&source, None, &[])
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
                    "r":{{"inputs":{{"n":"n","x":["n",{}],"q":["x",{}]}}}},
                    "n":{{"inputs":{{"r":"n"}},"locked":{{"type":"path","path":"./n"}}}}
                }}}}"#,
                list(&["r"], a),
                list(&["r"], b)
            )
        };
        let read = |lock: String| {
            on_small_stack(move || {
                let listed = flake_lock_shelter_inputs(&lock, "https://x.example").err();
                (usable_flake_lock(&lock).err(), listed)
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
        let read = |inputs: &str| usable_flake_lock(&lock(inputs)).map(drop);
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
        let pins = extract_source_pins(&source, Some(origin), &[]).unwrap();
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
            r#"{{"version":7,"root":"root","nodes":{{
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
        let lock = format!(
            r#"{{"version":7,"root":"n0","nodes":{{{}}}}}"#,
            chain.join(",")
        );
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

    fn github_pins(source: &Path) -> anyhow::Result<Vec<GithubPin>> {
        Ok(extract_source_pins(source, None, &[])?.github)
    }

    fn node(key: &str, locked: &str) -> String {
        format!(r#""{key}": {{"locked": {locked}, "original": {{"type": "github"}}}}"#)
    }

    fn lock(nodes: &[String], root_inputs: &str) -> String {
        let mut entries = vec![format!(r#""root": {{"inputs": {{{root_inputs}}}}}"#)];
        entries.extend(nodes.iter().cloned());
        format!(
            r#"{{"version": 7, "root": "root", "nodes": {{{}}}}}"#,
            entries.join(", ")
        )
    }

    fn github(owner: &str, repo: &str, rev: &str, hash: &str) -> String {
        format!(
            r#"{{"type": "github", "owner": "{owner}", "repo": "{repo}", "rev": "{rev}", "narHash": "{hash}"}}"#
        )
    }

    fn github_with(owner: &str, repo: &str, extra: &[(&str, &str)]) -> String {
        let mut attrs = format!(
            r#""type": "github", "owner": "{owner}", "repo": "{repo}", "rev": "{REV_A}", "narHash": "{HASH_A}""#
        );
        for (name, value) in extra {
            let value = if *name == "lastModified" {
                (*value).to_owned()
            } else {
                serde_json::to_string(value).unwrap()
            };
            attrs.push_str(&format!(r#", "{name}": {value}"#));
        }
        format!("{{{attrs}}}")
    }

    #[test]
    fn absent_lock_is_no_pins() {
        let (_temp, source) = tree(None);
        assert_eq!(github_pins(&source).unwrap(), []);
    }

    #[test]
    fn reachable_github_pins_are_deduplicated_and_sorted() {
        let lock = lock(
            &[
                node("a", &github("NixOS", "nixpkgs", REV_A, HASH_A)),
                node("b", &github("NixOS", "nixpkgs", REV_B, HASH_B)),
                node("c", &github("NixOS", "nixpkgs", REV_B, HASH_B)),
            ],
            r#""a": "a", "b": "b", "c": "c""#,
        );
        let (_temp, source) = tree(Some(&lock));
        assert_eq!(
            github_pins(&source).unwrap(),
            [
                GithubPin {
                    owner: "NixOS".into(),
                    repo: "nixpkgs".into(),
                    rev: REV_A.into(),
                    nar_hash: HASH_A.into(),
                },
                GithubPin {
                    owner: "NixOS".into(),
                    repo: "nixpkgs".into(),
                    rev: REV_B.into(),
                    nar_hash: HASH_B.into(),
                },
            ]
        );
    }

    #[test]
    fn unreachable_and_unsupported_inputs_are_ignored() {
        let lock = format!(
            r#"{{"version": 7, "root": "root", "nodes": {{
                "root": {{"inputs": {{"a": "a", "git": "g", "path": "p"}}}},
                "a": {{"locked": {a}, "original": {{"type": "github"}}}},
                "g": {{"locked": {{"type": "git", "url": "https://example.com/x.git", "rev": "{REV_A}", "narHash": "sha256-dead"}}}},
                "p": {{"locked": {{"type": "path", "path": "/x"}}}},
                "orphan": {{"locked": {{"type": "github", "owner": "evil owner", "repo": "r", "rev": "main"}}}},
                "orphan2": {{"locked": {{"type": "tarball", "url": "https://example.com/x.tar.gz"}}}}
            }}}}"#,
            a = github("o", "r", REV_A, HASH_A)
        );
        let (_temp, source) = tree(Some(&lock));
        let pins = github_pins(&source).unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].repo, "r");
    }

    #[test]
    fn follows_and_non_flake_inputs_are_handled() {
        let lock = format!(
            r#"{{"version": 7, "root": "root", "nodes": {{
                "root": {{"inputs": {{"pkgs": "pkgs", "util": ["pkgs", "util"], "local": "local"}}}},
                "pkgs": {{"inputs": {{"util": "util"}}, "locked": {pkgs}}},
                "util": {{"locked": {util}}},
                "local": {{"flake": false, "locked": {{"type": "path", "path": "./nix"}}}}
            }}}}"#,
            pkgs = github("NixOS", "nixpkgs", REV_A, HASH_A),
            util = github("numtide", "flake-utils", REV_B, HASH_B),
        );
        let (_temp, source) = tree(Some(&lock));
        let pins = github_pins(&source).unwrap();
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0].repo, "nixpkgs");
        assert_eq!(pins[1].repo, "flake-utils");
    }

    #[test]
    fn symbolic_links_and_non_files_are_refused() {
        let temp = shelter_testing::temp_dir();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        let outside = temp.path().join("outside.lock");
        fs::write(&outside, lock(&[], "")).unwrap();
        std::os::unix::fs::symlink(&outside, source.join("flake.lock")).unwrap();
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("symbolic link"), "{error}");

        fs::remove_file(source.join("flake.lock")).unwrap();
        fs::create_dir(source.join("flake.lock")).unwrap();
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn oversized_and_binary_locks_are_refused() {
        let (_temp, source) = tree(Some(&" ".repeat(MAX_LOCK_FILE_BYTES + 1)));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(
            error.contains(&format!("larger than {MAX_LOCK_FILE_BYTES} bytes")),
            "{error}"
        );

        let temp = shelter_testing::temp_dir();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("flake.lock"), [0xff, 0xfe, b'{']).unwrap();
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("not UTF-8"), "{error}");
    }

    #[test]
    fn malformed_lock_files_are_refused() {
        let (_temp, source) = tree(Some(r#"{"version": 4, "root": "root", "nodes": {}}"#));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("not a supported flake lock file"), "{error}");

        let broken = lock(&[], r#""a": ["missing"]"#);
        let (_temp, source) = tree(Some(&broken));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("lock graph Nix cannot use"), "{error}");
    }

    #[test]
    fn malformed_github_pins_are_refused() {
        let cases = [
            github("o", "r", "main", HASH_A),
            github("o", "r", &REV_A.to_uppercase(), HASH_A),
            format!(r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}"}}"#),
            format!(
                r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "sha256-dead"}}"#
            ),
            format!(
                r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_A}", "url": "https://evil.example/x"}}"#
            ),
            format!(
                r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_A}", "ref": "main"}}"#
            ),
            format!(
                r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_A}", "dir": "../x"}}"#
            ),
        ];
        for locked in &cases {
            let text = lock(&[node("a", locked)], r#""a": "a""#);
            let (_temp, source) = tree(Some(&text));
            assert!(github_pins(&source).is_err(), "{locked} was accepted");
        }
        for owner in ["", ".", "..", "a/b", "a b", "a\\b"] {
            let text = lock(
                &[node("a", &github(owner, "r", REV_A, HASH_A))],
                r#""a": "a""#,
            );
            let (_temp, source) = tree(Some(&text));
            assert!(
                github_pins(&source).is_err(),
                "owner {owner:?} was accepted"
            );
        }
    }

    #[test]
    fn exact_pins_with_a_dir_or_tree_hash_are_accepted() {
        let locked = github_with(
            "o",
            ".github",
            &[
                ("dir", "nix/pkgs"),
                ("lastModified", "3"),
                ("treeHash", REV_B),
            ],
        );
        let text = lock(&[node("a", &locked)], r#""a": "a""#);
        let (_temp, source) = tree(Some(&text));
        let pins = github_pins(&source).unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].repo, ".github");

        for dir in ["", "/nix", "nix/../x", "nix\\x"] {
            let locked = github_with("o", "r", &[("dir", dir)]);
            let text = lock(&[node("a", &locked)], r#""a": "a""#);
            let (_temp, source) = tree(Some(&text));
            assert!(github_pins(&source).is_err(), "dir {dir:?} was accepted");
        }
    }

    #[test]
    fn a_node_that_points_back_at_the_root_is_refused() {
        let text = format!(
            r#"{{"version": 7, "root": "root", "nodes": {{
                "root": {{"inputs": {{"a": "a"}}}},
                "a": {{"inputs": {{"root": "root"}}, "locked": {a}}}
            }}}}"#,
            a = github("o", "r", REV_A, HASH_A)
        );
        let (_temp, source) = tree(Some(&text));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("refers back to the root node"), "{error}");
    }

    #[test]
    fn conflicting_hashes_and_too_many_pins_are_refused() {
        let text = lock(
            &[
                node("a", &github("o", "r", REV_A, HASH_A)),
                node("b", &github("o", "r", REV_A, HASH_B)),
            ],
            r#""a": "a", "b": "b""#,
        );
        let (_temp, source) = tree(Some(&text));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("two different hashes"), "{error}");

        let mut nodes = Vec::new();
        let mut inputs = Vec::new();
        for index in 0..=MAX_SOURCE_PINS {
            let rev = format!("{index:040x}");
            nodes.push(node(&format!("n{index}"), &github("o", "r", &rev, HASH_A)));
            inputs.push(format!(r#""n{index}": "n{index}""#));
        }
        let text = lock(&nodes, &inputs.join(", "));
        let (_temp, source) = tree(Some(&text));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("more than the 256"), "{error}");
    }

    #[test]
    fn tack_lock_respects_omit_inputs_and_stale_entries() {
        let (_temp, source) = tree(None);
        fs::create_dir(source.join(".tack")).unwrap();
        let pins_toml = r#"
[omit_inputs]
names = ["omitted_pin"]

[inputs.core]
url = "github:org/core"

[inputs.omitted_pin]
url = "github:org/omitted"

[inputs.ci.builder]
url = "github:org/builder"

[inputs.desktop.niri]
url = "github:org/niri"
"#;
        let tack_lock = format!(
            r#"{{
              "core": {{ "type": "github", "owner": "org", "repo": "core", "rev": "{REV_A}", "narHash": "{HASH_A}" }},
              "omitted_pin": {{ "type": "github", "owner": "org", "repo": "omitted", "rev": "{REV_A}", "narHash": "{HASH_A}" }},
              "stale_pin": {{ "type": "github", "owner": "org", "repo": "stale", "rev": "{REV_A}", "narHash": "{HASH_A}" }},
              "builder": {{ "type": "github", "owner": "org", "repo": "builder", "rev": "{REV_B}", "narHash": "{HASH_B}" }},
              "niri": {{ "type": "github", "owner": "org", "repo": "niri", "rev": "{REV_B}", "narHash": "{HASH_B}" }}
            }}"#
        );
        fs::write(source.join(".tack/pins.toml"), pins_toml).unwrap();
        fs::write(source.join(".tack/pins.lock.json"), tack_lock).unwrap();

        let all = extract_source_pins(&source, None, &[]).unwrap();
        let repos: Vec<&str> = all.github.iter().map(|p| p.repo.as_str()).collect();
        assert_eq!(repos, ["builder", "core", "niri"]);
    }

    #[test]
    fn tack_lock_extracts_github_and_tarball_pins_and_merges_with_flake_lock() {
        let flake_lock = lock(
            &[node(
                "fenix",
                &github("nix-community", "fenix", REV_A, HASH_A),
            )],
            r#""fenix": "fenix""#,
        );
        let (_temp, source) = tree(Some(&flake_lock));
        fs::create_dir(source.join(".tack")).unwrap();
        let tack_lock = format!(
            r#"{{
              "$declared": {{
                "fenix": "github:nix-community/fenix",
                "nixpkgs": "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst"
              }},
              "fenix": {{
                "type": "github",
                "owner": "nix-community",
                "repo": "fenix",
                "rev": "{REV_A}",
                "narHash": "{HASH_A}",
                "lastModified": 1797864182,
                "public": true
              }},
              "other": {{
                "type": "github",
                "owner": "manic-systems",
                "repo": "tack",
                "rev": "{REV_B}",
                "narHash": "{HASH_B}",
                "signedBy": {{ "signer": "alice" }}
              }},
              "nixpkgs": {{
                "type": "tarball",
                "url": "https://releases.nixos.org/nixpkgs/nixpkgs-27.05/nixexprs.tar.zst?lastModified=1&rev={REV_B}",
                "rev": "{REV_B}",
                "narHash": "{HASH_B}",
                "lastModified": 1797493581
              }},
              "local": {{
                "type": "path",
                "path": "./vendor"
              }}
            }}"#
        );
        fs::write(source.join(".tack/pins.lock.json"), tack_lock).unwrap();

        let pins = extract_source_pins(&source, None, &[]).unwrap();
        assert_eq!(pins.github.len(), 2);
        assert_eq!(pins.github[0].owner, "manic-systems");
        assert_eq!(pins.github[1].owner, "nix-community");
        assert_eq!(pins.tarballs.len(), 1);
        assert!(
            pins.tarballs[0]
                .url
                .starts_with("https://releases.nixos.org/")
        );
        assert_eq!(pins.tarballs[0].nar_hash, HASH_B);
    }

    #[test]
    fn tack_lock_refuses_symlinks_and_hash_conflicts() {
        let temp = shelter_testing::temp_dir();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, source.join(".tack")).unwrap();
        let err = extract_source_pins(&source, None, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("symbolic link"), "{err}");

        let (_temp, source) = tree(None);
        fs::create_dir(source.join(".tack")).unwrap();
        fs::write(
            source.join(".tack/pins.lock.json"),
            format!(
                r#"{{"bad": {{"type": "tarball", "url": "https://evil.example/a.tar.gz", "narHash": "{HASH_A}"}}}}"#
            ),
        )
        .unwrap();
        let pins = extract_source_pins(&source, None, &[]).unwrap();
        assert!(pins.tarballs.is_empty());
        assert!(pins.unsupported[0].contains("evil.example"));

        let flake_lock = lock(
            &[node("a", &github("o", "r", REV_A, HASH_A))],
            r#""a": "a""#,
        );
        let (_temp, source) = tree(Some(&flake_lock));
        fs::create_dir(source.join(".tack")).unwrap();
        fs::write(
            source.join(".tack/pins.lock.json"),
            format!(
                r#"{{"a": {{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_B}"}}}}"#
            ),
        )
        .unwrap();
        let err = extract_source_pins(&source, None, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("two different hashes"), "{err}");
    }

    #[test]
    fn hashes_must_be_exact_sha256_sri() {
        assert!(valid_sha256_sri(HASH_A));
        assert!(valid_sha256_sri(HASH_B));
        assert!(valid_sha256_sri(HASH_A.trim_end_matches('=')));
        assert!(!valid_sha256_sri(&format!("{HASH_A}=")));
        assert!(!valid_sha256_sri("sha256-"));
        assert!(!valid_sha256_sri(&format!("sha512-{}", &HASH_A[7..])));
        assert!(!valid_sha256_sri(&format!("sha256-{}", "A".repeat(44))));
        assert!(valid_sha256_sri(&format!("sha256-{}", "A".repeat(43))));
        assert!(!valid_sha256_sri(&format!("sha256-{}B", "A".repeat(42))));
        assert!(!valid_sha256_sri(&format!("sha256-{}==", "A".repeat(43))));
    }
}
