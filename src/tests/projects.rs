//! The SeaORM `projects` table follows creates, pushes, edits, moves and deletes, and reconciles
//! with the records at start.

use prost::Message as _;
use sea_orm::{EntityTrait, QueryOrder};
use shelter_proto::pb;
use treat::axum::Router;
use treat::axum::http::StatusCode;

use super::objects::git_commit;
use super::{TestStore, call, create_project, push_pack, storage_id, temp_project, update};
use crate::AppState;
use crate::server::entities::project;
use crate::server::enums::ProjectVisibility;
use crate::server::project::Limits;
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;

const PATH: &str = "alice/demo";

/// The rows of the table: `(path, description, default_bookmark, op_seq)` by path.
async fn rows(state: &AppState) -> Vec<(String, String, String, i64)> {
    let projects = project::Entity::find()
        .order_by_asc(project::Column::Path)
        .all(&state.db)
        .await
        .unwrap();
    projects
        .into_iter()
        .map(|row| (row.path, row.description, row.default_bookmark, row.op_seq))
        .collect()
}

fn row(
    path: &str,
    description: &str,
    bookmark: &str,
    op_seq: i64,
) -> (String, String, String, i64) {
    (path.into(), description.into(), bookmark.into(), op_seq)
}

/// Pushes a first commit to `main` of `alice/demo`.
async fn push_first(app: &Router) {
    let (pack, commit) = git_commit("first", &[], &[("a.txt", b"a\n", None)]);
    push_pack(app, PATH, pack, vec![update("main", None, Some(&commit))]).await;
}

#[tokio::test]
async fn the_table_follows_creates_and_pushes_and_catches_up_at_start() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    assert!(rows(&state).await.is_empty());

    let project_id = storage_id(&create_project(&app, PATH).await);
    let id = ProjectId::from_uuid(project_id.uuid());
    assert_eq!(rows(&state).await, [row(PATH, "", "main", 0)]);
    let created = project::Entity::find_by_id(id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(created.updated_at, created.created_at);

    push_first(&app).await;
    assert_eq!(rows(&state).await, [row(PATH, "", "main", 1)]);
    let pushed = project::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert!(pushed.updated_at >= created.created_at);

    // A project whose row was never written, as after a crash between
    // its record and its row, appears when the next process starts.
    temp_project(&store.storage, "bob/tools").await;
    assert_eq!(rows(&state).await.len(), 1);
    let restarted = store.state(Limits::default()).await;
    assert_eq!(
        rows(&restarted).await,
        [row(PATH, "", "main", 1), row("bob/tools", "", "", 0)]
    );
}

#[tokio::test]
async fn the_table_follows_edits_moves_and_deletes_and_reconciles_at_start() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let demo = storage_id(&create_project(&app, PATH).await);
    push_first(&app).await;
    let patch = |path: &str, request: pb::UpdateProjectRequest| {
        let app = app.clone();
        let uri = super::project_uri(path);
        async move {
            let (status, body) = call(&app, "PATCH", &uri, request.encode_to_vec()).await;
            assert_eq!(status, StatusCode::OK, "{body:?}");
        }
    };

    patch(
        PATH,
        pb::UpdateProjectRequest {
            description: Some("a demo".into()),
            default_bookmark: Some("trunk".into()),
            ..Default::default()
        },
    )
    .await;
    // The edit is an operation, so the row moves forward with it.
    assert_eq!(rows(&state).await, [row(PATH, "a demo", "trunk", 2)]);

    patch(
        PATH,
        pb::UpdateProjectRequest {
            path: Some("carol/moved".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        rows(&state).await,
        [row("carol/moved", "a demo", "trunk", 3)]
    );
    let demo_id = ProjectId::from_uuid(demo.uuid());
    assert!(
        project::Entity::find_by_id(demo_id)
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );

    super::delete_project(&state, "carol/moved").await;
    assert!(rows(&state).await.is_empty());

    // Records changed behind the table's back, as by a crash between a record and its row: a
    // deleted project and a moved one. The next start reconciles the table.
    let gone = storage_id(&create_project(&app, PATH).await);
    let kept = temp_project(&store.storage, "bob/tools").await;
    let restarted = store.state(Limits::default()).await;
    assert_eq!(
        rows(&restarted).await,
        [row(PATH, "", "main", 0), row("bob/tools", "", "", 0)]
    );
    assert_eq!(store.storage.delete_project(gone).await.unwrap().len(), 1);
    let mut config = store
        .storage
        .project(&ProjectPath::parse("bob/tools").unwrap())
        .await
        .unwrap()
        .unwrap();
    config.description = "tools".into();
    let target = ProjectPath::parse("bob/kit").unwrap();
    let updated = store
        .storage
        .update_project(kept, &target, &config)
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].op.seq, 1);
    assert_eq!(rows(&restarted).await.len(), 2);
    let reconciled = store.state(Limits::default()).await;
    assert_eq!(rows(&reconciled).await, [row("bob/kit", "tools", "", 1)]);
}

/// A stop between the record of a new project and its row must not lock its creator out.
#[tokio::test]
async fn a_project_that_lost_its_row_belongs_to_the_user_it_is_named_after() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let alice = super::user_with_token(&state, "alice", false).await;
    for path in [PATH, "later/demo"] {
        create_project(&app, path).await;
    }
    // This user has the name only now.
    let later = super::insert_user(&state, "later", false).await;
    assert_eq!(
        project::Entity::delete_many()
            .exec(&state.db)
            .await
            .unwrap()
            .rows_affected,
        2
    );

    let restarted = store.state(Limits::default()).await;
    let rows = project::Entity::find()
        .order_by_asc(project::Column::Path)
        .all(&restarted.db)
        .await
        .unwrap();
    let owners: Vec<_> = rows
        .iter()
        .map(|row| (row.path.as_str(), row.owner_id.as_ref()))
        .collect();
    assert_eq!(owners, [(PATH, Some(&alice.id)), ("later/demo", None)]);
    assert!(
        rows.iter()
            .all(|row| row.visibility == ProjectVisibility::Private)
    );
    assert_ne!(rows[1].owner_id.as_ref(), Some(&later.id));
    let app = super::router(restarted);
    let reply = super::rest(&app, &alice, "GET", PATH, "proposals", &[], None).await;
    assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
}

/// Open pages learn that a project moved or is gone, also one without a wiki or linked proposals.
#[tokio::test]
async fn pages_refresh_when_their_project_moves_or_goes() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, PATH).await;
    let stamps = || [PATH, "alice/moved"].map(|path| state.live.stamp(path));
    let before = stamps();
    let request = pb::UpdateProjectRequest {
        path: Some("alice/moved".into()),
        ..Default::default()
    };
    let (status, body) = call(
        &app,
        "PATCH",
        &super::project_uri(PATH),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let moved = stamps();
    assert!(moved[0] > before[0] && moved[1] > before[1]);
    super::delete_project(&state, "alice/moved").await;
    assert!(stamps()[1] > moved[1]);
}
