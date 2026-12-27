//! The delayed permanent deletion of a project. The project settings
//! ([`change_project_deletion`](crate::server::settings::change_project_deletion)) and the protocol
//! ([`project_delete`](crate::server::api::project_delete)) schedule and cancel it by the same rules,
//! and nothing deletes a project at once.
//!
//! Scheduling a deletion writes a row of `shelter_deletions` keyed by the *storage* project ID,
//! so a rename keeps the schedule, and a recreated project at the same path has a new ID and no
//! schedule. A schedule holds only while who asked for it may still delete the project: that of a
//! banned person, or of one who no longer maintains it, shows nowhere and is dropped when it is
//! due. The deletion is due after [`DELETION_DELAY`]; the due janitor then claims the
//! schedule and deletes the project in one transaction (see [`Storage::delete_due`]), so it is
//! linearizable with a cancellation: a cancel that wins keeps the project, and one that loses
//! finds it already gone.
//!
//! The subprojects of a deleted project go with it in that transaction, with or without a
//! schedule of their own. A subproject can also be scheduled by itself, which leaves its parent.
//!
//! [`Storage::delete_due`]: crate::server::storage::Storage::delete_due

use std::time::Duration;

use chrono::DateTime;
use chrono::TimeDelta;
use chrono::Utc;
use sea_orm::{ConnectionTrait, DbErr, EntityTrait as _, FromQueryResult, QueryFilter as _};

use crate::AppState;
use crate::server::auth::not_banned;
use crate::server::entities::user;
use crate::server::error::ApiResult;
use crate::server::projects;
use crate::server::query::statement;
use crate::server::storage::ProjectId;
use crate::server::storage::ProjectPath;
use crate::server::storage::now_millis;
use crate::server::typeid::{ProjectId as LiveId, UserId};

/// How long a scheduled deletion waits before the project is permanently deleted.
pub const DELETION_DELAY: TimeDelta = TimeDelta::days(7);

/// When the pending permanent deletion of `project` is due. `None` when no deletion is scheduled,
/// when who asked for it is banned or no longer maintains the project, and also when the schedule's
/// date is unreadable.
pub(crate) async fn deletion_due<C: ConnectionTrait>(
    db: &C,
    project: &LiveId,
) -> Result<Option<DateTime<Utc>>, DbErr> {
    #[derive(FromQueryResult)]
    struct Schedule {
        delete_at: i64,
        requested_by: Option<UserId>,
    }
    let schedule = Schedule::find_by_statement(statement(
        "SELECT delete_at, requested_by FROM shelter_deletions WHERE project_id = ?",
        [project.uuid().into_bytes().to_vec().into()],
    ));
    let Some(schedule) = schedule.one(db).await? else {
        return Ok(None);
    };
    if let Some(id) = schedule.requested_by {
        let user = user::Entity::find_by_id(id).filter(not_banned());
        let user = user.one(db).await?;
        if !projects::maintains(db, project, user.as_ref()).await? {
            return Ok(None);
        }
    }
    Ok(DateTime::from_timestamp_millis(schedule.delete_at))
}

/// Schedules the permanent deletion of the project `id` [`DELETION_DELAY`] from now for `user`,
/// whom the caller has authorized, and returns when it is due, in milliseconds since the epoch.
///
/// Scheduling again while a deletion is pending keeps its date, so repeated requests don't
/// extend the delay. Scheduling after the project was permanently deleted fails with a
/// not-found error.
pub(crate) async fn schedule_deletion(
    state: &AppState,
    id: ProjectId,
    user: &UserId,
) -> ApiResult<i64> {
    let storage = state.registry.storage();
    // One that no longer holds doesn't shorten the delay.
    if deletion_due(&state.db, &live_id(id)).await?.is_none() {
        storage.cancel_deletion(id).await?;
    }
    let due = (Utc::now() + DELETION_DELAY).timestamp_millis();
    let due = storage
        .schedule_deletion(id, due, Some(user.as_str()))
        .await?;
    let project = id.uuid();
    tracing::info!(%project, %user, delete_at_millis = due, "scheduled the deletion of a project");
    Ok(due)
}

/// Cancels the pending deletion of the project `id`, if any, for `user`, whom the caller has
/// authorized. Cancelling after the project was permanently deleted fails with a not-found error:
/// the project cannot be brought back.
pub(crate) async fn cancel_deletion(
    state: &AppState,
    id: ProjectId,
    user: &UserId,
) -> ApiResult<()> {
    state.registry.storage().cancel_deletion(id).await?;
    let project = id.uuid();
    tracing::info!(%project, %user, "cancelled the deletion of a project");
    Ok(())
}

fn live_id(id: ProjectId) -> LiveId {
    LiveId::from_uuid(id.uuid())
}

/// Permanently deletes every project whose scheduled deletion is due at `now`, with its
/// subprojects and their live rows, and drops the schedules that no longer hold
/// ([`deletion_due`]). Returns the IDs and paths of what it deleted, most overdue first.
pub(crate) async fn delete_due(
    state: &AppState,
    now: i64,
) -> ApiResult<Vec<(ProjectId, ProjectPath)>> {
    let mut deleted = Vec::new();
    for id in state.registry.storage().due_deletions(now).await? {
        let project = id.uuid();
        let delete = async {
            if deletion_due(&state.db, &live_id(id)).await?.is_some() {
                return projects::delete_due(state, id, now).await;
            }
            tracing::warn!(%project, "kept a project: who scheduled its deletion may no longer delete it");
            state.registry.storage().cancel_deletion(id).await?;
            Ok(Vec::new())
        };
        match delete.await {
            Ok(gone) => deleted.extend(gone),
            // It stays due, and must not keep the others.
            Err(err) => {
                tracing::warn!(%project, "deleting a project on schedule failed: {err}");
            }
        }
    }
    Ok(deleted)
}

/// Every minute, permanently deletes the projects whose scheduled deletion is due
/// ([`delete_due`]). The first pass runs at start, so a restart applies the deletions that came
/// due while the server was down.
pub fn spawn_due_janitor(state: AppState) {
    let minute = Duration::from_secs(60);
    state.background.clone().every(minute, move || {
        let state = state.clone();
        async move {
            if let Err(err) = delete_due(&state, now_millis()).await {
                tracing::warn!("deleting projects on schedule failed: {err}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use shelter_proto::ObjectKind;
    use shelter_proto::pb;

    use super::DELETION_DELAY;
    use super::cancel_deletion;
    use super::delete_due;
    use super::deletion_due;
    use super::schedule_deletion;
    use crate::AppState;
    use crate::server::entities::project;
    use crate::server::project::Limits;
    use crate::server::project::STORAGE_VERSION;
    use crate::server::projects;
    use crate::server::storage::ProjectPath;
    use crate::server::storage::now_millis;
    use crate::server::typeid::UserId;
    use crate::tests::{TestStore, insert_user};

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

    /// Creates `alice/demo` in storage and the live `projects` row, as a create request of the
    /// returned user does.
    async fn demo(store: &TestStore) -> (AppState, UserId) {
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
        let user = insert_user(&state, "alice", false).await.id;
        let mut row = projects::from_info(&project.info(), 0).unwrap();
        row.owner_id = Some(user.clone());
        projects::insert(&state, row).await.unwrap();
        (state, user)
    }

    async fn model(state: &AppState, path: &str) -> project::Model {
        projects::find_by_path(&state.db, path)
            .await
            .unwrap()
            .expect("the project row exists")
    }

    #[tokio::test]
    async fn scheduling_waits_the_delay_and_cancel_keeps_the_project() {
        let store = TestStore::new().await;
        let (state, user) = demo(&store).await;
        let row = model(&state, "alice/demo").await;
        assert_eq!(deletion_due(&state.db, &row.id).await.unwrap(), None);

        schedule_deletion(&state, projects::storage_id(&row), &user)
            .await
            .unwrap();
        let due = deletion_due(&state.db, &row.id).await.unwrap().unwrap();
        let now = chrono::Utc::now();
        assert!((due - (now + DELETION_DELAY)).num_seconds().abs() < 60);
        assert!(due > now);

        // A repeated request keeps the date, so the delay isn't extended.
        let again = schedule_deletion(&state, projects::storage_id(&row), &user)
            .await
            .unwrap();
        assert_eq!(again, due.timestamp_millis());
        assert_eq!(deletion_due(&state.db, &row.id).await.unwrap(), Some(due));

        cancel_deletion(&state, projects::storage_id(&row), &user)
            .await
            .unwrap();
        assert_eq!(deletion_due(&state.db, &row.id).await.unwrap(), None);
        assert!(
            store
                .storage
                .project_exists(projects::storage_id(&row))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_due_deletion_removes_the_project_and_its_live_row() {
        let store = TestStore::new().await;
        let (state, _) = demo(&store).await;
        let row = model(&state, "alice/demo").await;
        let id = projects::storage_id(&row);

        store
            .storage
            .schedule_deletion(id, now_millis() - 1, None)
            .await
            .unwrap();
        assert!(deletion_due(&state.db, &row.id).await.unwrap().is_some());

        let deleted = delete_due(&state, now_millis()).await.unwrap();
        assert_eq!(deleted, [(id, ProjectPath::parse("alice/demo").unwrap())]);
        assert!(!store.storage.project_exists(id).await.unwrap());
        assert!(
            projects::find_by_path(&state.db, "alice/demo")
                .await
                .unwrap()
                .is_none()
        );

        // The schedule was claimed, so a second pass deletes nothing.
        assert!(delete_due(&state, now_millis()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_schedule_survives_a_restart() {
        let store = TestStore::new().await;
        let (state, user) = demo(&store).await;
        let row = model(&state, "alice/demo").await;
        schedule_deletion(&state, projects::storage_id(&row), &user)
            .await
            .unwrap();
        let due = deletion_due(&state.db, &row.id).await.unwrap();

        let restarted = store.state(Limits::default()).await;
        assert_eq!(
            deletion_due(&restarted.db, &model(&restarted, "alice/demo").await.id)
                .await
                .unwrap(),
            due
        );
    }

    #[tokio::test]
    async fn a_rename_keeps_the_schedule_and_a_claim_beats_a_cancel() {
        let store = TestStore::new().await;
        let (state, user) = demo(&store).await;
        let row = model(&state, "alice/demo").await;
        let id = projects::storage_id(&row);

        store
            .storage
            .schedule_deletion(id, now_millis() - 1, None)
            .await
            .unwrap();
        // Rename in storage: the schedule is keyed by ID, not by path.
        let old = ProjectPath::parse("alice/demo").unwrap();
        let new = ProjectPath::parse("alice/renamed").unwrap();
        let config = store.storage.project(&old).await.unwrap().unwrap();
        store
            .storage
            .update_project(id, &new, &config)
            .await
            .unwrap();
        assert!(deletion_due(&state.db, &row.id).await.unwrap().is_some());

        // A due deletion claims the schedule; a cancel afterwards cannot undo it.
        assert_eq!(
            store.storage.delete_due(id, now_millis()).await.unwrap(),
            [(id, new)]
        );
        let err = cancel_deletion(&state, projects::storage_id(&row), &user)
            .await
            .unwrap_err();
        assert_eq!(err.status, treat::axum::http::StatusCode::NOT_FOUND);
        assert!(!store.storage.project_exists(id).await.unwrap());
    }
}
