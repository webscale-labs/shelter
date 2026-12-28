//! Project reads through jj: [`Snapshot`](crate::server::repo::snapshot::Snapshot) and
//! `ShelterBackend` on pushed fixtures.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use futures::AsyncReadExt as _;
use jj_lib::backend;
use jj_lib::backend::Backend as _;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::backend::CopyId;
use jj_lib::backend::MillisSinceEpoch;
use jj_lib::backend::Signature;
use jj_lib::backend::Timestamp;
use jj_lib::backend::TreeId;
use jj_lib::backend::TreeValue;
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathComponentBuf;
use prost::Message as _;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use treat::axum::Router;
use treat::axum::http::StatusCode;

use super::objects::{Objects, ROOT, change, git_format};

use super::{TestStore, body_bytes, call, create_project, noise};
use crate::AppState;
use crate::server::error::ApiError;
use crate::server::permits::MemoryShare;
use crate::server::project::Limits;
use crate::server::project::Project;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::jj_repo;
use crate::server::repo::job;
use crate::server::repo::merges::TooComplex;
use crate::server::repo::snapshot::ResolveError;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;
use crate::server::storage::now_millis;

const PATH: &str = "alice/reads";
const PROJECT: &str = "/api/shelter/v1/projects/alice/reads";

struct Fixture {
    store: TestStore,
    state: AppState,
    app: Router,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_limits(Limits::default()).await
    }

    async fn with_limits(limits: Limits) -> Self {
        let store = TestStore::new().await;
        let state = store.state(limits).await;
        let app = super::router(state.clone());
        create_project(&app, PATH).await;
        // The reads under test include conflicted commits on `main`.
        let rules = super::TrunkRules {
            admin_push: true,
            signed: false,
            no_conflicts: false,
        };
        super::set_trunk_rules(&state, PATH, rules).await;
        Self { store, state, app }
    }

    fn path() -> ProjectPath {
        ProjectPath::parse(PATH).unwrap()
    }

    async fn project(&self) -> Arc<Project> {
        self.state.registry.get(&Self::path()).await.unwrap()
    }

    /// Publishes an operation that sets the bookmark `name` to the merge `terms`, which pushes
    /// cannot write; another jj client's view can hold one.
    async fn set_conflicted_bookmark(&self, name: &str, terms: Vec<Bytes>) {
        let project = self.project().await;
        project.refresh().await.unwrap();
        let current = project.current_op();
        let seq = current.seq + 1;
        let mut view = current.view.clone().unwrap();
        view.op_seq = seq;
        view.bookmarks.retain(|named| named.name != name);
        view.bookmarks.push(pb::Ref {
            name: name.to_owned(),
            target: Some(pb::RefTarget { terms }),
        });
        view.bookmarks.sort_by(|a, b| a.name.cmp(&b.name));
        let op = pb::StoredOperation {
            seq,
            timestamp_millis: now_millis(),
            description: format!("conflicted {name}"),
            client: "test".into(),
            view: Some(view),
            packs: current.packs.clone(),
            changes: vec![],
            added_packs: vec![],
            ..Default::default()
        };
        assert!(
            self.store
                .storage
                .publish_op(project.id, &op)
                .await
                .unwrap()
        );
    }

    async fn snapshot(&self) -> Snapshot {
        self.state.registry.snapshot(&Self::path()).await.unwrap()
    }

    async fn snapshot_at(&self, seq: u64) -> Snapshot {
        self.state
            .registry
            .snapshot_at(&Self::path(), seq)
            .await
            .unwrap()
    }

    /// Pushes `objects` and forces the bookmarks and tags to the given commits. Returns the
    /// sequence number of the push's operation.
    async fn push(
        &self,
        objects: Objects,
        bookmarks: &[(&str, &Bytes)],
        tags: &[(&str, &Bytes)],
    ) -> u64 {
        let update = |(name, id): &(&str, &Bytes)| pb::RefUpdate {
            name: (*name).to_owned(),
            expected: None,
            new_target: Some(pb::RefTarget::normal((*id).clone())),
            force: true,
        };
        let request = pb::PushRequest {
            pack: objects.finish(),
            bookmarks: bookmarks.iter().map(update).collect(),
            tags: tags.iter().map(update).collect(),
            client: "test".into(),
            ..Default::default()
        };
        let (status, body) = call(
            &self.app,
            "POST",
            &format!("{PROJECT}/push"),
            request.encode_to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let response = pb::PushResponse::decode(body).unwrap();
        assert!(response.accepted, "{}", response.message);
        for result in &response.results {
            assert_eq!(result.outcome(), Outcome::Updated, "{}", result.message);
        }
        response.op_seq
    }
}

fn commit_id(id: &Bytes) -> CommitId {
    CommitId::from_bytes(id)
}

/// Runs jj work as a job, where jj's store may wait for the backend.
async fn with_repo<T: Send + 'static>(
    snapshot: &Snapshot,
    body: impl FnOnce(&Arc<ReadonlyRepo>) -> T + Send + 'static,
) -> T {
    snapshot.with_repo(body).await.unwrap()
}

#[tokio::test]
async fn resolves_refs_prefixes_and_trunk() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "first");
    let b = objects.commit(2, &[&a], &tree, "second");
    fixture
        .push(objects, &[("main", &b), ("topic", &a)], &[("v1", &a)])
        .await;

    let snapshot = fixture.snapshot().await;
    let refs = snapshot.refs();
    let names = |refs: &[crate::server::repo::snapshot::NamedRef]| {
        refs.iter().map(|r| r.name.clone()).collect::<Vec<_>>()
    };
    assert_eq!(names(&refs.bookmarks), ["main", "topic"]);
    assert_eq!(names(&refs.tags), ["v1"]);
    assert!(refs.bookmarks.iter().all(|r| !r.is_conflicted()));

    assert_eq!(snapshot.resolve("main").await.unwrap(), commit_id(&b));
    assert_eq!(snapshot.resolve("v1").await.unwrap(), commit_id(&a));
    assert_eq!(snapshot.resolve("trunk()").await.unwrap(), commit_id(&b));
    assert_eq!(snapshot.resolve("main-").await.unwrap(), commit_id(&a));
    assert_eq!(
        snapshot.resolve(&hex::encode(&a)[..12]).await.unwrap(),
        commit_id(&a)
    );
    assert_eq!(
        snapshot.resolve(&change(2)[..8]).await.unwrap(),
        commit_id(&b)
    );

    let info = snapshot.commit(&commit_id(&b)).await.unwrap();
    assert_eq!(info.change_id, ChangeId::new(vec![2; 16]));
    assert_eq!(info.parents, [commit_id(&a)]);
    assert_eq!(info.description, "second\n");
    assert_eq!(info.author.email, "alice@example.com");
    assert_eq!(
        info.author.timestamp.timestamp,
        MillisSinceEpoch(1_700_000_000_000)
    );
    assert_eq!(info.author.timestamp.tz_offset, 60);
    assert!(!info.conflicted && !info.divergent && !info.signed);
    // The shortest prefixes resolve back to the commit.
    assert!(info.commit_prefix_len >= 1 && info.change_prefix_len >= 1);
    let prefix = &info.id.hex()[..info.commit_prefix_len];
    assert_eq!(snapshot.resolve(prefix).await.unwrap(), commit_id(&b));
    let prefix = &info.change_id.reverse_hex()[..info.change_prefix_len];
    assert_eq!(snapshot.resolve(prefix).await.unwrap(), commit_id(&b));

    assert!(matches!(
        snapshot.resolve("nope").await,
        Err(ResolveError::NotFound(name)) if name == "nope"
    ));
    assert!(matches!(
        snapshot.resolve("none()").await,
        Err(ResolveError::NotFound(_))
    ));
    assert!(matches!(
        snapshot.resolve("::main").await,
        Err(ResolveError::TooMany(_))
    ));
    assert!(matches!(
        snapshot.resolve("main &").await,
        Err(ResolveError::Parse(_))
    ));
    assert!(matches!(
        snapshot.resolve("nofn()").await,
        Err(ResolveError::Parse(_))
    ));
}

#[tokio::test]
async fn ambiguous_prefixes_and_divergent_changes() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    // Change IDs `[0x10; 16]` and `[0x11; 16]` both start with `y` in reverse hex.
    let first = objects.commit(0x10, &[], &tree, "first");
    let second = objects.commit(0x11, &[], &tree, "second");
    // Commits until two commit IDs share their first hex digit.
    let mut commits: Vec<Bytes> = vec![first.clone(), second.clone()];
    let mut seed = 0x20;
    let shared = loop {
        let id = objects.commit(seed, &[], &tree, "filler");
        seed += 1;
        let digit = hex::encode(&id)[..1].to_owned();
        let clash = commits.iter().any(|other| hex::encode(other)[..1] == digit);
        commits.push(id);
        if clash {
            break digit;
        }
    };
    // Two commits of change `[0x40; 16]`, both visible.
    let left = objects.commit(0x40, &[], &tree, "left");
    let right = objects.commit(0x40, &[], &tree, "right");
    let names: Vec<String> = (0..commits.len()).map(|i| format!("c{i}")).collect();
    let mut bookmarks: Vec<(&str, &Bytes)> = names
        .iter()
        .map(String::as_str)
        .zip(commits.iter())
        .collect();
    bookmarks.push(("left", &left));
    bookmarks.push(("right", &right));
    fixture.push(objects, &bookmarks, &[]).await;

    let snapshot = fixture.snapshot().await;
    assert!(matches!(
        snapshot.resolve(&shared).await,
        Err(ResolveError::Ambiguous(prefix)) if prefix == shared
    ));
    assert!(matches!(
        snapshot.resolve("y").await,
        Err(ResolveError::Ambiguous(prefix)) if prefix == "y"
    ));
    let change = change(0x40);
    match snapshot.resolve(&change).await {
        Err(ResolveError::Divergent {
            symbol,
            mut commits,
        }) => {
            assert_eq!(symbol, change);
            commits.sort();
            let mut expected = vec![commit_id(&left), commit_id(&right)];
            expected.sort();
            assert_eq!(commits, expected);
        }
        other => panic!("expected a divergent change, got {other:?}"),
    }
    let info = snapshot.commit(&commit_id(&left)).await.unwrap();
    assert!(info.divergent);
    // A commit ID still names one of them.
    assert_eq!(
        snapshot.resolve(&hex::encode(&left)).await.unwrap(),
        commit_id(&left)
    );
}

#[tokio::test]
async fn conflicted_bookmarks_are_kept_as_merges() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let base = objects.commit(1, &[], &tree, "base");
    let left = objects.commit(2, &[&base], &tree, "left");
    let right = objects.commit(3, &[&base], &tree, "right");
    fixture
        .push(objects, &[("main", &left), ("other", &right)], &[])
        .await;

    // Pushes cannot write conflicted targets; another jj client's view can hold one.
    let project = fixture.state.registry.get(&Fixture::path()).await.unwrap();
    let current = project.current_op();
    let seq = current.seq + 1;
    let mut view = current.view.clone().unwrap();
    view.op_seq = seq;
    view.bookmarks[0].target = Some(pb::RefTarget {
        terms: vec![left.clone(), base.clone(), right.clone()],
    });
    let op = pb::StoredOperation {
        seq,
        timestamp_millis: now_millis(),
        description: "conflicted main".into(),
        client: "test".into(),
        view: Some(view),
        packs: current.packs.clone(),
        changes: vec![],
        added_packs: vec![],
        ..Default::default()
    };
    assert!(
        fixture
            .store
            .storage
            .publish_op(project.id, &op)
            .await
            .unwrap()
    );

    let snapshot = fixture.snapshot().await;
    assert_eq!(snapshot.op_seq(), seq);
    let main = &snapshot.refs().bookmarks[0];
    assert_eq!(main.name, "main");
    assert!(main.is_conflicted());
    assert_eq!(
        main.target.as_merge(),
        &Merge::from_vec(vec![
            Some(commit_id(&left)),
            Some(commit_id(&base)),
            Some(commit_id(&right)),
        ])
    );
    match snapshot.resolve("main").await {
        Err(ResolveError::ConflictedRef {
            kind,
            name,
            mut targets,
        }) => {
            assert_eq!((kind, name.as_str()), ("bookmark", "main"));
            targets.sort();
            let mut expected = vec![commit_id(&left), commit_id(&right)];
            expected.sort();
            assert_eq!(targets, expected);
        }
        other => panic!("expected a conflicted bookmark, got {other:?}"),
    }
    // Both added terms are visible heads.
    let page = snapshot.evaluate("heads(all())", 0, 10).await.unwrap();
    assert_eq!(page.items.len(), 2);
}

#[tokio::test]
async fn evaluate_pages_through_ancestors() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "a");
    let b = objects.commit(2, &[&a], &tree, "b");
    let c = objects.commit(3, &[&b], &tree, "c");
    fixture.push(objects, &[("main", &c)], &[]).await;

    let snapshot = fixture.snapshot().await;
    let page = snapshot.evaluate("::main", 0, 2).await.unwrap();
    let ids: Vec<CommitId> = page.items.iter().map(|info| info.id.clone()).collect();
    assert_eq!(ids, [commit_id(&c), commit_id(&b)]);
    assert!(page.more);
    let page = snapshot.evaluate("::main", 2, 2).await.unwrap();
    let ids: Vec<CommitId> = page.items.iter().map(|info| info.id.clone()).collect();
    assert_eq!(ids, [commit_id(&a), CommitId::from_bytes(&ROOT)]);
    assert!(!page.more);
    let page = snapshot.evaluate("::main", 4, 2).await.unwrap();
    assert!(page.items.is_empty() && !page.more);

    let page = snapshot.evaluate("::main", 0, 100).await.unwrap();
    assert_eq!(page.items.len(), 4);
    assert!(!page.more);
    assert!(matches!(
        snapshot.evaluate("main &", 0, 10).await,
        Err(ResolveError::Parse(_))
    ));
    // jj evaluates the revset but rejects it: a user error, not an internal one.
    let err = snapshot
        .evaluate("exactly(::main, 1)", 0, 10)
        .await
        .unwrap_err();
    assert!(matches!(err, ResolveError::Evaluation(_)), "{err:?}");
    assert_eq!(ApiError::from(err).status, StatusCode::BAD_REQUEST);
}

/// A conflicted commit as jj's Git backend writes it: three root trees with labels.
#[tokio::test]
async fn conflicted_commits_read_through_the_backend() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let side1 = objects.tree(&[("a.txt", b"left\n")]);
    let base_tree = objects.tree(&[("a.txt", b"base\n")]);
    let side2 = objects.tree(&[("a.txt", b"right\n")]);
    let parent = objects.commit(1, &[], &base_tree, "base");
    let signature = pb::Signature {
        name: "Alice".into(),
        email: "alice@example.com".into(),
        timestamp_millis: 1_700_000_000_000,
        tz_offset_minutes: 0,
    };
    let labels = vec!["left".to_owned(), "base".to_owned(), "right".to_owned()];
    let commit = pb::Commit {
        parents: vec![parent.clone()],
        root_tree: vec![side1.clone(), base_tree.clone(), side2.clone()],
        conflict_labels: labels.clone(),
        change_id: Bytes::from(vec![5; 16]),
        description: "conflict\n".into(),
        author: Some(signature.clone()),
        committer: Some(signature),
        ..Default::default()
    };
    let first = git::decode_tree(&tree_payload("a.txt", b"left\n"), 20).unwrap();
    let encoded = git::encode_commit(&commit, &git_format(), Some(&first)).unwrap();
    for (kind, payload) in &encoded.extra_objects {
        if !payload.is_empty() {
            objects.raw(*kind, payload);
        }
    }
    let id = objects.raw(ObjectKind::Commit, &encoded.payload);
    fixture.push(objects, &[("main", &id)], &[]).await;

    let snapshot = fixture.snapshot().await;
    let commit_id = commit_id(&id);
    let read = with_repo(&snapshot, move |repo| repo.store().get_commit(&commit_id)).await;
    let read = read.unwrap();
    assert!(read.has_conflict());
    assert_eq!(
        read.tree_ids(),
        &Merge::from_vec(vec![
            TreeId::from_bytes(&side1),
            TreeId::from_bytes(&base_tree),
            TreeId::from_bytes(&side2),
        ])
    );
    assert_eq!(read.store_commit().conflict_labels, Merge::from_vec(labels));
    assert_eq!(read.change_id(), &ChangeId::new(vec![5; 16]));
    let info = snapshot.commit(read.id()).await.unwrap();
    assert!(info.conflicted);
    // A resolved commit has the resolved empty label, like jj's Git backend gives it.
    let parent_id = CommitId::from_bytes(&parent);
    let parent = with_repo(&snapshot, move |repo| repo.store().get_commit(&parent_id))
        .await
        .unwrap();
    assert_eq!(
        parent.store_commit().conflict_labels,
        Merge::resolved(String::new())
    );
}

fn tree_payload(name: &str, content: &[u8]) -> Vec<u8> {
    let file = git::object_id(ObjectKind::File, content, 20).unwrap();
    let mut payload = format!("100644 {name}\0").into_bytes();
    payload.extend_from_slice(&file);
    payload
}

#[tokio::test]
async fn older_operations_keep_their_view() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "a");
    let first = fixture.push(objects, &[("main", &a)], &[]).await;
    assert_eq!(
        fixture.snapshot().await.resolve("main").await.unwrap(),
        commit_id(&a)
    );

    let mut objects = Objects::new();
    let b = objects.commit(2, &[&a], &tree, "b");
    let second = fixture.push(objects, &[("main", &b)], &[]).await;
    assert!(second > first);

    let current = fixture.snapshot().await;
    assert_eq!(current.op_seq(), second);
    assert_eq!(current.resolve("main").await.unwrap(), commit_id(&b));
    let older = fixture.snapshot_at(first).await;
    assert_eq!(older.op_seq(), first);
    assert_eq!(older.resolve("main").await.unwrap(), commit_id(&a));
    // `b` is not visible at the older operation, but jj knows it as a hidden commit.
    let page = older.evaluate("all()", 0, 10).await.unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(
        older.resolve(&hex::encode(&b)).await.unwrap(),
        commit_id(&b)
    );
    assert!(
        older
            .evaluate("hidden()", 0, 10)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    // Each Shelter operation is one jj operation that names it.
    let attribute = older.repo().operation().metadata().attributes["shelter.op_seq"].clone();
    assert_eq!(attribute, first.to_string());

    let missing = fixture
        .state
        .registry
        .snapshot_at(&Fixture::path(), second + 10)
        .await;
    assert_eq!(missing.err().unwrap().code, "operation_not_found");
}

fn signature(millis: i64) -> Signature {
    Signature {
        name: "Shelter".into(),
        email: "shelter@example.com".into(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(millis),
            tz_offset: -300,
        },
    }
}

/// Objects jj writes go to the scratch store and read back.
#[tokio::test]
async fn backend_writes_round_trip_through_the_scratch_store() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let side1 = objects.tree(&[("a.txt", b"left\n")]);
    let base_tree = objects.tree(&[("a.txt", b"base\n")]);
    let side2 = objects.tree(&[("a.txt", b"right\n")]);
    let parent = objects.commit(1, &[], &base_tree, "base");
    fixture.push(objects, &[("main", &parent)], &[]).await;

    let snapshot = fixture.snapshot().await;
    let parent = commit_id(&parent);
    let conflict = Merge::from_vec(vec![
        TreeId::from_bytes(&side1),
        TreeId::from_bytes(&base_tree),
        TreeId::from_bytes(&side2),
    ]);
    with_repo(&snapshot, move |repo| {
        futures::executor::block_on(async {
            let backend = repo.store().backend();
            let root = RepoPath::root();
            let mut content: &[u8] = b"new\n";
            let file = backend.write_file(root, &mut content).await.unwrap();
            let link = backend.write_symlink(root, "a.txt").await.unwrap();
            let tree = backend::Tree::from_sorted_entries(vec![
                (
                    RepoPathComponentBuf::new("link").unwrap(),
                    TreeValue::Symlink(link.clone()),
                ),
                (
                    RepoPathComponentBuf::new("new.txt").unwrap(),
                    TreeValue::File {
                        id: file.clone(),
                        executable: true,
                        copy_id: CopyId::placeholder(),
                    },
                ),
            ]);
            let tree_id = backend.write_tree(root, &tree).await.unwrap();
            assert_eq!(backend.read_tree(root, &tree_id).await.unwrap(), tree);
            let mut read = String::new();
            backend
                .read_file(root, &file)
                .await
                .unwrap()
                .read_to_string(&mut read)
                .await
                .unwrap();
            assert_eq!(read, "new\n");
            assert_eq!(backend.read_symlink(root, &link).await.unwrap(), "a.txt");

            let commit = backend::Commit {
                parents: vec![parent.clone()],
                predecessors: vec![],
                root_tree: Merge::resolved(tree_id),
                conflict_labels: Merge::resolved(String::new()),
                change_id: ChangeId::new(vec![9; 16]),
                description: "scratch\n".into(),
                author: signature(1_700_000_000_123),
                committer: signature(1_700_000_000_456),
                secure_sig: None,
            };
            let (id, written) = backend.write_commit(commit, None).await.unwrap();
            // Git keeps whole seconds; jj gets the commit as it reads back.
            assert_eq!(
                written.committer.timestamp.timestamp,
                MillisSinceEpoch(1_700_000_000_000)
            );
            assert_eq!(backend.read_commit(&id).await.unwrap(), written);

            let commit = backend::Commit {
                parents: vec![parent.clone()],
                predecessors: vec![],
                root_tree: conflict.clone(),
                conflict_labels: Merge::from_vec(vec![
                    "left".to_owned(),
                    "base".to_owned(),
                    "right".to_owned(),
                ]),
                change_id: ChangeId::new(vec![10; 16]),
                description: "merged\n".into(),
                author: signature(1_700_000_000_000),
                committer: signature(1_700_000_000_000),
                secure_sig: None,
            };
            let (id, written) = backend.write_commit(commit.clone(), None).await.unwrap();
            assert_eq!(written, commit);
            assert_eq!(backend.read_commit(&id).await.unwrap(), commit);
            // jj's store sees the commit too.
            let stored = repo.store().get_commit_async(&id).await.unwrap();
            assert!(stored.has_conflict());
            assert!(!repo.index().has_id(&id).unwrap());
        })
    })
    .await;
}

/// A prune drops commits the jj index lists; the next read rebuilds the cache.
#[tokio::test]
async fn pruned_commits_rebuild_the_cache() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "dropped");
    fixture.push(objects, &[("main", &a)], &[]).await;
    fixture.snapshot().await;
    let mut objects = Objects::new();
    let b = objects.commit(2, &[], &tree, "kept");
    fixture.push(objects, &[("main", &b)], &[]).await;
    let snapshot = fixture.snapshot().await;
    let a_hex = hex::encode(&a);
    let a_id = commit_id(&a);
    let indexed = with_repo(&snapshot, move |repo| repo.index().has_id(&a_id).unwrap()).await;
    assert!(indexed);
    drop(snapshot);

    let report =
        crate::server::prune::prune(fixture.store.storage.clone(), &Fixture::path(), false)
            .await
            .unwrap();
    assert!(report.removed_objects > 0);

    // This process picks up the prune; so does a new one.
    let new_state = fixture.store.state(Limits::default()).await;
    for registry in [&fixture.state.registry, &new_state.registry] {
        let snapshot = registry.snapshot(&Fixture::path()).await.unwrap();
        assert_eq!(snapshot.resolve("main").await.unwrap(), commit_id(&b));
        assert!(matches!(
            snapshot.resolve(&a_hex).await,
            Err(ResolveError::NotFound(_))
        ));
        let a_id = commit_id(&a);
        let indexed = with_repo(&snapshot, move |repo| repo.index().has_id(&a_id).unwrap()).await;
        assert!(!indexed);
    }
}

/// A signature header, as `git commit -S` writes it.
const GPGSIG: &str =
    "gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n -----END PGP SIGNATURE-----\n";

/// Signed and merge commits read through the backend, and every object read the same through
/// `ShelterBackend` and jj's `GitBackend`.
#[tokio::test]
async fn backend_reads_equal_jj_git_backend_reads() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let left_tree = objects.tree(&[("a.txt", b"left\n")]);
    let right_tree = objects.tree(&[("b.txt", b"right\n")]);
    let base_tree = objects.tree(&[("a.txt", b"base\n")]);
    let base = objects.commit(1, &[], &left_tree, "base");
    let left = objects.commit(2, &[&base], &left_tree, "left");
    let right = objects.commit(3, &[&base], &right_tree, "right");
    let merge = objects.commit_with(4, &[&left, &right], &right_tree, 1_700_000_100, "", "merge");
    let signed = objects.commit_with(5, &[&merge], &right_tree, 1_700_000_200, GPGSIG, "signed");
    // A conflicted commit, as jj writes it.
    let pb_signature = pb::Signature {
        name: "Alice".into(),
        email: "alice@example.com".into(),
        timestamp_millis: 1_700_000_300_000,
        tz_offset_minutes: 60,
    };
    let conflict = pb::Commit {
        parents: vec![signed.clone()],
        root_tree: vec![left_tree.clone(), base_tree, right_tree.clone()],
        conflict_labels: vec!["left".into(), "base".into(), "right".into()],
        change_id: Bytes::from(vec![6; 16]),
        description: "conflict\n".into(),
        author: Some(pb_signature.clone()),
        committer: Some(pb_signature),
        ..Default::default()
    };
    let first = git::decode_tree(&tree_payload("a.txt", b"left\n"), 20).unwrap();
    let encoded = git::encode_commit(&conflict, &git_format(), Some(&first)).unwrap();
    for (kind, payload) in &encoded.extra_objects {
        if !payload.is_empty() {
            objects.raw(*kind, payload);
        }
    }
    let conflicted = objects.raw(ObjectKind::Commit, &encoded.payload);
    let written = objects.written().to_vec();
    fixture.push(objects, &[("main", &conflicted)], &[]).await;

    let snapshot = fixture.snapshot().await;
    let info = snapshot.commit(&commit_id(&merge)).await.unwrap();
    assert_eq!(info.parents, [commit_id(&left), commit_id(&right)]);
    assert!(matches!(
        snapshot.resolve(&format!("{}-", hex::encode(&merge))).await,
        Err(ResolveError::TooMany(_))
    ));
    let info = snapshot.commit(&commit_id(&signed)).await.unwrap();
    assert!(info.signed);
    let page = snapshot.evaluate("::main", 0, 10).await.unwrap();
    assert!(page.items.iter().any(|info| info.signed));

    let signed_payload = written
        .iter()
        .find(|(kind, payload)| {
            *kind == ObjectKind::Commit && git::object_id(*kind, payload, 20).unwrap() == signed
        })
        .unwrap()
        .1
        .clone();
    let expected_sig = git::commit_signature(&signed_payload).unwrap().unwrap();
    let git_dir = shelter_testing::temp_dir();
    let git_path = git_dir.path().to_owned();
    let ids = (base, left, right, merge, signed, conflicted);
    with_repo(&snapshot, move |repo| {
        let settings = jj_repo::settings().unwrap();
        let git_backend = jj_lib::git_backend::GitBackend::init_internal(
            &settings,
            &git_path,
            gix::hash::Kind::Sha1,
        )
        .unwrap();
        use gix::objs::Write as _;
        let git_repo = git_backend.git_repo();
        for (kind, payload) in &written {
            let kind = match kind {
                ObjectKind::Commit => gix::object::Kind::Commit,
                ObjectKind::Tree => gix::object::Kind::Tree,
                ObjectKind::File | ObjectKind::Symlink => gix::object::Kind::Blob,
            };
            git_repo.write_buf(kind, payload).unwrap();
        }
        let shelter = repo.store().backend();
        futures::executor::block_on(async {
            let (base, left, right, merge, signed, conflicted) = ids;
            for id in [&base, &left, &right, &merge, &signed, &conflicted] {
                let id = commit_id(id);
                let ours = shelter.read_commit(&id).await.unwrap();
                let theirs = git_backend.read_commit(&id).await.unwrap();
                assert_eq!(ours, theirs, "commit {}", id.hex());
                for tree in ours.root_tree.iter() {
                    let root = RepoPath::root();
                    assert_eq!(
                        shelter.read_tree(root, tree).await.unwrap(),
                        git_backend.read_tree(root, tree).await.unwrap()
                    );
                }
            }
            let sig = shelter
                .read_commit(&commit_id(&signed))
                .await
                .unwrap()
                .secure_sig
                .unwrap();
            assert_eq!((sig.data, sig.sig), expected_sig);
            let merge = shelter.read_commit(&commit_id(&merge)).await.unwrap();
            assert_eq!(merge.parents, [commit_id(&left), commit_id(&right)]);
            let conflicted = shelter.read_commit(&commit_id(&conflicted)).await.unwrap();
            assert_eq!(conflicted.root_tree.num_sides(), 2);
        });
    })
    .await;
}

#[tokio::test]
async fn trunk_falls_back_to_root_and_takes_the_latest_term() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let older = objects.commit_with(1, &[], &tree, 1_700_000_100, "", "older");
    let newer = objects.commit_with(2, &[], &tree, 1_700_000_200, "", "newer");
    fixture
        .push(
            objects,
            &[("other", &older), ("next", &newer)],
            &[("v1", &older)],
        )
        .await;
    let snapshot = fixture.snapshot().await;
    // No `main`: trunk() is the root commit, like jj's.
    let root = CommitId::from_bytes(&ROOT);
    assert_eq!(snapshot.resolve("trunk()").await.unwrap(), root);
    // Tags are immutable heads; `next` is mutable.
    let mutable = snapshot.evaluate("mutable()", 0, 10).await.unwrap();
    let ids: Vec<CommitId> = mutable.items.iter().map(|info| info.id.clone()).collect();
    assert_eq!(ids, [commit_id(&newer)]);
    assert_eq!(
        snapshot
            .resolve("immutable_heads() ~ root()")
            .await
            .unwrap(),
        commit_id(&older)
    );
    assert_eq!(
        snapshot
            .evaluate("visible()", 0, 10)
            .await
            .unwrap()
            .items
            .len(),
        3
    );
    assert!(
        snapshot
            .evaluate("mine()", 0, 10)
            .await
            .unwrap()
            .items
            .is_empty()
    );

    // A conflicted `main`: trunk() is its latest added term.
    fixture
        .set_conflicted_bookmark("main", vec![older.clone(), Bytes::new(), newer.clone()])
        .await;
    let snapshot = fixture.snapshot().await;
    assert_eq!(
        snapshot.resolve("trunk()").await.unwrap(),
        commit_id(&newer)
    );
}

/// Only added terms of a conflicted ref are visible; every stored commit is known, as hidden if
/// no ref reaches it, whatever reads came before.
#[tokio::test]
async fn removed_terms_and_unreferenced_commits_are_hidden() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let base = objects.commit(1, &[], &tree, "base");
    let left = objects.commit(2, &[], &tree, "left");
    let right = objects.commit(3, &[], &tree, "right");
    let dropped = objects.commit(4, &[], &tree, "dropped");
    // Before any read, `tmp` points at `dropped`, then moves away.
    fixture.push(objects, &[("tmp", &dropped)], &[]).await;
    fixture.push(Objects::new(), &[("tmp", &left)], &[]).await;
    // `base` is only a removed term of `main`.
    fixture
        .set_conflicted_bookmark("main", vec![left.clone(), base.clone(), right.clone()])
        .await;

    let snapshot = fixture.snapshot().await;
    let page = snapshot.evaluate("all()", 0, 10).await.unwrap();
    let mut ids: Vec<CommitId> = page.items.iter().map(|info| info.id.clone()).collect();
    ids.sort();
    let mut expected = vec![
        commit_id(&left),
        commit_id(&right),
        CommitId::from_bytes(&ROOT),
    ];
    expected.sort();
    assert_eq!(ids, expected);
    // Hidden but known.
    assert_eq!(
        snapshot.resolve(&hex::encode(&base)).await.unwrap(),
        commit_id(&base)
    );
    assert_eq!(
        snapshot.resolve(&hex::encode(&dropped)).await.unwrap(),
        commit_id(&dropped)
    );
}

#[tokio::test]
async fn unknown_commits_and_pruned_operations_are_not_found() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "dropped");
    let first = fixture.push(objects, &[("main", &a)], &[]).await;
    let mut objects = Objects::new();
    let b = objects.commit(2, &[], &tree, "kept");
    fixture.push(objects, &[("main", &b)], &[]).await;

    let snapshot = fixture.snapshot().await;
    let err = snapshot
        .commit(&CommitId::new(vec![0xab; 20]))
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::NOT_FOUND, "object_not_found")
    );
    let err = ApiError::from(snapshot.resolve("nope").await.unwrap_err());
    assert_eq!(err.status, StatusCode::NOT_FOUND);
    drop(snapshot);

    crate::server::prune::prune(fixture.store.storage.clone(), &Fixture::path(), false)
        .await
        .unwrap();
    let err = fixture
        .state
        .registry
        .snapshot_at(&Fixture::path(), first)
        .await
        .err()
        .unwrap();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::NOT_FOUND, "operation_not_found")
    );
}

/// Sets a flag when dropped, at the end of a job.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn timed_out_and_abandoned_jobs_stop_and_free_their_permits() {
    let limits = Limits {
        revset_timeout: Duration::ZERO,
        ..Limits::default()
    };
    let fixture = Fixture::with_limits(limits.clone()).await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "a");
    fixture.push(objects, &[("main", &a)], &[]).await;
    let snapshot = fixture.snapshot().await;
    let project = fixture.project().await;
    let permits = |project: &Project| {
        (
            project.caches().jj_jobs.available_permits(),
            project.jj.jobs().available_permits(),
        )
    };
    let all = (limits.jj_jobs, limits.jj_project_jobs);

    let err = snapshot.resolve("description(a)").await.unwrap_err();
    assert!(matches!(err, ResolveError::Timeout), "{err:?}");
    assert_eq!(ApiError::from(err).status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(matches!(
        snapshot.evaluate("::main", 0, 10).await,
        Err(ResolveError::Timeout)
    ));
    assert_eq!(permits(&project), all);

    // A timed-out job stops before the call settles.
    let stopped = Arc::new(AtomicBool::new(false));
    let flag = stopped.clone();
    let result: Result<(), ApiError> =
        job::run(&project, Some(Duration::from_millis(50)), move || {
            let _stopped = SetOnDrop(flag);
            loop {
                job::check()?;
                std::thread::sleep(Duration::from_millis(1));
            }
        })
        .await;
    assert_eq!(result.unwrap_err().code, "timeout");
    assert!(stopped.load(Ordering::SeqCst));
    assert_eq!(permits(&project), all);

    // An abandoned job is cancelled; it keeps its permits until it stops.
    let stopped = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicUsize::new(0));
    let (flag, count, running) = (stopped.clone(), started.clone(), project.clone());
    let task = tokio::spawn(async move {
        job::run(&running, None, move || -> Result<(), ApiError> {
            let _stopped = SetOnDrop(flag);
            count.fetch_add(1, Ordering::SeqCst);
            loop {
                job::check()?;
                std::thread::sleep(Duration::from_millis(1));
            }
        })
        .await
    });
    while started.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(permits(&project), (all.0 - 1, all.1 - 1));
    task.abort();
    for _ in 0..1000 {
        if stopped.load(Ordering::SeqCst) && permits(&project) == all {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(stopped.load(Ordering::SeqCst));
    assert_eq!(permits(&project), all);
}

#[tokio::test]
async fn scratch_writes_stay_within_one_budget_and_end_with_the_job() {
    let limits = Limits {
        jj_scratch_bytes: 1000,
        ..Limits::default()
    };
    let fixture = Fixture::with_limits(limits).await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "a");
    fixture.push(objects, &[("main", &a)], &[]).await;
    let snapshot = fixture.snapshot().await;
    let project = fixture.project().await;
    let budget = project.caches().scratch.clone();

    let inside = budget.clone();
    with_repo(&snapshot, move |repo| {
        futures::executor::block_on(async {
            let backend = repo.store().backend();
            let root = RepoPath::root();
            let mut first: &[u8] = &[b'x'; 600];
            let id = backend.write_file(root, &mut first).await.unwrap();
            assert_eq!(inside.used(), 600);
            // Writing it again costs nothing.
            let mut again: &[u8] = &[b'x'; 600];
            assert_eq!(backend.write_file(root, &mut again).await.unwrap(), id);
            let mut second: &[u8] = &[b'y'; 600];
            let err = backend.write_file(root, &mut second).await.unwrap_err();
            assert_eq!(TooComplex::of(&err), Some(TooComplex::Bytes));
            // Room that others take may be free the next time.
            let others = MemoryShare::new(&inside);
            let mut third: &[u8] = &[b'z'; 300];
            assert!(others.try_add(200));
            let err = backend.write_file(root, &mut third).await.unwrap_err();
            assert_eq!(jj_repo::backend_err(err).code, "merges_busy");
            drop(others);
            // Nothing was evicted.
            let mut read = Vec::new();
            backend
                .read_file(root, &id)
                .await
                .unwrap()
                .read_to_end(&mut read)
                .await
                .unwrap();
            assert_eq!(read.len(), 600);
        })
    })
    .await;
    assert_eq!(budget.used(), 0);

    // Writes outside a job have no session.
    let backend = ShelterBackend::new(&project);
    let err = tokio::task::spawn_blocking(move || {
        futures::executor::block_on(async {
            let mut content: &[u8] = b"outside\n";
            backend.write_file(RepoPath::root(), &mut content).await
        })
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(jj_repo::error_chain(&err).contains("inside a job"));
    assert_eq!(budget.used(), 0);
}

/// The decoded path segments of a REST request for `resource` of the fixture's project.
fn rest_segments(resource: &str) -> Vec<String> {
    PATH.split('/')
        .chain(resource.split('/'))
        .map(str::to_owned)
        .collect()
}

/// A REST read of `segments` by a signed-in user without a role in the project.
async fn rest_read(
    state: &AppState,
    segments: &[String],
    query: &crate::server::api::QueryPairs,
) -> treat::axum::response::Response {
    let viewer = super::user_with_token(state, "viewer", false).await;
    crate::server::rest::project_get(state, Some(&viewer), segments, query).await
}

/// The JSON body and status of a REST request for `resource` of the fixture's project.
async fn rest_get(
    fixture: &Fixture,
    resource: &str,
    query: &[(&str, &str)],
) -> (StatusCode, serde_json::Value) {
    let query: Vec<(String, String)> = query
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let response = rest_read(&fixture.state, &rest_segments(resource), &query).await;
    let status = response.status();
    assert_eq!(response.headers()["content-type"], "application/json");
    (
        status,
        serde_json::from_slice(&body_bytes(response).await).unwrap(),
    )
}

#[tokio::test]
async fn reads_serve_refs_revisions_logs_and_commits() {
    use crate::server::reads;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "a");
    let b = objects.commit(2, &[&a], &tree, "b");
    let seq = fixture.push(objects, &[("main", &b)], &[("v1", &a)]).await;
    fixture
        .set_conflicted_bookmark("split", vec![a.clone(), ROOT.to_vec().into(), b.clone()])
        .await;
    let path = Fixture::path();

    let refs = reads::refs(&fixture.state, &path).await.unwrap();
    assert_eq!(refs.op_seq, i64::try_from(seq).unwrap() + 1);
    assert_eq!(refs.default_bookmark, "main");
    let main = &refs.bookmarks[0];
    assert_eq!(main.name, "main");
    assert!(!main.conflicted);
    assert_eq!(main.adds, [Some(hex::encode(&b))]);
    assert!(main.removes.is_empty());
    let split = &refs.bookmarks[1];
    assert!(split.conflicted);
    assert_eq!(split.adds, [Some(hex::encode(&a)), Some(hex::encode(&b))]);
    assert_eq!(split.removes, [Some(hex::encode(ROOT))]);
    assert_eq!(refs.tags[0].adds, [Some(hex::encode(&a))]);

    let view = reads::resolve(&fixture.state, &path, "main").await.unwrap();
    let commit = &view.commit;
    assert_eq!(commit.commit_id, hex::encode(&b));
    assert_eq!(commit.change_id, change(2));
    assert_eq!(commit.parents, [hex::encode(&a)]);
    assert_eq!(commit.description, "b\n");
    assert_eq!(commit.author.email, "alice@example.com");
    assert_eq!(commit.author.timestamp.timestamp(), 1_700_000_000);
    assert_eq!(commit.author.tz_offset_minutes, 60);
    let prefix = &commit.change_id[..usize::try_from(commit.change_prefix_len).unwrap()];
    assert_eq!(
        reads::resolve(&fixture.state, &path, prefix)
            .await
            .unwrap()
            .commit,
        *commit
    );
    let err = reads::resolve(&fixture.state, &path, "split")
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::CONFLICT, "conflicted_ref")
    );

    // The default log is every visible commit, root included, children first.
    let page = reads::log(&fixture.state, &path, None, 0, Some(2))
        .await
        .unwrap();
    assert_eq!(page.revset, reads::DEFAULT_LOG_REVSET);
    let ids: Vec<&str> = page.commits.iter().map(|c| c.commit_id.as_str()).collect();
    assert_eq!(ids, [hex::encode(&b), hex::encode(&a)]);
    assert!(page.more);
    let page = reads::log(&fixture.state, &path, Some("::v1"), 1, None)
        .await
        .unwrap();
    assert_eq!(page.offset, 1);
    assert_eq!(page.commits[0].commit_id, hex::encode(ROOT));
    assert!(!page.more);
    let err = reads::log(&fixture.state, &path, None, 0, Some(0))
        .await
        .unwrap_err();
    assert_eq!(err.code, "bad_limit");

    let view = reads::commit(&fixture.state, &path, &hex::encode(&a))
        .await
        .unwrap();
    assert_eq!(view.commit.description, "a\n");
    let err = reads::commit(&fixture.state, &path, &hex::encode(&a)[..12])
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::BAD_REQUEST, "bad_commit_id")
    );
    let err = reads::commit(&fixture.state, &path, &"ab".repeat(20))
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::NOT_FOUND, "object_not_found")
    );
}

#[tokio::test]
async fn file_logs_follow_one_path_and_logs_count_their_revsets() {
    use crate::server::reads;
    use crate::server::reads::NoOutline;
    use crate::server::symbols::Kind as SymbolKind;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let lib_a: &[u8] = b"pub fn old() {}\n";
    let lib_c: &[u8] =
        b"//! Lib.\n\npub struct Store;\n\nimpl Store {\n    pub fn put(&self) {}\n}\n";
    let tree_a = objects.tree(&[("a.txt", b"1\n"), ("lib.rs", lib_a)]);
    let tree_b = objects.tree(&[("a.txt", b"2\n"), ("lib.rs", lib_a)]);
    let tree_c = objects.tree(&[("a.txt", b"2\n"), ("lib.rs", lib_c)]);
    let tree_d = objects.tree(&[
        ("a.txt", b"3\n"),
        ("bin.rs", b"\0\x01fn x() {}"),
        ("lib.rs", lib_c),
    ]);
    let a = objects.commit(1, &[], &tree_a, "add a.txt and lib.rs");
    let b = objects.commit(2, &[&a], &tree_b, "change a.txt");
    let c = objects.commit(3, &[&b], &tree_c, "change lib.rs");
    let d = objects.commit(4, &[&c], &tree_d, "change a.txt, add bin.rs");
    fixture.push(objects, &[("main", &d)], &[]).await;
    let path = Fixture::path();
    let state = &fixture.state;
    let ids = |page: &reads::LogPage| -> Vec<String> {
        page.commits.iter().map(|c| c.commit_id.clone()).collect()
    };
    let hex = |id: &Bytes| hex::encode(id);

    // A file in three revisions, children first; the count covers pages before and after.
    let page = reads::path_log(state, &path, None, "a.txt", 0, None)
        .await
        .unwrap();
    assert_eq!(page.revset, reads::DEFAULT_LOG_REVSET);
    assert_eq!(ids(&page), [hex(&d), hex(&b), hex(&a)]);
    assert_eq!((page.more, page.count), (false, Some(3)));
    let page = reads::path_log(state, &path, None, "a.txt", 1, Some(1))
        .await
        .unwrap();
    assert_eq!(ids(&page), [hex(&b)]);
    assert_eq!((page.more, page.count), (true, Some(3)));
    let ancestors = format!("::{}", hex(&c));
    let page = reads::path_log(state, &path, Some(&ancestors), "/lib.rs", 0, None)
        .await
        .unwrap();
    assert_eq!(ids(&page), [hex(&c), hex(&a)]);
    // The root path narrows nothing but the root commit, which changes no path.
    let page = reads::path_log(state, &path, None, "", 0, None)
        .await
        .unwrap();
    assert_eq!(page.count, Some(4));
    let page = reads::path_log(state, &path, None, "missing.txt", 0, None)
        .await
        .unwrap();
    assert!(page.commits.is_empty());
    assert_eq!(page.count, Some(0));
    let err = reads::path_log(state, &path, None, "../a.txt", 0, None)
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::BAD_REQUEST, "bad_path")
    );
    let err = reads::path_log(state, &path, Some("::("), "a.txt", 0, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "bad_revset");
    // `files()` in revset text still needs a workspace the server does not have.
    let err = reads::log(state, &path, Some("files(a.txt)"), 0, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "bad_revset");

    // A plain log counts every commit of its revset, the root included.
    let page = reads::log(state, &path, None, 0, Some(2)).await.unwrap();
    assert_eq!(
        (page.commits.len(), page.more, page.count),
        (2, true, Some(5))
    );

    // Symbols carry the line numbers of the file's text.
    let outline = reads::file_symbols_at(state, &path, "main", "lib.rs", None)
        .await
        .unwrap();
    assert_eq!(outline.language.as_deref(), Some("Rust"));
    assert_eq!(outline.unavailable, None);
    let found: Vec<(SymbolKind, &str, i64)> = outline
        .symbols
        .iter()
        .map(|symbol| (symbol.kind, symbol.name.as_str(), symbol.line))
        .collect();
    assert_eq!(
        found,
        [
            (SymbolKind::Struct, "Store", 3),
            (SymbolKind::Impl, "Store", 5),
            (SymbolKind::Fn, "put", 6),
        ]
    );
    let view = reads::browse(state, &path, Some("main"), "lib.rs")
        .await
        .unwrap();
    let text = view.file.unwrap().text.unwrap();
    let lines: Vec<&str> = text.split('\n').collect();
    for symbol in &outline.symbols {
        let line = lines[usize::try_from(symbol.line - 1).unwrap()];
        assert!(
            line.contains(&symbol.name),
            "{line:?} has no {}",
            symbol.name
        );
    }
    let old = reads::file_symbols_at(state, &path, &hex(&a), "lib.rs", None)
        .await
        .unwrap();
    assert_eq!(old.symbols.len(), 1);
    let text = reads::file_symbols_at(state, &path, "main", "a.txt", None)
        .await
        .unwrap();
    assert_eq!(
        (text.language, text.unavailable),
        (None, Some(NoOutline::Language))
    );
    let binary = reads::file_symbols_at(state, &path, "main", "bin.rs", None)
        .await
        .unwrap();
    assert_eq!(binary.unavailable, Some(NoOutline::Binary));
    assert!(binary.symbols.is_empty());
    let err = reads::file_symbols_at(state, &path, "main", "", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "is_directory");
    let err = reads::file_symbols_at(state, &path, "main", "nope.rs", None)
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::NOT_FOUND, "path_not_found")
    );
}

/// Files that crash a parser, fill its memory, stall it, or walk slowly.
#[tokio::test]
async fn a_hostile_source_file_costs_its_own_symbols_only() {
    use std::time::{Duration, Instant};

    use crate::server::reads::{self, NoOutline};

    let heredoc = format!("x = <<{0}\n{0}\n", "A".repeat(300));
    let memory = "a%w(%".repeat(1800);
    let attrsets = "a={".repeat(20_000);
    let deep = format!("{{{attrsets}{}}}", "};".repeat(20_000));
    // A search from the root for the parent of each declaration takes quadratic time.
    let wide = "const {}=a;\n".repeat(40_000) + "const b = 1;\n";
    let headings = "# a\n".repeat(120_000);
    let fence = format!("{}```\n{}", "- ".repeat(100_000), "\n".repeat(200_000));
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[
        ("deep.nix", deep.as_bytes()),
        ("fence.md", fence.as_bytes()),
        ("headings.md", headings.as_bytes()),
        ("heredoc.rb", heredoc.as_bytes()),
        ("memory.rs", memory.as_bytes()),
        ("ordinary.rs", b"fn a() {}\n"),
        ("wide.js", wide.as_bytes()),
    ]);
    let commit = objects.commit(1, &[], &tree, "hostile");
    fixture.push(objects, &[("main", &commit)], &[]).await;
    let path = Fixture::path();
    let read = async |file: &str| {
        let start = Instant::now();
        let outline = reads::file_symbols_at(&fixture.state, &path, "main", file, None).await;
        // Two seconds to parse, and the start of the child.
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{file}: {:?}",
            start.elapsed()
        );
        outline
    };
    let crashed = read("heredoc.rb").await.unwrap();
    assert_eq!(crashed.unavailable, Some(NoOutline::Unparsable));
    for file in ["memory.rs", "deep.nix", "fence.md"] {
        match read(file).await {
            Ok(outline) => assert!(outline.symbols.len() <= reads::MAX_SYMBOLS, "{file}"),
            Err(err) => assert_eq!(err.code, "timeout", "{file}"),
        }
    }
    let wide = read("wide.js").await.unwrap();
    assert_eq!((wide.symbols.len(), wide.unavailable), (1, None));
    let headings = read("headings.md").await.unwrap();
    assert_eq!(
        (headings.symbols.len(), headings.truncated),
        (reads::MAX_SYMBOLS, true)
    );
    assert_eq!(read("ordinary.rs").await.unwrap().symbols.len(), 1);
}

/// One long option path over a long list, which took gigabytes, beside an ordinary module.
#[tokio::test]
async fn module_options_are_found_beside_hostile_files() {
    use std::time::{Duration, Instant};

    use crate::server::nix_options::scan_commit_options;

    let path = "a.".repeat(60_000);
    let hostile = format!(
        "{{ {path}b = [ {} ]; c = mkOption {{ }}; }}",
        "1 ".repeat(60_000)
    );
    let nested = format!(
        "{{ {}{} }} # mkOption",
        "a = { ".repeat(20_000),
        "}; ".repeat(20_000)
    );
    let large = format!("{{ }} # mkOption {}", "x".repeat(256 << 10));
    let mut objects = Objects::new();
    let tree = objects.tree(&[
        ("a.nix", hostile.as_bytes()),
        ("b.nix", nested.as_bytes()),
        ("c.nix", large.as_bytes()),
        (
            "d.nix",
            b"{ options.services.demo.enable = lib.mkEnableOption \"the demo\"; }\n",
        ),
    ]);
    let commit = objects.commit(1, &[], &tree, "options");
    let fixture = Fixture::new().await;
    fixture.push(objects, &[("main", &commit)], &[]).await;
    let snapshot = fixture
        .state
        .registry
        .snapshot(&Fixture::path())
        .await
        .unwrap();
    let id = snapshot.resolve("main").await.unwrap();
    let start = Instant::now();
    let found = scan_commit_options(&snapshot, id, None).await.unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
    let paths: Vec<_> = found
        .options
        .iter()
        .map(|option| option.path.as_str())
        .collect();
    assert_eq!(paths, ["c", "services.demo.enable"]);
    assert!(found.unread.contains(&"c.nix".to_owned()));
}

/// A list that leaves something out says so.
#[tokio::test]
async fn module_options_say_that_there_are_more() {
    use crate::server::nix_options::scan_commit_options;

    let module = |options: usize| {
        let options = (0..options).map(|n| format!("o{n} = mkOption {{ }}; "));
        format!("{{ {} }}", options.collect::<String>())
    };
    let deep = format!(
        "{{ {}o = mkOption {{ }};{} }}",
        "a = { ".repeat(200),
        " };".repeat(200)
    );
    let files = |count: usize| (0..count).map(|n| (format!("{n:02}.nix"), "{ }".to_owned()));
    let one = |text: String| vec![("a.nix".to_owned(), text)];
    let cases = [
        (one(module(500)), 500, false),
        (one(module(501)), 500, true),
        (
            vec![("a.nix".into(), module(500)), ("b.nix".into(), module(1))],
            500,
            true,
        ),
        (files(64).collect(), 0, false),
        (files(65).collect(), 0, true),
        (one(deep), 0, true),
    ];
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let commits: Vec<_> = (cases.iter().zip(1..))
        .map(|((files, ..), n)| {
            let files: Vec<_> = (files.iter())
                .map(|(name, text)| (name.as_str(), text.as_bytes()))
                .collect();
            let tree = objects.tree(&files);
            objects.commit(n, &[], &tree, "options")
        })
        .collect();
    let names: Vec<_> = (0..commits.len()).map(|n| format!("b{n}")).collect();
    let refs: Vec<_> = names.iter().map(String::as_str).zip(&commits).collect();
    fixture.push(objects, &refs, &[]).await;
    let registry = &fixture.state.registry;
    let snapshot = registry.snapshot(&Fixture::path()).await.unwrap();
    for ((_, options, truncated), name) in cases.into_iter().zip(names) {
        let id = snapshot.resolve(&name).await.unwrap();
        let found = scan_commit_options(&snapshot, id, None).await.unwrap();
        assert_eq!(found.unread, [""; 0], "{name}");
        assert_eq!(
            (found.options.len(), found.truncated),
            (options, truncated),
            "{name}"
        );
    }
}

#[tokio::test]
async fn rest_serves_json_and_json_errors() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "a");
    let b = objects.commit(2, &[&a], &tree, "b");
    fixture.push(objects, &[("feature/x", &b)], &[]).await;

    let (status, refs) = rest_get(&fixture, "refs", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(refs["bookmarks"][0]["name"], "feature/x");
    assert_eq!(refs["bookmarks"][0]["adds"][0], hex::encode(&b));

    // A bookmark name with a slash: everything after `revisions/` is the revision.
    let (status, view) = rest_get(&fixture, "revisions/feature/x-", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["commit"]["commitId"], hex::encode(&a));

    let (status, page) = rest_get(
        &fixture,
        "log",
        &[("revset", "::feature/x"), ("limit", "1")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["commits"][0]["commitId"], hex::encode(&b));
    assert_eq!(page["more"], true);

    let (status, view) = rest_get(&fixture, &format!("commits/{}", hex::encode(&b)), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["commit"]["parents"][0], hex::encode(&a));

    for (resource, query, status, code) in [
        (
            "revisions/nope",
            vec![],
            StatusCode::NOT_FOUND,
            "revision_not_found",
        ),
        (
            "log",
            vec![("revset", "::(")],
            StatusCode::BAD_REQUEST,
            "bad_revset",
        ),
        (
            "log",
            vec![("offset", "-1")],
            StatusCode::BAD_REQUEST,
            "bad_parameter",
        ),
        (
            "commits/xyz",
            vec![],
            StatusCode::BAD_REQUEST,
            "bad_commit_id",
        ),
        ("bogus", vec![], StatusCode::NOT_FOUND, "not_found"),
    ] {
        let (actual, body) = rest_get(&fixture, resource, &query).await;
        assert_eq!(
            (actual, body["code"].as_str().unwrap()),
            (status, code),
            "{resource}"
        );
        assert!(body["message"].as_str().is_some_and(|m| !m.is_empty()));
    }
    let segments = ["nobody", "nothing", "refs"].map(str::to_owned);
    let response = rest_read(&fixture.state, &segments, &vec![]).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn files_list_directories_and_read_files_readmes_and_raw_bytes() {
    use crate::server::reads;
    use crate::server::repo::files::EntryKind;
    use shelter_proto::pb::tree_entry::Value;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let entry = |name: &str, value: Value| pb::TreeEntry {
        name: name.to_owned(),
        value: Some(value),
    };
    let file = |objects: &mut Objects, content: &[u8], executable: bool| {
        Value::File(pb::File {
            id: objects.raw(ObjectKind::File, content),
            executable,
        })
    };
    let guide = file(&mut objects, b"# Guide\n", false);
    let docs = git::encode_tree(&pb::Tree {
        entries: vec![entry("guide.md", guide)],
    })
    .unwrap();
    let docs = objects.raw(ObjectKind::Tree, &docs);
    let readme = file(&mut objects, b"# Demo\n\nHello.\n", false);
    let tool = file(&mut objects, b"\x7fELF\0\0\x01", true);
    let max_text = Limits::default().max_file_text;
    let big = file(&mut objects, &vec![b'x'; max_text + 10], false);
    let link = objects.raw(ObjectKind::Symlink, b"README.md");
    let root = git::encode_tree(&pb::Tree {
        entries: vec![
            entry("README.md", readme),
            entry("big.txt", big),
            entry("docs", Value::TreeId(docs)),
            entry("link", Value::SymlinkId(link)),
            entry("tool", tool),
        ],
    })
    .unwrap();
    let root = objects.raw(ObjectKind::Tree, &root);
    let a = objects.commit(1, &[], &root, "a");
    fixture
        .push(objects, &[("main", &a), ("feature/x", &a)], &[])
        .await;
    let path = Fixture::path();
    let browse = |rev: Option<&'static str>, file: &'static str| {
        let state = fixture.state.clone();
        let path = path.clone();
        async move { reads::browse(&state, &path, rev, file).await }
    };

    let view = browse(None, "").await.unwrap();
    assert_eq!((view.rev.as_str(), view.path.as_str()), ("trunk()", ""));
    assert_eq!(view.commit.commit_id, hex::encode(&a));
    let entries: Vec<(&str, EntryKind, bool)> = view
        .entries
        .as_ref()
        .unwrap()
        .iter()
        .map(|entry| (entry.name.as_str(), entry.kind, entry.executable))
        .collect();
    assert_eq!(
        entries,
        [
            ("docs", EntryKind::Directory, false),
            ("README.md", EntryKind::File, false),
            ("big.txt", EntryKind::File, false),
            ("link", EntryKind::Symlink, false),
            ("tool", EntryKind::File, true),
        ]
    );
    let docs = browse(Some("feature/x"), "docs/").await.unwrap();
    assert_eq!(docs.path, "docs");
    assert_eq!(docs.entries.unwrap()[0].name, "guide.md");

    let file = browse(None, "docs/guide.md").await.unwrap().file.unwrap();
    assert_eq!(file.kind, EntryKind::File);
    assert_eq!(file.text.as_deref(), Some("# Guide\n"));
    assert!(!file.binary && !file.truncated);
    let file = browse(None, "tool").await.unwrap().file.unwrap();
    assert!(file.binary && file.executable && file.text.is_none());
    assert_eq!(file.size, 7);
    let file = browse(None, "big.txt").await.unwrap().file.unwrap();
    assert!(file.truncated && !file.binary);
    assert_eq!(file.text.unwrap().len(), max_text);
    assert_eq!(file.size, i64::try_from(max_text).unwrap() + 10);
    let file = browse(None, "link").await.unwrap().file.unwrap();
    assert_eq!(file.kind, EntryKind::Symlink);
    assert_eq!(file.symlink_target.as_deref(), Some("README.md"));
    let err = browse(None, "nope").await.unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::NOT_FOUND, "path_not_found")
    );
    let err = browse(None, "../x").await.unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::BAD_REQUEST, "bad_path")
    );

    let readme = reads::readme(&fixture.state, &path).await.unwrap().unwrap();
    assert_eq!(readme.path, "README.md");
    assert!(readme.markdown && !readme.truncated);
    assert_eq!(readme.text, "# Demo\n\nHello.\n");

    // A revision with a slash is one segment when its slash is encoded.
    let segments = ["alice", "reads", "raw", "feature/x", "tool"].map(str::to_owned);
    let response = rest_read(&fixture.state, &segments, &vec![]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers["content-type"], "application/octet-stream");
    assert_eq!(
        headers["content-disposition"],
        "attachment; filename=\"tool\""
    );
    assert_eq!(headers["cache-control"], "private, no-cache");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(&body_bytes(response).await[..], b"\x7fELF\0\0\x01");
    let resource = format!("raw/{}/README.md", hex::encode(&a));
    let response = rest_read(&fixture.state, &rest_segments(&resource), &vec![]).await;
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    // A full commit ID that names the commit it resolves to is immutable, and so is
    // `commit_id(…)` of it; nothing is for shared caches.
    assert_eq!(
        response.headers()["cache-control"],
        "private, max-age=31536000, immutable"
    );
    let resource = format!("raw/commit_id({})/README.md", hex::encode(&a));
    let response = rest_read(&fixture.state, &rest_segments(&resource), &vec![]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["cache-control"],
        "private, max-age=31536000, immutable"
    );
    let (status, body) = rest_get(&fixture, "raw/main/docs", &[]).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("is_directory"))
    );
    let (status, body) = rest_get(&fixture, "files/main/docs/guide.md", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["file"]["text"], "# Guide\n");
    assert_eq!(body["file"]["kind"], "file");
}

#[tokio::test]
async fn conflicted_paths_list_and_read_as_conflicts() {
    use crate::server::reads;
    use crate::server::repo::files::EntryKind;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let id = conflicted_commit(&mut objects);
    fixture.push(objects, &[("main", &id)], &[]).await;
    let path = Fixture::path();

    let view = reads::browse(&fixture.state, &path, None, "")
        .await
        .unwrap();
    assert!(view.commit.conflicted);
    let entries = view.entries.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].name.as_str(), entries[0].kind),
        ("a.txt", EntryKind::Conflict)
    );
    let file = reads::browse(&fixture.state, &path, None, "a.txt")
        .await
        .unwrap()
        .file
        .unwrap();
    assert_eq!(file.kind, EntryKind::Conflict);
    let text = file.text.unwrap();
    assert!(text.starts_with("<<<<<<<"), "{text}");
    assert!(text.contains("left") && text.contains("right"), "{text}");
}

/// A commit whose `a.txt` is a 3-way conflict (`left` and `right` from `base`, with labels), on
/// a parent with `a.txt` = `base`.
fn conflicted_commit(objects: &mut Objects) -> Bytes {
    let side1 = objects.tree(&[("a.txt", b"left\n")]);
    let base = objects.tree(&[("a.txt", b"base\n")]);
    let side2 = objects.tree(&[("a.txt", b"right\n")]);
    let parent = objects.commit(1, &[], &base, "base");
    let signature = pb::Signature {
        name: "Alice".into(),
        email: "alice@example.com".into(),
        timestamp_millis: 1_700_000_000_000,
        tz_offset_minutes: 0,
    };
    let commit = pb::Commit {
        parents: vec![parent],
        root_tree: vec![side1, base, side2],
        conflict_labels: vec!["left".into(), "base".into(), "right".into()],
        change_id: Bytes::from(vec![5; 16]),
        description: "conflict\n".into(),
        author: Some(signature.clone()),
        committer: Some(signature),
        ..Default::default()
    };
    let first = git::decode_tree(&tree_payload("a.txt", b"left\n"), 20).unwrap();
    let encoded = git::encode_commit(&commit, &git_format(), Some(&first)).unwrap();
    for (kind, payload) in &encoded.extra_objects {
        if !payload.is_empty() {
            objects.raw(*kind, payload);
        }
    }
    objects.raw(ObjectKind::Commit, &encoded.payload)
}

#[tokio::test]
async fn diffs_show_commits_against_merged_parents_and_compare_trees() {
    use crate::server::reads;
    use crate::server::repo::diffs::Change as FileChange;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree_a = objects.tree(&[
        ("a.txt", b"one\ntwo\n"),
        ("bin", b"\0\x01"),
        ("gone.txt", b"bye\n"),
    ]);
    let tree_b = objects.tree(&[
        ("a.txt", b"one\nTWO\n"),
        ("bin", b"\0\x02"),
        ("new.txt", b"new"),
    ]);
    let tree_c = objects.tree(&[
        ("a.txt", b"one\ntwo\n"),
        ("bin", b"\0\x01"),
        ("c.txt", b"c\n"),
        ("gone.txt", b"bye\n"),
    ]);
    let tree_m = objects.tree(&[
        ("a.txt", b"one\nTWO\n"),
        ("bin", b"\0\x02"),
        ("c.txt", b"c\n"),
        ("new.txt", b"new"),
    ]);
    let a = objects.commit(1, &[], &tree_a, "a");
    let b = objects.commit(2, &[&a], &tree_b, "b");
    let c = objects.commit(3, &[&a], &tree_c, "c");
    let m = objects.commit_with(4, &[&b, &c], &tree_m, 1_700_000_000, "", "merge");
    let conflicted = conflicted_commit(&mut objects);
    fixture
        .push(objects, &[("main", &m), ("conflicted", &conflicted)], &[])
        .await;
    let path = Fixture::path();

    let view = reads::diff(&fixture.state, &path, &hex::encode(&b))
        .await
        .unwrap();
    assert_eq!(view.commit.commit_id, hex::encode(&b));
    assert!(view.from.is_none());
    let summary: Vec<(&str, FileChange, bool, i64, i64)> = view
        .files
        .iter()
        .map(|file| {
            (
                file.path.as_str(),
                file.change,
                file.binary,
                file.additions,
                file.deletions,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("a.txt", FileChange::Modified, false, 1, 1),
            ("bin", FileChange::Modified, true, 0, 0),
            ("gone.txt", FileChange::Deleted, false, 0, 1),
            ("new.txt", FileChange::Added, false, 1, 0),
        ]
    );
    assert_eq!((view.changed, view.additions, view.deletions), (4, 2, 2));
    assert_eq!(
        view.files[0].patch.as_deref(),
        Some(
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n"
        )
    );
    assert!(view.files[1].patch.is_none());
    assert_eq!(
        view.files[3].patch.as_deref(),
        Some(
            "diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n\
             @@ -0,0 +1,1 @@\n+new\n\\ No newline at end of file\n"
        )
    );
    assert_eq!(
        view.files[2].patch.as_deref(),
        Some(
            "diff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\n--- a/gone.txt\n\
             +++ /dev/null\n@@ -1,1 +0,0 @@\n-bye\n"
        )
    );

    // The merge commit's tree is the merge of its parents': it changes nothing, as in jj.
    let view = reads::diff(&fixture.state, &path, "main").await.unwrap();
    assert!(view.files.is_empty() && view.changed == 0);

    let view = reads::compare(&fixture.state, &path, &hex::encode(&a), "main")
        .await
        .unwrap();
    assert_eq!(view.from.as_ref().unwrap().commit_id, hex::encode(&a));
    let paths: Vec<&str> = view.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(paths, ["a.txt", "bin", "c.txt", "gone.txt", "new.txt"]);

    let view = reads::diff(&fixture.state, &path, "conflicted")
        .await
        .unwrap();
    let file = &view.files[0];
    assert!(file.conflicted && view.commit.conflicted);
    let patch = file.patch.as_deref().unwrap();
    assert!(patch.contains("+<<<<<<<"), "{patch}");

    let (status, body) = rest_get(&fixture, &format!("diff/{}", hex::encode(&b)), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["files"][0]["change"], "modified");
    let (status, body) =
        rest_get(&fixture, &format!("compare/{}/main", hex::encode(&a)), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["changed"], 5);
}

/// An entry of a conflict fixture's tree.
#[derive(Clone, Copy)]
enum Entry<'a> {
    File(&'a [u8]),
    Executable(&'a [u8]),
    Link(&'a str),
}

/// A flat tree of `entries`, with its decoded form for `encode_commit`.
fn entries_tree(objects: &mut Objects, entries: &[(&str, Entry<'_>)]) -> (Bytes, pb::Tree) {
    use shelter_proto::pb::tree_entry::Value;

    let entries = entries
        .iter()
        .map(|(name, entry)| pb::TreeEntry {
            name: (*name).to_owned(),
            value: Some(match entry {
                Entry::File(content) | Entry::Executable(content) => Value::File(pb::File {
                    id: objects.raw(ObjectKind::File, content),
                    executable: matches!(entry, Entry::Executable(_)),
                }),
                Entry::Link(target) => {
                    Value::SymlinkId(objects.raw(ObjectKind::Symlink, target.as_bytes()))
                }
            }),
        })
        .collect();
    let payload = git::encode_tree(&pb::Tree { entries }).unwrap();
    let id = objects.raw(ObjectKind::Tree, &payload);
    (id, git::decode_tree(&payload, 20).unwrap())
}

/// A commit with the change ID `[seed; 16]` on `parent` whose root tree is the merge of `trees`
/// (side, base, side, …) with the conflict `labels` (none when empty).
fn merge_commit(
    objects: &mut Objects,
    seed: u8,
    parent: &Bytes,
    trees: &[&(Bytes, pb::Tree)],
    labels: &[&str],
) -> Bytes {
    let signature = pb::Signature {
        name: "Alice".into(),
        email: "alice@example.com".into(),
        timestamp_millis: 1_700_000_000_000,
        tz_offset_minutes: 0,
    };
    let commit = pb::Commit {
        parents: vec![parent.clone()],
        root_tree: trees.iter().map(|(id, _)| id.clone()).collect(),
        conflict_labels: labels.iter().map(|label| (*label).to_owned()).collect(),
        change_id: Bytes::from(vec![seed; 16]),
        description: "conflict\n".into(),
        author: Some(signature.clone()),
        committer: Some(signature),
        ..Default::default()
    };
    let encoded = git::encode_commit(&commit, &git_format(), Some(&trees[0].1)).unwrap();
    for (kind, payload) in &encoded.extra_objects {
        if !payload.is_empty() {
            objects.raw(*kind, payload);
        }
    }
    objects.raw(ObjectKind::Commit, &encoded.payload)
}

/// A conflict term without a commit in its label.
fn plain_term(label: &str, lines: &[&str]) -> crate::server::repo::conflicts::ConflictTerm {
    crate::server::repo::conflicts::ConflictTerm {
        label: label.to_owned(),
        change_id: None,
        commit_id: None,
        description: None,
        lines: lines.iter().map(|line| (*line).to_owned()).collect(),
    }
}

#[tokio::test]
async fn conflicts_are_classified_by_what_their_terms_disagree_about() {
    use crate::server::reads;
    use crate::server::repo::conflicts::ConflictFileData;
    use crate::server::repo::conflicts::ConflictKind;
    use crate::server::repo::conflicts::ConflictRegion;
    use crate::server::repo::conflicts::ConflictSummary;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let side1 = entries_tree(
        &mut objects,
        &[
            ("added.txt", Entry::File(b"p\n")),
            ("bin", Entry::File(b"\0b")),
            ("content.txt", Entry::File(b"b\n")),
            ("deleted.txt", Entry::File(b"y\n")),
            ("link", Entry::Link("target")),
            ("same.txt", Entry::File(b"s\n")),
            ("tool.sh", Entry::Executable(b"same\n")),
        ],
    );
    let base = entries_tree(
        &mut objects,
        &[
            ("bin", Entry::File(b"\0a")),
            ("content.txt", Entry::File(b"a\n")),
            ("deleted.txt", Entry::File(b"x\n")),
            ("link", Entry::File(b"t\n")),
            ("same.txt", Entry::File(b"s\n")),
        ],
    );
    let side2 = entries_tree(
        &mut objects,
        &[
            ("added.txt", Entry::File(b"q\n")),
            ("bin", Entry::File(b"\0c")),
            ("content.txt", Entry::File(b"c\n")),
            ("link", Entry::File(b"u\n")),
            ("same.txt", Entry::File(b"s\n")),
            ("tool.sh", Entry::File(b"same\n")),
        ],
    );
    let parent = objects.commit(1, &[], &base.0, "base");
    let merged = merge_commit(
        &mut objects,
        5,
        &parent,
        &[&side1, &base, &side2],
        &["left", "base", "right"],
    );
    fixture.push(objects, &[("main", &merged)], &[]).await;

    let snapshot = fixture.snapshot().await;
    let id = commit_id(&merged);
    let summary = |path: &str, kind| ConflictSummary {
        path: path.to_owned(),
        kind,
    };
    assert_eq!(
        snapshot.conflicted_paths(&id).await.unwrap().paths,
        [
            summary("added.txt", ConflictKind::AddAdd),
            summary("bin", ConflictKind::Binary),
            summary("content.txt", ConflictKind::Content),
            summary("deleted.txt", ConflictKind::ModifyDelete),
            summary("link", ConflictKind::Type),
            summary("tool.sh", ConflictKind::Executable),
        ]
    );
    assert!(
        snapshot
            .conflicted_paths(&commit_id(&parent))
            .await
            .unwrap()
            .paths
            .is_empty()
    );

    let read = |path: &'static str| {
        let snapshot = &snapshot;
        let id = id.clone();
        async move {
            snapshot
                .conflict_file(&id, RepoPath::from_internal_string(path).unwrap())
                .await
                .unwrap()
        }
    };
    let file = |path: &str, kind, sides, bases| {
        Some(ConflictFileData {
            path: path.to_owned(),
            kind,
            regions: vec![ConflictRegion::Conflict { sides, bases }],
            truncated: false,
        })
    };
    // File-level conflicts describe each term's entry in one line; an absent side of a
    // modify/delete conflict has none.
    assert_eq!(
        read("tool.sh").await,
        file(
            "tool.sh",
            ConflictKind::Executable,
            vec![
                plain_term("left", &["Executable file."]),
                plain_term("right", &["Regular file."])
            ],
            vec![plain_term("base", &["Absent."])],
        )
    );
    assert_eq!(
        read("deleted.txt").await,
        file(
            "deleted.txt",
            ConflictKind::ModifyDelete,
            vec![
                plain_term("left", &["Regular file."]),
                plain_term("right", &[])
            ],
            vec![plain_term("base", &["Regular file."])],
        )
    );
    assert_eq!(
        read("link").await,
        file(
            "link",
            ConflictKind::Type,
            vec![
                plain_term("left", &["Symbolic link to target."]),
                plain_term("right", &["Regular file."])
            ],
            vec![plain_term("base", &["Regular file."])],
        )
    );
    // An add/add conflict merges its contents against an empty base, as jj does.
    assert_eq!(
        read("added.txt").await,
        file(
            "added.txt",
            ConflictKind::AddAdd,
            vec![plain_term("left", &["p"]), plain_term("right", &["q"])],
            vec![plain_term("base", &[])],
        )
    );
    assert_eq!(read("bin").await.unwrap().kind, ConflictKind::Binary);
    assert_eq!(read("same.txt").await, None);
    assert_eq!(read("nope").await, None);
    assert_eq!(read("").await, None);

    // The commit's diff carries the conflict of each conflicted file that has a patch.
    let path = Fixture::path();
    let view = reads::diff(&fixture.state, &path, "main").await.unwrap();
    let conflict = |name: &str| {
        let file = view.files.iter().find(|file| file.path == name).unwrap();
        assert!(file.conflicted);
        file.conflict.as_ref().map(|conflict| conflict.kind)
    };
    assert_eq!(conflict("bin"), None);
    assert_eq!(conflict("tool.sh"), Some(ConflictKind::Executable));
    assert_eq!(conflict("deleted.txt"), Some(ConflictKind::ModifyDelete));
    assert_eq!(conflict("content.txt"), Some(ConflictKind::Content));

    let (status, body) = rest_get(&fixture, "conflicts/main", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["commit"]["commitId"], hex::encode(&merged));
    assert_eq!(
        body["paths"],
        serde_json::json!([
            { "path": "added.txt", "kind": "add-add" },
            { "path": "bin", "kind": "binary" },
            { "path": "content.txt", "kind": "content" },
            { "path": "deleted.txt", "kind": "modify-delete" },
            { "path": "link", "kind": "type" },
            { "path": "tool.sh", "kind": "executable" },
        ])
    );
    let (status, body) = rest_get(&fixture, "conflicts/main/content.txt", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["file"],
        serde_json::json!({
            "path": "content.txt",
            "kind": "content",
            "regions": [{
                "kind": "conflict",
                "lines": [],
                "sides": [
                    { "label": "left", "changeId": null, "commitId": null, "description": null, "lines": ["b"] },
                    { "label": "right", "changeId": null, "commitId": null, "description": null, "lines": ["c"] },
                ],
                "bases": [
                    { "label": "base", "changeId": null, "commitId": null, "description": null, "lines": ["a"] },
                ],
            }],
            "truncated": false,
        })
    );
    let (status, body) = rest_get(&fixture, "conflicts/main/same.txt", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "path_not_conflicted");
}

#[tokio::test]
async fn content_conflicts_read_as_regions_and_conflicted_commits_are_found() {
    use crate::server::reads;
    use crate::server::repo::conflicts::ConflictKind;
    use crate::server::repo::conflicts::ConflictRegion;
    use crate::server::repo::conflicts::ConflictTerm;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let file = |objects: &mut Objects, content: &'static [u8]| {
        entries_tree(objects, &[("f.txt", Entry::File(content))])
    };
    let base = file(&mut objects, b"one\ntwo\nthree\nfour\nfive\n");
    let left = file(&mut objects, b"one\ntwo\nTHREE-left\nfour\nfive\n");
    let right = file(&mut objects, b"one\ntwo\nthree-right\r\nfour\nfive\n");
    let parent = objects.commit(1, &[], &base.0, "base");
    let three = merge_commit(
        &mut objects,
        5,
        &parent,
        &[&left, &base, &right],
        &[
            "qpvuntsm 90bbf324 \"Left change\"",
            "",
            "rlvkpnrz 12ab34cd \"Right change\" (rebased revision)",
        ],
    );
    let s1 = file(&mut objects, b"a\nX1\nz\n");
    let b1 = file(&mut objects, b"a\nb\nz\n");
    let s2 = file(&mut objects, b"a\nX2\nz\n");
    let b2 = file(&mut objects, b"a\nc\nz\n");
    let s3 = file(&mut objects, b"a\nX3\nz");
    let five = merge_commit(&mut objects, 6, &parent, &[&s1, &b1, &s2, &b2, &s3], &[]);
    fixture
        .push(objects, &[("three", &three), ("five", &five)], &[])
        .await;

    let snapshot = fixture.snapshot().await;
    let f = RepoPath::from_internal_string("f.txt").unwrap();
    let lines = |lines: &[&str]| lines.iter().map(|line| (*line).to_owned()).collect();
    let data = snapshot
        .conflict_file(&commit_id(&three), f)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(data.kind, ConflictKind::Content);
    assert_eq!(
        data.regions,
        [
            ConflictRegion::Resolved(lines(&["one", "two"])),
            ConflictRegion::Conflict {
                sides: vec![
                    ConflictTerm {
                        label: "qpvuntsm 90bbf324 \"Left change\"".into(),
                        change_id: Some("qpvuntsm".into()),
                        commit_id: Some("90bbf324".into()),
                        description: Some("Left change".into()),
                        lines: lines(&["THREE-left"]),
                    },
                    ConflictTerm {
                        label: "rlvkpnrz 12ab34cd \"Right change\" (rebased revision)".into(),
                        change_id: Some("rlvkpnrz".into()),
                        commit_id: Some("12ab34cd".into()),
                        description: Some("Right change".into()),
                        lines: lines(&["three-right\r"]),
                    },
                ],
                // An empty label falls back to jj's own.
                bases: vec![plain_term("base", &["three"])],
            },
            ConflictRegion::Resolved(lines(&["four", "five"])),
        ]
    );

    let data = snapshot
        .conflict_file(&commit_id(&five), f)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(data.kind, ConflictKind::Content);
    assert_eq!(
        data.regions,
        [
            ConflictRegion::Resolved(lines(&["a"])),
            ConflictRegion::Conflict {
                sides: vec![
                    plain_term("side #1", &["X1", "z"]),
                    plain_term("side #2", &["X2", "z"]),
                    plain_term("side #3 (no terminating newline)", &["X3", "z"]),
                ],
                bases: vec![
                    plain_term("base #1", &["b", "z"]),
                    plain_term("base #2", &["c", "z"]),
                ],
            },
        ]
    );

    // The diff of a conflicted commit carries the conflict's regions.
    let view = reads::diff(&fixture.state, &Fixture::path(), "three")
        .await
        .unwrap();
    let conflict = view.files[0].conflict.as_ref().unwrap();
    assert_eq!(conflict.kind, ConflictKind::Content);
    assert_eq!(conflict.regions.len(), 3);
    assert_eq!(conflict.regions[1].kind, reads::RegionKind::Conflict);
    assert_eq!(conflict.regions[1].sides[1].lines, ["three-right\r"]);
    assert_eq!(
        conflict.regions[1].sides[0].change_id.as_deref(),
        Some("qpvuntsm")
    );

    let mut all = snapshot.conflicted_commits("all()", 10).await.unwrap();
    all.sort();
    let mut expected = vec![commit_id(&three), commit_id(&five)];
    expected.sort();
    assert_eq!(all, expected);
    assert_eq!(
        snapshot.conflicted_commits("all()", 1).await.unwrap().len(),
        1
    );
    assert_eq!(
        snapshot.conflicted_commits("::three", 10).await.unwrap(),
        [commit_id(&three)]
    );
    assert!(
        snapshot
            .conflicted_commits("::three-", 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        snapshot.conflicted_commits("nofn()", 10).await,
        Err(ResolveError::Parse(_))
    ));
}

const FLAKE_NIX: &[u8] = br#"{
  description = "Reads demo";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  inputs.utils = {
    url = "github:numtide/flake-utils";
    inputs.nixpkgs.follows = "nixpkgs";
  };
  outputs = { self, nixpkgs, utils }: { };
}
"#;

const FLAKE_LOCK: &[u8] = br#"{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "lastModified": 1720000000, "narHash": "sha256-pkgs",
        "owner": "NixOS", "repo": "nixpkgs", "rev": "deadbeef", "type": "github"
      },
      "original": { "owner": "NixOS", "ref": "nixos-unstable", "repo": "nixpkgs", "type": "github" }
    },
    "root": { "inputs": { "nixpkgs": "nixpkgs", "utils": "utils" } },
    "utils": {
      "inputs": { "nixpkgs": ["nixpkgs"] },
      "locked": {
        "lastModified": 1710000000, "narHash": "sha256-utils",
        "owner": "numtide", "repo": "flake-utils", "rev": "b1d9ab70", "type": "github"
      },
      "original": { "owner": "numtide", "repo": "flake-utils", "type": "github" }
    }
  },
  "root": "root",
  "version": 7
}
"#;

#[tokio::test]
async fn flakes_read_from_the_root_of_a_revision() {
    use crate::server::reads;

    let fixture = Fixture::new().await;
    let path = Fixture::path();
    // An empty project: `trunk()` is the root commit, which has no flake.
    assert!(
        reads::flake(&fixture.state, &path, None)
            .await
            .unwrap()
            .is_none()
    );

    let mut objects = Objects::new();
    let tree = objects.tree(&[("flake.lock", FLAKE_LOCK), ("flake.nix", FLAKE_NIX)]);
    let with_flake = objects.commit(1, &[], &tree, "flake");
    let plain = objects.tree(&[("README.md", b"# No flake\n")]);
    let without = objects.commit(2, &[], &plain, "no flake");
    fixture
        .push(objects, &[("main", &with_flake), ("plain", &without)], &[])
        .await;

    let view = reads::flake(&fixture.state, &path, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.rev, "trunk()");
    assert_eq!(view.commit.commit_id, hex::encode(&with_flake));
    assert!(view.problems.is_empty(), "{:?}", view.problems);
    let nix = view.nix.unwrap();
    assert_eq!(
        nix.description.unwrap().string.as_deref(),
        Some("Reads demo")
    );
    let inputs: Vec<(&str, Option<&str>)> = nix
        .inputs
        .iter()
        .map(|input| {
            let url = input.url.as_ref().and_then(|url| url.string.as_deref());
            (input.name.as_str(), url)
        })
        .collect();
    assert_eq!(
        inputs,
        [
            ("nixpkgs", Some("github:NixOS/nixpkgs/nixos-unstable")),
            ("utils", Some("github:numtide/flake-utils")),
        ]
    );
    assert_eq!(
        nix.inputs[1].inputs[0].follows.string.as_deref(),
        Some("nixpkgs")
    );
    assert_eq!(nix.outputs.unwrap().args, ["self", "nixpkgs", "utils"]);
    let lock = view.lock.unwrap();
    let keys: Vec<&str> = lock.nodes.iter().map(|node| node.key.as_str()).collect();
    assert_eq!(keys, ["root", "nixpkgs", "utils"]);
    assert_eq!(lock.nodes[2].inputs[0].target.as_deref(), Some("nixpkgs"));

    assert!(
        reads::flake(&fixture.state, &path, Some("plain"))
            .await
            .unwrap()
            .is_none()
    );

    let (status, body) = rest_get(&fixture, "flake/main", &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rev"], "main");
    assert_eq!(body["commit"]["commitId"], hex::encode(&with_flake));
    assert_eq!(body["nix"]["description"]["string"], "Reads demo");
    assert_eq!(
        body["nix"]["inputs"][1]["inputs"][0]["follows"]["string"],
        "nixpkgs"
    );
    assert_eq!(body["lock"]["version"], 7);
    let nixpkgs = &body["lock"]["nodes"][1];
    assert_eq!(nixpkgs["locked"]["lastModified"], 1_720_000_000);
    assert_eq!(nixpkgs["locked"]["narHash"], "sha256-pkgs");
    assert_eq!(nixpkgs["original"]["refName"], "nixos-unstable");
    assert_eq!(nixpkgs["flake"], true);
    assert_eq!(
        body["lock"]["nodes"][2]["inputs"][0]["follows"][0],
        "nixpkgs"
    );
    assert_eq!(body["problems"], serde_json::json!([]));
    let (status, body) = rest_get(&fixture, "flake/plain", &[]).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("no_flake"))
    );
}

#[tokio::test]
async fn conflicted_and_unreadable_flake_files_are_problems() {
    use crate::server::reads;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = |objects: &mut Objects, lock: &'static [u8]| {
        entries_tree(
            objects,
            &[
                ("flake.lock", Entry::File(lock)),
                ("flake.nix", Entry::File(FLAKE_NIX)),
            ],
        )
    };
    let base = tree(&mut objects, FLAKE_LOCK);
    let left = tree(&mut objects, b"{\"version\": 7, \"root\": \"left\"}\n");
    let right = tree(&mut objects, b"{\"version\": 7, \"root\": \"right\"}\n");
    let parent = objects.commit(1, &[], &base.0, "base");
    let conflicted = merge_commit(&mut objects, 5, &parent, &[&left, &base, &right], &[]);
    let broken = objects.tree(&[
        (
            "flake.lock",
            b"{\"version\": 4, \"root\": \"root\", \"nodes\": {}}",
        ),
        ("flake.nix", b"\x7fELF\0\0"),
    ]);
    let broken = objects.commit(2, &[], &broken, "broken");
    let lock_only = objects.tree(&[("flake.lock", FLAKE_LOCK)]);
    let lock_only = objects.commit(3, &[], &lock_only, "lock only");
    fixture
        .push(
            objects,
            &[
                ("main", &conflicted),
                ("broken", &broken),
                ("lock-only", &lock_only),
            ],
            &[],
        )
        .await;
    let path = Fixture::path();

    let view = reads::flake(&fixture.state, &path, Some("main"))
        .await
        .unwrap()
        .unwrap();
    assert!(view.commit.conflicted);
    assert_eq!(
        view.problems,
        ["flake.lock is conflicted, so it is not read"]
    );
    assert!(view.lock.is_none());
    assert_eq!(
        view.nix.unwrap().description.unwrap().string.as_deref(),
        Some("Reads demo")
    );

    let view = reads::flake(&fixture.state, &path, Some("broken"))
        .await
        .unwrap()
        .unwrap();
    assert!(view.nix.is_none() && view.lock.is_none());
    assert_eq!(
        view.problems,
        [
            "flake.nix is binary, not UTF-8 text",
            "flake.lock has version 4, which is not supported (versions 5 to 7 are)",
        ]
    );

    let view = reads::flake(&fixture.state, &path, Some("lock-only"))
        .await
        .unwrap()
        .unwrap();
    assert!(view.nix.is_none() && view.lock.is_some());
    assert_eq!(view.problems, ["flake.lock has no flake.nix beside it"]);
}

/// `len` bytes of text that compress well.
fn text_of(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| b"abcdefghij klmnopqrstuvwxyz\n"[i % 28])
        .collect()
}

#[tokio::test]
async fn deep_revsets_are_refused_before_jj_parses_them() {
    use crate::server::reads;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "a");
    fixture.push(objects, &[("main", &a)], &[]).await;
    let path = Fixture::path();
    let snapshot = fixture.snapshot().await;
    let started = std::time::Instant::now();
    let deep = [
        format!("{}main{}", "(".repeat(100_000), ")".repeat(100_000)),
        format!("{}main{}", "(".repeat(5_000), ")".repeat(5_000)),
        format!("{}main{}", "heads(".repeat(1_000), ")".repeat(1_000)),
        format!("{}main", "~".repeat(10_000)),
        format!("main{}", "-".repeat(10_000)),
        format!("{}main", ":: ".repeat(4_000)),
        format!("{}main", "main & ".repeat(1_500)),
        // Shallow for the stack, but parsing it would take jj minutes: each level of
        // parentheses triples the work.
        format!("{}main{}", "heads(".repeat(12), ")".repeat(12)),
    ];
    for revset in &deep {
        let start = &revset[..12];
        let err = reads::resolve(&fixture.state, &path, revset)
            .await
            .unwrap_err();
        assert_eq!(err.code, "bad_revset", "{start}");
        let err = reads::log(&fixture.state, &path, Some(revset), 0, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "bad_revset", "{start}");
        let found = snapshot.conflicted_commits(revset, 10).await;
        assert!(matches!(found, Err(ResolveError::Parse(_))), "{start}");
    }
    let (status, body) = rest_get(&fixture, "log", &[("revset", &deep[0])]).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("bad_revset"))
    );

    // Revsets within the limits still evaluate, on a job's thread.
    let nested = format!("{}main{}", "heads(".repeat(8), ")".repeat(8));
    let view = reads::resolve(&fixture.state, &path, &nested)
        .await
        .unwrap();
    assert_eq!(view.commit.commit_id, hex::encode(&a));
    let parents = format!("main{}", "-".repeat(90));
    let err = reads::resolve(&fixture.state, &path, &parents)
        .await
        .unwrap_err();
    assert_eq!(err.code, "revision_not_found");
    let negated = format!("{}main", "~".repeat(90));
    reads::log(&fixture.state, &path, Some(&negated), 0, None)
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// Patterns that globset, regex or jj would expand on the stack or in memory without end. They run on
/// a job's thread of 2 MiB, whose overflow would end this process.
#[tokio::test]
async fn hostile_patterns_are_refused_before_jj_compiles_them() {
    use crate::server::reads;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "feat(web): a {brace}");
    fixture.push(objects, &[("main", &a)], &[]).await;
    let path = Fixture::path();
    let log = async |revset: &str| reads::log(&fixture.state, &path, Some(revset), 0, None).await;
    let braces = |open: &str, levels: usize, inner: &str| {
        format!("{}{inner}{}", open.repeat(levels), "}".repeat(levels))
    };
    let hostile = [
        format!("description(\"{}\")", braces("{", 8_000, "")),
        format!("description('{}')", braces("{", 8_000, "")),
        format!("description(glob:'{}')", braces("{", 300, "x")),
        format!("description(glob-i:('{}'))", braces("{", 300, "x")),
        format!("bookmarks('{}')", braces("{", 7_500, "")),
        format!("diff_lines(\"{}\")", braces("{", 7_500, "")),
        // A brace that an escape hides from a look at the text.
        format!("description(\"{}\")", braces("\\x7b", 3_000, "")),
        // Braces that globset doesn't count, which close nothing.
        format!("description('{}')", braces("{[}]", 2_500, "")),
        format!("description('{}')", braces("{\\}", 2_500, "")),
        format!("description('{}')", braces("{[]}]", 2_500, "")),
        format!("description('{}')", braces("{[!]}]", 2_000, "")),
        format!(
            "description(regex:'{}{}')",
            "(".repeat(8_000),
            ")".repeat(8_000)
        ),
        format!(
            "description(regex:'{}')",
            "(?:".repeat(200) + &")".repeat(200)
        ),
        format!("description(regex:'x{}')", "{1}".repeat(5_000)),
        r"description(regex:'\w{1000}')".to_owned(),
        r"description(regex-i:'((x{100}){100}){100}')".to_owned(),
        vec![r"description(regex:'\w{9}')"; 400].join("|"),
        // Older operations hold commits that a push removed since.
        "at_operation(@-, all())".to_owned(),
        "main | heads(at_operation(@--, all()))".to_owned(),
    ];
    for revset in &hostile {
        let start: String = revset.chars().take(40).collect();
        let err = log(revset).await.unwrap_err();
        assert_eq!(err.code, "bad_revset", "{start}: {}", err.message);
        let err = reads::resolve(&fixture.state, &path, revset)
            .await
            .unwrap_err();
        assert_eq!(err.code, "bad_revset", "{start}: {}", err.message);
    }

    for revset in [
        format!("description('{}*')", braces("{", 50, "feat")),
        format!(
            "description(regex:'{}feat{}')",
            "(".repeat(40),
            ")".repeat(40)
        ),
        r"description(regex:'^(feat|fix)(\(\w+\))?: .{1,50}')".to_owned(),
        r"description(regex-i:'\b\w{3,40}\b')".to_owned(),
        r"description('*\{brace\}*')".to_owned(),
        "description('*[{]brace[}]*')".to_owned(),
        "description(substring:'{brace}')".to_owned(),
    ] {
        let page = log(&revset).await.unwrap();
        assert_eq!(page.commits.len(), 1, "{revset}");
    }
}

/// A date can be relative to now, so the same revset can answer differently without an operation.
#[tokio::test]
async fn logs_by_date_are_not_kept() {
    use crate::server::reads;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "a");
    fixture.push(objects, &[("main", &a)], &[]).await;
    let path = Fixture::path();
    let project = fixture.state.registry.get(&path).await.unwrap();
    let state = reads::Memoized::of(&fixture.state, &path).await.unwrap();
    let runs = std::cell::Cell::new(0);
    let read = async |revset: &str| {
        let args = (revset.to_owned(), 0);
        let read = async {
            runs.set(runs.get() + 1);
            Ok::<_, ApiError>(runs.get())
        };
        state.read("log", &args, read).await.unwrap()
    };
    let by_date = "main & author_date(after:\"1 day ago\")";
    assert_eq!((read(by_date).await, read(by_date).await), (1, 2));
    assert_eq!((read("main").await, read("main").await), (3, 3));
    drop(project);
}

#[tokio::test]
async fn large_files_are_decoded_only_up_to_the_cap() {
    use crate::server::reads;

    let limits = Limits {
        max_file_text: 1000,
        ..Limits::default()
    };
    let fixture = Fixture::with_limits(limits.clone()).await;
    let mut objects = Objects::new();
    let text = text_of(8 << 20);
    let noise = noise(2 << 20, 0x2545_f491_4f6c_dd1d);
    let root = objects.tree(&[("big.txt", &text), ("noise.bin", &noise)]);
    let a = objects.commit(1, &[], &root, "a");
    fixture.push(objects, &[("main", &a)], &[]).await;

    // A new server process, whose caches hold nothing.
    let state = fixture.store.state(limits).await;
    let path = Fixture::path();
    reads::browse(&state, &path, None, "").await.unwrap();
    let project = state.registry.get(&path).await.unwrap();
    for (name, size, binary) in [
        ("big.txt", text.len(), false),
        ("noise.bin", noise.len(), true),
    ] {
        let before = project.decoded_bytes();
        let file = reads::browse(&state, &path, None, name)
            .await
            .unwrap()
            .file
            .unwrap();
        assert!(project.decoded_bytes() - before <= 1000, "{name}");
        assert_eq!(file.size, i64::try_from(size).unwrap(), "{name}");
        assert!(file.truncated && !file.too_large, "{name}");
        assert_eq!(file.binary, binary, "{name}");
        if !binary {
            assert_eq!(file.text.unwrap().as_bytes(), &text[..1000]);
        }
    }
    // The raw endpoint sends all of it.
    let segments = ["alice", "reads", "raw", "main", "big.txt"].map(str::to_owned);
    let response = rest_read(&state, &segments, &vec![]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_bytes(response).await, text);
}

#[tokio::test]
async fn diffs_stop_at_their_limits_and_quote_paths_as_git_does() {
    use crate::server::reads;

    let limits = Limits {
        max_patch_bytes: 300,
        max_diff_side_bytes: 4096,
        ..Limits::default()
    };
    let fixture = Fixture::with_limits(limits.clone()).await;
    let mut objects = Objects::new();
    let lines = |prefix: &str| -> String { (0..100).map(|i| format!("{prefix} {i}\n")).collect() };
    let (old, new) = (lines("old"), lines("new"));
    let big_old = text_of(10_000);
    let mut big_new = big_old.clone();
    big_new[5] = b'!';
    let odd = "we\"ird\nname.txt";
    let tree_a = objects.tree(&[
        ("big.txt", &big_old),
        ("p.txt", old.as_bytes()),
        (odd, b"x\n"),
    ]);
    let tree_b = objects.tree(&[
        ("big.txt", &big_new),
        ("p.txt", new.as_bytes()),
        (odd, b"y\n"),
    ]);
    let a = objects.commit(1, &[], &tree_a, "a");
    let b = objects.commit(2, &[&a], &tree_b, "b");
    fixture.push(objects, &[("main", &b)], &[]).await;

    let state = fixture.store.state(limits).await;
    let path = Fixture::path();
    let project = state.registry.get(&path).await.unwrap();
    let before = project.decoded_bytes();
    let view = reads::diff(&state, &path, "main").await.unwrap();
    assert!(!view.truncated);
    assert_eq!(view.changed, 3);
    // Neither side of big.txt is decoded: its sizes come from the frame headers.
    assert!(project.decoded_bytes() - before < 10_000);
    let big = &view.files[0];
    assert_eq!(big.path, "big.txt");
    assert!(big.too_large && big.patch.is_none() && !big.patch_too_large);
    // The patch of p.txt passes 300 bytes: it is dropped, its lines still counted.
    let p = &view.files[1];
    assert!(p.patch_too_large && !p.too_large && p.patch.is_none());
    assert_eq!((p.additions, p.deletions), (100, 100));
    let quoted = "\"a/we\\\"ird\\nname.txt\"";
    let quoted_b = "\"b/we\\\"ird\\nname.txt\"";
    assert_eq!(
        view.files[2].patch.as_deref(),
        Some(
            format!(
                "diff --git {quoted} {quoted_b}\n--- {quoted}\n+++ {quoted_b}\n\
                 @@ -1,1 +1,1 @@\n-x\n+y\n"
            )
            .as_str()
        )
    );
}

#[tokio::test]
async fn conflicts_listings_and_kind_conflicts_stay_within_their_limits() {
    use crate::server::reads;
    use crate::server::reads::RegionKind;
    use crate::server::repo::files::EntryKind;

    let limits = Limits {
        max_conflict_lines: 5,
        max_conflicted_paths: 2,
        max_dir_entries: 3,
        max_diff_side_bytes: 4096,
        ..Limits::default()
    };
    let fixture = Fixture::with_limits(limits).await;
    let mut objects = Objects::new();
    let big = |byte: u8| {
        let mut content = text_of(3000);
        content[10] = byte;
        content
    };
    let (big_left, big_base, big_right) = (big(b'L'), big(b'B'), big(b'R'));
    let side1 = entries_tree(
        &mut objects,
        &[
            ("big.txt", Entry::File(&big_left)),
            ("c.txt", Entry::File(b"c1\nc2\nc3\nL\n")),
            ("d.txt", Entry::File(b"d1\n")),
            ("t", Entry::File(b"one\n")),
        ],
    );
    let base = entries_tree(
        &mut objects,
        &[
            ("big.txt", Entry::File(&big_base)),
            ("c.txt", Entry::File(b"c1\nc2\nc3\nx\n")),
            ("d.txt", Entry::File(b"d\n")),
            ("t", Entry::File(b"file\n")),
        ],
    );
    let side2 = entries_tree(
        &mut objects,
        &[
            ("big.txt", Entry::File(&big_right)),
            ("c.txt", Entry::File(b"c1\nc2\nc3\nR\n")),
            ("d.txt", Entry::File(b"d2\n")),
            ("t", Entry::Link("target")),
        ],
    );
    let parent = objects.commit(1, &[], &base.0, "base");
    let merged = merge_commit(
        &mut objects,
        5,
        &parent,
        &[&side1, &base, &side2],
        &["left", "base", "right"],
    );
    fixture.push(objects, &[("main", &merged)], &[]).await;
    let path = Fixture::path();
    let state = &fixture.state;

    let listed = reads::conflicts(state, &path, "main").await.unwrap();
    let paths: Vec<&str> = listed
        .paths
        .iter()
        .map(|found| found.path.as_str())
        .collect();
    assert_eq!(paths, ["big.txt", "c.txt"]);
    assert!(listed.truncated);
    let root = reads::browse(state, &path, None, "").await.unwrap();
    assert_eq!(root.entries.unwrap().len(), 3);
    assert!(root.entries_truncated);

    // The regions stop before they pass 5 lines.
    let c = reads::conflict(state, &path, "main", "c.txt")
        .await
        .unwrap()
        .file;
    assert!(c.truncated);
    assert_eq!(c.regions.len(), 1);
    assert_eq!(
        (c.regions[0].kind, c.regions[0].lines.len()),
        (RegionKind::Resolved, 3)
    );
    let d = reads::conflict(state, &path, "main", "d.txt")
        .await
        .unwrap()
        .file;
    assert!(!d.truncated && d.regions.len() == 1);
    // Files over the side limit are not read.
    let big = reads::conflict(state, &path, "main", "big.txt")
        .await
        .unwrap()
        .file;
    assert!(big.truncated && big.regions.is_empty());
    let file = reads::browse(state, &path, None, "big.txt")
        .await
        .unwrap()
        .file
        .unwrap();
    assert!(file.too_large && file.text.is_none() && !file.binary);
    assert_eq!(file.size, 9000);
    let (status, body) = rest_get(&fixture, "raw/main/big.txt", &[]).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("conflict_too_large"))
    );

    // A file and a symlink: the Files view shows jj's description, as the diff does.
    let t = reads::browse(state, &path, None, "t")
        .await
        .unwrap()
        .file
        .unwrap();
    assert_eq!(t.kind, EntryKind::Conflict);
    assert!(t.kind_conflict && !t.binary && !t.too_large);
    let description = t.text.unwrap();
    assert!(!description.is_empty());
    let diff = reads::diff(state, &path, "main").await.unwrap();
    let names: Vec<&str> = diff.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(names, ["big.txt", "c.txt", "d.txt", "t"]);
    assert!(diff.files[0].too_large);
    let patch = diff.files[3].patch.as_deref().unwrap();
    for line in description.lines() {
        assert!(
            patch.contains(&format!("\n+{line}\n")),
            "{line:?} in {patch}"
        );
    }
    // The diff's conflict regions share the 5 lines: d.txt's 3 fit, then t's 3 do not.
    assert!(diff.files[1].conflict.is_none());
    assert!(diff.files[2].conflict.is_some());
    assert!(diff.files[3].conflict.is_none());
}

#[tokio::test]
async fn rest_takes_decoded_segments_guards_callers_and_sandboxes_raw_files() {
    use crate::server::auth::ApiCaller;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let svg: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
    let tree = objects.tree(&[("logo.svg", svg)]);
    let a = objects.commit(1, &[], &tree, "a");
    fixture.push(objects, &[("feature/x", &a)], &[]).await;

    // Treat decodes each segment of `/api/v1/projects/[...rest]` on its own, so `feature%2Fx`
    // arrives as the one segment `feature/x`.
    let get = |resource: &[&str]| {
        let segments: Vec<String> = ["alice", "reads"]
            .iter()
            .chain(resource)
            .map(|segment| (*segment).to_owned())
            .collect();
        let state = fixture.state.clone();
        async move { rest_read(&state, &segments, &vec![]).await }
    };
    for resource in [
        &["files", "feature/x", "logo.svg"][..],
        &["diff", "feature/x"],
        &["compare", "feature/x", "feature/x"],
        &["conflicts", "feature/x"],
    ] {
        let response = get(resource).await;
        assert_eq!(response.status(), StatusCode::OK, "{resource:?}");
    }
    let response = get(&["raw", "feature/x", "logo.svg"]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers["content-type"], "image/svg+xml");
    assert_eq!(
        headers["content-security-policy"],
        "default-src 'none'; style-src 'unsafe-inline'; sandbox"
    );
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["cache-control"], "private, no-cache");
    assert!(headers.get("content-disposition").is_none());
    assert_eq!(&body_bytes(response).await[..], svg);

    // The route's guard refuses an API caller whose token is not valid.
    let (parts, ()) = treat::axum::http::Request::builder()
        .uri("/api/v1/projects/alice/reads/refs")
        .header("authorization", "Bearer not-a-token")
        .body(())
        .unwrap()
        .into_parts();
    let err = super::extract::<ApiCaller>(&fixture.state, &parts)
        .await
        .err()
        .expect("bad token refused");
    assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn crafted_flakes_are_problems_not_crashes() {
    use crate::server::reads;

    const DEEP: usize = 100_000;
    const HOPS: usize = 20_000;
    let fixture = Fixture::new().await;
    let nix = format!(
        "{{ description = \"deep\"; inputs.x = {{ }}; x = {}{}; }}",
        "[".repeat(DEEP),
        "]".repeat(DEEP)
    );
    let mut inputs: Vec<String> = (0..HOPS)
        .map(|i| format!("\"a{i}\": [\"a{}\"]", i + 1))
        .collect();
    inputs.push(format!("\"a{HOPS}\": \"n\""));
    let lock = format!(
        r#"{{"version": 7, "root": "root", "nodes": {{
            "root": {{"inputs": {{{}}}}},
            "n": {{"locked": {{"type": "path", "path": "/n"}}}}}}}}"#,
        inputs.join(",")
    );
    let mut objects = Objects::new();
    let tree = objects.tree(&[
        ("flake.lock", lock.as_bytes()),
        ("flake.nix", nix.as_bytes()),
    ]);
    let commit = objects.commit(1, &[], &tree, "crafted flake");
    fixture.push(objects, &[("main", &commit)], &[]).await;

    let started = std::time::Instant::now();
    let view = reads::flake(&fixture.state, &Fixture::path(), Some("main"))
        .await
        .unwrap()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed < std::time::Duration::from_secs(20), "{elapsed:?}");
    assert_eq!(
        view.problems,
        ["flake.nix nests deeper than 128 levels at line 1, so it is read only up to there"]
    );
    let nix = view.nix.unwrap();
    assert_eq!(nix.description.unwrap().string.as_deref(), Some("deep"));
    let names: Vec<&str> = nix.inputs.iter().map(|input| input.name.as_str()).collect();
    assert_eq!(names, ["x"]);
    let lock = view.lock.unwrap();
    assert_eq!(lock.nodes[0].inputs.len(), HOPS + 1);
    assert!(
        lock.nodes[0]
            .inputs
            .iter()
            .all(|input| input.target.as_deref() == Some("n"))
    );
}

#[tokio::test]
async fn tack_pinsets_read_from_dot_tack() {
    use crate::server::reads;

    let fixture = Fixture::new().await;
    let origin = fixture.state.auth_runtime.origin.clone();
    let pins_toml = format!(
        r#"[tack]
recomposable = true

[shorturls]
shelter = "git+{origin}/{{path}}.git"

[inputs.nixpkgs]
url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst"

[inputs.desktop.niri]
url = "github:niri-wm/niri"

[inputs.api]
url = "shelter:alice/api"
"#
    );
    let pins_toml = pins_toml.as_bytes();
    let pins_lock = br#"{
  "$declared": {
    "nixpkgs": "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst"
  },
  "nixpkgs": {
    "type": "tarball",
    "url": "https://releases.nixos.org/nixpkgs/nixpkgs-27.05/nixexprs.tar.zst",
    "rev": "1e69be93f90631933f1b6cb823bc985c152d2575",
    "narHash": "sha256-TqYGLvvevR9E1EF4SG3Juq2yTNZ3bhzbSDR5BchNoX4=",
    "lastModified": 1797493581
  }
}"#;
    let mut objects = Objects::new();
    let tack_dir = objects.tree(&[("pins.lock.json", pins_lock), ("pins.toml", pins_toml)]);
    let root = objects.tree_entries(&[("40000", ".tack", &tack_dir)]);
    let commit = objects.commit(1, &[], &root, "tack only");
    fixture.push(objects, &[("main", &commit)], &[]).await;

    let view = reads::flake(&fixture.state, &Fixture::path(), Some("main"))
        .await
        .unwrap()
        .unwrap();
    assert!(view.nix.is_none());
    assert!(view.lock.is_none());
    assert!(view.entrypoint.is_none());
    assert!(view.problems.is_empty(), "{:?}", view.problems);
    let tack = view.tack.unwrap();
    let config = tack.config.unwrap();
    assert!(config.recomposable);
    assert_eq!(config.groups, ["desktop"]);
    assert_eq!(config.inputs.len(), 3);
    let api = config.inputs.iter().find(|i| i.name == "api").unwrap();
    assert_eq!(api.shelter_project.as_deref(), Some("alice/api"));
    let lock = tack.lock.unwrap();
    assert_eq!(lock.entries.len(), 1);
    assert_eq!(lock.entries[0].kind.as_deref(), Some("tarball"));

    // Adding default.nix (and ci.nix taking precedence) marks the pinset evaluable.
    let mut objects = Objects::new();
    let tack_dir = objects.tree(&[("pins.lock.json", pins_lock), ("pins.toml", pins_toml)]);
    let default_nix = objects.raw(ObjectKind::File, b"{ packages = {}; }");
    let root_default = objects.tree_entries(&[
        ("40000", ".tack", &tack_dir),
        ("100644", "default.nix", &default_nix),
    ]);
    let commit_default = objects.commit(2, &[&commit], &root_default, "tack default.nix");
    let ci_nix = objects.raw(ObjectKind::File, b"{ checks = {}; }");
    let root_ci = objects.tree_entries(&[
        ("40000", ".tack", &tack_dir),
        ("100644", "ci.nix", &ci_nix),
        ("100644", "default.nix", &default_nix),
    ]);
    let commit_ci = objects.commit(3, &[&commit_default], &root_ci, "tack ci.nix");
    fixture
        .push(
            objects,
            &[("with-default", &commit_default), ("with-ci", &commit_ci)],
            &[],
        )
        .await;
    let default_view = reads::flake(&fixture.state, &Fixture::path(), Some("with-default"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(default_view.entrypoint.as_deref(), Some("default.nix"));
    let ci_view = reads::flake(&fixture.state, &Fixture::path(), Some("with-ci"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ci_view.entrypoint.as_deref(), Some("ci.nix"));
}

/// The numbers of the binary cache are those of now: a build publishes no operation.
#[tokio::test]
async fn a_flake_shows_the_binary_cache_as_it_is_now() {
    use crate::server::cache_storage::{BuildArtifact, NewNar};
    use crate::server::reads;

    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("flake.nix", FLAKE_NIX)]);
    let commit = objects.commit(1, &[], &tree, "flake");
    fixture.push(objects, &[("main", &commit)], &[]).await;
    let path = Fixture::path();
    let summary = async || reads::flake(&fixture.state, &path, None).await;
    assert_eq!(
        summary().await.unwrap().unwrap().cache_summary,
        Default::default()
    );

    let project = fixture.project().await;
    let hash = "0".repeat(52);
    let nar = NewNar {
        path_hash: &hash[..32],
        nar_hash: &hash,
        narinfo: "",
        deriver: None,
        body: b"nar",
    };
    project
        .storage
        .put_nar(project.id, nar, now_millis())
        .await
        .unwrap();
    let build = BuildArtifact {
        kind: "packages".into(),
        attr: "demo".into(),
        system: "x86_64-linux".into(),
        store_path: format!("/nix/store/{}-demo", &hash[..32]),
        nar_hash: hash.clone(),
        nar_sha256: "00".repeat(32),
        nar_size: 3,
    };
    let id = hex::encode(&commit);
    project
        .storage
        .record_builds(project.id, &id, &[build], now_millis())
        .await
        .unwrap();
    let after = summary().await.unwrap().unwrap().cache_summary;
    assert_eq!((after.nar_count, after.build_count), (1, 1));
    assert_eq!(after.recent_builds[0].attr, "demo");

    // A failed read is no empty cache.
    let drop_table = "ALTER TABLE shelter_builds RENAME TO shelter_builds_gone";
    sea_orm::ConnectionTrait::execute_unprepared(&fixture.state.db, drop_table)
        .await
        .unwrap();
    assert_eq!(
        summary().await.err().unwrap().status,
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

/// A card compares the lock file with the one before, and says so where one can't be read.
#[tokio::test]
async fn lock_cards_never_call_every_input_new() {
    use crate::server::reads;

    let fixture = Fixture::new().await;
    let changed = String::from_utf8(FLAKE_LOCK.to_vec())
        .unwrap()
        .replace("b1d9ab70", "c2e0bc81");
    let mut objects = Objects::new();
    let lock = |objects: &mut Objects, text: &[u8]| objects.tree(&[("flake.lock", text)]);
    let without = objects.tree(&[("a.txt", b"a\n")]);
    let old = lock(&mut objects, FLAKE_LOCK);
    let new = lock(&mut objects, changed.as_bytes());
    let huge = lock(&mut objects, &vec![b' '; reads::MAX_FLAKE_FILE + 1]);
    let root = objects.commit(1, &[], &without, "root");
    let added = objects.commit(2, &[&root], &old, "added");
    let bumped = objects.commit(3, &[&added], &new, "bumped");
    let side = objects.commit(4, &[&added], &old, "side");
    let merge = objects.commit(5, &[&bumped, &side], &old, "merge that undoes it");
    let unreadable = objects.commit(6, &[&added], &huge, "huge");
    let fixed = objects.commit(7, &[&unreadable], &old, "fixed");
    let heads = [("main", &merge), ("fixed", &fixed)];
    fixture.push(objects, &heads, &[]).await;

    let path = Fixture::path();
    let cards = async |commit: &Bytes| {
        let view = reads::diff(&fixture.state, &path, &hex::encode(commit))
            .await
            .unwrap();
        assert!(view.files.iter().any(|file| file.path == "flake.lock"));
        (view.lock_diffs.iter())
            .map(|card| {
                let changed = (card.added, card.updated, card.removed);
                (changed, card.unreadable.is_some())
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(cards(&added).await, [((2, 0, 0), false)]);
    assert_eq!(cards(&bumped).await, [((0, 1, 0), false)]);
    // Against the merge of its parents.
    assert_eq!(cards(&merge).await, [((0, 1, 0), false)]);
    for commit in [&unreadable, &fixed] {
        assert_eq!(cards(commit).await, [((0, 0, 0), true)]);
    }
}

/// Large files are sent piece by piece, whether they are stored compressed or not.
#[tokio::test]
async fn large_raw_files_arrive_whole() {
    let fixture = Fixture::new().await;
    let noisy = noise(5 << 20, 3);
    let text = "a line that repeats\n".repeat(400_000).into_bytes();
    let mut binary = text.clone();
    binary[10] = 0;
    let mut objects = Objects::new();
    let files: [(&str, &[u8]); 3] = [("binary", &binary), ("noise.png", &noisy), ("text", &text)];
    let tree = objects.tree(&files);
    let commit = objects.commit(1, &[], &tree, "large");
    fixture.push(objects, &[("main", &commit)], &[]).await;
    let project = fixture.project().await;
    let alice = super::user_with_token(&fixture.state, "alice", false).await;
    let types = [
        "application/octet-stream",
        "image/png",
        "text/plain; charset=utf-8",
    ];
    for ((name, content), kind) in files.into_iter().zip(types) {
        let before = project.decoded_bytes();
        let uri = format!("/api/v1/projects/{PATH}/raw/main/{name}");
        let reply =
            super::send_as(&fixture.app, "GET", &uri, Some(&alice.bearer()), Vec::new()).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers["content-length"], content.len().to_string());
        assert_eq!(reply.headers["content-type"], kind);
        assert!(reply.body == content, "{name}");
        // Only its start was decoded at once.
        assert!(project.decoded_bytes() - before <= 2 << 20, "{name}");
    }
}

/// A power loss can leave files of the jj cache empty, as jj writes them without a sync. Reads then make
/// it anew.
#[tokio::test]
async fn a_damaged_jj_cache_is_rebuilt() {
    let fixture = Fixture::new().await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let a = objects.commit(1, &[], &tree, "a");
    fixture.push(objects, &[("main", &a)], &[]).await;
    fixture.snapshot().await;
    let repo = fixture
        .store
        .storage
        .jj_dir(fixture.project().await.id)
        .join("repo");
    assert!(repo.join("shelter/ready").exists());
    for damaged in ["store/type", "op_store/type", "index/type", "op_heads"] {
        let path = repo.join(damaged);
        assert!(path.exists(), "{damaged}");
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::write(&path, b"").unwrap();
        }
        // The next server, which has nothing in memory.
        let state = fixture.store.state(Limits::default()).await;
        let snapshot = state.registry.snapshot(&Fixture::path()).await;
        let found = snapshot.unwrap().resolve("main").await.unwrap();
        assert_eq!(found, commit_id(&a), "{damaged}");
    }
}
