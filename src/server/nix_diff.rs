//! Closure snapshots (in `dix` v1 JSON format) and Apache-2.0 closure diffing.
//!
//! A snapshot captures the runtime closure of one built Nix store path as `{ version: 1, path,
//! closure: [{ path, narSize }], selected }`. Comparing two snapshots reports total closure size
//! and path-count deltas along with added, removed, upgraded, downgraded, and rebuilt packages.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::server::nix_store;

/// Format version of `dix snapshot` JSON documents.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;

const MAX_SNAPSHOT_BYTES: usize = 512 << 10;
const MAX_CLOSURE_ENTRIES: usize = 2_048;
/// Maximum package rows kept per category in a UI [`ClosureDiff`].
const MAX_DIFF_ITEMS: usize = 64;

/// One store path in a [`ClosureSnapshot`], matching `dix`'s `StorePathInfo` plus optional
/// runtime `references` for in-browser `nix why-depends` chains.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosureEntry {
    pub path: String,
    pub nar_size: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<String>,
}

/// A `dix` v1-compatible JSON closure snapshot of a built Nix output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureSnapshot {
    pub version: u32,
    pub path: String,
    pub closure: Vec<ClosureEntry>,
    #[serde(default)]
    pub selected: Vec<String>,
}

impl ClosureSnapshot {
    /// Parses and validates a `dix` v1 snapshot JSON document.
    pub fn parse(json: &str) -> anyhow::Result<Self> {
        #[derive(Deserialize)]
        struct Probe {
            version: u32,
        }
        ensure!(
            json.len() <= MAX_SNAPSHOT_BYTES,
            "closure snapshot exceeds {MAX_SNAPSHOT_BYTES} bytes"
        );
        let probe: Probe =
            serde_json::from_str(json).context("input is not a closure snapshot document")?;
        if probe.version != SNAPSHOT_FORMAT_VERSION {
            bail!(
                "unsupported closure snapshot version {} (supported: {SNAPSHOT_FORMAT_VERSION})",
                probe.version
            );
        }
        let doc: Self =
            serde_json::from_str(json).context("failed to parse closure snapshot document")?;
        ensure!(
            nix_store::is_store_path(&doc.path),
            "snapshot root is not a store path: {}",
            doc.path
        );
        ensure!(
            doc.closure.len() <= MAX_CLOSURE_ENTRIES,
            "closure snapshot has more than {MAX_CLOSURE_ENTRIES} entries"
        );
        for entry in &doc.closure {
            ensure!(
                nix_store::is_store_path(&entry.path),
                "closure entry is not a store path: {}",
                entry.path
            );
            for reference in &entry.references {
                ensure!(
                    nix_store::is_store_path(reference),
                    "closure reference is not a store path: {reference}"
                );
            }
        }
        Ok(doc)
    }

    /// Serializes to compact `dix` v1 JSON if within the storage limit.
    pub fn to_json(&self) -> Option<String> {
        let json = serde_json::to_string(self).ok()?;
        (json.len() <= MAX_SNAPSHOT_BYTES).then_some(json)
    }

    /// Builds a host-validated `dix` v1 snapshot by walking the runtime closure of `root` in a
    /// validated map of `store_path -> (nar_size, references)`.
    pub fn from_closure_graph(root: &str, graph: &HashMap<&str, (u64, &[String])>) -> Option<Self> {
        if !nix_store::is_store_path(root) || !graph.contains_key(root) {
            return None;
        }
        let mut seen = HashSet::new();
        let mut queue = VecDeque::new();
        let mut closure = Vec::new();
        seen.insert(root);
        queue.push_back(root);
        while let Some(path) = queue.pop_front() {
            let Some(&(nar_size, refs)) = graph.get(path) else {
                continue;
            };
            if closure.len() >= MAX_CLOSURE_ENTRIES {
                return None;
            }
            let mut clean_refs: Vec<String> = refs
                .iter()
                .filter(|r| nix_store::is_store_path(r) && r.as_str() != path)
                .cloned()
                .collect();
            clean_refs.sort();
            clean_refs.dedup();
            closure.push(ClosureEntry {
                path: path.to_owned(),
                nar_size,
                references: clean_refs,
            });
            for reference in refs {
                if seen.insert(reference.as_str()) {
                    queue.push_back(reference.as_str());
                }
            }
        }
        closure.sort_by(|a, b| a.path.cmp(&b.path));
        Some(Self {
            version: SNAPSHOT_FORMAT_VERSION,
            path: root.to_owned(),
            closure,
            selected: Vec::new(),
        })
    }
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClosureChangeKind {
    Added,
    Removed,
    Upgraded,
    Downgraded,
    Changed,
    Rebuilt,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosurePackageDiff {
    pub name: String,
    pub kind: ClosureChangeKind,
    pub from_versions: Vec<String>,
    pub to_versions: Vec<String>,
    pub size_delta: i64,
}

/// Summary and per-package breakdown of the difference between two runtime closures.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClosureDiff {
    pub size_before: i64,
    pub size_after: i64,
    pub size_delta: i64,
    pub path_count_before: i64,
    pub path_count_after: i64,
    pub path_count_delta: i64,
    pub added: Vec<ClosurePackageDiff>,
    pub removed: Vec<ClosurePackageDiff>,
    pub changed: Vec<ClosurePackageDiff>,
    pub total_added: u32,
    pub total_removed: u32,
    pub total_changed: u32,
}

/// Closure diff for one named package output (`packages.<system>.<attr>`).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputClosureDiff {
    pub attr: String,
    pub system: String,
    pub diff: ClosureDiff,
}

/// One store path inside a runtime closure, prepared for the interactive Closure Explorer UI.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosureNodeView {
    pub path: String,
    pub name: String,
    pub version: Option<String>,
    pub nar_size: i64,
    /// Shortest reference chain from the package root to this store path (`nix why-depends`),
    /// empty when the closure's reference graph is unavailable.
    pub why_path: Vec<String>,
    /// Number of other store paths in the closure that directly reference this path.
    pub referenced_by: i64,
}

/// Full runtime closure breakdown of a single built package output, sorted largest-first.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosureSnapshotView {
    pub root: String,
    pub total_size: i64,
    pub path_count: i64,
    pub entries: Vec<ClosureNodeView>,
}

/// Parses the `References:` line of a signed `.narinfo` document into full `/nix/store/...` paths.
pub fn parse_narinfo_references(narinfo: &str) -> Vec<String> {
    for line in narinfo.lines() {
        let Some(rest) = line.strip_prefix("References:") else {
            continue;
        };
        return rest
            .split_whitespace()
            .map(|entry| format!("/nix/store/{entry}"))
            .filter(|path| nix_store::is_store_path(path))
            .collect();
    }
    Vec::new()
}

impl ClosureSnapshot {
    /// Fills empty `references` lists from an external map of `store_path -> references` (such as
    /// `.narinfo` rows in `shelter_nars` for snapshots recorded before references were stored).
    pub fn hydrate_references(&mut self, refs_by_hash: &HashMap<String, Vec<String>>) {
        for entry in &mut self.closure {
            if !entry.references.is_empty() {
                continue;
            }
            let Some(hash) = entry
                .path
                .strip_prefix("/nix/store/")
                .and_then(|rest| rest.get(..32))
            else {
                continue;
            };
            if let Some(refs) = refs_by_hash.get(hash) {
                let mut clean: Vec<String> = refs
                    .iter()
                    .filter(|r| r.as_str() != entry.path.as_str())
                    .cloned()
                    .collect();
                clean.sort();
                clean.dedup();
                entry.references = clean;
            }
        }
    }

    /// Computes shortest reference chains from `self.path` to every reachable entry (BFS) and
    /// incoming reference counts across the closure.
    fn shortest_why_paths(&self) -> (HashMap<&str, Vec<String>>, HashMap<&str, usize>) {
        let mut by_path: HashMap<&str, &[String]> = HashMap::with_capacity(self.closure.len());
        let mut incoming: HashMap<&str, usize> = HashMap::new();
        for entry in &self.closure {
            by_path.insert(entry.path.as_str(), entry.references.as_slice());
            for reference in &entry.references {
                if reference != &entry.path {
                    *incoming.entry(reference.as_str()).or_insert(0) += 1;
                }
            }
        }

        let mut parent: HashMap<&str, Option<&str>> = HashMap::new();
        let mut queue = VecDeque::new();
        if by_path.contains_key(self.path.as_str()) {
            parent.insert(self.path.as_str(), None);
            queue.push_back(self.path.as_str());
        }
        while let Some(curr) = queue.pop_front() {
            let Some(&refs) = by_path.get(curr) else {
                continue;
            };
            for next in refs {
                let next_str = next.as_str();
                if by_path.contains_key(next_str) && !parent.contains_key(next_str) {
                    parent.insert(next_str, Some(curr));
                    queue.push_back(next_str);
                }
            }
        }

        let mut chains: HashMap<&str, Vec<String>> = HashMap::with_capacity(parent.len());
        for &node in parent.keys() {
            let mut chain = Vec::new();
            let mut cursor = Some(node);
            while let Some(cur) = cursor {
                chain.push(cur.to_owned());
                if chain.len() >= 24 {
                    break;
                }
                cursor = parent.get(cur).copied().flatten();
            }
            chain.reverse();
            chains.insert(node, chain);
        }
        (chains, incoming)
    }

    /// Converts this validated snapshot into a largest-first [`ClosureSnapshotView`] for the UI.
    pub fn to_view(&self) -> ClosureSnapshotView {
        let total = total_size(&self.closure);
        let path_count = i64::try_from(self.closure.len()).unwrap_or(i64::MAX);
        let has_refs = self.closure.iter().any(|e| !e.references.is_empty());
        let (chains, incoming) = if has_refs {
            self.shortest_why_paths()
        } else {
            (HashMap::new(), HashMap::new())
        };
        let mut entries: Vec<ClosureNodeView> = self
            .closure
            .iter()
            .map(|entry| {
                let (name, version) = entry
                    .path
                    .strip_prefix("/nix/store/")
                    .and_then(|rest| rest.get(33..))
                    .map(split_drv_name)
                    .unwrap_or((entry.path.as_str(), ""));
                let why_path = chains.get(entry.path.as_str()).cloned().unwrap_or_default();
                let referenced_by = incoming
                    .get(entry.path.as_str())
                    .copied()
                    .and_then(|n| i64::try_from(n).ok())
                    .unwrap_or(0);
                ClosureNodeView {
                    path: entry.path.clone(),
                    name: name.to_owned(),
                    version: (!version.is_empty()).then(|| version.to_owned()),
                    nar_size: i64::try_from(entry.nar_size).unwrap_or(i64::MAX),
                    why_path,
                    referenced_by,
                }
            })
            .collect();
        entries.sort_by(|a, b| {
            b.nar_size
                .cmp(&a.nar_size)
                .then_with(|| a.path.cmp(&b.path))
        });
        ClosureSnapshotView {
            root: self.path.clone(),
            total_size: total,
            path_count,
            entries,
        }
    }
}

#[derive(Default)]
struct PackageBucket {
    paths: Vec<String>,
    versions: Vec<String>,
    total_size: u64,
}

impl ClosureDiff {
    /// Computes the structured package and size diff from `before` to `after`.
    pub fn between(before: &ClosureSnapshot, after: &ClosureSnapshot) -> Self {
        let size_before = total_size(&before.closure);
        let size_after = total_size(&after.closure);
        let path_count_before = i64::try_from(before.closure.len()).unwrap_or(i64::MAX);
        let path_count_after = i64::try_from(after.closure.len()).unwrap_or(i64::MAX);

        let old_buckets = group_packages(&before.closure);
        let new_buckets = group_packages(&after.closure);

        let mut added = Vec::new();
        let mut removed = Vec::new();
        let mut changed = Vec::new();

        for (name, old) in &old_buckets {
            match new_buckets.get(name) {
                None => {
                    let size_delta = -i64::try_from(old.total_size).unwrap_or(i64::MAX);
                    removed.push(ClosurePackageDiff {
                        name: name.clone(),
                        kind: ClosureChangeKind::Removed,
                        from_versions: old.versions.clone(),
                        to_versions: Vec::new(),
                        size_delta,
                    });
                }
                Some(new) => {
                    if old.paths == new.paths {
                        continue;
                    }
                    let size_delta = i64::try_from(new.total_size)
                        .unwrap_or(i64::MAX)
                        .saturating_sub(i64::try_from(old.total_size).unwrap_or(i64::MAX));
                    let kind = classify_change(&old.versions, &new.versions);
                    changed.push(ClosurePackageDiff {
                        name: name.clone(),
                        kind,
                        from_versions: old.versions.clone(),
                        to_versions: new.versions.clone(),
                        size_delta,
                    });
                }
            }
        }

        for (name, new) in &new_buckets {
            if old_buckets.contains_key(name) {
                continue;
            }
            let size_delta = i64::try_from(new.total_size).unwrap_or(i64::MAX);
            added.push(ClosurePackageDiff {
                name: name.clone(),
                kind: ClosureChangeKind::Added,
                from_versions: Vec::new(),
                to_versions: new.versions.clone(),
                size_delta,
            });
        }

        let sort_key = |item: &ClosurePackageDiff| {
            (
                std::cmp::Reverse(item.size_delta.unsigned_abs()),
                item.name.clone(),
            )
        };
        added.sort_by_key(sort_key);
        removed.sort_by_key(sort_key);
        changed.sort_by_key(|item| {
            let rank = match item.kind {
                ClosureChangeKind::Upgraded
                | ClosureChangeKind::Downgraded
                | ClosureChangeKind::Changed => 0u8,
                ClosureChangeKind::Rebuilt => 1u8,
                ClosureChangeKind::Added | ClosureChangeKind::Removed => 2u8,
            };
            (
                rank,
                std::cmp::Reverse(item.size_delta.unsigned_abs()),
                item.name.clone(),
            )
        });

        let total_added = u32::try_from(added.len()).unwrap_or(u32::MAX);
        let total_removed = u32::try_from(removed.len()).unwrap_or(u32::MAX);
        let total_changed = u32::try_from(changed.len()).unwrap_or(u32::MAX);
        added.truncate(MAX_DIFF_ITEMS);
        removed.truncate(MAX_DIFF_ITEMS);
        changed.truncate(MAX_DIFF_ITEMS);

        Self {
            size_before,
            size_after,
            size_delta: size_after.saturating_sub(size_before),
            path_count_before,
            path_count_after,
            path_count_delta: path_count_after.saturating_sub(path_count_before),
            added,
            removed,
            changed,
            total_added,
            total_removed,
            total_changed,
        }
    }
}

fn total_size(entries: &[ClosureEntry]) -> i64 {
    let sum = entries
        .iter()
        .fold(0u64, |acc, entry| acc.saturating_add(entry.nar_size));
    i64::try_from(sum).unwrap_or(i64::MAX)
}

fn group_packages(entries: &[ClosureEntry]) -> BTreeMap<String, PackageBucket> {
    let mut map: BTreeMap<String, PackageBucket> = BTreeMap::new();
    for entry in entries {
        let (name, version) = split_drv_name(&entry.path);
        let bucket = map.entry(name.to_owned()).or_default();
        bucket.paths.push(entry.path.clone());
        if !version.is_empty() && !bucket.versions.iter().any(|v| v == version) {
            bucket.versions.push(version.to_owned());
        }
        bucket.total_size = bucket.total_size.saturating_add(entry.nar_size);
    }
    for bucket in map.values_mut() {
        bucket.paths.sort();
        bucket.versions.sort_by(|a, b| compare_nix_versions(a, b));
    }
    map
}

fn classify_change(from: &[String], to: &[String]) -> ClosureChangeKind {
    if from == to {
        return ClosureChangeKind::Rebuilt;
    }
    if let ([old], [new]) = (from, to) {
        return match compare_nix_versions(old, new) {
            Ordering::Less => ClosureChangeKind::Upgraded,
            Ordering::Greater => ClosureChangeKind::Downgraded,
            Ordering::Equal => ClosureChangeKind::Rebuilt,
        };
    }
    ClosureChangeKind::Changed
}

/// The usual outputs of a package besides `out`, whose store paths end in their names.
const OUTPUTS: &[&str] = &[
    "bin", "data", "debug", "dev", "devdoc", "devman", "dist", "doc", "getent", "info", "lib",
    "libgcc", "locale", "login", "man", "modules", "mount", "static", "sudo", "swap", "terminfo",
];

/// Splits a Nix store path into `(name, version)` following Nix's `DrvName` rule: the version
/// starts at the first `-` followed by a digit, without the output that may follow it, like `-bin`
/// or `-lib`: all outputs of a package have one version.
pub fn split_drv_name(store_path: &str) -> (&str, &str) {
    let base = nix_store::parse(store_path)
        .map(|(_, name)| name)
        .unwrap_or(store_path);
    let bytes = base.as_bytes();
    for index in 0..bytes.len() {
        if bytes[index] == b'-'
            && bytes
                .get(index + 1)
                .is_some_and(|next| next.is_ascii_digit())
        {
            let version = &base[index + 1..];
            let version = match version.rsplit_once('-') {
                Some((version, output)) if OUTPUTS.contains(&output) => version,
                _ => version,
            };
            return (&base[..index], version);
        }
    }
    (base, "")
}

/// Compares two Nix version strings following `builtins.compareVersions` semantics.
pub fn compare_nix_versions(a: &str, b: &str) -> Ordering {
    let mut left = VersionParts::new(a);
    let mut right = VersionParts::new(b);
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (l, r) => {
                let l = l.unwrap_or("");
                let r = r.unwrap_or("");
                let ord = compare_component(l, r);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn compare_component(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let a_num = !a.is_empty() && a.bytes().all(|byte| byte.is_ascii_digit());
    let b_num = !b.is_empty() && b.bytes().all(|byte| byte.is_ascii_digit());
    if a_num && b_num {
        let a_trimmed = a.trim_start_matches('0');
        let b_trimmed = b.trim_start_matches('0');
        return a_trimmed
            .len()
            .cmp(&b_trimmed.len())
            .then_with(|| a_trimmed.cmp(b_trimmed));
    }
    if a == "pre" {
        return Ordering::Less;
    }
    if b == "pre" {
        return Ordering::Greater;
    }
    if a.is_empty() {
        return Ordering::Less;
    }
    if b.is_empty() {
        return Ordering::Greater;
    }
    if a_num != b_num {
        return if a_num {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    a.cmp(b)
}

struct VersionParts<'a> {
    rest: &'a str,
}

impl<'a> VersionParts<'a> {
    fn new(rest: &'a str) -> Self {
        Self { rest }
    }
}

impl<'a> Iterator for VersionParts<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        self.rest = self.rest.trim_start_matches(['.', '-']);
        if self.rest.is_empty() {
            return None;
        }
        let bytes = self.rest.as_bytes();
        let is_digit = bytes[0].is_ascii_digit();
        let mut end = 1;
        while end < bytes.len()
            && bytes[end] != b'.'
            && bytes[end] != b'-'
            && bytes[end].is_ascii_digit() == is_digit
        {
            end += 1;
        }
        let (part, tail) = self.rest.split_at(end);
        self.rest = tail;
        Some(part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(hash_digit: char, name: &str) -> String {
        format!("/nix/store/{}-{name}", hash_digit.to_string().repeat(32))
    }

    #[test]
    fn parses_exact_dix_v1_snapshot_json() {
        let json = r#"{
          "version": 1,
          "path": "/nix/store/00000000000000000000000000000001-nixos-system-25.11",
          "closure": [
            {"path": "/nix/store/00000000000000000000000000000001-nixos-system-25.11", "narSize": 1},
            {"path": "/nix/store/00000000000000000000000000000002-bash-5.2.15", "narSize": 5000000}
          ],
          "selected": ["/nix/store/00000000000000000000000000000002-bash-5.2.15"]
        }"#;
        let doc = ClosureSnapshot::parse(json).unwrap();
        assert_eq!(doc.version, 1);
        assert_eq!(doc.closure.len(), 2);
        assert_eq!(doc.closure[1].nar_size, 5_000_000);
        assert!(ClosureSnapshot::parse(r#"{"version": 2}"#).is_err());
    }

    #[test]
    fn splits_drv_names_and_compares_nix_versions() {
        assert_eq!(
            split_drv_name(&path('a', "openssl-3.4.0")),
            ("openssl", "3.4.0")
        );
        assert_eq!(
            split_drv_name(&path('a', "python3.12-urllib3-2.2.3")),
            ("python3.12-urllib3", "2.2.3")
        );
        assert_eq!(split_drv_name(&path('a', "my-script")), ("my-script", ""));
        assert_eq!(
            split_drv_name(&path('a', "glibc-2.40-66-bin")),
            ("glibc", "2.40-66")
        );
        assert_eq!(
            split_drv_name(&path('a', "fzf-0-unstable-2026-01-02")),
            ("fzf", "0-unstable-2026-01-02")
        );
        assert_eq!(compare_nix_versions("3.3.2", "3.3.10"), Ordering::Less);
        assert_eq!(compare_nix_versions("1.0pre1", "1.0"), Ordering::Less);
        assert_eq!(compare_nix_versions("3.4.0", "3.3.1"), Ordering::Greater);
    }

    #[test]
    fn diffs_added_removed_upgraded_downgraded_and_rebuilt_packages() {
        let entry = |p: String, nar_size: u64| ClosureEntry {
            path: p,
            nar_size,
            references: vec![],
        };
        let before = ClosureSnapshot {
            version: 1,
            path: path('a', "app-1.0"),
            closure: vec![
                entry(path('a', "app-1.0"), 1_000),
                entry(path('b', "openssl-3.3.1"), 3_000),
                entry(path('f', "openssl-3.3.1-bin"), 1_000),
                entry(path('c', "zlib-1.3.1"), 500),
                entry(path('d', "legacy-0.9"), 300),
            ],
            selected: vec![],
        };
        let after = ClosureSnapshot {
            version: 1,
            path: path('z', "app-1.0"),
            closure: vec![
                entry(path('z', "app-1.0"), 1_200),
                entry(path('1', "openssl-3.4.0"), 3_500),
                entry(path('4', "openssl-3.4.0-bin"), 1_000),
                entry(path('2', "zlib-1.3.0"), 450),
                entry(path('3', "zstd-1.5.7"), 800),
            ],
            selected: vec![],
        };

        let diff = ClosureDiff::between(&before, &after);
        assert_eq!(diff.size_before, 5_800);
        assert_eq!(diff.size_after, 6_950);
        assert_eq!(diff.size_delta, 1_150);
        assert_eq!(diff.total_added, 1);
        assert_eq!(diff.added[0].name, "zstd");
        assert_eq!(diff.total_removed, 1);
        assert_eq!(diff.removed[0].name, "legacy");
        assert_eq!(diff.total_changed, 3);
        let by_name: HashMap<&str, &ClosurePackageDiff> =
            diff.changed.iter().map(|c| (c.name.as_str(), c)).collect();
        // Each of its outputs is one path, but they have one version.
        assert_eq!(by_name["openssl"].kind, ClosureChangeKind::Upgraded);
        assert_eq!(by_name["openssl"].to_versions, ["3.4.0"]);
        assert_eq!(by_name["zlib"].kind, ClosureChangeKind::Downgraded);
        assert_eq!(by_name["app"].kind, ClosureChangeKind::Rebuilt);
    }

    #[test]
    fn builds_dix_snapshot_from_closure_graph() {
        let root = path('a', "app-1.0");
        let mid = path('b', "wrapper-1.0");
        let leaf = path('d', "glibc-2.40");
        let unused = path('c', "other-1.0");
        let root_refs = vec![mid.clone()];
        let mid_refs = vec![leaf.clone()];
        let empty: Vec<String> = Vec::new();
        let mut graph: HashMap<&str, (u64, &[String])> = HashMap::new();
        graph.insert(&root, (1000, &root_refs));
        graph.insert(&mid, (500, &mid_refs));
        graph.insert(&leaf, (2000, &empty));
        graph.insert(&unused, (9999, &empty));

        let snap = ClosureSnapshot::from_closure_graph(&root, &graph).unwrap();
        assert_eq!(snap.version, 1);
        assert_eq!(snap.path, root);
        assert_eq!(snap.closure.len(), 3);
        let json = snap.to_json().unwrap();
        assert_eq!(ClosureSnapshot::parse(&json).unwrap(), snap);

        let view = snap.to_view();
        assert_eq!(view.total_size, 3500);
        assert_eq!(view.path_count, 3);
        assert_eq!(view.entries[0].name, "glibc");
        assert_eq!(view.entries[0].nar_size, 2000);
        assert_eq!(view.entries[0].referenced_by, 1);
        assert_eq!(view.entries[0].why_path, vec![root, mid, leaf]);
        assert_eq!(view.entries[1].name, "app");

        let narinfo = format!(
            "StorePath: {}\nReferences: {} {}\n",
            path('a', "app-1.0"),
            path('b', "wrapper-1.0").trim_start_matches("/nix/store/"),
            path('d', "glibc-2.40").trim_start_matches("/nix/store/"),
        );
        assert_eq!(parse_narinfo_references(&narinfo).len(), 2);
    }
}
