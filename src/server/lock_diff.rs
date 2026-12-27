//! Human-readable structural diffs for Nix `flake.lock` and Tack `.tack/pins.lock.json` files.
//!
//! Pure, bounded, Apache-2.0 parsing on top of [`crate::server::flake`] and [`crate::server::tack`].
//! Surfaces added, updated, and removed pins with revision arrows, timestamp deltas, clickable
//! upstream/Shelter compare URLs, and integrity warnings when a `narHash` changes on an unchanged
//! commit revision.
//!
//! Whoever proposes a change writes these files, so a diff repeats only what they say: another host is
//! named, and a signer is one that the file claims.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::server::flake::{self, FlakeLock, LockNode, LockRef};
use crate::server::reads::FlakeFile;
use crate::server::tack::{self, TackLockEntry};

const MAX_DIFF_ENTRIES: usize = 256;
/// The input names that the name of a nested input shows.
const MAX_PATH_NAMES: usize = 8;

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockFileKind {
    Flake,
    Tack,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockChangeKind {
    Added,
    Removed,
    Updated,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockInputDiff {
    /// The input: in `flake.lock`, its path from the flake, such as `home-manager/nixpkgs`.
    pub name: String,
    pub kind: LockChangeKind,
    /// Tack input group when declared in `.tack/pins.toml`.
    pub group: Option<String>,
    /// Compact human-readable source (`github:owner/repo`, `owner/project`, URL, …). It names the
    /// host unless that is the usual one.
    pub source_label: String,
    /// The host that the input comes from, if it has one.
    pub old_host: Option<String>,
    pub new_host: Option<String>,
    /// An updated input comes from another host than before.
    pub host_changed: bool,
    pub old_rev: Option<String>,
    pub new_rev: Option<String>,
    pub old_nar_hash: Option<String>,
    pub new_nar_hash: Option<String>,
    /// Seconds since Unix epoch.
    pub old_modified: Option<i64>,
    pub new_modified: Option<i64>,
    /// Who signed the revision according to the lock file. Shelter does not verify it, and anyone who
    /// can edit the file can write any name.
    pub old_claimed_signer: Option<String>,
    pub new_claimed_signer: Option<String>,
    /// How the claim of an updated input changed.
    pub signer_change: Option<LockChangeKind>,
    /// True when the commit revision did not change but `narHash` changed.
    pub same_rev_hash_changed: bool,
    /// Clickable compare URL (GitHub, GitLab, SourceHut, or same-origin Shelter) when both
    /// revisions are known and of the same source.
    pub compare_url: Option<String>,
    /// Extra detail such as a changed ref/type/URL.
    pub detail: Option<String>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockFileDiff {
    pub path: String,
    pub kind: LockFileKind,
    pub added: i64,
    pub updated: i64,
    pub removed: i64,
    pub entries: Vec<LockInputDiff>,
    /// Why the versions of the file can't be compared. There are no entries then, whatever changed.
    pub unreadable: Option<String>,
}

impl LockFileDiff {
    fn new(kind: LockFileKind) -> Self {
        let path = match kind {
            LockFileKind::Flake => "flake.lock",
            LockFileKind::Tack => ".tack/pins.lock.json",
        };
        Self {
            path: path.to_owned(),
            kind,
            added: 0,
            updated: 0,
            removed: 0,
            entries: Vec::new(),
            unreadable: None,
        }
    }

    fn push(&mut self, entry: LockInputDiff) {
        *match entry.kind {
            LockChangeKind::Added => &mut self.added,
            LockChangeKind::Updated => &mut self.updated,
            LockChangeKind::Removed => &mut self.removed,
        } += 1;
        if self.entries.len() < MAX_DIFF_ENTRIES {
            self.entries.push(entry);
        }
    }

    /// `None` if nothing changed.
    fn finish(self) -> Option<Self> {
        (!self.entries.is_empty() || self.unreadable.is_some()).then_some(self)
    }
}

/// Parses both versions of a lock file, `None` for one that isn't there. The error says why one can't
/// be read.
fn parse_both<T>(
    old: &FlakeFile,
    new: &FlakeFile,
    path: &str,
    parse: impl Fn(&str) -> Result<T, String>,
) -> Result<(Option<T>, Option<T>), String> {
    let read = |file: &FlakeFile, version: &str| match file {
        FlakeFile::Missing => Ok(None),
        FlakeFile::Unreadable(problem) => Err(format!("{version}: {problem}")),
        FlakeFile::Text(text) => match parse(text) {
            Ok(lock) => Ok(Some(lock)),
            Err(problem) => Err(format!("{version}: {path} {problem}")),
        },
    };
    Ok((
        read(old, "Before this change")?,
        read(new, "With this change")?,
    ))
}

/// Computes a structural diff between two versions of `flake.lock`. Returns `None` if no inputs
/// changed.
///
/// Inputs are paired by their paths: Nix numbers the keys of nodes with the same name anew when an
/// input is added.
pub fn diff_flake_lock(
    old: &FlakeFile,
    new: &FlakeFile,
    shelter_origin: &str,
) -> Option<LockFileDiff> {
    let mut diff = LockFileDiff::new(LockFileKind::Flake);
    let parsed = parse_both(old, new, "flake.lock", |text| {
        flake::parse_lock(text).map(|(lock, _)| lock)
    });
    let (old, new) = match parsed {
        Ok((old, new)) => (old.map(Inputs::of), new.map(Inputs::of)),
        Err(problem) => {
            diff.unreadable = Some(problem);
            return diff.finish();
        }
    };
    let (old, new) = (old.unwrap_or_default(), new.unwrap_or_default());
    let locked = |node: &LockNode| Locked::of_flake(node, shelter_origin);
    // Nodes that several inputs share are compared once.
    let mut compared = HashSet::new();
    for (input, before) in new.found_in(&old).into_iter().enumerate().skip(1) {
        let after = locked(new.node(input));
        let entry = match before {
            None => Some(after.added()),
            Some(before) => {
                compared.insert((before, new.inputs[input].node));
                locked(&old.nodes[before]).updated(after, shelter_origin)
            }
        };
        if let Some(mut entry) = entry {
            entry.name = new.path(input);
            diff.push(entry);
        }
    }
    for (input, after) in old.found_in(&new).into_iter().enumerate().skip(1) {
        let before = locked(old.node(input));
        let entry = match after {
            None => Some(before.removed()),
            Some(after) if compared.insert((old.inputs[input].node, after)) => {
                before.updated(locked(&new.nodes[after]), shelter_origin)
            }
            Some(_) => None,
        };
        if let Some(mut entry) = entry {
            entry.name = old.path(input);
            diff.push(entry);
        }
    }
    diff.finish()
}

/// The nodes of a `flake.lock`, each as the first input that is it, breadth first. The first one is
/// the flake itself.
#[derive(Default)]
struct Inputs {
    nodes: Vec<LockNode>,
    by_key: HashMap<String, usize>,
    inputs: Vec<Input>,
}

struct Input {
    node: usize,
    /// Which of [`Inputs::inputs`] it is an input of, and by what name.
    parent: usize,
    name: String,
}

impl Inputs {
    fn of(lock: FlakeLock) -> Self {
        let nodes = lock.nodes;
        let by_key: HashMap<String, usize> = (nodes.iter().enumerate())
            .map(|(index, node)| (node.key.clone(), index))
            .collect();
        let root = by_key.get(&lock.root).copied().unwrap_or_default();
        let mut inputs = vec![Input {
            node: root,
            parent: 0,
            name: String::new(),
        }];
        let mut seen = HashSet::from([root]);
        let mut at = 0;
        while at < inputs.len() {
            for input in &nodes[inputs[at].node].inputs {
                let node = input.node.as_ref().and_then(|key| by_key.get(key));
                if let Some(&node) = node
                    && seen.insert(node)
                {
                    inputs.push(Input {
                        node,
                        parent: at,
                        name: input.name.clone(),
                    });
                }
            }
            at += 1;
        }
        Self {
            nodes,
            by_key,
            inputs,
        }
    }

    fn node(&self, input: usize) -> &LockNode {
        &self.nodes[self.inputs[input].node]
    }

    /// The node in `other` that each input is at the same path, also where that `follows` another.
    fn found_in(&self, other: &Self) -> Vec<Option<usize>> {
        let named: Vec<HashMap<&str, usize>> = (other.nodes.iter())
            .map(|node| {
                let targets = node.inputs.iter().filter_map(|input| {
                    let target = other.by_key.get(input.target.as_ref()?)?;
                    Some((input.name.as_str(), *target))
                });
                targets.collect()
            })
            .collect();
        let mut found: Vec<Option<usize>> = Vec::with_capacity(self.inputs.len());
        for (index, input) in self.inputs.iter().enumerate() {
            found.push(if index == 0 {
                other.inputs.first().map(|root| root.node)
            } else {
                // An input comes after the one that it is in.
                let at = found[input.parent]
                    .and_then(|parent| named[parent].get(input.name.as_str()).copied());
                // `follows = ""` leaves an input out: it leads to the flake itself.
                at.filter(|at| other.inputs.first().is_none_or(|root| root.node != *at))
            });
        }
        found
    }

    /// The path of an input, such as `home-manager/nixpkgs`, without the middle of a long one.
    fn path(&self, input: usize) -> String {
        let mut names = Vec::new();
        let mut at = input;
        while at != 0 {
            names.push(self.inputs[at].name.as_str());
            at = self.inputs[at].parent;
        }
        names.reverse();
        if names.len() > MAX_PATH_NAMES {
            let half = MAX_PATH_NAMES / 2;
            names.splice(half..names.len() - half, ["…"]);
        }
        names.join("/")
    }
}

/// Computes a structural diff between two versions of `.tack/pins.lock.json`, optionally enriching
/// entries with Tack group names from `.tack/pins.toml`.
pub fn diff_tack_lock(
    old: &FlakeFile,
    new: &FlakeFile,
    new_pins_toml: Option<&str>,
    shelter_origin: &str,
) -> Option<LockFileDiff> {
    let mut diff = LockFileDiff::new(LockFileKind::Tack);
    let parsed = parse_both(old, new, ".tack/pins.lock.json", |text| {
        tack::parse_pins_lock(text).map(|(lock, _)| lock.entries)
    });
    let (old, new) = match parsed {
        Ok((old, new)) => (old.unwrap_or_default(), new.unwrap_or_default()),
        Err(problem) => {
            diff.unreadable = Some(problem);
            return diff.finish();
        }
    };
    let groups: BTreeMap<String, String> = new_pins_toml
        .and_then(|text| tack::parse_pins_toml(text).ok())
        .map(|(cfg, _)| {
            cfg.inputs
                .into_iter()
                .filter_map(|input| Some((input.name, input.group?)))
                .collect()
        })
        .unwrap_or_default();
    let by_name = |entries: &'_ [TackLockEntry]| -> BTreeMap<String, Locked> {
        let locked = entries.iter();
        let locked = locked.map(|it| (it.name.clone(), Locked::of_tack(it, shelter_origin)));
        locked.collect()
    };
    let (mut old, mut new) = (by_name(&old), by_name(&new));
    let names: BTreeSet<String> = old.keys().chain(new.keys()).cloned().collect();
    for name in names {
        let entry = match (old.remove(&name), new.remove(&name)) {
            (Some(old), Some(new)) => old.updated(new, shelter_origin),
            (Some(old), None) => Some(old.removed()),
            (None, new) => new.map(Locked::added),
        };
        if let Some(mut entry) = entry {
            entry.group = groups.get(&name).cloned();
            entry.name = name;
            diff.push(entry);
        }
    }
    diff.finish()
}

/// What a lock file has of an input.
#[derive(Default)]
struct Locked {
    label: String,
    kind: Option<String>,
    host: Option<String>,
    owner: Option<String>,
    repo: Option<String>,
    url: Option<String>,
    ref_name: Option<String>,
    dir: Option<String>,
    rev: Option<String>,
    nar_hash: Option<String>,
    modified: Option<i64>,
    signer: Option<String>,
    patched: bool,
}

impl Locked {
    fn of_flake(node: &LockNode, shelter_origin: &str) -> Self {
        let Some(from) = node.locked.as_ref().or(node.original.as_ref()) else {
            return Self {
                label: node.key.clone(),
                ..Self::default()
            };
        };
        let attr = |name: &str| lock_ref_attr(from, name).map(str::to_owned);
        let mut this = Self {
            kind: from.kind.clone(),
            host: attr("host"),
            owner: from.owner.clone(),
            repo: from.repo.clone(),
            url: from.url.clone(),
            ref_name: from.ref_name.clone(),
            dir: attr("dir"),
            ..Self::default()
        };
        if let Some(locked) = &node.locked {
            this.rev = locked.rev.clone();
            this.nar_hash = locked.nar_hash.clone();
            this.modified = locked.last_modified;
        }
        this.describe(shelter_origin, attr("id").or_else(|| attr("path")));
        this
    }

    fn of_tack(entry: &TackLockEntry, shelter_origin: &str) -> Self {
        let attr = |name: &str| {
            let found = entry.attrs.iter().find(|attr| attr.key == name);
            found.map(|attr| attr.value.clone())
        };
        let mut this = Self {
            kind: entry.kind.clone(),
            host: entry.host.clone(),
            owner: entry.owner.clone(),
            repo: entry.repo.clone(),
            url: entry.url.clone(),
            ref_name: entry.ref_name.clone(),
            dir: attr("dir"),
            rev: entry.rev.clone(),
            nar_hash: entry.nar_hash.clone().or_else(|| entry.sha256.clone()),
            modified: entry.last_modified,
            signer: entry.claimed_signer.clone(),
            patched: entry.patched,
            ..Self::default()
        };
        this.describe(shelter_origin, attr("id").or_else(|| attr("path")));
        this
    }

    /// Sets the label and the host. `other` names what has neither a repository nor a URL.
    fn describe(&mut self, shelter_origin: &str, other: Option<String>) {
        if let Some(project) = self.shelter_project(shelter_origin) {
            self.label = project;
            self.host = self.url.as_deref().and_then(url_host);
            return;
        }
        let kind = self.kind.as_deref().unwrap_or_default();
        self.label = match (default_host(kind), &self.owner, &self.repo) {
            (Some(usual), Some(owner), Some(repo)) => {
                let host = self.host.get_or_insert_with(|| usual.to_owned());
                if host.eq_ignore_ascii_case(usual) {
                    format!("{kind}:{owner}/{repo}")
                } else {
                    format!("{kind}:{owner}/{repo}?host={host}")
                }
            }
            (Some(_), ..) => kind.to_owned(),
            (None, ..) => {
                self.host = self.url.as_deref().and_then(url_host);
                match &self.url {
                    Some(url) if kind == "tarball" => tarball_label(url, self.rev.as_deref()),
                    Some(url) => url.clone(),
                    None => other.unwrap_or_else(|| kind.to_owned()),
                }
            }
        };
    }

    /// The project of this server that a `git` input is. The other kinds don't fetch their `url`.
    fn shelter_project(&self, shelter_origin: &str) -> Option<String> {
        let url = self.url.as_deref()?;
        (self.kind.as_deref() == Some("git"))
            .then(|| tack::shelter_project_from_url(url, shelter_origin))?
    }

    fn entry(kind: LockChangeKind) -> LockInputDiff {
        LockInputDiff {
            name: String::new(),
            kind,
            group: None,
            source_label: String::new(),
            old_host: None,
            new_host: None,
            host_changed: false,
            old_rev: None,
            new_rev: None,
            old_nar_hash: None,
            new_nar_hash: None,
            old_modified: None,
            new_modified: None,
            old_claimed_signer: None,
            new_claimed_signer: None,
            signer_change: None,
            same_rev_hash_changed: false,
            compare_url: None,
            detail: None,
        }
    }

    fn added(self) -> LockInputDiff {
        LockInputDiff {
            source_label: self.label,
            new_host: self.host,
            new_rev: self.rev,
            new_nar_hash: self.nar_hash,
            new_modified: self.modified,
            new_claimed_signer: self.signer,
            ..Self::entry(LockChangeKind::Added)
        }
    }

    fn removed(self) -> LockInputDiff {
        LockInputDiff {
            source_label: self.label,
            old_host: self.host,
            old_rev: self.rev,
            old_nar_hash: self.nar_hash,
            old_modified: self.modified,
            old_claimed_signer: self.signer,
            ..Self::entry(LockChangeKind::Removed)
        }
    }

    /// What changed from `self` to `new`; `None` if nothing did.
    fn updated(self, new: Self, shelter_origin: &str) -> Option<LockInputDiff> {
        let mut notes = Vec::new();
        let mut note = |what: &str, old: Option<&str>, new: Option<&str>| {
            if old != new {
                let (old, new) = (old.unwrap_or("none"), new.unwrap_or("none"));
                notes.push(format!("{what} {old} → {new}"));
            }
        };
        note("type", self.kind.as_deref(), new.kind.as_deref());
        note("ref", self.ref_name.as_deref(), new.ref_name.as_deref());
        note("dir", self.dir.as_deref(), new.dir.as_deref());
        note("source", Some(&self.label), Some(&new.label));
        note(
            "claimed signer",
            self.signer.as_deref(),
            new.signer.as_deref(),
        );
        if self.patched != new.patched {
            notes.push(if new.patched {
                "patches added".to_owned()
            } else {
                "patches removed".to_owned()
            });
        }
        if self.rev == new.rev && self.nar_hash == new.nar_hash && notes.is_empty() {
            return None;
        }
        let host = |host: &Option<String>| host.as_ref().map(|host| host.to_ascii_lowercase());
        let host_changed = host(&self.host) != host(&new.host);
        let nixpkgs =
            |locked: &Self| locked.kind.as_deref() == Some("tarball") && locked.is_nixpkgs();
        let same_source =
            !host_changed && self.label == new.label || nixpkgs(&self) && nixpkgs(&new);
        let compare_url = match (&self.rev, &new.rev) {
            (Some(from), Some(to)) if from != to && same_source => {
                new.compare_url(from, to, shelter_origin)
            }
            _ => None,
        };
        Some(LockInputDiff {
            source_label: new.label,
            host_changed,
            old_host: self.host,
            new_host: new.host,
            same_rev_hash_changed: self.rev.is_some()
                && self.rev == new.rev
                && self.nar_hash.is_some()
                && self.nar_hash != new.nar_hash,
            old_rev: self.rev,
            new_rev: new.rev,
            old_nar_hash: self.nar_hash,
            new_nar_hash: new.nar_hash,
            old_modified: self.modified,
            new_modified: new.modified,
            signer_change: match (&self.signer, &new.signer) {
                (None, Some(_)) => Some(LockChangeKind::Added),
                (Some(_), None) => Some(LockChangeKind::Removed),
                (old, new) => (old != new).then_some(LockChangeKind::Updated),
            },
            old_claimed_signer: self.signer,
            new_claimed_signer: new.signer,
            compare_url,
            detail: (!notes.is_empty()).then(|| notes.join("; ")),
            ..Self::entry(LockChangeKind::Updated)
        })
    }

    /// Whether the tarball is a release of a NixOS or Nixpkgs channel, whose commits are of
    /// NixOS/nixpkgs.
    fn is_nixpkgs(&self) -> bool {
        let url = self.url.as_deref().unwrap_or_default();
        release_channel(url).is_some()
            || ["nixos-", "nixpkgs-"].iter().any(|name| {
                url.strip_prefix("https://channels.nixos.org/")
                    .is_some_and(|channel| channel.starts_with(name))
            })
    }

    fn compare_url(&self, old_rev: &str, new_rev: &str, shelter_origin: &str) -> Option<String> {
        if !is_safe_rev(old_rev) || !is_safe_rev(new_rev) {
            return None;
        }
        if let Some(project) = self.shelter_project(shelter_origin) {
            return Some(format!(
                "/{project}/compare?from={old_rev}&to={new_rev}&fromId={old_rev}&toId={new_rev}"
            ));
        }
        let kind = self.kind.as_deref()?;
        if kind == "tarball" {
            return self.is_nixpkgs().then(|| {
                format!("https://github.com/NixOS/nixpkgs/compare/{old_rev}...{new_rev}")
            });
        }
        let page = match kind {
            "github" => "compare",
            "gitlab" => "-/compare",
            _ => return None,
        };
        let (host, owner, repo) = (
            self.host.as_deref()?,
            self.owner.as_deref()?,
            self.repo.as_deref()?,
        );
        (valid_host(host) && valid_slug(owner) && valid_slug(repo))
            .then(|| format!("https://{host}/{owner}/{repo}/{page}/{old_rev}...{new_rev}"))
    }
}

/// The host of a kind of input that names a repository on one.
/// The channel of a release at `releases.nixos.org`: its URL without the name of the release, such as
/// `nixos-26.11pre1113206.f4a03c008967`, and the file.
fn release_channel(url: &str) -> Option<&str> {
    let path = url.strip_prefix("https://releases.nixos.org/")?;
    let (release, _) = path.rsplit_once('/')?;
    let (channel, release) = release.rsplit_once('/')?;
    let of = |name: &str| {
        (channel == name
            || channel
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('/')))
            && release.starts_with("nix")
    };
    (of("nixos") || of("nixpkgs")).then(|| &url[..url.len() - path.len() + channel.len()])
}

/// The URL of a tarball without what each of its revisions changes, which is shown beside it: the
/// revision itself, the query, and the name of a NixOS release.
fn tarball_label(url: &str, rev: Option<&str>) -> String {
    if let Some(channel) = release_channel(url) {
        return channel.to_owned();
    }
    let url = url.split('?').next().unwrap_or(url);
    match rev.filter(|rev| shelter_proto::pins::valid_rev(rev)) {
        Some(rev) => url.replace(rev, "…"),
        None => url.to_owned(),
    }
}

fn default_host(kind: &str) -> Option<&'static str> {
    match kind {
        "github" => Some("github.com"),
        "gitlab" => Some("gitlab.com"),
        "sourcehut" => Some("git.sr.ht"),
        _ => None,
    }
}

fn url_host(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str().filter(|host| !host.is_empty())?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

fn lock_ref_attr<'a>(r: &'a LockRef, name: &str) -> Option<&'a str> {
    r.attrs
        .iter()
        .find(|attr| attr.name == name)
        .map(|attr| attr.value.as_str())
}

fn is_safe_rev(rev: &str) -> bool {
    (7..=64).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 200
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 100
        && slug != "."
        && slug != ".."
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: &str = "https://shelter.example";

    fn text(text: &str) -> FlakeFile {
        FlakeFile::Text(text.to_owned())
    }

    #[test]
    fn diffs_flake_lock_added_updated_removed_and_same_rev_hash_warning() {
        let old = r#"{
          "nodes": {
            "root": { "inputs": { "nixpkgs": "nixpkgs", "old": "old", "tampered": "tampered" } },
            "nixpkgs": {
              "locked": {
                "type": "github", "owner": "NixOS", "repo": "nixpkgs",
                "rev": "1111111111111111111111111111111111111111",
                "narHash": "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "lastModified": 1700000000
              }
            },
            "old": {
              "locked": {
                "type": "github", "owner": "org", "repo": "old",
                "rev": "2222222222222222222222222222222222222222",
                "narHash": "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
              }
            },
            "tampered": {
              "locked": {
                "type": "github", "owner": "org", "repo": "pkg",
                "rev": "3333333333333333333333333333333333333333",
                "narHash": "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
              }
            }
          },
          "root": "root",
          "version": 7
        }"#;
        let new = r#"{
          "nodes": {
            "root": { "inputs": { "nixpkgs": "nixpkgs", "added": "added", "tampered": "tampered" } },
            "nixpkgs": {
              "locked": {
                "type": "github", "owner": "NixOS", "repo": "nixpkgs",
                "rev": "4444444444444444444444444444444444444444",
                "narHash": "sha256-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=",
                "lastModified": 1700345600
              }
            },
            "added": {
              "locked": {
                "type": "git", "url": "https://shelter.example/alice/api.git",
                "rev": "5555555555555555555555555555555555555555",
                "narHash": "sha256-CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC="
              }
            },
            "tampered": {
              "locked": {
                "type": "github", "owner": "org", "repo": "pkg",
                "rev": "3333333333333333333333333333333333333333",
                "narHash": "sha256-DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD="
              }
            }
          },
          "root": "root",
          "version": 7
        }"#;

        let diff = diff_flake_lock(&text(old), &text(new), ORIGIN).unwrap();
        assert_eq!(diff.added, 1);
        assert_eq!(diff.updated, 2);
        assert_eq!(diff.removed, 1);
        let nixpkgs = diff.entries.iter().find(|e| e.name == "nixpkgs").unwrap();
        assert_eq!(
            nixpkgs.compare_url.as_deref(),
            Some(
                "https://github.com/NixOS/nixpkgs/compare/1111111111111111111111111111111111111111...4444444444444444444444444444444444444444"
            )
        );
        assert!(!nixpkgs.same_rev_hash_changed);

        let added = diff.entries.iter().find(|e| e.name == "added").unwrap();
        assert_eq!(added.kind, LockChangeKind::Added);
        assert_eq!(added.source_label, "alice/api");

        let tampered = diff.entries.iter().find(|e| e.name == "tampered").unwrap();
        assert!(tampered.same_rev_hash_changed);
    }

    #[test]
    fn diffs_tack_lock_with_groups_signers_and_nixpkgs_tarball_compare() {
        let toml = r#"
[inputs.nixpkgs]
url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst"
[inputs.desktop.niri]
url = "github:niri-wm/niri"
"#;
        let old = r#"{
          "nixpkgs": {
            "type": "tarball",
            "url": "https://releases.nixos.org/nixpkgs/nixpkgs-27.05/nixexprs.tar.zst",
            "rev": "1111111111111111111111111111111111111111",
            "narHash": "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "lastModified": 1700000000
          }
        }"#;
        let new = r#"{
          "nixpkgs": {
            "type": "tarball",
            "url": "https://releases.nixos.org/nixpkgs/nixpkgs-27.05/nixexprs.tar.zst",
            "rev": "2222222222222222222222222222222222222222",
            "narHash": "sha256-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=",
            "lastModified": 1700086400
          },
          "niri": {
            "type": "github",
            "owner": "niri-wm",
            "repo": "niri",
            "rev": "3333333333333333333333333333333333333333",
            "narHash": "sha256-CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC=",
            "signedBy": { "signer": "alice" }
          }
        }"#;

        let diff = diff_tack_lock(&text(old), &text(new), Some(toml), ORIGIN).unwrap();
        assert_eq!(diff.added, 1);
        assert_eq!(diff.updated, 1);
        let nixpkgs = diff.entries.iter().find(|e| e.name == "nixpkgs").unwrap();
        assert!(
            nixpkgs
                .compare_url
                .as_deref()
                .unwrap()
                .starts_with("https://github.com/NixOS/nixpkgs/compare/")
        );
        let niri = diff.entries.iter().find(|e| e.name == "niri").unwrap();
        assert_eq!(niri.group.as_deref(), Some("desktop"));
        assert_eq!(niri.new_claimed_signer.as_deref(), Some("alice"));
    }

    #[test]
    fn an_input_that_follows_nothing_is_removed() {
        let root = || {
            (
                "root",
                serde_json::json!({ "a": "a" }),
                serde_json::Value::Null,
            )
        };
        let leaf = |key| (key, serde_json::json!({}), serde_json::json!("2"));
        let with = lock(&[
            root(),
            ("a", serde_json::json!({ "x": "x" }), "1".into()),
            leaf("x"),
        ]);
        let without = lock(&[root(), ("a", serde_json::json!({ "x": [] }), "1".into())]);
        let change = |kind| [("a/x".to_owned(), kind)];
        assert_eq!(changes(&with, &without), change(LockChangeKind::Removed));
        assert_eq!(changes(&without, &with), change(LockChangeKind::Added));
    }

    /// The URL of a locked tarball names its revision, so each update changes it.
    #[test]
    fn an_update_of_a_tarball_changes_no_source() {
        let (one, two) = ("1".repeat(40), "2".repeat(40));
        let updated = |old: &str, new: &str| {
            let file = |url: &str, rev: &str| {
                let locked = serde_json::json!({ "type": "tarball", "url": url, "rev": rev });
                let root = serde_json::json!({ "a": "a" });
                lock(&[
                    ("root", root, serde_json::Value::Null),
                    ("a", serde_json::json!({}), locked),
                ])
            };
            let diff = diff_flake_lock(&file(old, &one), &file(new, &two), ORIGIN).unwrap();
            let [entry] = &diff.entries[..] else {
                panic!("{diff:?}")
            };
            (
                entry.source_label.clone(),
                entry.detail.clone(),
                entry.compare_url.clone(),
            )
        };
        let compare = format!("https://github.com/NixOS/nixpkgs/compare/{one}...{two}");
        let release = |path: &str| format!("https://releases.nixos.org/{path}");
        let (old, new) = (
            release("nixos/unstable/nixos-26.11pre1113206.f4a03c008967/nixexprs.tar.zst"),
            release("nixos/unstable/nixos-27.05pre1143916.23bf3288d87f/nixexprs.tar.xz"),
        );
        let unstable = release("nixos/unstable");
        assert_eq!(
            updated(&old, &new),
            (unstable.clone(), None, Some(compare.clone()))
        );
        let stable = release("nixos/26.11/nixos-26.11.2936.d33083e70a19/nixexprs.tar.zst");
        let note = format!("source {unstable} → {}", release("nixos/26.11"));
        assert_eq!(
            updated(&old, &stable),
            (release("nixos/26.11"), Some(note), Some(compare))
        );
        let forge = |rev: &str| format!("https://git.example/o/r/archive/{rev}.tar.gz?rev={rev}");
        assert_eq!(
            updated(&forge(&one), &forge(&two)),
            (
                "https://git.example/o/r/archive/….tar.gz".to_owned(),
                None,
                None
            )
        );
    }

    /// A `flake.lock` whose nodes have the `inputs` of the first and the revision or the attributes of
    /// the second.
    fn lock(nodes: &[(&str, serde_json::Value, serde_json::Value)]) -> FlakeFile {
        let nodes = nodes.iter().map(|(key, inputs, locked)| {
            let mut node = serde_json::json!({ "inputs": inputs });
            if let Some(rev) = locked.as_str() {
                node["locked"] = serde_json::json!({
                    "type": "github", "owner": "o", "repo": "r", "rev": rev.repeat(40), "narHash": rev,
                });
            } else if locked.is_object() {
                node["locked"] = locked.clone();
            }
            ((*key).to_owned(), node)
        });
        let nodes: serde_json::Map<_, _> = nodes.collect();
        let lock = serde_json::json!({ "version": 7, "root": "root", "nodes": nodes });
        FlakeFile::Text(lock.to_string())
    }

    fn changes(old: &FlakeFile, new: &FlakeFile) -> Vec<(String, LockChangeKind)> {
        let diff = diff_flake_lock(old, new, ORIGIN);
        let entries = diff.map(|diff| diff.entries).unwrap_or_default();
        entries
            .into_iter()
            .map(|entry| (entry.name, entry.kind))
            .collect()
    }

    #[test]
    fn inputs_are_paired_by_their_paths() {
        use LockChangeKind::*;
        use serde_json::json;
        let none = || json!({});
        let before = lock(&[
            ("root", json!({ "nixpkgs": "nixpkgs" }), json!(null)),
            ("nixpkgs", none(), json!("1")),
        ]);
        // What `nix flake lock` does when `home` brings a `nixpkgs` of its own.
        let after = lock(&[
            (
                "root",
                json!({ "home": "home", "nixpkgs": "nixpkgs_2" }),
                json!(null),
            ),
            ("home", json!({ "nixpkgs": "nixpkgs" }), json!("2")),
            ("nixpkgs", none(), json!("3")),
            ("nixpkgs_2", none(), json!("1")),
        ]);
        let added = [("home".into(), Added), ("home/nixpkgs".into(), Added)];
        assert_eq!(changes(&before, &after), added);
        let removed = [("home".into(), Removed), ("home/nixpkgs".into(), Removed)];
        assert_eq!(changes(&after, &before), removed);

        // `home` follows the other one instead, which has another revision.
        let follows = lock(&[
            (
                "root",
                json!({ "home": "home", "nixpkgs": "nixpkgs" }),
                json!(null),
            ),
            ("home", json!({ "nixpkgs": ["nixpkgs"] }), json!("2")),
            ("nixpkgs", none(), json!("1")),
        ]);
        let updated = [("home/nixpkgs".into(), Updated)];
        assert_eq!(changes(&after, &follows), updated);
        assert_eq!(changes(&follows, &after), updated);
        assert_eq!(changes(&after, &after), []);
    }

    #[test]
    fn a_lock_file_that_cannot_be_read_removes_nothing() {
        let before = lock(&[
            (
                "root",
                serde_json::json!({ "a": "a" }),
                serde_json::json!(null),
            ),
            ("a", serde_json::json!({}), serde_json::json!("1")),
        ]);
        let broken = [
            text("<<<<<<< conflict"),
            FlakeFile::Unreadable("flake.lock is a directory".into()),
        ];
        for broken in &broken {
            for (old, new) in [(&before, broken), (broken, &before)] {
                let diff = diff_flake_lock(old, new, ORIGIN).unwrap();
                assert!(diff.unreadable.is_some());
                assert_eq!((diff.removed, diff.added, diff.entries), (0, 0, vec![]));
                assert!(
                    diff_tack_lock(broken, new, None, ORIGIN)
                        .unwrap()
                        .unreadable
                        .is_some()
                );
            }
        }
        // One that is gone did remove its inputs.
        assert_eq!(
            changes(&before, &FlakeFile::Missing),
            [("a".into(), LockChangeKind::Removed)]
        );
    }

    #[test]
    fn another_host_is_shown_and_not_linked() {
        use serde_json::json;
        let input = |rev: &str, more: serde_json::Value| {
            let mut locked = json!({ "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": rev.repeat(40) });
            let object = locked.as_object_mut().unwrap();
            object.extend(more.as_object().unwrap().clone());
            lock(&[
                ("root", json!({ "nixpkgs": "nixpkgs" }), json!(null)),
                ("nixpkgs", json!({}), locked),
            ])
        };
        let one = |old: &FlakeFile, new: &FlakeFile| {
            let mut diff = diff_flake_lock(old, new, ORIGIN).unwrap();
            assert_eq!(diff.entries.len(), 1);
            diff.entries.remove(0)
        };
        let usual = input("1", json!({}));
        let evil = json!({ "host": "evil.example" });
        for new in [input("2", evil.clone()), input("1", evil.clone())] {
            let moved = one(&usual, &new);
            assert_eq!(moved.source_label, "github:NixOS/nixpkgs?host=evil.example");
            assert_eq!(moved.old_host.as_deref(), Some("github.com"));
            assert_eq!(moved.new_host.as_deref(), Some("evil.example"));
            assert!(moved.host_changed);
            assert_eq!(moved.compare_url, None);
        }
        let same = one(&usual, &input("2", json!({ "host": "GitHub.com" })));
        assert!(!same.host_changed);
        assert_eq!(same.source_label, "github:NixOS/nixpkgs");
        assert!(same.compare_url.is_some());
        // An input of an unusual host may have its link, but always shows the host.
        let enterprise = one(&input("1", evil.clone()), &input("2", evil));
        assert!(!enterprise.host_changed && enterprise.source_label.ends_with("evil.example"));
        // GitHub inputs have no URL, so one that is there isn't what is fetched.
        let url = json!({ "url": "https://shelter.example/alice/api.git" });
        assert_eq!(
            one(&usual, &input("2", url)).source_label,
            "github:NixOS/nixpkgs"
        );
    }

    #[test]
    fn a_signer_is_what_the_file_claims() {
        let pin = |rev: &str, signer: Option<&str>, host: &str| {
            let mut pin = serde_json::json!({
                "type": "git", "url": format!("https://{host}/o/r"), "rev": rev.repeat(40), "narHash": rev,
            });
            if let Some(signer) = signer {
                pin["signedBy"] = serde_json::json!({ "signer": signer });
            }
            text(&serde_json::json!({ "lib": pin }).to_string())
        };
        let one = |old: &FlakeFile, new: &FlakeFile| {
            diff_tack_lock(old, new, None, ORIGIN).map(|mut diff| diff.entries.remove(0))
        };
        let signed = pin("1", Some("alice"), "a.example");
        // The revision is the same, so the entry has to say what changed.
        let dropped = one(&signed, &pin("1", None, "a.example")).unwrap();
        assert_eq!(dropped.signer_change, Some(LockChangeKind::Removed));
        assert_eq!(dropped.old_claimed_signer.as_deref(), Some("alice"));
        assert_eq!(
            dropped.detail.as_deref(),
            Some("claimed signer alice → none")
        );
        let other = one(&signed, &pin("2", Some("mallory"), "b.example")).unwrap();
        assert_eq!(other.signer_change, Some(LockChangeKind::Updated));
        assert!(other.host_changed);
        assert_eq!(one(&signed, &signed), None);
        let same = one(&signed, &pin("2", Some("alice"), "a.example")).unwrap();
        assert_eq!(same.signer_change, None);
        assert_eq!(same.detail, None);
    }
}
