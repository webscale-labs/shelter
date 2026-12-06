//! `prune` and the release of superseded packs against a temporary store
//! shared by two server processes.

use bytes::Bytes;
use http_body_util::BodyExt as _;
use prost::Message as _;
use sha2::Digest as _;
use shelter_proto::ObjectKind;
use shelter_proto::git::object_id;
use shelter_proto::http::CONTENT_TYPE_PACK;
use shelter_proto::http::CONTENT_TYPE_PROTOBUF;
use shelter_proto::pack::DEFAULT_COMPRESSION_LEVEL;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use tower::ServiceExt as _;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::http::Request;
use treat::axum::http::StatusCode;
use treat::axum::http::header;

use super::TestStore;
use crate::server::pack_file;
use crate::server::project::Limits;
use crate::server::project::Project;
use crate::server::project::Registry;
use crate::server::prune;
use crate::server::push;
use crate::server::push::Authority;
use crate::server::push::Publish;
use crate::server::push::PushContext;
use crate::server::storage::ProjectId;
use crate::server::storage::ProjectPath;
use crate::server::storage::Released;
use crate::server::storage::SUPERSEDED_GRACE;
use crate::server::storage::UPLOAD_GRACE;
use crate::server::storage::now_millis;

const PROJECT: &str = "/api/shelter/v1/projects/alice/demo";
const SECRET: &[u8] = b"SECRET-TOKEN hunter2\n";

/// One server process on `store`.
async fn server(store: &TestStore) -> Router {
    store.app(Limits::default()).await
}

/// Creates `alice/demo` through `app`.
pub(super) async fn create(app: &Router) -> ProjectId {
    let create = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        default_bookmark: "main".into(),
        description: String::new(),
    };
    let (status, body) = call(
        app,
        "POST",
        PROJECT,
        CONTENT_TYPE_PROTOBUF,
        create.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body:?}");
    ProjectId::from_bytes(&pb::ProjectInfo::decode(body).unwrap().project_id).unwrap()
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    content_type: &str,
    body: Vec<u8>,
) -> (StatusCode, Bytes) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body)
}

fn git_id(kind: ObjectKind, payload: &[u8]) -> Bytes {
    object_id(kind, payload, 20).unwrap().into()
}

fn git_format() -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: "git".into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: vec![0; 20].into(),
        root_change_id: vec![0; 16].into(),
        empty_tree_id: git_id(ObjectKind::Tree, b""),
    }
}

/// Raw Git objects for one commit, packed for upload.
#[derive(Default)]
pub(super) struct Commit {
    files: Vec<(&'static str, Vec<u8>, Option<Bytes>)>,
    parent: Option<Bytes>,
    message: &'static str,
}

impl Commit {
    pub(super) fn new(message: &'static str) -> Self {
        Self {
            message,
            ..Default::default()
        }
    }

    pub(super) fn file(
        mut self,
        name: &'static str,
        content: &[u8],
        delta_base: Option<&[u8]>,
    ) -> Self {
        self.files.push((
            name,
            content.to_vec(),
            delta_base.map(Bytes::copy_from_slice),
        ));
        self
    }

    /// Returns the pack and the commit ID.
    pub(super) fn pack(self) -> (Vec<u8>, Bytes) {
        let mut writer = PackWriter::new();
        let mut tree = Vec::new();
        for (name, content, base) in &self.files {
            let id = git_id(ObjectKind::File, content);
            let base = base
                .as_ref()
                .map(|base| (git_id(ObjectKind::File, base), base));
            writer
                .push_object(
                    ObjectKind::File,
                    &id,
                    content,
                    base.as_ref().map(|(id, payload)| (&id[..], &payload[..])),
                    DEFAULT_COMPRESSION_LEVEL,
                )
                .unwrap();
            tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
            tree.extend_from_slice(&id);
        }
        let tree_id = git_id(ObjectKind::Tree, &tree);
        writer
            .push_object(
                ObjectKind::Tree,
                &tree_id,
                &tree,
                None,
                DEFAULT_COMPRESSION_LEVEL,
            )
            .unwrap();
        let mut commit = format!("tree {}\n", hex::encode(&tree_id));
        if let Some(parent) = &self.parent {
            commit.push_str(&format!("parent {}\n", hex::encode(parent)));
        }
        commit.push_str(&format!(
            "author Alice <alice@example.com> 1700000000 +0000\n\
             committer Alice <alice@example.com> 1700000000 +0000\n\n{}\n",
            self.message
        ));
        let commit_id = git_id(ObjectKind::Commit, commit.as_bytes());
        writer
            .push_object(
                ObjectKind::Commit,
                &commit_id,
                commit.as_bytes(),
                None,
                DEFAULT_COMPRESSION_LEVEL,
            )
            .unwrap();
        (writer.finish_to_vec().0, commit_id)
    }
}

fn target(id: &Bytes) -> Option<pb::RefTarget> {
    Some(pb::RefTarget {
        terms: vec![id.clone()],
    })
}

/// Pushes `pack` inline and moves `main` from `expected` to `new`.
pub(super) async fn push(app: &Router, pack: Vec<u8>, expected: Option<&Bytes>, new: &Bytes) {
    let request = pb::PushRequest {
        bookmarks: vec![pb::RefUpdate {
            name: "main".into(),
            expected: expected.and_then(target),
            new_target: target(new),
            force: false,
        }],
        client: "test".into(),
        pack: pack.into(),
        ..Default::default()
    };
    let (status, body) = call(
        app,
        "POST",
        &format!("{PROJECT}/push"),
        CONTENT_TYPE_PROTOBUF,
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let response = pb::PushResponse::decode(body).unwrap();
    assert!(response.accepted, "{response:?}");
}

async fn get_object(app: &Router, id: &Bytes) -> StatusCode {
    let uri = format!("{PROJECT}/objects/file/{}", hex::encode(id));
    call(app, "GET", &uri, CONTENT_TYPE_PROTOBUF, vec![])
        .await
        .0
}

async fn view(app: &Router) -> pb::View {
    let (status, body) = call(
        app,
        "GET",
        &format!("{PROJECT}/view"),
        CONTENT_TYPE_PROTOBUF,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    pb::View::decode(body).unwrap()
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
    let a = server(&store).await;
    let b = server(&store).await;
    let project = create(&a).await;
    // Commit 1 leaks a secret; commit 2 replaces it with an unrelated
    // history (its README stored as a delta against commit 1's); commit 3
    // builds on commit 2 (README stored as a delta against commit 2's).
    let (r1, r2, r3) = (readme(1), readme(2), readme(3));
    let (pack1, c1) = Commit {
        message: "add secret",
        ..Default::default()
    }
    .file("README", &r1, None)
    .file("secret.txt", SECRET, None)
    .pack();
    push(&a, pack1, None, &c1).await;
    let secret_id = git_id(ObjectKind::File, SECRET);
    assert_eq!(get_object(&b, &secret_id).await, StatusCode::OK);

    let (pack2, c2) = Commit {
        message: "start over",
        ..Default::default()
    }
    .file("README", &r2, Some(&r1))
    .pack();
    push(&a, pack2, Some(&c1), &c2).await;
    let (pack3, c3) = Commit {
        message: "edit readme",
        parent: Some(c2.clone()),
        ..Default::default()
    }
    .file("README", &r3, Some(&r2))
    .pack();
    push(&a, pack3, Some(&c2), &c3).await;
    let (r1_id, r2_id, r3_id) = (
        git_id(ObjectKind::File, &r1),
        git_id(ObjectKind::File, &r2),
        git_id(ObjectKind::File, &r3),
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
    let (orphan, _) = Commit {
        message: "orphan",
        ..Default::default()
    }
    .file("orphan.txt", b"never published\n", None)
    .pack();
    let (status, body) = call(
        &a,
        "POST",
        &format!("{PROJECT}/packs"),
        CONTENT_TYPE_PACK,
        orphan,
    )
    .await;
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
    assert_eq!(view(&b).await.op_seq, 3);

    let report = prune::prune(storage.clone(), &key, false).await.unwrap();
    assert_eq!(
        comparable(&report),
        prune::PruneReport {
            op_seq: Some(4),
            removed_cache_entries: report.removed_cache_entries,
            ..expected
        }
    );
    assert_eq!(report.pack_id, dry.pack_id);
    assert_eq!(store.clone_count(project).await, 0);
    let new_pack = report.pack_id.clone().unwrap();
    let op = storage.latest_op(project).await.unwrap().unwrap();
    assert_eq!(op.seq, 4);
    assert_eq!(op.packs, vec![new_pack.clone()]);
    assert_eq!(op.description, "prune");
    assert_eq!(op.view.as_ref().unwrap().bookmarks[0].target, target(&c3));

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
        assert_eq!(view(app).await.op_seq, 4);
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
            CONTENT_TYPE_PROTOBUF,
            fetch.encode_to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
    }
}

#[tokio::test]
async fn release_keeps_published_packs() {
    let store = TestStore::new().await;
    let app = server(&store).await;
    let project = create(&app).await;
    let (pack, commit) = Commit {
        message: "first",
        ..Default::default()
    }
    .file("a.txt", b"a\n", None)
    .pack();
    push(&app, pack, None, &commit).await;
    let later = now_millis() + 2 * UPLOAD_GRACE.as_millis() as i64;
    assert_eq!(
        store.storage.release_expired(later).await.unwrap(),
        Released::default()
    );
    assert_eq!(pack_indexes(&store, project).await.len(), 1);
}

fn ref_update(name: &str, old: Option<&Bytes>, new: Option<&Bytes>) -> pb::RefUpdate {
    pb::RefUpdate {
        name: name.into(),
        expected: old.and_then(target),
        new_target: new.and_then(target),
        force: false,
    }
}

/// Publishes `pack` inline with one ref update; it must be accepted.
async fn publish(
    project: &Project,
    pack: Vec<u8>,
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
    let app = server(&store).await;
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
        Commit {
            message,
            parent: parent.cloned(),
            ..Default::default()
        }
        .file("f.txt", message.as_bytes(), None)
        .pack()
    };
    let none = PushContext::default();
    let context = PushContext {
        writable_proposals: ["pr-1".to_owned()].into(),
        source_bookmarks: ["feature".to_owned()].into(),
        target_bookmarks: ["main".to_owned()].into(),
        trunk: None,
    };
    let (bookmark, proposal) = (pb::RefKind::Bookmark, pb::RefKind::Proposal);
    let pinned = || -> Vec<Bytes> { project.pinned_commits().iter().cloned().collect() };
    let added = || project.current_op().added_pins.clone();

    let (pack, t1) = commit("trunk 1", None);
    publish(
        &project,
        pack,
        bookmark,
        ref_update("main", None, Some(&t1)),
        &context,
        Authority::Protocol,
    )
    .await;
    let (pack, s1) = commit("source 1", None);
    publish(
        &project,
        pack,
        bookmark,
        ref_update("feature", None, Some(&s1)),
        &context,
        Authority::Protocol,
    )
    .await;
    let (pack, p1) = commit("proposal 1", None);
    publish(
        &project,
        pack,
        proposal,
        ref_update("pr-1", None, Some(&p1)),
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
        ref_update("main", Some(&t1), Some(&t2)),
        &context,
        Authority::Protocol,
    )
    .await;
    let (pack, s2) = commit("source 2", Some(&s1));
    publish(
        &project,
        pack,
        bookmark,
        ref_update("feature", Some(&s1), Some(&s2)),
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
        ref_update("feature", Some(&s2), Some(&s3)),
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
        ref_update("main", Some(&t2), Some(&x)),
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
        ref_update("pr-1", Some(&p1), Some(&p2)),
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
        ref_update("scratch", None, Some(&d)),
        &none,
        Authority::Protocol,
    )
    .await;
    publish(
        &project,
        vec![],
        bookmark,
        ref_update("scratch", Some(&d), None),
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
    assert_eq!(view.proposals[0].target, target(&p2));
    let fresh = server(&store).await;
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
        let (actual, _) = call(&fresh, "GET", &uri, CONTENT_TYPE_PROTOBUF, vec![]).await;
        assert_eq!(actual, status, "commit {}", hex::encode(id));
    }

    // A later fast-forward of the proposal keeps them and pins nothing.
    let (pack, p3) = commit("proposal 3", Some(&p2));
    publish(
        &project,
        pack,
        proposal,
        ref_update("pr-1", Some(&p2), Some(&p3)),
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
    let fresh = server(&store).await;
    for (id, status) in [(&p1, StatusCode::NOT_FOUND), (&s2, StatusCode::OK)] {
        let uri = format!("{PROJECT}/objects/commit/{}", hex::encode(id));
        let (actual, _) = call(&fresh, "GET", &uri, CONTENT_TYPE_PROTOBUF, vec![]).await;
        assert_eq!(actual, status, "commit {}", hex::encode(id));
    }
}
