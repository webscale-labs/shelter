//! Releases ([`crate::server::releases`]) through the REST API.

use bytes::Bytes;
use sea_orm::ConnectionTrait as _;
use serde_json::{Value, json};
use sha2::Digest as _;
use shelter_proto::pb;
use shelter_proto::runner::{ReproOutcome, ReproOutput, ReproStatus};
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture as Fixture;
use super::objects::Objects;
use super::{TestUser, update};
use crate::server::ci_automation::clean_binary_cache;
use crate::server::ci_repro;
use crate::server::nix_cache;
use crate::server::nix_diff::{ClosureEntry, ClosureSnapshot};
use crate::server::nix_store;
use crate::server::proposals::rows;
use crate::server::release_sbom::ATTESTATION_NAMESPACE;
use crate::server::releases::{self, correct_pins, hooks};
use crate::server::server_signing::{ServerSigner, verify_namespace};
use crate::server::storage::{BuildArtifact, NewNar, ProjectPath, now_millis};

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
    project_at(PATH).await
}

async fn project_at(path: &'static str) -> (Fixture, Bytes, Bytes) {
    let f = Fixture::new(path).await;
    let mut objects = Objects::new();
    let first = objects.commit_files(1, &[], "first", &[("a.txt", "a\n")]);
    let second = objects.commit_files(
        2,
        &[&first],
        "second",
        &[
            ("a.txt", "a\nb\n"),
            ("flake.nix", "{ outputs = _: { }; }\n"),
        ],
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
    let (status, bytes) = call(
        &f,
        &f.carol,
        "GET",
        "releases/v0.2.0/tool-0.2.0.tar.gz",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(download["size"], bytes.len());
    assert_eq!(
        download["sha256"],
        hex::encode(sha2::Sha256::digest(&bytes))
    );
    let entries = untar(&gunzip(&bytes));
    assert_eq!(
        entries,
        [
            (
                "tool-0.2.0/a.txt".to_owned(),
                b'0',
                0o644,
                b"a\nb\n".to_vec()
            ),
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

/// The delete reads the draft, and then waits for the write lock of the publish.
#[tokio::test]
async fn deleting_a_draft_never_deletes_what_was_published_meanwhile() {
    const PATH: &str = "alice/racing";
    let (f, _, second) = project_at(PATH).await;
    let body = release("v1", &second, "One", &[], false);
    let (status, _) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);

    let deletion = std::sync::Arc::new(parking_lot::Mutex::new(None));
    let (state, alice, slot) = (f.state.clone(), f.alice.user.clone(), deletion.clone());
    let hook: hooks::After = Box::new(move |step| {
        let (state, alice, slot) = (state.clone(), alice.clone(), slot.clone());
        Box::pin(async move {
            if step == hooks::Step::Row {
                let path = ProjectPath::parse(PATH).unwrap();
                let delete = async move { releases::delete(&state, &alice, &path, "v1").await };
                *slot.lock() = Some(tokio::spawn(delete));
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            Ok(())
        })
    });
    hooks::AFTER.lock().insert(PATH.to_owned(), hook);
    let body = json!({ "publish": true });
    let (status, view) = json_call(&f, &f.alice, "PATCH", "releases/v1", Some(body)).await;
    hooks::AFTER.lock().remove(PATH);
    assert_eq!(status, StatusCode::OK, "{view}");
    let deletion = deletion.lock().take().unwrap();
    let refused = deletion.await.unwrap().unwrap_err();
    assert_eq!(refused.code, "release_published");
    let (status, view) = json_call(&f, &f.carol, "GET", "releases/v1", None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], "published");
}

/// Two requests publish one draft: the second finds it published. A save that comes last doesn't
/// make it a draft again.
#[tokio::test]
async fn a_draft_is_published_once() {
    const PATH: &str = "alice/twice";
    let (f, _, second) = project_at(PATH).await;
    let body = release("v1", &second, "One", &[], false);
    let (status, _) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);
    let first = std::sync::Arc::new(parking_lot::Mutex::new(true));
    let (state, alice) = (f.state.clone(), f.alice.user.clone());
    let hook: hooks::After = Box::new(move |step| {
        let first = std::mem::take(&mut *first.lock());
        let (state, alice) = (state.clone(), alice.clone());
        Box::pin(async move {
            if first {
                assert_eq!(step, hooks::Step::Archive);
                let path = ProjectPath::parse(PATH).unwrap();
                let patch = releases::ReleasePatch {
                    title: Some("Other".into()),
                    publish: true,
                    ..Default::default()
                };
                Box::pin(releases::update(&state, &alice, &path, "v1", patch)).await?;
            }
            Ok(())
        })
    });
    hooks::AFTER.lock().insert(PATH.to_owned(), hook);
    let body = json!({ "publish": true });
    let (status, view) = json_call(&f, &f.alice, "PATCH", "releases/v1", Some(body)).await;
    hooks::AFTER.lock().remove(PATH);
    assert_eq!(status, StatusCode::CONFLICT, "{view}");
    let (_, view) = json_call(&f, &f.carol, "GET", "releases/v1", None).await;
    assert_eq!(view["title"], "Other");
}

#[tokio::test]
async fn a_list_finds_every_release_and_knows_the_one_before_each() {
    let (f, first, second) = project().await;
    for (tag, commit) in [
        ("v1", &first),
        ("v2", &second),
        ("w3", &second),
        ("v4", &second),
    ] {
        let body = release(tag, commit, &format!("Ünicode {tag}"), &[], true);
        let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
    }
    let list = async |query: &[(&str, &str)]| {
        let reply = f.rest_reply(&f.carol, "GET", "releases", query, None).await;
        let list = reply.json();
        let tags: Vec<_> = list["releases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|release| {
                let previous = release["previous"]["tag"].as_str().map(str::to_owned);
                (release["tag"].as_str().unwrap().to_owned(), previous)
            })
            .collect();
        assert_eq!(
            (&list["total"], &list["latest"]["tag"]),
            (&json!(4), &json!("v4"))
        );
        (tags, list["more"] == true)
    };
    let entry = |tag: &str, previous: Option<&str>| (tag.to_owned(), previous.map(str::to_owned));
    let (v4, w3) = (entry("v4", Some("w3")), entry("w3", Some("v2")));
    let (v2, v1) = (entry("v2", Some("v1")), entry("v1", None));
    assert_eq!(list(&[("limit", "2")]).await, (vec![v4.clone(), w3], true));
    // The release before one that matches need not match.
    let found = list(&[("q", "Ünicode V"), ("limit", "2")]).await;
    assert_eq!(found, (vec![v4, v2], true));
    let found = list(&[("q", "Ünicode V"), ("limit", "2"), ("offset", "2")]).await;
    assert_eq!(found, (vec![v1], false));
    assert_eq!(list(&[("q", "%")]).await, (vec![], false));
}

/// Seeds a build of `commit` for `attr`/`system` with the NAR `nar` published to the cache.
async fn seed_build(f: &Fixture, commit: &Bytes, attr: &str, system: &str, nar: &[u8]) -> String {
    let project = f.project().await;
    // Every attribute, system and content has its own path.
    let id = format!("{attr}.{system}.{}", hex::encode(nar));
    let id = hex::encode(sha2::Sha256::digest(id));
    let path_hash = id[..nix_store::HASH_LEN].replace('e', "0");
    let name = attr.replace(['/', ' '], "-");
    let store_path = format!("{}/{path_hash}-{name}", nix_store::STORE_DIR);
    let nar_hash = nix_cache::nar_hash(nar);
    let narinfo = format!("StorePath: {store_path}\nNarSize: {}\n", nar.len());
    project
        .storage
        .put_nar(
            project.id,
            NewNar {
                path_hash: &path_hash,
                nar_hash: &nar_hash,
                narinfo: &narinfo,
                deriver: None,
                body: nar,
            },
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

    let (status, bytes) = call(
        &f,
        &f.carol,
        "GET",
        "releases/v1/tool-x86_64-linux.nar",
        None,
    )
    .await;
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
    let body = release(
        "v1",
        &second,
        "One",
        &["x86_64-linux", "aarch64-linux"],
        false,
    );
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

/// CI records any attribute that Nix allows, and each file has a name of its own.
#[tokio::test]
async fn a_package_may_have_any_name() {
    let (f, _, second) = project().await;
    let names = ["gtk+", "a b", "a_b", "a/b"];
    for name in names {
        seed_build(&f, &second, name, "x86_64-linux", name.as_bytes()).await;
    }
    let mut body = release("v1", &second, "One", &[], true);
    body["packages"] = names
        .iter()
        .map(|name| json!({ "attr": name, "system": "x86_64-linux" }))
        .collect();
    let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    let files: Vec<_> = view["downloads"].as_array().unwrap()[1..].to_vec();
    assert_eq!(files.len(), names.len());
    for file in files {
        let (label, name) = (
            file["label"].as_str().unwrap(),
            file["name"].as_str().unwrap(),
        );
        assert_eq!(label == "gtk+", name == "gtk+-x86_64-linux.nar", "{name}");
        assert_eq!(label == "a_b", name == "a_b-x86_64-linux.nar", "{name}");
        let resource = format!("releases/v1/{}", name.replace('+', "%2B"));
        let (status, bytes) = call(&f, &f.carol, "GET", &resource, None).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(bytes, label.as_bytes());
    }
}

#[tokio::test]
async fn only_the_page_of_a_release_compares_its_closures() {
    let (f, first, second) = project().await;
    for (tag, commit, deps) in [
        ("v1", &first, &["glibc-2.40"] as &[&str]),
        ("v2", &second, &["glibc-2.41", "zlib-1"]),
    ] {
        let path = seed_build(&f, commit, "tool", "x86_64-linux", tag.as_bytes()).await;
        seed_closure(&f, commit, "tool", &path, deps).await;
        let body = release(tag, commit, tag, &["x86_64-linux"], true);
        let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
    }
    let (_, view) = json_call(&f, &f.carol, "GET", "releases/v2", None).await;
    let diff = &view["downloads"][1]["closureDiff"];
    assert_eq!(
        (&diff["pathCountBefore"], &diff["pathCountAfter"]),
        (&json!(2), &json!(3))
    );
    let (_, list) = json_call(&f, &f.carol, "GET", "releases", None).await;
    assert_eq!(
        list["releases"][0]["downloads"][1]["closureDiff"],
        Value::Null
    );
}

/// Records the runtime closure of the build at `store_path`: the package and `deps`, of which each
/// refers to the next.
async fn seed_closure(f: &Fixture, commit: &Bytes, attr: &str, store_path: &str, deps: &[&str]) {
    let dep = |name: &&str| format!("/nix/store/{}-{name}", "1".repeat(nix_store::HASH_LEN));
    let paths: Vec<String> = std::iter::once(store_path.to_owned())
        .chain(deps.iter().map(dep))
        .collect();
    let closure = (0..paths.len()).map(|at| ClosureEntry {
        path: paths[at].clone(),
        nar_size: 100,
        references: paths.get(at + 1).cloned().into_iter().collect(),
    });
    let snapshot = ClosureSnapshot {
        version: 1,
        path: store_path.to_owned(),
        closure: closure.collect(),
        selected: vec![],
    };
    let rows = [(
        attr.to_owned(),
        "x86_64-linux".to_owned(),
        snapshot.to_json().unwrap(),
    )];
    let project = f.project().await;
    project
        .storage
        .record_closure_snapshots(project.id, &hex::encode(commit), &rows, now_millis())
        .await
        .unwrap();
}

#[tokio::test]
async fn sboms_describe_exactly_the_pinned_packages_and_never_change() {
    let (f, first, second) = project().await;
    let nar = b"tool";
    let tool = seed_build(&f, &second, "tool", "x86_64-linux", nar).await;
    seed_closure(&f, &second, "tool", &tool, &["glibc-2.40"]).await;
    // Built and recorded for the same commit, but not part of the release.
    seed_closure(
        &f,
        &second,
        "devShells.default",
        &format!("{tool}-shell"),
        &["gdb-15"],
    )
    .await;
    let body = release("v1", &second, "One", &["x86_64-linux"], true);
    let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    assert_eq!(view["sbomMissing"], Value::Null);

    let name = |field: &str| view[field].as_str().unwrap().to_owned();
    let files = [name("sbomSpdxName"), name("sbomCyclonedxName")];
    let read = async |file: &str| {
        let (status, bytes) = call(&f, &f.carol, "GET", &format!("releases/v1/{file}"), None).await;
        assert_eq!(status, StatusCode::OK);
        bytes
    };
    let spdx = read(&files[0]).await;
    let document: Value = serde_json::from_slice(&spdx).unwrap();
    let mut packages: Vec<&str> = document["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|package| package["name"].as_str().unwrap())
        .collect();
    packages.sort_unstable();
    assert_eq!(packages, ["glibc", "tool"]);
    let created = document["creationInfo"]["created"].as_str().unwrap();
    assert!(chrono::NaiveDateTime::parse_from_str(created, "%Y-%m-%dT%H:%M:%SZ").is_ok());
    let cyclonedx: Value = serde_json::from_slice(&read(&files[1]).await).unwrap();
    assert_eq!(cyclonedx["components"].as_array().unwrap().len(), 2);

    // The commit is built again, with another closure.
    seed_closure(&f, &second, "tool", &tool, &["musl-1.2"]).await;
    assert_eq!(read(&files[0]).await, spdx);

    // A release whose closure isn't recorded says so, and still publishes.
    seed_build(&f, &first, "tool", "x86_64-linux", nar).await;
    let body = release("v0", &first, "Zero", &["x86_64-linux"], true);
    let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    assert_eq!(view["sbomSpdxName"], Value::Null);
    let reason = view["sbomMissing"].as_str().unwrap();
    assert!(
        reason.starts_with("tool for x86_64-linux: CI recorded no closure"),
        "{reason}"
    );
    let (status, _) = call(&f, &f.carol, "GET", "releases/v0/tool-0.spdx.json", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Older servers recorded, and releases pinned, the hash of a second build of a path that the cache
/// didn't take.
#[tokio::test]
async fn a_release_that_pinned_a_build_that_was_never_stored_is_corrected_or_says_so() {
    let (f, _, second) = project().await;
    let nar = b"the build that the cache has";
    let store_path = seed_build(&f, &second, "tool", "x86_64-linux", nar).await;
    let body = release("v1", &second, "One", &["x86_64-linux"], true);
    let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    let db = &f.state.db;
    let break_pin = async |sboms: &str| {
        db.execute_unprepared(&format!(
            "UPDATE releases SET sboms = '{sboms}', artifacts = json_set(artifacts,
                 '$[0].nar_hash', 'never-stored', '$[0].nar_sha256', '00', '$[0].size', 1)"
        ))
        .await
        .unwrap();
        correct_pins(&f.state).await.unwrap();
    };
    let file = "releases/v1/tool-x86_64-linux.nar";
    let refused = async || {
        let (status, body) = json_call(&f, &f.carol, "GET", file, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(
            body["message"].as_str().unwrap().contains(&store_path),
            "{body}"
        );
        body["code"].as_str().unwrap().to_owned()
    };

    // Nothing describes the build that is missing.
    break_pin(r#"{"missing":"CI recorded no closure"}"#).await;
    let (status, bytes) = call(&f, &f.carol, "GET", file, None).await;
    assert_eq!((status, &bytes[..]), (StatusCode::OK, &nar[..]));
    let (_, view) = json_call(&f, &f.carol, "GET", "releases/v1", None).await;
    let downloads = view["downloads"].as_array().unwrap();
    let package = downloads
        .iter()
        .find(|file| file["label"] == "tool")
        .unwrap();
    assert_eq!(package["sha256"], hex::encode(sha2::Sha256::digest(nar)));
    assert_eq!(package["size"], nar.len());

    // The release's SBOMs do.
    break_pin(r#"{"files":[]}"#).await;
    assert_eq!(refused().await, "package_never_stored");

    // A signed attestation may.
    let id = rows::project_id(&*f.project().await);
    let outcome = ReproOutcome {
        derivation: "tool.drv".into(),
        status: ReproStatus::Reproducible,
        outputs: vec![ReproOutput {
            name: "out".into(),
            store_path: store_path.clone(),
            original_hash: "never-stored".into(),
            rebuilt_hash: "never-stored".into(),
            has_nars: false,
        }],
        log: String::new(),
    };
    let commit = hex::encode(&second);
    let rebuilt = ci_repro::Rebuilt {
        project: &id,
        commit: &commit,
        system: "x86_64-linux",
        kind: "packages",
        names: &["tool".to_owned()],
    };
    ci_repro::record(&f.state, &rebuilt, &outcome, None)
        .await
        .unwrap();
    break_pin(r#"{"missing":"CI recorded no closure"}"#).await;
    assert_eq!(refused().await, "package_never_stored");

    db.execute_unprepared("DELETE FROM shelter_nars")
        .await
        .unwrap();
    assert_eq!(refused().await, "package_removed");
}

/// Each system has a trunk job of its own for the same commit.
#[tokio::test]
async fn a_release_has_the_packages_of_every_system_that_built_the_commit() {
    let (f, _, second) = project().await;
    let systems = ["x86_64-linux", "aarch64-linux"];
    for system in systems {
        seed_build(&f, &second, "tool", system, system.as_bytes()).await;
    }
    // A build that runs again replaces its own record only.
    let again = seed_build(&f, &second, "tool", systems[1], b"again").await;
    let project = f.project().await;
    let builds = project
        .storage
        .read_builds(project.id, &hex::encode(&second))
        .await
        .unwrap();
    let recorded: Vec<_> = (builds.iter())
        .map(|build| (build.system.as_str(), build.nar_size))
        .collect();
    assert_eq!(recorded, [("aarch64-linux", 5), ("x86_64-linux", 12)]);
    assert_eq!(builds[0].store_path, again);

    let body = release("v1", &second, "One", &systems, true);
    let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
}

/// A trunk job of `commit` that evaluated to no outputs.
async fn evaluated_trunk(f: &Fixture, commit: &Bytes) {
    let project = rows::project_id(&*f.project().await);
    f.state
        .db
        .execute_unprepared(&format!(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, manifest)
             VALUES ('{project}', 'trunk', 'e', '{}', 'passed', '{{\"outputs\":[]}}')",
            hex::encode(commit)
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn cleaning_the_cache_keeps_the_packages_of_a_release() {
    let (f, first, second) = project().await;
    let project = f.project().await;
    evaluated_trunk(&f, &second).await;
    for system in ["x86_64-linux", "aarch64-linux"] {
        seed_build(&f, &first, "tool", system, system.as_bytes()).await;
    }
    seed_build(&f, &first, "unreleased", "x86_64-linux", b"unreleased").await;
    let body = release(
        "v1",
        &first,
        "One",
        &["x86_64-linux", "aarch64-linux"],
        true,
    );
    let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    // As if the records of the commit's builds were gone.
    f.state
        .db
        .execute_unprepared("DELETE FROM shelter_builds; UPDATE releases SET commit_id = NULL")
        .await
        .unwrap();
    seed_build(&f, &second, "tool", "x86_64-linux", b"newer").await;
    let cleaned = clean_binary_cache(&project, 1, 1).await.unwrap();
    assert_eq!((cleaned.removed_nars, cleaned.kept_nars), (1, 3));
    for system in ["x86_64-linux", "aarch64-linux"] {
        let file = format!("releases/v1/tool-{system}.nar");
        let (status, _) = call(&f, &f.carol, "GET", &file, None).await;
        assert_eq!(status, StatusCode::OK, "{system}");
    }
}

#[tokio::test]
async fn a_release_whose_package_leaves_the_cache_meanwhile_is_refused() {
    // Hooks are for all tests, by path.
    const PATH: &str = "alice/cleaned";
    let (f, first, second) = project_at(PATH).await;
    evaluated_trunk(&f, &second).await;
    seed_build(&f, &first, "tool", "x86_64-linux", b"old").await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    seed_build(&f, &second, "tool", "x86_64-linux", b"new").await;
    let project = f.project().await;
    let hook: hooks::After = Box::new(move |step| {
        let project = project.clone();
        Box::pin(async move {
            if step == hooks::Step::Tag {
                let cleaned = clean_binary_cache(&project, 1, 1).await?;
                assert_eq!(cleaned.removed_nars, 1);
            }
            Ok(())
        })
    });
    hooks::AFTER.lock().insert(PATH.to_owned(), hook);
    let body = release("v1", &first, "One", &["x86_64-linux"], true);
    let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    hooks::AFTER.lock().remove(PATH);
    assert_eq!(status, StatusCode::CONFLICT, "{view}");
    assert_eq!(view["code"], "build_not_ready");
    let (status, _) = json_call(&f, &f.alice, "GET", "releases/v1", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_attestation_names_only_the_packages_that_were_reproducible() {
    let (f, _, second) = project().await;
    let commit = hex::encode(&second);
    let project = f.project().await;
    let id = rows::project_id(&project);
    for (attr, nar) in [("same", b"same"), ("diff", b"diff")] {
        seed_build(&f, &second, attr, "x86_64-linux", nar).await;
    }
    let mut builds = project
        .storage
        .read_builds(project.id, &commit)
        .await
        .unwrap();
    builds.reverse();
    let packages: Vec<Value> = ["same", "diff"]
        .map(|attr| json!({ "attr": attr, "system": "x86_64-linux" }))
        .into();
    let body = json!({
        "tag": "v1", "revision": format!("commit_id({commit})"), "title": "One",
        "packages": packages, "publish": true,
    });
    let (status, view) = json_call(&f, &f.alice, "POST", "releases", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    assert_eq!(view["reproducibility"], Value::Null);

    let rebuilt = async |kind: &str, attr: &str, drv: &str, store_path: &str, status: &str| {
        let built = builds.iter().find(|build| build.store_path == store_path);
        let hash = built.map_or("another", |build| &build.nar_hash);
        let same = status == "reproducible";
        let output = ReproOutput {
            name: "out".into(),
            store_path: store_path.into(),
            original_hash: hash.into(),
            rebuilt_hash: if same { hash } else { "different" }.into(),
            has_nars: false,
        };
        let outcome = ReproOutcome {
            derivation: drv.into(),
            status: ReproStatus::Reproducible,
            outputs: vec![output],
            log: String::new(),
        };
        let rebuilt = ci_repro::Rebuilt {
            project: &id,
            commit: &commit,
            system: "x86_64-linux",
            kind,
            names: &[attr.to_owned()],
        };
        ci_repro::record(&f.state, &rebuilt, &outcome, None)
            .await
            .unwrap();
    };
    rebuilt(
        "packages",
        "same",
        "same.drv",
        &builds[0].store_path,
        "reproducible",
    )
    .await;
    rebuilt(
        "packages",
        "diff",
        "diff.drv",
        &builds[1].store_path,
        "differs",
    )
    .await;
    // Checks of the same names, whose outputs the release doesn't ship.
    rebuilt(
        "checks",
        "same",
        "check.drv",
        "/nix/store/x-check",
        "differs",
    )
    .await;
    rebuilt(
        "checks",
        "diff",
        "check.drv",
        "/nix/store/x-check",
        "reproducible",
    )
    .await;

    let (_, view) = json_call(&f, &f.carol, "GET", "releases/v1", None).await;
    let badge = &view["reproducibility"];
    assert_eq!(
        (&badge["verifiedCount"], &badge["totalCount"]),
        (&json!(1), &json!(2)),
        "{view}"
    );
    assert_eq!(badge["allReproducible"], false);
    let file = format!("releases/v1/{}", badge["attestationName"].as_str().unwrap());
    let reply = f.rest_reply(&f.carol, "GET", &file, &[], None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers["cache-control"], "private, no-cache");
    let envelope = reply.json();
    let field = |name: &str| envelope[name].as_str().unwrap();
    assert!(verify_namespace(
        field("publicKey"),
        ATTESTATION_NAMESPACE,
        field("statementJson").as_bytes(),
        field("signature"),
    ));
    let statement: Value = serde_json::from_str(field("statementJson")).unwrap();
    assert_eq!(
        statement["subject"],
        json!([{ "name": "same-x86_64-linux.nar", "digest": { "sha256": builds[0].nar_sha256 } }])
    );
    let verified = statement["predicate"]["verifiedOutputs"]
        .as_array()
        .unwrap();
    assert_eq!(verified.len(), 1);
    assert_eq!(verified[0]["storePath"], builds[0].store_path);

    // A server whose key was replaced signs nothing more with the old one.
    let next = ServerSigner::from_seed([9u8; 32]);
    next.make_current(&f.state.db, true).await.unwrap();
    let reply = f.rest_reply(&f.carol, "GET", &file, &[], None).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}
