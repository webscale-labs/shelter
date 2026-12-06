//! Tests for the read-only Git Smart HTTP adapter (`src/server/git_http.rs`).
//!
//! Exercises both HTTP-level edge cases (404, 403 on receive-pack, empty repos, `.git` vs bare
//! project paths) and real `git` invocations (`ls-remote`, `clone`, incremental `fetch`, shallow
//! fetches, `push`, `fsck`) under both Protocol v1 and Protocol v2.

use std::path::Path;
use std::process::Command;

use bytes::Bytes;
use http_body_util::BodyExt as _;
use prost::Message as _;
use shelter_proto::ObjectKind;
use shelter_proto::git::object_id;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use tower::ServiceExt as _;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::http::Request;
use treat::axum::http::StatusCode;

use super::TestStore;
use crate::server::project::Limits;

const ROOT: [u8; 20] = [0; 20];
const EMPTY_TREE_HEX: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

fn git_format() -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: "git".into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: Bytes::from_static(&ROOT),
        root_change_id: Bytes::from(vec![0; 16]),
        empty_tree_id: Bytes::from(hex::decode(EMPTY_TREE_HEX).unwrap()),
    }
}

fn raw_tree(entries: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let mut sorted: Vec<_> = entries.to_vec();
    sorted.sort_by(|a, b| {
        shelter_proto::git::git_name_cmp(
            a.1.as_bytes(),
            a.0 == "40000",
            b.1.as_bytes(),
            b.0 == "40000",
        )
    });
    let mut out = Vec::new();
    for (mode, name, id) in sorted {
        out.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        out.extend_from_slice(id);
    }
    out
}

fn commit_body(tree: &[u8], parent: &[u8], extra_headers: &str, message: &str) -> Vec<u8> {
    let mut body = format!("tree {}\n", hex::encode(tree));
    if parent != ROOT {
        body.push_str(&format!("parent {}\n", hex::encode(parent)));
    }
    body.push_str("author Alice <alice@example.com> 1700000000 +0000\n");
    body.push_str("committer Alice <alice@example.com> 1700000000 +0000\n");
    body.push_str(extra_headers);
    body.push('\n');
    body.push_str(message);
    body.into_bytes()
}

struct PackBuilder {
    writer: PackWriter,
}

impl PackBuilder {
    fn new() -> Self {
        Self {
            writer: PackWriter::new(),
        }
    }

    fn put(&mut self, kind: ObjectKind, payload: &[u8]) -> Bytes {
        let id = Bytes::from(object_id(kind, payload, 20).unwrap());
        self.writer
            .push_object(kind, &id, payload, None, 3)
            .unwrap();
        id
    }

    fn finish(self) -> Bytes {
        Bytes::from(self.writer.finish_to_vec().0)
    }
}

async fn api_post(app: &Router, uri: &str, body: Vec<u8>) -> (StatusCode, Bytes) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, bytes)
}

async fn create_project(app: &Router, path: &str, default_bookmark: &str) -> pb::ProjectInfo {
    let req = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        default_bookmark: default_bookmark.into(),
        description: String::new(),
    };
    let (status, body) = api_post(
        app,
        &format!("/api/shelter/v1/projects/{path}"),
        req.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body:?}");
    pb::ProjectInfo::decode(body).unwrap()
}

async fn push_inline(
    app: &Router,
    path: &str,
    pack: Bytes,
    bookmarks: Vec<pb::RefUpdate>,
    tags: Vec<pb::RefUpdate>,
) -> pb::PushResponse {
    let req = pb::PushRequest {
        pack,
        bookmarks,
        tags,
        description: "test push".into(),
        client: "test".into(),
        ..Default::default()
    };
    let (status, body) = api_post(
        app,
        &format!("/api/shelter/v1/projects/{path}/push"),
        req.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let resp = pb::PushResponse::decode(body).unwrap();
    assert!(resp.accepted, "push rejected: {}", resp.message);
    resp
}

fn ref_update(name: &str, old: Option<&Bytes>, new: Option<&Bytes>) -> pb::RefUpdate {
    let target = |id: Option<&Bytes>| {
        id.map(|id| pb::RefTarget {
            terms: vec![id.clone()],
        })
    };
    pb::RefUpdate {
        name: name.into(),
        expected: target(old),
        new_target: target(new),
        force: false,
    }
}

/// Spawns `app` on an ephemeral localhost port and returns `http://127.0.0.1:<port>`.
async fn spawn_server(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        treat::axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), handle)
}

async fn git_cmd(cwd: &Path, args: &[&str]) -> std::process::Output {
    let cwd = cwd.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        Command::new("git")
            .current_dir(&cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(&args)
            .output()
            .expect("failed to execute git")
    })
    .await
    .unwrap()
}

async fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = git_cmd(cwd, args).await;
    assert!(
        output.status.success(),
        "git {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn git_http_status_codes_and_api_isolation() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    create_project(&app, "alice/demo", "main").await;

    // Missing project returns 404 plain text (not protobuf).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/alice/missing.git/info/refs?service=git-upload-pack")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(resp.headers().get("shelter-error-code").is_none());

    // git-receive-pack is forbidden on both GET info/refs and POST git-receive-pack.
    for (method, uri, ct) in [
        (
            "GET",
            "/alice/demo.git/info/refs?service=git-receive-pack",
            None,
        ),
        (
            "GET",
            "/alice/demo/info/refs?service=git-receive-pack",
            None,
        ),
        (
            "POST",
            "/alice/demo.git/git-receive-pack",
            Some("application/x-git-receive-pack-request"),
        ),
        (
            "POST",
            "/alice/demo/git-receive-pack",
            Some("application/x-git-receive-pack-request"),
        ),
    ] {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(ct) = ct {
            builder = builder.header("content-type", ct);
        }
        let resp = app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }

    // Dumb HTTP (missing ?service=) on .git/info/refs is forbidden.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/alice/demo.git/info/refs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Shelter protocol routes remain untouched and return protobuf errors.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/shelter/v1/info/refs?service=git-upload-pack")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(resp.headers()["content-type"], "application/x-protobuf");

    // The rest of `/api/` is not the protocol's: no protobuf error body there.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/info")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(!resp.headers().contains_key("shelter-error-code"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_git_clone_fetch_and_push_rejection_v1_and_v2() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;

    // Create a project with a custom default bookmark `trunk`.
    create_project(&app, "acme/demo", "trunk").await;

    // Commit 1: empty tree (exercises empty-tree inclusion in Git packfiles).
    let empty_tree = Bytes::from(hex::decode(EMPTY_TREE_HEX).unwrap());
    let mut pack1 = PackBuilder::new();
    let c1 = pack1.put(
        ObjectKind::Commit,
        &commit_body(&empty_tree, &ROOT, "", "empty root\n"),
    );

    // Commit 2: regular file, executable file, and a symlink whose target equals the regular
    // file's content (exercises File/Symlink blob deduplication in Git packfiles).
    let shared_content = b"same-bytes\n";
    let file_id = pack1.put(ObjectKind::File, shared_content);
    let symlink_id = pack1.put(ObjectKind::Symlink, shared_content);
    assert_eq!(file_id, symlink_id);
    let exec_id = pack1.put(ObjectKind::File, b"#!/bin/sh\necho hi\n");
    let sub_tree = pack1.put(ObjectKind::Tree, &raw_tree(&[]));
    assert_eq!(sub_tree, empty_tree); // sanity check

    let bin_tree = pack1.put(
        ObjectKind::Tree,
        &raw_tree(&[("100755", "run.sh", &exec_id)]),
    );
    let root_tree_2 = pack1.put(
        ObjectKind::Tree,
        &raw_tree(&[
            ("40000", "bin", &bin_tree),
            ("100644", "file.txt", &file_id),
            ("120000", "link.txt", &symlink_id),
        ]),
    );
    let c2 = pack1.put(
        ObjectKind::Commit,
        &commit_body(&root_tree_2, &c1, "", "add files and symlink\n"),
    );

    // Commit 3 on a feature branch: jj conflicted commit with `jj:trees` + synthesized tree.
    let base_blob = pack1.put(ObjectKind::File, b"base\n");
    let side1_blob = pack1.put(ObjectKind::File, b"side1\n");
    let side2_blob = pack1.put(ObjectKind::File, b"side2\n");
    let t_base = pack1.put(
        ObjectKind::Tree,
        &raw_tree(&[("100644", "c.txt", &base_blob)]),
    );
    let t_side1 = pack1.put(
        ObjectKind::Tree,
        &raw_tree(&[("100644", "c.txt", &side1_blob)]),
    );
    let t_side2 = pack1.put(
        ObjectKind::Tree,
        &raw_tree(&[("100644", "c.txt", &side2_blob)]),
    );
    let synth_tree = pack1.put(
        ObjectKind::Tree,
        &raw_tree(&[
            ("40000", ".jjconflict-base-0", &t_base),
            ("40000", ".jjconflict-side-0", &t_side1),
            ("40000", ".jjconflict-side-1", &t_side2),
            ("100644", "c.txt", &side1_blob),
        ]),
    );
    let jj_trees_header = format!(
        "jj:trees {} {} {}\n",
        hex::encode(&t_side1),
        hex::encode(&t_base),
        hex::encode(&t_side2)
    );
    let c3 = pack1.put(
        ObjectKind::Commit,
        &commit_body(&synth_tree, &c2, &jj_trees_header, "conflicted commit\n"),
    );

    push_inline(
        &app,
        "acme/demo",
        pack1.finish(),
        vec![
            ref_update("trunk", None, Some(&c2)),
            ref_update("conflict", None, Some(&c3)),
        ],
        vec![ref_update("v0.1", None, Some(&c1))],
    )
    .await;

    // Also create an empty project to test empty-repo clones.
    create_project(&app, "alice/empty", "main").await;

    let (base_url, server_handle) = spawn_server(app.clone()).await;
    let tmp = tempfile::tempdir().unwrap();

    // Test both protocol.version=1 and protocol.version=2, and both `.git` and non-`.git` URLs.
    for (proto, suffix, dir_name) in [
        ("1", ".git", "clone-v1-dotgit"),
        ("2", ".git", "clone-v2-dotgit"),
        ("2", "", "clone-v2-bare"),
    ] {
        let url = format!("{base_url}/acme/demo{suffix}");
        let ls = run_git(
            tmp.path(),
            &[
                "-c",
                &format!("protocol.version={proto}"),
                "ls-remote",
                &url,
            ],
        )
        .await;
        assert!(
            ls.contains(&format!("{}\tHEAD\n", hex::encode(&c2))),
            "{ls}"
        );
        assert!(
            ls.contains(&format!("{}\trefs/heads/trunk\n", hex::encode(&c2))),
            "{ls}"
        );
        assert!(
            ls.contains(&format!("{}\trefs/heads/conflict\n", hex::encode(&c3))),
            "{ls}"
        );
        assert!(
            ls.contains(&format!("{}\trefs/tags/v0.1\n", hex::encode(&c1))),
            "{ls}"
        );

        run_git(
            tmp.path(),
            &[
                "-c",
                &format!("protocol.version={proto}"),
                "clone",
                &url,
                dir_name,
            ],
        )
        .await;
        let repo = tmp.path().join(dir_name);
        assert_eq!(
            run_git(&repo, &["branch", "--show-current"]).await.trim(),
            "trunk"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "HEAD"]).await.trim(),
            hex::encode(&c2)
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "origin/conflict"])
                .await
                .trim(),
            hex::encode(&c3)
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "v0.1"]).await.trim(),
            hex::encode(&c1)
        );
        assert_eq!(
            std::fs::read(repo.join("file.txt")).unwrap(),
            shared_content
        );
        assert_eq!(
            std::fs::read_link(repo.join("link.txt")).unwrap(),
            Path::new("same-bytes\n")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(repo.join("bin/run.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o111, 0, "executable bit lost");
        }
        // Full git fsck verifies every commit, tree (including empty tree and jj conflict trees),
        // and blob hash + packfile integrity.
        run_git(&repo, &["fsck", "--full", "--strict"]).await;
    }

    // Push a new commit c4 onto `trunk` and tag `v0.2` via Shelter API, then run incremental
    // `git fetch` in BOTH the v1 and v2 clones.
    let mut pack2 = PackBuilder::new();
    let updated_blob = pack2.put(ObjectKind::File, b"updated\n");
    let root_tree_4 = pack2.put(
        ObjectKind::Tree,
        &raw_tree(&[
            ("40000", "bin", &bin_tree),
            ("100644", "file.txt", &updated_blob),
            ("120000", "link.txt", &symlink_id),
        ]),
    );
    let c4 = pack2.put(
        ObjectKind::Commit,
        &commit_body(&root_tree_4, &c2, "", "update file.txt\n"),
    );
    let push2 = push_inline(
        &app,
        "acme/demo",
        pack2.finish(),
        vec![ref_update("trunk", Some(&c2), Some(&c4))],
        vec![ref_update("v0.2", None, Some(&c4))],
    )
    .await;
    let op_seq_before_git_push = push2.op_seq;

    for (proto, dir_name) in [("1", "clone-v1-dotgit"), ("2", "clone-v2-dotgit")] {
        let repo = tmp.path().join(dir_name);
        run_git(
            &repo,
            &[
                "-c",
                &format!("protocol.version={proto}"),
                "fetch",
                "--tags",
                "origin",
            ],
        )
        .await;
        assert_eq!(
            run_git(&repo, &["rev-parse", "origin/trunk"]).await.trim(),
            hex::encode(&c4)
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "v0.2"]).await.trim(),
            hex::encode(&c4)
        );
        run_git(&repo, &["fsck", "--full", "--strict"]).await;
    }

    // Attempting `git push` must fail cleanly and leave the server op log untouched.
    let v2_repo = tmp.path().join("clone-v2-dotgit");
    let push_out = git_cmd(&v2_repo, &["push", "origin", "trunk"]).await;
    assert!(
        !push_out.status.success(),
        "git push unexpectedly succeeded"
    );
    let (_, info_body) = {
        let req = Request::builder()
            .uri("/api/shelter/v1/projects/acme/demo")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        (
            resp.status(),
            resp.into_body().collect().await.unwrap().to_bytes(),
        )
    };
    let info = pb::ProjectInfo::decode(info_body).unwrap();
    assert_eq!(info.op_seq, op_seq_before_git_push);

    // Cloning an empty project works under both v1 and v2.
    for (proto, dir_name) in [("1", "empty-v1"), ("2", "empty-v2")] {
        let url = format!("{base_url}/alice/empty.git");
        run_git(
            tmp.path(),
            &[
                "-c",
                &format!("protocol.version={proto}"),
                "clone",
                &url,
                dir_name,
            ],
        )
        .await;
        assert!(tmp.path().join(dir_name).join(".git").is_dir());
    }

    // Gzip-encoded `POST /git-upload-pack` request (used by git for large negotiation bodies).
    let ls_refs_body = b"0014command=ls-refs\n0001000csymrefs\n0000";
    let mut gz_config = zlib_rs::DeflateConfig::default();
    gz_config.window_bits = 16 + 15; // gzip wrapper
    let mut gz_buf = vec![0u8; zlib_rs::compress_bound(ls_refs_body.len()) + 64];
    let (gz_slice, code) = zlib_rs::compress_slice(&mut gz_buf, ls_refs_body, gz_config);
    assert_eq!(code, zlib_rs::ReturnCode::Ok);
    let gz_bytes = gz_slice.to_vec();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/acme/demo.git/git-upload-pack")
                .header("content-type", "application/x-git-upload-pack-request")
                .header("content-encoding", "gzip")
                .header("git-protocol", "version=2")
                .body(Body::from(gz_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let resp_str = String::from_utf8_lossy(&resp_bytes);
    assert!(
        resp_str.contains(&format!(
            "{} HEAD symref-target:refs/heads/trunk\n",
            hex::encode(&c4)
        )),
        "{resp_str}"
    );

    server_handle.abort();
}

/// A linear history where every commit edits one line of a large file, so
/// packs carry deltas: against earlier entries in clones, and against
/// objects the client has in incremental fetches (thin packs).
struct History {
    commits: Vec<Bytes>,
}

fn big_file(version: usize) -> Vec<u8> {
    (0..2000)
        .map(|line| {
            if line == 1000 {
                format!("version {version}\n")
            } else {
                format!("line {line} of a file large enough to be sent as a delta\n")
            }
        })
        .collect::<String>()
        .into_bytes()
}

impl History {
    /// Pushes commits `from..to` on top of the current `main`.
    async fn push(&mut self, app: &Router, path: &str, from: usize, to: usize) {
        let mut pack = PackBuilder::new();
        let old = self.commits.last().cloned();
        for version in from..to {
            let blob = pack.put(ObjectKind::File, &big_file(version));
            let tree = pack.put(ObjectKind::Tree, &raw_tree(&[("100644", "big.txt", &blob)]));
            let parent = self.commits.last().map_or(&ROOT[..], |c| &c[..]);
            let commit = pack.put(
                ObjectKind::Commit,
                &commit_body(&tree, parent, "", &format!("version {version}\n")),
            );
            self.commits.push(commit);
        }
        let new = self.commits.last().unwrap();
        push_inline(
            app,
            path,
            pack.finish(),
            vec![ref_update("main", old.as_ref(), Some(new))],
            vec![],
        )
        .await;
    }
}

fn count_commits(output: &str) -> usize {
    output.trim().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_git_shallow_deltas_and_cached_clones_v1_and_v2() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    create_project(&app, "alice/history", "main").await;
    let mut history = History {
        commits: Vec::new(),
    };
    history.push(&app, "alice/history", 0, 5).await;

    let (base_url, server_handle) = spawn_server(app.clone()).await;
    let url = format!("{base_url}/alice/history.git");
    let tmp = tempfile::tempdir().unwrap();

    for proto in ["1", "2"] {
        let version = format!("protocol.version={proto}");
        let dir = format!("shallow-v{proto}");
        run_git(
            tmp.path(),
            &["-c", &version, "clone", "--depth", "1", &url, &dir],
        )
        .await;
        let repo = tmp.path().join(&dir);
        assert_eq!(
            count_commits(&run_git(&repo, &["rev-list", "--count", "HEAD"]).await),
            1
        );
        assert_eq!(std::fs::read(repo.join("big.txt")).unwrap(), big_file(4));
        run_git(&repo, &["fsck", "--strict"]).await;

        run_git(&repo, &["-c", &version, "fetch", "--depth", "3"]).await;
        assert_eq!(
            count_commits(&run_git(&repo, &["rev-list", "--count", "origin/main"]).await),
            3
        );

        run_git(&repo, &["-c", &version, "fetch", "--unshallow"]).await;
        assert_eq!(
            count_commits(&run_git(&repo, &["rev-list", "--count", "origin/main"]).await),
            5
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "--is-shallow-repository"])
                .await
                .trim(),
            "false"
        );
        run_git(&repo, &["fsck", "--full", "--strict"]).await;

        // v1 clients check the advertised capabilities themselves; v2 has
        // one `shallow` feature, so the server refuses with a message.
        let refused = git_cmd(
            &repo,
            &["-c", &version, "fetch", "--shallow-since=2000-01-01"],
        )
        .await;
        assert!(!refused.status.success());
        let stderr = String::from_utf8_lossy(&refused.stderr);
        let expected = match proto {
            "1" => "Server does not support --shallow-since",
            _ => "remote error: deepen-since is not supported",
        };
        assert!(stderr.contains(expected), "{stderr}");
    }

    // Full clones: the first builds the snapshot of the view, the others are
    // served from it. Their packs use deltas. (Small packs are kept, not
    // unpacked into loose objects, so the pack can be inspected.)
    for (proto, dir) in [("2", "full-v2"), ("1", "full-v1"), ("2", "full-v2-again")] {
        let version = format!("protocol.version={proto}");
        run_git(
            tmp.path(),
            &[
                "-c",
                &version,
                "-c",
                "transfer.unpackLimit=1",
                "clone",
                "--bare",
                &url,
                dir,
            ],
        )
        .await;
        let repo = tmp.path().join(dir);
        run_git(&repo, &["fsck", "--full", "--strict"]).await;
        let pack = std::fs::read_dir(repo.join("objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "idx"))
            .unwrap();
        let stats = run_git(&repo, &["verify-pack", "-s", pack.to_str().unwrap()]).await;
        assert!(stats.contains("chain length = 4: 1 object"), "{stats}");
    }

    // After a push, a new clone sees it (the snapshot of the old view is not
    // reused), and an incremental fetch gets a thin pack.
    history.push(&app, "alice/history", 5, 7).await;
    let head = hex::encode(history.commits.last().unwrap());
    run_git(tmp.path(), &["clone", "--bare", &url, "after-push"]).await;
    let repo = tmp.path().join("after-push");
    assert_eq!(run_git(&repo, &["rev-parse", "main"]).await.trim(), head);
    for dir in ["full-v2", "full-v1"] {
        let repo = tmp.path().join(dir);
        run_git(&repo, &["fetch", "origin", "+refs/heads/*:refs/heads/*"]).await;
        assert_eq!(run_git(&repo, &["rev-parse", "main"]).await.trim(), head);
        run_git(&repo, &["fsck", "--full", "--strict"]).await;
    }

    server_handle.abort();
}

/// A real `git` without credentials gets `401` with a Basic challenge, and with an API token as
/// the password in the URL (sent after the challenge, as with a credential helper) lists the refs.
#[tokio::test]
async fn git_authenticates_with_an_api_token_as_basic_password() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, "alice/demo", "main").await;
    let mut pack = PackBuilder::new();
    let file = pack.put(ObjectKind::File, b"hello\n");
    let tree = pack.put(ObjectKind::Tree, &raw_tree(&[("100644", "a.txt", &file)]));
    let commit = pack.put(ObjectKind::Commit, &commit_body(&tree, &ROOT, "", "one\n"));
    push_inline(
        &app,
        "alice/demo",
        pack.finish(),
        vec![ref_update("main", None, Some(&commit))],
        vec![],
    )
    .await;
    let bob = super::user_with_token(&state, "bob", false).await;

    let (base, server) = spawn_server(app).await;
    let dir = tempfile::tempdir().unwrap();
    // The test router authenticates header-less requests as its default caller; this header
    // makes them anonymous, as a real server sees them.
    let anonymous = format!("http.extraHeader={}: 1", super::ANONYMOUS);
    let host = base.strip_prefix("http://").unwrap();
    let output = git_cmd(
        dir.path(),
        &["-c", &anonymous, "ls-remote", &format!("{base}/alice/demo.git")],
    )
    .await;
    assert!(!output.status.success());
    let authenticated = format!("http://git:{}@{host}/alice/demo.git", bob.token);
    let refs = run_git(dir.path(), &["-c", &anonymous, "ls-remote", &authenticated]).await;
    assert!(
        refs.contains(&format!("{}\trefs/heads/main", hex::encode(&commit))),
        "{refs}"
    );
    let wrong = format!("http://git:wrong@{host}/alice/demo.git");
    let output = git_cmd(dir.path(), &["-c", &anonymous, "ls-remote", &wrong]).await;
    assert!(!output.status.success());
    server.abort();
}
