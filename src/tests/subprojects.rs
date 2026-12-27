//! Subprojects (`owner/name+slug`): both spellings of the `+` on every route, the links that the
//! server and the web client build, the requests that may not create or move one, the lists that
//! leave them out, and their life with the parent: no subproject is ever without one, also after a
//! stop between a storage write and its rows.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::{TimeDelta, Utc};
use prost::Message as _;
use sea_orm::{
    ActiveModelTrait as _, ActiveValue::Set, ActiveValue::Unchanged, ConnectionTrait as _,
    EntityTrait as _, QueryOrder as _,
};
use shelter_proto::http::split_subproject_path;
use shelter_proto::pb;
use treat::assets::sqlx;
use treat::axum::Router;
use treat::axum::http::StatusCode;
use treat::extract::{Extract, FromTreatRequest as _};
use treat::form::{ActionError, ValidatedForm};

use super::auth::signed_in_leah;
use super::objects::{git_commit, git_format};
use super::proposals_merge::{eventually, wait_at};
use super::{
    TestStore, call, call_err, create_project, delete_project, project_row, project_uri, push_pack,
    rest, send, set_owner, update, user_with_token, view,
};
use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::{project, project_collaborator, user};
use crate::server::enums::ProjectRole;
use crate::server::error::ApiResult;
use crate::server::profiles::{ProfileSection, user_profile};
use crate::server::project::{Limits, Project, STORAGE_VERSION};
use crate::server::projects::{self, all_projects, hooks::BEFORE_ROWS};
use crate::server::proposals::rows::project_id;
use crate::server::settings::{self, ProjectDeletionForm};
use crate::server::settings_deletion::{DELETION_DELAY, delete_due};
use crate::server::storage::{
    CloneKind, Listing, ProjectId as StorageProjectId, ProjectPath, Storage, now_millis,
};
use crate::server::subprojects;
use crate::server::typeid::{ProjectCollaboratorId, ProjectId};

const PARENT: &str = "nea/shelter";
const WIKI: &str = "nea/shelter+wiki";

fn path(path: &str) -> ProjectPath {
    ProjectPath::parse(path).unwrap()
}

async fn server() -> (TestStore, AppState, Router) {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    (store, state, app)
}

async fn restart(store: &TestStore) -> AppState {
    store.state(Limits::default()).await
}

async fn load(state: &AppState, project: &str) -> Arc<Project> {
    state.registry.get(&path(project)).await.unwrap()
}

/// Creates the wiki of the project at `parent`.
pub(super) async fn create_wiki(state: &AppState, parent: &str) -> Arc<Project> {
    let parent = load(state, parent).await;
    subprojects::create(state, &parent, "wiki").await.unwrap()
}

/// Creates an empty project at `path` in storage only, as a stop right after the storage write
/// of a creation leaves it.
async fn insert_stored(storage: &Storage, project: &str, id: [u8; 16]) -> ApiResult<bool> {
    let config = pb::ProjectConfig {
        storage_version: STORAGE_VERSION,
        project_id: Bytes::copy_from_slice(&id),
        object_format: Some(git_format()),
        default_bookmark: "main".into(),
        ..Default::default()
    };
    let op = pb::StoredOperation {
        view: Some(pb::View::default()),
        ..Default::default()
    };
    storage.create_project(&path(project), &config, &op).await
}

/// Every stored project: its path, ID, and latest operation.
async fn stored(state: &AppState) -> Vec<(String, ProjectId, u64)> {
    let projects = state
        .registry
        .storage()
        .list_projects(Listing::WithSubprojects, "", "", 1000)
        .await
        .unwrap();
    projects
        .into_iter()
        .map(|(path, config, seq)| {
            let id = StorageProjectId::from_bytes(&config.project_id).unwrap();
            (path.to_string(), ProjectId::from_uuid(id.uuid()), seq)
        })
        .collect()
}

async fn rows(state: &AppState) -> Vec<project::Model> {
    project::Entity::find()
        .order_by_asc(project::Column::Path)
        .all(&state.db)
        .await
        .unwrap()
}

/// The rows, by path. Asserts that each subproject has its parent, in storage and in `projects`,
/// where `parent_id` names the project of the parent path, and that both hold the same projects
/// at the same operation.
async fn families(state: &AppState) -> Vec<project::Model> {
    let stored = stored(state).await;
    let ids: BTreeMap<&str, &ProjectId> = stored
        .iter()
        .map(|(path, id, _)| (path.as_str(), id))
        .collect();
    let rows = rows(state).await;
    for row in &rows {
        let parent = split_subproject_path(&row.path).map(|(parent, _)| {
            ids.get(parent)
                .unwrap_or_else(|| panic!("{} has no parent", row.path))
        });
        assert_eq!(row.parent_id.as_ref(), parent.copied(), "{}", row.path);
    }
    let mut mirrored: Vec<_> = rows
        .iter()
        .map(|row| (row.path.clone(), row.id.clone(), row.op_seq as u64))
        .collect();
    let mut stored = stored;
    mirrored.sort_by(|a, b| a.0.cmp(&b.0));
    stored.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(mirrored, stored);
    rows
}

fn paths(rows: &[project::Model]) -> Vec<&str> {
    rows.iter().map(|row| row.path.as_str()).collect()
}

/// Asserts that nothing is left of the deleted project `id` in storage or on the local disk.
async fn assert_gone(store: &TestStore, id: StorageProjectId) {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT m.name FROM sqlite_schema m JOIN pragma_foreign_key_list(m.name) f \
         WHERE m.type = 'table' AND f.\"table\" = 'shelter_projects'",
    )
    .fetch_all(store.storage.pool())
    .await
    .unwrap();
    assert!(tables.len() >= 8, "{tables:?}");
    for table in tables
        .iter()
        .map(String::as_str)
        .chain(["shelter_projects"])
    {
        let sql = format!("SELECT count(*) FROM {table} WHERE project_id = ?");
        let left: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(id.as_bytes())
            .fetch_one(store.storage.pool())
            .await
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
    assert!(!store.storage.jj_dir(id).exists());
}

async fn patch(app: &Router, project: &str, request: pb::UpdateProjectRequest) {
    let (status, body) = call(app, "PATCH", &project_uri(project), request.encode_to_vec()).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
}

async fn move_to(app: &Router, project: &str, to: &str) {
    let request = pb::UpdateProjectRequest {
        path: Some(to.into()),
        ..Default::default()
    };
    patch(app, project, request).await;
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
    let (status, error) = call_err(app, "PATCH", &project_uri(from), request.encode_to_vec()).await;
    (status, error.code, error.message)
}

#[tokio::test]
async fn both_spellings_of_the_plus_reach_the_subproject() {
    let (_store, state, app) = server().await;
    let nea = user_with_token(&state, "nea", false).await;
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;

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
pub(super) fn run_project_route(script: &str) -> serde_json::Value {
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
    let (_store, state, app) = server().await;
    let nea = user_with_token(&state, "nea", false).await;
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;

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
    let (overview, proposal) = (overview.as_str(), proposal.as_str());
    assert_eq!(overview, "/nea/shelter%2Bwiki");

    let links = run_project_route(
        r#"
        const path = "nea/shelter+wiki";
        const overview = route.projectHref(path);
        const [owner, project] = overview.slice(1).split("/").map(decodeURIComponent);
        print({
          overview,
          proposal: route.projectHref(path, "/proposals/[number]", { number: 7 }),
          pages: [path, "nea/shelter"].flatMap((path) => [
            route.proposalHref(path, 7),
            route.proposalHref(path, 7, "files"),
          ]),
          cache: route.projectCacheHref(path),
          path: route.projectPath({ owner, project }),
        });
        "#,
    );
    assert_eq!(links["overview"], overview);
    assert_eq!(links["proposal"], proposal);
    // The page of a proposal has the parent's URL.
    let pages = ["/nea/shelter/proposals/7", "/nea/shelter/proposals/7/files"];
    assert_eq!(links["pages"], serde_json::json!([pages, pages].concat()));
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
    for path in [
        WIKI,
        "nea/shelter%2Bwiki",
        "nea/shelter+docs",
        "nea/none+wiki",
    ] {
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
    let stored = store
        .storage
        .list_projects(Listing::WithSubprojects, "", "", 10)
        .await;
    assert_eq!(stored.unwrap().len(), 1);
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
        assert!(
            message.contains("a subproject path of nea/shelter"),
            "{message}"
        );
    }
    assert_eq!(info(&app, PARENT).await, parent);
    assert_eq!(info(&app, "nea/tools").await, tools);
}

#[tokio::test]
async fn a_subproject_cannot_move_by_itself() {
    let (_store, state, app) = server().await;
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;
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
    assert_eq!(
        (edited.path.as_str(), edited.description.as_str()),
        (WIKI, "docs")
    );
}

#[tokio::test]
async fn create_makes_a_subproject_that_belongs_to_its_parent() {
    let (store, state, app) = server().await;
    create_project(&app, PARENT).await;
    let parent = load(&state, PARENT).await;
    let wiki = subprojects::create(&state, &parent, "wiki").await.unwrap();
    assert_eq!(wiki.key.as_str(), WIKI);
    assert_eq!(wiki.format(), parent.format());

    let created = families(&state).await;
    assert_eq!(paths(&created), [PARENT, WIKI]);
    assert_eq!(created[1].owner_id, None);
    // Only the parent's own info names it.
    assert_eq!(info(&app, PARENT).await.subprojects, [WIKI]);
    create_project(&app, "nea/shelter-tools").await;
    for project in ["nea/shelter-tools", WIKI] {
        assert!(
            info(&app, project).await.subprojects.is_empty(),
            "{project}"
        );
    }
    delete_project(&state, "nea/shelter-tools").await;

    for (parent, slug, code) in [
        (&parent, "wiki", "project_exists"),
        (&parent, "docs", "unknown_subproject_kind"),
        (&parent, "Wiki", "unknown_subproject_kind"),
        (&wiki, "wiki", "bad_project_path"),
    ] {
        let refused = subprojects::create(&state, parent, slug)
            .await
            .err()
            .unwrap();
        assert_eq!(refused.code, code, "{slug} of {}", parent.key);
    }
    assert_eq!(families(&state).await, created);
    assert_eq!(families(&restart(&store).await).await, created);
}

#[tokio::test]
async fn create_needs_the_parent_that_the_caller_loaded() {
    let (_store, state, app) = server().await;
    create_project(&app, PARENT).await;
    let parent = load(&state, PARENT).await;

    move_to(&app, PARENT, "nea/moved").await;
    let refused = subprojects::create(&state, &parent, "wiki")
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code, "project_not_found");
    // Another project at the old path is not the parent either.
    create_project(&app, PARENT).await;
    let refused = subprojects::create(&state, &parent, "wiki")
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code, "project_id_mismatch");
    assert_eq!(paths(&families(&state).await), ["nea/moved", PARENT]);
}

/// A client that goes away after storage committed, and before the rows. `wait_at` stops the
/// change there; the same holds for an ordinary project.
#[tokio::test]
async fn a_dropped_request_still_writes_the_rows() {
    // The paths are this test's own, as the hook is per path.
    const PARENT: &str = "nea/dropped";
    const WIKI: &str = "nea/dropped+wiki";
    const MOVED: &str = "nea/dropped-away";
    let (store, state, app) = server().await;
    let nea = user_with_token(&state, "nea", false).await;
    let request = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        ..Default::default()
    };
    let written = async |expected: &[&str]| {
        eventually(async || paths(&rows(&state).await) == expected).await;
        assert_eq!(paths(&families(&state).await), expected);
    };

    let project = path(PARENT);
    let creation = projects::create(&state, &project, request, &nea.id);
    wait_at(&BEFORE_ROWS, PARENT, || ()).cut(creation).await;
    written(&[PARENT]).await;
    let parent = load(&state, PARENT).await;
    let creation = subprojects::create(&state, &parent, "wiki");
    wait_at(&BEFORE_ROWS, WIKI, || ()).cut(creation).await;
    written(&[PARENT, WIKI]).await;

    let moving = move_to(&app, PARENT, MOVED);
    wait_at(&BEFORE_ROWS, MOVED, || ()).cut(moving).await;
    written(&[MOVED, "nea/dropped-away+wiki"]).await;
    move_to(&app, MOVED, PARENT).await;

    let deletion = delete_project(&state, WIKI);
    wait_at(&BEFORE_ROWS, WIKI, || ()).cut(deletion).await;
    written(&[PARENT]).await;
    create_wiki(&state, PARENT).await;
    let due = now_millis();
    store
        .storage
        .schedule_deletion(parent.id, due - 1, None)
        .await
        .unwrap();
    wait_at(&BEFORE_ROWS, PARENT, || ())
        .cut(delete_due(&state, due))
        .await;
    written(&[]).await;
}

/// Without its row, a subproject isn't created at all, and its path stays free.
#[tokio::test]
async fn a_wiki_whose_row_fails_is_undone_and_can_be_created_again() {
    let (store, state, app) = server().await;
    create_project(&app, PARENT).await;
    let parent = load(&state, PARENT).await;
    let before = families(&state).await;
    let fail =
        "CREATE TRIGGER no_rows BEFORE INSERT ON projects BEGIN SELECT RAISE(ABORT, 'no'); END";
    state.db.execute_unprepared(fail).await.unwrap();
    for _ in 0..2 {
        let failed = subprojects::create(&state, &parent, "wiki")
            .await
            .err()
            .unwrap();
        assert_eq!(failed.code, "internal");
        assert_eq!(families(&state).await, before);
    }
    state
        .db
        .execute_unprepared("DROP TRIGGER no_rows")
        .await
        .unwrap();
    create_wiki(&state, PARENT).await;
    let created = families(&state).await;
    assert_eq!(paths(&created), [PARENT, WIKI]);
    assert_eq!(families(&restart(&store).await).await, created);
}

/// Another process deletes the parent after the creation has read it, and before it writes.
#[tokio::test]
async fn a_parent_deleted_during_a_creation_leaves_no_subproject() {
    let (store, state, app) = server().await;
    create_project(&app, PARENT).await;
    let parent = load(&state, PARENT).await;

    // This transaction has the write lock, so the creation reads the parent, then waits.
    let mut deletion = store
        .storage
        .pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    let creation = subprojects::create(&state, &parent, "wiki");
    tokio::pin!(creation);
    let waiting = tokio::time::timeout(Duration::from_millis(300), &mut creation).await;
    assert!(
        waiting.is_err(),
        "the creation did not wait for the write lock"
    );
    for table in ["shelter_operations", "shelter_projects"] {
        let sql = format!("DELETE FROM {table} WHERE project_id = ?");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(parent.id.as_bytes())
            .execute(&mut *deletion)
            .await
            .unwrap();
    }
    deletion.commit().await.unwrap();

    assert_eq!(creation.await.err().unwrap().code, "project_not_found");
    assert!(stored(&state).await.is_empty());
    assert!(families(&restart(&store).await).await.is_empty());
}

/// Two server processes on one store, whose registries don't order each other's writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creations_and_deletions_in_a_race_leave_no_subproject() {
    let (store, creating, _) = server().await;
    let deleting = restart(&store).await;
    let app = super::router(deleting.clone());
    for round in 0..10 {
        let project = format!("nea/p{round}");
        create_project(&app, &project).await;
        let parent = load(&creating, &project).await;
        let creation = tokio::spawn({
            let creating = creating.clone();
            async move {
                subprojects::create(&creating, &parent, "wiki")
                    .await
                    .is_ok()
            }
        });
        delete_project(&deleting, &project).await;
        creation.await.unwrap();
        assert!(families(&deleting).await.is_empty(), "round {round}");
    }
}

#[tokio::test]
async fn a_move_takes_the_wiki_along() {
    let (store, state, app) = server().await;
    create_project(&app, PARENT).await;
    // Its path starts with the parent's, but it is no subproject.
    create_project(&app, "nea/shelter-tools").await;
    let wiki = create_wiki(&state, PARENT).await;
    let (pack, commit) = git_commit("first", &[], &[("README.md", b"# Wiki\n", None)]);
    push_pack(&app, WIKI, pack, vec![update("main", None, Some(&commit))]).await;

    // An edit is no move: it leaves the wiki as it is.
    let edit = pb::UpdateProjectRequest {
        description: Some("a forge".into()),
        ..Default::default()
    };
    patch(&app, PARENT, edit).await;
    assert_eq!(info(&app, WIKI).await.op_seq, 1);

    move_to(&app, PARENT, "acme/kit").await;
    let moved = info(&app, "acme/kit+wiki").await;
    assert_eq!(&moved.project_id[..], wiki.id.as_bytes());
    assert_eq!((moved.op_seq, moved.description.as_str()), (2, ""));
    assert_eq!(view(&app, "acme/kit+wiki").await.bookmarks.len(), 1);
    let op = store.storage.latest_op(wiki.id).await.unwrap().unwrap();
    assert_eq!(op.description, "move project from nea/shelter+wiki");
    for gone in [PARENT, WIKI] {
        let loaded = state.registry.get(&path(gone)).await;
        assert_eq!(loaded.err().unwrap().code, "project_not_found", "{gone}");
        let (status, error) = call_err(&app, "GET", &project_uri(gone), Vec::new()).await;
        assert_eq!(
            (status, error.code.as_str()),
            (StatusCode::NOT_FOUND, "project_not_found"),
            "{gone}"
        );
    }
    // A request that loaded the wiki before the move can't write to the old path.
    assert_eq!(wiki.refresh().await.unwrap_err().code, "project_not_found");

    let after = families(&state).await;
    assert_eq!(
        paths(&after),
        ["acme/kit", "acme/kit+wiki", "nea/shelter-tools"]
    );
    assert_eq!(after[1].name, "kit+wiki");
    assert_eq!(families(&restart(&store).await).await, after);
}

/// Two server processes on one store: the second one has loaded the wiki that the first one
/// replaces.
#[tokio::test]
async fn a_replaced_project_is_loaded_again() {
    let (store, state, app) = server().await;
    let second = restart(&store).await;
    let second_app = super::router(second.clone());
    create_project(&app, PARENT).await;
    let old = create_wiki(&state, PARENT).await.id;
    assert_eq!(load(&second, WIKI).await.id, old);

    delete_project(&state, WIKI).await;
    let gone = second.registry.get(&path(WIKI)).await.err().unwrap();
    assert_eq!(gone.code, "project_not_found");
    let new = create_wiki(&state, PARENT).await.id;
    assert_ne!(new, old);
    assert_eq!(
        &info(&second_app, WIKI).await.project_id[..],
        new.as_bytes()
    );
    let (pack, commit) = git_commit("first", &[], &[("README.md", b"# Wiki\n", None)]);
    push_pack(
        &second_app,
        WIKI,
        pack,
        vec![update("main", None, Some(&commit))],
    )
    .await;
    assert_eq!(view(&app, WIKI).await.bookmarks.len(), 1);
}

#[tokio::test]
async fn a_move_onto_a_taken_path_moves_nothing() {
    let (store, state, app) = server().await;
    for project in [PARENT, "nea/tools"] {
        create_project(&app, project).await;
        create_wiki(&state, project).await;
    }

    let before = families(&state).await;
    let (status, code, message) = move_err(&app, PARENT, "nea/tools").await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::CONFLICT, "project_exists")
    );
    assert!(message.contains("project nea/tools already"), "{message}");
    assert_eq!(families(&state).await, before);
    assert_eq!(families(&restart(&store).await).await, before);

    // Only the wiki's new path is taken. No request leads there: a wiki needs its parent.
    let tools_wiki = load(&state, "nea/tools+wiki").await.id;
    sqlx::query(
        "UPDATE shelter_projects SET path = 'nea/free+wiki', \
           sort_key = 'nea' || char(1) || 'free+wiki' WHERE project_id = ?",
    )
    .bind(tools_wiki.as_bytes())
    .execute(store.storage.pool())
    .await
    .unwrap();
    let before = (stored(&state).await, rows(&state).await);
    let (status, code, message) = move_err(&app, PARENT, "nea/free").await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::CONFLICT, "project_exists")
    );
    assert!(
        message.contains("project nea/free+wiki already"),
        "{message}"
    );
    assert_eq!((stored(&state).await, rows(&state).await), before);
    assert_eq!(info(&app, PARENT).await.op_seq, 0);

    store.storage.delete_project(tools_wiki).await.unwrap();
    let restarted = families(&restart(&store).await).await;
    assert_eq!(paths(&restarted), [PARENT, WIKI, "nea/tools"]);
}

#[tokio::test]
async fn deleting_the_parent_deletes_everything_of_the_wiki() {
    let (store, state, app) = server().await;
    for project in [PARENT, "nea/shelter-tools"] {
        create_project(&app, project).await;
        create_wiki(&state, project).await;
    }
    let (parent, wiki) = (load(&state, PARENT).await.id, load(&state, WIKI).await.id);
    let (pack, commit) = git_commit("first", &[], &[("README.md", b"# Wiki\n", None)]);
    push_pack(&app, WIKI, pack, vec![update("main", None, Some(&commit))]).await;
    let storage = &store.storage;
    let pack = store.pack_ids(wiki).await.remove(0);
    let body = Bytes::from_static(b"snapshot");
    let clone = storage
        .put_clone(wiki, CloneKind::Git, Some("view"), &body[..])
        .await
        .unwrap();
    let archive = storage.put_archive(wiki, b"archive").await.unwrap();
    storage
        .schedule_deletion(wiki, now_millis() + 1_000_000, None)
        .await
        .unwrap();
    for project in [PARENT, WIKI] {
        state.registry.snapshot(&path(project)).await.unwrap();
    }
    assert!(storage.jj_dir(parent).exists() && storage.jj_dir(wiki).exists());

    delete_project(&state, PARENT).await;
    for id in [parent, wiki] {
        assert_gone(&store, id).await;
    }
    // No reference keeps the bytes of the wiki's assets.
    assert!(
        storage
            .read_pack(wiki, &pack, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(storage.read_clone(wiki, &clone).await.unwrap().is_none());
    assert!(
        storage
            .read_archive(wiki, &archive)
            .await
            .unwrap()
            .is_none()
    );
    let (status, error) = call_err(&app, "GET", &project_uri(WIKI), Vec::new()).await;
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::NOT_FOUND, "project_not_found")
    );

    let left = families(&state).await;
    assert_eq!(
        paths(&left),
        ["nea/shelter-tools", "nea/shelter-tools+wiki"]
    );
    assert_eq!(families(&restart(&store).await).await, left);
}

/// The schedule of a wiki, or a cancelled one, never keeps it past the deletion of its parent.
#[tokio::test]
async fn a_scheduled_deletion_of_the_parent_takes_the_wiki_along() {
    let (store, state, app) = server().await;
    let storage = &store.storage;
    let now = now_millis();
    let later = now + 1_000_000;
    for (case, own) in [
        ("none", None),
        ("later", Some(later)),
        ("due", Some(now - 2)),
        ("cancelled", None),
    ] {
        let parent = format!("nea/{case}");
        create_project(&app, &parent).await;
        let wiki = create_wiki(&state, &parent).await.id;
        let parent = load(&state, &parent).await.id;
        storage
            .schedule_deletion(parent, now - 1, None)
            .await
            .unwrap();
        if let Some(at) = own {
            storage.schedule_deletion(wiki, at, None).await.unwrap();
        }
        if case == "cancelled" {
            storage
                .schedule_deletion(wiki, now - 2, None)
                .await
                .unwrap();
            storage.cancel_deletion(wiki).await.unwrap();
        }
        let deleted = delete_due(&state, now).await.unwrap();
        assert_eq!(deleted.len(), 2, "{case}: {deleted:?}");
        for id in [parent, wiki] {
            assert_gone(&store, id).await;
        }
        assert!(families(&state).await.is_empty(), "{case}");
        assert!(families(&restart(&store).await).await.is_empty(), "{case}");
    }

    // A cancelled deletion of the parent keeps both.
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;
    let kept = families(&state).await;
    let parent = load(&state, PARENT).await.id;
    storage
        .schedule_deletion(parent, now - 1, None)
        .await
        .unwrap();
    storage.cancel_deletion(parent).await.unwrap();
    assert_eq!(delete_due(&state, now).await.unwrap(), []);
    assert_eq!(families(&state).await, kept);
    assert_eq!(families(&restart(&store).await).await, kept);
}

#[tokio::test]
async fn a_maintainer_of_the_parent_can_delete_the_wiki_by_itself() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_leah(&store).await;
    let app = super::router(state.clone());
    user::ActiveModel {
        id: Unchanged(leah.id.clone()),
        is_admin: Set(false),
        ..Default::default()
    }
    .update(&state.db)
    .await
    .unwrap();
    create_project(&app, PARENT).await;
    let wiki = create_wiki(&state, PARENT).await;
    let storage = &store.storage;

    let submit = async |cancel: bool| {
        let form = ProjectDeletionForm {
            path: WIKI.into(),
            project_id: project_id(&wiki).into_string(),
            confirmation: WIKI.into(),
            cancel,
        };
        let form = ValidatedForm::validate(form, &state, &context)
            .await
            .unwrap();
        let viewer = SignedIn::from_treat_request(&context, &state)
            .await
            .unwrap();
        // A redirect back to the settings is an error value too.
        settings::change_project_deletion(&state, Extract::for_test(viewer), form)
            .await
            .unwrap_err()
    };
    // Not `ActiveModel::insert`, which refuses a collaborator of the wiki.
    let collaborate = async |project: &Project| {
        project_collaborator::Entity::insert(project_collaborator::ActiveModel {
            id: Set(ProjectCollaboratorId::new()),
            project_id: Set(project_id(project)),
            user_id: Set(leah.id.clone()),
            role: Set(ProjectRole::Maintainer),
            pending_invite: Set(false),
            created_at: Set(Utc::now()),
        })
        .exec(&state.db)
        .await
        .unwrap();
    };

    // The roles are the parent's: one in the wiki itself doesn't count.
    collaborate(&wiki).await;
    let ActionError::Error(refused) = submit(false).await else {
        panic!("expected an error");
    };
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(storage.deletion_at(wiki.id).await.unwrap(), None);

    collaborate(&*load(&state, PARENT).await).await;
    submit(false).await;
    let due = storage.deletion_at(wiki.id).await.unwrap().unwrap();
    let delay = TimeDelta::milliseconds(due - now_millis());
    assert!((DELETION_DELAY - delay).num_seconds().abs() < 60, "{delay}");
    let before = families(&state).await;
    assert_eq!(delete_due(&state, due - 1).await.unwrap(), []);
    submit(true).await;
    assert_eq!(delete_due(&state, due).await.unwrap(), []);
    assert_eq!(families(&restart(&store).await).await, before);

    submit(false).await;
    let due = storage.deletion_at(wiki.id).await.unwrap().unwrap();
    let deleted = delete_due(&state, due).await.unwrap();
    assert_eq!(deleted, [(wiki.id, path(WIKI))]);
    assert_gone(&store, wiki.id).await;
    let left = families(&state).await;
    assert_eq!(paths(&left), [PARENT]);
    assert_eq!(families(&restart(&store).await).await, left);
}

#[tokio::test]
async fn reconcile_adds_the_missing_rows_of_a_creation() {
    let (store, state, app) = server().await;
    create_project(&app, PARENT).await;
    assert!(insert_stored(&store.storage, WIKI, [7; 16]).await.unwrap());
    assert_eq!(paths(&rows(&state).await), [PARENT]);
    assert_eq!(
        paths(&families(&restart(&store).await).await),
        [PARENT, WIKI]
    );

    // Without the parent's row either.
    for (project, id) in [("nea/tools", [8; 16]), ("nea/tools+wiki", [9; 16])] {
        assert!(insert_stored(&store.storage, project, id).await.unwrap());
    }
    let restarted = families(&restart(&store).await).await;
    assert_eq!(
        paths(&restarted),
        [PARENT, WIKI, "nea/tools", "nea/tools+wiki"]
    );

    // The storage write itself refuses a subproject without its parent.
    let refused = insert_stored(&store.storage, "nea/none+wiki", [10; 16]).await;
    assert_eq!(refused.unwrap_err().code, "project_not_found");
}

#[tokio::test]
async fn reconcile_finishes_a_move() {
    let (store, state, app) = server().await;
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;
    // What only the row has must survive.
    let mut row = project_row(&state, WIKI).await;
    row.trunk_merge_approvals_required = Set(5);
    row.update(&state.db).await.unwrap();

    let parent = load(&state, PARENT).await;
    let updated = store
        .storage
        .update_project(parent.id, &path("acme/kit"), &parent.config)
        .await
        .unwrap();
    assert_eq!(updated.len(), 2);
    assert_eq!(paths(&rows(&state).await), [PARENT, WIKI]);
    let restarted = families(&restart(&store).await).await;
    assert_eq!(paths(&restarted), ["acme/kit", "acme/kit+wiki"]);
    assert_eq!(restarted[1].trunk_merge_approvals_required, 5);
}

#[tokio::test]
async fn reconcile_finishes_a_deletion() {
    let (store, state, app) = server().await;
    let storage = &store.storage;
    for project in ["nea/a", "nea/b", "nea/c"] {
        create_project(&app, project).await;
        create_wiki(&state, project).await;
    }
    let a = load(&state, "nea/a").await.id;
    assert_eq!(storage.delete_project(a).await.unwrap().len(), 2);
    let b = load(&state, "nea/b").await.id;
    storage
        .schedule_deletion(b, now_millis() - 1, None)
        .await
        .unwrap();
    assert_eq!(storage.delete_due(b, now_millis()).await.unwrap().len(), 2);
    let c_wiki = load(&state, "nea/c+wiki").await.id;
    assert_eq!(storage.delete_project(c_wiki).await.unwrap().len(), 1);

    assert_eq!(rows(&state).await.len(), 6);
    assert_eq!(paths(&families(&restart(&store).await).await), ["nea/c"]);
}

#[tokio::test]
async fn reconcile_corrects_a_wrong_parent() {
    let (store, state, app) = server().await;
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;
    let tools = super::storage_id(&create_project(&app, "nea/tools").await);
    let right = families(&state).await;
    let set_parent = async |parent: Option<ProjectId>| {
        let mut row = project_row(&state, WIKI).await;
        row.parent_id = Set(parent);
        row.update(&state.db).await.unwrap();
    };
    for wrong in [None, Some(right[2].id.clone())] {
        set_parent(wrong).await;
        assert_eq!(families(&restart(&store).await).await, right);
    }

    // The deletion of the wrong parent doesn't take the wiki's row, and what hangs on it, along.
    set_parent(Some(right[2].id.clone())).await;
    store.storage.delete_project(tools).await.unwrap();
    assert_eq!(families(&restart(&store).await).await, right[..2]);
}

/// Rows that missed a deletion hold the paths of a family that was created again since.
#[tokio::test]
async fn reconcile_replaces_the_rows_of_an_earlier_family() {
    let (store, state, app) = server().await;
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;
    let old = families(&state).await;
    let parent = load(&state, PARENT).await.id;
    store.storage.delete_project(parent).await.unwrap();
    for (project, id) in [(PARENT, [8; 16]), (WIKI, [9; 16])] {
        assert!(insert_stored(&store.storage, project, id).await.unwrap());
    }
    let new = families(&restart(&store).await).await;
    assert_eq!(paths(&new), [PARENT, WIKI]);
    assert!(new.iter().all(|row| old.iter().all(|old| old.id != row.id)));
}

/// Only an older server, which moves a parent alone, leaves such a subproject. The server still
/// starts, lists no project for it, and keeps the row it has.
#[tokio::test]
async fn reconcile_leaves_a_stored_subproject_without_a_parent_alone() {
    let (store, state, app) = server().await;
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;
    let before = families(&state).await;
    sqlx::query(
        "UPDATE shelter_projects SET path = 'nea/moved', sort_key = 'nea' || char(1) || 'moved' \
         WHERE path = 'nea/shelter'",
    )
    .execute(store.storage.pool())
    .await
    .unwrap();
    let after = rows(&restart(&store).await).await;
    assert_eq!(paths(&after), ["nea/moved", WIKI]);
    assert_eq!(after[1], before[1]);

    project::Entity::delete_by_id(before[1].id.clone())
        .exec(&state.db)
        .await
        .unwrap();
    assert_eq!(paths(&rows(&restart(&store).await).await), ["nea/moved"]);
}

/// The `projects` table as the version before `parent_id` created it.
const OLD_PROJECTS: &str = r#"
CREATE TABLE "projects" (
    "id" varchar NOT NULL PRIMARY KEY,
    "owner_id" varchar,
    "path" varchar NOT NULL UNIQUE,
    "name" varchar NOT NULL,
    "description" varchar NOT NULL DEFAULT '',
    "default_bookmark" varchar NOT NULL DEFAULT 'main',
    "trunk_merge_role" varchar NOT NULL,
    "trunk_merge_approvals_required" integer NOT NULL DEFAULT 1,
    "trunk_merge_checks_pass" boolean NOT NULL DEFAULT TRUE,
    "trunk_merge_changes_signed" boolean NOT NULL DEFAULT FALSE,
    "trunk_merge_server_signed" boolean NOT NULL DEFAULT TRUE,
    "trunk_merge_no_conflicts" boolean NOT NULL DEFAULT TRUE,
    "trunk_moved_by_admin_push" boolean NOT NULL DEFAULT TRUE,
    "op_seq" integer NOT NULL DEFAULT 0,
    "proposals_op_seq" integer NOT NULL DEFAULT 0,
    "created_at" timestamp_with_timezone_text NOT NULL,
    "updated_at" timestamp_with_timezone_text NOT NULL,
    FOREIGN KEY ("owner_id") REFERENCES "users" ("id") ON DELETE SET NULL
);
CREATE INDEX "idx-projects-owner_id" ON "projects" ("owner_id");
"#;

#[tokio::test]
async fn an_existing_projects_table_gets_parents_without_a_foreign_key() {
    let store = TestStore::new().await;
    sqlx::raw_sql(OLD_PROJECTS)
        .execute(store.storage.pool())
        .await
        .unwrap();
    assert!(
        insert_stored(&store.storage, PARENT, [8; 16])
            .await
            .unwrap()
    );
    let state = restart(&store).await;
    let keys: Vec<String> =
        sqlx::query_scalar("SELECT \"from\" FROM pragma_foreign_key_list('projects')")
            .fetch_all(store.storage.pool())
            .await
            .unwrap();
    assert_eq!(keys, ["owner_id"]);
    let index: Vec<String> = sqlx::query_scalar(
        "SELECT i.name FROM pragma_index_list('projects') i JOIN pragma_index_info(i.name) c \
         WHERE c.name = 'parent_id'",
    )
    .fetch_all(store.storage.pool())
    .await
    .unwrap();
    assert_eq!(index.len(), 1);

    create_wiki(&state, PARENT).await;
    let created = families(&state).await;
    assert_eq!(paths(&created), [PARENT, WIKI]);
    assert_eq!(families(&restart(&store).await).await, created);
    // No cascade deletes the wiki's row here.
    delete_project(&state, PARENT).await;
    assert!(families(&state).await.is_empty());

    // Nor does a key refuse the row of a wiki whose parent has none.
    assert!(
        insert_stored(&store.storage, PARENT, [9; 16])
            .await
            .unwrap()
    );
    let parent = load(&state, PARENT).await;
    assert!(subprojects::create(&state, &parent, "wiki").await.is_err());
    assert!(rows(&state).await.is_empty());
    assert_eq!(paths(&families(&restart(&store).await).await), [PARENT]);
}

#[tokio::test]
async fn lists_leave_subprojects_out() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_leah(&store).await;
    let app = super::router(state.clone());
    for project in ["nea/a", "nea/b", "nea/c"] {
        create_project(&app, project).await;
        create_wiki(&state, project).await;
    }

    let list = async |query: &str| {
        let uri = format!("/api/shelter/v1/projects?{query}");
        let (status, body) = call(&app, "GET", &uri, Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let list = pb::ProjectList::decode(body).unwrap();
        let listed: Vec<String> = list.projects.into_iter().map(|info| info.path).collect();
        (listed.join(" "), list.next_after)
    };
    // Each page is full while there are more projects, and the last one says so.
    for (query, listed, next_after) in [
        ("limit=1", "nea/a", "nea/a"),
        ("limit=1&after=nea/a", "nea/b", "nea/b"),
        ("limit=1&after=nea/b", "nea/c", ""),
        ("limit=2", "nea/a nea/b", "nea/b"),
        ("limit=3", "nea/a nea/b nea/c", ""),
        ("prefix=nea/b", "nea/b", ""),
        ("prefix=nea/b%2B", "", ""),
    ] {
        let page = (listed.to_owned(), next_after.to_owned());
        assert_eq!(list(query).await, page, "{query}");
    }

    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    let home = all_projects(&state, super::guard(&context, &state).await)
        .await
        .unwrap();
    let home: Vec<_> = home.iter().map(|project| project.path.as_str()).collect();
    assert_eq!(home, ["nea/a", "nea/b", "nea/c"]);

    // A subproject has no owner; even with one, it is no project of a profile.
    for project in ["nea/a", "nea/a+wiki"] {
        set_owner(&state, project, &leah).await;
    }
    let username = leah.username.clone();
    let profile = user_profile(&state, viewer().await, username, ProfileSection::Projects);
    let profile = profile.await.unwrap().unwrap();
    let maintained: Vec<_> = profile
        .projects
        .iter()
        .map(|project| project.path.as_str())
        .collect();
    assert_eq!((profile.project_count, maintained), (1, vec!["nea/a"]));
}
