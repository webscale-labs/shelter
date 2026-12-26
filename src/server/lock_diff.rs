//! Human-readable structural diffs for Nix `flake.lock` and Tack `.tack/pins.lock.json` files.
//!
//! Pure, bounded, Apache-2.0 parsing on top of [`crate::server::flake`] and [`crate::server::tack`].
//! Surfaces added, updated, and removed pins with revision arrows, timestamp deltas, clickable
//! upstream/Shelter compare URLs, and integrity warnings when a `narHash` changes on an unchanged
//! commit revision.

use std::collections::{BTreeMap, BTreeSet};

use crate::server::flake::{self, LockNode, LockRef};
use crate::server::tack::{self, TackLockEntry};

const MAX_DIFF_ENTRIES: usize = 256;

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
    pub name: String,
    pub kind: LockChangeKind,
    /// Tack input group when declared in `.tack/pins.toml`.
    pub group: Option<String>,
    /// Compact human-readable source (`github:owner/repo`, `owner/project`, URL, …).
    pub source_label: String,
    pub old_rev: Option<String>,
    pub new_rev: Option<String>,
    pub old_nar_hash: Option<String>,
    pub new_nar_hash: Option<String>,
    /// Seconds since Unix epoch.
    pub old_modified: Option<i64>,
    pub new_modified: Option<i64>,
    pub old_signed_by: Option<String>,
    pub new_signed_by: Option<String>,
    /// True when the commit revision did not change but `narHash` changed.
    pub same_rev_hash_changed: bool,
    /// Clickable compare URL (GitHub, GitLab, SourceHut, or same-origin Shelter) when both
    /// revisions are known.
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
}

/// Computes a structural diff between two `flake.lock` texts. Returns `None` if neither side
/// parses or no inputs changed.
pub fn diff_flake_lock(
    old_text: Option<&str>,
    new_text: Option<&str>,
    shelter_origin: &str,
) -> Option<LockFileDiff> {
    let old_map = old_text
        .and_then(|text| flake::parse_lock(text).ok())
        .map(|(lock, _)| flake_node_map(&lock))
        .unwrap_or_default();
    let new_map = new_text
        .and_then(|text| flake::parse_lock(text).ok())
        .map(|(lock, _)| flake_node_map(&lock))
        .unwrap_or_default();
    if old_map.is_empty() && new_map.is_empty() {
        return None;
    }

    let mut names: BTreeSet<&str> = BTreeSet::new();
    names.extend(old_map.keys().map(String::as_str));
    names.extend(new_map.keys().map(String::as_str));

    let mut entries = Vec::new();
    let mut added = 0i64;
    let mut updated = 0i64;
    let mut removed = 0i64;

    for name in names {
        let old = old_map.get(name);
        let new = new_map.get(name);
        let item = match (old, new) {
            (None, Some(n)) => {
                added += 1;
                LockInputDiff {
                    name: name.to_owned(),
                    kind: LockChangeKind::Added,
                    group: None,
                    source_label: flake_source_label(n, shelter_origin),
                    old_rev: None,
                    new_rev: n.locked.as_ref().and_then(|l| l.rev.clone()),
                    old_nar_hash: None,
                    new_nar_hash: n.locked.as_ref().and_then(|l| l.nar_hash.clone()),
                    old_modified: None,
                    new_modified: n.locked.as_ref().and_then(|l| l.last_modified),
                    old_signed_by: None,
                    new_signed_by: None,
                    same_rev_hash_changed: false,
                    compare_url: None,
                    detail: None,
                }
            }
            (Some(o), None) => {
                removed += 1;
                LockInputDiff {
                    name: name.to_owned(),
                    kind: LockChangeKind::Removed,
                    group: None,
                    source_label: flake_source_label(o, shelter_origin),
                    old_rev: o.locked.as_ref().and_then(|l| l.rev.clone()),
                    new_rev: None,
                    old_nar_hash: o.locked.as_ref().and_then(|l| l.nar_hash.clone()),
                    new_nar_hash: None,
                    old_modified: o.locked.as_ref().and_then(|l| l.last_modified),
                    new_modified: None,
                    old_signed_by: None,
                    new_signed_by: None,
                    same_rev_hash_changed: false,
                    compare_url: None,
                    detail: None,
                }
            }
            (Some(o), Some(n)) => {
                let Some(diff) = diff_flake_node(name, o, n, shelter_origin) else {
                    continue;
                };
                updated += 1;
                diff
            }
            (None, None) => continue,
        };
        if entries.len() < MAX_DIFF_ENTRIES {
            entries.push(item);
        }
    }

    if entries.is_empty() {
        return None;
    }
    Some(LockFileDiff {
        path: "flake.lock".to_owned(),
        kind: LockFileKind::Flake,
        added,
        updated,
        removed,
        entries,
    })
}

fn flake_node_map(lock: &flake::FlakeLock) -> BTreeMap<String, LockNode> {
    lock.nodes
        .iter()
        .filter(|node| node.key != lock.root)
        .map(|node| (node.key.clone(), node.clone()))
        .collect()
}

fn diff_flake_node(
    name: &str,
    old: &LockNode,
    new: &LockNode,
    shelter_origin: &str,
) -> Option<LockInputDiff> {
    let old_l = old.locked.as_ref();
    let new_l = new.locked.as_ref();
    let old_rev = old_l.and_then(|l| l.rev.clone());
    let new_rev = new_l.and_then(|l| l.rev.clone());
    let old_hash = old_l.and_then(|l| l.nar_hash.clone());
    let new_hash = new_l.and_then(|l| l.nar_hash.clone());
    let old_mod = old_l.and_then(|l| l.last_modified);
    let new_mod = new_l.and_then(|l| l.last_modified);
    let old_label = flake_source_label(old, shelter_origin);
    let new_label = flake_source_label(new, shelter_origin);

    let detail = describe_ref_changes(
        old_l.and_then(|l| l.kind.as_deref()),
        new_l.and_then(|l| l.kind.as_deref()),
        old_l.and_then(|l| l.ref_name.as_deref()),
        new_l.and_then(|l| l.ref_name.as_deref()),
        &old_label,
        &new_label,
    );

    if old_rev == new_rev && old_hash == new_hash && detail.is_none() {
        return None;
    }

    let same_rev_hash_changed =
        old_rev.is_some() && old_rev == new_rev && old_hash.is_some() && old_hash != new_hash;
    let compare_url = match (&old_rev, &new_rev, new_l) {
        (Some(from), Some(to), Some(locked)) if from != to => {
            compare_url_for_ref(locked, from, to, shelter_origin)
        }
        _ => None,
    };

    Some(LockInputDiff {
        name: name.to_owned(),
        kind: LockChangeKind::Updated,
        group: None,
        source_label: new_label,
        old_rev,
        new_rev,
        old_nar_hash: old_hash,
        new_nar_hash: new_hash,
        old_modified: old_mod,
        new_modified: new_mod,
        old_signed_by: None,
        new_signed_by: None,
        same_rev_hash_changed,
        compare_url,
        detail,
    })
}

fn flake_source_label(node: &LockNode, shelter_origin: &str) -> String {
    if let Some(locked) = &node.locked {
        if let Some(url) = locked.url.as_deref()
            && let Some(project) = tack::shelter_project_from_url(url, shelter_origin)
        {
            return project;
        }
        return lock_ref_label(locked);
    }
    if let Some(orig) = &node.original {
        return lock_ref_label(orig);
    }
    node.key.clone()
}

fn lock_ref_label(r: &LockRef) -> String {
    match r.kind.as_deref() {
        Some(kind @ ("github" | "gitlab" | "sourcehut")) => match (&r.owner, &r.repo) {
            (Some(owner), Some(repo)) => format!("{kind}:{owner}/{repo}"),
            _ => kind.to_owned(),
        },
        Some(kind) => r
            .url
            .clone()
            .or_else(|| lock_ref_attr(r, "id").map(str::to_owned))
            .unwrap_or_else(|| kind.to_owned()),
        None => r.url.clone().unwrap_or_default(),
    }
}

fn lock_ref_attr<'a>(r: &'a LockRef, name: &str) -> Option<&'a str> {
    r.attrs
        .iter()
        .find(|attr| attr.name == name)
        .map(|attr| attr.value.as_str())
}

fn compare_url_for_ref(
    r: &LockRef,
    old_rev: &str,
    new_rev: &str,
    shelter_origin: &str,
) -> Option<String> {
    compare_url_for_parts(
        r.kind.as_deref(),
        lock_ref_attr(r, "host"),
        r.owner.as_deref(),
        r.repo.as_deref(),
        r.url.as_deref(),
        old_rev,
        new_rev,
        shelter_origin,
    )
}

/// Computes a structural diff between two `.tack/pins.lock.json` texts, optionally enriching
/// entries with Tack group names from `.tack/pins.toml`.
pub fn diff_tack_lock(
    old_text: Option<&str>,
    new_text: Option<&str>,
    new_pins_toml: Option<&str>,
    shelter_origin: &str,
) -> Option<LockFileDiff> {
    let old_map = old_text
        .and_then(|text| tack::parse_pins_lock(text).ok())
        .map(|(lock, _)| tack_entry_map(&lock))
        .unwrap_or_default();
    let new_map = new_text
        .and_then(|text| tack::parse_pins_lock(text).ok())
        .map(|(lock, _)| tack_entry_map(&lock))
        .unwrap_or_default();
    if old_map.is_empty() && new_map.is_empty() {
        return None;
    }

    let groups: BTreeMap<String, String> = new_pins_toml
        .and_then(|text| tack::parse_pins_toml(text).ok())
        .map(|(cfg, _)| {
            cfg.inputs
                .into_iter()
                .filter_map(|input| Some((input.name, input.group?)))
                .collect()
        })
        .unwrap_or_default();

    let mut names: BTreeSet<&str> = BTreeSet::new();
    names.extend(old_map.keys().map(String::as_str));
    names.extend(new_map.keys().map(String::as_str));

    let mut entries = Vec::new();
    let mut added = 0i64;
    let mut updated = 0i64;
    let mut removed = 0i64;

    for name in names {
        let group = groups.get(name).cloned();
        let item = match (old_map.get(name), new_map.get(name)) {
            (None, Some(n)) => {
                added += 1;
                LockInputDiff {
                    name: name.to_owned(),
                    kind: LockChangeKind::Added,
                    group,
                    source_label: tack_source_label(n, shelter_origin),
                    old_rev: None,
                    new_rev: n.rev.clone(),
                    old_nar_hash: None,
                    new_nar_hash: n.nar_hash.clone().or_else(|| n.sha256.clone()),
                    old_modified: None,
                    new_modified: n.last_modified,
                    old_signed_by: None,
                    new_signed_by: n.signed_by.clone(),
                    same_rev_hash_changed: false,
                    compare_url: None,
                    detail: None,
                }
            }
            (Some(o), None) => {
                removed += 1;
                LockInputDiff {
                    name: name.to_owned(),
                    kind: LockChangeKind::Removed,
                    group,
                    source_label: tack_source_label(o, shelter_origin),
                    old_rev: o.rev.clone(),
                    new_rev: None,
                    old_nar_hash: o.nar_hash.clone().or_else(|| o.sha256.clone()),
                    new_nar_hash: None,
                    old_modified: o.last_modified,
                    new_modified: None,
                    old_signed_by: o.signed_by.clone(),
                    new_signed_by: None,
                    same_rev_hash_changed: false,
                    compare_url: None,
                    detail: None,
                }
            }
            (Some(o), Some(n)) => {
                let Some(diff) = diff_tack_entry(name, group, o, n, shelter_origin) else {
                    continue;
                };
                updated += 1;
                diff
            }
            (None, None) => continue,
        };
        if entries.len() < MAX_DIFF_ENTRIES {
            entries.push(item);
        }
    }

    if entries.is_empty() {
        return None;
    }
    Some(LockFileDiff {
        path: ".tack/pins.lock.json".to_owned(),
        kind: LockFileKind::Tack,
        added,
        updated,
        removed,
        entries,
    })
}

fn tack_entry_map(lock: &tack::TackLock) -> BTreeMap<String, TackLockEntry> {
    lock.entries
        .iter()
        .map(|entry| (entry.name.clone(), entry.clone()))
        .collect()
}

fn diff_tack_entry(
    name: &str,
    group: Option<String>,
    old: &TackLockEntry,
    new: &TackLockEntry,
    shelter_origin: &str,
) -> Option<LockInputDiff> {
    let old_hash = old.nar_hash.clone().or_else(|| old.sha256.clone());
    let new_hash = new.nar_hash.clone().or_else(|| new.sha256.clone());
    let old_label = tack_source_label(old, shelter_origin);
    let new_label = tack_source_label(new, shelter_origin);
    let detail = describe_ref_changes(
        old.kind.as_deref(),
        new.kind.as_deref(),
        old.ref_name.as_deref(),
        new.ref_name.as_deref(),
        &old_label,
        &new_label,
    );

    if old.rev == new.rev
        && old_hash == new_hash
        && old.signed_by == new.signed_by
        && old.patched == new.patched
        && detail.is_none()
    {
        return None;
    }

    let same_rev_hash_changed =
        old.rev.is_some() && old.rev == new.rev && old_hash.is_some() && old_hash != new_hash;
    let compare_url = match (&old.rev, &new.rev) {
        (Some(from), Some(to)) if from != to => compare_url_for_parts(
            new.kind.as_deref(),
            new.host.as_deref(),
            new.owner.as_deref(),
            new.repo.as_deref(),
            new.url.as_deref(),
            from,
            to,
            shelter_origin,
        ),
        _ => None,
    };

    Some(LockInputDiff {
        name: name.to_owned(),
        kind: LockChangeKind::Updated,
        group,
        source_label: new_label,
        old_rev: old.rev.clone(),
        new_rev: new.rev.clone(),
        old_nar_hash: old_hash,
        new_nar_hash: new_hash,
        old_modified: old.last_modified,
        new_modified: new.last_modified,
        old_signed_by: old.signed_by.clone(),
        new_signed_by: new.signed_by.clone(),
        same_rev_hash_changed,
        compare_url,
        detail,
    })
}

fn tack_source_label(entry: &TackLockEntry, shelter_origin: &str) -> String {
    if let Some(url) = entry.url.as_deref()
        && let Some(project) = tack::shelter_project_from_url(url, shelter_origin)
    {
        return project;
    }
    match entry.kind.as_deref() {
        Some(kind @ ("github" | "gitlab" | "sourcehut")) => match (&entry.owner, &entry.repo) {
            (Some(owner), Some(repo)) => format!("{kind}:{owner}/{repo}"),
            _ => kind.to_owned(),
        },
        Some("tarball") => entry
            .url
            .as_deref()
            .map(|url| url.split('?').next().unwrap_or(url).to_owned())
            .unwrap_or_else(|| "tarball".to_owned()),
        Some(kind) => entry.url.clone().unwrap_or_else(|| kind.to_owned()),
        None => entry.url.clone().unwrap_or_default(),
    }
}

fn describe_ref_changes(
    old_kind: Option<&str>,
    new_kind: Option<&str>,
    old_ref: Option<&str>,
    new_ref: Option<&str>,
    old_label: &str,
    new_label: &str,
) -> Option<String> {
    let mut notes = Vec::new();
    if old_kind != new_kind {
        notes.push(format!(
            "type {} → {}",
            old_kind.unwrap_or("none"),
            new_kind.unwrap_or("none")
        ));
    }
    if old_ref != new_ref {
        notes.push(format!(
            "ref {} → {}",
            old_ref.unwrap_or("none"),
            new_ref.unwrap_or("none")
        ));
    }
    if old_label != new_label && !old_label.is_empty() && !new_label.is_empty() {
        notes.push(format!("source {old_label} → {new_label}"));
    }
    (!notes.is_empty()).then(|| notes.join("; "))
}

#[allow(clippy::too_many_arguments)]
fn compare_url_for_parts(
    kind: Option<&str>,
    host: Option<&str>,
    owner: Option<&str>,
    repo: Option<&str>,
    url: Option<&str>,
    old_rev: &str,
    new_rev: &str,
    shelter_origin: &str,
) -> Option<String> {
    if !is_safe_rev(old_rev) || !is_safe_rev(new_rev) {
        return None;
    }
    if let Some(raw_url) = url
        && let Some(project) = tack::shelter_project_from_url(raw_url, shelter_origin)
    {
        return Some(format!(
            "/{project}/compare?from={old_rev}&to={new_rev}&fromId={old_rev}&toId={new_rev}"
        ));
    }
    match kind {
        Some("github") => {
            let (owner, repo) = (owner?, repo?);
            let host = host.unwrap_or("github.com");
            if !valid_host(host) || !valid_slug(owner) || !valid_slug(repo) {
                return None;
            }
            Some(format!(
                "https://{host}/{owner}/{repo}/compare/{old_rev}...{new_rev}"
            ))
        }
        Some("gitlab") => {
            let (owner, repo) = (owner?, repo?);
            let host = host.unwrap_or("gitlab.com");
            if !valid_host(host) || !valid_slug(owner) || !valid_slug(repo) {
                return None;
            }
            Some(format!(
                "https://{host}/{owner}/{repo}/-/compare/{old_rev}...{new_rev}"
            ))
        }
        Some("tarball") => {
            // Nixpkgs channels tarballs track NixOS/nixpkgs commits directly.
            let raw = url?;
            if raw.starts_with("https://releases.nixos.org/nixpkgs/")
                || raw.starts_with("https://channels.nixos.org/nixpkgs")
            {
                return Some(format!(
                    "https://github.com/NixOS/nixpkgs/compare/{old_rev}...{new_rev}"
                ));
            }
            None
        }
        _ => None,
    }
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

        let diff = diff_flake_lock(Some(old), Some(new), "https://shelter.example").unwrap();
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

        let diff =
            diff_tack_lock(Some(old), Some(new), Some(toml), "https://shelter.example").unwrap();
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
        assert_eq!(niri.new_signed_by.as_deref(), Some("alice"));
    }
}
