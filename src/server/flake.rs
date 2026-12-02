//! A static read of a flake (F1): the input graph of `flake.lock` and the literal parts of
//! `flake.nix`. Nothing is evaluated: an attribute of `flake.nix` whose value is computed
//! (interpolation, `let`, `with`, a function call, a reference) is reported as `dynamic`, with
//! its source text, and never guessed.
//!
//! [`parse_lock`] and [`parse_nix`] are pure; [`crate::server::reads::flake`] reads the files
//! and runs both as a job. Both take time near-linear in their input and recurse on none of it:
//! `follows` paths are resolved with explicit stacks, and `flake.nix` reaches `rnix`, whose
//! parser and tree recurse, only up to where [`scan`] finds it nesting no deeper than
//! [`MAX_NIX_DEPTH`].

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::rc::Rc;

use rnix::ast;
use rnix::ast::AstToken as _;
use rnix::ast::HasEntry as _;
use rowan::ast::AstChildren;
use rowan::ast::AstNode as _;
use serde_json::Map;
use serde_json::Value;

/// The lock file versions Nix reads (`nix/src/libflake/lockfile.cc`). Version 5 may keep
/// `lastModified` and `narHash` in an `info` object beside `locked`; version 7 adds `parent` (the
/// input a relative path input is relative to) and allows `follows` cycles.
const LOCK_VERSIONS: std::ops::RangeInclusive<i64> = 5..=7;

/// `flake.lock`: the nodes reachable from the root, the root first, then breadth first.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlakeLock {
    pub version: i64,
    /// The key of the root node, the flake itself.
    pub root: String,
    pub nodes: Vec<LockNode>,
}

/// A node of the lock file: the root, or a locked input.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockNode {
    pub key: String,
    /// The node's inputs, by name.
    pub inputs: Vec<LockInput>,
    /// The input as `flake.nix` gave it (none for the root).
    pub original: Option<LockRef>,
    /// The input as it was locked (none for the root).
    pub locked: Option<LockRef>,
    /// `false` for an input declared with `flake = false`: its source is used as it is.
    pub flake: bool,
    /// For a relative path input (version 7): the input path it is relative to.
    pub parent: Option<Vec<String>>,
}

/// An input of a lock node: another node, or a `follows` path of input names from the root.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockInput {
    pub name: String,
    /// The node this input is.
    pub node: Option<String>,
    /// The path of input names from the root that this input follows (`[]` is the root).
    pub follows: Option<Vec<String>>,
    /// The node the input resolves to: `node`, or the end of the `follows` path when it exists.
    pub target: Option<String>,
}

/// The attributes of an `original` or `locked` flake reference.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockRef {
    /// The `type` attribute: `github`, `git`, `path`, `tarball`, `indirect`, …
    pub kind: Option<String>,
    pub owner: Option<String>,
    pub repo: Option<String>,
    pub url: Option<String>,
    pub rev: Option<String>,
    /// The `ref` attribute: a branch or tag.
    pub ref_name: Option<String>,
    pub nar_hash: Option<String>,
    /// Seconds since the Unix epoch.
    pub last_modified: Option<i64>,
    /// Every other attribute (`id`, `path`, `dir`, `revCount`, …) by name, with numbers and
    /// booleans in decimal and `true`/`false`, and other JSON values as JSON.
    pub attrs: Vec<LockAttr>,
}

/// An attribute of a flake reference.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockAttr {
    pub name: String,
    pub value: String,
}

/// Parses `flake.lock`. A file Nix would refuse outright (not JSON, an unsupported version, no
/// root) is an error; a dangling node or `follows` path is a problem beside the result.
pub fn parse_lock(text: &str) -> Result<(FlakeLock, Vec<String>), String> {
    let json: Value =
        serde_json::from_str(text).map_err(|err| format!("is not valid JSON: {err}"))?;
    let object = json.as_object().ok_or("is not a JSON object")?;
    let version = match object.get("version") {
        Some(Value::Number(number)) => number
            .as_i64()
            .ok_or_else(|| format!("has an invalid version {number}"))?,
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
        .and_then(Value::as_str)
        .ok_or("has no root node")?;
    let nodes = object
        .get("nodes")
        .and_then(Value::as_object)
        .ok_or("has no nodes")?;
    if !nodes.contains_key(root) {
        return Err(format!("has no node for its root {root:?}"));
    }

    // A follows input's problem is known only once every follows path is resolved, so each
    // problem keeps its place in the order the inputs are read.
    let mut problems: Vec<Option<String>> = Vec::new();
    let mut follows = Follows::new(nodes, root);
    // The follows inputs: their node, their index in it, their path, and their problem's place.
    let mut followers = Vec::new();
    let mut result = Vec::new();
    let mut seen = HashSet::from([root]);
    let mut queue = VecDeque::from([root]);
    while let Some(key) = queue.pop_front() {
        let Some(node) = nodes.get(key).and_then(Value::as_object) else {
            problems.push(Some(format!("references the missing node {key:?}")));
            continue;
        };
        let mut inputs = Vec::new();
        for (name, value) in node_inputs(node) {
            let mut input = LockInput {
                name: name.clone(),
                node: None,
                follows: None,
                target: None,
            };
            match value {
                Value::String(child) => {
                    input.node = Some(child.clone());
                    if nodes.contains_key(child.as_str()) {
                        input.target = Some(child.clone());
                    }
                    if seen.insert(child.as_str()) {
                        queue.push_back(child.as_str());
                    }
                }
                Value::Array(_) => match follows_path(value) {
                    Some(path) => {
                        let id = follows.path(&path);
                        followers.push((result.len(), inputs.len(), id, problems.len()));
                        problems.push(None);
                        input.follows = Some(path);
                    }
                    None => problems.push(Some(format!(
                        "input {name:?} of {key:?} follows a path that is not a list of names"
                    ))),
                },
                other => problems.push(Some(format!(
                    "input {name:?} of {key:?} is neither a node nor a follows path: {other}"
                ))),
            }
            inputs.push(input);
        }
        let is_root = key == root;
        result.push(LockNode {
            key: key.to_owned(),
            inputs,
            original: (!is_root)
                .then(|| lock_ref(node.get("original"), None))
                .flatten(),
            locked: (!is_root)
                .then(|| lock_ref(node.get("locked"), node.get("info")))
                .flatten(),
            flake: node.get("flake").and_then(Value::as_bool).unwrap_or(true),
            parent: node.get("parent").and_then(follows_path),
        });
    }

    follows.resolve();
    let mut steps = FOLLOWS_CHECK_STEPS;
    let mut unchecked = false;
    for (node, at, id, place) in followers {
        let (found, checked) = follows.find(id, &mut steps);
        unchecked |= !checked;
        let node = &mut result[node];
        let input = &mut node.inputs[at];
        let (name, key) = (&input.name, &node.key);
        problems[place] = match found {
            Found::At(Some(target)) => {
                input.target = Some(target.to_owned());
                None
            }
            Found::At(None) => Some(format!(
                "input {name:?} of {key:?} follows {:?}, which does not exist",
                follows.paths[id].join("/")
            )),
            Found::Cycle(Some(cycle)) => Some(format!(
                "input {name:?} of {key:?} follows a cycle: {cycle}"
            )),
            Found::Cycle(None) => Some(format!("input {name:?} of {key:?} follows a cycle")),
        };
    }
    let mut problems: Vec<String> = problems.into_iter().flatten().collect();
    if unchecked {
        problems.push(
            "has follows paths too long to check as Nix does; Nix may find cycles among them \
             that are not shown"
                .to_owned(),
        );
    }
    Ok((
        FlakeLock {
            version,
            root: root.to_owned(),
            nodes: result,
        },
        problems,
    ))
}

fn node_inputs(node: &Map<String, Value>) -> impl Iterator<Item = (&String, &Value)> {
    node.get("inputs")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
}

/// A list of input names.
fn follows_path(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|name| name.as_str().map(str::to_owned))
        .collect()
}

/// Steps that checking `follows` paths as Nix walks them ([`Follows::find`]) takes, at most, in
/// one lock file. Real lock files take a few hundred; the paths left over when they run out are
/// resolved without the check, with a problem.
const FOLLOWS_CHECK_STEPS: usize = 1 << 18;

/// The `follows` paths of a lock file, each once, and the nodes they lead to.
///
/// Nix resolves a path with `LockFile::findInput`: it walks the path's input names from the
/// root, resolving every follows path it meets the same way, and fails when one call walks any
/// path twice (a cycle, or two follows paths of one walk that lead through the same path), naming
/// the paths from the first walk of that path on. [`Follows::resolve`] walks each path once and
/// remembers where it leads and which paths it meets, so a chain of follows paths is resolved
/// in linear time. A path that meets no cycle and, anywhere below it, no path that two walks
/// meet cannot be walked twice in one call, so Nix finds where it leads too; only the other
/// paths are walked again as Nix walks them, within [`FOLLOWS_CHECK_STEPS`].
struct Follows<'a> {
    nodes: &'a Map<String, Value>,
    root: &'a str,
    ids: HashMap<Vec<String>, usize>,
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
enum Found<'a> {
    /// The node, or `None` when an input on the way is missing.
    At(Option<&'a str>),
    /// A path walked twice: the paths from its first walk on, when they were checked.
    Cycle(Option<String>),
}

impl<'a> Follows<'a> {
    fn new(nodes: &'a Map<String, Value>, root: &'a str) -> Self {
        Self {
            nodes,
            root,
            ids: HashMap::new(),
            paths: Vec::new(),
            leads: Vec::new(),
            meets: Vec::new(),
            shared: Vec::new(),
        }
    }

    /// The id of `path`.
    fn path(&mut self, path: &[String]) -> usize {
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

    /// The input `name` of the node `at`.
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
    fn resolve(&mut self) {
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
                            let path: Vec<String> = names
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect();
                            let met = self.path(&path);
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
    fn find(&self, id: usize, steps: &mut usize) -> (Found<'a>, bool) {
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

/// The flake reference `value`, with the attributes of `info` (version 5) merged in.
fn lock_ref(value: Option<&Value>, info: Option<&Value>) -> Option<LockRef> {
    let mut merged: BTreeMap<&str, &Value> = BTreeMap::new();
    for object in [value?, info.unwrap_or(&Value::Null)]
        .into_iter()
        .filter_map(Value::as_object)
    {
        merged.extend(object.iter().map(|(name, value)| (name.as_str(), value)));
    }
    let mut result = LockRef {
        kind: None,
        owner: None,
        repo: None,
        url: None,
        rev: None,
        ref_name: None,
        nar_hash: None,
        last_modified: None,
        attrs: Vec::new(),
    };
    for (name, value) in merged {
        let slot = match name {
            "type" => &mut result.kind,
            "owner" => &mut result.owner,
            "repo" => &mut result.repo,
            "url" => &mut result.url,
            "rev" => &mut result.rev,
            "ref" => &mut result.ref_name,
            "narHash" => &mut result.nar_hash,
            "lastModified" if value.as_i64().is_some() => {
                result.last_modified = value.as_i64();
                continue;
            }
            _ => {
                result.attrs.push(lock_attr(name, value));
                continue;
            }
        };
        match value.as_str() {
            Some(text) => *slot = Some(text.to_owned()),
            None => result.attrs.push(lock_attr(name, value)),
        }
    }
    Some(result)
}

fn lock_attr(name: &str, value: &Value) -> LockAttr {
    LockAttr {
        name: name.to_owned(),
        value: match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        },
    }
}

/// The literal parts of `flake.nix`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlakeNix {
    /// What the file is when it is not an attribute set, like "a `let … in` expression": its
    /// attributes are computed, and none are read.
    pub not_attrset: Option<String>,
    pub description: Option<NixValue>,
    /// The inputs in the order the file first names them.
    pub inputs: Vec<NixInput>,
    /// `nixConfig`'s attributes, with dotted names.
    pub nix_config: Vec<NixAttr>,
    pub outputs: Option<NixOutputs>,
    /// Every other attribute, with dotted names (a computed `inputs` is one).
    pub attrs: Vec<NixAttr>,
}

/// A value of `flake.nix`: exactly one field is set. A literal string, boolean, integer, or list
/// of strings has its value; anything else (computed, or another kind of literal) has its source
/// text in `dynamic`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixValue {
    pub string: Option<String>,
    pub boolean: Option<bool>,
    pub integer: Option<i64>,
    pub strings: Option<Vec<String>>,
    pub dynamic: Option<String>,
}

/// An attribute of `flake.nix`, with a dotted name (`"a.b"`-quoted where a part needs it).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixAttr {
    pub name: String,
    pub value: NixValue,
}

/// An input of `flake.nix`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixInput {
    pub name: String,
    pub url: Option<NixValue>,
    pub follows: Option<NixValue>,
    pub flake: Option<NixValue>,
    /// `inputs.<name>.inputs.<input>.follows`: the input's own inputs it overrides.
    pub inputs: Vec<NixFollows>,
    /// The input's other attributes (`type`, `owner`, `repo`, `ref`, `dir`, …), dotted.
    pub attrs: Vec<NixAttr>,
    /// The input's whole value when it is not an attribute set.
    pub value: Option<NixValue>,
}

/// An input of an input that follows another input.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixFollows {
    pub name: String,
    pub follows: NixValue,
}

/// The `outputs` function's arguments.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixOutputs {
    /// The names of its `{ self, nixpkgs, … }` pattern.
    pub args: Vec<String>,
    /// The pattern ends with `...`.
    pub ellipsis: bool,
    /// The name the whole argument is bound to: `inputs: …` or `{ … }@inputs: …`.
    pub binding: Option<String>,
    /// The source text when `outputs` is not a function literal.
    pub dynamic: Option<String>,
}

/// What an attribute is bound to.
enum Bound {
    Expr(ast::Expr),
    /// `inherit`: a reference, with the source text of its entry.
    Inherit(Rc<str>),
    /// `{ }`, which defines its attribute and nothing below it.
    EmptySet,
}

/// How deep `flake.nix` may nest, as [`scan`] counts it: every bracket, string, attribute path,
/// and binding's value is a level, and so is every operand, operator, keyword, and function
/// head of an expression up to its end. `rnix` recurses at most about one `parse_expr` per level
/// (some 30 calls, 2.5 KiB of stack in a debug build), and its tree is at most a few nodes
/// deeper than that per level, so 128 levels take under 400 KiB of stack, well within the
/// 2 MiB of a blocking thread. Real flakes nest under 40.
pub const MAX_NIX_DEPTH: usize = 128;

/// The most work [`tokenizer_work`] may estimate for `flake.nix`: about 16 million characters
/// looked at, some tens of milliseconds.
const MAX_TOKENIZER_WORK: usize = 1 << 24;

/// Parses `flake.nix`. Syntax errors, attributes defined twice, and computed attribute names
/// are problems beside the result. Past a syntax error or nesting deeper than
/// [`MAX_NIX_DEPTH`], which [`scan`] finds before `rnix` parses the text, only the text before it
/// is read.
pub fn parse_nix(text: &str) -> (FlakeNix, Vec<String>) {
    let mut reader = Reader::new(text.len());
    if tokenizer_work(text) > MAX_TOKENIZER_WORK {
        reader.problems.push(
            "has runs of characters without spaces too long to read, so it is not read".to_owned(),
        );
        return reader.finish();
    }
    let readable = match scan::scan(text) {
        Ok(()) | Err(scan::Stop::End) => text,
        Err(scan::Stop::At { offset, problem }) => {
            reader.problems.push(problem);
            let prefix = &text[..offset];
            // The prefix tokenizes as the text does up to `offset`, so it scans to its end.
            if !matches!(scan::scan(prefix), Ok(()) | Err(scan::Stop::End)) {
                return reader.finish();
            }
            prefix
        }
    };
    let whole = readable.len() == text.len();
    let parse = rnix::Root::parse(readable);
    if whole {
        reader.problems.extend(
            parse
                .errors()
                .iter()
                .take(5)
                .map(|err| format!("has a syntax error: {err}")),
        );
    }
    match parse.tree().expr().map(unparen) {
        Some(ast::Expr::AttrSet(set)) => reader.read(&set),
        // Cut short before its first expression: nothing to say about it.
        None if !whole => {}
        other => reader.nix.not_attrset = Some(expression_kind(other.as_ref()).to_owned()),
    }
    reader.finish()
}

/// An upper bound of the characters `rnix`'s tokenizer looks at in `text`. At every token it
/// starts, the tokenizer looks ahead to the end of the run of path characters (`[A-Za-z0-9._+-/]`,
/// and `<`) the token starts in, so a long run of short tokens (`a.a.a…`, `1+1+1…`) takes time
/// quadratic in its length. A run of `len` characters, `marks` of them `.+-/<`, starts at most
/// `2 × marks + 2` tokens.
fn tokenizer_work(text: &str) -> usize {
    let mut work = 0_usize;
    let (mut len, mut marks) = (0_usize, 0_usize);
    for byte in text.bytes().chain([b' ']) {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' => len += 1,
            b'.' | b'+' | b'-' | b'/' | b'<' => {
                len += 1;
                marks += 1;
            }
            _ => {
                work = work.saturating_add(len.saturating_mul(2 * marks + 2));
                (len, marks) = (0, 0);
            }
        }
    }
    work
}

/// The attribute paths of `flake.nix`, as a tree whose node 0 is the top level.
struct Names {
    /// Each node's parent and last name.
    nodes: Vec<(usize, String)>,
    /// About how many bytes each node's dotted name takes.
    sizes: Vec<usize>,
    /// Whether a binding gave the node a value (an attribute set's attributes are below it).
    defined: Vec<bool>,
    has_children: Vec<bool>,
    children: HashMap<(usize, String), usize>,
}

impl Names {
    fn new() -> Self {
        Self {
            nodes: vec![(0, String::new())],
            sizes: vec![0],
            defined: vec![false],
            has_children: vec![false],
            children: HashMap::new(),
        }
    }

    fn child(&mut self, parent: usize, name: String) -> usize {
        let key = (parent, name);
        if let Some(&node) = self.children.get(&key) {
            return node;
        }
        let node = self.nodes.len();
        self.sizes.push(self.sizes[parent] + key.1.len() + 3);
        self.nodes.push((parent, key.1.clone()));
        self.defined.push(false);
        self.has_children.push(false);
        self.has_children[parent] = true;
        self.children.insert(key, node);
        node
    }

    /// The node `names` lead to from `node`, or the node on the way that a binding defined.
    fn walk(&mut self, mut node: usize, names: Vec<String>) -> Result<usize, usize> {
        for name in names {
            if self.defined[node] {
                return Err(node);
            }
            node = self.child(node, name);
        }
        Ok(node)
    }

    /// The names from the top level to `node`.
    fn path(&self, mut node: usize) -> Vec<&str> {
        let mut path = Vec::new();
        while node != 0 {
            let (parent, name) = &self.nodes[node];
            path.push(name.as_str());
            node = *parent;
        }
        path.reverse();
        path
    }
}

/// Reads the bindings of `flake.nix`'s top-level attribute set into a [`FlakeNix`].
struct Reader {
    nix: FlakeNix,
    problems: Vec<String>,
    names: Names,
    /// Each input's index in `nix.inputs`.
    inputs: HashMap<String, usize>,
    /// Bytes of attribute names and values left to list: four times the file and 64 KiB. A
    /// long attribute path above many bindings, or an `inherit` of many names, would otherwise
    /// list far more than the file holds.
    budget: usize,
    /// The budget ran out, and the rest is left out.
    full: bool,
}

impl Reader {
    fn new(len: usize) -> Self {
        Self {
            nix: FlakeNix {
                not_attrset: None,
                description: None,
                inputs: Vec::new(),
                nix_config: Vec::new(),
                outputs: None,
                attrs: Vec::new(),
            },
            problems: Vec::new(),
            names: Names::new(),
            inputs: HashMap::new(),
            budget: len.saturating_mul(4).saturating_add(64 << 10),
            full: false,
        }
    }

    fn finish(self) -> (FlakeNix, Vec<String>) {
        (self.nix, self.problems)
    }

    /// Reads the bindings of `set`, descending into attribute set values (except `outputs`,
    /// which is a function), in source order.
    fn read(&mut self, set: &ast::AttrSet) {
        let mut sets: Vec<(AstChildren<ast::Entry>, usize)> = vec![(set.entries(), 0)];
        while let Some((entries, prefix)) = sets.last_mut() {
            let prefix = *prefix;
            let Some(entry) = entries.next() else {
                sets.pop();
                continue;
            };
            match entry {
                ast::Entry::AttrpathValue(binding) => {
                    if let Some(inner) = self.binding(&binding, prefix) {
                        sets.push(inner);
                    }
                }
                ast::Entry::Inherit(inherit) => self.inherit(&inherit, prefix),
            }
            if self.full {
                return;
            }
        }
    }

    /// Reads `binding` under `prefix`; an attribute set value's entries are read next.
    fn binding(
        &mut self,
        binding: &ast::AttrpathValue,
        prefix: usize,
    ) -> Option<(AstChildren<ast::Entry>, usize)> {
        let attrpath = binding.attrpath()?;
        let mut names = Vec::new();
        for attr in attrpath.attrs() {
            let Some(name) = attr_name(&attr) else {
                self.problems.push(format!(
                    "has a computed attribute name {} in {}",
                    attr.syntax().text(),
                    attrpath.syntax().text()
                ));
                return None;
            };
            names.push(name);
        }
        let value = binding.value()?;
        if names.is_empty() {
            return None;
        }
        let node = match self.names.walk(prefix, names) {
            Ok(node) => node,
            Err(defined) => {
                self.twice(defined);
                return None;
            }
        };
        // A `rec` set's values that refer to its other attributes are references, so they read
        // as `dynamic` like any other.
        match unparen(value) {
            ast::Expr::AttrSet(inner)
                if !(self.names.nodes[node].0 == 0 && self.names.nodes[node].1 == "outputs") =>
            {
                if self.names.defined[node] {
                    self.twice(node);
                    return None;
                }
                if inner.entries().next().is_none() {
                    self.bind(node, &Bound::EmptySet);
                    return None;
                }
                Some((inner.entries(), node))
            }
            value => {
                self.leaf(node, &Bound::Expr(value));
                None
            }
        }
    }

    fn inherit(&mut self, inherit: &ast::Inherit, prefix: usize) {
        let source: Rc<str> = inherit.syntax().text().to_string().into();
        for attr in inherit.attrs() {
            match attr_name(&attr) {
                Some(name) => match self.names.walk(prefix, vec![name]) {
                    Ok(node) => self.leaf(node, &Bound::Inherit(source.clone())),
                    Err(defined) => self.twice(defined),
                },
                None => self.problems.push(format!(
                    "has a computed attribute name {} in an `inherit`",
                    attr.syntax().text()
                )),
            }
            if self.full {
                return;
            }
        }
    }

    /// Records a value of `node` unless it has one or attributes below it.
    fn leaf(&mut self, node: usize, bound: &Bound) {
        if self.names.defined[node] || self.names.has_children[node] {
            self.twice(node);
            return;
        }
        self.names.defined[node] = true;
        self.bind(node, bound);
    }

    fn twice(&mut self, node: usize) {
        if self.spend(self.names.sizes[node]) {
            let name = dotted(&self.names.path(node));
            self.problems.push(format!("defines {name} more than once"));
        }
    }

    fn bind(&mut self, node: usize, bound: &Bound) {
        let value = match bound {
            Bound::Expr(expr) => usize::from(expr.syntax().text_range().len()),
            Bound::Inherit(source) => source.len(),
            Bound::EmptySet => 0,
        };
        if self.spend(self.names.sizes[node] + value) {
            let path = self.names.path(node);
            interpret(&mut self.nix, &mut self.inputs, &path, bound);
        }
    }

    /// Takes `bytes` from the budget, or records that it ran out.
    fn spend(&mut self, bytes: usize) -> bool {
        if self.full {
            return false;
        }
        match self.budget.checked_sub(bytes) {
            Some(left) => {
                self.budget = left;
                true
            }
            None => {
                self.full = true;
                self.problems.push(
                    "has more attribute names and values than are listed; the rest are left out"
                        .to_owned(),
                );
                false
            }
        }
    }
}

/// Records the binding of `path` in `nix`.
fn interpret(
    nix: &mut FlakeNix,
    inputs: &mut HashMap<String, usize>,
    path: &[&str],
    bound: &Bound,
) {
    let attr = |path: &[&str]| NixAttr {
        name: dotted(path),
        value: value(bound),
    };
    let empty = matches!(bound, Bound::EmptySet);
    match path {
        ["inputs", name, rest @ ..] => {
            let at = *inputs.entry((*name).to_owned()).or_insert_with(|| {
                nix.inputs.push(NixInput {
                    name: (*name).to_owned(),
                    url: None,
                    follows: None,
                    flake: None,
                    inputs: Vec::new(),
                    attrs: Vec::new(),
                    value: None,
                });
                nix.inputs.len() - 1
            });
            let input = &mut nix.inputs[at];
            match rest {
                // `inputs.x = { };` is an input without attributes.
                _ if empty => {}
                [] => input.value = Some(value(bound)),
                ["url"] => input.url = Some(value(bound)),
                ["follows"] => input.follows = Some(value(bound)),
                ["flake"] => input.flake = Some(value(bound)),
                ["inputs", name, "follows"] => input.inputs.push(NixFollows {
                    name: (*name).to_owned(),
                    follows: value(bound),
                }),
                _ => input.attrs.push(attr(rest)),
            }
        }
        // An empty set elsewhere has nothing to list.
        _ if empty => {}
        ["description"] => nix.description = Some(value(bound)),
        ["outputs"] => nix.outputs = Some(outputs(bound)),
        ["nixConfig", rest @ ..] if !rest.is_empty() => nix.nix_config.push(attr(rest)),
        _ => nix.attrs.push(attr(path)),
    }
}

/// The name of an attribute: an identifier, or a string (also in `${…}`) without interpolation.
fn attr_name(attr: &ast::Attr) -> Option<String> {
    match attr {
        ast::Attr::Ident(ident) => Some(ident_name(ident)),
        ast::Attr::Str(text) => literal_string(text),
        ast::Attr::Dynamic(dynamic) => match dynamic.expr().map(unparen)? {
            ast::Expr::Str(text) => literal_string(&text),
            _ => None,
        },
    }
}

fn ident_name(ident: &ast::Ident) -> String {
    match ident.ident_token() {
        Some(token) => token.text().to_owned(),
        None => ident.syntax().text().to_string(),
    }
}

/// A string without interpolation.
fn literal_string(text: &ast::Str) -> Option<String> {
    text.normalized_parts()
        .into_iter()
        .map(|part| match part {
            ast::InterpolPart::Literal(literal) => Some(literal),
            ast::InterpolPart::Interpolation(_) => None,
        })
        .collect()
}

fn unparen(mut expr: ast::Expr) -> ast::Expr {
    while let ast::Expr::Paren(paren) = &expr {
        match paren.expr() {
            Some(inner) => expr = inner,
            None => break,
        }
    }
    expr
}

fn value(bound: &Bound) -> NixValue {
    let mut result = NixValue {
        string: None,
        boolean: None,
        integer: None,
        strings: None,
        dynamic: None,
    };
    let expr = match bound {
        Bound::Expr(expr) => expr,
        Bound::Inherit(source) => {
            result.dynamic = Some(source.to_string());
            return result;
        }
        Bound::EmptySet => {
            result.dynamic = Some("{ }".to_owned());
            return result;
        }
    };
    match expr {
        ast::Expr::Str(text) => result.string = literal_string(text),
        ast::Expr::Literal(literal) => match literal.kind() {
            ast::LiteralKind::Integer(integer) => result.integer = integer.value().ok(),
            ast::LiteralKind::Uri(uri) => result.string = Some(uri.syntax().text().to_owned()),
            ast::LiteralKind::Float(_) => {}
        },
        ast::Expr::Ident(ident) => match ident_name(ident).as_str() {
            "true" => result.boolean = Some(true),
            "false" => result.boolean = Some(false),
            _ => {}
        },
        ast::Expr::UnaryOp(op) if op.operator() == Some(ast::UnaryOpKind::Negate) => {
            if let Some(ast::Expr::Literal(literal)) = op.expr().map(unparen)
                && let ast::LiteralKind::Integer(integer) = literal.kind()
            {
                result.integer = integer.value().ok().and_then(i64::checked_neg);
            }
        }
        ast::Expr::List(list) => {
            result.strings = list
                .items()
                .map(|item| match unparen(item) {
                    ast::Expr::Str(text) => literal_string(&text),
                    _ => None,
                })
                .collect();
        }
        _ => {}
    }
    if result.string.is_none()
        && result.boolean.is_none()
        && result.integer.is_none()
        && result.strings.is_none()
    {
        result.dynamic = Some(expr.syntax().text().to_string());
    }
    result
}

fn outputs(bound: &Bound) -> NixOutputs {
    let mut result = NixOutputs {
        args: Vec::new(),
        ellipsis: false,
        binding: None,
        dynamic: None,
    };
    let lambda = match bound {
        Bound::Expr(ast::Expr::Lambda(lambda)) => lambda,
        Bound::Expr(expr) => {
            result.dynamic = Some(expr.syntax().text().to_string());
            return result;
        }
        Bound::Inherit(source) => {
            result.dynamic = Some(source.to_string());
            return result;
        }
        Bound::EmptySet => {
            result.dynamic = Some("{ }".to_owned());
            return result;
        }
    };
    match lambda.param() {
        Some(ast::Param::Pattern(pattern)) => {
            result.args = pattern
                .pat_entries()
                .filter_map(|entry| entry.ident())
                .map(|ident| ident_name(&ident))
                .collect();
            result.ellipsis = pattern.ellipsis_token().is_some();
            result.binding = pattern
                .pat_bind()
                .and_then(|bind| bind.ident())
                .map(|ident| ident_name(&ident));
        }
        Some(ast::Param::IdentParam(param)) => {
            result.binding = param.ident().map(|ident| ident_name(&ident));
        }
        None => result.dynamic = Some(lambda.syntax().text().to_string()),
    }
    result
}

/// What a top-level expression that is not an attribute set is.
fn expression_kind(expr: Option<&ast::Expr>) -> &'static str {
    match expr {
        None => "an empty file",
        Some(ast::Expr::LetIn(_) | ast::Expr::LegacyLet(_)) => "a `let … in` expression",
        Some(ast::Expr::With(_)) => "a `with` expression",
        Some(ast::Expr::Apply(_)) => "a function call",
        Some(ast::Expr::Lambda(_)) => "a function",
        Some(ast::Expr::Ident(_) | ast::Expr::Select(_)) => "a reference",
        Some(ast::Expr::IfElse(_)) => "an `if` expression",
        Some(ast::Expr::Assert(_)) => "an `assert` expression",
        Some(ast::Expr::BinOp(_)) => "an operator expression",
        Some(_) => "not an attribute set",
    }
}

/// `path` joined with dots, each part quoted when it is not a plain identifier.
fn dotted(path: &[&str]) -> String {
    path.iter()
        .map(|part| {
            let plain = part
                .chars()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\''));
            if plain {
                (*part).to_owned()
            } else {
                format!("{part:?}")
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// The check of `flake.nix` before `rnix` parses it.
///
/// `rnix` recurses in its parser and in its tree (`rowan` drops and hashes nodes recursively),
/// and limits the depth of only part of it, so text that nests deep enough overflows the stack.
/// Its error recovery skips and reinterprets tokens, so how deep it nests past a syntax error is
/// not known without its parse. [`scan`] therefore reads the tokens as `rnix`'s parser does,
/// with an explicit stack, counting how deep it nests ([`MAX_NIX_DEPTH`]), and stops at the
/// first token that `rnix` would read as a syntax error or that nests too deep. Up to that token
/// `rnix` parses without error recovery, nesting as the scan counted, so only the text before it
/// is given to `rnix`. The scan follows `rnix` 0.15's `parser.rs`, and is stricter in one place:
/// a function (`x: …`, `{ … }: …`) is read only where an expression starts, as Nix reads it, not
/// as an operand.
mod scan {
    use std::collections::VecDeque;

    use rnix::SyntaxKind as K;

    use super::MAX_NIX_DEPTH;

    /// Why the scan stopped before the end of the text.
    pub(super) enum Stop {
        /// The text ended before its expression did; `rnix` reports what is missing.
        End,
        /// The token at `offset` is a syntax error or nests too deep.
        At { offset: usize, problem: String },
    }

    /// Scans `text` to its end, or to where it stops.
    pub(super) fn scan(text: &str) -> Result<(), Stop> {
        let mut scanner = Scanner {
            text,
            tokens: Tokens {
                raw: rnix::tokenize(text),
                ahead: VecDeque::new(),
                offset: 0,
                glued: false,
            },
            stack: Vec::new(),
            depth: 0,
        };
        scanner.push(Frame::Expr(Close::Eof, Expr::Start), 0)?;
        while let Some(token) = scanner.tokens.next() {
            scanner.token(token)?;
        }
        scanner.end()
    }

    #[derive(Clone, Copy)]
    struct Token<'a> {
        kind: K,
        offset: usize,
        text: &'a str,
        /// No whitespace or comment comes before it.
        glued: bool,
    }

    /// The tokens other than whitespace and comments, with a lookahead.
    struct Tokens<'a, I> {
        raw: I,
        ahead: VecDeque<Token<'a>>,
        offset: usize,
        glued: bool,
    }

    impl<'a, I: Iterator<Item = rnix::Token<'a>>> Tokens<'a, I> {
        fn fill(&mut self, count: usize) {
            while self.ahead.len() < count {
                let Some((kind, text)) = self.raw.next() else {
                    return;
                };
                let offset = self.offset;
                self.offset += text.len();
                if kind.is_trivia() {
                    self.glued = false;
                    continue;
                }
                self.ahead.push_back(Token {
                    kind,
                    offset,
                    text,
                    glued: self.glued,
                });
                self.glued = true;
            }
        }

        fn peek(&mut self, at: usize) -> Option<K> {
            self.fill(at + 1);
            self.ahead.get(at).map(|token| token.kind)
        }

        fn next(&mut self) -> Option<Token<'a>> {
            self.fill(1);
            self.ahead.pop_front()
        }
    }

    /// The token that ends an expression.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Close {
        /// The end of the text: the file's expression.
        Eof,
        /// `)`: in parentheses, and `inherit (…)`.
        Paren,
        /// `}` of `${`.
        Interpol,
        /// `;`: a binding's value, and the condition of `with` and `assert`.
        Semi,
        Then,
        Else,
        /// `,` or `}`: a default in a function's pattern.
        Default,
    }

    impl Close {
        fn by(self, kind: K) -> bool {
            match self {
                Close::Eof => false,
                Close::Paren => kind == K::TOKEN_R_PAREN,
                Close::Interpol => kind == K::TOKEN_INTERPOL_END,
                Close::Semi => kind == K::TOKEN_SEMICOLON,
                Close::Then => kind == K::TOKEN_THEN,
                Close::Else => kind == K::TOKEN_ELSE,
                Close::Default => matches!(kind, K::TOKEN_COMMA | K::TOKEN_R_BRACE),
            }
        }
    }

    /// What may follow the last simple operand (`parse_simple`).
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Simple {
        /// `.` selects from it, and `or` is applied to it.
        Primary,
        /// A selection: `or` gives its default.
        Selected,
        /// Neither.
        Closed,
    }

    /// Where an expression is.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Expr {
        /// At its start (`parse_expr`): keywords and functions may come.
        Start,
        /// After an operator: an operand, also after `-`, and after `!` where `invert`.
        Operand {
            invert: bool,
        },
        /// After `or` of a selection: a simple operand.
        Default,
        After(Simple),
        /// After `? attrpath`.
        HasAttr,
        /// After `let { … }`, which nothing follows.
        Done,
        /// After a function's pattern: `:`, or `@` unless `bound` by `x@`.
        Pattern {
            bound: bool,
        },
        /// After `{ … }@`: a name.
        BindAt,
        /// After `{ … }@x`: `:`.
        Colon,
    }

    impl Expr {
        fn complete(self) -> bool {
            matches!(self, Expr::After(_) | Expr::HasAttr | Expr::Done)
        }
    }

    /// Where a list is: at the start of an item, after one, or at an `or` default.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Item {
        Start,
        After(Simple),
        Default,
    }

    /// Where a function's pattern is.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Formal {
        /// After `{` or `,`.
        Start,
        Name,
        /// After a name's default.
        Defaulted,
        Ellipsis,
    }

    #[derive(Clone, Copy)]
    enum Frame {
        Expr(Close, Expr),
        List(Item),
        /// Bindings, until `}` (`brace`) or `in`; `assign` after an attribute path.
        Binds {
            brace: bool,
            assign: bool,
        },
        /// An attribute path, `expect`ing an attribute.
        Attrpath {
            expect: bool,
        },
        /// `inherit`, `first` right after the keyword.
        Inherit {
            first: bool,
        },
        Str,
        /// A path with interpolations, `first` before the first.
        Path {
            first: bool,
        },
        Formals(Formal),
    }

    struct Level {
        frame: Frame,
        /// The levels the frame's operands and operators add.
        chain: usize,
        /// An expression's operators whose right operand is not finished, by precedence.
        ops: Vec<u8>,
    }

    /// Precedences, as `rnix` orders its parse functions; prefix `!` and `-` take part.
    const UPDATE: u8 = 8;
    const INVERT: u8 = 9;
    const NEGATE: u8 = 14;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Assoc {
        Left,
        Right,
        Neither,
    }

    fn binary(kind: K) -> Option<(u8, Assoc)> {
        Some(match kind {
            K::TOKEN_PIPE_LEFT => (1, Assoc::Right),
            K::TOKEN_PIPE_RIGHT => (2, Assoc::Left),
            K::TOKEN_IMPLICATION => (3, Assoc::Right),
            K::TOKEN_OR_OR => (4, Assoc::Left),
            K::TOKEN_AND_AND => (5, Assoc::Left),
            K::TOKEN_EQUAL | K::TOKEN_NOT_EQUAL => (6, Assoc::Neither),
            K::TOKEN_LESS | K::TOKEN_LESS_OR_EQ | K::TOKEN_MORE | K::TOKEN_MORE_OR_EQ => {
                (7, Assoc::Neither)
            }
            K::TOKEN_UPDATE => (UPDATE, Assoc::Right),
            K::TOKEN_ADD | K::TOKEN_SUB => (10, Assoc::Left),
            K::TOKEN_MUL | K::TOKEN_DIV => (11, Assoc::Left),
            K::TOKEN_CONCAT => (12, Assoc::Right),
            _ => return None,
        })
    }

    struct Scanner<'a, I> {
        text: &'a str,
        tokens: Tokens<'a, I>,
        stack: Vec<Level>,
        depth: usize,
    }

    impl<'a, I: Iterator<Item = rnix::Token<'a>>> Scanner<'a, I> {
        fn top(&mut self) -> &mut Level {
            self.stack
                .last_mut()
                .expect("the file's expression is never closed")
        }

        fn grow(&mut self, offset: usize) -> Result<(), Stop> {
            self.depth += 1;
            if self.depth > MAX_NIX_DEPTH {
                return Err(Stop::At {
                    offset,
                    problem: format!(
                        "nests deeper than {MAX_NIX_DEPTH} levels at line {}, so it is read only \
                         up to there",
                        self.line(offset)
                    ),
                });
            }
            Ok(())
        }

        fn push(&mut self, frame: Frame, offset: usize) -> Result<(), Stop> {
            self.stack.push(Level {
                frame,
                chain: 0,
                ops: Vec::new(),
            });
            self.grow(offset)
        }

        fn chain(&mut self, offset: usize) -> Result<(), Stop> {
            self.top().chain += 1;
            self.grow(offset)
        }

        fn pop(&mut self) {
            let level = self.stack.pop().expect("a frame to close");
            self.depth -= 1 + level.chain;
        }

        fn set(&mut self, frame: Frame) {
            self.top().frame = frame;
        }

        fn set_expr(&mut self, state: Expr) {
            if let Frame::Expr(close, _) = self.top().frame {
                self.set(Frame::Expr(close, state));
            }
        }

        fn line(&self, offset: usize) -> usize {
            self.text[..offset]
                .bytes()
                .filter(|&byte| byte == b'\n')
                .count()
                + 1
        }

        fn unexpected(&self, token: &Token<'a>) -> Stop {
            let shown: String = token.text.chars().take(24).collect();
            Stop::At {
                offset: token.offset,
                problem: format!(
                    "has a syntax error at line {}: unexpected `{shown}`, so it is read only up \
                     to there",
                    self.line(token.offset)
                ),
            }
        }

        /// The next token is a syntax error.
        fn unexpected_next(&mut self) -> Stop {
            match self.tokens.next() {
                Some(token) => self.unexpected(&token),
                None => Stop::End,
            }
        }

        /// Whether the tokens after a `{` make it a function's pattern, as `rnix` decides.
        fn pattern_ahead(&mut self) -> bool {
            let first = self.tokens.peek(0);
            let second = self.tokens.peek(1);
            matches!(
                (first, second),
                (
                    Some(K::TOKEN_IDENT),
                    Some(K::TOKEN_COMMA | K::TOKEN_QUESTION | K::TOKEN_R_BRACE)
                ) | (Some(K::TOKEN_ELLIPSIS), Some(K::TOKEN_R_BRACE))
                    | (Some(K::TOKEN_R_BRACE), Some(K::TOKEN_COLON | K::TOKEN_AT))
            )
        }

        fn end(&mut self) -> Result<(), Stop> {
            // A path or an attribute path ends with the text too.
            while matches!(
                self.top().frame,
                Frame::Path { .. } | Frame::Attrpath { expect: false }
            ) {
                self.pop();
            }
            match self.stack.as_slice() {
                [
                    Level {
                        frame: Frame::Expr(Close::Eof, state),
                        ..
                    },
                ] if state.complete() => Ok(()),
                _ => Err(Stop::End),
            }
        }

        fn token(&mut self, token: Token<'a>) -> Result<(), Stop> {
            let kind = token.kind;
            let at = token.offset;
            // A frame that ends before the token passes it to the frame below.
            loop {
                match self.top().frame {
                    Frame::Expr(close, state) => {
                        if close.by(kind) && state.complete() {
                            self.pop();
                            return match close {
                                // The pattern reads the `,` or `}`.
                                Close::Default => continue,
                                Close::Then => self.push(Frame::Expr(Close::Else, Expr::Start), at),
                                _ => Ok(()),
                            };
                        }
                        return self.expr(state, token);
                    }
                    Frame::List(item) => return self.list(item, token),
                    Frame::Binds {
                        brace,
                        assign: false,
                    } => match kind {
                        K::TOKEN_R_BRACE if brace => {
                            self.pop();
                            return Ok(());
                        }
                        K::TOKEN_IN if !brace => {
                            self.pop();
                            return Ok(());
                        }
                        K::TOKEN_INHERIT => return self.push(Frame::Inherit { first: true }, at),
                        K::TOKEN_IDENT
                        | K::TOKEN_OR
                        | K::TOKEN_STRING_START
                        | K::TOKEN_INTERPOL_START => {
                            self.set(Frame::Binds {
                                brace,
                                assign: true,
                            });
                            self.push(Frame::Attrpath { expect: true }, at)?;
                        }
                        _ => return Err(self.unexpected(&token)),
                    },
                    Frame::Binds {
                        brace,
                        assign: true,
                    } => {
                        if kind != K::TOKEN_ASSIGN {
                            return Err(self.unexpected(&token));
                        }
                        self.set(Frame::Binds {
                            brace,
                            assign: false,
                        });
                        return self.push(Frame::Expr(Close::Semi, Expr::Start), at);
                    }
                    Frame::Attrpath { expect: true } => {
                        self.set(Frame::Attrpath { expect: false });
                        return match kind {
                            K::TOKEN_IDENT | K::TOKEN_OR => Ok(()),
                            K::TOKEN_STRING_START => self.push(Frame::Str, at),
                            K::TOKEN_INTERPOL_START => {
                                self.push(Frame::Expr(Close::Interpol, Expr::Start), at)
                            }
                            _ => Err(self.unexpected(&token)),
                        };
                    }
                    Frame::Attrpath { expect: false } => {
                        if kind == K::TOKEN_DOT {
                            self.set(Frame::Attrpath { expect: true });
                            return Ok(());
                        }
                        self.pop();
                    }
                    Frame::Inherit { first } => {
                        self.set(Frame::Inherit { first: false });
                        return match kind {
                            K::TOKEN_L_PAREN if first => {
                                self.push(Frame::Expr(Close::Paren, Expr::Start), at)
                            }
                            K::TOKEN_SEMICOLON => {
                                self.pop();
                                Ok(())
                            }
                            K::TOKEN_IDENT | K::TOKEN_OR => Ok(()),
                            K::TOKEN_STRING_START => self.push(Frame::Str, at),
                            K::TOKEN_INTERPOL_START => {
                                self.push(Frame::Expr(Close::Interpol, Expr::Start), at)
                            }
                            _ => Err(self.unexpected(&token)),
                        };
                    }
                    Frame::Str => {
                        return match kind {
                            K::TOKEN_STRING_CONTENT => Ok(()),
                            K::TOKEN_INTERPOL_START => {
                                self.push(Frame::Expr(Close::Interpol, Expr::Start), at)
                            }
                            K::TOKEN_STRING_END => {
                                self.pop();
                                Ok(())
                            }
                            _ => Err(self.unexpected(&token)),
                        };
                    }
                    Frame::Path { first } => {
                        // `rnix` reads the first interpolation after any whitespace, and the
                        // rest of the path only right after it.
                        let goes_on = if first {
                            kind == K::TOKEN_INTERPOL_START
                        } else {
                            token.glued
                                && matches!(
                                    kind,
                                    K::TOKEN_INTERPOL_START
                                        | K::TOKEN_PATH_ABS
                                        | K::TOKEN_PATH_REL
                                        | K::TOKEN_PATH_HOME
                                )
                        };
                        if !goes_on {
                            self.pop();
                            continue;
                        }
                        self.set(Frame::Path { first: false });
                        if kind == K::TOKEN_INTERPOL_START {
                            return self.push(Frame::Expr(Close::Interpol, Expr::Start), at);
                        }
                        return Ok(());
                    }
                    Frame::Formals(formal) => return self.formals(formal, token),
                }
            }
        }

        fn expr(&mut self, state: Expr, token: Token<'a>) -> Result<(), Stop> {
            let kind = token.kind;
            let at = token.offset;
            match state {
                Expr::Start => match kind {
                    K::TOKEN_LET => {
                        self.chain(at)?;
                        if self.tokens.peek(0) == Some(K::TOKEN_L_BRACE) {
                            self.tokens.next();
                            self.set_expr(Expr::Done);
                            return self.push(
                                Frame::Binds {
                                    brace: true,
                                    assign: false,
                                },
                                at,
                            );
                        }
                        self.push(
                            Frame::Binds {
                                brace: false,
                                assign: false,
                            },
                            at,
                        )
                    }
                    K::TOKEN_WITH | K::TOKEN_ASSERT => {
                        self.chain(at)?;
                        self.push(Frame::Expr(Close::Semi, Expr::Start), at)
                    }
                    K::TOKEN_IF => {
                        self.chain(at)?;
                        self.push(Frame::Expr(Close::Then, Expr::Start), at)
                    }
                    K::TOKEN_IDENT if self.tokens.peek(0) == Some(K::TOKEN_COLON) => {
                        self.tokens.next();
                        self.chain(at)
                    }
                    K::TOKEN_IDENT if self.tokens.peek(0) == Some(K::TOKEN_AT) => {
                        self.tokens.next();
                        if self.tokens.peek(0) != Some(K::TOKEN_L_BRACE) {
                            return Err(self.unexpected_next());
                        }
                        self.tokens.next();
                        self.set_expr(Expr::Pattern { bound: true });
                        self.push(Frame::Formals(Formal::Start), at)
                    }
                    K::TOKEN_L_BRACE if self.pattern_ahead() => {
                        self.set_expr(Expr::Pattern { bound: false });
                        self.push(Frame::Formals(Formal::Start), at)
                    }
                    _ => self.operand(true, token),
                },
                Expr::Operand { invert } => self.operand(invert, token),
                Expr::Default => self.simple(token),
                Expr::After(simple) => match kind {
                    K::TOKEN_DOT if simple == Simple::Primary => {
                        self.chain(at)?;
                        self.set_expr(Expr::After(Simple::Selected));
                        self.push(Frame::Attrpath { expect: true }, at)
                    }
                    K::TOKEN_OR if simple == Simple::Selected => {
                        self.chain(at)?;
                        self.set_expr(Expr::Default);
                        Ok(())
                    }
                    K::TOKEN_OR if simple == Simple::Primary => {
                        self.chain(at)?;
                        self.set_expr(Expr::After(Simple::Closed));
                        Ok(())
                    }
                    // An application.
                    _ if kind.is_fn_arg() => self.simple(token),
                    _ => self.infix(token),
                },
                Expr::HasAttr => self.infix(token),
                Expr::Done => Err(self.unexpected(&token)),
                Expr::Pattern { bound } => match kind {
                    K::TOKEN_COLON => {
                        self.set_expr(Expr::Start);
                        self.chain(at)
                    }
                    K::TOKEN_AT if !bound => {
                        self.set_expr(Expr::BindAt);
                        Ok(())
                    }
                    _ => Err(self.unexpected(&token)),
                },
                Expr::BindAt if kind == K::TOKEN_IDENT => {
                    self.set_expr(Expr::Colon);
                    Ok(())
                }
                Expr::Colon if kind == K::TOKEN_COLON => {
                    self.set_expr(Expr::Start);
                    self.chain(at)
                }
                Expr::BindAt | Expr::Colon => Err(self.unexpected(&token)),
            }
        }

        /// An operand, after any prefix `-`, and `!` where `invert`.
        fn operand(&mut self, invert: bool, token: Token<'a>) -> Result<(), Stop> {
            let prefix = match token.kind {
                K::TOKEN_SUB => NEGATE,
                K::TOKEN_INVERT if invert => INVERT,
                _ => return self.simple(token),
            };
            self.chain(token.offset)?;
            self.top().ops.push(prefix);
            self.set_expr(Expr::Operand {
                invert: prefix == INVERT,
            });
            Ok(())
        }

        /// A simple operand of an expression.
        fn simple(&mut self, token: Token<'a>) -> Result<(), Stop> {
            self.check_simple(&token)?;
            self.chain(token.offset)?;
            self.set_expr(Expr::After(Simple::Primary));
            self.primary(token)
        }

        /// Fails unless `token` starts a simple operand that is not a function: `rnix` reads
        /// one there, Nix does not.
        fn check_simple(&mut self, token: &Token<'a>) -> Result<(), Stop> {
            let refused = match token.kind {
                K::TOKEN_IDENT => {
                    matches!(self.tokens.peek(0), Some(K::TOKEN_COLON | K::TOKEN_AT))
                }
                K::TOKEN_L_BRACE => self.pattern_ahead(),
                kind => !kind.is_fn_arg(),
            };
            if refused {
                return Err(self.unexpected(token));
            }
            Ok(())
        }

        /// Opens what a simple operand starts; the frame below is already set for after it.
        fn primary(&mut self, token: Token<'a>) -> Result<(), Stop> {
            let at = token.offset;
            match token.kind {
                K::TOKEN_PATH_ABS | K::TOKEN_PATH_REL | K::TOKEN_PATH_HOME
                    if self.tokens.peek(0) == Some(K::TOKEN_INTERPOL_START) =>
                {
                    self.push(Frame::Path { first: true }, at)
                }
                K::TOKEN_STRING_START => self.push(Frame::Str, at),
                K::TOKEN_L_PAREN => self.push(Frame::Expr(Close::Paren, Expr::Start), at),
                K::TOKEN_L_BRACK => self.push(Frame::List(Item::Start), at),
                K::TOKEN_L_BRACE => self.push(
                    Frame::Binds {
                        brace: true,
                        assign: false,
                    },
                    at,
                ),
                K::TOKEN_REC => {
                    if self.tokens.peek(0) != Some(K::TOKEN_L_BRACE) {
                        return Err(self.unexpected_next());
                    }
                    self.tokens.next();
                    self.push(
                        Frame::Binds {
                            brace: true,
                            assign: false,
                        },
                        at,
                    )
                }
                _ => Ok(()),
            }
        }

        /// `?` or a binary operator after an operand.
        fn infix(&mut self, token: Token<'a>) -> Result<(), Stop> {
            let at = token.offset;
            if token.kind == K::TOKEN_QUESTION {
                self.chain(at)?;
                self.set_expr(Expr::HasAttr);
                return self.push(Frame::Attrpath { expect: true }, at);
            }
            let Some((level, assoc)) = binary(token.kind) else {
                return Err(self.unexpected(&token));
            };
            let ops = &mut self.top().ops;
            while let Some(&last) = ops.last() {
                if last > level || (last == level && assoc == Assoc::Left) {
                    ops.pop();
                } else {
                    break;
                }
            }
            // `a < b < c` and `a == b == c` are errors.
            let repeated = assoc == Assoc::Neither && ops.last() == Some(&level);
            ops.push(level);
            if repeated {
                return Err(self.unexpected(&token));
            }
            self.chain(at)?;
            // `!` is an operand of the operators up to `//` only.
            self.set_expr(Expr::Operand {
                invert: level <= UPDATE,
            });
            Ok(())
        }

        fn list(&mut self, item: Item, token: Token<'a>) -> Result<(), Stop> {
            let at = token.offset;
            match token.kind {
                K::TOKEN_R_BRACK if item != Item::Default => {
                    self.pop();
                    Ok(())
                }
                K::TOKEN_DOT if item == Item::After(Simple::Primary) => {
                    self.chain(at)?;
                    self.set(Frame::List(Item::After(Simple::Selected)));
                    self.push(Frame::Attrpath { expect: true }, at)
                }
                K::TOKEN_OR if item == Item::After(Simple::Selected) => {
                    self.chain(at)?;
                    self.set(Frame::List(Item::Default));
                    Ok(())
                }
                K::TOKEN_OR if item == Item::After(Simple::Primary) => {
                    self.chain(at)?;
                    self.set(Frame::List(Item::After(Simple::Closed)));
                    Ok(())
                }
                _ => {
                    self.check_simple(&token)?;
                    if item != Item::Default {
                        // A new item: the levels of the last one's selections are done.
                        let chain = std::mem::take(&mut self.top().chain);
                        self.depth -= chain;
                    }
                    self.chain(at)?;
                    self.set(Frame::List(Item::After(Simple::Primary)));
                    self.primary(token)
                }
            }
        }

        fn formals(&mut self, formal: Formal, token: Token<'a>) -> Result<(), Stop> {
            let next = match (formal, token.kind) {
                (_, K::TOKEN_R_BRACE) => {
                    self.pop();
                    return Ok(());
                }
                (Formal::Start, K::TOKEN_ELLIPSIS) => Formal::Ellipsis,
                (Formal::Start, K::TOKEN_IDENT) => Formal::Name,
                (Formal::Name | Formal::Defaulted, K::TOKEN_COMMA) => Formal::Start,
                (Formal::Name, K::TOKEN_QUESTION) => {
                    self.set(Frame::Formals(Formal::Defaulted));
                    return self.push(Frame::Expr(Close::Default, Expr::Start), token.offset);
                }
                _ => return Err(self.unexpected(&token)),
            };
            self.set(Frame::Formals(next));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(text: &str) -> NixValue {
        NixValue {
            string: Some(text.to_owned()),
            ..empty()
        }
    }

    fn boolean(value: bool) -> NixValue {
        NixValue {
            boolean: Some(value),
            ..empty()
        }
    }

    fn dynamic(source: &str) -> NixValue {
        NixValue {
            dynamic: Some(source.to_owned()),
            ..empty()
        }
    }

    fn empty() -> NixValue {
        NixValue {
            string: None,
            boolean: None,
            integer: None,
            strings: None,
            dynamic: None,
        }
    }

    fn attr(name: &str, value: NixValue) -> NixAttr {
        NixAttr {
            name: name.to_owned(),
            value,
        }
    }

    const LOCK: &str = r#"{
      "nodes": {
        "flake-utils": {
          "inputs": { "systems": "systems" },
          "locked": {
            "lastModified": 1710146030, "narHash": "sha256-utils",
            "owner": "numtide", "repo": "flake-utils", "rev": "b1d9ab70", "type": "github"
          },
          "original": { "owner": "numtide", "repo": "flake-utils", "type": "github" }
        },
        "home-manager": {
          "inputs": { "nixpkgs": ["nixpkgs"] },
          "locked": {
            "lastModified": 1700000000, "narHash": "sha256-hm", "ref": "refs/heads/master",
            "rev": "0123abcd", "revCount": 42, "type": "git", "url": "https://example.com/hm.git"
          },
          "original": { "type": "git", "url": "https://example.com/hm.git" }
        },
        "local": {
          "flake": false,
          "locked": { "path": "./vendor/local", "type": "path" },
          "original": { "path": "./vendor/local", "type": "path" },
          "parent": []
        },
        "nixpkgs": {
          "locked": {
            "lastModified": 1720000000, "narHash": "sha256-pkgs",
            "owner": "NixOS", "repo": "nixpkgs", "rev": "deadbeef", "type": "github"
          },
          "original": {
            "owner": "NixOS", "ref": "nixos-unstable", "repo": "nixpkgs", "type": "github"
          }
        },
        "orphan": {
          "locked": { "type": "path", "path": "/x", "narHash": "sha256-x" },
          "original": { "type": "path", "path": "/x" }
        },
        "root": {
          "inputs": {
            "flake-utils": "flake-utils",
            "home-manager": "home-manager",
            "local": "local",
            "nixpkgs": "nixpkgs",
            "pkgs": ["home-manager", "nixpkgs"],
            "src": "src",
            "systems": ["flake-utils", "systems"]
          }
        },
        "src": {
          "flake": false,
          "locked": { "narHash": "sha256-src", "type": "tarball", "url": "https://example.com/src.tar.gz" },
          "original": { "type": "tarball", "url": "https://example.com/src.tar.gz" }
        },
        "systems": {
          "locked": {
            "lastModified": 1681028828, "narHash": "sha256-systems",
            "owner": "nix-systems", "repo": "default", "rev": "da67096a", "type": "github"
          },
          "original": { "owner": "nix-systems", "repo": "default", "type": "github" }
        }
      },
      "root": "root",
      "version": 7
    }"#;

    #[test]
    fn lock_reads_the_graph_from_the_root() {
        let (lock, problems) = parse_lock(LOCK).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!((lock.version, lock.root.as_str()), (7, "root"));
        let keys: Vec<&str> = lock.nodes.iter().map(|node| node.key.as_str()).collect();
        // The unreachable `orphan` is left out, as Nix leaves it out.
        assert_eq!(
            keys,
            [
                "root",
                "flake-utils",
                "home-manager",
                "local",
                "nixpkgs",
                "src",
                "systems"
            ]
        );
        let node = |key: &str| lock.nodes.iter().find(|node| node.key == key).unwrap();

        let root = node("root");
        assert!(root.original.is_none() && root.locked.is_none() && root.flake);
        let targets: Vec<(&str, Option<&str>, Option<&str>)> = root
            .inputs
            .iter()
            .map(|input| {
                (
                    input.name.as_str(),
                    input.node.as_deref(),
                    input.target.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            targets,
            [
                ("flake-utils", Some("flake-utils"), Some("flake-utils")),
                ("home-manager", Some("home-manager"), Some("home-manager")),
                ("local", Some("local"), Some("local")),
                ("nixpkgs", Some("nixpkgs"), Some("nixpkgs")),
                // A follows chain: home-manager's nixpkgs follows the root's nixpkgs.
                ("pkgs", None, Some("nixpkgs")),
                ("src", Some("src"), Some("src")),
                ("systems", None, Some("systems")),
            ]
        );
        let pkgs = &root.inputs[4];
        assert_eq!(
            pkgs.follows.as_deref(),
            Some(&["home-manager".to_owned(), "nixpkgs".to_owned()][..])
        );
        let hm = node("home-manager");
        assert_eq!(
            hm.inputs[0].follows.as_deref(),
            Some(&["nixpkgs".to_owned()][..])
        );
        assert_eq!(hm.inputs[0].target.as_deref(), Some("nixpkgs"));

        // github
        let utils = node("flake-utils").locked.as_ref().unwrap();
        assert_eq!(utils.kind.as_deref(), Some("github"));
        assert_eq!(
            (
                utils.owner.as_deref(),
                utils.repo.as_deref(),
                utils.rev.as_deref()
            ),
            (Some("numtide"), Some("flake-utils"), Some("b1d9ab70"))
        );
        assert_eq!(utils.last_modified, Some(1_710_146_030));
        assert_eq!(utils.nar_hash.as_deref(), Some("sha256-utils"));
        assert!(utils.attrs.is_empty());
        let original = node("nixpkgs").original.as_ref().unwrap();
        assert_eq!(original.ref_name.as_deref(), Some("nixos-unstable"));
        assert!(original.rev.is_none() && original.last_modified.is_none());
        // git, with an attribute kept generically
        let git = hm.locked.as_ref().unwrap();
        assert_eq!(git.kind.as_deref(), Some("git"));
        assert_eq!(git.url.as_deref(), Some("https://example.com/hm.git"));
        assert_eq!(git.ref_name.as_deref(), Some("refs/heads/master"));
        assert_eq!(
            git.attrs,
            [LockAttr {
                name: "revCount".into(),
                value: "42".into()
            }]
        );
        // path, flake = false, with a parent
        let local = node("local");
        assert!(!local.flake);
        assert_eq!(local.parent.as_deref(), Some(&[][..]));
        let path = local.locked.as_ref().unwrap();
        assert_eq!(path.kind.as_deref(), Some("path"));
        assert_eq!(
            path.attrs,
            [LockAttr {
                name: "path".into(),
                value: "./vendor/local".into()
            }]
        );
        // tarball, flake = false
        let src = node("src");
        assert!(!src.flake && src.parent.is_none());
        let tarball = src.locked.as_ref().unwrap();
        assert_eq!(tarball.kind.as_deref(), Some("tarball"));
        assert_eq!(
            tarball.url.as_deref(),
            Some("https://example.com/src.tar.gz")
        );
        assert!(node("nixpkgs").flake);
    }

    #[test]
    fn lock_versions_and_broken_graphs() {
        // Version 5 may keep `lastModified` and `narHash` in `info`.
        let v5 = r#"{"version": 5, "root": "root", "nodes": {
            "root": {"inputs": {"a": "a"}},
            "a": {
              "info": {"lastModified": 3, "narHash": "sha256-a"},
              "locked": {"owner": "o", "repo": "r", "rev": "1234", "type": "github"},
              "original": {"owner": "o", "repo": "r", "type": "github"}
            }}}"#;
        let (lock, problems) = parse_lock(v5).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let locked = lock.nodes[1].locked.as_ref().unwrap();
        assert_eq!(locked.last_modified, Some(3));
        assert_eq!(locked.nar_hash.as_deref(), Some("sha256-a"));
        assert!(lock.nodes[1].original.as_ref().unwrap().nar_hash.is_none());

        let err =
            parse_lock(r#"{"version": 4, "root": "root", "nodes": {"root": {}}}"#).unwrap_err();
        assert_eq!(
            err,
            "has version 4, which is not supported (versions 5 to 7 are)"
        );
        assert!(parse_lock(r#"{"version": 8, "root": "r", "nodes": {"r": {}}}"#).is_err());
        assert_eq!(
            parse_lock(r#"{"root": "r"}"#).unwrap_err(),
            "has no version"
        );
        assert!(
            parse_lock("{")
                .unwrap_err()
                .starts_with("is not valid JSON")
        );
        assert_eq!(
            parse_lock(r#"{"version": 7, "root": "r", "nodes": {}}"#).unwrap_err(),
            "has no node for its root \"r\""
        );

        let broken = r#"{"version": 7, "root": "root", "nodes": {
            "root": {"inputs": {"a": ["b"], "b": ["a"], "c": ["nope"], "d": "ghost"}}}}"#;
        let (lock, problems) = parse_lock(broken).unwrap();
        assert_eq!(lock.nodes.len(), 1);
        assert!(
            lock.nodes[0]
                .inputs
                .iter()
                .all(|input| input.target.is_none())
        );
        assert_eq!(
            problems,
            [
                "input \"a\" of \"root\" follows a cycle: b -> a -> b",
                "input \"b\" of \"root\" follows a cycle: a -> b -> a",
                "input \"c\" of \"root\" follows \"nope\", which does not exist",
                "references the missing node \"ghost\"",
            ]
        );
    }

    #[test]
    fn nix_reads_nested_and_flat_inputs_config_and_outputs() {
        let text = r#"
{
  description = "A \"demo\" flake";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils = {
      url = "github:numtide/flake-utils";
      inputs.systems.follows = "systems";
    };
    src = { url = "https://example.com/src.tar.gz"; flake = false; };
  };
  inputs.home-manager.url = "git+https://example.com/hm.git";
  inputs.home-manager.inputs.nixpkgs.follows = "nixpkgs";
  inputs.systems = { type = "github"; owner = "nix-systems"; repo = "default"; };
  inputs.utils.follows = "flake-utils";
  inputs.pinned.url = "github:owner/repo/${rev}";
  inputs.extra = import ./extra.nix;

  nixConfig = {
    extra-substituters = [ "https://cache.example.com" ];
    sandbox = true;
    max-jobs = 4;
    bash-prompt = ''
      dev> '';
    extra-trusted-public-keys = [ key ];
  };
  nixConfig.accept-flake-config = false;

  outputs = { self, nixpkgs, flake-utils, ... }@inputs: { };
}
"#;
        let (nix, problems) = parse_nix(text);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(nix.not_attrset, None);
        assert_eq!(nix.description, Some(string("A \"demo\" flake")));
        let names: Vec<&str> = nix.inputs.iter().map(|input| input.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "nixpkgs",
                "flake-utils",
                "src",
                "home-manager",
                "systems",
                "utils",
                "pinned",
                "extra"
            ]
        );
        let input = |name: &str| nix.inputs.iter().find(|input| input.name == name).unwrap();
        assert_eq!(
            input("nixpkgs").url,
            Some(string("github:NixOS/nixpkgs/nixos-unstable"))
        );
        let utils = input("flake-utils");
        assert_eq!(utils.url, Some(string("github:numtide/flake-utils")));
        assert_eq!(
            utils.inputs,
            [NixFollows {
                name: "systems".into(),
                follows: string("systems")
            }]
        );
        assert_eq!(input("src").flake, Some(boolean(false)));
        let hm = input("home-manager");
        assert_eq!(hm.url, Some(string("git+https://example.com/hm.git")));
        assert_eq!(hm.inputs[0].follows, string("nixpkgs"));
        assert_eq!(
            input("systems").attrs,
            [
                attr("type", string("github")),
                attr("owner", string("nix-systems")),
                attr("repo", string("default")),
            ]
        );
        assert_eq!(input("utils").follows, Some(string("flake-utils")));
        assert_eq!(
            input("pinned").url,
            Some(dynamic("\"github:owner/repo/${rev}\""))
        );
        assert_eq!(input("extra").value, Some(dynamic("import ./extra.nix")));
        assert!(input("extra").url.is_none());

        assert_eq!(
            nix.nix_config,
            [
                attr(
                    "extra-substituters",
                    NixValue {
                        strings: Some(vec!["https://cache.example.com".into()]),
                        ..empty()
                    }
                ),
                attr("sandbox", boolean(true)),
                attr(
                    "max-jobs",
                    NixValue {
                        integer: Some(4),
                        ..empty()
                    }
                ),
                attr("bash-prompt", string("dev> ")),
                attr("extra-trusted-public-keys", dynamic("[ key ]")),
                attr("accept-flake-config", boolean(false)),
            ]
        );
        assert_eq!(
            nix.outputs,
            Some(NixOutputs {
                args: vec!["self".into(), "nixpkgs".into(), "flake-utils".into()],
                ellipsis: true,
                binding: Some("inputs".into()),
                dynamic: None,
            })
        );
        assert!(nix.attrs.is_empty());
    }

    #[test]
    fn nix_reports_computed_values_and_other_expressions() {
        let (nix, problems) = parse_nix(
            r#"{
  inherit (import ./meta.nix) description;
  inputs = import ./inputs.nix;
  ${"quoted"}.x = 1;
  "a.b" = -2;
  ${name}.url = "x";
  outputs = inputs: import ./outputs.nix inputs;
  packages = 1;
  packages.x = 2;
}"#,
        );
        assert_eq!(
            nix.description,
            Some(dynamic("inherit (import ./meta.nix) description;"))
        );
        assert_eq!(
            nix.outputs,
            Some(NixOutputs {
                args: vec![],
                ellipsis: false,
                binding: Some("inputs".into()),
                dynamic: None,
            })
        );
        assert!(nix.inputs.is_empty());
        assert_eq!(
            nix.attrs,
            [
                attr("inputs", dynamic("import ./inputs.nix")),
                attr(
                    "quoted.x",
                    NixValue {
                        integer: Some(1),
                        ..empty()
                    }
                ),
                attr(
                    "\"a.b\"",
                    NixValue {
                        integer: Some(-2),
                        ..empty()
                    }
                ),
                attr(
                    "packages",
                    NixValue {
                        integer: Some(1),
                        ..empty()
                    }
                ),
            ]
        );
        assert_eq!(
            problems,
            [
                "has a computed attribute name ${name} in ${name}.url",
                "defines packages more than once",
            ]
        );

        let (nix, _) = parse_nix("{ outputs = import ./outputs.nix; }");
        assert_eq!(
            nix.outputs.unwrap().dynamic.as_deref(),
            Some("import ./outputs.nix")
        );

        let (nix, problems) = parse_nix("let version = \"1\"; in { description = version; }");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(nix.not_attrset.as_deref(), Some("a `let … in` expression"));
        assert!(nix.description.is_none() && nix.inputs.is_empty());
        let (nix, _) = parse_nix("with import ./lib.nix; { }");
        assert_eq!(nix.not_attrset.as_deref(), Some("a `with` expression"));
        let (nix, _) = parse_nix("");
        assert_eq!(nix.not_attrset.as_deref(), Some("an empty file"));

        let (nix, problems) = parse_nix("{ description = \"ok\"; inputs.a.url = ; }");
        assert_eq!(nix.description, Some(string("ok")));
        assert!(
            problems[0].starts_with("has a syntax error"),
            "{problems:?}"
        );
    }

    /// Asserts that `text` is read, quickly and without overflowing the stack, with a problem
    /// that it nests too deep.
    fn too_deep(text: &str) {
        let started = std::time::Instant::now();
        let (_, problems) = parse_nix(text);
        let elapsed = started.elapsed();
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("nests deeper than 128 levels at line 1")),
            "{problems:?}"
        );
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
    }

    #[test]
    fn nix_nesting_past_the_limit_is_a_problem() {
        const DEEP: usize = 100_000;
        let deep = |open: &str, middle: &str, close: &str| {
            format!(
                "{{ x = {}{middle}{}; }}",
                open.repeat(DEEP),
                close.repeat(DEEP)
            )
        };
        too_deep(&deep("[", "", "]"));
        too_deep(&deep("!", "a", ""));
        too_deep(&deep("- ", "1", ""));
        // `-` is a path character too: a run of them is too long to tokenize.
        assert_eq!(
            parse_nix(&deep("-", "1", "")).1,
            ["has runs of characters without spaces too long to read, so it is not read"]
        );
        too_deep(&deep("(", "1", ")"));
        too_deep(&deep("{ a = ", "1", "; }"));
        too_deep(&deep("\"${", "a", "}\""));
        too_deep(&deep("with a; ", "1", ""));
        too_deep(&deep("assert a; ", "1", ""));
        too_deep(&deep("a: ", "1", ""));
        too_deep(&deep("if a then ", "1", " else 2"));
        too_deep(&deep("let a = 1; in ", "1", ""));
        too_deep(&deep("", "a", " ++ a"));
        too_deep(&deep("", "a", " // a"));
        // Left-nested trees, which `rowan` drops and hashes recursively.
        too_deep(&deep("", "a", " + a"));
        too_deep(&deep("", "f", " a"));
        too_deep(&deep("", "a", " ? a"));
        too_deep(&deep("", "a.b", " or a.b"));
        too_deep(&format!("{{ x = [ a.b{} ]; }}", " or a.b".repeat(DEEP)));
        // Cut short: no closing brackets.
        too_deep(&"[".repeat(DEEP));
        too_deep(&"{ a = ".repeat(DEEP));
    }

    #[test]
    fn nix_nesting_up_to_the_limit_parses() {
        // The constructs that take `rnix` the most stack per level, nested to 125 levels.
        for (open, middle, close, levels) in [
            ("a: ", "1", "", 120),
            ("(", "1", ")", 60),
            ("[", "", "]", 60),
            ("{ a = ", "1", "; }", 40),
            ("\"${", "a", "}\"", 40),
            ("with a; ", "1", "", 120),
            ("", "a", " + a", 60),
        ] {
            let text = format!(
                "{{ x = {}{middle}{}; }}",
                open.repeat(levels),
                close.repeat(levels)
            );
            let (nix, problems) = parse_nix(&text);
            assert!(problems.is_empty(), "{open:?}: {problems:?}");
            assert_eq!(nix.attrs.len() + nix.inputs.len(), 1, "{open:?}");
        }
    }

    #[test]
    fn nix_is_read_up_to_a_syntax_error() {
        // `rnix` would read each `{ b }` as a function's pattern, skip to the next `:`, and nest
        // the next one in its body.
        let text = format!(
            "{{ description = \"d\";\n  x = {} 1; }}",
            "{ b } ; : ".repeat(100_000)
        );
        let (nix, problems) = parse_nix(&text);
        assert_eq!(
            problems,
            ["has a syntax error at line 2: unexpected `;`, so it is read only up to there"]
        );
        assert_eq!(nix.description, Some(string("d")));
    }

    /// Asserts that `rnix` reads what the scan of `text` lets it read without recovering from
    /// an error before the end.
    fn assert_no_recovery(text: &str) {
        let readable = match scan::scan(text) {
            Ok(()) => {
                let parse = rnix::Root::parse(text);
                assert!(parse.errors().is_empty(), "{text:?}: {:?}", parse.errors());
                return;
            }
            Err(scan::Stop::End) => text,
            Err(scan::Stop::At { offset, .. }) => {
                let prefix = &text[..offset];
                if !matches!(scan::scan(prefix), Ok(()) | Err(scan::Stop::End)) {
                    // `parse_nix` gives `rnix` nothing.
                    return;
                }
                prefix
            }
        };
        for err in rnix::Root::parse(readable).errors() {
            assert!(
                matches!(
                    err,
                    rnix::ParseError::UnexpectedEOF | rnix::ParseError::UnexpectedEOFWanted(_)
                ),
                "{text:?} read as {readable:?}: {err}"
            );
        }
    }

    #[test]
    fn nix_scan_accepts_what_rnix_reads_without_errors() {
        for text in [
            "{ a = 1; }",
            "let a = 1; in a",
            "let { body = 1; }",
            "with a; b",
            "assert a; b",
            "if a then b else c",
            "a: b",
            "x: y: x + y",
            "{ a, b ? 1, ... }@x: a",
            "x@{ a }: a",
            "{ }: 1",
            "{ ... }: 1",
            "rec { a = 1; b = a; }",
            "{ inherit a; inherit (b) c \"d\"; }",
            "a.b.c or d",
            "a.b or c d",
            "a or b",
            "a ? b.c",
            "a ? b ? c",
            "a // b // c",
            "a ++ b ++ c",
            "!a && b || c -> d",
            "!a // b",
            "a == !b",
            "a < b == c < d",
            "-a",
            "- - a",
            "-a ? b",
            "f a b c",
            "(x: x) 1",
            "[ (x: x) a b.c (d e) ./p \"s\" a.b or c ]",
            "\"a${b}c\"",
            "''\n  a ${b}\n''",
            "./a/${b}/c",
            "./a ${b}",
            "<nixpkgs>",
            "http://example.com/x",
            "1.5",
            "a |> b <| c",
            "{ \"a b\" = 1; ${\"c\"} = 2; a.${b}.c = 3; or = 4; }",
            "__curPos",
            "a.\"b\".c",
            "{ a = -1; }",
            "# a comment\n{ /* another */ a = 1; }",
            "{ outputs = { self, nixpkgs, ... }@inputs: let pkgs = nixpkgs.legacyPackages.x86_64-linux; \
             in { packages.x86_64-linux.default = pkgs.hello; devShells.x86_64-linux.default = \
             pkgs.mkShell { buildInputs = with pkgs; [ git (python3.withPackages (ps: [ ps.requests ])) ]; \
             shellHook = ''echo ${pkgs.hello}''; }; checks = if pkgs ? hello then { } else { }; }; }",
        ] {
            assert!(
                matches!(scan::scan(text), Ok(())),
                "the scan refuses {text:?}"
            );
            assert_no_recovery(text);
        }
    }

    #[test]
    fn nix_scan_stops_before_rnix_recovers() {
        const PIECES: &[&str] = &[
            "{",
            "}",
            "(",
            ")",
            "[",
            "]",
            "a",
            "b",
            "or",
            "=",
            ";",
            ":",
            "@",
            ",",
            "?",
            "...",
            ".",
            "let",
            "in",
            "with",
            "if",
            "then",
            "else",
            "assert",
            "rec",
            "inherit",
            "-",
            "!",
            "+",
            "*",
            "++",
            "//",
            "==",
            "<",
            "&&",
            "->",
            "|>",
            "<|",
            "\"s\"",
            "\"${a}\"",
            "''x''",
            "1",
            "2.5",
            "-1",
            "1e5",
            "./p",
            "./p/${a}/q",
            "./p${a}q",
            "~/x",
            "${a}",
            "a${b}",
            "<n>",
            "http://x",
            "x:",
            "x@",
            "@{",
            "}:",
            "{ a, ... }:",
            "a.b",
            "a.b or",
            "${a}.b",
            "__curPos",
            "#c\n",
            "/*c*/",
            "\"",
            "''",
            "${",
            "{ a = 1; }",
            "let a = 1;",
            "inherit (a)",
        ];
        let mut seed: u64 = 0x5eed;
        let mut next = |bound: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(seed >> 33).unwrap() % bound
        };
        for _ in 0..20_000 {
            let mut text = String::new();
            for _ in 0..=next(20) {
                text.push_str(PIECES[next(PIECES.len())]);
                if next(4) != 0 {
                    text.push(' ');
                }
            }
            assert_no_recovery(&text);
        }
    }

    #[test]
    fn nix_runs_too_long_to_tokenize_are_a_problem() {
        let text = format!("{{ x = {}a; }}", "a.".repeat(500_000));
        let started = std::time::Instant::now();
        let (_, problems) = parse_nix(&text);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(
            problems,
            ["has runs of characters without spaces too long to read, so it is not read"]
        );
    }

    #[test]
    fn nix_reads_a_megabyte_of_bindings_quickly() {
        let mut text = String::from("{\n");
        let mut count = 0;
        while text.len() < (1 << 20) - 16 {
            text.push_str(&format!("a{count}=1;\n"));
            count += 1;
        }
        text.push('}');
        assert!(count > 100_000);
        let started = std::time::Instant::now();
        let (nix, problems) = parse_nix(&text);
        let elapsed = started.elapsed();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(nix.attrs.len(), count);
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
    }

    #[test]
    fn nix_lists_names_and_values_within_a_budget() {
        const FULL: &str =
            "has more attribute names and values than are listed; the rest are left out";
        // A long attribute path above many bindings would name the path in each of them.
        let path = vec!["a"; 20_000].join(" . ");
        let bindings: String = (0..20_000).map(|i| format!("b{i} = 1; ")).collect();
        let started = std::time::Instant::now();
        let (nix, problems) = parse_nix(&format!("{{ {path} = {{ {bindings}}}; }}"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(problems, [FULL]);
        assert!(!nix.attrs.is_empty() && nix.attrs.len() < 100);
        // An `inherit` of many names would copy its source for each of them.
        let names: String = (0..50_000).map(|i| format!(" n{i}")).collect();
        let started = std::time::Instant::now();
        let (nix, problems) = parse_nix(&format!("{{ inherit{names}; }}"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(problems, [FULL]);
        assert!(!nix.attrs.is_empty() && nix.attrs.len() < 100);
    }

    #[test]
    fn nix_empty_inputs_are_inputs() {
        let (nix, problems) = parse_nix(
            "{ inputs.x = { }; inputs = { y = {}; }; inputs.z = { }; inputs.z.url = \"u\"; \
             nixConfig = { }; }",
        );
        assert!(problems.is_empty(), "{problems:?}");
        let names: Vec<&str> = nix.inputs.iter().map(|input| input.name.as_str()).collect();
        assert_eq!(names, ["x", "y", "z"]);
        let x = &nix.inputs[0];
        assert!(x.url.is_none() && x.value.is_none() && x.attrs.is_empty());
        assert_eq!(nix.inputs[2].url, Some(string("u")));
        assert!(nix.attrs.is_empty() && nix.nix_config.is_empty());
    }

    /// A lock file whose root has `inputs`, with the node `n`.
    fn lock_with_root_inputs(inputs: &[String]) -> String {
        format!(
            r#"{{"version": 7, "root": "root", "nodes": {{
                "root": {{"inputs": {{{}}}}},
                "n": {{"locked": {{"type": "path", "path": "/n"}}}}}}}}"#,
            inputs.join(",")
        )
    }

    #[test]
    fn lock_follows_chains_resolve_in_linear_time() {
        const HOPS: usize = 20_000;
        let mut inputs: Vec<String> = (0..HOPS)
            .map(|i| format!("\"a{i}\": [\"a{}\"]", i + 1))
            .collect();
        inputs.push(format!("\"a{HOPS}\": \"n\""));
        let started = std::time::Instant::now();
        let (lock, problems) = parse_lock(&lock_with_root_inputs(&inputs)).unwrap();
        let elapsed = started.elapsed();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(lock.nodes[0].inputs.len(), HOPS + 1);
        assert!(
            lock.nodes[0]
                .inputs
                .iter()
                .all(|input| input.target.as_deref() == Some("n"))
        );
        assert!(elapsed < std::time::Duration::from_secs(1), "{elapsed:?}");

        // Into a cycle: Nix's walk of each input goes all the way round, which is checked for
        // the first inputs only.
        inputs[HOPS] = format!("\"a{HOPS}\": [\"a0\"]");
        let started = std::time::Instant::now();
        let (lock, problems) = parse_lock(&lock_with_root_inputs(&inputs)).unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(1), "{elapsed:?}");
        assert!(
            lock.nodes[0]
                .inputs
                .iter()
                .all(|input| input.target.is_none())
        );
        assert_eq!(problems.len(), HOPS + 2);
        assert_eq!(
            problems[0],
            format!(
                "input \"a0\" of \"root\" follows a cycle: a1 -> a2 -> a3 -> a4 -> a5 -> a6 -> \
                 a7 -> a8 -> … {} more -> a19995 -> a19996 -> a19997 -> a19998 -> a19999 -> \
                 a20000 -> a0 -> a1",
                HOPS + 2 - 16
            )
        );
        // The inputs are in the lock file's (sorted) key order.
        assert!(problems.contains(&format!("input \"a{HOPS}\" of \"root\" follows a cycle")));
        assert!(problems[HOPS + 1].starts_with("has follows paths too long to check"));
    }

    #[test]
    fn lock_follows_walked_twice_in_one_call_fail_as_in_nix() {
        // Resolving `["a", "c"]` resolves `["b"]` twice, which Nix's `findInput` reports as a
        // cycle; each of the others resolves it once.
        let text = r#"{"version": 7, "root": "root", "nodes": {
            "root": {"inputs": {"a": ["b"], "b": "B", "d": ["a", "c"]}},
            "B": {"inputs": {"c": ["b"]}}}}"#;
        let (lock, problems) = parse_lock(text).unwrap();
        assert_eq!(
            problems,
            ["input \"d\" of \"root\" follows a cycle: b -> b"]
        );
        let targets: Vec<Option<&str>> = lock
            .nodes
            .iter()
            .flat_map(|node| &node.inputs)
            .map(|input| input.target.as_deref())
            .collect();
        assert_eq!(targets, [Some("B"), Some("B"), None, Some("B")]);
    }
}
