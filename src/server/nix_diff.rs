//! Closure snapshots (in `dix` v1 JSON format) and their differences.
//!
//! A snapshot captures the runtime closure of one built Nix store path as `{ version: 1, path,
//! closure: [{ path, narSize }], selected }`. Comparing two snapshots reports total closure size
//! and path-count deltas along with added, removed, upgraded, downgraded, and rebuilt packages.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::server::nix_store;
use crate::server::num::saturating_i64;

/// Format version of `dix snapshot` JSON documents.
const SNAPSHOT_FORMAT_VERSION: u32 = 1;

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
    /// Size of the paths, this one included, that leave the closure if nothing refers to this one,
    /// or `None` if the references aren't all known.
    pub freed_size: Option<i64>,
    /// How many paths these are.
    pub freed_paths: Option<i64>,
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
    let line = (narinfo.lines()).find_map(|line| line.strip_prefix("References:"));
    let paths = line.unwrap_or_default().split_whitespace();
    paths
        .map(|entry| format!("/nix/store/{entry}"))
        .filter(|path| nix_store::is_store_path(path))
        .collect()
}

impl ClosureSnapshot {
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

    /// The size and number of the paths that only `closure[i]` keeps in the closure, itself
    /// included: those that every reference chain from the root leads through it to, which it
    /// dominates.
    ///
    /// `None` if the references can't be those of a whole closure, as any number could be wrong then:
    /// a path twice, a reference that leads out, a path that the root doesn't reach, or a cycle.
    /// The project's code may have written them.
    fn freed(&self) -> Option<Vec<(u64, usize)>> {
        let count = self.closure.len();
        let index: HashMap<&str, usize> = (self.closure.iter().enumerate())
            .map(|(at, entry)| (entry.path.as_str(), at))
            .collect();
        if index.len() != count {
            return None;
        }
        let root = *index.get(self.path.as_str())?;
        let mut references = Vec::with_capacity(count);
        let mut waiting_for = vec![0_usize; count];
        for (at, entry) in self.closure.iter().enumerate() {
            let mut targets = Vec::with_capacity(entry.references.len());
            for reference in &entry.references {
                let target = *index.get(reference.as_str())?;
                if target != at {
                    waiting_for[target] += 1;
                    targets.push(target);
                }
            }
            references.push(targets);
        }
        if waiting_for[root] != 0 {
            return None;
        }

        // A bit set for each path of those that dominate it: itself and what dominates all that
        // refer to it. In an order where these come first, one pass is enough.
        let words = count.div_ceil(64);
        let mut dominators = vec![u64::MAX; count * words];
        dominators[root * words..][..words].fill(0);
        let mut own = vec![0; words];
        let mut freed = vec![(0_u64, 0_usize); count];
        let mut ready = vec![root];
        let mut done = 0;
        while let Some(at) = ready.pop() {
            done += 1;
            own.copy_from_slice(&dominators[at * words..][..words]);
            own[at / 64] |= 1 << (at % 64);
            for (word, &bits) in own.iter().enumerate() {
                let mut bits = bits;
                while bits != 0 {
                    let (size, paths) = &mut freed[word * 64 + bits.trailing_zeros() as usize];
                    *size = size.saturating_add(self.closure[at].nar_size);
                    *paths += 1;
                    bits &= bits - 1;
                }
            }
            for &target in &references[at] {
                for (kept, bits) in dominators[target * words..][..words].iter_mut().zip(&own) {
                    *kept &= bits;
                }
                waiting_for[target] -= 1;
                if waiting_for[target] == 0 {
                    ready.push(target);
                }
            }
        }
        (done == count).then_some(freed)
    }

    pub fn total_size(&self) -> i64 {
        let sizes = self.closure.iter().map(|entry| entry.nar_size);
        saturating_i64(sizes.fold(0, u64::saturating_add))
    }

    /// Converts this validated snapshot into a largest-first [`ClosureSnapshotView`] for the UI.
    /// `complete` is whether the references of all its paths are known.
    pub fn to_view(&self, complete: bool) -> ClosureSnapshotView {
        let has_refs = self.closure.iter().any(|e| !e.references.is_empty());
        let (chains, incoming) = if has_refs {
            self.shortest_why_paths()
        } else {
            (HashMap::new(), HashMap::new())
        };
        let freed = if complete { self.freed() } else { None };
        let mut entries: Vec<ClosureNodeView> = self
            .closure
            .iter()
            .enumerate()
            .map(|(at, entry)| {
                let (name, version) = split_drv_name(&entry.path);
                let why_path = chains.get(entry.path.as_str()).cloned().unwrap_or_default();
                let referenced_by = incoming
                    .get(entry.path.as_str())
                    .map_or(0, |count| *count as i64);
                let freed = freed.as_ref().map(|freed| freed[at]);
                ClosureNodeView {
                    path: entry.path.clone(),
                    name: name.to_owned(),
                    version: (!version.is_empty()).then(|| version.to_owned()),
                    nar_size: saturating_i64(entry.nar_size),
                    why_path,
                    referenced_by,
                    freed_size: freed.map(|(size, _)| saturating_i64(size)),
                    freed_paths: freed.map(|(_, paths)| paths as i64),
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
            total_size: self.total_size(),
            path_count: self.closure.len() as i64,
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
        let old_packages = group_packages(&before.closure);
        let new_packages = group_packages(&after.closure);
        let names: BTreeSet<&String> = old_packages.keys().chain(new_packages.keys()).collect();
        let none = PackageBucket::default();
        let (mut added, mut removed, mut changed) = (Vec::new(), Vec::new(), Vec::new());
        for name in names {
            let (old, new) = (old_packages.get(name), new_packages.get(name));
            let (list, kind) = match (old, new) {
                (Some(old), Some(new)) if old.paths == new.paths => continue,
                (Some(old), Some(new)) => {
                    let kind = classify_change(&old.versions, &new.versions);
                    (&mut changed, kind)
                }
                (Some(_), None) => (&mut removed, ClosureChangeKind::Removed),
                (None, _) => (&mut added, ClosureChangeKind::Added),
            };
            let (old, new) = (old.unwrap_or(&none), new.unwrap_or(&none));
            list.push(ClosurePackageDiff {
                name: name.clone(),
                kind,
                from_versions: old.versions.clone(),
                to_versions: new.versions.clone(),
                size_delta: saturating_i64(new.total_size) - saturating_i64(old.total_size),
            });
        }
        let totals = [&added, &removed, &changed].map(|list| list.len() as u32);
        for list in [&mut added, &mut removed, &mut changed] {
            list.sort_by_cached_key(|item| {
                (
                    item.kind == ClosureChangeKind::Rebuilt,
                    std::cmp::Reverse(item.size_delta.unsigned_abs()),
                    item.name.clone(),
                )
            });
            list.truncate(MAX_DIFF_ITEMS);
        }

        let (size_before, size_after) = (before.total_size(), after.total_size());
        let (count_before, count_after) = (before.closure.len() as i64, after.closure.len() as i64);
        let [total_added, total_removed, total_changed] = totals;
        Self {
            size_before,
            size_after,
            size_delta: size_after - size_before,
            path_count_before: count_before,
            path_count_after: count_after,
            path_count_delta: count_after - count_before,
            added,
            removed,
            changed,
            total_added,
            total_removed,
            total_changed,
        }
    }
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
    let mut left = VersionParts { rest: a };
    let mut right = VersionParts { rest: b };
    loop {
        let (l, r) = (left.next(), right.next());
        if l.is_none() && r.is_none() {
            return Ordering::Equal;
        }
        let ord = compare_component(l.unwrap_or(""), r.unwrap_or(""));
        if ord != Ordering::Equal {
            return ord;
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

        let view = snap.to_view(true);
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

    fn numbered(at: usize) -> String {
        format!("/nix/store/{at:032}-p{at}")
    }

    /// A closure of the paths `0..references.len()` with the root 0. Path `i` has the size `1 << i`,
    /// so a sum tells which paths are in it.
    fn graph(references: &[&[usize]]) -> ClosureSnapshot {
        let closure = references.iter().enumerate().map(|(at, targets)| {
            let targets = targets.iter().map(|&target| numbered(target));
            ClosureEntry {
                path: numbered(at),
                nar_size: 1 << at,
                references: targets.collect(),
            }
        });
        ClosureSnapshot {
            version: 1,
            path: numbered(0),
            closure: closure.collect(),
            selected: Vec::new(),
        }
    }

    #[test]
    fn a_path_frees_what_only_it_keeps() {
        let chain = graph(&[&[1], &[2], &[]]);
        assert_eq!(chain.freed().unwrap(), [(0b111, 3), (0b110, 2), (0b100, 1)]);
        let diamond = graph(&[&[1, 2], &[3], &[3], &[]]);
        assert_eq!(
            diamond.freed().unwrap(),
            [(0b1111, 4), (0b10, 1), (0b100, 1), (0b1000, 1)]
        );
        // 3 and 4 are shared, but only below 1. 5 is also kept by the root.
        let shared = graph(&[&[1, 5], &[2, 3], &[4], &[4, 5], &[], &[]]);
        assert_eq!(
            shared.freed().unwrap(),
            [
                (0b11_1111, 6),
                (0b1_1110, 4),
                (0b100, 1),
                (0b1000, 1),
                (0b1_0000, 1),
                (0b10_0000, 1)
            ]
        );
        let alone = graph(&[&[]]);
        assert_eq!(alone.freed().unwrap(), [(1, 1)]);
        // Itself and the same reference twice change nothing.
        let repeated = graph(&[&[0, 1, 1], &[1, 2, 2], &[2]]);
        assert_eq!(repeated.freed(), chain.freed());

        let mut huge = chain;
        huge.closure[1].nar_size = u64::MAX;
        let view = huge.to_view(true);
        let root = view.entries.iter().find(|entry| entry.path == view.root);
        assert_eq!(root.unwrap().freed_size, Some(i64::MAX));
    }

    #[test]
    fn a_closure_with_wrong_references_has_no_freed_sizes() {
        let cycle = graph(&[&[1], &[2], &[1]]);
        let cycle_with_root = graph(&[&[1], &[0]]);
        let unreachable = graph(&[&[1], &[], &[1]]);
        let unreachable_cycle = graph(&[&[], &[2], &[1]]);
        let without_references = graph(&[&[], &[]]);
        let leads_out = graph(&[&[1, 7], &[]]);
        let mut twice = graph(&[&[1], &[]]);
        twice.closure.push(twice.closure[1].clone());
        let mut without_root = graph(&[&[1], &[]]);
        without_root.path = numbered(7);
        let empty = graph(&[]);
        for closure in [
            cycle,
            cycle_with_root,
            unreachable,
            unreachable_cycle,
            without_references,
            leads_out,
            twice,
            without_root,
            empty,
        ] {
            assert_eq!(closure.freed(), None, "{closure:?}");
        }
        let view = graph(&[&[1], &[]]).to_view(false);
        assert!(view.entries.iter().all(|entry| entry.freed_size.is_none()));
    }

    #[test]
    fn freed_sizes_are_what_removing_the_path_makes_unreachable() {
        /// The size and number of the paths that the root reaches without `removed`.
        fn reached(references: &[Vec<usize>], removed: Option<usize>) -> (u64, usize) {
            let mut seen = vec![false; references.len()];
            let mut pending = vec![0];
            let mut sum = (0, 0);
            while let Some(at) = pending.pop() {
                if removed == Some(at) || std::mem::replace(&mut seen[at], true) {
                    continue;
                }
                sum = (sum.0 + (1 << at), sum.1 + 1);
                pending.extend(&references[at]);
            }
            sum
        }

        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as usize % limit
        };
        for _ in 0..2_000 {
            let count = 1 + below(24);
            // In a random order, as a real closure is sorted by its hashes.
            let mut order: Vec<usize> = (0..count).collect();
            for at in (2..count).rev() {
                order.swap(at, 1 + below(at));
            }
            let mut references = vec![Vec::new(); count];
            for at in 1..count {
                for _ in 0..=below(3) {
                    references[order[below(at)]].push(order[at]);
                }
            }
            let slices: Vec<&[usize]> = references.iter().map(Vec::as_slice).collect();
            let all = reached(&references, None);
            let expected: Vec<(u64, usize)> = (0..count)
                .map(|at| {
                    let left = reached(&references, Some(at));
                    (all.0 - left.0, all.1 - left.1)
                })
                .collect();
            assert_eq!(graph(&slices).freed(), Some(expected), "{references:?}");
        }
    }

    /// Every path refers to all later ones, which is more than any real closure has.
    #[test]
    fn a_dense_closure_is_fast() {
        let paths: Vec<String> = (0..MAX_CLOSURE_ENTRIES).map(numbered).collect();
        let closure = (0..paths.len()).map(|at| ClosureEntry {
            path: paths[at].clone(),
            nar_size: 1,
            references: paths[at + 1..].to_vec(),
        });
        let snapshot = ClosureSnapshot {
            version: 1,
            path: paths[0].clone(),
            closure: closure.collect(),
            selected: Vec::new(),
        };
        let before = shelter_testing::thread_time();
        let freed = snapshot.freed().unwrap();
        let took = shelter_testing::thread_time() - before;
        // The root refers to every path itself, so no other one keeps any.
        assert_eq!(freed[0], (2_048, 2_048));
        assert!(freed[1..].iter().all(|freed| *freed == (1, 1)));
        assert!(took.as_secs() < 5, "{took:?}");
    }
}
