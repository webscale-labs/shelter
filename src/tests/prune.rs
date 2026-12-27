//! `prune` and the release of superseded packs against a temporary store
//! shared by two server processes.

use std::time::Duration;

use bytes::Bytes;
use prost::Message as _;
use sha2::Digest as _;
use shelter_proto::ObjectKind;
use shelter_proto::pb;
use treat::axum::Router;
use treat::axum::http::StatusCode;

use super::objects::{Objects, git_commit, object_id};
use super::{TestStore, call, create_project, push_pack, storage_id, update, view};
use crate::server::pack_file;
use crate::server::project::Limits;
use crate::server::project::Project;
use crate::server::project::Registry;
use crate::server::prune;
use crate::server::push;
use crate::server::push::Authority;
use crate::server::push::Publish;
use crate::server::push::PushContext;
use crate::server::storage::HiddenRef;
use crate::server::storage::ProjectId;
use crate::server::storage::ProjectPath;
use crate::server::storage::Released;
use crate::server::storage::SUPERSEDED_GRACE;
use crate::server::storage::UPLOAD_GRACE;
use crate::server::storage::now_millis;

const PATH: &str = "alice/demo";
const PROJECT: &str = "/api/shelter/v1/projects/alice/demo";
const SECRET: &[u8] = b"SECRET-TOKEN hunter2\n";

async fn create(app: &Router) -> ProjectId {
    storage_id(&create_project(app, PATH).await)
}

/// Pushes `pack` inline and moves `main` from `expected` to `new`.
async fn push(app: &Router, pack: Bytes, expected: Option<&Bytes>, new: &Bytes) {
    push_pack(app, PATH, pack, vec![update("main", expected, Some(new))]).await;
}

async fn get_object(app: &Router, id: &Bytes) -> StatusCode {
    let uri = format!("{PROJECT}/objects/file/{}", hex::encode(id));
    call(app, "GET", &uri, Vec::new()).await.0
}

/// The indexes of the packs the project can read.
async fn pack_indexes(store: &TestStore, project: ProjectId) -> Vec<(String, pb::PackIndex)> {
    let mut indexes = Vec::new();
    for id in store.pack_ids(project).await {
        let (bytes, _) = store
            .storage
            .read_pack(project, &id, None)
            .await
            .unwrap()
            .unwrap();
        let (index, _) = pack_file::split(&id, bytes).unwrap();
        indexes.push((id, index));
    }
    indexes
}

fn readme(version: u32) -> Vec<u8> {
    let mut text = String::new();
    for line in 0..200 {
        text.push_str(&format!(
            "line {line}: the quick brown fox {}\n",
            line * 7919 % 1013
        ));
    }
    text.push_str(&format!("version {version}\n"));
    text.into_bytes()
}

#[tokio::test]
async fn prune_and_release_remove_unreachable_objects() {
    let store = TestStore::new().await;
    let storage = store.storage.clone();
    let key = ProjectPath::parse("alice/demo").unwrap();
    let a = store.app(Limits::default()).await;
    let b = store.app(Limits::default()).await;
    let project = create(&a).await;
    // Commit 1 leaks a secret; commit 2 replaces it with an unrelated
    // history (its README stored as a delta against commit 1's); commit 3
    // builds on commit 2 (README stored as a delta against commit 2's).
    let (r1, r2, r3) = (readme(1), readme(2), readme(3));
    let (pack1, c1) = git_commit(
        "add secret",
        &[],
        &[("README", &r1, None), ("secret.txt", SECRET, None)],
    );
    push(&a, pack1, None, &c1).await;
    let secret_id = object_id(ObjectKind::File, SECRET);
    assert_eq!(get_object(&b, &secret_id).await, StatusCode::OK);

    let (pack2, c2) = git_commit("start over", &[], &[("README", &r2, Some(&r1))]);
    push(&a, pack2, Some(&c1), &c2).await;
    let (pack3, c3) = git_commit("edit readme", &[&c2], &[("README", &r3, Some(&r2))]);
    push(&a, pack3, Some(&c2), &c3).await;
    let (r1_id, r2_id, r3_id) = (
        object_id(ObjectKind::File, &r1),
        object_id(ObjectKind::File, &r2),
        object_id(ObjectKind::File, &r3),
    );
    let stored_delta_base = |indexes: &[(String, pb::PackIndex)], id: &Bytes| {
        indexes
            .iter()
            .flat_map(|(_, index)| &index.entries)
            .find(|entry| entry.kind == ObjectKind::File as u32 && entry.id == *id)
            .map(|entry| entry.delta_base_id.clone())
    };
    let before = pack_indexes(&store, project).await;
    assert_eq!(stored_delta_base(&before, &r2_id), Some(r1_id.clone()));
    assert_eq!(stored_delta_base(&before, &r3_id), Some(r2_id.clone()));

    // An upload that is never pushed.
    let (orphan, _) = git_commit("orphan", &[], &[("orphan.txt", b"never published\n", None)]);
    let (status, body) = call(&a, "POST", &format!("{PROJECT}/packs"), orphan).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let orphan_id = pb::PackUploadResponse::decode(body).unwrap().pack_id;

    let expected = prune::PruneReport {
        op_seq: None,
        pack_id: None,
        retained_commits: 2,
        retained_objects: 6,
        removed_commits: 1,
        removed_objects: 4,
        removed_bytes: 0,
        removed_cache_entries: 0,
    };
    let comparable = |report: &prune::PruneReport| prune::PruneReport {
        pack_id: None,
        removed_bytes: 0,
        ..report.clone()
    };

    // A dry run changes nothing.
    let dry = prune::prune(storage.clone(), &key, true).await.unwrap();
    assert_eq!(comparable(&dry), expected);
    assert!(dry.removed_bytes > 0);
    assert_eq!(view(&b, PATH).await.op_seq, 3);

    let report = prune::prune(storage.clone(), &key, false).await.unwrap();
    assert_eq!(
        comparable(&report),
        prune::PruneReport {
            op_seq: Some(4),
            removed_cache_entries: report.removed_cache_entries,
            ..expected
        }
    );
    // A dry run writes no pack.
    assert_eq!(
        (dry.pack_id, dry.removed_bytes),
        (None, report.removed_bytes)
    );
    assert_eq!(store.clone_count(project).await, 0);
    let new_pack = report.pack_id.clone().unwrap();
    let op = storage.latest_op(project).await.unwrap().unwrap();
    assert_eq!(op.seq, 4);
    assert_eq!(op.packs, vec![new_pack.clone()]);
    assert_eq!(op.description, "prune");
    assert_eq!(
        op.view.as_ref().unwrap().bookmarks[0].target,
        Some(pb::RefTarget::normal(c3.clone()))
    );

    // Pushed and pruned pack files are both named by the SHA-256 of their
    // bytes.
    let ids = store.pack_ids(project).await;
    assert_eq!(ids.len(), 5);
    for id in &ids {
        let (bytes, _) = storage.read_pack(project, id, None).await.unwrap().unwrap();
        assert_eq!(&hex::encode(sha2::Sha256::digest(&bytes)), id);
    }

    // The new pack keeps r3's delta (its base is retained) and drops r2's.
    let after = pack_indexes(&store, project).await;
    let pruned: Vec<_> = after
        .iter()
        .filter(|(id, _)| *id == new_pack)
        .cloned()
        .collect();
    assert_eq!(pruned.len(), 1);
    assert_eq!(pruned[0].1.entries.len(), 6);
    assert_eq!(pruned[0].1.commits.len(), 2);
    assert_eq!(stored_delta_base(&pruned, &r2_id), Some(Bytes::new()));
    assert_eq!(stored_delta_base(&pruned, &r3_id), Some(r2_id.clone()));
    assert_eq!(stored_delta_base(&pruned, &secret_id), None);

    // Nothing is left to prune.
    let again = prune::prune(storage.clone(), &key, false).await.unwrap();
    assert_eq!(again.op_seq, None);
    assert_eq!(again.removed_objects, 0);

    // Within the grace periods nothing is released.
    let now = now_millis();
    assert_eq!(
        storage.release_expired(now).await.unwrap(),
        Released::default()
    );
    assert_eq!(store.pack_ids(project).await.len(), 5);

    // After the superseded grace the replaced packs go; the orphan upload
    // stays until its own grace ends.
    let superseded = now + SUPERSEDED_GRACE.as_millis() as i64 + 1;
    assert_eq!(
        storage.release_expired(superseded).await.unwrap(),
        Released {
            packs: 3,
            clones: 0
        }
    );
    let mut remaining = store.pack_ids(project).await;
    remaining.sort();
    let mut expected_remaining = vec![new_pack.clone(), orphan_id.clone()];
    expected_remaining.sort();
    assert_eq!(remaining, expected_remaining);
    let unpublished = now + UPLOAD_GRACE.as_millis() as i64 + 1;
    assert_eq!(
        storage.release_expired(unpublished).await.unwrap(),
        Released {
            packs: 1,
            clones: 0
        }
    );
    assert_eq!(store.pack_ids(project).await, vec![new_pack.clone()]);
    for released in before.iter().map(|(id, _)| id).chain([&orphan_id]) {
        assert!(
            storage
                .read_pack(project, released, None)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        storage.release_expired(unpublished).await.unwrap(),
        Released::default()
    );

    // No readable pack mentions the secret any more.
    for id in store.pack_ids(project).await {
        let (bytes, _) = storage
            .read_pack(project, &id, None)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !bytes.windows(SECRET.len()).any(|w| w == SECRET),
            "pack {id} contains the secret"
        );
    }

    // Both server processes serve the pruned state once they refresh: the
    // secret is gone and retained objects are read from the new pack.
    for app in [&b, &a] {
        assert_eq!(view(app, PATH).await.op_seq, 4);
        assert_eq!(get_object(app, &secret_id).await, StatusCode::NOT_FOUND);
        assert_eq!(get_object(app, &r1_id).await, StatusCode::NOT_FOUND);
        assert_eq!(get_object(app, &r2_id).await, StatusCode::OK);
        assert_eq!(get_object(app, &r3_id).await, StatusCode::OK);
        let fetch = pb::FetchRequest {
            bookmarks: vec!["main".into()],
            ..Default::default()
        };
        let (status, body) = call(
            app,
            "POST",
            &format!("{PROJECT}/fetch"),
            fetch.encode_to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
    }
}

#[tokio::test]
async fn release_keeps_published_packs() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    let project = create(&app).await;
    let (pack, commit) = git_commit("first", &[], &[("a.txt", b"a\n", None)]);
    push(&app, pack, None, &commit).await;
    let later = now_millis() + 2 * UPLOAD_GRACE.as_millis() as i64;
    assert_eq!(
        store.storage.release_expired(later).await.unwrap(),
        Released::default()
    );
    assert_eq!(pack_indexes(&store, project).await.len(), 1);
}

/// Publishes `pack` inline with one ref update; it must be accepted.
async fn publish(
    project: &Project,
    pack: Bytes,
    kind: pb::RefKind,
    update: pb::RefUpdate,
    context: &PushContext,
    authority: Authority,
) {
    let response = push::publish(
        project,
        Publish {
            packs: vec![],
            pack: pack.into(),
            updates: vec![(kind, update)],
            pins: vec![],
            description: String::new(),
            client: "test".into(),
            context,
            authority,
        },
    )
    .await
    .unwrap();
    assert!(response.accepted, "{response:?}");
}

fn sorted(ids: &[&Bytes]) -> Vec<Bytes> {
    let mut ids: Vec<Bytes> = ids.iter().map(|&id| id.clone()).collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn pins_keep_proposal_history_through_pushes_compaction_and_prune() {
    let store = TestStore::new().await;
    let storage = store.storage.clone();
    let key = ProjectPath::parse("alice/demo").unwrap();
    let app = store.app(Limits::default()).await;
    create(&app).await;
    let registry = Registry::new(
        storage.clone(),
        Limits {
            compact_min_packs: 2,
            ..Limits::default()
        },
    );
    let project = registry.get(&key).await.unwrap();
    let commit = |message: &'static str, parent: Option<&Bytes>| {
        let parents: Vec<&Bytes> = parent.into_iter().collect();
        git_commit(message, &parents, &[("f.txt", message.as_bytes(), None)])
    };
    let none = PushContext::default();
    let context = PushContext {
        writable_proposals: ["pr-1".to_owned()].into(),
        source_bookmarks: ["feature".to_owned()].into(),
        target_bookmarks: ["main".to_owned()].into(),
        ..Default::default()
    };
    let (bookmark, proposal) = (pb::RefKind::Bookmark, pb::RefKind::Proposal);
    let pinned = || -> Vec<Bytes> { project.pinned_commits().iter().cloned().collect() };
    let added = || project.current_op().added_pins.clone();

    let (pack, t1) = commit("trunk 1", None);
    publish(
        &project,
        pack,
        bookmark,
        update("main", None, Some(&t1)),
        &context,
        Authority::Protocol,
    )
    .await;
    let (pack, s1) = commit("source 1", None);
    publish(
        &project,
        pack,
        bookmark,
        update("feature", None, Some(&s1)),
        &context,
        Authority::Protocol,
    )
    .await;
    let (pack, p1) = commit("proposal 1", None);
    publish(
        &project,
        pack,
        proposal,
        update("pr-1", None, Some(&p1)),
        &none,
        Authority::Server,
    )
    .await;
    // Creating refs pins nothing; neither does fast-forwarding the target or the source.
    let (pack, t2) = commit("trunk 2", Some(&t1));
    publish(
        &project,
        pack,
        bookmark,
        update("main", Some(&t1), Some(&t2)),
        &context,
        Authority::Protocol,
    )
    .await;
    let (pack, s2) = commit("source 2", Some(&s1));
    publish(
        &project,
        pack,
        bookmark,
        update("feature", Some(&s1), Some(&s2)),
        &context,
        Authority::Protocol,
    )
    .await;
    assert!(pinned().is_empty());

    // A non-fast-forward move of a source bookmark pins its old target (the push context of an
    // anonymous push has the same source bookmarks).
    let (pack, s3) = commit("rewritten source", None);
    publish(
        &project,
        pack,
        bookmark,
        update("feature", Some(&s2), Some(&s3)),
        &context,
        Authority::Protocol,
    )
    .await;
    assert_eq!(pinned(), sorted(&[&s2]));
    assert_eq!(added(), [s2.clone()]);

    // A non-fast-forward move of a target bookmark pins its old target.
    let (pack, x) = commit("rewritten trunk", None);
    publish(
        &project,
        pack,
        bookmark,
        update("main", Some(&t2), Some(&x)),
        &context,
        Authority::Protocol,
    )
    .await;
    assert_eq!(pinned(), sorted(&[&s2, &t2]));
    // Each operation stores only what it pinned, never the whole set.
    assert_eq!(added(), [t2.clone()]);

    // A non-fast-forward move of a proposal ref pins its old target.
    let (pack, p2) = commit("proposal 2", None);
    publish(
        &project,
        pack,
        proposal,
        update("pr-1", Some(&p1), Some(&p2)),
        &context,
        Authority::Protocol,
    )
    .await;
    let pins = sorted(&[&s2, &t2, &p1]);
    assert_eq!(pinned(), pins);

    // Unrelated pushes keep the pins.
    let (pack, d) = commit("dropped", None);
    publish(
        &project,
        pack,
        bookmark,
        update("scratch", None, Some(&d)),
        &none,
        Authority::Protocol,
    )
    .await;
    publish(
        &project,
        Bytes::new(),
        bookmark,
        update("scratch", Some(&d), None),
        &none,
        Authority::Protocol,
    )
    .await;
    assert_eq!(pinned(), pins);
    assert!(added().is_empty());
    // So does compaction.
    let compacted = project.maybe_compact().await.unwrap();
    assert!(compacted.is_some());
    assert_eq!(pinned(), pins);
    let ops_before_prune = project.current_op().seq;
    // Another process, loaded now, sees them too.
    let other = Registry::new(storage.clone(), Limits::default())
        .get(&key)
        .await
        .unwrap();
    assert_eq!(other.pinned_commits(), project.pinned_commits());

    // Prune keeps the refs' and the pins' history and drops the rest.
    let report = prune::prune(storage.clone(), &key, false).await.unwrap();
    assert_eq!(report.op_seq, Some(ops_before_prune + 1));
    assert_eq!(report.removed_commits, 1);
    // Every commit but `d` (t1 is t2's parent, s1 is s2's).
    assert_eq!(report.retained_commits, 8);
    let (op, stored_pins) = storage
        .latest_op_with_pins(project.id)
        .await
        .unwrap()
        .unwrap();
    assert!(op.added_pins.is_empty() && op.removed_pins.is_empty());
    assert_eq!(stored_pins.into_iter().collect::<Vec<_>>(), pins);
    let view = op.view.unwrap();
    assert_eq!(
        view.proposals[0].target,
        Some(pb::RefTarget::normal(p2.clone()))
    );
    let fresh = store.app(Limits::default()).await;
    for (id, status) in [
        (&t1, StatusCode::OK),
        (&t2, StatusCode::OK),
        (&x, StatusCode::OK),
        (&s1, StatusCode::OK),
        (&s2, StatusCode::OK),
        (&s3, StatusCode::OK),
        (&p1, StatusCode::OK),
        (&p2, StatusCode::OK),
        (&d, StatusCode::NOT_FOUND),
    ] {
        let uri = format!("{PROJECT}/objects/commit/{}", hex::encode(id));
        let (actual, _) = call(&fresh, "GET", &uri, Vec::new()).await;
        assert_eq!(actual, status, "commit {}", hex::encode(id));
    }

    // A later fast-forward of the proposal keeps them and pins nothing.
    let (pack, p3) = commit("proposal 3", Some(&p2));
    publish(
        &project,
        pack,
        proposal,
        update("pr-1", Some(&p2), Some(&p3)),
        &context,
        Authority::Protocol,
    )
    .await;
    assert_eq!(pinned(), pins);
    assert!(added().is_empty());

    // Unpinning a commit that isn't pinned fails and changes nothing.
    let seq = storage.latest_seq(project.id).await.unwrap();
    let err = prune::unpin(storage.clone(), &key, &[p1.clone(), x.clone()])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is not pinned"), "{err}");
    assert_eq!(storage.latest_seq(project.id).await.unwrap(), seq);

    // Unpin, then prune, removes the old proposal head.
    let unpinned = prune::unpin(storage.clone(), &key, &[p1.clone()])
        .await
        .unwrap();
    other.refresh().await.unwrap();
    assert_eq!(other.current_op().seq, unpinned);
    assert_eq!(other.current_op().removed_pins, [p1.clone()]);
    assert_eq!(
        other.pinned_commits().iter().cloned().collect::<Vec<_>>(),
        sorted(&[&s2, &t2])
    );
    let report = prune::prune(storage.clone(), &key, false).await.unwrap();
    assert_eq!(report.removed_commits, 1);
    let fresh = store.app(Limits::default()).await;
    for (id, status) in [(&p1, StatusCode::NOT_FOUND), (&s2, StatusCode::OK)] {
        let uri = format!("{PROJECT}/objects/commit/{}", hex::encode(id));
        let (actual, _) = call(&fresh, "GET", &uri, Vec::new()).await;
        assert_eq!(actual, status, "commit {}", hex::encode(id));
    }
}

/// While a compaction copies packs, such as from a slow S3 server, pushes go on, and it then keeps them.
#[tokio::test]
async fn pushes_go_on_while_packs_are_copied() {
    const LONG: Duration = Duration::from_secs(20);
    let store = TestStore::new().await;
    let limits = Limits {
        compact_min_packs: 2,
        ..Limits::default()
    };
    let state = store.state(limits).await;
    let app = super::router(state.clone());
    let id = create(&app).await;
    let project = state
        .registry
        .get(&ProjectPath::parse(PATH).unwrap())
        .await
        .unwrap();
    let mut head: Option<Bytes> = None;
    let mut push_next = async |name: &str| {
        let parents: Vec<&Bytes> = head.iter().collect();
        let (pack, commit) = git_commit(name, &parents, &[("f.txt", name.as_bytes(), None)]);
        let expected = head.clone();
        push(&app, pack, expected.as_ref(), &commit).await;
        head = Some(commit);
    };
    push_next("first").await;
    let first = store.asset_file(&store.pack_ids(id).await[0]);
    push_next("second").await;

    // Whoever opens the pipe waits: the compaction that the third push starts.
    let pipe = first.with_extension("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    let content = std::fs::read(&first).unwrap();
    std::fs::rename(&pipe, &first).unwrap();
    push_next("third").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let others = async {
        push_next("fourth").await;
        push_next("fifth").await;
    };
    tokio::time::timeout(LONG, others)
        .await
        .expect("a push waits");
    assert_eq!(project.current_op().packs.len(), 5);

    // That one fails, and the next has them all.
    std::fs::rename(&first, &pipe).unwrap();
    std::fs::write(&first, content).unwrap();
    drop(std::fs::OpenOptions::new().write(true).open(&pipe).unwrap());
    let compact = async {
        while project.maybe_compact().await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(LONG, compact).await.unwrap();
    assert_eq!(project.current_op().packs.len(), 1);
    for name in ["first", "second", "third", "fourth", "fifth"] {
        let file = object_id(ObjectKind::File, name.as_bytes());
        assert_eq!(get_object(&app, &file).await, StatusCode::OK, "{name}");
    }
}

/// The packs of a hidden ref can hold other commits, whose parents a prune removes. They neither keep a
/// later prune from running nor cost the hidden commit objects that it shares with them.
#[tokio::test]
async fn unrelated_commits_beside_a_hidden_one_dont_count() {
    let store = TestStore::new().await;
    let storage = store.storage.clone();
    let key = ProjectPath::parse(PATH).unwrap();
    let app = store.app(Limits::default()).await;
    let id = create(&app).await;
    let (pack, kept) = git_commit("kept", &[], &[("a.txt", b"a\n", None)]);
    push(&app, pack, None, &kept).await;
    // A bookmark that goes away, with a folder that the server therefore has.
    let mut objects = Objects::new();
    let folder = objects.tree(&[("shared.txt", b"shared\n")]);
    let tree = objects.tree_entries(&[("40000", "folder", &folder)]);
    let gone = objects.commit(1, &[], &tree, "gone");
    let bookmark = |expected, new| vec![update("topic", expected, new)];
    push_pack(&app, PATH, objects.finish(), bookmark(None, Some(&gone))).await;
    push_pack(&app, PATH, Bytes::new(), bookmark(Some(&gone), None)).await;

    let mut objects = Objects::new();
    let unrelated: Vec<Bytes> = (2..10)
        .map(|seed| objects.commit(seed, &[&gone], &tree, "on what goes away"))
        .collect();
    let hidden = objects.commit(20, &[&kept], &tree, "hidden");
    let (status, body) = call(&app, "POST", &format!("{PROJECT}/packs"), objects.finish()).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let pack = pb::PackUploadResponse::decode(body).unwrap().pack_id;
    let project = Registry::new(storage.clone(), Limits::default())
        .get(&key)
        .await
        .unwrap();
    let hidden = HiddenRef {
        name: "scratch".into(),
        commit: hidden,
        packs: vec![pack],
        expires_at: now_millis() + 3_600_000,
    };
    let seq = project.current_op().seq;
    assert!(storage.put_hidden_ref(id, seq, &hidden).await.unwrap());

    let report = prune::prune(storage.clone(), &key, false).await.unwrap();
    assert_eq!((report.removed_commits, report.removed_objects), (1, 1));
    let again = prune::prune(storage.clone(), &key, false).await.unwrap();
    assert_eq!(again.op_seq, None);
    let project = Registry::new(storage, Limits::default())
        .get(&key)
        .await
        .unwrap();
    assert!(
        project
            .hidden_commit(&hidden.commit)
            .await
            .unwrap()
            .is_some()
    );
    let shared = object_id(ObjectKind::File, b"shared\n");
    for (kind, id) in [
        (ObjectKind::Tree, &tree),
        (ObjectKind::Tree, &folder),
        (ObjectKind::File, &shared),
    ] {
        project.read_payload(None, kind, id).await.unwrap();
    }
    assert!(!project.has_object(ObjectKind::Commit, &gone));
    assert!(
        unrelated
            .iter()
            .all(|id| !project.has_object(ObjectKind::Commit, id))
    );
}
