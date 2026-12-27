//! Moves inputs of a `flake.lock` to other commits, and writes the file that `nix flake update`
//! writes.
//!
//! An input of a flake is more than its commit: its node in the lock file holds the inputs of that
//! flake, too, and theirs. Nix takes these from the `flake.lock` of the input at the new commit, and
//! puts them below the input's node, except where a flake above says that they follow another input.
//! [`LockTree::relock`] does the same as `computeLocks` in Nix 2.34 (`src/libflake/flake.cc`) for an
//! input that is updated, and [`LockTree::text`] the same as `LockFile::toJSON`, so the bytes are
//! equal, too.
//!
//! Nix can fetch what no lock file has, and this can't. So it differs in three places:
//!
//! - An input of the updated flake that the flake's own lock file doesn't lock stays at the commit
//!   that the rewritten file has for it. Without one, the update is refused.
//! - An input that a flake above replaces with another URL (`inputs.api.inputs.core.url`) stays
//!   where it is; Nix moves it to the newest commit.
//! - The lock files of the inputs are taken as they are, without looking at the `flake.nix` of each
//!   of their inputs.
//!
//! The files come from anyone who can push. A lock file can lead to one input from many others, and
//! each of them gets a copy, so a small file can be a huge tree. [`LockTree`] therefore counts the
//! bytes that it would write ([`MAX_TREE`]) before it copies anything. Everything else is bounded,
//! too ([`MAX_NODES`], [`MAX_INPUT_DEPTH`]), and only flakes in directories of the updated one
//! ([`MAX_PARTS`]) recurse. Still, a file can take a moment, so async callers use [`background`].

use std::collections::btree_map;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context as _, bail, ensure};
use futures::future::BoxFuture;
use jj_lib::backend::CommitId;
use jj_lib::repo_path::RepoPathBuf;
use serde_json::{Map, Value, json};
use shelter_proto::follows::{MAX_NAME, check_sizes};
use shelter_proto::pins::{
    LOCK_VERSIONS, MAX_INPUT_DEPTH, check_flake_lock, parse_shelter_git_url,
};

use crate::server::flake::{self, NixValue};
use crate::server::repo::files::{self, EntryKind, PathRead};
use crate::server::repo::snapshot::Snapshot;

/// Longest `flake.nix` or `flake.lock` that is read.
pub const MAX_FILE: usize = shelter_proto::pins::MAX_LOCK_FILE_BYTES;

/// Most inputs of a lock file, counting one that several others share for each of them.
const MAX_NODES: usize = 20_000;

/// Most bytes that the inputs of a lock file may take when it is written, counting one that several
/// others share for each of them. A file that Nix wrote takes no more than it has.
const MAX_TREE: usize = MAX_FILE;

/// Most flakes in directories of one source (`inputs.x.url = "path:./x"`) that are read.
const MAX_PARTS: usize = 16;

/// How deep those flakes may nest.
const MAX_PART_DEPTH: usize = 4;

type Attrs = Map<String, Value>;

/// The text of a JSON file, as Nix and Tack write it. It fails once that is over [`MAX_FILE`]: each
/// line has spaces for each level that it is in, so a short text can become a long one.
pub fn pretty(json: &Value) -> anyhow::Result<String> {
    struct Limited(Vec<u8>);

    impl std::io::Write for Limited {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.0.len() + bytes.len() >= MAX_FILE {
                return Err(std::io::ErrorKind::FileTooLarge.into());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut text = Limited(Vec::new());
    let written = serde_json::to_writer_pretty(&mut text, json);
    written.with_context(|| format!("the new lock file is larger than {MAX_FILE} bytes"))?;
    text.0.push(b'\n');
    Ok(String::from_utf8(text.0)?)
}

/// Runs `work`, which reads or writes such files, where it holds up nothing else.
pub async fn background<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let done = tokio::task::spawn_blocking(work).await;
    done.context("reading the lock file failed")?
}

// ---------- flake.nix ----------

/// An input as a `flake.nix` declares it, or as one above overrides it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Declared {
    pub reference: Option<Reference>,
    /// The path of the input that it follows, from the flake that says so.
    pub follows: Option<Vec<String>>,
    /// `flake = false`: only its files are used.
    pub no_flake: bool,
    /// What it says about the inputs of the input.
    pub inputs: Declarations,
}

pub type Declarations = BTreeMap<String, Declared>;

/// Where an input comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reference {
    /// The attributes that a lock file has as `original`.
    Attrs(Attrs),
    /// A directory of the same source.
    Part(String),
    /// Something that this module can't compare with a lock file.
    Other,
}

/// Reads the inputs of the `flake.nix` in `text`, with those that only `outputs` names.
pub fn declarations(text: &str) -> anyhow::Result<Declarations> {
    Ok(read_inputs(text)?.0)
}

/// [`declarations`], and whether the flake sets attributes of `self`, like `submodules`.
fn read_inputs(text: &str) -> anyhow::Result<(Declarations, bool)> {
    let read = flake::input_bindings(text).map_err(anyhow::Error::msg)?;
    let mut found = Declarations::new();
    let mut of_self = false;
    // The attributes of each input that make up its reference, by its path.
    let mut attrs: BTreeMap<Vec<String>, Attrs> = BTreeMap::new();
    for (names, value) in read.values {
        if names[0] == "self" {
            of_self = true;
            continue;
        }
        // `a.inputs.b.url` has the path `a/b`.
        let nested = names[1..].chunks_exact(2);
        let depth = 1 + nested.take_while(|pair| pair[0] == "inputs").count();
        ensure!(
            depth <= MAX_INPUT_DEPTH,
            "has overrides more than {MAX_INPUT_DEPTH} inputs deep"
        );
        let mut path: Vec<String> = names;
        let rest = path.split_off(2 * depth - 1);
        let path: Vec<String> = path.into_iter().step_by(2).collect();
        ensure!(
            path.iter().all(|name| name.len() <= MAX_NAME),
            "has an input whose name has more than {MAX_NAME} bytes"
        );
        let input = declared_at(&mut found, &path);
        let empty = value == NixValue::default();
        match (&rest[..], value) {
            ([], _) if empty => {}
            ([name], _) if empty && name == "inputs" => {}
            ([name], value) if name == "follows" => {
                let follows = value.string.context("computes what an input follows")?;
                let names = follows.split('/').filter(|name| !name.is_empty());
                let names: Vec<&str> = names.take(MAX_INPUT_DEPTH + 1).collect();
                ensure!(
                    names.len() <= MAX_INPUT_DEPTH
                        && names.iter().all(|name| name.len() <= MAX_NAME),
                    "has an input that follows too long a path"
                );
                input.follows = Some(names.into_iter().map(str::to_owned).collect());
            }
            ([name], value) if name == "flake" => {
                input.no_flake = !value
                    .boolean
                    .context("computes whether an input is a flake")?;
            }
            ([name], value) => {
                let value = if let Some(text) = value.string {
                    Value::String(text)
                } else if let Some(flag) = value.boolean {
                    Value::Bool(flag)
                } else if let Some(number) = value.integer {
                    Value::from(number)
                } else if let Some(path) = value.dynamic.filter(|_| name == "url") {
                    // A path literal.
                    ensure!(is_part(&path), "computes the URL of the input {:?}", path);
                    Value::String(path)
                } else {
                    bail!("computes the attribute {name:?} of an input");
                };
                attrs.entry(path).or_default().insert(name.clone(), value);
            }
            _ => bail!("has an input that is no attribute set"),
        }
    }
    for (path, mut attrs) in attrs {
        let url = attrs.get("url").and_then(Value::as_str).map(str::to_owned);
        let reference = match url {
            _ if attrs.contains_key("type") => {
                attrs.remove("narHash");
                Reference::Attrs(attrs)
            }
            Some(url) => Reference::parse(&url),
            None => bail!("has an input with attributes but no `type`"),
        };
        declared_at(&mut found, &path).reference = Some(reference);
    }
    for name in read.args {
        ensure!(
            name.len() <= MAX_NAME,
            "has an input whose name has more than {MAX_NAME} bytes"
        );
        if name != "self" {
            found.entry(name).or_default();
        }
    }
    Ok((found, of_self))
}

fn declared_at<'a>(found: &'a mut Declarations, path: &[String]) -> &'a mut Declared {
    let (last, above) = path.split_last().expect("the path of an input has names");
    let mut inputs = found;
    for name in above {
        inputs = &mut inputs.entry(name.clone()).or_default().inputs;
    }
    inputs.entry(last.clone()).or_default()
}

fn is_part(url: &str) -> bool {
    url == "." || url.starts_with("./") || url.starts_with("../")
}

impl Reference {
    /// Reads the URL of an input as `parseFlakeRef` does.
    fn parse(url: &str) -> Self {
        let path = url.strip_prefix("path:").unwrap_or(url);
        if is_part(path) || (path.len() < url.len() && !path.starts_with('/')) {
            let path = path.split(['?', '#']).next().unwrap_or(path);
            return Self::Part(path.to_owned());
        }
        let (base, query) = url.split_once('?').unwrap_or((url, ""));
        let mut attrs = Attrs::new();
        let mut set = |name: &str, value: &str| {
            attrs.insert(name.to_owned(), Value::String(value.to_owned()));
        };
        let commit = |text: &str| shelter_proto::pins::valid_rev(text);
        if let Some((scheme @ ("github" | "gitlab" | "sourcehut"), rest)) = base.split_once(':') {
            set("type", scheme);
            let mut names = rest.splitn(3, '/');
            let (Some(owner), Some(repo)) = (names.next(), names.next()) else {
                return Self::Other;
            };
            set("owner", owner);
            set("repo", repo);
            if let Some(name) = names.next() {
                set(if commit(name) { "rev" } else { "ref" }, name);
            }
        } else if base.starts_with("git+") || base.starts_with("git://") {
            set("type", "git");
            set("url", base.strip_prefix("git+").unwrap_or(base));
        } else if !base.contains(':') || base.starts_with("flake:") {
            set("type", "indirect");
            let mut names = base.strip_prefix("flake:").unwrap_or(base).splitn(3, '/');
            set("id", names.next().unwrap_or_default());
            for name in names {
                set(if commit(name) { "rev" } else { "ref" }, name);
            }
        } else {
            return Self::Other;
        }
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            match pair.split_once('=') {
                Some((name @ ("ref" | "rev" | "host" | "dir"), value)) if !value.contains('%') => {
                    set(name, value);
                }
                _ => return Self::Other,
            }
        }
        Self::Attrs(attrs)
    }

    /// The reference of an input that a flake only names.
    fn indirect(name: &str) -> Self {
        let attrs = [("type", "indirect"), ("id", name)];
        Self::Attrs(
            attrs
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.into()))
                .collect(),
        )
    }

    /// Whether a lock file with the reference `original` for an input still locks it. Where this
    /// can't be told, the lock file is right.
    fn locked_by(&self, original: &Attrs) -> bool {
        const COMPARED: [&str; 9] = [
            "type", "id", "owner", "repo", "url", "ref", "rev", "host", "dir",
        ];
        let text = |attrs: &Attrs, name: &str| {
            let text = attrs.get(name).and_then(Value::as_str)?;
            // Older versions of Nix leave the directory in the URL.
            let text = if name == "url" {
                text.split("?dir=").next().unwrap_or(text)
            } else {
                text
            };
            Some(text.to_owned())
        };
        match self {
            Self::Attrs(attrs) => COMPARED
                .iter()
                .all(|name| text(attrs, name) == text(original, name)),
            Self::Part(path) => {
                let bare = |path: &str| {
                    path.trim_start_matches("./")
                        .trim_end_matches('/')
                        .to_owned()
                };
                text(original, "type").as_deref() == Some("path")
                    && text(original, "path").is_some_and(|other| bare(&other) == bare(path))
            }
            Self::Other => true,
        }
    }
}

// ---------- The files of an updated flake ----------

/// Where the files of a flake are read.
pub enum FlakeFiles<'a> {
    Commit(&'a Snapshot, &'a CommitId),
    /// Its `flake.nix` and `flake.lock` files, by their paths.
    Known(&'a BTreeMap<String, String>),
}

impl FlakeFiles<'_> {
    /// The text of the file at `path`; `None` if there is none.
    async fn read(&self, path: &str) -> anyhow::Result<Option<String>> {
        match self {
            Self::Commit(snapshot, commit) => read_text(snapshot, commit, path).await,
            Self::Known(files) => Ok(files.get(path).cloned()),
        }
    }
}

/// The text of the file at `path` in `commit`; `None` if nothing is there. Anything else than a
/// text file of at most [`MAX_FILE`] bytes is an error.
pub async fn read_text(
    snapshot: &Snapshot,
    commit: &CommitId,
    path: &str,
) -> anyhow::Result<Option<String>> {
    let file = RepoPathBuf::from_internal_string(path).context("invalid path")?;
    let read = snapshot.read_path(commit, &file, Some(MAX_FILE)).await;
    match read.map_err(|err| anyhow::anyhow!("could not read {path}: {err}"))? {
        PathRead::File(file) if file.kind == EntryKind::File => {
            ensure!(!file.truncated, "{path} is larger than {MAX_FILE} bytes");
            let text = files::text(&file.bytes).with_context(|| format!("{path} is not text"))?;
            Ok(Some(text.to_owned()))
        }
        PathRead::Missing => Ok(None),
        _ => bail!("{path} is not a file"),
    }
}

/// A flake as the update of an input sees it.
#[derive(Debug, Default)]
pub struct FlakeSource {
    inputs: Declarations,
    /// Its `flake.lock`; `None` if it has none.
    lock: Option<LockTree>,
    /// The flakes in directories of the same source that are its inputs, by the path that it gives.
    parts: BTreeMap<String, FlakeSource>,
}

impl FlakeSource {
    /// Reads the flake in the directory `dir` of `files`, empty for the root.
    pub async fn load(files: &FlakeFiles<'_>, dir: &str) -> anyhow::Result<Self> {
        let mut left = MAX_PARTS;
        load_part(files, dir.to_owned(), 0, &mut left).await
    }
}

fn load_part<'a>(
    files: &'a FlakeFiles<'_>,
    dir: String,
    depth: usize,
    left: &'a mut usize,
) -> BoxFuture<'a, anyhow::Result<FlakeSource>> {
    Box::pin(async move {
        let at = |name: &str| match &*dir {
            "" => name.to_owned(),
            dir => format!("{dir}/{name}"),
        };
        let (nix, lock) = (at("flake.nix"), at("flake.lock"));
        let text = files.read(&nix).await?;
        let text = text.with_context(|| format!("it has no {nix}"))?;
        let read = background(move || read_inputs(&text)).await;
        let (inputs, of_self) = read.with_context(|| format!("its {nix} can't be used"))?;
        ensure!(
            !of_self,
            "its {nix} sets attributes of `self`, which change its files"
        );
        let lock = match files.read(&lock).await? {
            Some(text) => {
                let read = background(move || LockTree::parse(&text)).await;
                Some(read.with_context(|| format!("its {lock} can't be used"))?)
            }
            None => None,
        };
        let mut parts = BTreeMap::new();
        for input in inputs.values().filter(|input| !input.no_flake) {
            let Some(Reference::Part(path)) = &input.reference else {
                continue;
            };
            if parts.contains_key(path) {
                continue;
            }
            ensure!(
                depth < MAX_PART_DEPTH && *left > 0,
                "it has too many flakes in directories of its own"
            );
            *left -= 1;
            let below =
                join(&dir, path).with_context(|| format!("its input {path:?} is outside"))?;
            parts.insert(
                path.clone(),
                load_part(files, below, depth + 1, left).await?,
            );
        }
        Ok(FlakeSource {
            inputs,
            lock,
            parts,
        })
    })
}

/// The directory that `path` names from the directory `dir`; `None` if it leaves the source.
fn join(dir: &str, path: &str) -> Option<String> {
    let mut names: Vec<&str> = dir.split('/').filter(|name| !name.is_empty()).collect();
    for name in path.split('/') {
        match name {
            "" | "." => {}
            ".." => {
                names.pop()?;
            }
            name => names.push(name),
        }
    }
    Some(names.join("/"))
}

// ---------- flake.lock ----------

/// An input of a lock file, without its own inputs.
#[derive(Debug)]
struct Locked {
    original: Attrs,
    locked: Attrs,
    flake: bool,
    /// About how many bytes it takes in a file.
    size: usize,
}

impl Locked {
    fn new(original: Attrs, locked: Attrs, flake: bool) -> Self {
        let size = |attrs: &Attrs| serde_json::to_string(attrs).map_or(MAX_TREE, |text| text.len());
        Self {
            size: size(&original).saturating_add(size(&locked)),
            original,
            locked,
            flake,
        }
    }
}

/// An input path from the root. Copies of an input share it.
type InputPath = Arc<Vec<String>>;

/// About how many bytes `path` takes in a file.
fn path_size(path: &[String]) -> usize {
    path.iter().map(|name| name.len() + 8).sum()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Edge {
    Node(usize),
    /// The path of the input that this one follows.
    Follows(InputPath),
}

#[derive(Clone, Debug, Default)]
struct Node {
    inputs: BTreeMap<String, Edge>,
    /// `None` for the root.
    source: Option<Arc<Locked>>,
    /// For an input in a directory of another one's source: the path of that input.
    parent: Option<InputPath>,
}

/// A lock file as a tree, as Nix has it while it computes one: an input that several others share
/// is there for each of them.
#[derive(Clone, Debug)]
pub struct LockTree {
    /// The root first. Nodes that an update replaced stay here, and nothing leads to them.
    nodes: Vec<Node>,
    /// Bytes of inputs that may still be added.
    left: usize,
}

/// An input that [`LockTree::inputs`] lists.
pub struct TreeInput<'a> {
    pub path: Vec<String>,
    pub original: &'a Attrs,
    pub locked: &'a Attrs,
    pub flake: bool,
}

/// What a flake says about the inputs of one of its inputs.
#[derive(Clone, Copy)]
struct Override<'a> {
    inputs: &'a Declarations,
    /// The path of that flake, from which it names what they follow.
    from: &'a [String],
}

/// Where the locks of a flake's inputs are.
#[derive(Clone, Copy)]
struct Locks<'a> {
    tree: &'a LockTree,
    node: usize,
    /// The path of the input whose lock file `tree` is.
    from: &'a [String],
}

fn attrs(node: &Map<String, Value>, name: &str) -> anyhow::Result<Attrs> {
    let found = node.get(name).and_then(Value::as_object);
    Ok(found
        .with_context(|| format!("an input has no {name:?}"))?
        .clone())
}

fn names(value: &Value) -> anyhow::Result<Vec<String>> {
    let names = value.as_array().into_iter().flatten().map(Value::as_str);
    let names: Option<Vec<_>> = names.map(|name| name.map(str::to_owned)).collect();
    names.context("an input path is not a list of names")
}

impl LockTree {
    /// Reads the lock file in `text`.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let json: Value = serde_json::from_str(text).context("it is not valid JSON")?;
        let version = json.get("version").and_then(Value::as_i64);
        ensure!(
            version.is_some_and(|version| LOCK_VERSIONS.contains(&version)),
            "its version is not supported"
        );
        let root = json
            .get("root")
            .and_then(Value::as_str)
            .context("it has no root")?;
        let nodes = json
            .get("nodes")
            .and_then(Value::as_object)
            .context("it has no nodes")?;

        check_sizes(nodes).map_err(|problem| anyhow::anyhow!("it {problem}"))?;

        let mut tree = Self {
            nodes: vec![Node::default()],
            left: MAX_TREE,
        };
        // Each path once, by where it is in the file.
        let mut paths: HashMap<*const Value, InputPath> = HashMap::new();
        let mut path = |value: &Value| {
            if let Some(path) = paths.get(&std::ptr::from_ref(value)) {
                return anyhow::Ok(path.clone());
            }
            let path = Arc::new(names(value)?);
            paths.insert(value, path.clone());
            Ok(path)
        };
        let mut sources: HashMap<&str, Arc<Locked>> = HashMap::new();
        let mut edges = 0;
        // The key and the depth of each node, in the order of `tree.nodes`.
        let mut reached = vec![(root, 0)];
        let mut at = 0;
        while let Some(&(key, depth)) = reached.get(at) {
            let node = nodes.get(key).and_then(Value::as_object);
            let node = node.with_context(|| format!("it has no node {key:?}"))?;
            if at > 0 {
                ensure!(key != root, "an input refers back to the root");
                let source = match sources.get(key) {
                    Some(source) => source.clone(),
                    None => {
                        let mut locked = attrs(node, "locked")?;
                        // Version 5 may have some of the attributes apart.
                        if let Some(info) = node.get("info").and_then(Value::as_object) {
                            locked.extend(info.clone());
                        }
                        let flake = node.get("flake").and_then(Value::as_bool);
                        let original = attrs(node, "original")?;
                        let source = Arc::new(Locked::new(original, locked, flake.unwrap_or(true)));
                        sources.insert(key, source.clone());
                        source
                    }
                };
                let parent = node.get("parent").map(&mut path).transpose()?;
                tree.spend(source.size + parent.as_ref().map_or(0, |path| path_size(path)))?;
                tree.nodes[at].source = Some(source);
                tree.nodes[at].parent = parent;
            }
            let inputs = node.get("inputs").and_then(Value::as_object);
            for (name, input) in inputs.into_iter().flatten() {
                edges += 1;
                ensure!(edges <= MAX_NODES, "it has more than {MAX_NODES} inputs");
                tree.spend(name.len())?;
                let edge = match input {
                    Value::String(key) => {
                        ensure!(
                            depth < MAX_INPUT_DEPTH,
                            "its inputs nest more than {MAX_INPUT_DEPTH} deep"
                        );
                        reached.push((key.as_str(), depth + 1));
                        tree.nodes.push(Node::default());
                        Edge::Node(tree.nodes.len() - 1)
                    }
                    follows => {
                        ensure!(follows.is_array(), "the input {name:?} is no input");
                        let path = path(follows)?;
                        tree.spend(path_size(&path))?;
                        Edge::Follows(path)
                    }
                };
                tree.nodes[at].inputs.insert(name.clone(), edge);
            }
            at += 1;
        }
        // What an update may add.
        tree.left = 4 * MAX_TREE;
        Ok(tree)
    }

    fn spend(&mut self, bytes: usize) -> anyhow::Result<()> {
        self.left = (self.left.checked_sub(bytes))
            .with_context(|| format!("its inputs take more than {MAX_TREE} bytes together"))?;
        Ok(())
    }

    /// An edge to the input that leads from the input at `from` over `below`.
    fn follows(&mut self, from: &[String], below: &[String]) -> anyhow::Result<Edge> {
        self.spend(path_size(from) + path_size(below))?;
        Ok(Edge::Follows(Arc::new([from, below].concat())))
    }

    /// The text of the file, as Nix writes it. It fails if Nix would refuse to read it, e.g. because
    /// an input follows one that is gone.
    pub fn text(&self) -> anyhow::Result<String> {
        let text = pretty(&self.json())?;
        check_flake_lock(&text)
            .map_err(|problem| anyhow::anyhow!("the new flake.lock {problem}"))?;
        Ok(text)
    }

    /// Names the nodes as Nix does: by the name of the first input that leads to each, depth first
    /// and by name, with a number if the name is taken.
    fn json(&self) -> Value {
        struct Visit<'a> {
            node: &'a Node,
            key: String,
            left: btree_map::Iter<'a, String, Edge>,
            inputs: Attrs,
        }
        let mut taken: HashSet<String> = HashSet::new();
        let mut numbers: HashMap<String, usize> = HashMap::new();
        let mut key = |name: &str| {
            let mut key = name.to_owned();
            if !taken.insert(key.clone()) {
                let number = numbers.entry(key.clone()).or_insert(2);
                loop {
                    key = format!("{name}_{number}");
                    *number += 1;
                    if taken.insert(key.clone()) {
                        break;
                    }
                }
            }
            key
        };
        let visit = |node: usize, key: String| Visit {
            node: &self.nodes[node],
            key,
            left: self.nodes[node].inputs.iter(),
            inputs: Attrs::new(),
        };
        let mut nodes = Attrs::new();
        let mut visits = vec![visit(0, key("root"))];
        while let Some(top) = visits.last_mut() {
            match top.left.next() {
                Some((name, Edge::Follows(path))) => {
                    top.inputs.insert(name.clone(), json!(**path));
                }
                Some((name, Edge::Node(child))) => {
                    let key = key(name);
                    top.inputs.insert(name.clone(), json!(key));
                    visits.push(visit(*child, key));
                }
                None => {
                    let Some(done) = visits.pop() else { break };
                    let mut node = Attrs::new();
                    if !done.inputs.is_empty() {
                        node.insert("inputs".into(), done.inputs.into());
                    }
                    if let Some(source) = &done.node.source {
                        node.insert("original".into(), source.original.clone().into());
                        node.insert("locked".into(), source.locked.clone().into());
                        if !source.flake {
                            node.insert("flake".into(), false.into());
                        }
                        if let Some(parent) = &done.node.parent {
                            node.insert("parent".into(), json!(**parent));
                        }
                    }
                    nodes.insert(done.key, node.into());
                }
            }
        }
        json!({ "nodes": nodes, "root": "root", "version": 7 })
    }

    /// The input that `path` leads to, through what the inputs on the way follow: its node, and its
    /// path without those.
    fn find(&self, path: &[String]) -> anyhow::Result<(usize, Vec<String>)> {
        let mut steps: usize = 1 << 16;
        let mut left: Vec<&str> = path.iter().rev().map(String::as_str).collect();
        let (mut at, mut real) = (0, Vec::new());
        while let Some(name) = left.pop() {
            match self.nodes[at].inputs.get(name) {
                Some(Edge::Node(node)) => {
                    at = *node;
                    real.push(name.to_owned());
                }
                Some(Edge::Follows(follows)) => {
                    steps = steps.saturating_sub(1 + follows.len());
                    left.extend(follows.iter().rev().map(String::as_str));
                    (at, real) = (0, Vec::new());
                }
                None => bail!("flake.lock has no input {:?}", path.join("/")),
            }
            ensure!(steps > 0, "flake.lock has inputs that follow each other");
        }
        ensure!(
            at != 0,
            "the input {:?} is the flake itself",
            path.join("/")
        );
        Ok((at, real))
    }

    /// What the file has for the input at `path`, or for the one that this follows.
    pub fn input(&self, path: &[String]) -> anyhow::Result<TreeInput<'_>> {
        let (node, path) = self.find(path)?;
        let source = self.nodes[node].source.as_ref();
        let source = source.context("the root is no input")?;
        Ok(TreeInput {
            path,
            original: &source.original,
            locked: &source.locked,
            flake: source.flake,
        })
    }

    /// The inputs for which `wanted` holds, at most `max` of them, and none below another. Those
    /// that follow another input don't count.
    pub fn inputs(
        &self,
        max: usize,
        mut wanted: impl FnMut(&TreeInput<'_>) -> bool,
    ) -> Vec<TreeInput<'_>> {
        let mut found = Vec::new();
        // Each with its depth and its name; the path is that of the last one taken.
        let mut left = vec![(0, 0, "")];
        let mut path: Vec<String> = Vec::new();
        while let Some((node, depth, name)) = left.pop() {
            if depth > 0 {
                path.truncate(depth - 1);
                path.push(name.to_owned());
            }
            let node = &self.nodes[node];
            if let Some(source) = &node.source {
                let input = TreeInput {
                    path: path.clone(),
                    original: &source.original,
                    locked: &source.locked,
                    flake: source.flake,
                };
                if wanted(&input) {
                    found.push(input);
                    if found.len() == max {
                        break;
                    }
                    continue;
                }
            }
            for (name, edge) in node.inputs.iter().rev() {
                if let Edge::Node(child) = edge {
                    left.push((*child, depth + 1, name));
                }
            }
        }
        found
    }

    /// The names of the flake's own inputs that have a node, so that they follow no other.
    pub fn roots(&self) -> impl Iterator<Item = &String> {
        self.nodes[0]
            .inputs
            .iter()
            .filter(|(_, edge)| matches!(edge, Edge::Node(_)))
            .map(|(name, _)| name)
    }

    /// Which of the flake's own inputs each of them needs, because it or an input below it follows
    /// that or an input of that.
    pub fn needs(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut needs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (top, edge) in &self.nodes[0].inputs {
            let mut left = vec![edge];
            while let Some(edge) = left.pop() {
                match edge {
                    Edge::Node(node) => left.extend(self.nodes[*node].inputs.values()),
                    Edge::Follows(path) => {
                        if let Some(target) = path.first().filter(|target| *target != top) {
                            needs.entry(top.clone()).or_default().insert(target.clone());
                        }
                    }
                }
            }
        }
        needs
    }

    /// How many inputs the file has.
    pub fn count(&self) -> usize {
        let mut count = 0;
        let mut left = vec![0];
        while let Some(node) = left.pop() {
            for edge in self.nodes[node].inputs.values() {
                if let Edge::Node(child) = edge {
                    count += 1;
                    left.push(*child);
                }
            }
        }
        count
    }

    /// Makes the input at `path`, which has a node, follow the input at `target`. Its own inputs go
    /// away with it.
    pub fn follow(&mut self, path: &[String], target: Vec<String>) -> anyhow::Result<()> {
        *self.edge(path)? = Edge::Follows(Arc::new(target));
        Ok(())
    }

    fn edge(&mut self, path: &[String]) -> anyhow::Result<&mut Edge> {
        let (name, above) = path.split_last().context("an empty input path")?;
        let above = if above.is_empty() {
            0
        } else {
            self.find(above)?.0
        };
        let edge = self.nodes[above].inputs.get_mut(name);
        edge.with_context(|| format!("flake.lock has no input {:?}", path.join("/")))
    }

    /// Updates the input at `path` to `locked`, with the inputs that `flake` has there.
    ///
    /// `overrides` has the inputs of this file's own `flake.nix`. Without them, what the file has an
    /// input of the updated one follow outside of it counts as theirs, as well as what the flakes on
    /// the way to a nested input say, whose files aren't read.
    pub fn relock(
        &mut self,
        path: &[String],
        locked: Attrs,
        flake: Option<&FlakeSource>,
        overrides: Option<&Declarations>,
    ) -> anyhow::Result<()> {
        let (old, path) = self.find(path)?;
        let source = self.nodes[old].source.as_ref();
        let source = source.context("the root is no input")?;
        let is_flake = source.flake;
        let source = Arc::new(Locked::new(source.original.clone(), locked, is_flake));
        let node = self.add(Node {
            source: Some(source),
            parent: self.nodes[old].parent.clone(),
            ..Node::default()
        })?;
        if is_flake {
            let flake = flake.context("the files of the flake are missing")?;
            let written = self.follows_outside(old, &path);
            let mut own = overrides;
            for name in &path {
                own = own
                    .and_then(|inputs| inputs.get(name))
                    .map(|input| &input.inputs);
            }
            let mut above = Vec::new();
            above.extend(own.map(|inputs| Override { inputs, from: &[] }));
            if overrides.is_none() || path.len() > 1 {
                above.push(Override {
                    inputs: &written,
                    from: &[],
                });
            }
            let locks = flake.lock.as_ref().map(|tree| Locks {
                tree,
                node: 0,
                from: &path,
            });
            self.lock_inputs(node, &path, flake, locks, &above, Some(old))?;
        }
        *self.edge(&path)? = Edge::Node(node);
        Ok(())
    }

    fn add(&mut self, node: Node) -> anyhow::Result<usize> {
        ensure!(
            self.nodes.len() < 4 * MAX_NODES,
            "the updated flakes have too many inputs"
        );
        let source = node.source.as_ref().map_or(0, |source| source.size);
        let parent = node.parent.as_ref().map_or(0, |path| path_size(path));
        self.spend(source + parent)?;
        self.nodes.push(node);
        Ok(self.nodes.len() - 1)
    }

    /// What the inputs below the input at `path`, whose node is `top`, follow outside of it, as
    /// overrides from the root.
    fn follows_outside(&self, top: usize, path: &[String]) -> Declarations {
        let mut found = Declarations::new();
        let mut left = vec![(top, 0, "")];
        let mut below: Vec<String> = Vec::new();
        while let Some((node, depth, name)) = left.pop() {
            if depth > 0 {
                below.truncate(depth - 1);
                below.push(name.to_owned());
            }
            for (name, edge) in &self.nodes[node].inputs {
                match edge {
                    Edge::Node(child) => left.push((*child, depth + 1, name)),
                    Edge::Follows(follows) if !follows.starts_with(path) => {
                        below.push(name.clone());
                        declared_at(&mut found, &below).follows = Some(follows.to_vec());
                        below.pop();
                    }
                    Edge::Follows(_) => {}
                }
            }
        }
        found
    }

    /// Gives the node `node` at `path` the inputs that `flake` declares, as `computeLocks` does for a
    /// new input. `above` has the overrides of the flakes above, the outermost first, and `old` is
    /// the node that this one replaces.
    fn lock_inputs(
        &mut self,
        node: usize,
        path: &[String],
        flake: &FlakeSource,
        locks: Option<Locks<'_>>,
        above: &[Override<'_>],
        old: Option<usize>,
    ) -> anyhow::Result<()> {
        for (name, declared) in &flake.inputs {
            let old = old.and_then(|old| self.child(old, name));
            let locked = locks.and_then(|locks| Some((locks, locks.tree.child(locks.node, name)?)));
            let (input, mut below) = overridden(above, name);
            let edge = if let Some((input, from)) = input {
                Some(self.overriding(name, input, from, old, locked, &below)?)
            } else if let Some(follows) = &declared.follows {
                Some(self.follows(path, follows)?)
            } else {
                below.push(Override {
                    inputs: &declared.inputs,
                    from: path,
                });
                let indirect = Reference::indirect(name);
                let reference = declared.reference.as_ref().unwrap_or(&indirect);
                let at = [path, std::slice::from_ref(name)].concat();
                let part = match reference {
                    Reference::Part(part) if !declared.no_flake => flake.parts.get(part),
                    _ => None,
                };
                if let (Some(part), Reference::Part(dir)) = (part, reference) {
                    // Nix reads the lock file of a flake in a directory again for each flake above.
                    let source = match locked {
                        Some((locks, node)) => locks.tree.nodes[node].source.clone(),
                        None => None,
                    };
                    let source = source.unwrap_or_else(|| {
                        let attrs: Attrs = [("type", "path"), ("path", dir)]
                            .map(|(name, value)| (name.to_owned(), value.into()))
                            .into_iter()
                            .collect();
                        Arc::new(Locked::new(attrs.clone(), attrs, true))
                    });
                    let child = self.add(Node {
                        source: Some(source),
                        parent: Some(Arc::new(path.to_vec())),
                        ..Node::default()
                    })?;
                    let own = part.lock.as_ref().map(|tree| Locks {
                        tree,
                        node: 0,
                        from: &at,
                    });
                    let locks = own.or(locked.map(|(locks, node)| Locks { node, ..locks }));
                    self.lock_inputs(child, &at, part, locks, &below, old)?;
                    Some(Edge::Node(child))
                } else {
                    self.keeping(reference, locked, old, &below)?
                }
            };
            let edge = edge.with_context(|| {
                format!(
                    "its own flake.lock doesn't lock its input {name:?}; run `nix flake lock` \
                     there first"
                )
            })?;
            self.spend(name.len())?;
            self.nodes[node].inputs.insert(name.clone(), edge);
        }
        Ok(())
    }

    fn child(&self, node: usize, name: &str) -> Option<usize> {
        match self.nodes[node].inputs.get(name)? {
            Edge::Node(child) => Some(*child),
            Edge::Follows(_) => None,
        }
    }

    fn locks(&self, node: usize, reference: &Reference) -> bool {
        let source = self.nodes[node].source.as_ref();
        source.is_some_and(|source| reference.locked_by(&source.original))
    }

    /// The input `name` where a flake above replaces it with `input`.
    fn overriding(
        &mut self,
        name: &str,
        input: &Declared,
        from: &[String],
        old: Option<usize>,
        locked: Option<(Locks<'_>, usize)>,
        below: &[Override<'_>],
    ) -> anyhow::Result<Edge> {
        if let Some(follows) = &input.follows {
            return self.follows(from, follows);
        }
        let indirect = Reference::indirect(name);
        let reference = input.reference.as_ref().unwrap_or(&indirect);
        self.keeping(reference, locked, old, below)?.with_context(|| {
            format!(
                "flake.nix gives its input {name:?} another URL, which only `nix flake update` can \
                 lock"
            )
        })
    }

    /// The input `reference` as a lock file has it: the one of the updated flake, or else this one.
    fn keeping(
        &mut self,
        reference: &Reference,
        locked: Option<(Locks<'_>, usize)>,
        old: Option<usize>,
        below: &[Override<'_>],
    ) -> anyhow::Result<Option<Edge>> {
        if let Some((locks, node)) = locked
            && locks.tree.locks(node, reference)
        {
            return Ok(Some(Edge::Node(self.copy(locks, node, old, below)?)));
        }
        Ok(old
            .filter(|old| self.locks(*old, reference))
            .map(Edge::Node))
    }

    /// Copies the node `node` of another lock file with everything below it, except for what the
    /// flakes above override. `old` is the node of this file that the copy replaces.
    fn copy(
        &mut self,
        locks: Locks<'_>,
        node: usize,
        old: Option<usize>,
        above: &[Override<'_>],
    ) -> anyhow::Result<usize> {
        let Locks { tree, from, .. } = locks;
        let below = |path: &InputPath| Arc::new([from, &path[..]].concat());
        let copied = |node: usize| Node {
            source: tree.nodes[node].source.clone(),
            parent: tree.nodes[node].parent.as_ref().map(below),
            ..Node::default()
        };
        let top = self.add(copied(node))?;
        let mut left = vec![(node, top, old, above.to_vec())];
        while let Some((node, copy, old, above)) = left.pop() {
            for (name, edge) in &tree.nodes[node].inputs {
                let old = old.and_then(|old| self.child(old, name));
                let (input, overrides) = overridden(&above, name);
                let edge = match (input, edge) {
                    (Some((input, from)), edge) => {
                        let locked = match edge {
                            Edge::Node(child) => Some((locks, *child)),
                            Edge::Follows(_) => None,
                        };
                        self.overriding(name, input, from, old, locked, &overrides)?
                    }
                    (None, Edge::Follows(path)) => self.follows(from, path)?,
                    (None, Edge::Node(child)) => {
                        let copy = self.add(copied(*child))?;
                        left.push((*child, copy, old, overrides));
                        Edge::Node(copy)
                    }
                };
                self.spend(name.len())?;
                self.nodes[copy].inputs.insert(name.clone(), edge);
            }
        }
        Ok(top)
    }
}

/// What the flakes `above` say about the input `name`: the override of the outermost one that
/// replaces it, with the path of that flake, and all that they say about its inputs.
fn overridden<'a>(
    above: &[Override<'a>],
    name: &str,
) -> (Option<(&'a Declared, &'a [String])>, Vec<Override<'a>>) {
    let found = (above.iter())
        .filter_map(|flake| Some((flake.inputs.get(name)?, flake.from)))
        .collect::<Vec<_>>();
    let replaced = (found.iter())
        .find(|(input, _)| input.follows.is_some() || input.reference.is_some())
        .copied();
    let below = (found.into_iter())
        .filter(|(input, _)| !input.inputs.is_empty())
        .map(|(input, from)| Override {
            inputs: &input.inputs,
            from,
        })
        .collect();
    (replaced, below)
}

/// The directory of a flake below its source, which its reference `original` may write as `./sub/`.
pub fn flake_dir(original: &Attrs, origin: &str) -> String {
    let dir = original.get("dir").and_then(Value::as_str);
    let of_url = || {
        let url = original.get("url").and_then(Value::as_str)?;
        parse_shelter_git_url(url, origin)?.dir
    };
    let dir = dir.map(str::to_owned).or_else(of_url).unwrap_or_default();
    // One outside of the source has no files, so it is not found.
    join("", &dir).unwrap_or(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files that Nix 2.34.8 wrote. `web` has the inputs `api` and `other`, and makes some of their
    /// inputs follow its own and each other. `web.after.lock` is `web.before.lock` after `nix flake
    /// update api`, for which `api` got new inputs, one of them in its folder `part`, and newer
    /// commits of the old ones. Newer ones than those in `api.lock` existed, too.
    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../tests/flake_lock/", $name))
        };
    }

    fn path(text: &str) -> Vec<String> {
        text.split('/').map(str::to_owned).collect()
    }

    fn api_files() -> BTreeMap<String, String> {
        [
            ("flake.nix", fixture!("api.nix")),
            ("flake.lock", fixture!("api.lock")),
            ("part/flake.nix", fixture!("part.nix")),
            ("part/flake.lock", fixture!("part.lock")),
        ]
        .map(|(name, text)| (name.to_owned(), text.to_owned()))
        .into()
    }

    async fn api() -> FlakeSource {
        let files = api_files();
        FlakeSource::load(&FlakeFiles::Known(&files), "")
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_update_writes_the_file_that_nix_flake_update_writes() {
        let after = LockTree::parse(fixture!("web.after.lock")).unwrap();
        let locked = after.input(&path("api")).unwrap().locked.clone();
        let overrides = declarations(fixture!("web.nix")).unwrap();
        // The old file tells what flake.nix lets follow others, if that can't be read.
        for overrides in [Some(&overrides), None] {
            let mut tree = LockTree::parse(fixture!("web.before.lock")).unwrap();
            assert_eq!(tree.text().unwrap(), fixture!("web.before.lock"));
            let api = api().await;
            tree.relock(&path("api"), locked.clone(), Some(&api), overrides)
                .unwrap();
            assert_eq!(tree.text().unwrap(), fixture!("web.after.lock"));
        }
    }

    #[tokio::test]
    async fn an_update_fails_when_nix_would_have_to_fetch_or_refuse() {
        let old = LockTree::parse(fixture!("web.before.lock")).unwrap();
        let locked = old.input(&path("api")).unwrap().locked.clone();
        let relock = async |edit: &dyn Fn(&mut BTreeMap<String, String>)| {
            let mut files = api_files();
            edit(&mut files);
            let api = FlakeSource::load(&FlakeFiles::Known(&files), "").await?;
            let mut tree = old.clone();
            tree.relock(&path("api"), locked.clone(), Some(&api), None)?;
            tree.text()
        };
        let edited = |from: &'static str, to: &'static str| {
            move |files: &mut BTreeMap<String, String>| {
                let nix = files.get_mut("flake.nix").unwrap();
                assert!(nix.contains(from));
                *nix = nix.replace(from, to);
            }
        };
        // Its flake.nix has an input that its lock file has from elsewhere, or not at all.
        let moved = edited(
            "inputs.new.url = \"git+file:///tmp/lk/utils\"",
            "inputs.new.url = \"github:a/b\"",
        );
        let error = relock(&moved).await.unwrap_err().to_string();
        assert!(error.contains("doesn't lock its input \"new\""), "{error}");
        // `other/core` of web follows `api/core`.
        let gone = edited(
            "  inputs.core.url = \"git+file:///tmp/lk/core\";\n  inputs.core.inputs.lib.follows = \"lib\";\n",
            "",
        );
        let without = |files: &mut BTreeMap<String, String>| {
            gone(files);
            edited("self, core, lib", "self, lib")(files);
        };
        let error = relock(&without).await.unwrap_err().to_string();
        assert!(
            error.contains("follows \"api/core\", which does not exist"),
            "{error}"
        );
        // Without a lock file, the inputs that didn't change stay where they are.
        let unlocked = |files: &mut BTreeMap<String, String>| {
            files.remove("flake.lock");
            files.insert(
                "flake.nix".into(),
                "{ inputs.core.url = \"git+file:///tmp/lk/core\"; outputs = { self, core }: { }; }"
                    .into(),
            );
        };
        let kept = LockTree::parse(&relock(&unlocked).await.unwrap()).unwrap();
        let core = |tree: &LockTree| tree.input(&path("api/core")).unwrap().locked.clone();
        assert_eq!(core(&kept), core(&old));
    }

    #[tokio::test]
    async fn an_update_keeps_other_urls_and_nested_paths() {
        // web replaces api/new, which it locked at its own commit.
        let mut tree = LockTree::parse(fixture!("web.after.lock")).unwrap();
        let locked = tree.input(&path("api")).unwrap().locked.clone();
        let mut own = tree.input(&path("api/new")).unwrap().locked.clone();
        own.insert(
            "rev".into(),
            "1111111111111111111111111111111111111111".into(),
        );
        tree.relock(
            &path("api/new"),
            own.clone(),
            Some(&FlakeSource::default()),
            None,
        )
        .unwrap();
        let nix = fixture!("web.nix").replace(
            "      inputs.lib.follows = \"lib\";\n",
            "      inputs.lib.follows = \"lib\";\n      inputs.new.url = \"git+file:///tmp/lk/utils\";\n",
        );
        let overrides = declarations(&nix).unwrap();
        // The lock file of api has the same reference, so that one counts, as in Nix.
        tree.relock(
            &path("api"),
            locked.clone(),
            Some(&api().await),
            Some(&overrides),
        )
        .unwrap();
        assert_eq!(tree.text().unwrap(), fixture!("web.after.lock"));
        // With another one, the input stays at the commit that web has.
        let nix = nix.replace("lk/utils\";\n    };", "lk/data\";\n    };");
        let nix = nix.replace(
            "inputs.new.url = \"git+file:///tmp/lk/utils\"",
            "inputs.new.url = \"git+file:///tmp/lk/fork\"",
        );
        let overrides = declarations(&nix).unwrap();
        let error = tree.relock(&path("api"), locked, Some(&api().await), Some(&overrides));
        let error = error.unwrap_err().to_string();
        assert!(error.contains("another URL"), "{error}");

        // `other/core` follows `api/core`, so that is what an update of it moves.
        assert_eq!(
            tree.input(&path("other/core")).unwrap().path,
            path("api/core")
        );
        assert!(tree.input(&path("api/nope")).is_err());
    }

    #[test]
    fn the_directory_of_a_flake_has_one_form() {
        for (dir, expected) in [
            ("./sub/", "sub"),
            (".", ""),
            ("a//b/../c", "a/c"),
            ("../x", "../x"),
        ] {
            let original = Attrs::from_iter([("dir".to_owned(), dir.into())]);
            assert_eq!(flake_dir(&original, "https://shelter.example"), expected);
        }
    }

    #[test]
    fn reads_what_flake_nix_says_about_inputs() {
        let read = declarations(
            r#"{
              inputs = {
                a = { type = "github"; owner = "o"; repo = "r"; inputs.b.inputs.c.follows = "d/e"; };
                d.url = "github:o/d/main?dir=sub";
                f.follows = "";
                g = { url = ./g; flake = false; };
                h.url = "h/stable";
              };
              inputs.a.inputs.x.url = "git+https://example.com/x?ref=dev";
              outputs = { self, a, i, ... }: { };
            }"#,
        )
        .unwrap();
        let names: Vec<_> = read.keys().map(String::as_str).collect();
        assert_eq!(names, ["a", "d", "f", "g", "h", "i"]);
        let attrs = |pairs: &[(&str, &str)]| {
            let pairs = pairs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).into()));
            Some(Reference::Attrs(pairs.collect()))
        };
        let a = &read["a"];
        assert_eq!(
            a.reference,
            attrs(&[("type", "github"), ("owner", "o"), ("repo", "r")])
        );
        assert_eq!(a.inputs["b"].inputs["c"].follows, Some(path("d/e")));
        assert_eq!(
            a.inputs["x"].reference,
            attrs(&[
                ("type", "git"),
                ("url", "https://example.com/x"),
                ("ref", "dev")
            ])
        );
        assert_eq!(
            read["d"].reference,
            attrs(&[
                ("type", "github"),
                ("owner", "o"),
                ("repo", "d"),
                ("ref", "main"),
                ("dir", "sub")
            ])
        );
        assert_eq!(read["f"].follows, Some(Vec::new()));
        assert_eq!(read["g"].reference, Some(Reference::Part("./g".into())));
        assert!(read["g"].no_flake);
        assert_eq!(
            read["h"].reference,
            attrs(&[("type", "indirect"), ("id", "h"), ("ref", "stable")])
        );
        assert_eq!(read["i"], Declared::default());

        for computed in [
            "{ inputs = f; outputs = _: { }; }",
            "{ inputs.a.url = \"${x}\"; outputs = _: { }; }",
            "{ inputs.a.inputs.b.follows = c; outputs = _: { }; }",
            "x: { }",
        ] {
            assert!(declarations(computed).is_err(), "{computed}");
        }
        let deep = format!(
            "{{ inputs.a{}.follows = \"b\"; }}",
            ".inputs.a".repeat(50_000)
        );
        assert!(declarations(&deep).is_err());
    }

    /// Refuses `lock` at once, without taking much memory for it.
    fn refused(lock: &str, why: &str) {
        assert!(lock.len() <= MAX_FILE, "{}", lock.len());
        let started = std::time::Instant::now();
        let error = LockTree::parse(lock).unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
    }

    /// A file whose root has `count` inputs that all are the node `n`, which is `shared`.
    fn wide(count: usize, shared: &str) -> String {
        let inputs: Vec<String> = (0..count).map(|at| format!(r#""a{at}":"n""#)).collect();
        format!(
            r#"{{"version":7,"root":"r","nodes":{{"r":{{"inputs":{{{}}}}},"n":{shared}}}}}"#,
            inputs.join(",")
        )
    }

    #[test]
    fn a_shared_input_counts_for_each_that_leads_to_it() {
        let node = |inputs: &str, attr: &str| {
            format!(
                r#"{{"inputs":{{{inputs}}},"original":{{"type":"x"}},"locked":{{"type":"{attr}"}}}}"#
            )
        };
        // A path as long as the file.
        let long = format!(r#""x":[{}""]"#, r#""","#.repeat(650_000));
        refused(&wide(10_000, &node(&long, "x")), "more than 64 names");
        // Names and attributes as long as the file.
        let name = "x".repeat(1_500_000);
        refused(
            &wide(10_000, &node(&format!(r#""x":["{name}"]"#), "x")),
            "bytes",
        );
        refused(
            &wide(10_000, &node(&format!(r#""{name}":[]"#), "x")),
            "bytes",
        );
        refused(&wide(10_000, &node("", &name)), "take more than");
        // The longest path that is allowed.
        let path = vec![format!("{:?}", "x".repeat(256)); 64].join(",");
        refused(
            &wide(10_000, &node(&format!(r#""x":[{path}]"#), "x")),
            "take more than",
        );
        // Many inputs in many inputs.
        let inputs: Vec<String> = (0..150).map(|at| format!(r#""b{at}":[{path}]"#)).collect();
        let shared = node(&inputs[..100].join(","), "x");
        refused(&wide(190, &shared), "take more than");

        // Few of them are fine, and are written for each.
        let tree = LockTree::parse(&wide(100, &node(r#""x":["a0"]"#, "x"))).unwrap();
        assert_eq!(tree.count(), 100);
        assert_eq!(tree.inputs(1_000, |_| true).len(), 100);
        let again = LockTree::parse(&tree.text().unwrap()).unwrap();
        assert_eq!(again.count(), 100);
    }

    #[tokio::test]
    async fn an_update_cannot_grow_a_file_without_end() {
        // Each input of the new commit is small, and 1.9 MB with all its copies.
        let shared =
            r#"{"original":{"type":"github","owner":"o","repo":"r"},"locked":{"type":"x"}}"#;
        let count = 15_000;
        let nix: String = (0..count)
            .map(|at| format!("  inputs.a{at}.url = \"github:o/r\";\n"))
            .collect();
        let files: BTreeMap<String, String> = [
            (
                "flake.nix".to_owned(),
                format!("{{\n{nix}  outputs = _: {{ }};\n}}\n"),
            ),
            ("flake.lock".to_owned(), wide(count, shared)),
        ]
        .into();
        let started = std::time::Instant::now();
        let flake = FlakeSource::load(&FlakeFiles::Known(&files), "")
            .await
            .unwrap();
        let mut tree = LockTree::parse(fixture!("web.before.lock")).unwrap();
        let locked = tree.input(&path("api")).unwrap().locked.clone();
        let mut done = Ok(());
        for _ in 0..20 {
            done = tree.relock(&path("api"), locked.clone(), Some(&flake), None);
            if done.is_err() {
                break;
            }
        }
        let error = done.unwrap_err().to_string();
        assert!(
            error.contains("take more than") || error.contains("too many"),
            "{error}"
        );
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
    }

    #[test]
    fn deep_values_do_not_grow_without_end_when_they_are_written() {
        let deep = format!(
            "{}{}0{}",
            "[".repeat(120),
            "0,".repeat(900_000),
            "]".repeat(120)
        );
        let started = std::time::Instant::now();
        let error = pretty(&serde_json::from_str(&deep).unwrap()).unwrap_err();
        assert!(error.to_string().contains("larger than"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn long_paths_in_flake_nix_are_refused() {
        let started = std::time::Instant::now();
        let refuse = |text: String, why: &str| {
            let error = declarations(&text).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        };
        // Quoted, so that the names are no run of characters that is too long to read.
        let long = |pair: &str| format!("{{ inputs.a{}.url = \"x\"; }}", pair.repeat(130_000));
        refuse(long(r#"."inputs"."a""#), "inputs deep");
        refuse(long(r#"."a""#), "no attribute set");
        let name = "x".repeat(1_000_000);
        refuse(format!("{{ inputs.\"{name}\".url = \"x\"; }}"), "bytes");
        let many = "a/".repeat(1_000);
        refuse(
            format!("{{ inputs.a.follows = \"{many}\"; }}"),
            "too long a path",
        );
        refuse(
            format!("{{ inputs.a.follows = \"{name}\"; }}"),
            "too long a path",
        );
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
    }

    #[test]
    fn reading_a_lock_file_is_bounded() {
        let node = |inputs: String| {
            format!(
                r#"{{"inputs":{{{inputs}}},"original":{{"type":"x"}},"locked":{{"type":"x"}}}}"#
            )
        };
        // Each input has the next one twice, which makes 2^40 of them.
        let shared: Vec<String> = (0..40)
            .map(|at| {
                format!(
                    r#""n{at}":{}"#,
                    node(format!(r#""a":"n{0}","b":"n{0}""#, at + 1))
                )
            })
            .chain([format!(r#""n40":{}"#, node(String::new()))])
            .collect();
        let lock = |nodes: &str| format!(r#"{{"version":7,"root":"n0","nodes":{{{nodes}}}}}"#);
        let error = LockTree::parse(&lock(&shared.join(",")))
            .unwrap_err()
            .to_string();
        assert!(error.contains("inputs"), "{error}");
        // An input that is its own.
        let own = node(r#""a":"n1""#.into());
        let error = LockTree::parse(&lock(&format!(r#""n0":{own},"n1":{own}"#))).unwrap_err();
        assert!(error.to_string().contains("deep"), "{error}");
        // Inputs that follow each other.
        let cycle = lock(r#""n0":{"inputs":{"a":["b"],"b":["a"]}}"#);
        let tree = LockTree::parse(&cycle).unwrap();
        assert!(tree.input(&path("a")).is_err() && tree.text().is_err());
    }
}
