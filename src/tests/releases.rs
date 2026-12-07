//! Releases ([`crate::server::releases`]) through the REST API.

use bytes::Bytes;
use serde_json::{Value, json};
use sha2::Digest as _;
use shelter_proto::pb;
use treat::axum::body::Body;
use treat::axum::http::StatusCode;

use super::proposals_merge::{Fixture, Objects, body_bytes, hex_of, update};
use crate::server::entities::user;
use crate::server::auth::ReadCaller;
use crate::server::rest;

#[tokio::test]
async fn rest_reads_take_an_api_token_as_the_basic_password() {
    let store = super::TestStore::new().await;
    let state = store
        .state(crate::server::project::Limits::default())
        .await;
    let nix = super::user_with_token(&state, "nix", false).await;
    let parts = |authorization: &str| {
        treat::axum::http::Request::builder()
            .uri("/api/v1/projects/alice/tool/releases/v1/tool-1.tar.gz")
            .header(treat::axum::http::header::AUTHORIZATION, authorization)
            .body(())
            .unwrap()
            .into_parts()
            .0
    };
    for authorization in [nix.basic(), nix.bearer()] {
        let caller = super::extract::<ReadCaller>(&state, &parts(&authorization))
            .await
            .unwrap();
        assert_eq!(caller.0.id, nix.user.id);
    }
    let wrong = format!("Basic {}", super::base64("nix:wrong"));
    let err = super::extract::<ReadCaller>(&state, &parts(&wrong))
        .await
        .err()
        .unwrap();
    assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
}

const PATH: &str = "alice/tool";

/// A REST call on the project; gives the status and the body's bytes.
async fn call(
    f: &Fixture,
    caller: &user::Model,
    method: &str,
    resource: &str,
    body: Option<Value>,
) -> (StatusCode, Bytes) {
    let segments: Vec<String> = PATH
        .split('/')
        .chain(resource.split('/'))
        .map(str::to_owned)
        .collect();
    let body = Body::from(body.map(|body| body.to_string()).unwrap_or_default());
    let state = &f.state;
    let response = match method {
        "GET" => rest::project_get(state, caller, &segments, &Vec::new()).await,
        "POST" => rest::project_post(state, caller, &segments, &Vec::new(), body).await,
        "PATCH" => rest::project_patch(state, caller, &segments, body).await,
        "DELETE" => rest::project_delete(state, caller, &segments).await,
        _ => unreachable!("{method}"),
    };
    let status = response.status();
    (status, body_bytes(response).await)
}

async fn json_call(
    f: &Fixture,
    caller: &user::Model,
    method: &str,
    resource: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (status, bytes) = call(f, caller, method, resource, body).await;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut inflate = zlib_rs::Inflate::new(true, 16 + 15);
    let mut out = vec![0; 1 << 20];
    let status = inflate
        .decompress(bytes, &mut out, zlib_rs::InflateFlush::Finish)
        .unwrap();
    assert_eq!(status, zlib_rs::Status::StreamEnd);
    out.truncate(inflate.total_out() as usize);
    out
}

/// The entries of a tar: name, type flag, mode, and content.
fn untar(tar: &[u8]) -> Vec<(String, u8, u32, Vec<u8>)> {
    let field = |bytes: &[u8]| {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        String::from_utf8(bytes[..end].to_vec()).unwrap()
    };
    let octal = |bytes: &[u8]| u64::from_str_radix(&field(bytes), 8).unwrap();
    let mut entries = Vec::new();
    let mut at = 0;
    while tar[at..at + 512].iter().any(|&b| b != 0) {
        let header = &tar[at..at + 512];
        let size = octal(&header[124..136]) as usize;
        let mode = octal(&header[100..108]) as u32;
        let content = tar[at + 512..at + 512 + size].to_vec();
        entries.push((field(&header[..100]), header[156], mode, content));
        at += 512 + size.div_ceil(512) * 512;
    }
    entries
}

/// Alice's project with `main` at `second` over `first`.
async fn project() -> (Fixture, Bytes, Bytes) {
    let f = Fixture::new(PATH).await;
    let mut objects = Objects::new();
    let first = objects.commit(1, &[], "first", &[("a.txt", "a\n")]);
    let second = objects.commit(
        2,
        &[&first],
        "second",
        &[("a.txt", "a\nb\n"), ("flake.nix", "{ outputs = _: { }; }\n")],
    );
    f.push_bookmarks(objects, vec![update("main", None, Some(&second))])
        .await;
    (f, first, second)
}

#[tokio::test]
async fn publishing_tags_the_commit_and_stores_its_source_archive() {
    let (f, first, second) = project().await;
    let body = json!({
        "tag": "v0.1.0",
        "revision": format!("commit_id({})", hex_of(&first)),
        "title": "First",
        "notes": "- one\n",
        "publish": true,
    });
    let (status, first_release) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{first_release}");
    assert_eq!(first_release["state"], "published");
    assert_eq!(first_release["commit"]["commitId"], hex_of(&first));
    assert_eq!(first_release["author"], "alice");
    assert_eq!(first_release["previous"], Value::Null);
    assert_eq!(first_release["hasFlake"], false);
    assert_eq!(
        f.target(pb::RefKind::Tag, "v0.1.0").await,
        Some(first.clone())
    );

    // A draft names the revision as typed; publishing it resolves it.
    let body = json!({ "tag": "v0.2.0", "title": "Second", "notes": "Flakes." });
    let (status, draft) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(draft["state"], "draft");
    assert_eq!(draft["revision"], "trunk()");
    assert_eq!(draft["downloads"], json!([]));
    assert_eq!(f.target(pb::RefKind::Tag, "v0.2.0").await, None);

    let (status, release) = json_call(
        &f,
        &f.alice,
        "PATCH",
        "releases/v0.2.0",
        Some(json!({ "publish": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{release}");
    assert_eq!(release["state"], "published");
    assert_eq!(release["hasFlake"], true);
    assert_eq!(release["commit"]["commitId"], hex_of(&second));
    assert_eq!(
        release["previous"],
        json!({ "tag": "v0.1.0", "commitId": hex_of(&first), "changes": 1, "more": false })
    );
    assert_eq!(
        f.target(pb::RefKind::Tag, "v0.2.0").await,
        Some(second.clone())
    );

    let downloads = release["downloads"].as_array().unwrap();
    assert_eq!(downloads.len(), 1);
    let download = &downloads[0];
    assert_eq!(download["name"], "tool-0.2.0.tar.gz");
    assert_eq!(download["system"], "any");
    let (status, bytes) = call(&f, &f.carol, "GET", "releases/v0.2.0/tool-0.2.0.tar.gz", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(download["size"], bytes.len());
    assert_eq!(download["sha256"], hex::encode(sha2::Sha256::digest(&bytes)));
    let entries = untar(&gunzip(&bytes));
    assert_eq!(
        entries,
        [
            ("tool-0.2.0/a.txt".to_owned(), b'0', 0o644, b"a\nb\n".to_vec()),
            (
                "tool-0.2.0/flake.nix".to_owned(),
                b'0',
                0o644,
                b"{ outputs = _: { }; }\n".to_vec()
            ),
        ]
    );
    let (status, _) = call(&f, &f.carol, "GET", "releases/v0.2.0/other.tar.gz", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Newest first, for anyone signed in.
    let (status, list) = json_call(&f, &f.carol, "GET", "releases", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let tags: Vec<&str> = list["releases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|release| release["tag"].as_str().unwrap())
        .collect();
    assert_eq!(tags, ["v0.2.0", "v0.1.0"]);
    assert_eq!(list["total"], 2);
    assert_eq!(list["canMaintain"], false);

    // A published release stays as it is.
    let (status, body) = json_call(
        &f,
        &f.alice,
        "PATCH",
        "releases/v0.2.0",
        Some(json!({ "title": "Renamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "release_published");
    let (status, body) = json_call(&f, &f.alice, "DELETE", "releases/v0.2.0", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "release_published");
}

#[tokio::test]
async fn drafts_are_for_maintainers_and_tags_are_not_moved() {
    let (f, first, _second) = project().await;
    let body = json!({ "tag": "v1", "title": "One" });
    let (status, body) = json_call(&f, &f.carol, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, _) = json_call(
        &f,
        &f.alice,
        "POST",
        "releases",
        Some(json!({ "tag": "v1", "title": "One" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, list) = json_call(&f, &f.carol, "GET", "releases", None).await;
    assert_eq!(list["drafts"], json!([]));
    let (status, _) = json_call(&f, &f.carol, "GET", "releases/v1", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, list) = json_call(&f, &f.alice, "GET", "releases", None).await;
    assert_eq!(list["drafts"][0]["tag"], "v1");
    assert_eq!(list["canMaintain"], true);

    // One release per tag, drafts included.
    let (status, body) = json_call(
        &f,
        &f.alice,
        "POST",
        "releases",
        Some(json!({ "tag": "v1", "title": "Again" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "release_exists");

    // A tag pushed at another commit is not moved.
    let request_tag = update("v2", None, Some(&first));
    let request = pb::PushRequest {
        pack: Bytes::new(),
        tags: vec![request_tag],
        client: "test".into(),
        ..Default::default()
    };
    let response = crate::server::api::project_post(
        &f.state,
        &format!("{PATH}/push"),
        Vec::new(),
        Body::from(prost::Message::encode_to_vec(&request)),
        &f.alice,
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json!({ "tag": "v2", "title": "Two", "publish": true });
    let (status, body) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "tag_exists");
    // At the same commit, the tag is adopted.
    let body = json!({
        "tag": "v2",
        "revision": "v2",
        "title": "Two",
        "publish": true,
    });
    let (status, body) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["commit"]["commitId"], hex_of(&first));

    let (status, _) = call(&f, &f.alice, "DELETE", "releases/v1", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = json_call(&f, &f.alice, "GET", "releases/v1", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "release_not_found");

    let body = json!({ "tag": "bad tag", "title": "x" });
    let (status, body) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "bad_tag");
}

/// Seeds a build of `commit` for `attr`/`system` with the NAR `nar` published to the cache.
async fn seed_build(f: &Fixture, commit: &Bytes, attr: &str, system: &str, nar: &[u8]) -> String {
    use crate::server::storage::BuildArtifact;
    let key = crate::server::storage::ProjectPath::parse(PATH).unwrap();
    let project = f.state.registry.get(&key).await.unwrap();
    let store_path = format!("/nix/store/{}-{attr}", "0".repeat(32));
    let nar_hash = crate::server::nix_cache::nar_hash(nar);
    let nar_sha256 = hex::encode(sha2::Sha256::digest(nar));
    let narinfo = format!("StorePath: {store_path}\nNarSize: {}\n", nar.len());
    project
        .storage
        .put_nar(
            project.id,
            &store_path[11..43],
            &nar_hash,
            &narinfo,
            nar,
            crate::server::storage::now_millis(),
        )
        .await
        .unwrap();
    project
        .storage
        .record_builds(
            project.id,
            &hex_of(commit),
            &[BuildArtifact {
                kind: "packages".into(),
                attr: attr.into(),
                system: system.into(),
                store_path: store_path.clone(),
                nar_hash,
                nar_sha256,
                nar_size: nar.len() as i64,
            }],
            crate::server::storage::now_millis(),
        )
        .await
        .unwrap();
    store_path
}

#[tokio::test]
async fn a_selected_package_needs_a_build_of_the_exact_commit_and_pins_it() {
    let (f, first, second) = project().await;
    // A package selected on a draft whose commit has no build can't publish.
    let body = json!({
        "tag": "v1",
        "revision": format!("commit_id({})", hex_of(&first)),
        "title": "One",
        "packages": [{ "attr": "tool", "system": "x86_64-linux" }],
        "publish": true,
    });
    let (status, body) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "build_not_ready");

    // A build of the exact commit is pinned, and its NAR is downloadable with the recorded hash.
    let nar = b"a NAR of the tool output";
    let store_path = seed_build(&f, &second, "tool", "x86_64-linux", nar).await;
    let body = json!({
        "tag": "v1",
        "revision": format!("commit_id({})", hex_of(&second)),
        "title": "One",
        "packages": [{ "attr": "tool", "system": "x86_64-linux" }],
        "publish": true,
    });
    let (status, release) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{release}");
    let downloads = release["downloads"].as_array().unwrap();
    assert_eq!(downloads.len(), 2, "{release}");
    let package = downloads
        .iter()
        .find(|d| d["system"] == "x86_64-linux")
        .unwrap();
    assert_eq!(package["name"], "tool-x86_64-linux.nar");
    assert_eq!(package["label"], "tool");
    assert_eq!(package["storePath"], store_path);
    assert_eq!(package["size"], nar.len());
    assert_eq!(package["sha256"], hex::encode(sha2::Sha256::digest(nar)));

    let (status, bytes) = call(&f, &f.carol, "GET", "releases/v1/tool-x86_64-linux.nar", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes.as_ref(), nar);

    // A build of another commit never attaches: the release of `first` still fails, even now
    // that `second` has a build.
    let body = json!({
        "tag": "v2",
        "revision": format!("commit_id({})", hex_of(&first)),
        "title": "Two",
        "packages": [{ "attr": "tool", "system": "x86_64-linux" }],
        "publish": true,
    });
    let (status, body) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "build_not_ready");
}

#[tokio::test]
async fn a_draft_shows_which_selected_packages_have_a_build() {
    let (f, _first, second) = project().await;
    seed_build(&f, &second, "tool", "x86_64-linux", b"a NAR").await;
    let body = json!({
        "tag": "v1",
        "revision": format!("commit_id({})", hex_of(&second)),
        "title": "One",
        "packages": [
            { "attr": "tool", "system": "x86_64-linux" },
            { "attr": "tool", "system": "aarch64-linux" },
        ],
    });
    let (status, draft) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let builds = draft["builds"].as_array().unwrap();
    assert_eq!(builds.len(), 2);
    let linux = builds
        .iter()
        .find(|b| b["system"] == "x86_64-linux")
        .unwrap();
    assert_eq!(linux["ready"], true);
    assert_eq!(linux["size"], 5);
    let arm = builds
        .iter()
        .find(|b| b["system"] == "aarch64-linux")
        .unwrap();
    assert_eq!(arm["ready"], false);
}
