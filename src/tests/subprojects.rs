//! Subproject paths (`owner/name+slug`): both spellings of the `+` on every route, the links that
//! the server and the web client build, and the requests that may not create or move one.

use std::path::Path;
use std::process::Command;

use bytes::Bytes;
use prost::Message as _;
use shelter_proto::pb;
use treat::axum::Router;
use treat::axum::http::StatusCode;

use super::objects::{git_commit, git_format};
use super::{
    TestStore, call, call_err, create_project, project_uri, push_pack, rest, send, update,
    user_with_token, view,
};
use crate::server::project::{Limits, STORAGE_VERSION};
use crate::server::storage::{ProjectPath, Storage};

const PARENT: &str = "nea/shelter";
const WIKI: &str = "nea/shelter+wiki";

/// Creates the empty subproject at `path` directly in storage: no request can.
pub(super) async fn insert_subproject(storage: &Storage, path: &str) {
    let config = pb::ProjectConfig {
        storage_version: STORAGE_VERSION,
        project_id: Bytes::from_static(&[7; 16]),
        object_format: Some(git_format()),
        default_bookmark: "main".into(),
        ..Default::default()
    };
    let op = pb::StoredOperation {
        view: Some(pb::View::default()),
        ..Default::default()
    };
    let path = ProjectPath::parse(path).unwrap();
    assert!(storage.create_project(&path, &config, &op).await.unwrap());
}

async fn info(app: &Router, path: &str) -> pb::ProjectInfo {
    let (status, body) = call(app, "GET", &project_uri(path), Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body:?}");
    pb::ProjectInfo::decode(body).unwrap()
}

/// The refused move of the project at `from` to `to`: its status, code, and message.
async fn move_err(app: &Router, from: &str, to: &str) -> (StatusCode, String, String) {
    let request = pb::UpdateProjectRequest {
        path: Some(to.into()),
        description: Some("not written".into()),
        ..Default::default()
    };
    let (status, error) =
        call_err(app, "PATCH", &project_uri(from), request.encode_to_vec()).await;
    (status, error.code, error.message)
}

#[tokio::test]
async fn both_spellings_of_the_plus_reach_the_subproject() {
    let store = TestStore::new().await;
    insert_subproject(&store.storage, WIKI).await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let nea = user_with_token(&state, "nea", false).await;
    create_project(&app, PARENT).await;

    let (pack, commit) = git_commit("first", &[], &[("README.md", b"# Wiki\n", None)]);
    push_pack(
        &app,
        "nea/shelter%2Bwiki",
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    assert!(view(&app, PARENT).await.bookmarks.is_empty());

    for path in [WIKI, "nea/shelter%2Bwiki", "nea/shelter%2bwiki"] {
        assert_eq!(info(&app, path).await.path, WIKI, "{path}");
        assert_eq!(view(&app, path).await.bookmarks.len(), 1, "{path}");

        let readme = rest(&app, &nea, "GET", path, "raw/main/README.md", &[], None).await;
        assert_eq!(readme.status, StatusCode::OK, "{path}: {:?}", readme.body);
        assert_eq!(&readme.body[..], b"# Wiki\n", "{path}");

        for suffix in [".git", ""] {
            let uri = format!("/{path}{suffix}/info/refs?service=git-upload-pack");
            let refs = send(&app, "GET", &uri, &[], Bytes::new()).await;
            assert_eq!(refs.status, StatusCode::OK, "{uri}");
            let body = String::from_utf8_lossy(&refs.body);
            assert!(body.contains(&hex::encode(&commit)), "{uri}: {body}");
        }
    }

    // An escape is decoded once, and `+` is no space.
    for path in ["nea/shelter%252Bwiki", "nea/shelter%20wiki"] {
        let (status, error) = call_err(&app, "GET", &project_uri(path), Vec::new()).await;
        assert_eq!(
            (status, error.code.as_str()),
            (StatusCode::BAD_REQUEST, "bad_project_path"),
            "{path}"
        );
        let refs = rest(&app, &nea, "GET", path, "refs", &[], None).await;
        assert_eq!(refs.status, StatusCode::BAD_REQUEST, "{path}");
        let uri = format!("/{path}.git/info/refs?service=git-upload-pack");
        let refs = send(&app, "GET", &uri, &[], Bytes::new()).await;
        assert_eq!(refs.status, StatusCode::NOT_FOUND, "{uri}");
    }
}

/// Runs `script` in Node with the functions of `src/lib/project-route.ts` as `route`, and gives
/// the JSON it passes to `print`. `$routes` is the client runtime's `href`, as in the web build.
fn run_project_route(script: &str) -> serde_json::Value {
    let program = format!(
        r#"
        import {{ registerHooks }} from "node:module";
        import {{ pathToFileURL }} from "node:url";
        const file = (path) => pathToFileURL(path).href;
        registerHooks({{
          resolve: (specifier, context, next) =>
            next(
              specifier === "$routes" ? file("node_modules/@treatjs/client/dist/href.js") : specifier,
              context,
            ),
        }});
        const route = await import(file("src/lib/project-route.ts"));
        const print = (value) => console.log(JSON.stringify(value));
        {script}
        "#
    );
    let output = Command::new("node")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")))
        .args(["--input-type=module", "--eval", &program])
        .output()
        .expect("failed to execute node");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn server_and_client_links_reach_the_subproject() {
    let store = TestStore::new().await;
    insert_subproject(&store.storage, WIKI).await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let nea = user_with_token(&state, "nea", false).await;

    let path = ProjectPath::parse(WIKI).unwrap();
    let overview = treat::href!(
        "/[owner]/[project]",
        owner = path.owner(),
        project = path.name()
    )
    .unwrap();
    let proposal = treat::href!(
        "/[owner]/[project]/proposals/[number]",
        owner = path.owner(),
        project = path.name(),
        number = 7
    )
    .unwrap();
    assert_eq!(overview, "/nea/shelter%2Bwiki");

    let links = run_project_route(
        r#"
        const path = "nea/shelter+wiki";
        const overview = route.projectHref(path);
        const [owner, project] = overview.slice(1).split("/").map(decodeURIComponent);
        print({
          overview,
          proposal: route.projectHref(path, "/proposals/[number]", { number: 7 }),
          cache: route.projectCacheHref(path),
          path: route.projectPath({ owner, project }),
        });
        "#,
    );
    assert_eq!(links["overview"], overview);
    assert_eq!(links["proposal"], proposal);
    assert_eq!(links["path"], WIKI);

    // The links lead back to the project: its address with Git, and its cache with REST.
    let uri = format!("{overview}.git/info/refs?service=git-upload-pack");
    let refs = send(&app, "GET", &uri, &[], Bytes::new()).await;
    assert_eq!(refs.status, StatusCode::OK, "{uri}");
    let cache = links["cache"].as_str().unwrap();
    let reply = super::send_as(&app, "GET", cache, Some(&nea.bearer()), Bytes::new()).await;
    assert_eq!(reply.status, StatusCode::OK, "{cache}");
}

#[tokio::test]
async fn requests_cannot_create_a_subproject() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    create_project(&app, PARENT).await;
    let request = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        ..Default::default()
    }
    .encode_to_vec();

    // Also of an unknown kind, and without a parent.
    for path in [WIKI, "nea/shelter%2Bwiki", "nea/shelter+docs", "nea/none+wiki"] {
        let (status, error) = call_err(&app, "POST", &project_uri(path), request.clone()).await;
        assert_eq!(
            (status, error.code.as_str()),
            (StatusCode::BAD_REQUEST, "bad_project_path"),
            "{path}"
        );
        assert!(error.message.contains("subproject"), "{}", error.message);
        // Nor does a push create one.
        let push = format!("{}/push", project_uri(path));
        let body = pb::PushRequest::default().encode_to_vec();
        let (status, error) = call_err(&app, "POST", &push, body).await;
        assert_eq!(
            (status, error.code.as_str()),
            (StatusCode::NOT_FOUND, "project_not_found"),
            "{path}"
        );
    }
    assert_eq!(store.storage.list_projects("", "", 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn projects_cannot_move_to_a_subproject_path() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    let parent = create_project(&app, PARENT).await;
    let tools = create_project(&app, "nea/tools").await;

    for (from, to) in [
        ("nea/tools", WIKI),
        ("nea/tools", "nea/shelter+docs"),
        (PARENT, WIKI),
    ] {
        let (status, code, message) = move_err(&app, from, to).await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::BAD_REQUEST, "bad_project_path"),
            "{from} to {to}"
        );
        assert!(message.contains("a subproject path of nea/shelter"), "{message}");
    }
    assert_eq!(info(&app, PARENT).await, parent);
    assert_eq!(info(&app, "nea/tools").await, tools);
}

#[tokio::test]
async fn a_subproject_cannot_move_by_itself() {
    let store = TestStore::new().await;
    insert_subproject(&store.storage, WIKI).await;
    let app = store.app(Limits::default()).await;
    let before = info(&app, WIKI).await;

    for to in ["nea/wiki", "nea/tools+wiki", "nea/shelter+docs"] {
        let (status, code, message) = move_err(&app, WIKI, to).await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::BAD_REQUEST, "bad_project_path"),
            "{to}"
        );
        assert!(message.contains("can't be moved by itself"), "{message}");
    }
    assert_eq!(info(&app, WIKI).await, before);

    // Its own path is no move, so an edit that names it still applies.
    let request = pb::UpdateProjectRequest {
        path: Some(WIKI.into()),
        description: Some("docs".into()),
        ..Default::default()
    };
    let uri = project_uri("nea/shelter%2Bwiki");
    let (status, body) = call(&app, "PATCH", &uri, request.encode_to_vec()).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let edited = info(&app, WIKI).await;
    assert_eq!((edited.path.as_str(), edited.description.as_str()), (WIKI, "docs"));
}
