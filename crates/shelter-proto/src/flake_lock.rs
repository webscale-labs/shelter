//! The input graph of a `flake.lock`. The file comes from anyone who can push, so reading it takes
//! time near-linear in its size and recurses on none of it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use serde_json::{Map, Value};

use crate::follows::{self, Follows, Found};

/// The lock file versions that Nix reads (`src/libflake/lockfile.cc`). Version 5 may keep
/// `lastModified` and `narHash` in an `info` object beside `locked`; version 7 adds `parent` (the
/// input that a relative path input is relative to) and allows `follows` cycles.
const VERSIONS: std::ops::RangeInclusive<i64> = 5..=7;

/// Most names in a path of inputs. Readers that follow the inputs go no deeper either.
pub const MAX_INPUT_DEPTH: usize = 64;

/// Longest name of an input, in bytes.
pub const MAX_NAME: usize = 256;

/// Most problems of one file that are named.
pub const MAX_PROBLEMS: usize = 16;

#[derive(Clone, Debug, Default)]
pub struct FlakeLock {
    pub version: i64,
    /// The key of the root.
    pub root: String,
    /// Those that the root leads to: the root first, then breadth first. Empty if the root is no
    /// object, which is a problem.
    pub nodes: Vec<LockNode>,
    /// What makes Nix refuse the graph, such as an input that follows a missing one: the first
    /// [`MAX_PROBLEMS`] in the order of the file. A text can be far longer than what it is about, so
    /// the others are only counted.
    pub problems: Vec<String>,
    pub more_problems: usize,
    /// Some `follows` paths were too long to check as Nix does, so `problems` may lack cycles.
    pub unchecked: bool,
}

/// The root, or a locked input.
#[derive(Clone, Debug)]
pub struct LockNode {
    pub key: String,
    /// The node that this one is first an input of, and by what name; `None` for the root.
    pub above: Option<(usize, String)>,
    pub inputs: Vec<LockInput>,
    /// The input as `flake.nix` gave it; `None` for the root.
    pub original: Option<LockRef>,
    /// The input as it was locked; `None` for the root.
    pub locked: Option<LockRef>,
    /// `false` for an input with `flake = false`: only its files are used.
    pub flake: bool,
    /// For a relative path input: the path of the input that it is relative to.
    pub parent: Option<Vec<String>>,
}

/// An input of a node: another node, or a `follows` path of input names from the root.
#[derive(Clone, Debug)]
pub struct LockInput {
    pub name: String,
    pub node: Option<String>,
    /// `[]` is the root.
    pub follows: Option<Vec<String>>,
    /// The place of `node`, or of the end of the `follows` path, in [`FlakeLock::nodes`].
    pub target: Option<usize>,
}

/// The attributes of a flake reference in a lock file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockRef {
    /// `type`: `github`, `git`, `path`, `tarball`, `indirect`, …
    pub kind: Option<String>,
    pub owner: Option<String>,
    pub repo: Option<String>,
    pub url: Option<String>,
    pub rev: Option<String>,
    /// `ref`: a branch or tag.
    pub ref_name: Option<String>,
    pub nar_hash: Option<String>,
    /// Seconds since the Unix epoch.
    pub last_modified: Option<i64>,
    /// Every other attribute, and those above of another type, by name. A value that is no string
    /// is JSON.
    pub attrs: Vec<(String, String)>,
}

/// The version, the key of the root, and the nodes of the lock file `json`. No name, key or input
/// path in it is longer than a flake needs.
pub fn parts(json: &Value) -> Result<(i64, &str, &Map<String, Value>), String> {
    let object = json.as_object().ok_or("is not a JSON object")?;
    let version = match object.get("version") {
        Some(Value::Number(number)) => number
            .as_i64()
            .ok_or_else(|| format!("has an invalid version {number}"))?,
        Some(other) => return Err(format!("has an invalid version {other}")),
        None => return Err("has no version".to_owned()),
    };
    if !VERSIONS.contains(&version) {
        return Err(format!(
            "has version {version}, which is not supported (versions {} to {} are)",
            VERSIONS.start(),
            VERSIONS.end()
        ));
    }
    let root = (object.get("root").and_then(Value::as_str)).ok_or("has no root node")?;
    let nodes = (object.get("nodes").and_then(Value::as_object)).ok_or("has no nodes")?;
    follows::check_sizes(nodes)?;
    if !nodes.contains_key(root) {
        return Err(format!("has no node for its root {root:?}"));
    }
    Ok((version, root, nodes))
}

/// An input that follows another: its node and its index there, its path, and the place of its
/// problem.
struct Follower {
    node: usize,
    input: usize,
    path: usize,
    place: usize,
}

/// The first [`MAX_PROBLEMS`] problems, each with its place in the file, and how many there are.
#[derive(Default)]
struct Problems {
    first: Vec<(usize, String)>,
    count: usize,
}

impl Problems {
    fn add(&mut self, place: usize, text: impl FnOnce() -> String) {
        self.count += 1;
        if self.first.len() < MAX_PROBLEMS {
            self.first.push((place, text()));
        }
    }
}

impl FlakeLock {
    /// Reads the lock file in `text`. `Err` says why Nix can't read it at all, or that more than
    /// `max_follows` inputs follow another.
    pub fn parse(text: &str, max_follows: usize) -> Result<Self, String> {
        let json: Value =
            serde_json::from_str(text).map_err(|err| format!("is not valid JSON: {err}"))?;
        let (version, root, nodes) = parts(&json)?;

        let mut problems = Problems::default();
        // Counts what can have a problem, as that of an input that follows another shows only later.
        let mut place = 0;
        let mut follows = Follows::new(nodes, root);
        let mut followers: Vec<Follower> = Vec::new();
        let mut result: Vec<LockNode> = Vec::new();
        let mut seen = HashSet::from([root]);
        let mut queue = VecDeque::from([(root, None)]);
        while let Some((key, above)) = queue.pop_front() {
            place += 1;
            let Some(node) = nodes.get(key).and_then(Value::as_object) else {
                problems.add(place, || format!("references the missing node {key:?}"));
                continue;
            };
            let mut inputs = Vec::new();
            let named = node.get("inputs").and_then(Value::as_object);
            for (name, value) in named.into_iter().flatten() {
                place += 1;
                let mut input = LockInput {
                    name: name.clone(),
                    node: None,
                    follows: None,
                    target: None,
                };
                match value {
                    Value::String(child) => {
                        input.node = Some(child.clone());
                        if seen.insert(child.as_str()) {
                            queue.push_back((child.as_str(), Some((result.len(), name.clone()))));
                        }
                    }
                    Value::Array(_) => match input_path(value) {
                        Some(path) => {
                            if followers.len() == max_follows {
                                return Err(format!(
                                    "has more than {max_follows} inputs that follow another"
                                ));
                            }
                            followers.push(Follower {
                                node: result.len(),
                                input: inputs.len(),
                                path: follows.path(&path),
                                place,
                            });
                            input.follows = Some(path);
                        }
                        None => problems.add(place, || {
                            format!(
                                "input {name:?} of {key:?} follows a path that is not a list of names"
                            )
                        }),
                    },
                    other => problems.add(place, || {
                        format!(
                            "input {name:?} of {key:?} is neither a node nor a follows path: {other}"
                        )
                    }),
                }
                inputs.push(input);
            }
            let reference = |name: &str| node.get(name).filter(|_| key != root)?.as_object();
            result.push(LockNode {
                key: key.to_owned(),
                above,
                inputs,
                original: reference("original").map(|it| LockRef::read(it, None)),
                locked: reference("locked").map(|it| LockRef::read(it, reference("info"))),
                flake: node.get("flake").and_then(Value::as_bool).unwrap_or(true),
                parent: node.get("parent").and_then(input_path),
            });
        }

        let keys = result.iter().enumerate();
        let places: HashMap<String, usize> =
            keys.map(|(at, node)| (node.key.clone(), at)).collect();
        for input in result.iter_mut().flat_map(|node| &mut node.inputs) {
            input.target = input.node.as_ref().and_then(|key| places.get(key).copied());
        }
        follows.resolve();
        let mut steps = follows::CHECK_STEPS;
        let mut unchecked = false;
        let mut dangling = Problems::default();
        for Follower {
            node,
            input,
            path,
            place,
        } in followers
        {
            let (found, checked) = follows.find(path, &mut steps);
            unchecked |= !checked;
            let node = &mut result[node];
            let input = &mut node.inputs[input];
            let (name, key) = (&input.name, &node.key);
            match found {
                Found::At(Some(target)) => input.target = places.get(target).copied(),
                Found::At(None) => dangling.add(place, || {
                    let path = follows.names(path).join("/");
                    format!("input {name:?} of {key:?} follows {path:?}, which does not exist")
                }),
                Found::Cycle(cycle) => dangling.add(place, || {
                    let cycle = cycle.map(|cycle| format!(": {}", follows.cycle(&cycle)));
                    let cycle = cycle.unwrap_or_default();
                    format!("input {name:?} of {key:?} follows a cycle{cycle}")
                }),
            }
        }
        let count = problems.count + dangling.count;
        let mut first = problems.first;
        first.append(&mut dangling.first);
        first.sort_by_key(|(place, _)| *place);
        first.truncate(MAX_PROBLEMS);
        Ok(Self {
            version,
            root: root.to_owned(),
            nodes: result,
            more_problems: count - first.len(),
            problems: first.into_iter().map(|(_, text)| text).collect(),
            unchecked,
        })
    }

    /// The names of the inputs from the root to `node`, on a shortest way.
    pub fn path(&self, node: usize) -> Vec<&str> {
        let mut names = Vec::new();
        let mut at = node;
        while let Some((above, name)) = &self.nodes[at].above {
            names.push(name.as_str());
            at = *above;
        }
        names.reverse();
        names
    }
}

fn input_path(value: &Value) -> Option<Vec<String>> {
    let names = value.as_array()?.iter();
    names.map(|name| name.as_str().map(str::to_owned)).collect()
}

impl LockRef {
    /// Reads the attributes in `object`, with those of `info` in their place.
    pub fn read(object: &Map<String, Value>, info: Option<&Map<String, Value>>) -> Self {
        let mut merged: BTreeMap<&str, &Value> = BTreeMap::new();
        for object in [Some(object), info].into_iter().flatten() {
            merged.extend(object.iter().map(|(name, value)| (name.as_str(), value)));
        }
        let mut result = Self::default();
        for (name, value) in merged {
            let slot = match name {
                "type" => Some(&mut result.kind),
                "owner" => Some(&mut result.owner),
                "repo" => Some(&mut result.repo),
                "url" => Some(&mut result.url),
                "rev" => Some(&mut result.rev),
                "ref" => Some(&mut result.ref_name),
                "narHash" => Some(&mut result.nar_hash),
                _ => None,
            };
            match (slot, value) {
                (Some(slot), Value::String(text)) => *slot = Some(text.clone()),
                (None, value) if name == "lastModified" && value.is_i64() => {
                    result.last_modified = value.as_i64();
                }
                (_, Value::String(text)) => result.attrs.push((name.to_owned(), text.clone())),
                (_, other) => result.attrs.push((name.to_owned(), other.to_string())),
            }
        }
        result
    }

    /// The value of the attribute `name` among [`Self::attrs`].
    pub fn attr(&self, name: &str) -> Option<&str> {
        let found = self.attrs.iter().find(|(attr, _)| attr == name);
        found.map(|(_, value)| value.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_full_of_problems_names_the_first_ones() {
        // Each text has the key, and shows each of its characters as six.
        let key = "\u{7f}".repeat(512);
        let inputs = |from: usize| -> String {
            let inputs = (from..100_000).map(|at| format!(r#","a{at:05}":1"#));
            inputs.collect()
        };
        let lock = |first: &str| {
            format!(
                r#"{{"version":7,"root":"{key}","nodes":{{"{key}":{{"inputs":{{{first}}}}}}}}}"#
            )
        };
        let read = FlakeLock::parse(&lock(&inputs(0)[1..]), usize::MAX).unwrap();
        assert_eq!((read.problems.len(), read.more_problems), (16, 99_984));
        // Those of inputs that follow another keep their places among the others.
        let mixed = format!(
            r#""a00000":["b"],"a00001":1,"a00002":["a00002"]{}"#,
            inputs(3)
        );
        let read = FlakeLock::parse(&lock(&mixed), usize::MAX).unwrap();
        assert_eq!((read.problems.len(), read.more_problems), (16, 99_984));
        for (problem, what) in read.problems.iter().zip([
            "which does not exist",
            "neither a node",
            "a cycle: a00002 -> a00002",
            "neither a node",
        ]) {
            assert!(problem.contains(what), "{problem}");
        }
    }

    #[test]
    fn a_root_that_is_no_object_is_a_problem() {
        let lock = r#"{"version":7,"root":"r","nodes":{"r":null}}"#;
        let read = FlakeLock::parse(lock, usize::MAX).unwrap();
        assert_eq!((&*read.root, read.nodes.len()), ("r", 0));
        assert_eq!(read.problems, [r#"references the missing node "r""#]);
    }
}
