//! `shelter_proto::git`'s encoders against jj-lib's `GitBackend`: trees and
//! commits written through the backend must be byte-identical to our
//! encodings of the same contents, including the objects jj writes along with
//! a conflicted commit, and `commit_signature` must agree with the backend's
//! `SecureSig`.

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use futures::executor::block_on;
use jj_lib::backend::Backend as _;
use jj_lib::backend::ChangeId;
use jj_lib::backend::Commit;
use jj_lib::backend::CommitId;
use jj_lib::backend::CopyId;
use jj_lib::backend::FileId;
use jj_lib::backend::MillisSinceEpoch;
use jj_lib::backend::SecureSig;
use jj_lib::backend::Signature;
use jj_lib::backend::SymlinkId;
use jj_lib::backend::Timestamp;
use jj_lib::backend::Tree;
use jj_lib::backend::TreeId;
use jj_lib::backend::TreeValue;
use jj_lib::config::StackedConfig;
use jj_lib::git_backend::GitBackend;
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathComponentBuf;
use jj_lib::settings::UserSettings;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pb;
use shelter_proto::pb::tree_entry::Value;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("shl-git-encoding-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Repo {
    _dir: TempDir,
    backend: GitBackend,
}

impl Repo {
    fn new() -> Self {
        let dir = TempDir::new();
        let settings = UserSettings::from_config(StackedConfig::with_defaults()).unwrap();
        let backend =
            GitBackend::init_internal(&settings, dir.path(), gix::hash::Kind::Sha1).unwrap();
        Self { _dir: dir, backend }
    }

    fn format(&self) -> pb::ObjectFormat {
        let backend = &self.backend;
        pb::ObjectFormat {
            name: git::FORMAT_NAME.into(),
            object_id_length: backend.commit_id_length() as u32,
            change_id_length: backend.change_id_length() as u32,
            root_commit_id: bytes(backend.root_commit_id().as_bytes()),
            root_change_id: bytes(backend.root_change_id().as_bytes()),
            empty_tree_id: bytes(backend.empty_tree_id().as_bytes()),
        }
    }

    /// The raw Git object `id` as stored in the backend's Git repository.
    fn raw(&self, id: &[u8]) -> (ObjectKind, Vec<u8>) {
        let git_repo = self.backend.git_repo();
        let object = git_repo
            .find_object(gix::ObjectId::from_bytes_or_panic(id))
            .unwrap();
        let kind = match object.kind {
            gix::object::Kind::Blob => ObjectKind::File,
            gix::object::Kind::Tree => ObjectKind::Tree,
            gix::object::Kind::Commit => ObjectKind::Commit,
            gix::object::Kind::Tag => panic!("unexpected tag {}", hex::encode(id)),
        };
        (kind, object.data.clone())
    }

    fn blob(&self, content: &[u8]) -> Bytes {
        let git_repo = self.backend.git_repo();
        let id = git_repo.write_blob(content).unwrap();
        bytes(id.as_bytes())
    }

    /// Writes `entries` as a tree through the backend and checks that
    /// `encode_tree` produces the same object from them (in the given order).
    fn tree(&self, entries: &[(&str, TreeValue)]) -> TreeId {
        let mut sorted: Vec<(RepoPathComponentBuf, TreeValue)> = entries
            .iter()
            .map(|(name, value)| (RepoPathComponentBuf::new(*name).unwrap(), value.clone()))
            .collect();
        sorted.sort_by(|(a, _), (b, _)| a.cmp(b));
        let tree = Tree::from_sorted_entries(sorted);
        let id = block_on(self.backend.write_tree(RepoPath::root(), &tree)).unwrap();

        let pb_tree = pb::Tree {
            entries: entries
                .iter()
                .map(|(name, value)| pb::TreeEntry {
                    name: (*name).into(),
                    value: Some(pb_value(value)),
                })
                .collect(),
        };
        let payload = git::encode_tree(&pb_tree).unwrap();
        assert_eq!(self.raw(id.as_bytes()), (ObjectKind::Tree, payload.clone()));
        assert_eq!(
            git::object_id(ObjectKind::Tree, &payload, 20).unwrap(),
            id.as_bytes()
        );
        id
    }

    /// Writes `commit` through the backend and checks that `encode_commit`
    /// produces the same object and that every extra object it returns is in
    /// the repository with the same content.
    fn commit(&self, commit: Commit) -> CommitId {
        let (id, written) = block_on(self.backend.write_commit(commit.clone(), None)).unwrap();
        assert_eq!(written, commit);
        let encoded = self.encode(&commit);
        let commit_id = git::object_id(ObjectKind::Commit, &encoded.payload, 20).unwrap();
        assert_eq!(hex::encode(&commit_id), id.hex());
        assert_eq!(
            self.raw(id.as_bytes()),
            (ObjectKind::Commit, encoded.payload.clone())
        );

        if commit.root_tree.is_resolved() {
            let expected_extra = if commit
                .root_tree
                .iter()
                .any(|t| t == self.backend.empty_tree_id())
            {
                vec![(ObjectKind::Tree, Vec::new())]
            } else {
                Vec::new()
            };
            assert_eq!(encoded.extra_objects, expected_extra);
        } else {
            // The README blob, possibly the empty tree, then the `.jjconflict`
            // tree, which is the commit's `tree` header.
            assert!(matches!(encoded.extra_objects.len(), 2 | 3));
            assert_eq!(encoded.extra_objects[0].0, ObjectKind::File);
            let (kind, conflict_tree) = encoded.extra_objects.last().unwrap();
            assert_eq!(*kind, ObjectKind::Tree);
            let conflict_tree_id = git::object_id(ObjectKind::Tree, conflict_tree, 20).unwrap();
            assert!(
                encoded
                    .payload
                    .starts_with(format!("tree {}\n", hex::encode(&conflict_tree_id)).as_bytes())
            );
        }
        for (kind, payload) in &encoded.extra_objects {
            let object_id = git::object_id(*kind, payload, 20).unwrap();
            assert_eq!(&self.raw(&object_id), &(*kind, payload.clone()));
        }

        // Decoding the raw commit gives back the same commit.
        let decoded = git::decode_commit(&commit_id, &encoded.payload, &self.format()).unwrap();
        let mut expected = pb_commit(&commit);
        expected.extra_trees = decoded.extra_trees.clone();
        assert_eq!(decoded, expected);
        assert_eq!(
            decoded.extra_trees.len(),
            usize::from(!commit.root_tree.is_resolved())
        );
        id
    }

    fn encode(&self, commit: &Commit) -> git::EncodedCommit {
        let (kind, first_tree) = self.raw(commit.root_tree.first().as_bytes());
        assert_eq!(kind, ObjectKind::Tree);
        let first_tree = git::decode_tree(&first_tree, 20).unwrap();
        git::encode_commit(&pb_commit(commit), &self.format(), Some(&first_tree)).unwrap()
    }
}

fn bytes(slice: &[u8]) -> Bytes {
    Bytes::copy_from_slice(slice)
}

fn pb_value(value: &TreeValue) -> Value {
    match value {
        TreeValue::File { id, executable, .. } => Value::File(pb::File {
            id: bytes(id.as_bytes()),
            executable: *executable,
        }),
        TreeValue::Symlink(id) => Value::SymlinkId(bytes(id.as_bytes())),
        TreeValue::Tree(id) => Value::TreeId(bytes(id.as_bytes())),
        TreeValue::GitSubmodule(id) => Value::SubmoduleId(bytes(id.as_bytes())),
    }
}

fn pb_signature(signature: &Signature) -> pb::Signature {
    pb::Signature {
        name: signature.name.clone(),
        email: signature.email.clone(),
        timestamp_millis: signature.timestamp.timestamp.0,
        tz_offset_minutes: signature.timestamp.tz_offset,
    }
}

fn pb_commit(commit: &Commit) -> pb::Commit {
    pb::Commit {
        parents: commit
            .parents
            .iter()
            .map(|id| bytes(id.as_bytes()))
            .collect(),
        root_tree: commit
            .root_tree
            .iter()
            .map(|id| bytes(id.as_bytes()))
            .collect(),
        extra_trees: Vec::new(),
        conflict_labels: if commit.conflict_labels.is_resolved() {
            Vec::new()
        } else {
            commit.conflict_labels.iter().cloned().collect()
        },
        change_id: bytes(commit.change_id.as_bytes()),
        description: commit.description.clone(),
        author: Some(pb_signature(&commit.author)),
        committer: Some(pb_signature(&commit.committer)),
        signed: false,
    }
}

fn file(id: &Bytes, executable: bool) -> TreeValue {
    TreeValue::File {
        id: FileId::from_bytes(id),
        executable,
        copy_id: CopyId::placeholder(),
    }
}

fn signature(name: &str, email: &str, seconds: i64, tz_offset: i32) -> Signature {
    Signature {
        name: name.into(),
        email: email.into(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(seconds * 1000),
            tz_offset,
        },
    }
}

fn new_commit(parents: Vec<CommitId>, root_tree: Merge<TreeId>, change: u8) -> Commit {
    Commit {
        parents,
        predecessors: Vec::new(),
        root_tree,
        conflict_labels: Merge::resolved(String::new()),
        change_id: ChangeId::new(vec![change; 16]),
        description: format!("commit {change}\n"),
        author: signature("Alice Example", "alice@example.com", 1_700_000_000, 90),
        committer: signature("Bob Example", "bob@example.com", 1_700_000_100, -420),
        secure_sig: None,
    }
}

fn labels(labels: &[&str]) -> Merge<String> {
    Merge::from_vec(
        labels
            .iter()
            .map(|&label| label.to_owned())
            .collect::<Vec<_>>(),
    )
}

#[test]
fn trees_and_commits_match_git_backend() {
    let repo = Repo::new();
    let hello = repo.blob(b"hello\n");
    let world = repo.blob(b"world\n");
    let link = repo.blob(b"a.b");

    let empty = repo.tree(&[]);
    assert_eq!(&empty, repo.backend.empty_tree_id());
    let sub = repo.tree(&[("inner", file(&hello, false))]);
    // Entries in jj's order, reversed and shuffled: Git order differs from
    // jj's for "a", "a.b", "a/" and "a0".
    let entries = [
        ("a", TreeValue::Tree(sub.clone())),
        ("a-b", file(&hello, true)),
        ("a.b", file(&hello, false)),
        ("a0", file(&world, false)),
        ("link", TreeValue::Symlink(SymlinkId::from_bytes(&link))),
        (
            "sub",
            TreeValue::GitSubmodule(CommitId::from_bytes(&[0x42; 20])),
        ),
        ("ünïcode", file(&world, false)),
    ];
    let base = repo.tree(&entries);
    let mut reversed = entries.clone();
    reversed.reverse();
    assert_eq!(repo.tree(&reversed), base);
    let mut shuffled = entries.clone();
    shuffled.swap(0, 3);
    shuffled.swap(2, 5);
    assert_eq!(repo.tree(&shuffled), base);
    let side1 = repo.tree(&[
        ("a", TreeValue::Tree(sub.clone())),
        ("f", file(&hello, false)),
        // Copied into the `.jjconflict` tree, except entries named like
        // jj's own.
        (".jjconflict-side-0", TreeValue::Tree(sub.clone())),
        ("JJ-CONFLICT-README", file(&world, false)),
    ]);
    let side2 = repo.tree(&[("f", file(&world, false))]);

    let root = repo.backend.root_commit_id().clone();
    let c1 = repo.commit(new_commit(
        vec![root.clone()],
        Merge::resolved(base.clone()),
        1,
    ));
    let c2 = repo.commit(new_commit(
        vec![c1.clone()],
        Merge::resolved(side1.clone()),
        2,
    ));
    let c3 = repo.commit(new_commit(
        vec![c1.clone()],
        Merge::resolved(side2.clone()),
        3,
    ));

    // Merge commit.
    let merge = repo.commit(new_commit(
        vec![c2.clone(), c3.clone()],
        Merge::resolved(side2.clone()),
        4,
    ));

    // Conflicted, with and without labels.
    let three = Merge::from_vec(vec![side1.clone(), base.clone(), side2.clone()]);
    let mut conflicted = new_commit(vec![merge.clone()], three.clone(), 5);
    repo.commit(conflicted.clone());
    conflicted.conflict_labels = labels(&["side \"1\" (destination)", "", "side 2"]);
    conflicted.change_id = ChangeId::new(vec![6; 16]);
    repo.commit(conflicted);

    // Five terms with the empty tree as the first term, empty identities,
    // negative offsets and timestamps, empty description, root parent.
    let five = Merge::from_vec(vec![
        empty.clone(),
        base.clone(),
        side1.clone(),
        sub.clone(),
        side2.clone(),
    ]);
    let mut odd = new_commit(vec![root.clone()], five, 7);
    odd.conflict_labels = labels(&["a", "b", "c", "d", "e"]);
    odd.author = signature("", "", -5, -330);
    odd.committer = signature("Zoë Ünïcode", "zoë@exämple.org", 0, -1);
    odd.description = String::new();
    repo.commit(odd);

    // Resolved empty tree and a description without a final newline.
    let mut empty_commit = new_commit(vec![c3], Merge::resolved(empty), 8);
    empty_commit.description = "no newline\n\nünïcode".into();
    repo.commit(empty_commit);
}

#[test]
fn signature_matches_git_backend() {
    let repo = Repo::new();
    let root = repo.backend.root_commit_id().clone();
    let commit = new_commit(
        vec![root],
        Merge::resolved(repo.backend.empty_tree_id().clone()),
        9,
    );
    let mut signed_data = Vec::new();
    let mut sign = |data: &[u8]| -> jj_lib::signing::SignResult<Vec<u8>> {
        signed_data = data.to_vec();
        Ok(b"--- JJ-TEST-SIGNATURE ---\nKEY: \n0123abcd\n".to_vec())
    };
    let (id, written) =
        block_on(repo.backend.write_commit(commit.clone(), Some(&mut sign))).unwrap();
    let unsigned = repo.encode(&commit).payload;
    assert_eq!(signed_data, unsigned);
    assert_eq!(
        written.secure_sig,
        Some(SecureSig {
            data: unsigned.clone(),
            sig: b"--- JJ-TEST-SIGNATURE ---\nKEY: \n0123abcd\n".to_vec(),
        })
    );

    let read = block_on(repo.backend.read_commit(&id)).unwrap();
    let secure_sig = read.secure_sig.expect("signed commit");
    let (kind, raw) = repo.raw(id.as_bytes());
    assert_eq!(kind, ObjectKind::Commit);
    assert_eq!(
        git::commit_signature(&raw).unwrap(),
        Some((secure_sig.data.clone(), secure_sig.sig))
    );
    assert_eq!(secure_sig.data, unsigned);
    let decoded = git::decode_commit(id.as_bytes(), &raw, &repo.format()).unwrap();
    assert!(decoded.signed);

    // An unsigned commit has no signature on either side.
    let unsigned_id = repo.commit(commit);
    let read = block_on(repo.backend.read_commit(&unsigned_id)).unwrap();
    assert_eq!(read.secure_sig, None);
    assert_eq!(
        git::commit_signature(&repo.raw(unsigned_id.as_bytes()).1).unwrap(),
        None
    );
}
