//! The structural difference of two Nix derivations, as `nix-diff` shows it.
//!
//! Compares two bounded [`DrvSnapshot`] records (captured from `nix derivation show` JSON) to
//! explain *why* a derivation hash changed: builder or argument changes, environment variable
//! edits, input derivation version/hash changes, and source store path changes.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::server::nix_diff::split_drv_name;
use crate::server::nix_store;

const MAX_DIFF_ROWS: usize = 64;
/// The derivation pairs that a search for a cause looks at.
const MAX_CAUSE_PAIRS: usize = 4096;

/// Environment variables whose values always change when the output hash changes (noisy self-refs).
const SELF_NOISE_ENV_KEYS: &[&str] = &["out", "bin", "dev", "doc", "lib", "man", "outputs"];

/// A derivation as `attach-drvs.py` in Playpen describes it. It cuts long values, and ends those with
/// a hash of the whole, so that two of them differ whenever the derivations do.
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
    /// What changed, and through which derivations it reached this one: from the cause to the
    /// rebuilt derivation. Empty when no cause is known.
    pub causal_chain: Vec<String>,
}

/// The derivations around the outputs of an evaluation, to follow a change to where it began
/// (`attach-drvs.py` in Playpen). Paths are without `/nix/store/`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DrvGraph(Vec<DrvNode>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrvNode {
    #[serde(rename = "p")]
    path: String,
    /// The indices of its input derivations that are in the graph. `None` when the graph ends here.
    #[serde(default, rename = "i", skip_serializing_if = "Option::is_none")]
    inputs: Option<Vec<u32>>,
    /// The store paths that it reads itself: files of the project or of a flake input.
    #[serde(default, rename = "s", skip_serializing_if = "Vec::is_empty")]
    srcs: Vec<String>,
}

impl DrvGraph {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn position(&self, drv: &str) -> Option<usize> {
        let name = nix_store::base_name(drv)?;
        self.0.iter().position(|node| node.path == name)
    }

    fn inputs(&self, node: usize) -> impl Iterator<Item = (usize, &str)> {
        let inputs = self.0[node].inputs.as_deref().unwrap_or_default();
        inputs.iter().filter_map(|&index| {
            let index = index as usize;
            Some((index, self.0.get(index)?.path.as_str()))
        })
    }
}

/// An input of a lock file that differs between two revisions.
#[derive(Clone, Debug)]
pub struct ChangedInput {
    pub name: String,
    /// The store paths of its source tree, without `/nix/store/`.
    old_source: Option<String>,
    new_source: Option<String>,
}

impl ChangedInput {
    pub fn new(name: &str, old_nar_hash: Option<&str>, new_nar_hash: Option<&str>) -> Self {
        Self {
            name: name.to_owned(),
            old_source: old_nar_hash.and_then(source_path),
            new_source: new_nar_hash.and_then(source_path),
        }
    }
}

/// The name in the store of a source tree with this `sha256-…` NAR hash, as the inputs of a flake
/// have it (`makeFixedOutputPath` in Nix's `store-dir-config.cc`).
pub(crate) fn source_path(nar_hash: &str) -> Option<String> {
    let hash = BASE64.decode(nar_hash.strip_prefix("sha256-")?).ok()?;
    let text = format!("source:sha256:{}:/nix/store:source", hex::encode(hash));
    let mut folded = [0; 20];
    for (index, byte) in Sha256::digest(text.as_bytes()).iter().enumerate() {
        folded[index % 20] ^= byte;
    }
    Some(format!("{}-source", nix_store::nix32(&folded)))
}

/// Everything that two revisions differ in. Evaluation is pure, so nothing else can be a cause.
#[derive(Clone, Debug, Default)]
pub struct Changes {
    /// All changed files, unless it is `None`.
    pub files: Option<Vec<String>>,
    pub inputs: Vec<ChangedInput>,
}

impl Changes {
    /// The one thing that the revisions differ in, if it is one.
    fn only(&self) -> Option<String> {
        let [file] = self.files.as_deref()? else {
            return None;
        };
        if !matches!(file.as_str(), "flake.lock" | ".tack/pins.lock.json") {
            return Some(format!("{file} changed"));
        }
        match self.inputs.as_slice() {
            [input] => Some(format!("{} input updated", input.name)),
            _ => Some(format!("{file} changed")),
        }
    }

    /// What replaced the source `old` of a derivation with `new`, if that is certain.
    fn of_source(&self, old: &str, new: &str) -> Option<String> {
        for input in &self.inputs {
            if input.old_source.as_deref() == Some(old) && input.new_source.as_deref() == Some(new)
            {
                return Some(format!("{} input updated", input.name));
            }
        }
        // A file that an expression names has its name in the store too.
        let name = store_name(new);
        let mut named = self
            .files
            .iter()
            .flatten()
            .filter(|file| file.rsplit('/').next() == Some(name));
        if let (Some(file), None) = (named.next(), named.next()) {
            return Some(format!("{file} changed"));
        }
        if name != "source" {
            return None;
        }
        // A tree that is none of the inputs is the project's own.
        Some(
            self.only()
                .unwrap_or_else(|| "project source changed".to_owned()),
        )
    }
}

/// The name of the store path `path`, without its hash.
fn store_name(path: &str) -> &str {
    let base = path.strip_prefix("/nix/store/").unwrap_or(path);
    base.get(33..).unwrap_or(base)
}

/// The entries that only `old` or only `new` has, paired by `name` where each has one of it.
fn pair_changed<'a, T: Copy + Ord>(
    old: impl IntoIterator<Item = (T, &'a str)>,
    new: impl IntoIterator<Item = (T, &'a str)>,
    name: impl Fn(&'a str) -> &'a str,
) -> Vec<(Option<(T, &'a str)>, Option<(T, &'a str)>)> {
    let (old, new): (Vec<_>, Vec<_>) = (old.into_iter().collect(), new.into_iter().collect());
    let known = |list: &[(T, &'a str)]| list.iter().map(|entry| entry.1).collect::<HashSet<_>>();
    let (in_old, in_new) = (known(&old), known(&new));
    let mut names: BTreeMap<&str, (Vec<_>, Vec<_>)> = BTreeMap::new();
    for entry in old.into_iter().filter(|entry| !in_new.contains(entry.1)) {
        names.entry(name(entry.1)).or_default().0.push(entry);
    }
    for entry in new.into_iter().filter(|entry| !in_old.contains(entry.1)) {
        names.entry(name(entry.1)).or_default().1.push(entry);
    }
    let mut pairs = Vec::new();
    for (removed, added) in names.into_values() {
        if let ([old], [new]) = (removed.as_slice(), added.as_slice()) {
            pairs.push((Some(*old), Some(*new)));
        } else {
            pairs.extend(removed.into_iter().map(|entry| (Some(entry), None)));
            pairs.extend(added.into_iter().map(|entry| (None, Some(entry))));
        }
    }
    pairs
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

        let mut input_drv_changes = Vec::new();
        for (old, new) in pair_changed(
            before.input_drvs.keys().map(|drv| ((), drv.as_str())),
            after.input_drvs.keys().map(|drv| ((), drv.as_str())),
            |drv| split_drv_name(drv_short_name(drv)).0,
        ) {
            let version = |entry: Option<((), &str)>| {
                let (_, version) = split_drv_name(drv_short_name(entry?.1));
                (!version.is_empty()).then(|| version.to_owned())
            };
            let Some((_, drv)) = new.or(old) else {
                continue;
            };
            if input_drv_changes.len() < MAX_DIFF_ROWS {
                input_drv_changes.push(DrvInputChange {
                    name: split_drv_name(drv_short_name(drv)).0.to_owned(),
                    kind: match (old, new) {
                        (None, _) => DrvChangeKind::Added,
                        (_, None) => DrvChangeKind::Removed,
                        _ => DrvChangeKind::Changed,
                    },
                    old_version: version(old),
                    new_version: version(new),
                    old_drv: old.map(|(_, drv)| drv.to_owned()),
                    new_drv: new.map(|(_, drv)| drv.to_owned()),
                });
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

        let mut diff = Self {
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
            causal_chain: Vec::new(),
        };
        if let Some(fact) = diff.own_change() {
            diff.causal_chain = vec![fact, diff.target()];
        }
        diff
    }

    /// Sets [`Self::causal_chain`] to the shortest way from one of `changes` to this derivation. A
    /// change counts only if it is certain to be a cause: a source that differs in the derivation or
    /// in one that it is built from is the file or the input that changed, or the revisions differ
    /// in nothing else.
    pub fn explain(&mut self, before: &DrvGraph, after: &DrvGraph, changes: &Changes) {
        if let Some(chain) = self.shortest_chain(before, after, changes) {
            self.causal_chain = chain;
        } else if let Some(only) = changes.only() {
            self.causal_chain = vec![only];
            self.causal_chain.extend(self.own_change());
            self.causal_chain.push(self.target());
        }
    }

    fn target(&self) -> String {
        format!("{}.drv", drv_short_name(&self.new_drv))
    }

    /// The change of this derivation itself that says most, if one does.
    fn own_change(&self) -> Option<String> {
        let updated: Vec<String> = self
            .input_drv_changes
            .iter()
            .filter_map(|input| match (&input.old_version, &input.new_version) {
                (Some(old), Some(new)) if old != new => {
                    Some(format!("{} {old} → {new}", input.name))
                }
                (None, Some(new)) if input.kind == DrvChangeKind::Added => {
                    Some(format!("+{} {new}", input.name))
                }
                (Some(old), None) if input.kind == DrvChangeKind::Removed => {
                    Some(format!("-{} {old}", input.name))
                }
                _ => None,
            })
            .collect();
        match updated.as_slice() {
            [] => {}
            [one] => return Some(one.clone()),
            [first, others @ ..] => {
                return Some(format!("{first} and {} more", others.len()));
            }
        }
        // A value that only names another store path follows from the change of that path.
        let env = self.env_changes.iter().find(|change| {
            let plain = |value: &Option<String>| value.as_deref().map(without_store_hashes);
            plain(&change.old_value) != plain(&change.new_value)
        });
        env.map(|change| format!("env.{} changed", change.key))
    }

    fn shortest_chain(
        &self,
        before: &DrvGraph,
        after: &DrvGraph,
        changes: &Changes,
    ) -> Option<Vec<String>> {
        let start = (
            before.position(&self.old_drv)?,
            after.position(&self.new_drv)?,
        );
        // Each pair of versions of a derivation that was seen, with the index of the one it is an
        // input of.
        let mut seen = vec![(start, None)];
        let mut known = HashSet::from([start]);
        let mut queue = VecDeque::from([0]);
        while let Some(at) = queue.pop_front() {
            let (old, new) = seen[at].0;
            let cause = pair_changed(
                before.0[old].srcs.iter().map(|src| ((), src.as_str())),
                after.0[new].srcs.iter().map(|src| ((), src.as_str())),
                store_name,
            )
            .into_iter()
            .find_map(|pair| changes.of_source(pair.0?.1, pair.1?.1));
            if let Some(cause) = cause {
                let mut chain = vec![cause];
                let mut next = Some(at);
                while let Some(index) = next {
                    let ((_, new), parent) = seen[index];
                    chain.push(format!("{}.drv", drv_short_name(&after.0[new].path)));
                    next = parent;
                }
                // The middle of a long way says the least.
                if chain.len() > 5 {
                    chain.splice(2..chain.len() - 2, ["…".to_owned()]);
                }
                return Some(chain);
            }
            for pair in pair_changed(before.inputs(old), after.inputs(new), |path| {
                split_drv_name(drv_short_name(path)).0
            }) {
                if let (Some((old, _)), Some((new, _))) = pair
                    && seen.len() < MAX_CAUSE_PAIRS
                    && known.insert((old, new))
                {
                    seen.push(((old, new), Some(at)));
                    queue.push_back(seen.len() - 1);
                }
            }
        }
        None
    }
}

/// `text` without the hashes of its store paths.
fn without_store_hashes(text: &str) -> String {
    let mut parts = text.split("/nix/store/");
    let mut plain = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        plain.push_str("/nix/store/");
        plain.push_str(part.get(32..).unwrap_or_default());
    }
    plain
}

fn drv_short_name(drv_path: &str) -> &str {
    let base = drv_path.strip_prefix("/nix/store/").unwrap_or(drv_path);
    let name = base.get(33..).unwrap_or(base);
    name.strip_suffix(".drv").unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_derivation_env_builder_inputs_and_srcs() {
        let snapshot = |hash: &str, args: &[&str], env: &[(&str, &str)], drvs: &[&str]| {
            let store = |name: &str| format!("/nix/store/{}-{name}", hash.repeat(32));
            DrvSnapshot {
                drv_path: store("app-1.0.drv"),
                name: "app-1.0".into(),
                system: "x86_64-linux".into(),
                builder: format!("/nix/store/{}-bash/bin/bash", "0".repeat(32)),
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
                env: (env.iter())
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                    .chain([("out".to_owned(), store("app-1.0"))])
                    .collect(),
                input_drvs: drvs.iter().map(|drv| (store(drv), vec![])).collect(),
                input_srcs: vec![store("source")],
            }
        };
        let before = snapshot(
            "0",
            &["-e", "builder.sh"],
            &[("NIX_CFLAGS_COMPILE", "-O2"), ("OLD_FLAG", "1")],
            &["rustc-1.94.0.drv"],
        );
        let after = snapshot(
            "1",
            &["-e", "builder.sh", "--strict"],
            &[("NIX_CFLAGS_COMPILE", "-O3"), ("NEW_FLAG", "yes")],
            &["rustc-1.95.0.drv", "pkg-config-0.29.drv"],
        );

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
        assert_eq!(
            diff.causal_chain,
            ["+pkg-config 0.29 and 1 more", "app-1.0.drv"]
        );
    }

    fn path(hash: u32, name: &str) -> String {
        format!("{hash:032}-{name}")
    }

    /// The chain of `app`, which is built from `deps`, when the sources of `deps` go from `old` to
    /// `new`.
    fn explained(old: &[String], new: &[String], changes: &Changes) -> Vec<String> {
        let graph = |hash: u32, srcs: &[String]| {
            let node = |name: &str, inputs: &[u32], srcs: &[String]| serde_json::json!({ "p": path(hash, name), "i": inputs, "s": srcs });
            // `bash` is the same on both sides; `flags` differs, for no reason that is known.
            let nodes = serde_json::json!([
                node("app-1.0.drv", &[1, 2, 3], &[]),
                node("app-deps-1.0.drv", &[3], srcs),
                { "p": path(hash, "flags.drv") },
                { "p": path(0, "bash-5.3.drv") },
            ]);
            serde_json::from_value::<DrvGraph>(nodes).unwrap()
        };
        let snapshot = |hash: u32| DrvSnapshot {
            drv_path: format!("/nix/store/{}", path(hash, "app-1.0.drv")),
            ..DrvSnapshot::default()
        };
        let mut diff = DrvDiff::between(&snapshot(1), &snapshot(2));
        assert_eq!(diff.causal_chain, Vec::<String>::new());
        diff.explain(&graph(1, old), &graph(2, new), changes);
        diff.causal_chain
    }

    #[test]
    fn a_rebuild_names_the_change_that_reached_it_and_no_other() {
        let files = |names: &[&str]| Some(names.iter().map(|name| (*name).to_owned()).collect());
        let changes = |names: &[&str]| Changes {
            files: files(names),
            inputs: Vec::new(),
        };
        let (old, new) = ([path(3, "Cargo.lock")], [path(4, "Cargo.lock")]);
        let chain = explained(
            &old,
            &new,
            &changes(&["README.md", "server/Cargo.lock", "a.nix"]),
        );
        assert_eq!(
            chain,
            [
                "server/Cargo.lock changed",
                "app-deps-1.0.drv",
                "app-1.0.drv"
            ]
        );
        // Either could be it.
        let chain = explained(&old, &new, &changes(&["a/Cargo.lock", "b/Cargo.lock"]));
        assert!(chain.is_empty(), "{chain:?}");
        // Nothing here leads to the README.
        let chain = explained(&old, &old, &changes(&["README.md", "a.nix"]));
        assert!(chain.is_empty(), "{chain:?}");
        // But the only change is the cause, wherever it went in.
        let chain = explained(&old, &old, &changes(&["a.nix"]));
        assert_eq!(chain, ["a.nix changed", "app-1.0.drv"]);

        // `nix-store --add` of a directory with this hash.
        let hash = "sha256-MyEwKR7frLkJXyCTAYmhACAemt2h4EszAo04ltEu78o=";
        let source = "s1gbqa4hazf27kcgbjz2rc5mbjjl2n9j-source".to_owned();
        let changes = Changes {
            files: files(&["flake.lock", "README.md"]),
            inputs: vec![
                ChangedInput::new("nixpkgs", None, None),
                ChangedInput::new("lib", Some(hash), Some(&hash.replace("My", "Ny"))),
            ],
        };
        let updated = [source_path(&hash.replace("My", "Ny")).unwrap()];
        let chain = explained(std::slice::from_ref(&source), &updated, &changes);
        assert_eq!(
            chain,
            ["lib input updated", "app-deps-1.0.drv", "app-1.0.drv"]
        );
        let chain = explained(&[source], &[path(5, "source")], &changes);
        assert_eq!(chain[0], "project source changed");
    }
}
