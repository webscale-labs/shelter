//! What visitors without an account can read of a public project, and what they can take of the
//! server.

use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use http_body_util::BodyExt as _;
use prost::Message as _;
use serde_json::{Value, json};
use shelter_proto::pb;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::Semaphore;
use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::http::{HeaderMap, Request, StatusCode, header};
use treat::axum::response::Response;
use treat::extract::{Context, Extract};

use super::fixture::ProjectFixture;
use super::objects::{Objects, change};
use super::subprojects::create_wiki;
use super::visibility::set_visibility;
use super::{ANONYMOUS, Reply, TestUser, force, hurried, noise, pass, rest, send, send_as, update};
use crate::AppState;
use crate::routes::route_94b5b28cffe547bb as device_token;
use crate::routes::route_cd715d2d468cf4f3 as device_code;
use crate::server::api::{MAX_QUERY_BODY, MAX_QUERY_ITEMS};
use crate::server::auth::Visitor;
use crate::server::enums::ProjectVisibility;
use crate::server::project::Limits;
use crate::server::{reads, visitors, wiki};

const PATH: &str = "alice/open";
const PROTOCOL: &str = "/api/shelter/v1/projects/alice/open";
const REST: &str = "/api/v1/projects/alice/open";
const UPLOAD_PACK: &str = "/alice/open.git/git-upload-pack";
const INFO_REFS: &str = "/alice/open.git/info/refs?service=git-upload-pack";

async fn public_project(limits: Limits) -> ProjectFixture {
    let f = ProjectFixture::with_limits(PATH, limits).await;
    set_visibility(&f.state, PATH, ProjectVisibility::Public).await;
    f
}

/// A `GET` of a visitor.
async fn visit(f: &ProjectFixture, uri: &str) -> Reply {
    send_as(&f.app, "GET", uri, None, Vec::new()).await
}

/// The response to a visitor, whose body nobody has read yet.
async fn open(f: &ProjectFixture, uri: &str) -> Response {
    let request = Request::get(uri)
        .header(ANONYMOUS, "1")
        .body(Body::empty())
        .unwrap();
    tower::ServiceExt::oneshot(f.app.clone(), request)
        .await
        .unwrap()
}

/// The request of protocol v2 for the commit `id`.
fn want(id: &str) -> Vec<u8> {
    let mut body = b"0012command=fetch\n0001".to_vec();
    body.extend(format!("0032want {id}\n0009done\n0000").into_bytes());
    body
}

async fn git_fetch(f: &ProjectFixture, reader: Option<&TestUser>, body: Vec<u8>) -> Reply {
    let caller = reader.map(TestUser::bearer);
    let caller = match &caller {
        Some(bearer) => (header::AUTHORIZATION.as_str(), &**bearer),
        None => (ANONYMOUS, "1"),
    };
    send(
        &f.app,
        "POST",
        UPLOAD_PACK,
        &[caller, ("git-protocol", "version=2")],
        body,
    )
    .await
}

async fn visitor(f: &ProjectFixture) -> Extract<Visitor> {
    let (parts, ()) = Request::builder().uri("/").body(()).unwrap().into_parts();
    Extract::for_test(super::extract::<Visitor>(&f.state, &parts).await.unwrap())
}

/// A commit that was pushed by mistake and replaced is gone for visitors, however they name it:
/// each answer is that for a commit that never existed. Users still find it.
#[tokio::test]
async fn visitors_read_only_what_is_public_now() {
    let f = public_project(Limits::default()).await;
    let secret = [("a.txt", "the password\n"), ("flake.nix", "{ }\n")];
    let clean = [("a.txt", "clean\n"), ("flake.nix", "{ }\n")];
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &clean);
    let removed = objects.commit_files(2, &[&trunk], "oops", &secret);
    let removed_tree = objects.tree(&secret.map(|(name, text)| (name, text.as_bytes())));
    f.push(objects, vec![update("main", None, Some(&removed))])
        .await;
    let mut objects = Objects::new();
    let fixed = objects.commit_files(2, &[&trunk], "fixed", &clean);
    f.push(objects, vec![force("main", &fixed)]).await;

    let hidden = hex::encode(&removed);
    let absent = "0123456789abcdef0123456789abcdef01234567";
    let old_version = format!("{}/1", change(2));
    let no_version = format!("{}/9", change(2));
    let mut names = vec![
        (hidden.clone(), absent.to_owned()),
        (
            format!("commit_id({hidden})"),
            format!("commit_id({absent})"),
        ),
        (old_version, no_version),
    ];
    // Shorter and shorter prefixes would list every commit.
    names.extend([39, 20, 8, 4].map(|len| (hidden[..len].to_owned(), absent[..len].to_owned())));
    for (name, unknown) in &names {
        let (uri, bob) = (format!("{REST}/revisions/{name}"), f.bob.bearer());
        let of_user = send_as(&f.app, "GET", &uri, Some(&bob), Vec::new()).await;
        assert_eq!(of_user.json()["commit"]["commitId"], hidden, "{name}");
        for resource in [
            "revisions/{}",
            "diff/{}",
            "files/{}",
            "files/{}/a.txt",
            "raw/{}/a.txt",
            "flake/{}",
        ] {
            // A revision with a slash is one segment, except where it is all of the rest.
            let uri = |name: &str| {
                let name = match resource {
                    "revisions/{}" | "diff/{}" => name.to_owned(),
                    _ => name.replace('/', "%2F"),
                };
                format!("{REST}/{}", resource.replace("{}", &name))
            };
            let reply = visit(&f, &uri(name)).await;
            let missing = visit(&f, &uri(unknown)).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{name} {resource}");
            assert_eq!(
                reply.json()["code"],
                "revision_not_found",
                "{name} {resource}"
            );
            let text = |reply: &Reply| String::from_utf8(reply.body.to_vec()).unwrap();
            assert_eq!(
                text(&reply).replace(name, unknown),
                text(&missing),
                "{name} {resource}"
            );
            assert_eq!(missing.status, reply.status);
        }
        let page = reads::revision_diff(&f.state, visitor(&f).await, PATH.into(), name.clone());
        assert_eq!(
            page.await.err().unwrap().code,
            "revision_not_found",
            "{name}"
        );
        let page = reads::browse_files(
            &f.state,
            visitor(&f).await,
            PATH.into(),
            Some(name.clone()),
            "a.txt".into(),
        );
        assert_eq!(
            page.await.err().unwrap().code,
            "revision_not_found",
            "{name}"
        );
    }

    let same = |a: &Reply, b: &Reply| {
        let text = |reply: &Reply| String::from_utf8_lossy(&reply.body).replace(&hidden, absent);
        assert_eq!(a.status, b.status);
        assert_eq!(text(a), text(b));
    };
    let of_commit = async |id: &str| visit(&f, &format!("{REST}/commits/{id}")).await;
    assert_eq!(of_commit(&hidden).await.status, StatusCode::NOT_FOUND);
    same(&of_commit(&hidden).await, &of_commit(absent).await);
    let page = reads::commit_detail(&f.state, visitor(&f).await, PATH.into(), hidden.clone());
    assert_eq!(page.await.err().unwrap().code, "object_not_found");

    // The protocol, by ID.
    let object =
        async |kind: &str, id: &str| visit(&f, &format!("{PROTOCOL}/objects/{kind}/{id}")).await;
    assert_eq!(
        object("commit", &hidden).await.status,
        StatusCode::NOT_FOUND
    );
    same(
        &object("commit", &hidden).await,
        &object("commit", absent).await,
    );
    assert_eq!(
        object("commit", &hex::encode(&fixed)).await.status,
        StatusCode::OK
    );
    let tree = object("tree", &hex::encode(&removed_tree)).await;
    assert_eq!(tree.status, StatusCode::UNAUTHORIZED);
    let fetch = async |id: &[u8], reader: Option<&TestUser>| {
        let request = pb::FetchRequest {
            wants: vec![Bytes::copy_from_slice(id)],
            ..Default::default()
        };
        let bearer = reader.map(TestUser::bearer);
        let uri = format!("{PROTOCOL}/fetch");
        send_as(
            &f.app,
            "POST",
            &uri,
            bearer.as_deref(),
            request.encode_to_vec(),
        )
        .await
    };
    same(
        &fetch(&removed, None).await,
        &fetch(&hex::decode(absent).unwrap(), None).await,
    );
    assert_eq!(fetch(&removed, None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(fetch(&fixed, None).await.status, StatusCode::OK);
    assert_eq!(fetch(&removed, Some(&f.bob)).await.status, StatusCode::OK);
    let request = pb::HasRequest {
        commit_ids: vec![removed.clone(), fixed.clone()],
    };
    let uri = format!("{PROTOCOL}/has");
    let has = send_as(&f.app, "POST", &uri, None, request.encode_to_vec()).await;
    assert_eq!(
        pb::HasResponse::decode(has.body).unwrap().bitmap[..],
        [0b10]
    );

    // Git, which has no revisions, but wants by ID in both versions.
    let refused = |reply: &Reply| String::from_utf8_lossy(&reply.body).contains("not our ref");
    assert!(refused(&git_fetch(&f, None, want(&hidden)).await));
    assert!(!refused(&git_fetch(&f, Some(&f.bob), want(&hidden)).await));
    assert!(!refused(
        &git_fetch(&f, None, want(&hex::encode(&fixed))).await
    ));
    for id in [&hidden, &hex::encode(&fixed)] {
        let body = format!("0032want {id}\n00000009done\n");
        let reply = send_as(&f.app, "POST", UPLOAD_PACK, None, body.into_bytes()).await;
        assert_eq!(refused(&reply), *id == hidden);
    }

    // What is public has many names too.
    for name in [
        "main",
        &change(2),
        &format!("{}/0", change(2)),
        &hex::encode(&fixed)[..12],
        &hex::encode(&trunk),
    ] {
        let reply = visit(&f, &format!("{REST}/diff/{name}")).await;
        assert_eq!(reply.status, StatusCode::OK, "{name}: {:?}", reply.body);
    }
}

/// Releases and proposals show commits that no ref has any more.
#[tokio::test]
async fn visitors_read_the_commits_of_releases_and_proposals() {
    let f = public_project(Limits::default()).await;
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let released = objects.commit_files(2, &[&trunk], "one", &[("a.txt", "one\n")]);
    let first = objects.commit_files(3, &[&trunk], "first try", &[("a.txt", "try\n")]);
    let drafted = objects.commit_files(4, &[&trunk], "draft", &[("a.txt", "draft\n")]);
    let refs = [
        ("main", &trunk),
        ("next", &released),
        ("p", &first),
        ("d", &drafted),
    ];
    let refs = refs.map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, refs.to_vec()).await;
    let post = async |resource: &str, body: Value| {
        let reply = rest(&f.app, &f.alice, "POST", PATH, resource, &[], Some(body)).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{:?}", reply.body);
    };
    for (tag, revision, publish) in [("v1", "next", true), ("v2", "d", false)] {
        let body = json!({ "tag": tag, "revision": revision, "title": tag, "publish": publish });
        post("releases", body).await;
    }
    // A search reads the notes of every release.
    for (query, status) in [
        ("", StatusCode::OK),
        ("?q=", StatusCode::OK),
        ("?q=v1", StatusCode::UNAUTHORIZED),
    ] {
        let reply = visit(&f, &format!("{REST}/releases{query}")).await;
        assert_eq!(reply.status, status, "{query}");
    }
    post(
        "proposals",
        json!({ "title": "P", "source": { "bookmark": "p" } }),
    )
    .await;
    let mut objects = Objects::new();
    let second = objects.commit_files(3, &[&trunk], "second try", &[("a.txt", "done\n")]);
    f.push(objects, vec![force("p", &second)]).await;
    let close = json!({ "state": "closed" });
    let closed = rest(
        &f.app,
        &f.alice,
        "PATCH",
        PATH,
        "proposals/1",
        &[],
        Some(close),
    )
    .await;
    assert_eq!(closed.status, StatusCode::OK, "{:?}", closed.body);
    let gone = [("next", &released), ("p", &second), ("d", &drafted)];
    let request = pb::PushRequest {
        bookmarks: gone.map(|(name, id)| update(name, Some(id), None)).to_vec(),
        tags: vec![update("v1", Some(&released), None)],
        ..Default::default()
    };
    let pushed = f.push_as(&f.alice, request).await;
    assert!(pushed.accepted, "{pushed:?}");

    for (commit, public) in [
        (&released, true),
        (&second, true),
        (&first, false),
        (&drafted, false),
    ] {
        let uri = format!("{REST}/raw/{}/a.txt", hex::encode(commit));
        let expected = if public {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(visit(&f, &uri).await.status, expected, "{commit:?}");
    }
}

#[tokio::test]
async fn visitors_check_no_links_in_removed_wiki_versions() {
    let f = public_project(Limits::default()).await;
    create_wiki(&f.state, PATH).await;
    let wiki_path = format!("{PATH}+wiki");
    let mut pages = Objects::new();
    let old = pages.commit_files(
        1,
        &[],
        "old",
        &[("README.md", "# Home\n"), ("plan.md", "no\n")],
    );
    super::push_pack(
        &f.app,
        &wiki_path,
        pages.finish(),
        vec![update("main", None, Some(&old))],
    )
    .await;
    let mut pages = Objects::new();
    let new = pages.commit_files(1, &[], "new", &[("README.md", "# Home\n")]);
    super::push_pack(
        &f.app,
        &wiki_path,
        pages.finish(),
        vec![force("main", &new)],
    )
    .await;
    let links = async |commit: &Bytes| {
        let targets = vec!["plan.md".to_owned()];
        let commit = hex::encode(commit);
        wiki::wiki_links(
            &f.state,
            visitor(&f).await,
            PATH.into(),
            commit,
            "README.md".into(),
            targets,
        )
        .await
    };
    assert!(links(&new).await.is_ok());
    assert_eq!(links(&old).await.err().unwrap().code, "object_not_found");
}

/// What visitors hold now of each of their limits.
fn held(state: &AppState, path: &str) -> Vec<(&'static str, usize)> {
    let caches = state.registry.caches();
    let limits = state.registry.limits();
    let project = reads::project_path(path).unwrap();
    let used = |all: usize, free: &Semaphore| all - free.available_permits();
    let held = [
        (
            "renders",
            used(limits.visitor_renders, &caches.visitor_renders),
        ),
        (
            "sign-ins",
            used(limits.visitor_sign_ins, &caches.visitor_sign_ins),
        ),
        ("reads", used(limits.visitor_reads, &caches.visitor_reads)),
        (
            "project reads",
            limits.visitor_project_reads
                - caches
                    .visitor_projects
                    .of(project.root())
                    .available_permits(),
        ),
        (
            "transfers",
            used(limits.visitor_transfers, &caches.visitor_transfers),
        ),
        (
            "page bytes",
            used(limits.visitor_page_bytes, &caches.visitor_page_bytes),
        ),
        (
            "body bytes",
            used(limits.visitor_body_bytes, &caches.visitor_body_bytes),
        ),
        ("scratch", caches.scratch.used() as usize),
        ("visitor scratch", caches.visitor_scratch.used() as usize),
    ];
    held.into_iter().filter(|(_, used)| *used > 0).collect()
}

/// Waits until visitors hold nothing any more.
pub(super) async fn all_given_back(state: &AppState, path: &str, after: &str) {
    for round in 0..1000 {
        if held(state, path).is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        // The limits of the tests pass at once, but not the larger ones of the server.
        if round < 10 {
            pass(Duration::from_secs(1)).await;
        }
    }
    panic!("after {after}: {:?}", held(state, path));
}

/// Bodies that arrive, that break off, and that stop after more than a small form.
pub(super) fn bodies() -> [(&'static str, Body); 3] {
    let part = || Ok(Bytes::from(vec![b'x'; 100 << 10]));
    let broken = [part(), Err(std::io::Error::other("broken"))];
    let start = futures::stream::iter([part()]);
    [
        ("a body", Body::from(vec![b'x'; 100 << 10])),
        (
            "a broken body",
            Body::from_stream(futures::stream::iter(broken)),
        ),
        (
            "a stalled body",
            Body::from_stream(start.chain(futures::stream::pending())),
        ),
    ]
}

/// Every permit and byte that a visitor takes comes back, however the request ends.
#[tokio::test]
async fn visitors_give_everything_back() {
    let f = public_project(Limits {
        visitor_idle: Duration::from_secs(2),
        visitor_body_time: Duration::from_secs(2),
        ..Limits::default()
    })
    .await;
    let state = &f.state;
    let large = noise(3 << 20, 7);
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n"), ("large.bin", &large[..])]);
    let trunk = objects.commit(1, &[], &tree, "trunk");
    f.push(objects, vec![update("main", None, Some(&trunk))])
        .await;
    let id = hex::encode(&trunk);
    let resources = [
        format!("{REST}/raw/main/a.txt"),
        format!("{REST}/raw/main/large.bin"),
        format!("{REST}/diff/main"),
        format!("{REST}/files/main/none"),
        format!("{REST}/diff/none"),
        format!("{REST}/releases/v1/none"),
        format!("{PROTOCOL}/view"),
        format!("{PROTOCOL}/objects/commit/{id}"),
        format!("{PROTOCOL}/objects/commit/none"),
        INFO_REFS.to_owned(),
    ];
    for uri in &resources {
        visit(&f, uri).await;
        all_given_back(state, PATH, uri).await;
        // Left at any time before the answer.
        for millis in [0, 1, 3, 10] {
            let left = tokio::time::timeout(Duration::from_millis(millis), open(&f, uri)).await;
            drop(left);
        }
        all_given_back(state, PATH, &format!("a client left {uri}")).await;
        let unread = open(&f, uri).await;
        all_given_back(state, PATH, &format!("nobody read {uri}")).await;
        drop(unread);
    }
    let unread = git_fetch(&f, None, want(&id));
    tokio::time::timeout(Duration::from_millis(5), unread)
        .await
        .ok();
    assert_eq!(git_fetch(&f, None, want(&id)).await.status, StatusCode::OK);
    all_given_back(state, PATH, "a clone").await;

    let uris = [format!("{PROTOCOL}/fetch"), UPLOAD_PACK.to_owned()];
    for uri in &uris {
        for (how, body) in bodies() {
            hurried(send_as(&f.app, "POST", uri, None, body)).await;
            all_given_back(state, PATH, &format!("{how} to {uri}")).await;
        }
        let [.., (_, stalled)] = bodies();
        let left = send_as(&f.app, "POST", uri, None, stalled);
        let left = tokio::time::timeout(Duration::from_millis(100), left).await;
        assert!(left.is_err());
        all_given_back(state, PATH, &format!("a client left {uri}")).await;
    }

    // The CLI of someone who has no token yet.
    let context = || {
        let request = Request::post("/api/device/code").body(()).unwrap();
        let (parts, ()) = request.into_parts();
        Context::for_test(super::request_head(state, &parts))
    };
    let shared = || State(std::sync::Arc::new(state.clone()));
    for (how, body) in bodies() {
        let answer = hurried(device_code::post::handler(shared(), context(), body)).await;
        let status = match how {
            "a stalled body" => StatusCode::REQUEST_TIMEOUT,
            _ => StatusCode::BAD_REQUEST,
        };
        assert_eq!(answer.status(), status, "{how}");
        all_given_back(state, PATH, how).await;
    }
    let taken = state.registry.caches().visitor_body_bytes.clone();
    let taken = taken.try_acquire_many_owned(64 << 20).unwrap();
    let [(_, body), ..] = bodies();
    let refused = device_token::post::handler(shared(), context(), body).await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(taken);
}

/// With every limit of visitors used up, a user gets each answer at once.
#[tokio::test]
async fn users_are_apart_from_the_limits_of_visitors() {
    let f = public_project(Limits::default()).await;
    let trunk = f.push_files(&[("a.txt", "a\n")]).await;
    let (caches, limits) = (f.state.registry.caches(), f.state.registry.limits());
    let project = f.project_path();
    let mut reads = Vec::new();
    for _ in 0..limits.visitor_project_reads {
        let read = visitors::admit_read(&f.state, None, &project).await;
        reads.push(read.unwrap());
    }
    let taken = [
        &caches.visitor_renders,
        &caches.visitor_reads,
        &caches.visitor_transfers,
        &caches.visitor_page_bytes,
        &caches.visitor_body_bytes,
    ]
    .map(|limit| {
        let all = limit.available_permits() as u32;
        limit.clone().try_acquire_many_owned(all).unwrap()
    });
    assert_eq!(held(&f.state, PATH).len(), 6);
    let (bearer, basic) = (f.bob.bearer(), f.bob.basic());
    // One that waited for a place would get none.
    {
        for (uri, caller) in [
            (format!("{REST}/refs"), &bearer),
            (format!("{REST}/files/main"), &bearer),
            (format!("{REST}/diff/main"), &bearer),
            (format!("{REST}/raw/main/a.txt"), &bearer),
            (format!("{PROTOCOL}/view"), &bearer),
            (INFO_REFS.to_owned(), &basic),
        ] {
            let reply = send_as(&f.app, "GET", &uri, Some(caller), Vec::new()).await;
            assert_eq!(reply.status, StatusCode::OK, "{uri}");
        }
        let clone = git_fetch(&f, Some(&f.bob), want(&hex::encode(&trunk))).await;
        assert_eq!(clone.status, StatusCode::OK);
    }

    // A visitor's read that finds no place to send its answer doesn't keep the others waiting.
    drop((reads, taken));
    let all = caches.visitor_transfers.clone();
    let all = all
        .acquire_many_owned(limits.visitor_transfers as u32)
        .await;
    let refs = format!("{REST}/refs");
    let refused = tokio::time::timeout(Duration::from_millis(1900), visit(&f, &refs)).await;
    let refused = refused.expect("it holds its read while it waits");
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    drop(all);
}

/// Visitors who read slowly, or not at all, use up only what is theirs, and not for long.
#[tokio::test]
async fn stalled_visitors_hold_up_no_user() {
    const IDLE: Duration = Duration::from_secs(60);
    let f = public_project(Limits {
        visitor_transfers: 2,
        // Longer than a visitor waits for the others.
        visitor_idle: IDLE,
        ..Limits::default()
    })
    .await;
    let large = noise(3 << 20, 7);
    let mut objects = Objects::new();
    let tree = objects.tree(&[("large.bin", &large[..])]);
    let trunk = objects.commit(1, &[], &tree, "trunk");
    f.push(objects, vec![update("main", None, Some(&trunk))])
        .await;
    let raw = format!("{REST}/raw/main/large.bin");
    let limit = f.state.registry.caches().visitor_transfers.clone();

    let stalled = [open(&f, &raw).await, open(&f, &raw).await];
    assert_eq!(limit.available_permits(), 0);
    // `git` keeps its credentials back until it gets a `401`.
    let want = want(&hex::encode(&trunk));
    let refused = async { tokio::join!(visit(&f, INFO_REFS), git_fetch(&f, None, want.clone())) };
    let (refs, pack) = hurried(refused).await;
    for reply in [refs, pack] {
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            reply.headers[header::WWW_AUTHENTICATE],
            "Basic realm=\"Shelter\""
        );
        assert!(reply.headers.contains_key(header::RETRY_AFTER));
    }
    let bob = Some(f.bob.basic());
    let refs = send_as(&f.app, "GET", INFO_REFS, bob.as_deref(), Vec::new()).await;
    assert_eq!(refs.status, StatusCode::OK);
    let pack = git_fetch(&f, Some(&f.bob), want).await;
    assert_eq!(pack.status, StatusCode::OK);
    assert!(pack.body.len() > large.len());
    // What isn't public says so whatever the others do.
    let hidden = visit(&f, "/alice/none.git/info/refs?service=git-upload-pack").await;
    assert_eq!(hidden.status, StatusCode::UNAUTHORIZED);
    assert!(!hidden.headers.contains_key(header::RETRY_AFTER));

    // They lose their place, and see that the file isn't complete.
    pass(IDLE).await;
    let free = tokio::time::timeout(Duration::from_secs(5), limit.clone().acquire_many_owned(2));
    drop(free.await.expect("a stalled response ends").unwrap());
    for response in stalled {
        assert!(response.into_body().collect().await.is_err());
    }
}

/// A slow visitor who goes on reading gets everything, however long that takes.
#[tokio::test]
async fn slow_visitors_get_all_of_a_file() {
    const IDLE: Duration = Duration::from_secs(60);
    let f = public_project(Limits {
        visitor_idle: IDLE,
        ..Limits::default()
    })
    .await;
    let large = noise(3 << 20, 7);
    let mut objects = Objects::new();
    let tree = objects.tree(&[("large.bin", &large[..])]);
    let trunk = objects.commit(1, &[], &tree, "trunk");
    f.push(objects, vec![update("main", None, Some(&trunk))])
        .await;
    let raw = format!("{REST}/raw/main/large.bin");
    let limit = f.state.registry.caches().visitor_transfers.clone();
    let all = limit.available_permits();
    let mut slow = open(&f, &raw).await.into_body().into_data_stream();
    let started = tokio::time::Instant::now();
    let mut read = Vec::new();
    while let Some(chunk) = slow.next().await {
        read.extend_from_slice(&chunk.unwrap());
        // A little faster than the server asks for.
        pass(IDLE / 10).await;
    }
    assert!(started.elapsed() > IDLE);
    assert_eq!(read, large);
    assert_eq!(limit.available_permits(), all);
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let config = zlib_rs::DeflateConfig {
        window_bits: 16 + 15,
        ..Default::default()
    };
    let mut out = vec![0; zlib_rs::compress_bound(bytes.len()) + 64];
    let (packed, code) = zlib_rs::compress_slice(&mut out, bytes, config);
    assert_eq!(code, zlib_rs::ReturnCode::Ok);
    packed.to_vec()
}

/// A request for objects is small, also in memory, whoever sends it.
#[tokio::test]
async fn oversized_requests_are_refused_early() {
    let f = public_project(Limits::default()).await;
    let (server, running) = super::git_http::spawn_server(f.app.clone()).await;
    let address = server.strip_prefix("http://").unwrap();
    let bearer = f.bob.bearer();
    let fetch = format!("{PROTOCOL}/fetch");
    let has = format!("{PROTOCOL}/has");
    for (name, value) in [(ANONYMOUS, "1"), ("authorization", &*bearer)] {
        for uri in [&*fetch, &has, UPLOAD_PACK] {
            // The refusal doesn't wait for a body that says its length.
            let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
            let head = format!(
                "POST {uri} HTTP/1.1\r\nhost: shelter\r\n{name}: {value}\r\ncontent-length: {}\r\n\r\n",
                MAX_QUERY_BODY + 1
            );
            connection.write_all(head.as_bytes()).await.unwrap();
            let mut status = [0; 12];
            let answer = connection.read_exact(&mut status);
            tokio::time::timeout(Duration::from_secs(5), answer)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&status, b"HTTP/1.1 413", "{name} {uri}");
            // One that doesn't say it.
            let chunks =
                (0..=MAX_QUERY_BODY >> 20).map(|_| Ok::<_, std::io::Error>(vec![0; 1 << 20]));
            let body = Body::from_stream(futures::stream::iter(chunks));
            let reply = send(&f.app, "POST", uri, &[(name, value)], body).await;
            assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE, "{name} {uri}");
        }
        // Empty entries: 2 bytes here, and 32 as a list.
        for uri in [&*fetch, &has] {
            let body = b"\x0a\x00".repeat(MAX_QUERY_ITEMS + 1);
            let reply = send(&f.app, "POST", uri, &[(name, value)], body).await;
            assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE, "{name} {uri}");
        }
        let packets = b"0000".repeat(MAX_QUERY_ITEMS + 1);
        let bomb = gzip(&vec![b'0'; 64 << 20]);
        assert!(bomb.len() < 100_000);
        for body in [gzip(&packets), bomb] {
            let headers = [(name, value), ("content-encoding", "gzip")];
            let reply = send(&f.app, "POST", UPLOAD_PACK, &headers, body).await;
            assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE, "{name}");
        }
    }
    running.abort();
}

/// Bodies of visitors that don't arrive hold no place, and those that do share one room.
#[tokio::test]
async fn unsent_bodies_hold_up_nobody() {
    let f = public_project(Limits {
        visitor_transfers: 1,
        visitor_body_bytes: 1000,
        visitor_body_time: Duration::from_secs(60),
        ..Limits::default()
    })
    .await;
    let fetch = format!("{PROTOCOL}/fetch");
    let unsent = || Body::from_stream(futures::stream::pending::<Result<Bytes, std::io::Error>>());
    let waiting = async {
        let (a, b) = tokio::join!(
            send_as(&f.app, "POST", &fetch, None, unsent()),
            send_as(&f.app, "POST", UPLOAD_PACK, None, unsent()),
        );
        assert_eq!([a.status, b.status], [StatusCode::REQUEST_TIMEOUT; 2]);
    };
    let others = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(visit(&f, INFO_REFS).await.status, StatusCode::OK);
        assert_eq!(
            visit(&f, &format!("{PROTOCOL}/view")).await.status,
            StatusCode::OK
        );
        pass(Duration::from_secs(60)).await;
    };
    tokio::join!(waiting, others);

    let haves = |count| pb::FetchRequest {
        haves: vec![Bytes::from(vec![1; 20]); count],
        ..Default::default()
    };
    for (count, expected) in [(100, StatusCode::SERVICE_UNAVAILABLE), (10, StatusCode::OK)] {
        let body = haves(count).encode_to_vec();
        let reply = send_as(&f.app, "POST", &fetch, None, body).await;
        assert_eq!(reply.status, expected, "{count}");
    }
    let (bob, body) = (f.bob.bearer(), haves(100).encode_to_vec());
    let reply = send_as(&f.app, "POST", &fetch, Some(&bob), body);
    assert_eq!(reply.await.status, StatusCode::OK);
}

/// Visitors take at most a part of the jobs of a project, and of all projects.
#[tokio::test]
async fn visitors_leave_jobs_of_each_project_to_users() {
    let limits = Limits::default();
    assert!(limits.visitor_project_reads < limits.jj_project_jobs);
    assert!(limits.visitor_reads < limits.jj_jobs);
    let f = public_project(limits.clone()).await;
    f.push_files(&[("a.txt", "a\n")]).await;
    let path = f.project_path();
    let mut taken = Vec::new();
    for _ in 0..limits.visitor_project_reads {
        taken.push(
            crate::server::visitors::admit_read(&f.state, None, &path)
                .await
                .unwrap(),
        );
    }
    let read = format!("{REST}/files/main");
    let waits = tokio::time::timeout(Duration::from_millis(200), visit(&f, &read)).await;
    assert!(waits.is_err());
    let user = send_as(&f.app, "GET", &read, Some(&f.bob.bearer()), Vec::new()).await;
    assert_eq!(user.status, StatusCode::OK);
    // A wiki shares the limit of its project, and other projects have their own.
    let admitted = async |path: &str| {
        let path = reads::project_path(path).unwrap();
        let read = crate::server::visitors::admit_read(&f.state, None, &path);
        let read = tokio::time::timeout(Duration::from_millis(200), read).await;
        matches!(read, Ok(Ok(_)))
    };
    assert!(!admitted("alice/open+wiki").await);
    assert!(admitted("alice/other").await);
    taken.pop();
    assert_eq!(visit(&f, &read).await.status, StatusCode::OK);
}

/// A shared cache in front must never store what only some may read, and some of them store an
/// answer that says nothing.
#[tokio::test]
async fn answers_say_that_they_are_private() {
    let f = public_project(Limits::default()).await;
    let trunk = f.push_files(&[("a.txt", "a\n")]).await;
    let id = hex::encode(&trunk);
    let bob = f.bob.bearer();
    let of = |headers: &HeaderMap| headers[header::CACHE_CONTROL].to_str().unwrap().to_owned();
    for visibility in [ProjectVisibility::Private, ProjectVisibility::Members] {
        set_visibility(&f.state, PATH, visibility).await;
        for uri in [
            &format!("{REST}/refs"),
            &format!("{REST}/proposals"),
            &format!("{REST}/nothing"),
            &format!("{REST}/raw/main/a.txt"),
            &format!("{REST}/raw/{id}/a.txt"),
            &format!("{REST}/nix-cache/nix-cache-info"),
            PROTOCOL,
            &format!("{PROTOCOL}/view"),
            &format!("{PROTOCOL}/ops"),
            "/api/shelter/v1/projects",
            INFO_REFS,
        ] {
            let reply = send_as(&f.app, "GET", uri, Some(&bob), Vec::new()).await;
            assert!(
                of(&reply.headers).starts_with("private"),
                "{uri}: {}",
                of(&reply.headers)
            );
        }
    }
    set_visibility(&f.state, PATH, ProjectVisibility::Public).await;
    let immutable = visit(&f, &format!("{REST}/raw/{id}/a.txt")).await;
    assert!(of(&immutable.headers).starts_with("public"));
}

/// The JSON of a large answer takes the place of the held one, and is held itself.
#[tokio::test]
async fn large_answers_are_held_as_json_too() {
    let f = public_project(Limits::default()).await;
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let refs = (0..3000).map(|at| update(&format!("{at:0>200}"), None, Some(&trunk)));
    f.push(objects, refs.collect()).await;
    let request = Request::get(format!("{PROTOCOL}/view"))
        .header(ANONYMOUS, "1")
        .header(header::ACCEPT, "text/html")
        .body(Body::empty())
        .unwrap();
    let room = &f.state.registry.caches().visitor_page_bytes;
    let all = room.available_permits();
    let response = tower::ServiceExt::oneshot(f.app.clone(), request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let taken = all - room.available_permits();
    let body = super::body_bytes(response).await;
    assert!(taken > 600_000);
    assert_eq!(taken, body.len());
    let view: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(view["bookmarks"].as_array().unwrap().len(), 3000);
}
