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

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use thiserror::Error;

use crate::git::git_name_cmp;
use crate::git::is_tree_entry;
use crate::ids::ObjectKind;
use crate::ids::to_hex;
use crate::pb;
use crate::pb::tree_entry::Value;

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
    #[error(transparent)]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl WalkError {
    pub fn not_found(kind: ObjectKind, id: &[u8]) -> Self {
        Self::NotFound {
            kind,
            id: to_hex(id),
        }
    }

    pub fn other(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Other(err.into())
    }
}

/// Read access to decoded commits and trees.
#[async_trait]
pub trait ObjectSource: Send + Sync {
    async fn commit(&self, id: &Bytes) -> Result<Arc<pb::Commit>, WalkError>;

    /// Reads a tree. `path` is the slash-separated directory path of the tree
    /// ("" for the root); backends whose IDs are path-independent ignore it.
    async fn tree(&self, path: &str, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError>;
}

/// One object the sender has to transmit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanItem {
    pub kind: ObjectKind,
    pub id: Bytes,
    /// Path of the object in the commit that introduced it ("" for root
    /// trees and commits).
    pub path: String,
    /// Suggested delta base: an object of the same kind that the receiver is
    /// guaranteed to have.
    pub base: Option<Bytes>,
}

/// Builds a [`PlanItem`] list for a sequence of commits.
pub struct Planner<'a, S: ?Sized> {
    source: &'a S,
    root_commit_id: Bytes,
    empty_tree_id: Bytes,
    emitted: HashSet<(ObjectKind, Bytes)>,
    /// Root trees the receiver has (with their closure) while planning the
    /// current commit: its parents' and hints' root-tree terms. A tree with
    /// one of these IDs is skipped at any path, which keeps the
    /// `.jjconflict-*` subtrees of an extra tree from being re-sent.
    known_roots: Vec<Bytes>,
    /// Root-tree terms and extra trees of the current commit.
    new_roots: Vec<Bytes>,
    /// Move sources of the current commit, built on first use.
    moves: Option<MoveSources>,
    items: Vec<PlanItem>,
    commits: usize,
}

/// Tree reads spent per commit on expanding removed trees into
/// [`MoveSources`].
const MOVE_SOURCE_TREE_READS: usize = 4096;

/// Objects of the base trees that are not at the same path in the new
/// trees: what a move or rename takes its content from. The receiver has
/// all of them, so a pure add with one of these kinds and IDs is skipped.
struct MoveSources {
    objects: HashSet<(ObjectKind, Bytes)>,
    /// Removed trees whose entries are not in `objects` yet, with their
    /// paths in the base tree.
    unexpanded: Vec<(String, Bytes)>,
    reads_left: usize,
}

impl MoveSources {
    /// Adds a base-tree value that is not at its path in the new tree.
    fn add(&mut self, path: String, value: &Value) {
        match value {
            Value::TreeId(id) => {
                if self.objects.insert((ObjectKind::Tree, id.clone())) {
                    self.unexpanded.push((path, id.clone()));
                }
            }
            Value::File(file) => {
                self.objects.insert((ObjectKind::File, file.id.clone()));
            }
            Value::SymlinkId(id) => {
                self.objects.insert((ObjectKind::Symlink, id.clone()));
            }
            Value::SubmoduleId(_) => {}
        }
    }
}

type WalkFuture<'b> = Pin<Box<dyn Future<Output = Result<(), WalkError>> + Send + 'b>>;

impl<'a, S: ObjectSource + ?Sized> Planner<'a, S> {
    pub fn new(source: &'a S, root_commit_id: Bytes, empty_tree_id: Bytes) -> Self {
        Self {
            source,
            root_commit_id,
            empty_tree_id,
            emitted: HashSet::new(),
            known_roots: Vec::new(),
            new_roots: Vec::new(),
            moves: None,
            items: Vec::new(),
            commits: 0,
        }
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
                .contains(&(ObjectKind::Commit, commit_id.clone()))
        {
            return Ok(());
        }
        let commit = self.source.commit(commit_id).await?;
        if commit.root_tree.is_empty() || commit.root_tree.len() % 2 == 0 {
            return Err(WalkError::Malformed {
                kind: ObjectKind::Commit,
                id: to_hex(commit_id),
                message: format!("root tree has {} terms", commit.root_tree.len()),
            });
        }
        let mut base_roots: Vec<Bytes> = Vec::new();
        for parent_id in &commit.parents {
            if *parent_id == self.root_commit_id {
                continue;
            }
            let parent = self.source.commit(parent_id).await?;
            for term in &parent.root_tree {
                if !base_roots.contains(term) {
                    base_roots.push(term.clone());
                }
            }
        }
        for hint in hints {
            if *hint == self.root_commit_id || hint == commit_id {
                continue;
            }
            let hinted = self.source.commit(hint).await?;
            for term in &hinted.root_tree {
                if !base_roots.contains(term) {
                    base_roots.push(term.clone());
                }
            }
        }
        self.known_roots.clone_from(&base_roots);
        self.new_roots.clear();
        for term in commit.root_tree.iter().chain(&commit.extra_trees) {
            if !self.new_roots.contains(term) {
                self.new_roots.push(term.clone());
            }
        }
        self.moves = None;
        for term in self.new_roots.clone() {
            self.walk_tree(String::new(), term, base_roots.clone())
                .await?;
        }
        let base = commit
            .parents
            .first()
            .filter(|parent| **parent != self.root_commit_id)
            .cloned();
        self.emit(ObjectKind::Commit, commit_id.clone(), String::new(), base);
        self.commits += 1;
        Ok(())
    }

    /// True if the receiver has the tree `id` by the closure of the current
    /// commit's bases: it is empty, unchanged against a base, or a known
    /// root.
    fn base_has_tree(&self, id: &Bytes, bases: &[Bytes]) -> bool {
        *id == self.empty_tree_id || bases.contains(id) || self.known_roots.contains(id)
    }

    /// True if the walk does not descend into the tree `id`: the receiver
    /// has it by the closure of the bases, or it is already planned.
    fn skips_tree(&self, id: &Bytes, bases: &[Bytes]) -> bool {
        self.base_has_tree(id, bases) || self.emitted.contains(&(ObjectKind::Tree, id.clone()))
    }

    /// True if the object is a move source of the current commit. Builds
    /// the sources on first use and expands removed trees only until the
    /// object is found or the read budget runs out.
    async fn is_move_source(&mut self, kind: ObjectKind, id: &Bytes) -> Result<bool, WalkError> {
        if self.known_roots.is_empty() {
            return Ok(false);
        }
        if self.moves.is_none() {
            self.moves = Some(self.find_move_sources().await?);
        }
        let source = self.source;
        let empty_tree_id = &self.empty_tree_id;
        let Some(moves) = self.moves.as_mut() else {
            return Ok(false);
        };
        let key = (kind, id.clone());
        loop {
            if moves.objects.contains(&key) {
                return Ok(true);
            }
            if moves.reads_left == 0 {
                return Ok(false);
            }
            let Some((path, tree_id)) = moves.unexpanded.pop() else {
                return Ok(false);
            };
            if tree_id == *empty_tree_id {
                continue;
            }
            moves.reads_left -= 1;
            let tree = source.tree(&path, &tree_id).await?;
            for entry in &tree.entries {
                if let Some(value) = &entry.value {
                    moves.add(join_path(&path, &entry.name), value);
                }
            }
        }
    }

    /// Diffs the new trees of the current commit against its base roots and
    /// collects every base-tree entry that is not at the same path in the
    /// new tree. It descends only into new trees that differ from every base
    /// tree at their path. Trees already planned are diffed too, because the
    /// main walk may have planned them earlier in this commit. Removed trees
    /// are collected unexpanded.
    async fn find_move_sources(&self) -> Result<MoveSources, WalkError> {
        let mut moves = MoveSources {
            objects: HashSet::new(),
            unexpanded: Vec::new(),
            reads_left: MOVE_SOURCE_TREE_READS,
        };
        let mut visited: HashSet<Bytes> = HashSet::new();
        let mut stack: Vec<(String, Bytes, Vec<Bytes>)> = self
            .new_roots
            .iter()
            .map(|root| (String::new(), root.clone(), self.known_roots.clone()))
            .collect();
        while let Some((path, id, bases)) = stack.pop() {
            if self.base_has_tree(&id, &bases) || !visited.insert(id.clone()) {
                continue;
            }
            let tree = self.source.tree(&path, &id).await?;
            let mut base_trees = Vec::with_capacity(bases.len());
            for base in &bases {
                if *base != self.empty_tree_id {
                    base_trees.push(self.source.tree(&path, base).await?);
                }
            }
            for base_tree in &base_trees {
                for base_entry in &base_tree.entries {
                    let Some(base_value) = &base_entry.value else {
                        continue;
                    };
                    let new_value =
                        find_entry(&tree, &base_entry.name).and_then(|e| e.value.as_ref());
                    let moved = match (base_value, new_value) {
                        (_, None) => true,
                        (Value::TreeId(_), Some(Value::TreeId(_))) => false,
                        (Value::File(old), Some(Value::File(new))) => old.id != new.id,
                        (Value::SymlinkId(old), Some(Value::SymlinkId(new))) => old != new,
                        (Value::SubmoduleId(_), _) => false,
                        _ => true,
                    };
                    if moved {
                        moves.add(join_path(&path, &base_entry.name), base_value);
                    }
                }
            }
            for entry in &tree.entries {
                if let Some(Value::TreeId(tree_id)) = &entry.value {
                    stack.push((
                        join_path(&path, &entry.name),
                        tree_id.clone(),
                        subtrees_named(&base_trees, &entry.name),
                    ));
                }
            }
        }
        Ok(moves)
    }

    fn walk_tree(&mut self, path: String, id: Bytes, bases: Vec<Bytes>) -> WalkFuture<'_> {
        Box::pin(async move {
            if self.skips_tree(&id, &bases) {
                return Ok(());
            }
            let tree = self.source.tree(&path, &id).await?;
            let mut base_trees = Vec::with_capacity(bases.len());
            for base in &bases {
                if *base != self.empty_tree_id {
                    base_trees.push(self.source.tree(&path, base).await?);
                }
            }
            for entry in &tree.entries {
                let Some(value) = &entry.value else {
                    return Err(WalkError::Malformed {
                        kind: ObjectKind::Tree,
                        id: to_hex(&id),
                        message: format!("entry {:?} has no value", entry.name),
                    });
                };
                let base_values: Vec<&Value> = base_trees
                    .iter()
                    .filter_map(|tree| find_entry(tree, &entry.name))
                    .filter_map(|entry| entry.value.as_ref())
                    .collect();
                let child_path = join_path(&path, &entry.name);
                match value {
                    Value::TreeId(tree_id) => {
                        let sub_bases = subtrees_named(&base_trees, &entry.name);
                        if self.skips_tree(tree_id, &sub_bases)
                            || (sub_bases.is_empty()
                                && self.is_move_source(ObjectKind::Tree, tree_id).await?)
                        {
                            continue;
                        }
                        self.walk_tree(child_path, tree_id.clone(), sub_bases)
                            .await?;
                    }
                    Value::File(file) => {
                        if self.emitted.contains(&(ObjectKind::File, file.id.clone())) {
                            continue;
                        }
                        let mut base = None;
                        let mut unchanged = false;
                        for value in &base_values {
                            if let Value::File(base_file) = value {
                                if base_file.id == file.id {
                                    unchanged = true;
                                    break;
                                }
                                base.get_or_insert_with(|| base_file.id.clone());
                            }
                        }
                        if unchanged
                            || (base.is_none()
                                && self.is_move_source(ObjectKind::File, &file.id).await?)
                        {
                            continue;
                        }
                        self.emit(ObjectKind::File, file.id.clone(), child_path, base);
                    }
                    Value::SymlinkId(symlink_id) => {
                        let unchanged = base_values
                            .iter()
                            .any(|value| matches!(value, Value::SymlinkId(id) if id == symlink_id));
                        let added = !base_values
                            .iter()
                            .any(|value| matches!(value, Value::SymlinkId(_)));
                        if unchanged
                            || self
                                .emitted
                                .contains(&(ObjectKind::Symlink, symlink_id.clone()))
                            || (added
                                && self
                                    .is_move_source(ObjectKind::Symlink, symlink_id)
                                    .await?)
                        {
                            continue;
                        }
                        self.emit(ObjectKind::Symlink, symlink_id.clone(), child_path, None);
                    }
                    Value::SubmoduleId(_) => {}
                }
            }
            let base = bases.into_iter().find(|base| *base != self.empty_tree_id);
            self.emit(ObjectKind::Tree, id, path, base);
            Ok(())
        })
    }

    fn emit(&mut self, kind: ObjectKind, id: Bytes, path: String, base: Option<Bytes>) {
        if self.emitted.insert((kind, id.clone())) {
            self.items.push(PlanItem {
                kind,
                id,
                path,
                base,
            });
        }
    }

    /// Number of commits planned so far.
    pub fn commit_count(&self) -> usize {
        self.commits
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
pub fn find_entry<'t>(tree: &'t pb::Tree, name: &str) -> Option<&'t pb::TreeEntry> {
    if name.contains('/') {
        return None;
    }
    let name = name.as_bytes();
    // A tree sorts as `name/`, anything else as `name`.
    let search = |as_tree: bool| {
        tree.entries
            .binary_search_by(|entry| {
                git_name_cmp(entry.name.as_bytes(), is_tree_entry(entry), name, as_tree)
            })
            .ok()
    };
    search(false)
        .or_else(|| search(true))
        .map(|index| &tree.entries[index])
}

pub fn join_path(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::git;

    const ROOT: [u8; 20] = [0; 20];

    fn format() -> pb::ObjectFormat {
        pb::ObjectFormat {
            name: git::FORMAT_NAME.into(),
            object_id_length: 20,
            change_id_length: 16,
            root_commit_id: Bytes::from_static(&ROOT),
            root_change_id: Bytes::from(vec![0; 16]),
            empty_tree_id: Bytes::from(
                hex::decode("4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap(),
            ),
        }
    }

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
            let mut entries: Vec<(&str, &str, Bytes)> = entries
                .into_iter()
                .map(|(name, entry)| match entry {
                    Entry::File(id) => (name, "100644", id),
                    Entry::Tree(id) => (name, "40000", id),
                    Entry::Symlink(id) => (name, "120000", id),
                })
                .collect();
            entries.sort_by(|a, b| {
                git_name_cmp(
                    a.0.as_bytes(),
                    a.1 == "40000",
                    b.0.as_bytes(),
                    b.1 == "40000",
                )
            });
            let mut body = Vec::new();
            for (name, mode, id) in entries {
                body.extend_from_slice(format!("{mode} {name}\0").as_bytes());
                body.extend_from_slice(&id);
            }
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
                    .map_err(|message| WalkError::Malformed {
                        kind: ObjectKind::Commit,
                        id: to_hex(id),
                        message,
                    }),
                _ => Err(WalkError::not_found(ObjectKind::Commit, id)),
            }
        }

        async fn tree(&self, _path: &str, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError> {
            match self.objects.get(id) {
                Some((ObjectKind::Tree, payload)) => git::decode_tree(payload, 20)
                    .map(Arc::new)
                    .map_err(|message| WalkError::Malformed {
                        kind: ObjectKind::Tree,
                        id: to_hex(id),
                        message,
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
        let summary: Vec<_> = items
            .iter()
            .map(|item| (item.kind, item.path.as_str(), item.base.is_some()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (ObjectKind::File, "lib/b.rs", true),
                (ObjectKind::Tree, "lib", true),
                (ObjectKind::Tree, "", true),
                (ObjectKind::Commit, "", true),
            ]
        );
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
        assert_eq!(planner.commit_count(), 3);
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

        let mut planner = Planner::new(&store, Bytes::from_static(&ROOT), format().empty_tree_id);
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
            assert!(ids.contains(expected), "{}", to_hex(expected));
        }
        assert!(!ids.contains(&t_side1));
        assert_eq!(ids.len(), 7); // base, side2 files + 2 trees + tree, README, commit
        assert_eq!(ids.last(), Some(&commit));
    }

    /// Plans `child` alone and returns `(kind, path)` per item.
    async fn plan_summary(store: &MemStore, child: &Bytes) -> Vec<(ObjectKind, String)> {
        let mut planner = new_planner(store);
        planner.add_commit(child).await.unwrap();
        planner
            .into_items()
            .into_iter()
            .map(|item| (item.kind, item.path))
            .collect()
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
        let dir = store.put_tree(vec![
            ("a.rs", a),
            ("b.rs", b),
            ("util", Entry::Tree(util)),
        ]);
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
}
