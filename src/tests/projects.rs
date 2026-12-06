//! The SeaORM `projects` table follows creates, pushes, edits, moves and deletes, and reconciles
//! with the records at start.

use prost::Message as _;
use sea_orm::{EntityTrait, QueryOrder};
use shelter_proto::pb;
use treat::axum::http::StatusCode;

use super::TestStore;
use super::api::call;
use super::prune::Commit;
use super::prune::create;
use super::prune::push;
use super::temp_project;
use crate::AppState;
use crate::server::entities::project;
use crate::server::project::Limits;
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;

/// The rows of the table as the home page reads them: `(path, op_seq)` by path.
async fn rows(state: &AppState) -> Vec<(String, i64)> {
    let projects = project::Entity::find()
        .order_by_asc(project::Column::Path)
        .all(&state.db)
        .await
        .unwrap();
    projects
        .into_iter()
        .map(|row| (row.path, row.op_seq))
        .collect()
}

#[tokio::test]
async fn the_table_follows_creates_and_pushes_and_catches_up_at_start() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    assert!(rows(&state).await.is_empty());

    let project_id = create(&app).await;
    let id = ProjectId::from_uuid(project_id.uuid());
    assert_eq!(rows(&state).await, [("alice/demo".to_owned(), 0)]);
    let created = project::Entity::find_by_id(id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(created.default_bookmark, "main");
    assert_eq!(created.updated_at, created.created_at);

    let (pack, commit) = Commit::new("first").file("a.txt", b"a\n", None).pack();
    push(&app, pack, None, &commit).await;
    assert_eq!(rows(&state).await, [("alice/demo".to_owned(), 1)]);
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
        [("alice/demo".to_owned(), 1), ("bob/tools".to_owned(), 0)]
    );
}

/// The rows of the table: `(path, description, default_bookmark, op_seq)` by path.
async fn full_rows(state: &AppState) -> Vec<(String, String, String, i64)> {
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

#[tokio::test]
async fn the_table_follows_edits_moves_and_deletes_and_reconciles_at_start() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let demo = create(&app).await;
    let (pack, commit) = Commit::new("first").file("a.txt", b"a\n", None).pack();
    push(&app, pack, None, &commit).await;
    let patch = |path: &str, request: pb::UpdateProjectRequest| {
        let app = app.clone();
        let uri = format!("/api/shelter/v1/projects/{path}");
        async move {
            let (status, body) = call(&app, "PATCH", &uri, request.encode_to_vec()).await;
            assert_eq!(status, StatusCode::OK, "{body:?}");
        }
    };

    patch(
        "alice/demo",
        pb::UpdateProjectRequest {
            description: Some("a demo".into()),
            default_bookmark: Some("trunk".into()),
            ..Default::default()
        },
    )
    .await;
    // The edit is an operation, so the row moves forward with it.
    assert_eq!(
        full_rows(&state).await,
        [row("alice/demo", "a demo", "trunk", 2)]
    );

    patch(
        "alice/demo",
        pb::UpdateProjectRequest {
            path: Some("carol/moved".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        full_rows(&state).await,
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

    let (status, _) = call(
        &app,
        "DELETE",
        "/api/shelter/v1/projects/carol/moved",
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(full_rows(&state).await.is_empty());

    // Records changed behind the table's back, as by a crash between a record and its row: a
    // deleted project and a moved one. The next start reconciles the table.
    let gone = create(&app).await;
    let kept = temp_project(&store.storage, "bob/tools").await;
    let restarted = store.state(Limits::default()).await;
    assert_eq!(
        full_rows(&restarted).await,
        [
            row("alice/demo", "", "main", 0),
            row("bob/tools", "", "", 0)
        ]
    );
    assert!(store.storage.delete_project(gone).await.unwrap());
    let mut config = store
        .storage
        .project(&ProjectPath::parse("bob/tools").unwrap())
        .await
        .unwrap()
        .unwrap();
    config.description = "tools".into();
    let target = ProjectPath::parse("bob/kit").unwrap();
    let description = "move project from bob/tools".to_owned();
    let op = store
        .storage
        .update_project(kept, &target, &config, description);
    assert_eq!(op.await.unwrap().seq, 1);
    assert_eq!(full_rows(&restarted).await.len(), 2);
    let reconciled = store.state(Limits::default()).await;
    assert_eq!(
        full_rows(&reconciled).await,
        [row("bob/kit", "tools", "", 1)]
    );
}
