//! Object planning: which objects must a sender transmit for a set of
//! commits, in which order, and against which delta base?
//!
//! The planner implements the "parent-relative closure" rule of the
//! protocol (see `docs/protocol/specification.md` §6.1):
//!
//! * Commits are added in topological order (parents first). For each
//!   commit, every root-tree term and then every extra tree is compared
//!   against the *base roots*, the root-tree terms of the commit's parents
//!   and hint commits. The receiver has every object reachable from a base
//!   root, because it either already had that parent or hint (and therefore
//!   its whole closure) or received it earlier in the same transfer.
//! * Subtrees, files and symlinks whose IDs appear at the same path in a
//!   base tree are skipped.
//! * Moved and renamed content is skipped too. An entry with no value of
//!   the same kind at its path in any base tree is looked up among the
//!   commit's *move sources*, which are the objects of the base trees that
//!   are not at the same path in the new trees, including everything below
//!   removed trees. Objects match by kind and ID. The sources are collected
//!   at most once per commit, on the first such lookup, and the expansion
//!   of removed trees stops after `MOVE_SOURCE_TREE_READS` tree reads.
//! * Everything else is emitted in dependency order: files and symlinks,
//!   then the tree containing them (post-order), then the commit.
//! * The suggested delta base for a file or tree is the object at the same
//!   path in the first base tree that has one. The delta base for a commit
//!   is its first parent, unless that is the root commit. By the argument
//!   above both are always available on the receiving side.
//!
//! The same planner is used by the client to build push packs, by the
//! server to build fetch packs, and by the server to verify that a push is
//! closed (every planned object must exist).
//!
//! # Limits
//!
//! The walk keeps its state on the heap, so how deep a tree nests never
//! matters to the stack. A sender and a server that checks a push also
//! refuse trees that nest deeper than [`MAX_TREE_DEPTH`] folders or hold a
//! path longer than [`MAX_PATH_BYTES`] ([`Planner::with_push_limits`]). The
//! walk reads only the new trees, and finds most violations in them:
//!
//! * What a base tree has at the same path is not checked again.
//! * A tree that is skipped at another place than the one it was checked at
//!   (moved, or planned before) is measured only if it has less room now,
//!   which reads the trees below it, each at most once per planner.
//!
//! They refuse commits with more than [`MAX_PARENTS`] parents or
//! [`MAX_CONFLICT_SIDES`] conflict sides too ([`check_commit`]), before the
//! walk reads the parents and trees.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use thiserror::Error;

use crate::git::git_name_cmp;
use crate::git::is_tree_entry;
use crate::ids::ObjectKind;
use crate::ids::is_valid_term_count;
use crate::pb;
use crate::pb::tree_entry::Value;

/// The most entries that a folder of a new tree and the folders around it have together. The walk
/// holds them all.
pub const MAX_OPEN_ENTRIES: usize = 2_000_000;

/// The most entries of the base trees that the walk holds at once. It leaves out the base trees
/// that don't fit, the last parents and hints first: then it plans again what only those have, which
/// the receiver may ignore.
const MAX_BASE_ENTRIES: usize = 1_000_000;

/// The most move sources of a commit. Content that moved from others is planned again.
const MAX_MOVE_SOURCES: usize = 1_000_000;

#[derive(Debug, Error)]
pub enum WalkError {
    #[error("{kind} {id} not found")]
    NotFound { kind: ObjectKind, id: String },
    #[error("malformed {kind} {id}: {message}")]
    Malformed {
        kind: ObjectKind,
        id: String,
        message: String,
    },
    /// The source lacks a file or symlink that a new tree refers to.
    #[error("{kind} {id} (at {path}) is missing")]
    Missing {
        kind: ObjectKind,
        id: String,
        path: String,
    },
    #[error("the folder {} is nested more than {MAX_TREE_DEPTH} folders deep", shorten(.path))]
    TooDeep { path: String },
    #[error(
        "the folder {} and those around it have more than {MAX_OPEN_ENTRIES} entries together",
        shorten(.path)
    )]
    TooManyEntries { path: String },
    #[error("the path {} is longer than {MAX_PATH_BYTES} bytes", shorten(.path))]
    PathTooLong { path: String },
    #[error("{parents} parents are more than the {MAX_PARENTS} allowed")]
    TooManyParents { parents: usize },
    #[error("a conflict of {sides} sides has more than the {MAX_CONFLICT_SIDES} allowed")]
    TooManySides { sides: usize },
    #[error("{labels} conflict labels for {trees} root trees")]
    TooManyLabels { labels: usize, trees: usize },
    #[error(transparent)]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

/// `path` for a message, with its middle left out if it is long.
fn shorten(path: &str) -> String {
    const KEPT: usize = 120;
    if path.len() <= 3 * KEPT {
        return path.to_owned();
    }
    let start = path.floor_char_boundary(KEPT);
    let end = path.ceil_char_boundary(path.len() - KEPT);
    format!("{}…{}", &path[..start], &path[end..])
}

impl WalkError {
    pub fn not_found(kind: ObjectKind, id: &[u8]) -> Self {
        Self::NotFound {
            kind,
            id: hex::encode(id),
        }
    }

    pub fn other(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Other(err.into())
    }
}

/// Folders that may be nested in each other in a commit: `a/b/f` is a file in
/// two. More than any file system or client can check out needs: macOS allows
/// paths of 1,024 bytes, and Git built with MSVC reads 512 levels.
pub const MAX_TREE_DEPTH: u32 = 512;

/// Bytes of the longest path in a commit: `PATH_MAX` on Linux.
pub const MAX_PATH_BYTES: u32 = 4096;

/// Parents of a commit, where one that is named twice counts twice. The work
/// of a merge grows with the square of their number: with 1,000 it takes well
/// under a second, with 10,000 many. The largest merge in the Linux kernel has
/// 66.
pub const MAX_PARENTS: usize = 1000;

/// Sides of a conflicted commit, whose root tree has a term for each and one
/// between each two. As many as a merge of [`MAX_PARENTS`] commits without
/// conflicts can have, and their number costs the same.
pub const MAX_CONFLICT_SIDES: usize = MAX_PARENTS;

/// Refuses a commit with more than [`MAX_PARENTS`] parents or
/// [`MAX_CONFLICT_SIDES`] sides, and what [`check_labels`] does.
pub fn check_commit(commit: &pb::Commit) -> Result<(), WalkError> {
    let parents = commit.parents.len();
    if parents > MAX_PARENTS {
        return Err(WalkError::TooManyParents { parents });
    }
    let sides = commit.root_tree.len().div_ceil(2);
    if sides > MAX_CONFLICT_SIDES {
        return Err(WalkError::TooManySides { sides });
    }
    check_labels(commit)
}

/// Refuses a commit with more labels than its root tree has terms. jj ignores labels that are all
/// empty, whatever their number, but never writes them, and each takes far more memory than the byte
/// or two that it has in the commit.
pub fn check_labels(commit: &pb::Commit) -> Result<(), WalkError> {
    let (labels, trees) = (commit.conflict_labels.len(), commit.root_tree.len());
    if labels > trees {
        return Err(WalkError::TooManyLabels { labels, trees });
    }
    Ok(())
}

/// What fits below a folder: how many more levels of folders, and how many
/// more bytes of path. Also what a tree needs below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Room {
    folders: u32,
    bytes: u32,
}

impl Room {
    /// The room in the root of a commit.
    const ROOT: Self = Self {
        folders: MAX_TREE_DEPTH,
        bytes: MAX_PATH_BYTES,
    };

    /// The room of a tree that was not checked against [`Room::ROOT`].
    const UNKNOWN: Self = Self {
        folders: u32::MAX,
        bytes: u32::MAX,
    };

    /// What an empty tree needs.
    const NONE: Self = Self {
        folders: 0,
        bytes: 0,
    };

    /// The room in the folder `name` of a folder with this room.
    fn below(self, name: &str) -> Self {
        Self {
            folders: self.folders.saturating_sub(1),
            bytes: self.bytes.saturating_sub(name_len(name).saturating_add(1)),
        }
    }

    fn covers(self, need: Self) -> bool {
        self.folders >= need.folders && self.bytes >= need.bytes
    }

    /// Adds the need of the entry `name`, which is a folder that needs
    /// `below` if that is set.
    fn add_need(&mut self, name: &str, below: Option<Self>) {
        let mut bytes = name_len(name);
        if let Some(below) = below {
            self.folders = self.folders.max(below.folders.saturating_add(1));
            if below.bytes > 0 {
                bytes = bytes.saturating_add(1).saturating_add(below.bytes);
            }
        }
        self.bytes = self.bytes.max(bytes);
    }
}

fn name_len(name: &str) -> u32 {
    u32::try_from(name.len()).unwrap_or(u32::MAX)
}

/// The folders at the top of the Git tree of a conflicted commit that hold the
/// terms of the conflict, each a whole root tree.
const CONFLICT_TERM_PREFIX: &str = ".jjconflict-";

/// Read access to decoded commits and trees.
#[async_trait]
pub trait ObjectSource: Send + Sync {
    async fn commit(&self, id: &Bytes) -> Result<Arc<pb::Commit>, WalkError>;

    async fn tree(&self, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError>;

    /// False if the source knows that it lacks the file or symlink `id`,
    /// which ends the walk with [`WalkError::Missing`].
    fn has_blob(&self, _kind: ObjectKind, _id: &Bytes) -> bool {
        true
    }
}

/// One object the sender has to transmit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanItem {
    pub kind: ObjectKind,
    pub id: Bytes,
    /// Suggested delta base: an object of the same kind that the receiver is
    /// guaranteed to have.
    pub base: Option<Bytes>,
}

/// Builds a [`PlanItem`] list for a sequence of commits.
pub struct Planner<'a, S: ?Sized> {
    source: &'a S,
    root_commit_id: Bytes,
    empty_tree_id: Bytes,
    /// Whether [`MAX_TREE_DEPTH`], [`MAX_PATH_BYTES`] and [`check_commit`]
    /// apply.
    limited: bool,
    /// The objects planned so far. A tree has the room of the place it was
    /// walked at, so it fits wherever there is as much.
    emitted: HashMap<(ObjectKind, Bytes), Room>,
    /// What the trees need that [`Planner::need`] measured.
    needs: HashMap<Bytes, Room>,
    /// Root trees the receiver has (with their closure) while planning the
    /// current commit: its parents' and hints' root-tree terms. A tree with
    /// one of these IDs is skipped at any path, which keeps the
    /// `.jjconflict-*` subtrees of an extra tree from being re-sent.
    known_roots: Roots,
    /// The trees of `known_roots`, read on first use: every new root of the
    /// commit is compared with all of them.
    known_trees: Option<BaseTrees>,
    /// Root-tree terms and extra trees of the current commit.
    new_roots: Roots,
    /// Move sources of the current commit, built on first use.
    moves: Option<MoveSources>,
    items: Vec<PlanItem>,
}

/// The trees at one path of the base roots, without the empty one.
type BaseTrees = Arc<[Arc<pb::Tree>]>;

fn entries(trees: &BaseTrees) -> usize {
    trees.iter().map(|tree| tree.entries.len()).sum()
}

/// From how many base trees on the walk collects [`InBases`] first: a lookup of each entry in each
/// of them takes longer than one pass over all, as most of their entries are the same.
const MANY_BASES: usize = 16;

/// What the base trees have of the same kind at the name of one entry.
#[derive(Clone, Default)]
struct InBases {
    /// The first file.
    file: Option<Bytes>,
    /// A symlink.
    symlink: bool,
    /// The same file or symlink.
    same: bool,
    /// The subtrees, without repeats that follow each other.
    trees: Vec<Bytes>,
}

impl InBases {
    fn all(tree: &pb::Tree, base_trees: &BaseTrees) -> Option<Vec<Self>> {
        if base_trees.len() < MANY_BASES {
            return None;
        }
        let mut found = vec![Self::default(); tree.entries.len()];
        for_each_new_entry(base_trees, |base| {
            let Some(index) = find_index(tree, &base.name, is_tree_entry(base)) else {
                return;
            };
            let found = &mut found[index];
            match (&tree.entries[index].value, &base.value) {
                (Some(Value::File(file)), Some(Value::File(base))) => {
                    found.same |= file.id == base.id;
                    found.file.get_or_insert_with(|| base.id.clone());
                }
                (Some(Value::SymlinkId(id)), Some(Value::SymlinkId(base))) => {
                    found.same |= id == base;
                    found.symlink = true;
                }
                (Some(Value::TreeId(_)), Some(Value::TreeId(base))) => {
                    found.trees.push(base.clone());
                }
                _ => {}
            }
        });
        Some(found)
    }
}

/// Visits the entries of `trees`, except those that the tree before has too.
fn for_each_new_entry<'t>(trees: &'t [Arc<pb::Tree>], mut visit: impl FnMut(&'t pb::TreeEntry)) {
    let mut before: &[pb::TreeEntry] = &[];
    for tree in trees {
        let mut rest = before.iter().peekable();
        for entry in &tree.entries {
            while let Some(old) = rest.peek() {
                if *old == entry {
                    break;
                }
                let order = git_name_cmp(
                    old.name.as_bytes(),
                    is_tree_entry(old),
                    entry.name.as_bytes(),
                    is_tree_entry(entry),
                );
                if order != std::cmp::Ordering::Less {
                    break;
                }
                rest.next();
            }
            if rest.next_if(|old| *old == entry).is_none() {
                visit(entry);
            }
        }
        before = &tree.entries;
    }
}

/// Tree reads spent per commit on expanding removed trees into
/// [`MoveSources`].
const MOVE_SOURCE_TREE_READS: usize = 4096;

/// Objects of the base trees that are not at the same path in the new
/// trees: what a move or rename takes its content from. The receiver has
/// all of them, so a pure add with one of these kinds and IDs is skipped.
struct MoveSources {
    /// Each with the room of its folder; for a tree, the room in it.
    objects: HashMap<(ObjectKind, Bytes), Room>,
    /// Removed trees whose entries are not in `objects` yet, with the room in
    /// them.
    unexpanded: Vec<(Bytes, Room)>,
    reads_left: usize,
}

impl MoveSources {
    /// Adds the base-tree entry `name` of a folder with `room` that is not at
    /// its path in the new tree.
    fn add(&mut self, name: &str, value: &Value, room: Room) {
        if self.objects.len() >= MAX_MOVE_SOURCES {
            return;
        }
        let (key, room) = match value {
            Value::TreeId(id) => ((ObjectKind::Tree, id.clone()), room.below(name)),
            Value::File(file) => ((ObjectKind::File, file.id.clone()), room),
            Value::SymlinkId(id) => ((ObjectKind::Symlink, id.clone()), room),
            Value::SubmoduleId(_) => return,
        };
        if let Entry::Vacant(entry) = self.objects.entry(key) {
            if entry.key().0 == ObjectKind::Tree {
                self.unexpanded.push((entry.key().1.clone(), room));
            }
            entry.insert(room);
        }
    }

    /// The room that the move source `key` has, or `None` if it isn't one.
    /// Expands removed trees only until it is found or the read budget runs
    /// out.
    async fn find<S: ObjectSource + ?Sized>(
        &mut self,
        source: &S,
        empty_tree_id: &Bytes,
        key: (ObjectKind, Bytes),
    ) -> Result<Option<Room>, WalkError> {
        loop {
            if let Some(room) = self.objects.get(&key) {
                return Ok(Some(*room));
            }
            if self.reads_left == 0 {
                return Ok(None);
            }
            let Some((tree_id, room)) = self.unexpanded.pop() else {
                return Ok(None);
            };
            if tree_id == *empty_tree_id {
                continue;
            }
            self.reads_left -= 1;
            let tree = source.tree(&tree_id).await?;
            for entry in &tree.entries {
                if let Some(value) = &entry.value {
                    self.add(&entry.name, value, room);
                }
            }
        }
    }
}

/// A tree being walked.
struct Frame {
    id: Bytes,
    tree: Arc<pb::Tree>,
    /// Its delta base: the first of `base_trees`.
    base: Option<Bytes>,
    base_trees: BaseTrees,
    /// What the base trees have for each entry, if they are many.
    in_bases: Option<Vec<InBases>>,
    room: Room,
    /// Whether it is the Git tree of a conflicted commit.
    conflict: bool,
    /// Index of the entry to look at next.
    next: usize,
}

impl Frame {
    /// The entries of its tree, and those of its base trees.
    fn entries(&self) -> (usize, usize) {
        (self.tree.entries.len(), entries(&self.base_trees))
    }

    /// The room in its folder `name`.
    fn room_below(&self, name: &str) -> Room {
        if self.conflict && name.starts_with(CONFLICT_TERM_PREFIX) {
            return Room::ROOT;
        }
        self.room.below(name)
    }

    /// Whether a base has something at the path of its entry `name`.
    fn base_has(&self, name: &str) -> bool {
        self.base_trees
            .iter()
            .any(|tree| find_entry(tree, name).is_some())
    }
}

/// A tree whose need is being measured.
struct Measure {
    id: Bytes,
    tree: Arc<pb::Tree>,
    /// Index of the entry to add next.
    next: usize,
    /// What the entries before it need.
    need: Room,
}

impl Measure {
    async fn new<S: ObjectSource + ?Sized>(source: &S, id: &Bytes) -> Result<Self, WalkError> {
        Ok(Self {
            id: id.clone(),
            tree: source.tree(id).await?,
            next: 0,
            need: Room::NONE,
        })
    }
}

/// The path of the entry that `frame` looks at, whose parents are `above`.
fn entry_path(above: &[Frame], frame: &Frame) -> String {
    let names: Vec<&str> = above
        .iter()
        .chain([frame])
        .map(|frame| frame.tree.entries[frame.next - 1].name.as_str())
        .collect();
    names.join("/")
}

/// A subtree to walk next.
struct Child {
    id: Bytes,
    bases: Vec<Bytes>,
    room: Room,
}

impl<'a, S: ObjectSource + ?Sized> Planner<'a, S> {
    pub fn new(source: &'a S, root_commit_id: Bytes, empty_tree_id: Bytes) -> Self {
        Self {
            source,
            root_commit_id,
            empty_tree_id,
            limited: false,
            emitted: HashMap::new(),
            needs: HashMap::new(),
            known_roots: Roots::default(),
            known_trees: None,
            new_roots: Roots::default(),
            moves: None,
            items: Vec::new(),
        }
    }

    /// Refuses commits that add a folder deeper than [`MAX_TREE_DEPTH`] or a
    /// path longer than [`MAX_PATH_BYTES`], or that [`check_commit`] refuses.
    pub fn with_push_limits(mut self) -> Self {
        self.limited = true;
        self
    }

    /// Plans the objects for `commit_id`. Its parents must either be present
    /// on the receiver or have been added before.
    pub async fn add_commit(&mut self, commit_id: &Bytes) -> Result<(), WalkError> {
        self.add_commit_with_hints(commit_id, &[]).await
    }

    /// Like [`Planner::add_commit`], with *hints*: commits the receiver is
    /// known to have (with their closure) whose trees are likely similar,
    /// typically earlier versions of the same change. Their root trees are
    /// used as additional bases after the parents' trees, so rewriting a
    /// commit (amend, describe, rebase) doesn't re-send unchanged content.
    pub async fn add_commit_with_hints(
        &mut self,
        commit_id: &Bytes,
        hints: &[Bytes],
    ) -> Result<(), WalkError> {
        if *commit_id == self.root_commit_id
            || self
                .emitted
                .contains_key(&(ObjectKind::Commit, commit_id.clone()))
        {
            return Ok(());
        }
        let commit = self.source.commit(commit_id).await?;
        if self.limited {
            check_commit(&commit)?;
        }
        if !is_valid_term_count(commit.root_tree.len()) {
            return Err(WalkError::Malformed {
                kind: ObjectKind::Commit,
                id: hex::encode(commit_id),
                message: format!("root tree has {} terms", commit.root_tree.len()),
            });
        }
        self.known_roots.clear();
        self.known_trees = None;
        for parent_id in &commit.parents {
            if *parent_id == self.root_commit_id {
                continue;
            }
            let parent = self.source.commit(parent_id).await?;
            self.known_roots.extend(&parent.root_tree);
        }
        for hint in hints {
            if *hint == self.root_commit_id || hint == commit_id {
                continue;
            }
            let hinted = self.source.commit(hint).await?;
            self.known_roots.extend(&hinted.root_tree);
        }
        self.new_roots.clear();
        self.new_roots.extend(&commit.root_tree);
        let terms = self.new_roots.ids.len();
        self.new_roots.extend(&commit.extra_trees);
        self.moves = None;
        for index in 0..self.new_roots.ids.len() {
            let root = self.new_roots.ids[index].clone();
            self.walk_root(root, index >= terms).await?;
        }
        let base = commit
            .parents
            .first()
            .filter(|parent| **parent != self.root_commit_id)
            .cloned();
        self.emit(ObjectKind::Commit, commit_id.clone(), Room::ROOT, base);
        Ok(())
    }

    /// True if the receiver has the tree `id` by the closure of the current
    /// commit's bases: it is empty, unchanged against a base, or a known
    /// root.
    fn base_has_tree(&self, id: &Bytes, bases: &[Bytes]) -> bool {
        *id == self.empty_tree_id || bases.contains(id) || self.known_roots.contains(id)
    }

    /// The room that the object had as a move source of the current commit,
    /// or `None` if it isn't one. Builds the sources on first use.
    async fn move_source(
        &mut self,
        kind: ObjectKind,
        id: &Bytes,
    ) -> Result<Option<Room>, WalkError> {
        if self.known_roots.ids.is_empty() {
            return Ok(None);
        }
        let moves = match self.moves.take() {
            Some(moves) => moves,
            None => self.find_move_sources().await?,
        };
        self.moves
            .insert(moves)
            .find(self.source, &self.empty_tree_id, (kind, id.clone()))
            .await
    }

    /// Diffs the new trees of the current commit against its base roots and
    /// collects every base-tree entry that is not at the same path in the
    /// new tree. It descends only into new trees that differ from every base
    /// tree at their path. Trees already planned are diffed too, because the
    /// main walk may have planned them earlier in this commit. Removed trees
    /// are collected unexpanded.
    async fn find_move_sources(&mut self) -> Result<MoveSources, WalkError> {
        let mut moves = MoveSources {
            objects: HashMap::new(),
            unexpanded: Vec::new(),
            reads_left: MOVE_SOURCE_TREE_READS,
        };
        let known_trees = self.known_trees().await?;
        let mut visited: HashSet<Bytes> = HashSet::new();
        // `None` for a root, whose bases are the known roots.
        let mut stack: Vec<(Bytes, Option<Vec<Bytes>>, Room)> = self
            .new_roots
            .ids
            .iter()
            .map(|root| (root.clone(), None, Room::ROOT))
            .collect();
        while let Some((id, bases, room)) = stack.pop() {
            if self.base_has_tree(&id, bases.as_deref().unwrap_or_default())
                || !visited.insert(id.clone())
            {
                continue;
            }
            let tree = self.source.tree(&id).await?;
            let base_trees = match bases {
                Some(bases) => self.base_trees(&bases, MAX_BASE_ENTRIES).await?,
                None => known_trees.clone(),
            };
            for_each_new_entry(&base_trees, |base_entry| {
                let Some(base_value) = &base_entry.value else {
                    return;
                };
                let new_value = find_entry(&tree, &base_entry.name).and_then(|e| e.value.as_ref());
                let moved = match (base_value, new_value) {
                    (_, None) => true,
                    (Value::TreeId(_), Some(Value::TreeId(_))) => false,
                    (Value::File(old), Some(Value::File(new))) => old.id != new.id,
                    (Value::SymlinkId(old), Some(Value::SymlinkId(new))) => old != new,
                    (Value::SubmoduleId(_), _) => false,
                    _ => true,
                };
                if moved {
                    moves.add(&base_entry.name, base_value, room);
                }
            });
            for entry in &tree.entries {
                if let Some(Value::TreeId(tree_id)) = &entry.value {
                    stack.push((
                        tree_id.clone(),
                        Some(subtrees_named(&base_trees, &entry.name)),
                        room.below(&entry.name),
                    ));
                }
            }
        }
        Ok(moves)
    }

    /// The trees of the known roots.
    async fn known_trees(&mut self) -> Result<BaseTrees, WalkError> {
        if let Some(trees) = &self.known_trees {
            return Ok(trees.clone());
        }
        let trees = self
            .base_trees(&self.known_roots.ids, MAX_BASE_ENTRIES)
            .await?;
        Ok(self.known_trees.insert(trees).clone())
    }

    /// Reads the trees `bases`, each once, except the empty one, up to the first that has more
    /// entries than are left of `room`. Many parents often share a few
    /// trees, and what the walk keeps of them ([`InBases`]) grows with each tree.
    async fn base_trees(&self, bases: &[Bytes], mut room: usize) -> Result<BaseTrees, WalkError> {
        let mut trees = Vec::new();
        let mut seen = HashSet::new();
        for base in bases {
            if *base != self.empty_tree_id && seen.insert(base) {
                let tree = self.source.tree(base).await?;
                let Some(left) = room.checked_sub(tree.entries.len()) else {
                    break;
                };
                room = left;
                trees.push(tree);
            }
        }
        Ok(trees.into())
    }

    /// Plans the new objects of the root tree or extra tree `id` of the
    /// current commit. `conflict`: it is the Git tree of a conflicted commit.
    async fn walk_root(&mut self, id: Bytes, conflict: bool) -> Result<(), WalkError> {
        if self.base_has_tree(&id, &[]) {
            return Ok(());
        }
        if let Some(fits) = self.emitted.get(&(ObjectKind::Tree, id.clone())) {
            // The Git tree of an earlier conflict may be too deep for a commit without one.
            if self.limited
                && !conflict
                && !Room::ROOT.covers(*fits)
                && !Room::ROOT.covers(self.need(&id).await?)
            {
                return Err(self.misfit(String::new(), id, Room::ROOT).await);
            }
            return Ok(());
        }
        let mut above: Vec<Frame> = Vec::new();
        let tree = self.source.tree(&id).await?;
        let base_trees = self.known_trees().await?;
        let mut frame = Frame {
            in_bases: InBases::all(&tree, &base_trees),
            tree,
            base: self.first_base(&self.known_roots.ids),
            base_trees,
            id,
            room: Room::ROOT,
            conflict,
            next: 0,
        };
        let (mut open, mut open_bases) = frame.entries();
        loop {
            if let Some(child) = self.walk_entries(&above, &mut frame).await? {
                let room = MAX_BASE_ENTRIES.saturating_sub(open_bases);
                let child = self.open(child, room).await?;
                let (entries, bases) = child.entries();
                open += entries;
                open_bases += bases;
                if self.limited && open > MAX_OPEN_ENTRIES {
                    let path = entry_path(&above, &frame);
                    return Err(WalkError::TooManyEntries { path });
                }
                above.push(std::mem::replace(&mut frame, child));
                continue;
            }
            let room = match frame.conflict {
                true => Room::UNKNOWN,
                false => frame.room,
            };
            let (entries, bases) = frame.entries();
            open -= entries;
            open_bases -= bases;
            self.emit(ObjectKind::Tree, frame.id, room, frame.base);
            match above.pop() {
                Some(parent) => frame = parent,
                None => return Ok(()),
            }
        }
    }

    /// Reads `child`, and base trees of at most `room` entries.
    async fn open(&self, child: Child, room: usize) -> Result<Frame, WalkError> {
        let tree = self.source.tree(&child.id).await?;
        let base_trees = self.base_trees(&child.bases, room).await?;
        Ok(Frame {
            in_bases: InBases::all(&tree, &base_trees),
            tree,
            base: self.first_base(&child.bases),
            base_trees,
            id: child.id,
            room: child.room,
            conflict: false,
            next: 0,
        })
    }

    /// The delta base of a tree with the base trees `bases`.
    fn first_base(&self, bases: &[Bytes]) -> Option<Bytes> {
        bases
            .iter()
            .find(|base| **base != self.empty_tree_id)
            .cloned()
    }

    /// Plans the files and symlinks of `frame`, whose parents are `above`, up
    /// to its next new subtree, which it returns; `None` at the end.
    async fn walk_entries(
        &mut self,
        above: &[Frame],
        frame: &mut Frame,
    ) -> Result<Option<Child>, WalkError> {
        let tree = frame.tree.clone();
        while let Some(entry) = tree.entries.get(frame.next) {
            let in_bases =
                (frame.in_bases.as_mut()).map(|all| std::mem::take(&mut all[frame.next]));
            frame.next += 1;
            let name = &entry.name;
            let Some(value) = &entry.value else {
                return Err(WalkError::Malformed {
                    kind: ObjectKind::Tree,
                    id: hex::encode(&frame.id),
                    message: format!("entry {name:?} has no value"),
                });
            };
            if self.limited && name_len(name) > frame.room.bytes && !frame.base_has(name) {
                return Err(WalkError::PathTooLong {
                    path: entry_path(above, frame),
                });
            }
            match value {
                Value::TreeId(id) => {
                    let bases = match in_bases {
                        Some(found) => found.trees,
                        None => subtrees_named(&frame.base_trees, name),
                    };
                    if bases.contains(id) {
                        continue;
                    }
                    let room = frame.room_below(name);
                    if self.limited && frame.room.folders == 0 && bases.is_empty() {
                        return Err(WalkError::TooDeep {
                            path: entry_path(above, frame),
                        });
                    }
                    if *id == self.empty_tree_id {
                        continue;
                    }
                    let fits = if self.known_roots.contains(id) {
                        Some(Room::ROOT)
                    } else if let Some(room) = self.emitted.get(&(ObjectKind::Tree, id.clone())) {
                        Some(*room)
                    } else if bases.is_empty() {
                        self.move_source(ObjectKind::Tree, id).await?
                    } else {
                        None
                    };
                    let Some(fits) = fits else {
                        return Ok(Some(Child {
                            id: id.clone(),
                            bases,
                            room,
                        }));
                    };
                    if self.limited && !room.covers(fits) && !room.covers(self.need(id).await?) {
                        let path = entry_path(above, frame);
                        return Err(self.misfit(path, id.clone(), room).await);
                    }
                }
                Value::File(file) => {
                    let key = (ObjectKind::File, file.id.clone());
                    if self.emitted.contains_key(&key) {
                        continue;
                    }
                    let found = in_bases.unwrap_or_else(|| {
                        let mut found = InBases::default();
                        for base_tree in frame.base_trees.iter() {
                            if let Some(Value::File(base)) = find_value(base_tree, name) {
                                if base.id == file.id {
                                    found.same = true;
                                    break;
                                }
                                found.file.get_or_insert_with(|| base.id.clone());
                            }
                        }
                        found
                    });
                    let base = found.file;
                    if found.same
                        || (base.is_none() && self.move_source(key.0, &key.1).await?.is_some())
                    {
                        continue;
                    }
                    self.emit_blob(above, frame, key, base)?;
                }
                Value::SymlinkId(id) => {
                    let key = (ObjectKind::Symlink, id.clone());
                    if self.emitted.contains_key(&key) {
                        continue;
                    }
                    let found = in_bases.unwrap_or_else(|| {
                        let mut found = InBases::default();
                        for base_tree in frame.base_trees.iter() {
                            if let Some(Value::SymlinkId(base)) = find_value(base_tree, name) {
                                found.symlink = true;
                                found.same |= base == id;
                            }
                        }
                        found
                    });
                    if found.same
                        || (!found.symlink && self.move_source(key.0, &key.1).await?.is_some())
                    {
                        continue;
                    }
                    self.emit_blob(above, frame, key, None)?;
                }
                Value::SubmoduleId(_) => {}
            }
        }
        Ok(None)
    }

    /// What the tree `id` needs below it. Reads every tree in it that was not
    /// measured before.
    async fn need(&mut self, id: &Bytes) -> Result<Room, WalkError> {
        if let Some(need) = self.needs.get(id) {
            return Ok(*need);
        }
        let mut above: Vec<Measure> = Vec::new();
        let mut top = Measure::new(self.source, id).await?;
        let mut open = top.tree.entries.len();
        loop {
            let Some(entry) = top.tree.entries.get(top.next) else {
                open -= top.tree.entries.len();
                self.needs.insert(top.id, top.need);
                match above.pop() {
                    // Its entry of this tree finds the need now.
                    Some(parent) => top = parent,
                    None => return Ok(top.need),
                }
                continue;
            };
            let below = match &entry.value {
                Some(Value::TreeId(id)) if *id == self.empty_tree_id => Some(Room::NONE),
                Some(Value::TreeId(id)) => match self.needs.get(id) {
                    Some(need) => Some(*need),
                    None => {
                        let child = Measure::new(self.source, id).await?;
                        open += child.tree.entries.len();
                        if open > MAX_OPEN_ENTRIES {
                            let path = entry.name.clone();
                            return Err(WalkError::TooManyEntries { path });
                        }
                        above.push(std::mem::replace(&mut top, child));
                        continue;
                    }
                },
                _ => None,
            };
            top.need.add_need(&entry.name, below);
            top.next += 1;
        }
    }

    /// The error for the measured tree `id` at `path`, which needs more than
    /// `room`: names the first entry in it that doesn't fit.
    async fn misfit(&self, mut path: String, mut id: Bytes, mut room: Room) -> WalkError {
        loop {
            let tree = match self.source.tree(&id).await {
                Ok(tree) => tree,
                Err(err) => return err,
            };
            let mut inside = None;
            for entry in &tree.entries {
                let too_long = name_len(&entry.name) > room.bytes;
                let mut too_deep = false;
                if let Some(Value::TreeId(child)) = &entry.value {
                    too_deep = room.folders == 0;
                    let below = room.below(&entry.name);
                    let need = self.needs.get(child).copied().unwrap_or(Room::NONE);
                    if !too_deep && !too_long && !below.covers(need) {
                        inside = Some((entry, child, below));
                        break;
                    }
                }
                if too_deep || too_long {
                    let path = join_path(&path, &entry.name);
                    return match too_deep {
                        true => WalkError::TooDeep { path },
                        false => WalkError::PathTooLong { path },
                    };
                }
            }
            let Some((entry, child, below)) = inside else {
                return WalkError::other(format!("the tree at {path} was measured wrongly"));
            };
            path = join_path(&path, &entry.name);
            (id, room) = (child.clone(), below);
        }
    }

    fn emit_blob(
        &mut self,
        above: &[Frame],
        frame: &Frame,
        (kind, id): (ObjectKind, Bytes),
        base: Option<Bytes>,
    ) -> Result<(), WalkError> {
        if !self.source.has_blob(kind, &id) {
            return Err(WalkError::Missing {
                kind,
                id: hex::encode(&id),
                path: entry_path(above, frame),
            });
        }
        self.emit(kind, id, frame.room, base);
        Ok(())
    }

    fn emit(&mut self, kind: ObjectKind, id: Bytes, room: Room, base: Option<Bytes>) {
        if let Entry::Vacant(entry) = self.emitted.entry((kind, id.clone())) {
            entry.insert(room);
            self.items.push(PlanItem { kind, id, base });
        }
    }

    /// Items planned since the previous call. Objects already returned are
    /// still never planned again.
    pub fn take_items(&mut self) -> Vec<PlanItem> {
        std::mem::take(&mut self.items)
    }

    pub fn items(&self) -> &[PlanItem] {
        &self.items
    }

    pub fn into_items(self) -> Vec<PlanItem> {
        self.items
    }
}

/// IDs of the subtrees named `name` in `trees`.
fn subtrees_named(trees: &[Arc<pb::Tree>], name: &str) -> Vec<Bytes> {
    trees
        .iter()
        .filter_map(|tree| find_entry(tree, name))
        .filter_map(|entry| match &entry.value {
            Some(Value::TreeId(id)) => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// Looks up an entry by name in a Git-ordered tree.
fn find_entry<'t>(tree: &'t pb::Tree, name: &str) -> Option<&'t pb::TreeEntry> {
    find_index(tree, name, false)
        .or_else(|| find_index(tree, name, true))
        .map(|index| &tree.entries[index])
}

/// The index of the entry `name` of a Git-ordered tree: of a tree, which sorts as `name/`, or of
/// anything else.
fn find_index(tree: &pb::Tree, name: &str, as_tree: bool) -> Option<usize> {
    if name.contains('/') {
        return None;
    }
    tree.entries
        .binary_search_by(|entry| {
            git_name_cmp(
                entry.name.as_bytes(),
                is_tree_entry(entry),
                name.as_bytes(),
                as_tree,
            )
        })
        .ok()
}

/// The value of the entry `name` of a Git-ordered tree.
fn find_value<'t>(tree: &'t pb::Tree, name: &str) -> Option<&'t Value> {
    find_entry(tree, name)?.value.as_ref()
}

fn join_path(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// Distinct root trees, in the order they were added.
#[derive(Default)]
struct Roots {
    ids: Vec<Bytes>,
    known: HashSet<Bytes>,
}

impl Roots {
    fn extend(&mut self, terms: &[Bytes]) {
        for term in terms {
            if self.known.insert(term.clone()) {
                self.ids.push(term.clone());
            }
        }
    }

    fn contains(&self, id: &Bytes) -> bool {
        self.known.contains(id)
    }

    fn clear(&mut self) {
        self.ids.clear();
        self.known.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::git;
    use crate::git::tests::format;

    /// An in-memory Git object store holding raw object bodies.
    #[derive(Default)]
    struct MemStore {
        objects: HashMap<Bytes, (ObjectKind, Vec<u8>)>,
    }

    #[derive(Clone)]
    enum Entry {
        File(Bytes),
        Tree(Bytes),
        Symlink(Bytes),
    }

    impl MemStore {
        fn put(&mut self, kind: ObjectKind, payload: Vec<u8>) -> Bytes {
            let id = Bytes::from(git::object_id(kind, &payload, 20).unwrap());
            self.objects.insert(id.clone(), (kind, payload));
            id
        }

        fn file(&mut self, content: &str) -> Entry {
            Entry::File(self.put(ObjectKind::File, content.as_bytes().to_vec()))
        }

        fn put_tree(&mut self, entries: Vec<(&str, Entry)>) -> Bytes {
            let entries = entries
                .into_iter()
                .map(|(name, entry)| pb::TreeEntry {
                    name: name.to_owned(),
                    value: Some(match entry {
                        Entry::File(id) => Value::File(pb::File {
                            id,
                            executable: false,
                        }),
                        Entry::Tree(id) => Value::TreeId(id),
                        Entry::Symlink(id) => Value::SymlinkId(id),
                    }),
                })
                .collect();
            let body = git::encode_tree(&pb::Tree { entries }).unwrap();
            self.put(ObjectKind::Tree, body)
        }

        fn put_raw_commit(
            &mut self,
            parent: Option<&Bytes>,
            tree: &Bytes,
            extra: &str,
            message: &str,
        ) -> Bytes {
            let mut body = format!("tree {}\n", hex::encode(tree));
            if let Some(parent) = parent {
                body.push_str(&format!("parent {}\n", hex::encode(parent)));
            }
            body.push_str("author A <a@example.com> 1700000000 +0000\n");
            body.push_str("committer A <a@example.com> 1700000000 +0000\n");
            body.push_str(extra);
            body.push('\n');
            body.push_str(message);
            self.put(ObjectKind::Commit, body.into_bytes())
        }

        fn put_commit(&mut self, parent: Option<&Bytes>, tree: &Bytes) -> Bytes {
            self.put_raw_commit(parent, tree, "", "")
        }
    }

    #[async_trait]
    impl ObjectSource for MemStore {
        async fn commit(&self, id: &Bytes) -> Result<Arc<pb::Commit>, WalkError> {
            match self.objects.get(id) {
                Some((ObjectKind::Commit, payload)) => git::decode_commit(id, payload, &format())
                    .map(Arc::new)
                    .map_err(|err| WalkError::Malformed {
                        kind: ObjectKind::Commit,
                        id: hex::encode(id),
                        message: err.to_string(),
                    }),
                _ => Err(WalkError::not_found(ObjectKind::Commit, id)),
            }
        }

        async fn tree(&self, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError> {
            match self.objects.get(id) {
                Some((ObjectKind::Tree, payload)) => git::decode_tree(payload, 20)
                    .map(Arc::new)
                    .map_err(|err| WalkError::Malformed {
                        kind: ObjectKind::Tree,
                        id: hex::encode(id),
                        message: err.to_string(),
                    }),
                _ => Err(WalkError::not_found(ObjectKind::Tree, id)),
            }
        }
    }

    fn new_planner(store: &MemStore) -> Planner<'_, MemStore> {
        let format = format();
        Planner::new(store, format.root_commit_id, format.empty_tree_id)
    }

    #[tokio::test]
    async fn plans_only_changed_objects() {
        let mut store = MemStore::default();
        let a = store.file("a");
        let b1 = store.file("b1");
        let b2 = store.file("b2");
        let lib1 = store.put_tree(vec![("b.rs", b1.clone())]);
        let lib2 = store.put_tree(vec![("b.rs", b2.clone())]);
        // In Git order the file `lib.rs` sorts before the tree `lib`.
        let root1 = store.put_tree(vec![
            ("a.txt", a.clone()),
            ("lib", Entry::Tree(lib1.clone())),
            ("lib.rs", a.clone()),
        ]);
        let root2 = store.put_tree(vec![
            ("a.txt", a.clone()),
            ("lib", Entry::Tree(lib2.clone())),
            ("lib.rs", a.clone()),
        ]);
        let c1 = store.put_commit(None, &root1);
        let c2 = store.put_commit(Some(&c1), &root2);

        // Only c2 is new: the receiver already has c1.
        let mut planner = new_planner(&store);
        planner.add_commit(&c2).await.unwrap();
        let items = planner.into_items();
        assert_eq!(
            with_paths(&store, &c2, &items),
            summary(&[
                (ObjectKind::File, "lib/b.rs"),
                (ObjectKind::Tree, "lib"),
                (ObjectKind::Tree, ""),
                (ObjectKind::Commit, ""),
            ])
        );
        assert!(items.iter().all(|item| item.base.is_some()));
        let Entry::File(b1_id) = b1 else {
            unreachable!()
        };
        assert_eq!(items[0].base.as_ref(), Some(&b1_id));
        assert_eq!(items[1].base.as_ref(), Some(&lib1));
        assert_eq!(items[2].base.as_ref(), Some(&root1));
        assert_eq!(items[3].base.as_ref(), Some(&c1));

        // Both commits: everything is sent exactly once, parents first.
        let mut planner = new_planner(&store);
        planner.add_commit(&c1).await.unwrap();
        planner.add_commit(&c2).await.unwrap();
        let items = planner.into_items();
        // c1: 2 files + 2 trees + commit; c2: 1 file + 2 trees + commit.
        assert_eq!(items.len(), 5 + 4);
        assert_eq!(items.last().unwrap().id, c2);
        assert!(items.iter().position(|i| i.id == c1) < items.iter().position(|i| i.id == root2));
    }

    #[tokio::test]
    async fn take_items_streams_without_repeats() {
        let mut store = MemStore::default();
        let a = store.file("a");
        let b = store.file("b");
        let root1 = store.put_tree(vec![("a", a.clone())]);
        let root2 = store.put_tree(vec![("a", a.clone()), ("b", b.clone())]);
        let c1 = store.put_commit(None, &root1);
        let c2 = store.put_commit(Some(&c1), &root2);
        // c3 re-uses c1's tree, which was already emitted.
        let c3 = store.put_raw_commit(Some(&c2), &root1, "", "again\n");

        let mut planner = new_planner(&store);
        planner.add_commit(&c1).await.unwrap();
        let first = planner.take_items();
        assert_eq!(first.len(), 3); // a, root1, c1
        assert!(planner.items().is_empty());
        planner.add_commit(&c2).await.unwrap();
        let second = planner.take_items();
        assert_eq!(
            second.iter().map(|i| i.kind).collect::<Vec<_>>(),
            [ObjectKind::File, ObjectKind::Tree, ObjectKind::Commit]
        );
        planner.add_commit(&c3).await.unwrap();
        planner.add_commit(&c1).await.unwrap();
        let third = planner.take_items();
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].id, c3);
    }

    #[tokio::test]
    async fn hints_avoid_resending_rewritten_content() {
        let mut store = MemStore::default();
        let a = store.file("a");
        let b = store.file("b");
        let lib = store.put_tree(vec![("b.rs", b.clone())]);
        let root1 = store.put_tree(vec![("a.txt", a.clone())]);
        let root2 = store.put_tree(vec![("a.txt", a.clone()), ("lib", Entry::Tree(lib))]);
        let base = store.put_commit(None, &root1);
        let old = store.put_commit(Some(&base), &root2);
        // `new` is `old` with a different description: same tree.
        let new = store.put_raw_commit(Some(&base), &root2, "", "amended\n");

        let mut planner = new_planner(&store);
        planner.add_commit(&new).await.unwrap();
        assert_eq!(planner.items().len(), 4); // b.rs, lib, root, commit

        let mut planner = new_planner(&store);
        planner.add_commit_with_hints(&new, &[old]).await.unwrap();
        assert_eq!(planner.items().len(), 1); // just the commit
    }

    #[tokio::test]
    async fn conflicted_commits_send_extra_trees() {
        let mut store = MemStore::default();
        let base_file = store.file("base\n");
        let side1 = store.file("side1\n");
        let side2 = store.file("side2\n");
        let readme = store.file("conflict readme\n");
        let t_base = store.put_tree(vec![("f", base_file.clone())]);
        let t_side1 = store.put_tree(vec![("f", side1.clone())]);
        let t_side2 = store.put_tree(vec![("f", side2.clone())]);
        let parent = store.put_commit(None, &t_side1);
        let conflict_tree = store.put_tree(vec![
            (".jjconflict-base-0", Entry::Tree(t_base.clone())),
            (".jjconflict-side-0", Entry::Tree(t_side1.clone())),
            (".jjconflict-side-1", Entry::Tree(t_side2.clone())),
            ("JJ-CONFLICT-README", readme.clone()),
            ("f", side1.clone()),
        ]);
        let headers = format!(
            "jj:trees {} {} {}\n",
            hex::encode(&t_side1),
            hex::encode(&t_base),
            hex::encode(&t_side2)
        );
        let commit = store.put_raw_commit(Some(&parent), &conflict_tree, &headers, "c\n");
        let decoded = store.commit(&commit).await.unwrap();
        assert_eq!(decoded.extra_trees, vec![conflict_tree.clone()]);

        let mut planner = new_planner(&store);
        planner.add_commit(&commit).await.unwrap();
        let ids: Vec<_> = planner.items().iter().map(|i| i.id.clone()).collect();
        let Entry::File(readme_id) = readme else {
            unreachable!()
        };
        // The root-tree terms the parent lacks, then the synthesized tree and
        // its README; the parent's tree is never re-sent.
        for expected in [&t_base, &t_side2, &conflict_tree, &readme_id, &commit] {
            assert!(ids.contains(expected), "{}", hex::encode(expected));
        }
        assert!(!ids.contains(&t_side1));
        assert_eq!(ids.len(), 7); // base, side2 files + 2 trees + tree, README, commit
        assert_eq!(ids.last(), Some(&commit));
    }

    /// The kind of each of `items`, and the first path it has in `commit` ("" for the root tree
    /// and the commit).
    fn with_paths(
        store: &MemStore,
        commit: &Bytes,
        items: &[PlanItem],
    ) -> Vec<(ObjectKind, String)> {
        let body = &store.objects[commit].1;
        let root = git::decode_commit(commit, body, &format())
            .unwrap()
            .root_tree[0]
            .clone();
        let mut paths = HashMap::from([(commit.clone(), String::new())]);
        let mut pending = vec![(root, String::new())];
        while let Some((id, path)) = pending.pop() {
            for entry in git::decode_tree(&store.objects[&id].1, 20).unwrap().entries {
                let path = match path.as_str() {
                    "" => entry.name,
                    path => format!("{path}/{}", entry.name),
                };
                match entry.value.unwrap() {
                    Value::TreeId(id) => pending.push((id, path)),
                    Value::File(pb::File { id, .. }) | Value::SymlinkId(id) => {
                        paths.entry(id).or_insert(path);
                    }
                    Value::SubmoduleId(_) => {}
                }
            }
            paths.entry(id).or_insert(path);
        }
        items
            .iter()
            .map(|item| (item.kind, paths[&item.id].clone()))
            .collect()
    }

    /// Plans `child` alone and returns `(kind, path)` per item.
    async fn plan_summary(store: &MemStore, child: &Bytes) -> Vec<(ObjectKind, String)> {
        let mut planner = new_planner(store);
        planner.add_commit(child).await.unwrap();
        with_paths(store, child, planner.items())
    }

    fn summary(items: &[(ObjectKind, &str)]) -> Vec<(ObjectKind, String)> {
        items
            .iter()
            .map(|(kind, path)| (*kind, (*path).to_owned()))
            .collect()
    }

    #[tokio::test]
    async fn directory_rename_sends_only_new_root() {
        let mut store = MemStore::default();
        let a = store.file("a");
        let b = store.file("b");
        let c = store.file("c");
        let util = store.put_tree(vec![("c.rs", c)]);
        let dir = store.put_tree(vec![("a.rs", a), ("b.rs", b), ("util", Entry::Tree(util))]);
        let readme = store.file("readme");
        // `src` sorts after its new name `lib`.
        let root1 = store.put_tree(vec![
            ("README", readme.clone()),
            ("src", Entry::Tree(dir.clone())),
        ]);
        let root2 = store.put_tree(vec![("README", readme), ("lib", Entry::Tree(dir))]);
        let c1 = store.put_commit(None, &root1);
        let c2 = store.put_commit(Some(&c1), &root2);

        assert_eq!(
            plan_summary(&store, &c2).await,
            summary(&[(ObjectKind::Tree, ""), (ObjectKind::Commit, "")])
        );
    }

    #[tokio::test]
    async fn directory_rename_with_edit_sends_only_the_edit() {
        let mut store = MemStore::default();
        let a = store.file("a");
        let b = store.file("b");
        let c1_file = store.file("c1");
        let c2_file = store.file("c2");
        let docs = store.put_tree(vec![("guide.md", b.clone())]);
        let util1 = store.put_tree(vec![("c.rs", c1_file)]);
        let util2 = store.put_tree(vec![("c.rs", c2_file)]);
        let src = store.put_tree(vec![
            ("a.rs", a.clone()),
            ("b.rs", b.clone()),
            ("docs", Entry::Tree(docs.clone())),
            ("util", Entry::Tree(util1)),
        ]);
        let lib = store.put_tree(vec![
            ("a.rs", a),
            ("b.rs", b),
            ("docs", Entry::Tree(docs)),
            ("util", Entry::Tree(util2)),
        ]);
        let root1 = store.put_tree(vec![("src", Entry::Tree(src))]);
        let root2 = store.put_tree(vec![("lib", Entry::Tree(lib))]);
        let c1 = store.put_commit(None, &root1);
        let c2 = store.put_commit(Some(&c1), &root2);

        assert_eq!(
            plan_summary(&store, &c2).await,
            summary(&[
                (ObjectKind::File, "lib/util/c.rs"),
                (ObjectKind::Tree, "lib/util"),
                (ObjectKind::Tree, "lib"),
                (ObjectKind::Tree, ""),
                (ObjectKind::Commit, ""),
            ])
        );
    }

    #[tokio::test]
    async fn file_moved_from_later_directory_is_skipped() {
        let mut store = MemStore::default();
        let keep = store.file("keep");
        let moved = store.file("moved");
        let other = store.file("other");
        let a1 = store.put_tree(vec![("keep", keep.clone())]);
        let a2 = store.put_tree(vec![("keep", keep), ("moved.txt", moved.clone())]);
        let z1 = store.put_tree(vec![("moved.txt", moved), ("other", other.clone())]);
        let z2 = store.put_tree(vec![("other", other)]);
        let root1 = store.put_tree(vec![("a", Entry::Tree(a1)), ("z", Entry::Tree(z1))]);
        let root2 = store.put_tree(vec![("a", Entry::Tree(a2)), ("z", Entry::Tree(z2))]);
        let c1 = store.put_commit(None, &root1);
        let c2 = store.put_commit(Some(&c1), &root2);

        assert_eq!(
            plan_summary(&store, &c2).await,
            summary(&[
                (ObjectKind::Tree, "a"),
                (ObjectKind::Tree, "z"),
                (ObjectKind::Tree, ""),
                (ObjectKind::Commit, ""),
            ])
        );
    }

    #[tokio::test]
    async fn file_content_readded_as_symlink_is_sent() {
        let mut store = MemStore::default();
        let Entry::File(target) = store.file("target") else {
            unreachable!()
        };
        let root1 = store.put_tree(vec![("f", Entry::File(target.clone()))]);
        let root2 = store.put_tree(vec![("link", Entry::Symlink(target))]);
        let c1 = store.put_commit(None, &root1);
        let c2 = store.put_commit(Some(&c1), &root2);

        assert_eq!(
            plan_summary(&store, &c2).await,
            summary(&[
                (ObjectKind::Symlink, "link"),
                (ObjectKind::Tree, ""),
                (ObjectKind::Commit, ""),
            ])
        );
    }

    #[tokio::test]
    async fn commits_use_first_parent_as_delta_base() {
        let mut store = MemStore::default();
        let a = store.file("a");
        let root1 = store.put_tree(vec![("a", a)]);
        let c1 = store.put_commit(None, &root1);
        let c2 = store.put_raw_commit(Some(&c1), &root1, "", "second\n");

        let mut planner = new_planner(&store);
        planner.add_commit(&c1).await.unwrap();
        planner.add_commit(&c2).await.unwrap();
        let commits: Vec<_> = planner
            .into_items()
            .into_iter()
            .filter(|item| item.kind == ObjectKind::Commit)
            .map(|item| (item.id, item.base))
            .collect();
        assert_eq!(commits, vec![(c1.clone(), None), (c2, Some(c1))]);
    }

    #[tokio::test]
    async fn missing_objects_are_reported() {
        let mut store = MemStore::default();
        let missing_tree = Bytes::from(vec![0x42; 20]);
        let c1 = store.put_commit(None, &missing_tree);
        let mut planner = new_planner(&store);
        let err = planner.add_commit(&c1).await.unwrap_err();
        assert!(matches!(
            err,
            WalkError::NotFound {
                kind: ObjectKind::Tree,
                ..
            }
        ));
    }

    #[test]
    fn find_entry_uses_git_order() {
        let mut store = MemStore::default();
        let f = store.file("x");
        let dir = store.put_tree(vec![("inner", f.clone())]);
        let tree_id = store.put_tree(vec![
            ("a", Entry::Tree(dir.clone())),
            ("a-b", f.clone()),
            ("a.b", f.clone()),
            ("a0", f.clone()),
            ("ab", Entry::Symlink(dir.clone())),
            ("b", Entry::Tree(dir.clone())),
            ("b.c", f.clone()),
        ]);
        let tree = git::decode_tree(&store.objects[&tree_id].1, 20).unwrap();
        let names: Vec<_> = tree.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a-b", "a.b", "a", "a0", "ab", "b.c", "b"]);
        for name in &names {
            assert_eq!(find_entry(&tree, name).unwrap().name, *name);
        }
        assert!(matches!(
            find_entry(&tree, "a").unwrap().value,
            Some(Value::TreeId(_))
        ));
        for missing in ["", "a/", "a.", "aa", "c", "B"] {
            assert!(find_entry(&tree, missing).is_none(), "{missing}");
        }

        // A large tree where byte order and Git order disagree everywhere.
        let mut entries = Vec::new();
        let names: Vec<String> = (0..500).map(|i| format!("n{i}")).collect();
        for (i, name) in names.iter().enumerate() {
            entries.push((
                name.as_str(),
                if i % 3 == 0 {
                    Entry::Tree(dir.clone())
                } else {
                    f.clone()
                },
            ));
        }
        let dotted: Vec<String> = names.iter().map(|n| format!("{n}.x")).collect();
        for name in &dotted {
            entries.push((name.as_str(), f.clone()));
        }
        let big_id = store.put_tree(entries);
        let big = git::decode_tree(&store.objects[&big_id].1, 20).unwrap();
        for name in names.iter().chain(&dotted) {
            assert_eq!(find_entry(&big, name).unwrap().name, *name);
        }
        assert!(find_entry(&big, "n500").is_none());
    }

    impl MemStore {
        /// Puts `tree` into `folders` folders `name`, each in the next.
        fn nest(&mut self, mut tree: Bytes, name: &str, folders: usize) -> Bytes {
            for _ in 0..folders {
                tree = self.put_tree(vec![(name, Entry::Tree(tree))]);
            }
            tree
        }

        /// A folder with one file, in `folders` - 1 others: as deep as `folders`.
        fn deep(&mut self, folders: usize, content: &str) -> Bytes {
            let file = self.file(content);
            let leaf = self.put_tree(vec![("f", file)]);
            self.nest(leaf, "d", folders)
        }
    }

    /// Plans `commit` alone with the limits of a push; the message of the error, if any.
    async fn check(store: &MemStore, commit: &Bytes) -> Result<usize, String> {
        let mut planner = new_planner(store).with_push_limits();
        match planner.add_commit(commit).await {
            Ok(()) => Ok(planner.items().len()),
            Err(err) => Err(err.to_string()),
        }
    }

    const TOO_DEEP: &str = "is nested more than 512 folders deep";
    const TOO_LONG: &str = "is longer than 4096 bytes";

    #[tokio::test]
    async fn the_depth_of_a_tree_never_reaches_the_stack() {
        const FOLDERS: usize = 100_000;
        let mut store = MemStore::default();
        let root = store.deep(FOLDERS, "x");
        let commit = store.put_commit(None, &root);
        let mut planner = new_planner(&store);
        planner.add_commit(&commit).await.unwrap();
        // The file, the trees from the inside out, and the commit.
        let items = planner.into_items();
        assert_eq!(items.len(), FOLDERS + 3);
        assert_eq!(items[0].kind, ObjectKind::File);
        assert_eq!(items[FOLDERS + 1].id, root);
        assert_eq!(items[FOLDERS + 2].id, commit);

        let error = check(&store, &commit).await.unwrap_err();
        let start = format!("the folder {}…", "d/".repeat(60));
        assert!(
            error.starts_with(&start) && error.ends_with(TOO_DEEP),
            "{error}"
        );

        // Moved into a folder, the whole tree is measured.
        let moved = store.nest(root, "e", 1);
        let moved = store.put_commit(Some(&commit), &moved);
        assert!(check(&store, &moved).await.unwrap_err().ends_with(TOO_DEEP));
    }

    #[tokio::test]
    async fn only_what_a_commit_adds_is_limited() {
        let limit = MAX_TREE_DEPTH as usize;
        let mut store = MemStore::default();
        let small = store.deep(2, "small");
        let deepest = store.deep(limit, "a");
        let edited = store.deep(limit, "b");
        let deeper = store.deep(limit + 1, "a");
        let base = store.put_commit(None, &deepest);
        assert_eq!(check(&store, &base).await, Ok(limit + 3));

        // An edit at the bottom, and a folder more there.
        let commit = store.put_commit(Some(&base), &edited);
        assert_eq!(check(&store, &commit).await, Ok(limit + 3));
        let commit = store.put_commit(Some(&base), &deeper);
        let error = check(&store, &commit).await.unwrap_err();
        assert!(error.ends_with(TOO_DEEP), "{error}");

        // The deepest tree the receiver has, one folder further down: nothing below it is new.
        let wrapped = store.nest(deepest.clone(), "e", 1);
        let commit = store.put_commit(Some(&base), &wrapped);
        let error = check(&store, &commit).await.unwrap_err();
        assert!(error.starts_with("the folder e/d/d/"), "{error}");

        // What was too deep before stays as it is, while other files change, but not further down.
        let readme = store.file("readme");
        let old = Entry::Tree(deeper.clone());
        let stored = store.put_tree(vec![("x", old.clone())]);
        let stored = store.put_commit(None, &stored);
        let beside = store.put_tree(vec![("README", readme.clone()), ("x", old.clone())]);
        let beside = store.put_commit(Some(&stored), &beside);
        assert_eq!(check(&store, &beside).await, Ok(3));
        let down = store.put_tree(vec![("x", old)]);
        let down = store.nest(down, "y", 1);
        let down = store.put_commit(Some(&stored), &down);
        assert!(check(&store, &down).await.unwrap_err().ends_with(TOO_DEEP));

        // A small tree fits further down than it was, up to the limit.
        let parent = store.put_tree(vec![("small", Entry::Tree(small.clone()))]);
        let parent = store.put_commit(None, &parent);
        let fits = store.nest(small.clone(), "d", limit - 2);
        let fits = store.put_commit(Some(&parent), &fits);
        assert_eq!(check(&store, &fits).await, Ok(limit - 1));
        let too_deep = store.nest(small, "d", limit - 1);
        let too_deep = store.put_commit(Some(&parent), &too_deep);
        assert!(
            check(&store, &too_deep)
                .await
                .unwrap_err()
                .ends_with(TOO_DEEP)
        );

        // An empty folder counts too, and so does a tree that the same push has at another place.
        let empty = Bytes::from(hex::decode("4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap());
        let folder = store.nest(empty, "d", limit + 1);
        let commit = store.put_commit(None, &folder);
        assert!(
            check(&store, &commit)
                .await
                .unwrap_err()
                .ends_with(TOO_DEEP)
        );
        let twice = store.deep(limit - 1, "twice");
        let again = store.nest(twice.clone(), "z", 1);
        let root = store.put_tree(vec![("a", Entry::Tree(twice)), ("b", Entry::Tree(again))]);
        let commit = store.put_commit(None, &root);
        let error = check(&store, &commit).await.unwrap_err();
        assert!(error.starts_with("the folder b/z/d/d/"), "{error}");
    }

    #[tokio::test]
    async fn long_paths_are_limited_wherever_their_names_are() {
        let mut store = MemStore::default();
        let name = "n".repeat(255);
        // 15 folders of 256 bytes with their slash, and a file name that fills the rest.
        let tree = |store: &mut MemStore, file: usize| {
            let content = store.file("x");
            let leaf = store.put_tree(vec![(&"f".repeat(file), content)]);
            store.nest(leaf, &name, 15)
        };
        let fits = tree(&mut store, 256);
        let base = store.put_commit(None, &fits);
        assert_eq!(check(&store, &base).await, Ok(18));
        let longer = tree(&mut store, 257);
        let longer = store.put_commit(None, &longer);
        assert!(
            check(&store, &longer)
                .await
                .unwrap_err()
                .ends_with(TOO_LONG)
        );

        // Only the name of the folder at the top changes.
        let renamed = |store: &mut MemStore, name: &str| {
            let root = git::decode_tree(&store.objects[&fits].1, 20).unwrap();
            let Some(Value::TreeId(inner)) = root.entries[0].value.clone() else {
                unreachable!()
            };
            let root = store.put_tree(vec![(name, Entry::Tree(inner))]);
            store.put_commit(Some(&base), &root)
        };
        let same = renamed(&mut store, &"m".repeat(255));
        assert_eq!(check(&store, &same).await, Ok(2));
        let longer = renamed(&mut store, &"m".repeat(256));
        assert!(
            check(&store, &longer)
                .await
                .unwrap_err()
                .ends_with(TOO_LONG)
        );
    }

    #[tokio::test]
    async fn the_terms_of_a_conflict_may_each_be_as_deep_as_a_commit() {
        let limit = MAX_TREE_DEPTH as usize;
        let mut store = MemStore::default();
        let terms = ["a", "b", "c"].map(|content| store.deep(limit, content));
        let headers = format!("jj:trees {}\n", terms.each_ref().map(hex::encode).join(" "));
        let conflict = |store: &mut MemStore, folder: &str| {
            let tree = store.put_tree(vec![
                (".jjconflict-base-0", Entry::Tree(terms[1].clone())),
                (".jjconflict-side-0", Entry::Tree(terms[0].clone())),
                (folder, Entry::Tree(terms[2].clone())),
            ]);
            store.put_raw_commit(None, &tree, &headers, "c\n")
        };
        let commit = conflict(&mut store, ".jjconflict-side-1");
        assert_eq!(check(&store, &commit).await, Ok(3 * (limit + 2) + 2));

        // Its Git tree is no conflict for the next commit, also in the same push.
        let tree = store.commit(&commit).await.unwrap().extra_trees[0].clone();
        let next = store.put_commit(Some(&commit), &tree);
        let mut planner = new_planner(&store).with_push_limits();
        planner.add_commit(&commit).await.unwrap();
        let error = planner.add_commit(&next).await.unwrap_err().to_string();
        assert!(
            error.starts_with("the folder .jjconflict-base-0/d/d/"),
            "{error}"
        );
        assert!(error.ends_with(TOO_DEEP), "{error}");

        let commit = conflict(&mut store, "side-1");
        assert!(
            check(&store, &commit)
                .await
                .unwrap_err()
                .ends_with(TOO_DEEP)
        );
    }

    /// A source of root trees that differ in one file, which counts the entries that are in use.
    struct BigTrees {
        store: MemStore,
        trees: Vec<Bytes>,
        entries: usize,
        used: std::sync::Mutex<(Vec<std::sync::Weak<pb::Tree>>, usize)>,
    }

    #[async_trait]
    impl ObjectSource for BigTrees {
        async fn commit(&self, id: &Bytes) -> Result<Arc<pb::Commit>, WalkError> {
            self.store.commit(id).await
        }

        async fn tree(&self, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError> {
            let index = self.trees.iter().position(|tree| tree == id).unwrap();
            let file = |n: usize| pb::TreeEntry {
                name: format!("{n:06}"),
                value: Some(Value::File(pb::File {
                    id: Bytes::from(vec![if n == index { 1 } else { 0 }; 20]),
                    executable: false,
                })),
            };
            let tree = Arc::new(pb::Tree {
                entries: (0..self.entries).map(file).collect(),
            });
            let mut used = self.used.lock().unwrap();
            used.0.retain(|tree| tree.strong_count() > 0);
            used.0.push(Arc::downgrade(&tree));
            used.1 = used.1.max(used.0.len() * self.entries);
            Ok(tree)
        }
    }

    #[tokio::test]
    async fn merges_hold_few_base_trees() {
        let entries = 100_000;
        let mut store = MemStore::default();
        let trees: Vec<Bytes> = (0..40)
            .map(|n| store.put(ObjectKind::Tree, vec![n; 40]))
            .collect();
        let mut merge = format!("tree {}\n", hex::encode(&trees[39]));
        for tree in &trees[..39] {
            let parent = store.put_commit(None, tree);
            merge.push_str(&format!("parent {}\n", hex::encode(parent)));
        }
        merge.push_str("author A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n\n");
        let merge = store.put(ObjectKind::Commit, merge.into_bytes());
        let source = BigTrees {
            store,
            trees,
            entries,
            used: Default::default(),
        };
        let format = format();
        let mut planner = Planner::new(&source, format.root_commit_id, format.empty_tree_id);
        planner.add_commit(&merge).await.unwrap();
        // The commit, its tree, and the file that no parent has.
        assert_eq!(planner.items().len(), 3);
        let most = source.used.lock().unwrap().1;
        assert!(most <= MAX_BASE_ENTRIES + 3 * entries, "{most}");
    }
}
