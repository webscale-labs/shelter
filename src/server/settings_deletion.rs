//! The delayed permanent deletion of a project.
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

use crate::AppState;
use crate::server::entities::project;
use crate::server::error::ApiResult;
use crate::server::projects;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::storage::now_millis;

/// How long a scheduled deletion waits before the project is permanently deleted.
pub const DELETION_DELAY: TimeDelta = TimeDelta::days(7);

pub(crate) fn storage_id(project: &project::Model) -> StorageProjectId {
    StorageProjectId::new(project.id.uuid().into_bytes())
}

/// When the pending permanent deletion of `project` is due. `None` when no deletion is
/// scheduled, and also when the schedule's date is unreadable.
pub(crate) async fn deletion_due(
    state: &AppState,
    project: &project::Model,
) -> ApiResult<Option<DateTime<Utc>>> {
    let at = state
        .registry
        .storage()
        .deletion_at(storage_id(project))
        .await?;
    Ok(at.and_then(DateTime::from_timestamp_millis))
}

/// Schedules the permanent deletion of `project` [`DELETION_DELAY`] from now. The caller has
/// authorized the change for `project`.
///
/// Scheduling again while a deletion is pending keeps its date, so repeated requests don't
/// extend the delay. Scheduling after the project was permanently deleted fails with a
/// not-found error.
pub(crate) async fn schedule_deletion(state: &AppState, project: &project::Model) -> ApiResult<()> {
    let due = Utc::now() + DELETION_DELAY;
    state
        .registry
        .storage()
        .schedule_deletion(storage_id(project), due.timestamp_millis())
        .await
}

/// Cancels the pending deletion of `project`. The caller has authorized the change for
/// `project`. Cancelling after the project was permanently deleted fails with a not-found error:
/// the project cannot be brought back.
pub(crate) async fn cancel_deletion(state: &AppState, project: &project::Model) -> ApiResult<()> {
    state
        .registry
        .storage()
        .cancel_deletion(storage_id(project))
        .await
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

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use sea_orm::ColumnTrait as _;
    use sea_orm::EntityTrait;
    use sea_orm::QueryFilter;
    use shelter_proto::ObjectKind;
    use shelter_proto::pb;

    use super::DELETION_DELAY;
    use super::cancel_deletion;
    use super::deletion_due;
    use super::schedule_deletion;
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
    async fn scheduling_waits_the_delay_and_cancel_keeps_the_project() {
        let store = TestStore::new().await;
        let state = demo(&store).await;
        let row = model(&state, "alice/demo").await;
        assert_eq!(deletion_due(&state, &row).await.unwrap(), None);

        schedule_deletion(&state, &row).await.unwrap();
        let due = deletion_due(&state, &row).await.unwrap().unwrap();
        let now = chrono::Utc::now();
        assert!((due - (now + DELETION_DELAY)).num_seconds().abs() < 60);
        assert!(due > now);

        // A repeated request keeps the date, so the delay isn't extended.
        schedule_deletion(&state, &row).await.unwrap();
        assert_eq!(deletion_due(&state, &row).await.unwrap(), Some(due));

        cancel_deletion(&state, &row).await.unwrap();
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
        schedule_deletion(&state, &row).await.unwrap();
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
        let err = cancel_deletion(&state, &row).await.unwrap_err();
        assert_eq!(err.status, treat::axum::http::StatusCode::NOT_FOUND);
        assert!(!store.storage.project_exists(id).await.unwrap());
    }
}
