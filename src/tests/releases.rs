//! Releases ([`crate::server::releases`]) through the REST API.

use bytes::Bytes;
use serde_json::{Value, json};
use sha2::Digest as _;
use shelter_proto::pb;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture as Fixture;
use super::objects::Objects;
use super::{TestUser, update};
use crate::server::nix_cache;
use crate::server::nix_store;
use crate::server::storage::{BuildArtifact, now_millis};

const PATH: &str = "alice/tool";

/// A REST request by `caller` for `resource` of the project; gives the status and the body.
async fn call(
    f: &Fixture,
    caller: &TestUser,
    method: &str,
    resource: &str,
    body: Option<Value>,
) -> (StatusCode, Bytes) {
    let reply = f.rest_reply(caller, method, resource, &[], body).await;
    (reply.status, reply.body)
}

async fn json_call(
    f: &Fixture,
    caller: &TestUser,
    method: &str,
    resource: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let reply = f.rest_reply(caller, method, resource, &[], body).await;
    (reply.status, reply.json())
}

/// The body of a release `tag` of `commit` that selects the package `tool` of each of
/// `systems`.
fn release(tag: &str, commit: &Bytes, title: &str, systems: &[&str], publish: bool) -> Value {
    let packages: Vec<Value> = systems
        .iter()
        .map(|system| json!({ "attr": "tool", "system": system }))
        .collect();
    json!({
        "tag": tag,
        "revision": format!("commit_id({})", hex::encode(commit)),
        "title": title,
        "packages": packages,
        "publish": publish,
    })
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
    let first = objects.commit_files(1, &[], "first", &[("a.txt", "a\n")]);
    let second = objects.commit_files(
        2,
        &[&first],
        "second",
        &[("a.txt", "a\nb\n"), ("flake.nix", "{ outputs = _: { }; }\n")],
    );
    f.push(objects, vec![update("main", None, Some(&second))])
        .await;
    (f, first, second)
}

#[tokio::test]
async fn publishing_tags_the_commit_and_stores_its_source_archive() {
    let (f, first, second) = project().await;
    let body = json!({
        "tag": "v0.1.0",
        "revision": format!("commit_id({})", hex::encode(&first)),
        "title": "First",
        "notes": "- one\n",
        "publish": true,
    });
    let (status, first_release) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{first_release}");
    assert_eq!(first_release["state"], "published");
    assert_eq!(first_release["commit"]["commitId"], hex::encode(&first));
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
    assert_eq!(release["commit"]["commitId"], hex::encode(&second));
    assert_eq!(
        release["previous"],
        json!({ "tag": "v0.1.0", "commitId": hex::encode(&first), "changes": 1, "more": false })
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
    let request = pb::PushRequest {
        tags: vec![update("v2", None, Some(&first))],
        client: "test".into(),
        ..Default::default()
    };
    f.push_as(&f.alice, request).await;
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
    assert_eq!(body["commit"]["commitId"], hex::encode(&first));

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
    let project = f.project().await;
    let path_hash = "0".repeat(nix_store::HASH_LEN);
    let store_path = format!("{}/{path_hash}-{attr}", nix_store::STORE_DIR);
    let nar_hash = nix_cache::nar_hash(nar);
    let narinfo = format!("StorePath: {store_path}\nNarSize: {}\n", nar.len());
    project
        .storage
        .put_nar(
            project.id,
            &path_hash,
            &nar_hash,
            &narinfo,
            nar,
            now_millis(),
        )
        .await
        .unwrap();
    project
        .storage
        .record_builds(
            project.id,
            &hex::encode(commit),
            &[BuildArtifact {
                kind: "packages".into(),
                attr: attr.into(),
                system: system.into(),
                store_path: store_path.clone(),
                nar_hash,
                nar_sha256: hex::encode(sha2::Sha256::digest(nar)),
                nar_size: nar.len() as i64,
            }],
            now_millis(),
        )
        .await
        .unwrap();
    store_path
}

#[tokio::test]
async fn a_selected_package_needs_a_build_of_the_exact_commit_and_pins_it() {
    let (f, first, second) = project().await;
    // A package selected on a draft whose commit has no build can't publish.
    let body = release("v1", &first, "One", &["x86_64-linux"], true);
    let (status, body) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "build_not_ready");

    // A build of the exact commit is pinned, and its NAR is downloadable with the recorded hash.
    let nar = b"a NAR of the tool output";
    let store_path = seed_build(&f, &second, "tool", "x86_64-linux", nar).await;
    let body = release("v1", &second, "One", &["x86_64-linux"], true);
    let (status, release_view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{release_view}");
    let downloads = release_view["downloads"].as_array().unwrap();
    assert_eq!(downloads.len(), 2, "{release_view}");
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
    let body = release("v2", &first, "Two", &["x86_64-linux"], true);
    let (status, body) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "build_not_ready");
}

#[tokio::test]
async fn a_draft_shows_which_selected_packages_have_a_build() {
    let (f, _first, second) = project().await;
    seed_build(&f, &second, "tool", "x86_64-linux", b"a NAR").await;
    let body = release("v1", &second, "One", &["x86_64-linux", "aarch64-linux"], false);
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
