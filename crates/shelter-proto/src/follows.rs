//! Where the `follows` paths of a `flake.lock` lead, found without recursion: the file comes from
//! anyone who can push, and a chain of `follows` can be as long as the file.

use std::collections::HashMap;

use serde_json::{Map, Value};

/// Most names in a `follows` path: an input is at most that deep
/// ([`crate::pins::MAX_INPUT_DEPTH`]).
pub const MAX_PATH: usize = 64;

/// Longest name of an input, in bytes.
pub const MAX_NAME: usize = 256;

/// Longest key of a node, in bytes: Nix numbers the names of inputs to get it.
const MAX_KEY: usize = 2 * MAX_NAME;

/// Refuses `nodes` with a name, a key, or an input path that is longer than any that a flake needs.
/// Readers of a lock file copy these for each input that they reach, and a file can lead to one of
/// them from everywhere. So each reader has to check this before anything else.
pub fn check_sizes(nodes: &Map<String, Value>) -> Result<(), String> {
    let path = |path: &Value| {
        let names = path.as_array().map_or(&[][..], Vec::as_slice);
        if names.len() > MAX_PATH {
            return Err(format!("has an input path of more than {MAX_PATH} names"));
        }
        let long = |name: &Value| name.as_str().is_some_and(|name| name.len() > MAX_NAME);
        if names.iter().any(long) {
            return Err(format!(
                "has an input path with a name of more than {MAX_NAME} bytes"
            ));
        }
        Ok(())
    };
    for (key, node) in nodes {
        if key.len() > MAX_KEY {
            return Err(format!(
                "has a node whose key has more than {MAX_KEY} bytes"
            ));
        }
        for input in ["inputs", "parent"]
            .iter()
            .filter_map(|name| node.get(name))
        {
            path(input)?;
            for (name, input) in input.as_object().into_iter().flatten() {
                if name.len() > MAX_NAME {
                    return Err(format!(
                        "has an input whose name has more than {MAX_NAME} bytes"
                    ));
                }
                if input.as_str().is_some_and(|key| key.len() > MAX_KEY) {
                    return Err(format!(
                        "has an input that leads to a key of more than {MAX_KEY} bytes"
                    ));
                }
                path(input)?;
            }
        }
    }
    Ok(())
}

/// Steps that checking `follows` paths as Nix walks them ([`Follows::find`]) takes, at most, in
/// one lock file. Real lock files take a few hundred; the paths left over when they run out are
/// resolved without the check, with a problem.
pub const CHECK_STEPS: usize = 1 << 18;

/// The `follows` paths of a lock file, each once, and the nodes they lead to.
///
/// Nix resolves a path with `LockFile::findInput`: it walks the path's input names from the
/// root, resolving every follows path it meets the same way, and fails when one call walks any
/// path twice (a cycle, or two follows paths of one walk that lead through the same path), naming
/// the paths from the first walk of that path on. [`Follows::resolve`] walks each path once and
/// remembers where it leads and which paths it meets, so a chain of follows paths is resolved
/// in linear time. A path that meets no cycle and, anywhere below it, no path that two walks
/// meet cannot be walked twice in one call, so Nix finds where it leads too; only the other
/// paths are walked again as Nix walks them, within [`CHECK_STEPS`].
pub struct Follows<'a> {
    nodes: &'a Map<String, Value>,
    root: &'a str,
    ids: HashMap<Vec<String>, usize>,
    /// The IDs of the paths that a walk met, by where they are in the file.
    met: HashMap<*const Value, usize>,
    paths: Vec<Vec<String>>,
    leads: Vec<Leads<'a>>,
    /// The follows paths each path's walk meets, in order.
    meets: Vec<Vec<usize>>,
    /// Whether the walk of a path or of a path below it meets a path that two walks meet.
    shared: Vec<bool>,
}

/// Where a follows path leads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Leads<'a> {
    Unwalked,
    Walking,
    Node(&'a str),
    /// An input on the way is missing.
    Missing,
    /// The walk meets a path that is being walked.
    Cycle,
}

/// One input of a walk.
enum Step<'a> {
    Node(&'a str),
    Follows(&'a [Value]),
    Missing,
}

/// Where Nix finds a follows path to lead.
pub enum Found<'a> {
    /// The node, or `None` when an input on the way is missing.
    At(Option<&'a str>),
    /// A path walked twice: the paths from its first walk on, when they were checked.
    Cycle(Option<String>),
}

impl<'a> Follows<'a> {
    pub fn new(nodes: &'a Map<String, Value>, root: &'a str) -> Self {
        Self {
            nodes,
            root,
            ids: HashMap::new(),
            met: HashMap::new(),
            paths: Vec::new(),
            leads: Vec::new(),
            meets: Vec::new(),
            shared: Vec::new(),
        }
    }

    /// Adds `path`, which is resolved by the next [`Follows::resolve`], and gives its ID.
    pub fn path(&mut self, path: &[String]) -> usize {
        if let Some(&id) = self.ids.get(path) {
            return id;
        }
        let id = self.paths.len();
        self.ids.insert(path.to_vec(), id);
        self.paths.push(path.to_vec());
        self.leads.push(Leads::Unwalked);
        self.meets.push(Vec::new());
        self.shared.push(false);
        id
    }

    /// The names of the path `id`.
    pub fn names(&self, id: usize) -> &[String] {
        &self.paths[id]
    }

    fn step(&self, at: &str, name: &str) -> Step<'a> {
        let nodes: &'a Map<String, Value> = self.nodes;
        let input = nodes
            .get(at)
            .and_then(Value::as_object)
            .and_then(|node| node.get("inputs"))
            .and_then(|inputs| inputs.get(name));
        match input {
            Some(Value::String(child)) if nodes.contains_key(child.as_str()) => {
                Step::Node(child.as_str())
            }
            Some(Value::Array(names)) if names.iter().all(Value::is_string) => Step::Follows(names),
            _ => Step::Missing,
        }
    }

    /// Walks every path once, which settles `leads`, `meets`, and `shared`.
    pub fn resolve(&mut self) {
        // The paths in the order their walks end: a walk ends after the walks of the paths it
        // meets, but at a cycle, where Nix's walk decides anyway.
        let mut ended = Vec::new();
        let mut start = 0;
        while start < self.paths.len() {
            self.walk(start, &mut ended);
            start += 1;
        }
        let mut met = vec![0_usize; self.paths.len()];
        for meets in &self.meets {
            for &id in meets {
                met[id] += 1;
            }
        }
        for id in ended {
            let shared = self.meets[id]
                .iter()
                .any(|&below| met[below] > 1 || self.shared[below]);
            self.shared[id] = shared;
        }
    }

    /// Walks `start` and the paths it meets that were not walked yet.
    fn walk(&mut self, start: usize, ended: &mut Vec<usize>) {
        if self.leads[start] != Leads::Unwalked {
            return;
        }
        self.leads[start] = Leads::Walking;
        // The paths being walked: each with the number of its names walked and the node reached.
        let mut stack = vec![(start, 0, self.root)];
        // Where the last path whose walk ended leads.
        let mut returned = None;
        while let Some(&(id, walked, at)) = stack.last() {
            let next = match returned.take() {
                Some(Leads::Node(node)) => Ok(node),
                Some(other) => Err(other),
                None => match self.paths[id].get(walked) {
                    None => Err(Leads::Node(at)),
                    Some(name) => match self.step(at, name) {
                        Step::Node(node) => Ok(node),
                        Step::Missing => Err(Leads::Missing),
                        Step::Follows(names) => {
                            let met = match self.met.get(&names.as_ptr()) {
                                Some(&met) if !names.is_empty() => met,
                                _ => {
                                    let path = names.iter().filter_map(Value::as_str);
                                    let path: Vec<String> = path.map(str::to_owned).collect();
                                    let met = self.path(&path);
                                    self.met.insert(names.as_ptr(), met);
                                    met
                                }
                            };
                            self.meets[id].push(met);
                            match self.leads[met] {
                                Leads::Node(node) => Ok(node),
                                Leads::Missing => Err(Leads::Missing),
                                Leads::Walking | Leads::Cycle => Err(Leads::Cycle),
                                Leads::Unwalked => {
                                    self.leads[met] = Leads::Walking;
                                    stack.push((met, 0, self.root));
                                    continue;
                                }
                            }
                        }
                    },
                },
            };
            match next {
                Ok(node) => {
                    let top = stack.last_mut().expect("a path is being walked");
                    top.1 += 1;
                    top.2 = node;
                }
                Err(leads) => {
                    stack.pop();
                    self.leads[id] = leads;
                    ended.push(id);
                    returned = Some(leads);
                }
            }
        }
    }

    /// Where Nix finds the path `id` to lead, and whether that was checked within `steps`.
    pub fn find(&self, id: usize, steps: &mut usize) -> (Found<'a>, bool) {
        let leads = match self.leads[id] {
            Leads::Node(node) => Some(node),
            _ => None,
        };
        if self.leads[id] != Leads::Cycle && !self.shared[id] {
            return (Found::At(leads), true);
        }
        match self.walk_as_nix(id, steps) {
            Some(found) => (found, true),
            None if self.leads[id] == Leads::Cycle => (Found::Cycle(None), false),
            None => (Found::At(leads), false),
        }
    }

    /// `LockFile::findInput`, with one list of the paths walked for the whole call; `None` once
    /// it has taken `steps`. It walks no further than [`Follows::walk`] did, so the paths it
    /// meets are in `meets`.
    fn walk_as_nix(&self, start: usize, steps: &mut usize) -> Option<Found<'a>> {
        let mut walked = vec![start];
        let mut first_walk = HashMap::from([(start, 0)]);
        // The paths being walked: each with the numbers of its names walked and of the follows
        // paths met, and the node reached.
        let mut stack = vec![(start, 0, 0, self.root)];
        let mut returned = None;
        while let Some(&(id, names, met, at)) = stack.last() {
            *steps = steps.checked_sub(1)?;
            let node = match returned.take() {
                Some(node) => node,
                None => match self.paths[id].get(names) {
                    None => {
                        stack.pop();
                        returned = Some(at);
                        continue;
                    }
                    Some(name) => match self.step(at, name) {
                        Step::Node(node) => node,
                        Step::Missing => return Some(Found::At(None)),
                        Step::Follows(_) => {
                            let next = self.meets[id][met];
                            if let Some(&first) = first_walk.get(&next) {
                                return Some(Found::Cycle(Some(
                                    self.cycle(&walked[first..], next),
                                )));
                            }
                            first_walk.insert(next, walked.len());
                            walked.push(next);
                            stack.last_mut().expect("a path is being walked").2 += 1;
                            stack.push((next, 0, 0, self.root));
                            continue;
                        }
                    },
                },
            };
            let top = stack.last_mut().expect("a path is being walked");
            top.1 += 1;
            top.3 = node;
        }
        Some(Found::At(returned))
    }

    /// The cycle of `walked` and `again`, as Nix names it: at most 16 paths, each cut to 200
    /// characters.
    fn cycle(&self, walked: &[usize], again: usize) -> String {
        let ids: Vec<usize> = walked.iter().copied().chain([again]).collect();
        let name = |id: usize| {
            let name = self.paths[id].join("/");
            match name.char_indices().nth(200) {
                Some((cut, _)) => format!("{}…", &name[..cut]),
                None => name,
            }
        };
        let names: Vec<String> = if ids.len() > 16 {
            let more = format!("… {} more", ids.len() - 16);
            ids[..8]
                .iter()
                .map(|&id| name(id))
                .chain([more])
                .chain(ids[ids.len() - 8..].iter().map(|&id| name(id)))
                .collect()
        } else {
            ids.into_iter().map(name).collect()
        };
        names.join(" -> ")
    }
}
