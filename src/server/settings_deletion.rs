//! The 7-day delayed permanent deletion of a project.
//!
//! Scheduling a deletion writes a row of `shelter_deletions` keyed by the *storage* project ID,
//! so a rename keeps the schedule, and a recreated project at the same path has a new ID and no
//! schedule. The deletion is due after [`DELETION_DELAY`]; the due janitor then claims the
//! schedule and deletes the project in one transaction (see [`Storage::delete_due`]), so it is
//! linearizable with a cancellation: a cancel that wins keeps the project, and one that loses
//! finds it already gone.
//!
//! [`Storage::delete_due`]: crate::server::storage::Storage::delete_due

use std::time::Duration;

use chrono::DateTime;
use chrono::TimeDelta;
use chrono::Utc;
use treat::FailureStatus;

use crate::AppState;
use crate::server::entities::project;
use crate::server::error::ApiError;
use crate::server::projects;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::storage::now_millis;

/// How long a scheduled deletion waits before the project is permanently deleted.
pub const DELETION_DELAY: TimeDelta = TimeDelta::days(7);

/// The storage ID of the SeaORM project `project`.
fn storage_id(project: &project::Model) -> StorageProjectId {
    StorageProjectId::new(project.id.uuid().into_bytes())
}

/// When the pending permanent deletion of `project` is due. `None` when no deletion is
/// scheduled, and also when the schedule's date is unreadable.
pub(crate) async fn deletion_due(
    state: &AppState,
    project: &project::Model,
) -> treat::Result<Option<DateTime<Utc>>> {
    let at = state
        .registry
        .storage()
        .deletion_at(storage_id(project))
        .await
        .map_err(failure)?;
    Ok(at.and_then(DateTime::from_timestamp_millis))
}

/// Schedules the permanent deletion of `project` [`DELETION_DELAY`] from now, or cancels its
/// pending deletion. The caller has authorized the change for `project`.
///
/// Scheduling again while a deletion is pending keeps its date, so repeated requests don't
/// extend the delay. Cancelling, or scheduling, after the project was permanently deleted fails
/// with a not-found error: the project cannot be brought back.
pub(crate) async fn change_deletion(
    state: &AppState,
    project: &project::Model,
    cancel: bool,
) -> treat::Result<()> {
    let id = storage_id(project);
    let storage = state.registry.storage();
    if cancel {
        return storage.cancel_deletion(id).await.map_err(failure);
    }
    let due = Utc::now() + DELETION_DELAY;
    storage
        .schedule_deletion(id, due.timestamp_millis())
        .await
        .map_err(failure)
}

/// Every minute, permanently deletes the projects whose scheduled deletion is due, and removes
/// their live rows. The first pass runs at start, so a restart applies the deletions that came
/// due while the server was down.
pub fn spawn_due_janitor(state: AppState) {
    let registry = state.registry.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            let deleted = match registry.delete_due(now_millis()).await {
                Ok(deleted) => deleted,
                Err(err) => {
                    tracing::warn!("deleting projects on schedule failed: {err}");
                    continue;
                }
            };
            for (id, path) in deleted {
                if let Err(err) = projects::remove(&state, id).await {
                    tracing::warn!(project = %path, "the projects table missed a scheduled delete: {err}");
                }
            }
        }
    });
}

/// The Treat error of an API error: its message stays public or internal, and its HTTP status
/// becomes the failure status. The API never produces 422, which has no failure status.
fn failure(err: ApiError) -> treat::Error {
    let error = if err.status.is_server_error() {
        tracing::error!(code = err.code, "{}", err.message);
        treat::Error::internal(err.message)
    } else {
        treat::Error::public(err.message)
    };
    error.with_status(FailureStatus::new(err.status.as_u16()))
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use sea_orm::ColumnTrait as _;
    use sea_orm::EntityTrait;
    use sea_orm::QueryFilter;
    use shelter_proto::ObjectKind;
    use shelter_proto::pb;

    use super::DELETION_DELAY;
    use super::change_deletion;
    use super::deletion_due;
    use crate::AppState;
    use crate::server::entities::project;
    use crate::server::project::Limits;
    use crate::server::project::STORAGE_VERSION;
    use crate::server::projects;
    use crate::server::storage::ProjectPath;
    use crate::server::storage::now_millis;
    use crate::tests::TestStore;

    fn object_format() -> pb::ObjectFormat {
        let empty_tree = shelter_proto::git::object_id(ObjectKind::Tree, &[], 20).unwrap();
        pb::ObjectFormat {
            name: "git".into(),
            object_id_length: 20,
            change_id_length: 16,
            root_commit_id: vec![0; 20].into(),
            root_change_id: vec![0; 16].into(),
            empty_tree_id: Bytes::from(empty_tree),
        }
    }

    /// Creates `alice/demo` in storage and the live `projects` row, as a create request does.
    async fn demo(store: &TestStore) -> AppState {
        let state = store.state(Limits::default()).await;
        let config = pb::ProjectConfig {
            storage_version: STORAGE_VERSION,
            object_format: Some(object_format()),
            default_bookmark: "main".into(),
            created_at_millis: now_millis(),
            project_id: Bytes::copy_from_slice(&[7; 16]),
            ..Default::default()
        };
        let op = pb::StoredOperation {
            view: Some(pb::View::default()),
            ..Default::default()
        };
        let key = ProjectPath::parse("alice/demo").unwrap();
        assert!(
            store
                .storage
                .create_project(&key, &config, &op)
                .await
                .unwrap()
        );
        let project = state.registry.get(&key).await.unwrap();
        let row = projects::from_info(&project.info(), 0).unwrap();
        projects::insert(&state, row).await.unwrap();
        state
    }

    async fn model(state: &AppState, path: &str) -> project::Model {
        project::Entity::find()
            .filter(project::Column::Path.eq(path))
            .one(&state.db)
            .await
            .unwrap()
            .expect("the project row exists")
    }

    #[tokio::test]
    async fn scheduling_waits_seven_days_and_cancel_keeps_the_project() {
        let store = TestStore::new().await;
        let state = demo(&store).await;
        let row = model(&state, "alice/demo").await;
        assert_eq!(deletion_due(&state, &row).await.unwrap(), None);

        change_deletion(&state, &row, false).await.unwrap();
        let due = deletion_due(&state, &row).await.unwrap().unwrap();
        let now = chrono::Utc::now();
        assert!((due - (now + DELETION_DELAY)).num_seconds().abs() < 60);
        assert!(due > now);

        // A repeated request keeps the date, so the delay isn't extended.
        change_deletion(&state, &row, false).await.unwrap();
        assert_eq!(deletion_due(&state, &row).await.unwrap(), Some(due));

        // Cancelling removes the schedule and keeps the project.
        change_deletion(&state, &row, true).await.unwrap();
        assert_eq!(deletion_due(&state, &row).await.unwrap(), None);
        assert!(
            store
                .storage
                .project_exists(super::storage_id(&row))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_due_deletion_removes_the_project_and_its_live_row() {
        let store = TestStore::new().await;
        let state = demo(&store).await;
        let row = model(&state, "alice/demo").await;
        let id = super::storage_id(&row);

        store
            .storage
            .schedule_deletion(id, now_millis() - 1)
            .await
            .unwrap();
        assert!(deletion_due(&state, &row).await.unwrap().is_some());

        let deleted = state.registry.delete_due(now_millis()).await.unwrap();
        assert_eq!(deleted, [(id, ProjectPath::parse("alice/demo").unwrap())]);
        for (id, _) in &deleted {
            projects::remove(&state, *id).await.unwrap();
        }
        assert!(!store.storage.project_exists(id).await.unwrap());
        assert!(
            project::Entity::find()
                .filter(project::Column::Path.eq("alice/demo"))
                .one(&state.db)
                .await
                .unwrap()
                .is_none()
        );

        // The schedule was claimed, so a second pass deletes nothing.
        assert!(
            state
                .registry
                .delete_due(now_millis())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn the_schedule_survives_a_restart() {
        let store = TestStore::new().await;
        let state = demo(&store).await;
        let row = model(&state, "alice/demo").await;
        change_deletion(&state, &row, false).await.unwrap();
        let due = deletion_due(&state, &row).await.unwrap();

        let restarted = store.state(Limits::default()).await;
        assert_eq!(
            deletion_due(&restarted, &model(&restarted, "alice/demo").await)
                .await
                .unwrap(),
            due
        );
    }

    #[tokio::test]
    async fn a_rename_keeps_the_schedule_and_a_claim_beats_a_cancel() {
        let store = TestStore::new().await;
        let state = demo(&store).await;
        let row = model(&state, "alice/demo").await;
        let id = super::storage_id(&row);

        store
            .storage
            .schedule_deletion(id, now_millis() - 1)
            .await
            .unwrap();
        // Rename in storage: the schedule is keyed by ID, not by path.
        let old = ProjectPath::parse("alice/demo").unwrap();
        let new = ProjectPath::parse("alice/renamed").unwrap();
        let config = store.storage.project(&old).await.unwrap().unwrap();
        store
            .storage
            .update_project(id, &new, &config, "move project from alice/demo".into())
            .await
            .unwrap();
        assert!(deletion_due(&state, &row).await.unwrap().is_some());

        // A due deletion claims the schedule; a cancel afterwards cannot undo it.
        assert_eq!(
            store.storage.delete_due(id, now_millis()).await.unwrap(),
            Some(new)
        );
        let err = change_deletion(&state, &row, true).await.unwrap_err();
        assert_eq!(err.status(), treat::axum::http::StatusCode::NOT_FOUND);
        assert!(!store.storage.project_exists(id).await.unwrap());
    }
}
