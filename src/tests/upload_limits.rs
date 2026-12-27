//! Small uploads that take much to decode, and large ones: the server refuses the first, and keeps
//! neither in memory.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use prost::Message as _;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::http::{MAX_PROJECT_REFS, MAX_PUSH_UPDATES};
use shelter_proto::pb;
use shelter_proto::pb::RefKind;
use shelter_proto::walk::MAX_PARENTS;
use tower::ServiceExt as _;
use treat::assets::sqlx;
use treat::axum::body::Body;
use treat::axum::http::{Request, StatusCode};

use super::fixture::ProjectFixture;
use super::git_http::{run_git, spawn_server};
use super::objects::{COMMIT_TIME, Objects, commit_body, git_commit, object_id};
use super::{
    TestStore, call, call_err, create_project, force, noise, project_uri, push_pack, push_request,
    send, update,
};
use crate::server::entities::project_collaborator;
use crate::server::enums::ProjectRole;
use crate::server::project::Limits;
use crate::server::proposals::service::{self, AnonymousSource, CreateProposal, ProposalSource};
use crate::server::prune;
use crate::server::push::{self, Authority, Publish, PushContext};
use crate::server::storage::{CloneKind, HiddenRef, ProjectPath};

const PATH: &str = "alice/demo";

/// A project on a server with `limits`.
async fn demo(limits: Limits) -> ProjectFixture {
    ProjectFixture::with_limits(PATH, limits).await
}

/// The status and the code of the refusal of the upload `pack`, after which nothing is stored.
async fn refused(f: &ProjectFixture, pack: Bytes) -> (StatusCode, String) {
    let project = f.project().await.id;
    let before = f.store.pack_ids(project).await;
    let uri = format!("{}/packs", project_uri(PATH));
    let (status, error) = call_err(&f.app, "POST", &uri, pack).await;
    assert_eq!(f.store.pack_ids(project).await, before);
    (status, error.code)
}

/// `count` deltas of about 100 bytes, each of a file of `size` bytes, and the file they are based
/// on.
fn deltas(count: usize, size: usize) -> Objects {
    let mut objects = Objects::new();
    let base = noise(size, 7);
    let base_id = objects.raw(ObjectKind::File, &base);
    for n in 0..count {
        let mut version = base.clone();
        version[0] ^= n as u8 + 1;
        objects.delta(ObjectKind::File, &version, (&base_id, &base));
    }
    objects
}

#[tokio::test]
async fn packs_that_decode_to_too_much_are_refused() {
    let f = demo(Limits {
        max_pack_decoded: 4 << 20,
        max_pack_objects: 20,
        max_pack_commits: 2 << 20,
        ..Limits::default()
    })
    .await;
    let too_large = (StatusCode::PAYLOAD_TOO_LARGE, "too_large".to_owned());
    let pack = deltas(10, 512 << 10).finish();
    assert!(pack.len() < 600 << 10);
    assert_eq!(refused(&f, pack).await, too_large);
    assert_eq!(refused(&f, deltas(20, 200).finish()).await, too_large);

    // Commits stay in the index, so they have a limit of their own.
    let mut commits = Objects::new();
    for n in 0..3 {
        commits.commit(
            n,
            &[],
            &object_id(ObjectKind::Tree, b""),
            &"x".repeat(1 << 20),
        );
    }
    let pack = commits.finish();
    assert!(pack.len() < 10_000);
    assert_eq!(refused(&f, pack).await, too_large);
}

/// A pack of one commit whose message has `kib` KiB, and the commit.
fn message(seed: u8, kib: usize) -> (Bytes, Bytes) {
    let mut objects = Objects::new();
    let tree = object_id(ObjectKind::Tree, b"");
    let commit = objects.commit(seed, &[], &tree, &"x".repeat(kib << 10));
    (objects.finish(), commit)
}

#[tokio::test]
async fn packs_together_and_a_project_keep_to_the_index_limit() {
    let limits = Limits {
        max_index: 2 << 20,
        ..Limits::default()
    };
    let f = demo(limits.clone()).await;
    let packs = [message(1, 600), message(2, 600)];
    let mut ids = Vec::new();
    for (pack, _) in &packs {
        let uri = format!("{}/packs", project_uri(PATH));
        let (status, body) = call(&f.app, "POST", &uri, pack.clone()).await;
        assert_eq!(status, StatusCode::OK);
        ids.push(pb::PackUploadResponse::decode(body).unwrap().pack_id);
    }
    let too_large = (StatusCode::PAYLOAD_TOO_LARGE, "too_large".to_owned());

    // Both in one request, as bases and in a push.
    let uri = format!("{}/packs?base={}", project_uri(PATH), ids.join("&base="));
    let (status, error) = call_err(&f.app, "POST", &uri, message(3, 1).0).await;
    assert_eq!((status, error.code), too_large);
    let packs_commits = packs.map(|(_, commit)| commit);
    let push = |packs: &[String], n: usize| {
        pb::PushRequest {
            packs: packs.to_vec(),
            bookmarks: vec![update(&format!("b{n}"), None, Some(&packs_commits[n]))],
            ..Default::default()
        }
        .encode_to_vec()
    };
    let uri = format!("{}/push", project_uri(PATH));
    let (status, error) = call_err(&f.app, "POST", &uri, push(&ids, 0)).await;
    assert_eq!((status, error.code), too_large);

    // One after the other, into the project.
    let (_, body) = call(&f.app, "POST", &uri, push(&ids[..1], 0)).await;
    assert!(pb::PushResponse::decode(body).unwrap().accepted);
    let (status, error) = call_err(&f.app, "POST", &uri, push(&ids[1..], 1)).await;
    assert_eq!((status, error.code), too_large);

    // Nor does an upload take more, whatever its size.
    let mut files = Objects::new();
    for n in 0..7_000 {
        files.raw(ObjectKind::File, format!("{n}").as_bytes());
    }
    let pack = files.finish();
    assert!(pack.len() < 1 << 20);
    assert_eq!(refused(&f, pack).await, too_large);

    // A server that starts with a lower limit doesn't load the project, and one with this does.
    let path = f.project().await.key.clone();
    let lower = Limits {
        max_index: 256 << 10,
        ..limits.clone()
    };
    create_project(&f.app, "alice/small").await;
    let state = f.store.state(lower).await;
    let small = ProjectPath::parse("alice/small").unwrap();
    drop(state.registry.get(&small).await.unwrap());
    let error = state.registry.get(&path).await.err().unwrap();
    assert!(error.message.contains("raise --max-index-mib"));
    // It takes no room from others in vain.
    assert_eq!(state.registry.loaded_count().await, 1);
    let state = f.store.state(limits).await;
    state.registry.get(&path).await.unwrap();
}

#[tokio::test]
async fn projects_that_nobody_uses_make_room_for_others() {
    let f = demo(Limits {
        max_index: 2 << 20,
        ..Limits::default()
    })
    .await;
    let paths = [PATH, "alice/second", "alice/third"];
    for path in paths {
        if path != PATH {
            create_project(&f.app, path).await;
        }
        let (pack, commit) = message(1, 700);
        push_pack(
            &f.app,
            path,
            pack,
            vec![update("main", None, Some(&commit))],
        )
        .await;
    }
    let state = f.store.state(f.state.registry.limits().clone()).await;
    let [first, second, third] = paths.map(|path| ProjectPath::parse(path).unwrap());
    drop(state.registry.get(&first).await.unwrap());
    tokio::time::sleep(Duration::from_millis(5)).await;
    let used = state.registry.get(&second).await.unwrap();
    let third = state.registry.get(&third).await.unwrap();
    assert_eq!(state.registry.loaded_count().await, 2);

    // Now both are in use, so the first one waits for one of them.
    let waiting = state.registry.get(&first);
    tokio::pin!(waiting);
    let short = Duration::from_millis(300);
    assert!(tokio::time::timeout(short, &mut waiting).await.is_err());
    drop(third);
    waiting.await.unwrap();
    drop(used);
}

/// The packs of hidden refs take room like projects: one that nobody reads leaves, and comes back when
/// something of it is read.
#[tokio::test]
async fn hidden_refs_share_the_room_of_projects() {
    let f = demo(Limits {
        max_index: 2 << 20,
        ..Limits::default()
    })
    .await;
    let project = f.project().await;
    let mut refs = Vec::new();
    for n in 1..4 {
        let mut objects = Objects::new();
        let content = format!("hidden {n}");
        let tree = objects.tree(&[("a", content.as_bytes())]);
        let commit = objects.commit(n, &[], &tree, &"x".repeat(700 << 10));
        let packs = vec![f.upload(objects).await];
        let hidden = HiddenRef {
            name: format!("scratch/{n}"),
            commit: commit.clone(),
            packs: packs.clone(),
            expires_at: i64::MAX,
        };
        let seq = project.current_op().seq;
        let storage = f.state.registry.storage();
        assert!(
            storage
                .put_hidden_ref(project.id, seq, &hidden)
                .await
                .unwrap()
        );
        refs.push((commit, tree, packs));
    }
    for _ in 0..2 {
        for (commit, ..) in &refs {
            assert!(project.hidden_commit(commit).await.unwrap().is_some());
        }
    }
    // The first one left: jj still knows its commit, and asks for its tree.
    let tree = &refs[0].1;
    assert!(!project.can_read(ObjectKind::Tree, tree));
    project
        .read_payload(None, ObjectKind::Tree, tree)
        .await
        .unwrap();

    // Those in use stay, so the third waits.
    let first = project.hidden_packs(&refs[0].2).await.unwrap();
    let second = project.hidden_packs(&refs[1].2).await.unwrap();
    let third = project.hidden_packs(&refs[2].2);
    tokio::pin!(third);
    let short = Duration::from_millis(300);
    assert!(tokio::time::timeout(short, &mut third).await.is_err());
    drop(first);
    third.await.unwrap();
    drop(second);
}

/// A project that has no room for its old and its new state is loaded again instead.
#[tokio::test]
async fn a_pruned_project_without_room_is_loaded_again() {
    let f = demo(Limits {
        max_index: 1600 << 10,
        ..Limits::default()
    })
    .await;
    let (pack, commit) = message(1, 700);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let (pack, gone) = message(2, 1);
    push_pack(&f.app, PATH, pack, vec![update("gone", None, Some(&gone))]).await;
    push_pack(
        &f.app,
        PATH,
        Bytes::new(),
        vec![update("gone", Some(&gone), None)],
    )
    .await;
    let project = f.project().await;
    let storage = f.store.storage.clone();
    prune::prune(storage, &project.key, false).await.unwrap();
    let error = project.refresh().await.unwrap_err();
    assert_eq!(error.code, "projects_busy");
    drop(project);
    let project = f.project().await;
    project.refresh().await.unwrap();
    assert!(project.has_object(ObjectKind::Commit, &commit));
    assert!(!project.has_object(ObjectKind::Commit, &gone));
}

/// Every request that names packs counts for the limit of its user.
#[tokio::test]
async fn requests_with_packs_share_the_limit_of_a_user() {
    let f = demo(Limits::default()).await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("b", b"b\n")]);
    let head = objects.commit(9, &[&commit], &tree, "head");
    let pack = f.upload(objects).await;
    let work = &f.state.registry.caches().work;
    let user = &f.alice.user.id;
    let first = work.admit_upload(user).await.unwrap();
    let _second = work.admit_upload(user).await.unwrap();
    let input = CreateProposal {
        title: "head".into(),
        body: String::new(),
        to_bookmark: None,
        draft: false,
        cuts: Vec::new(),
        closes: Vec::new(),
        source: ProposalSource::Anonymous(AnonymousSource {
            head_commit_id: hex::encode(&head),
            packs: vec![pack],
        }),
    };
    let path = f.project_path();
    let created = service::create(&f.state, &f.alice.user, &path, input);
    tokio::pin!(created);
    let short = Duration::from_millis(300);
    assert!(tokio::time::timeout(short, &mut created).await.is_err());
    drop(first);
    created.await.unwrap();
}

/// A response that a user doesn't read breaks off, like that of a visitor, so that it doesn't keep
/// the project in memory.
#[tokio::test]
async fn responses_that_a_user_does_not_read_end() {
    let f = demo(Limits {
        visitor_idle: Duration::from_millis(300),
        user_fetches: 1,
        ..Limits::default()
    })
    .await;
    let (pack, commit) = git_commit("first", &[], &[("a", &noise(3 << 20, 1), None)]);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let project = f.project().await;
    let held = Arc::strong_count(&project);
    let fetch = || {
        let request = pb::FetchRequest {
            wants: vec![commit.clone()],
            ..Default::default()
        };
        let request = Request::post(format!("{}/fetch", project_uri(PATH)))
            .body(Body::from(request.encode_to_vec()))
            .unwrap();
        f.app.clone().oneshot(request)
    };
    let unread = fetch().await.unwrap();
    assert_eq!(unread.status(), StatusCode::OK);
    // The next one waits for its permit.
    let next = fetch().await.unwrap();
    assert_eq!(next.status(), StatusCode::OK);
    let mut read = unread.into_body().into_data_stream();
    while let Some(Ok(_)) = read.next().await {}
    drop((next, read));
    tokio::time::timeout(Duration::from_secs(5), async {
        while Arc::strong_count(&project) > held {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

/// A check that takes long goes on when the client leaves, and the next request gets its result.
#[tokio::test]
async fn the_check_of_a_push_outlives_its_request() {
    let f = demo(Limits::default()).await;
    let project = f.project().await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    let uri = format!("{}/packs", project_uri(PATH));
    let (_, body) = call(&f.app, "POST", &uri, pack).await;
    let packs = [pb::PackUploadResponse::decode(body).unwrap().pack_id];

    let ingest = &f.state.registry.caches().work.ingest;
    let all = ingest.available_permits() as u32;
    let others = ingest.acquire_many(all).await.unwrap();
    for _ in 0..2 {
        let check = push::check(&project, &packs, &f.alice.user.id);
        let waited = tokio::time::timeout(Duration::from_millis(100), check).await;
        assert!(waited.is_err());
    }
    // One check for both, which needs no request.
    let user = &f.alice.user.id;
    let work = &f.state.registry.caches().work;
    let second = work.admit_check(user).await.unwrap();
    drop(others);
    let done = push::check(&project, &packs, user).await.unwrap().unwrap();
    drop(second);
    assert!(done.holds(&project));

    // Its outcome is still known when nothing can run, also for the project when it is loaded again.
    drop(project);
    let registry = &f.state.registry;
    while registry.loaded_count().await > 0 {
        registry.clean(Duration::ZERO).await;
        tokio::task::yield_now().await;
    }
    let _others = ingest.acquire_many(all).await.unwrap();
    let request = push_request(Bytes::new(), vec![update("main", None, Some(&commit))]);
    let request = pb::PushRequest {
        packs: packs.to_vec(),
        ..request
    };
    let uri = format!("{}/push", project_uri(PATH));
    let (_, body) = call(&f.app, "POST", &uri, request.encode_to_vec()).await;
    assert!(pb::PushResponse::decode(body).unwrap().accepted);
}

#[tokio::test]
async fn commits_and_trees_have_a_size_limit() {
    let f = demo(Limits::default()).await;
    let bad_pack = (StatusCode::BAD_REQUEST, "bad_pack".to_owned());
    let tree = object_id(ObjectKind::Tree, b"");
    let mut large = Objects::new();
    large.commit(1, &[], &tree, &"x".repeat(git::MAX_COMMIT_SIZE as usize));
    assert_eq!(refused(&f, large.finish()).await, bad_pack);
    let mut large = Objects::new();
    large.raw(ObjectKind::Tree, &vec![0; git::MAX_TREE_SIZE as usize + 1]);
    assert_eq!(refused(&f, large.finish()).await, bad_pack);

    // Two bytes for each label, which takes 24 in memory.
    for count in [3, 1_999, 1_000_001] {
        let mut labels = Objects::new();
        let headers = format!("jj:conflict-labels{}", " \n".repeat(count));
        labels.raw(
            ObjectKind::Commit,
            &commit_body(&tree, &[], COMMIT_TIME, &headers, "labels\n"),
        );
        let expected = (StatusCode::BAD_REQUEST, "too_many_sides".to_owned());
        assert_eq!(refused(&f, labels.finish()).await, expected, "{count}");
    }
}

/// Large files go through every path without ever being decoded as a whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_files_are_streamed() {
    let f = demo(Limits {
        clone_cache_max: 1 << 20,
        ..Limits::default()
    })
    .await;
    // Compressed to nearly nothing, and not at all.
    let zeros = vec![0; 17 << 20];
    let random = noise(17 << 20, 3);
    let mut objects = Objects::new();
    let tree = objects.tree(&[("random", &random), ("zeros", &zeros)]);
    let commit = objects.commit(1, &[], &tree, "large");
    let pack = f.upload(objects).await;
    let request = pb::PushRequest {
        packs: vec![pack],
        ..push_request(Bytes::new(), vec![update("main", None, Some(&commit))])
    };
    assert!(f.push_as(&f.alice, request).await.accepted);

    // As the server sends them, in small pieces.
    let project = f.project().await;
    let request = Request::post(format!("{}/fetch", project_uri(PATH)))
        .body(Body::from(pb::FetchRequest::default().encode_to_vec()))
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut chunks = response.into_body().into_data_stream();
    let mut body = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.unwrap();
        assert!(chunk.len() <= 512 << 10, "{}", chunk.len());
        body.extend_from_slice(&chunk);
    }
    let (_, sent) = super::parse_fetch(&body);
    assert_eq!(sent.len(), 4);

    for (content, encoding) in [(&zeros, "identity"), (&random, "zstd")] {
        let id = hex::encode(object_id(ObjectKind::File, content));
        let uri = format!("{}/objects/file/{id}", project_uri(PATH));
        let headers = [("accept-encoding", encoding)];
        let reply = send(&f.app, "GET", &uri, &headers, Bytes::new()).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(
            reply.headers["content-length"],
            reply.body.len().to_string()
        );
        assert!(reply.body == *content);
    }

    let (base, server) = spawn_server(f.app.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{base}/{PATH}.git");
    run_git(dir.path(), &["clone", "-q", &url, "clone"]).await;
    let clone = dir.path().join("clone");
    assert!(std::fs::read(clone.join("zeros")).unwrap() == zeros);
    assert!(std::fs::read(clone.join("random")).unwrap() == random);
    run_git(&clone, &["fsck", "--strict"]).await;
    server.abort();
    // The tree and the commit.
    assert!(project.decoded_bytes() < 1 << 20);
}

#[tokio::test]
async fn clones_that_are_too_large_to_cache_are_built_once() {
    let limits = |clone_cache_max| Limits {
        clone_cache_max,
        ..Limits::default()
    };
    let f = demo(limits(10_000)).await;
    let content = noise(20_000, 1);
    let (pack, commit) = git_commit("first", &[], &[("a.bin", &content, None)]);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let uri = format!("{}/fetch", project_uri(PATH));
    let fetch = pb::FetchRequest::default().encode_to_vec();
    for _ in 0..2 {
        let reply = send(&f.app, "POST", &uri, &[], fetch.clone()).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(super::parse_fetch(&reply.body).1.len(), 3);
    }
    let project = f.project().await.id;
    assert_eq!(f.store.clone_count(project).await, 0);
    // The next server process knows it too, and a higher limit counts.
    let storage = &f.store.storage;
    let exceeds = |most, commits| storage.clone_exceeds(project, CloneKind::Shelter, most, commits);
    assert!(exceeds(10_000, 1).await.unwrap());
    assert!(!exceeds(10_001, 1).await.unwrap());
    // So does a branch that is gone.
    assert!(!exceeds(10_000, 0).await.unwrap());

    // One that leaves at once is in nobody's way.
    let app = f.store.app(limits(1 << 20)).await;
    let request = send(&app, "POST", &uri, &[], fetch.clone());
    let _ = tokio::time::timeout(Duration::from_millis(1), request).await;
    // Fewer than one if the client left before the server saw it.
    let reply = send(&app, "POST", &uri, &[], fetch).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(f.store.clone_count(project).await, 1);
}

#[tokio::test]
async fn a_clone_does_not_wait_long_for_its_snapshot() {
    let f = demo(Limits {
        clone_wait: Duration::ZERO,
        ..Limits::default()
    })
    .await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let uri = format!("{}/fetch", project_uri(PATH));
    let reply = send(
        &f.app,
        "POST",
        &uri,
        &[],
        pb::FetchRequest::default().encode_to_vec(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
}

/// Git clients wait for one build, however long it takes, and hear from the server meanwhile.
#[tokio::test]
async fn git_clones_wait_for_the_snapshot_and_are_kept_alive() {
    let f = demo(Limits {
        clone_build_kept: Duration::from_millis(200),
        clone_wait: Duration::from_millis(50),
        ..Limits::default()
    })
    .await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let project = f.project().await;
    // Nothing can be built.
    let packs = &f.state.registry.caches().work.packs;
    let all = packs.available_permits() as u32;
    let others = packs.acquire_many(all).await.unwrap();

    let line = |text: &str| format!("{:04x}{text}", text.len() + 4);
    let want = format!("want {} side-band-64k ofs-delta\n", hex::encode(&commit));
    let body = format!("{}0000{}", line(&want), line("done\n"));
    let uri = format!("/{PATH}.git/git-upload-pack");
    let mut clones = Vec::new();
    for _ in 0..2 {
        let request = Request::post(&uri)
            .header("content-type", "application/x-git-upload-pack-request")
            .body(Body::from(body.clone()))
            .unwrap();
        let reply = f.app.clone().oneshot(request).await.unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        clones.push(reply.into_body().into_data_stream());
    }
    for clone in &mut clones {
        assert_eq!(clone.next().await.unwrap().unwrap(), "0008NAK\n");
        assert_eq!(clone.next().await.unwrap().unwrap(), "0005\x01");
    }
    let running = || project.clones.0.lock().len();
    assert_eq!(running(), 1);

    // The build goes on for a while without clients, and starts again for the next.
    clones.clear();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(running(), 1);
    let gone = async {
        while running() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), gone)
        .await
        .unwrap();
    let request = Request::post(&uri)
        .header("content-type", "application/x-git-upload-pack-request")
        .body(Body::from(body))
        .unwrap();
    clones.push(
        f.app
            .clone()
            .oneshot(request)
            .await
            .unwrap()
            .into_body()
            .into_data_stream(),
    );
    drop(others);
    for mut clone in clones {
        let mut rest = Vec::new();
        while let Some(chunk) = clone.next().await {
            rest.extend_from_slice(&chunk.unwrap());
        }
        assert!(rest.windows(4).any(|bytes| bytes == b"PACK"));
        assert!(rest.ends_with(b"0000"));
    }
    assert_eq!(f.store.clone_count(project.id).await, 1);
}

#[tokio::test]
async fn git_clients_that_leave_give_up_their_pack() {
    let f = demo(Limits::default()).await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let project = f.project().await;
    let packs = &f.state.registry.caches().work.packs;
    let all = packs.available_permits() as u32;
    let others = packs.acquire_many(all).await.unwrap();
    let held = Arc::strong_count(&project);

    let want = format!("want {}\n", hex::encode(&commit));
    let line = |text: &str| format!("{:04x}{text}", text.len() + 4);
    let body = format!(
        "{}{}0000{}",
        line(&want),
        line("deepen 1\n"),
        line("done\n")
    );
    let uri = format!("/{PATH}.git/git-upload-pack");
    for _ in 0..3 {
        let request = Request::post(&uri)
            .header("content-type", "application/x-git-upload-pack-request")
            .body(Body::from(body.clone()))
            .unwrap();
        let reply = f.app.clone().oneshot(request).await.unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        drop(reply);
    }
    let gone = async {
        while Arc::strong_count(&project) > held {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), gone)
        .await
        .unwrap();
    drop(others);
}

/// CI jobs share one account. Only what the server does for one client alone takes a place.
#[tokio::test]
async fn many_clones_of_one_user_all_succeed() {
    let f = demo(Limits {
        user_fetches: 2,
        ..Limits::default()
    })
    .await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let bearer = f.alice.bearer();
    let line = |text: &str| format!("{:04x}{text}", text.len() + 4);
    let git = |rest: &str| {
        let want = format!("want {} side-band-64k ofs-delta\n", hex::encode(&commit));
        format!("{}{rest}0000{}", line(&want), line("done\n"))
    };
    let post = async |uri: String, body: Vec<u8>| {
        let headers = [
            ("authorization", bearer.as_str()),
            ("content-type", "application/x-git-upload-pack-request"),
        ];
        send(&f.app, "POST", &uri, &headers, body).await
    };
    let upload_pack = format!("/{PATH}.git/git-upload-pack");
    let is_pack = |reply: &super::Reply| {
        assert_eq!(reply.status, StatusCode::OK);
        assert!(reply.body.windows(4).any(|bytes| bytes == b"PACK"));
        assert!(reply.body.ends_with(b"0000"));
    };

    // Right after a push, and with the snapshot, while other fetches have all places.
    let user = &f.alice.user.id;
    let work = &f.state.registry.caches().work;
    let places = [
        work.admit_fetch(user, None).await.unwrap(),
        work.admit_fetch(user, None).await.unwrap(),
    ];
    for _ in 0..2 {
        let clones = (0..100).map(|_| post(upload_pack.clone(), git("").into()));
        for reply in futures::future::join_all(clones).await {
            is_pack(&reply);
        }
        let fetch = pb::FetchRequest::default().encode_to_vec();
        let clones = (0..100).map(|_| post(format!("{}/fetch", project_uri(PATH)), fetch.clone()));
        for reply in futures::future::join_all(clones).await {
            assert_eq!(reply.status, StatusCode::SEE_OTHER);
        }
    }
    // One of each protocol.
    let project = f.project().await;
    assert_eq!(f.store.clone_count(project.id).await, 2);
    let has = pb::HasRequest {
        commit_ids: vec![commit.clone()],
    };
    let reply = post(format!("{}/has", project_uri(PATH)), has.encode_to_vec()).await;
    assert_eq!(reply.status, StatusCode::OK);

    // Shallow clones are made for each client, two at a time.
    let shallow = (0..100).map(|_| post(upload_pack.clone(), git(&line("deepen 1\n")).into()));
    let shallow = futures::future::join_all(shallow);
    tokio::pin!(shallow);
    let short = Duration::from_millis(500);
    assert!(tokio::time::timeout(short, &mut shallow).await.is_err());
    drop(places);
    for reply in shallow.await {
        is_pack(&reply);
    }
}

/// A full disk, or a store that refuses the snapshot, costs only the snapshot.
#[tokio::test]
async fn a_clone_whose_snapshot_fails_is_streamed() {
    let f = demo(Limits::default()).await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let id = f.project().await.id;
    sqlx::raw_sql(
        "CREATE TRIGGER refuse BEFORE INSERT ON shelter_clones \
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .execute(f.store.storage.pool())
    .await
    .unwrap();
    let uri = format!("{}/fetch", project_uri(PATH));
    let fetch = pb::FetchRequest::default().encode_to_vec();
    let reply = send(&f.app, "POST", &uri, &[], fetch).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(super::parse_fetch(&reply.body).1.len(), 3);
    let (url, server) = spawn_server(f.app.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    run_git(
        dir.path(),
        &["clone", "-q", &format!("{url}/{PATH}.git"), "clone"],
    )
    .await;
    assert!(dir.path().join("clone/a").exists());
    server.abort();
    assert_eq!(f.store.clone_count(id).await, 0);
}

#[tokio::test]
async fn a_late_snapshot_of_an_older_view_does_not_replace_the_newer() {
    let f = demo(Limits::default()).await;
    let id = f.project().await.id;
    let storage = &f.store.storage;
    let put = |view, body: &'static [u8]| storage.put_clone(id, CloneKind::Git, view, body);
    let new = put(Some("new"), b"new").await.unwrap();
    let old = put(None, b"old").await.unwrap();
    // The same bytes as the clone of the present view.
    assert_eq!(put(None, b"new").await.unwrap(), new);
    let found = storage
        .clone_for_view(id, CloneKind::Git, "new")
        .await
        .unwrap();
    assert_eq!(found, Some(new));
    // Those who waited for it still get it.
    assert!(storage.read_clone(id, &old).await.unwrap().is_some());
}

#[tokio::test]
async fn uploads_that_nobody_publishes_have_a_quota() {
    let f = demo(Limits {
        upload_quota: 25_000,
        ..Limits::default()
    })
    .await;
    let pack = |seed| git_commit("random", &[], &[("a", &noise(10_000, seed), None)]);
    let uri = format!("{}/packs", project_uri(PATH));
    let mut commits = Vec::new();
    for seed in [1, 2] {
        let (pack, commit) = pack(seed);
        let (status, body) = call(&f.app, "POST", &uri, pack).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let id = pb::PackUploadResponse::decode(body).unwrap().pack_id;
        commits.push((id, commit));
    }
    let full = (StatusCode::PAYLOAD_TOO_LARGE, "upload_quota".to_owned());
    assert_eq!(refused(&f, pack(3).0).await, full);
    // Another user has their own.
    let bearer = f.bob.bearer();
    let theirs = super::send_as(&f.app, "POST", &uri, Some(&bearer), pack(4).0).await;
    assert_eq!(theirs.status, StatusCode::OK);

    let (id, commit) = commits.swap_remove(0);
    let mut request = push_request(Bytes::new(), vec![update("one", None, Some(&commit))]);
    request.packs = vec![id];
    assert!(super::push(&f.app, PATH, request).await.accepted);
    let (status, _) = call(&f.app, "POST", &uri, pack(3).0).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_refused_push_drops_only_the_pack_with_the_refused_commit() {
    let f = demo(Limits::default()).await;
    let mut good = Objects::new();
    let tree = good.tree(&[("a", b"a\n")]);
    let base = good.commit(1, &[], &tree, "good");
    let good = f.upload(good).await;
    // One is refused before its trees are read, and one after.
    let mut wide = Objects::new();
    let wide_commit = wide.commit(2, &vec![&base; MAX_PARENTS + 1], &tree, "wide");
    let mut deep = Objects::new();
    let mut inner = tree;
    for _ in 0..=shelter_proto::walk::MAX_TREE_DEPTH {
        inner = deep.tree_entries(&[("40000", "d", &inner)]);
    }
    let deep_commit = deep.commit(3, &[&base], &inner, "deep");
    let uri = format!("{}/push", project_uri(PATH));
    for (bad, commit, code) in [
        (wide, wide_commit, "too_many_parents"),
        (deep, deep_commit, "tree_too_deep"),
    ] {
        let bad = f.upload(bad).await;
        let request = pb::PushRequest {
            packs: vec![good.clone(), bad.clone()],
            ..push_request(Bytes::new(), vec![update("bad", None, Some(&commit))])
        };
        let (_, error) = call_err(&f.app, "POST", &uri, request.encode_to_vec()).await;
        assert_eq!(error.code, code, "{}", error.message);
        assert_eq!(f.store.pack_ids(f.project().await.id).await, [good.clone()]);
    }
    let request = pb::PushRequest {
        packs: vec![good],
        ..push_request(Bytes::new(), vec![update("good", None, Some(&base))])
    };
    assert!(super::push(&f.app, PATH, request).await.accepted);
}

#[tokio::test]
async fn a_push_has_few_updates_and_a_project_few_refs() {
    let f = demo(Limits::default()).await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    push_pack(
        &f.app,
        PATH,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    let uri = format!("{}/push", project_uri(PATH));
    let named = |count: usize| -> Vec<_> {
        (0..count)
            .map(|n| update(&format!("b{n}"), None, Some(&commit)))
            .collect()
    };
    let terms = pb::RefUpdate {
        expected: Some(pb::RefTarget {
            terms: vec![Bytes::new(); 1_000_000],
        }),
        ..Default::default()
    };
    for updates in [
        named(MAX_PUSH_UPDATES + 1),
        vec![pb::RefUpdate::default(); 1_000_000],
        vec![terms],
    ] {
        let request = push_request(Bytes::new(), updates).encode_to_vec();
        let (status, error) = call_err(&f.app, "POST", &uri, request).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{}", error.message);
        assert_eq!(error.code, "too_large");
    }

    let project = f.project().await;
    let context = PushContext::default();
    let publish = async |updates: Vec<pb::RefUpdate>| {
        let request = Publish {
            packs: Vec::new(),
            pack: Bytes::new(),
            updates: updates
                .into_iter()
                .map(|update| (RefKind::Bookmark, update))
                .collect(),
            pins: Vec::new(),
            description: "many".into(),
            client: String::new(),
            context: &context,
            authority: Authority::Server,
        };
        push::publish(&project, request).await
    };
    // `main` is one, too.
    let err = publish(named(MAX_PROJECT_REFS)).await.unwrap_err();
    assert_eq!(err.code, "too_many_refs");
    assert!(publish(named(MAX_PROJECT_REFS - 1)).await.unwrap().accepted);
    let err = publish(vec![update("more", None, Some(&commit))]).await;
    assert_eq!(err.unwrap_err().code, "too_many_refs");
    let fewer = vec![update("b0", Some(&commit), None)];
    assert!(publish(fewer).await.unwrap().accepted);
}

/// What a push may do counts when it is written, not when it came in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_that_is_lost_during_a_push_counts() {
    let f = demo(Limits::default()).await;
    f.collaborate(&f.bob, ProjectRole::Admin, false).await;
    let project = f.project().await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    let request = push_request(pack, vec![update("main", None, Some(&commit))]);

    let writing = project.write_lock.lock().await;
    let push = {
        let (app, bearer) = (f.app.clone(), f.bob.bearer());
        let uri = format!("{}/push", project_uri(PATH));
        tokio::spawn(async move {
            let body = request.encode_to_vec();
            super::send_as(&app, "POST", &uri, Some(&bearer), body).await
        })
    };
    // Until its pack is there, and it waits.
    while f.store.pack_ids(project.id).await.is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    project_collaborator::Entity::delete_many()
        .filter(project_collaborator::Column::UserId.eq(f.bob.id.clone()))
        .exec(&f.state.db)
        .await
        .unwrap();
    drop(writing);
    let reply = push.await.unwrap();
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{:?}", reply.body);
    assert_eq!(super::error_code(&reply.headers), "trunk_push_forbidden");
    assert!(f.view().await.bookmarks.is_empty());
}

#[tokio::test]
async fn every_request_to_a_project_takes_the_guard() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    let info = create_project(&app, PATH).await;
    let (pack, commit) = git_commit("first", &[], &[("a", b"a\n", None)]);
    push_pack(&app, PATH, pack, vec![update("main", None, Some(&commit))]).await;
    let other = hex::encode([9; 16]);
    let own = hex::encode(&info.project_id);
    let object = format!("/objects/commit/{}", hex::encode(&commit));
    let (pack, _) = git_commit("second", &[&commit], &[("a", b"b\n", None)]);
    let push = push_request(Bytes::new(), vec![force("again", &commit)]).encode_to_vec();
    let requests: [(&str, &str, Vec<u8>); 8] = [
        ("GET", "", Vec::new()),
        ("GET", "/view", Vec::new()),
        ("GET", "/ops", Vec::new()),
        ("GET", &object, Vec::new()),
        ("POST", "/fetch", Vec::new()),
        ("POST", "/has", Vec::new()),
        ("POST", "/packs", pack.to_vec()),
        ("POST", "/push", push),
    ];
    for (method, endpoint, body) in requests {
        let uri = |id: &str| format!("{}{endpoint}?project_id={id}", project_uri(PATH));
        let (status, error) = call_err(&app, method, &uri(&other), body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{endpoint}");
        assert_eq!(error.code, "project_id_mismatch", "{endpoint}");
        let (_, error) = call_err(&app, method, &uri("x"), body.clone()).await;
        assert_eq!(error.code, "bad_project_id", "{endpoint}");
        let (status, body) = call(&app, method, &uri(&own), body).await;
        assert_eq!(status, StatusCode::OK, "{endpoint}: {body:?}");
    }
}

/// The server takes exactly the commits that jj reads, and reads them the same.
#[tokio::test]
async fn commits_are_read_like_jj_reads_them() {
    use gix::objs::Write as _;
    use jj_lib::backend::{Backend as _, CommitId};
    use jj_lib::object_id::ObjectId as _;

    let f = demo(Limits::default()).await;
    let tree = "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n";
    let who = "A <a@b> 1 +0000";
    let whole =
        |author: &str, rest: &str| format!("{tree}author {author}\ncommitter {who}\n{rest}");
    let mut commits = vec![
        whole(who, "\n"),
        whole(who, ""),
        whole(who, "x y\n"),
        whole(who, "x y\n z\n\nmessage"),
        whole(who, "x y\n z"),
        whole(who, "encoding latin1\n\nm"),
        whole(who, "encoding a\n b\n\nm"),
        whole(who, "gpgsig a\n b\n\nm"),
        whole(who, "jj:conflict-labels \n \n \n\nm"),
        whole(who, "x\n\nm"),
        whole(who, " x\n\nm"),
        whole(who, "change-id zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\n\nm"),
        format!("{tree}\n"),
        format!("{tree}author {who}\n\n"),
        format!(
            "{tree}parent {}\nauthor {who}\ncommitter {who}\n\n",
            "x".repeat(40)
        ),
    ];
    let authors = [
        "A <a@b> soon",
        "A <a@b> 1 +0000 soon",
        "A <a@b> 1x",
        "A <a@b> 1 +0000 ",
        "A <a@b>\t1\t-0130",
        "A <a@b>  5",
        "A <a@b> - -",
        "A <a@b> 7 +-100",
        "A <a@b> 7 8 9",
        "A <a@b>",
        "A <a@b>1",
        "  A \t <\u{a0}a@b > 1 +0000",
        "\u{2003}A  B\u{2003} <a> 1 +0000",
        "   < > 1 +0000",
        "<a@b> 1 +0000",
        "A<a@b> 1 +0000",
        "A <<a@b>> 1 +0000",
        "A <a> <b> 1 +0000",
        " JJ_EMPTY_STRING  <JJ_EMPTY_STRING > 1 +0000",
        "A <> 1 +0000",
        "A > < 1 +0000",
        "A a@b 1 +0000",
        "A <a@b> 99999999999 +9999",
    ];
    commits.extend(authors.iter().map(|author| whole(author, "\nmessage\n")));

    let dir = tempfile::tempdir().unwrap();
    let settings = crate::server::repo::jj_repo::settings().unwrap();
    let kind = gix::hash::Kind::Sha1;
    let backend =
        jj_lib::git_backend::GitBackend::init_internal(&settings, dir.path(), kind).unwrap();
    let mut read = 0;
    for body in &commits {
        let id = object_id(ObjectKind::Commit, body.as_bytes());
        backend
            .git_repo()
            .write_buf(gix::object::Kind::Commit, body.as_bytes())
            .unwrap();
        let theirs = backend.read_commit(&CommitId::new(id.to_vec())).await;
        let ours = git::decode_commit(&id, body.as_bytes(), &super::objects::git_format());
        match (ours, theirs) {
            (Ok(ours), Ok(theirs)) => {
                read += 1;
                for (ours, theirs) in [
                    (ours.author.unwrap(), theirs.author),
                    (ours.committer.unwrap(), theirs.committer),
                ] {
                    let time = theirs.timestamp;
                    assert_eq!(
                        (ours.name, ours.email),
                        (theirs.name, theirs.email),
                        "{body:?}"
                    );
                    assert_eq!(
                        (ours.timestamp_millis, ours.tz_offset_minutes),
                        (time.timestamp.0, time.tz_offset),
                        "{body:?}"
                    );
                }
                assert_eq!(ours.description, theirs.description, "{body:?}");
                assert_eq!(ours.change_id, theirs.change_id.as_bytes(), "{body:?}");
            }
            (Err(_), Err(_)) => {}
            (ours, theirs) => panic!("{body:?}: we got {ours:?}, and jj {theirs:?}"),
        }
    }
    assert!(read > 15 && read < commits.len() - 5, "{read}");

    // Git can't read a parent that is the root commit, and the others jj can't.
    let zero = format!(
        "{tree}parent {}\nauthor {who}\ncommitter {who}\n\n",
        "0".repeat(40)
    );
    for body in [zero, whole(who, ""), whole(authors[0], "\n")] {
        let mut objects = Objects::new();
        objects.raw(ObjectKind::Commit, body.as_bytes());
        let expected = (StatusCode::BAD_REQUEST, "bad_object".to_owned());
        assert_eq!(refused(&f, objects.finish()).await, expected, "{body:?}");
    }
}

/// `git fetch --unshallow` completes the history also when the commit that was cloned is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unshallow_completes_a_clone_of_a_rewritten_commit() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    create_project(&app, PATH).await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a", b"a\n")]);
    let first = objects.commit(1, &[], &tree, "first");
    let second = objects.commit(2, &[&first], &tree, "second");
    let third = objects.commit(3, &[&second], &tree, "third");
    let bookmarks = vec![update("main", None, Some(&third))];
    push_pack(&app, PATH, objects.finish(), bookmarks).await;
    let (base, server) = spawn_server(app.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{base}/{PATH}.git");
    for version in ["0", "2"] {
        let protocol = format!("protocol.version={version}");
        let args = [
            "-c", &protocol, "clone", "-q", "--depth", "1", &url, version,
        ];
        run_git(dir.path(), &args).await;
    }
    let mut objects = Objects::new();
    let amended = objects.commit(3, &[&second], &tree, "third, amended");
    push_pack(&app, PATH, objects.finish(), vec![force("main", &amended)]).await;
    for version in ["0", "2"] {
        let clone = dir.path().join(version);
        let protocol = format!("protocol.version={version}");
        run_git(&clone, &["-c", &protocol, "fetch", "-q", "--unshallow"]).await;
        let shallow = run_git(&clone, &["rev-parse", "--is-shallow-repository"]).await;
        assert_eq!(shallow.trim(), "false", "version {version}");
        run_git(&clone, &["fsck", "--strict"]).await;
        let count = run_git(&clone, &["rev-list", "--count", "HEAD"]).await;
        assert_eq!(count.trim(), "3");
    }
    server.abort();

    // A depth that isn't one is refused, however long it is.
    let depth = format!("deepen {}\n", "\u{1}".repeat(14_000));
    let want = format!("want {}\n", hex::encode(&amended));
    let mut body = b"0011command=fetch0001".to_vec();
    for line in [want, depth] {
        body.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
    }
    body.extend_from_slice(b"0000");
    let headers = [("git-protocol", "version=2")];
    let uri = format!("/{PATH}.git/git-upload-pack");
    let reply = send(&app, "POST", &uri, &headers, body).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.ends_with(b"ERR invalid depth\n"));
}
