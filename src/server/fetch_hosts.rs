//! Per-project extra source fetch hosts (§3.3) and private-project input grants (§3.2 C2).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, DatabaseConnection, EntityTrait as _,
    QueryFilter as _, QueryOrder as _, Set,
};
use shelter_proto::pins::{ExtraFetchHost, MAX_EXTRA_FETCH_HOSTS, parse_fetch_host_port};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::entities::{project, project_fetch_host, project_input_grant, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::{self, can_maintain};
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;

/// Summary of an extra fetch host configured on a project.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectFetchHostSummary {
    pub host: String,
    pub allow_private: bool,
    pub created_at: DateTime<Utc>,
}

/// Request to add or update an extra source fetch host on a project.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct UpsertProjectFetchHost {
    pub host: String,
    pub allow_private: Option<bool>,
}

/// Summary of a private-project input grant (allowing `consumer_path` to export this project's
/// commits as pinned Nix inputs).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectInputGrantSummary {
    pub consumer_project_id: String,
    /// Null for a project that the viewer can't read.
    pub consumer_path: Option<String>,
    pub created_at: DateTime<Utc>,
}

fn canonicalize_fetch_host(raw: &str) -> ApiResult<String> {
    let Some((host, port)) = parse_fetch_host_port(raw) else {
        return Err(ApiError::bad_request(
            "bad_fetch_host",
            "Host must be a valid hostname or host:port without scheme, path, or wildcards",
        ));
    };
    if port == 443 {
        Ok(host)
    } else {
        Ok(format!("{host}:{port}"))
    }
}

async fn resolve_maintainer_project(
    state: &AppState,
    viewer: &user::Model,
    raw_path: &str,
) -> ApiResult<project::Model> {
    let project_path = ProjectPath::parse(raw_path)
        .ok_or_else(|| ApiError::bad_request("bad_path", "Invalid project path"))?;
    let project = access::readable(&state.db, &viewer.id, project_path.as_str()).await?;
    if !can_maintain(&state.db, &project.id, viewer)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::forbidden(
            "Only project maintainers can manage fetch settings",
        ));
    }
    Ok(project)
}

/// The project whose grants count for `target`: a subproject follows its parent.
fn grant_target(target: project::Model) -> ProjectId {
    target.parent_id.unwrap_or(target.id)
}

/// Returns all configured extra fetch hosts for `project_id`.
pub(crate) async fn list_for_project(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> anyhow::Result<Vec<ExtraFetchHost>> {
    let rows = project_fetch_host::Entity::find()
        .filter(project_fetch_host::Column::ProjectId.eq(project_id.clone()))
        .order_by_asc(project_fetch_host::Column::Host)
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| ExtraFetchHost {
            host: row.host,
            allow_private: row.allow_private,
        })
        .collect())
}

pub(crate) async fn list_fetch_hosts_inner(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
) -> ApiResult<Vec<ProjectFetchHostSummary>> {
    let project = resolve_maintainer_project(state, viewer, path).await?;
    let rows = project_fetch_host::Entity::find()
        .filter(project_fetch_host::Column::ProjectId.eq(project.id))
        .order_by_asc(project_fetch_host::Column::Host)
        .all(&state.db)
        .await
        .map_err(ApiError::internal)?;
    Ok(rows
        .into_iter()
        .map(|row| ProjectFetchHostSummary {
            host: row.host,
            allow_private: row.allow_private,
            created_at: row.created_at,
        })
        .collect())
}

pub(crate) async fn upsert_fetch_host_inner(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    input: UpsertProjectFetchHost,
) -> ApiResult<ProjectFetchHostSummary> {
    let project = resolve_maintainer_project(state, viewer, path).await?;
    let host = canonicalize_fetch_host(&input.host)?;
    let allow_private = input.allow_private.unwrap_or(false);
    if allow_private && !viewer.is_admin {
        return Err(ApiError::forbidden(
            "Only instance admins may approve allow_private for self-hosted fetch hosts",
        ));
    }

    let existing = project_fetch_host::Entity::find_by_id((project.id.clone(), host.clone()))
        .one(&state.db)
        .await
        .map_err(ApiError::internal)?;

    if let Some(row) = existing {
        if row.allow_private != allow_private && !viewer.is_admin {
            return Err(ApiError::forbidden(
                "Only instance admins may change allow_private on a fetch host",
            ));
        }
        let created_at = row.created_at;
        let mut active: project_fetch_host::ActiveModel = row.into();
        active.allow_private = Set(allow_private);
        active.update(&state.db).await.map_err(ApiError::internal)?;
        return Ok(ProjectFetchHostSummary {
            host,
            allow_private,
            created_at,
        });
    }

    let existing_count = project_fetch_host::Entity::find()
        .filter(project_fetch_host::Column::ProjectId.eq(project.id.clone()))
        .all(&state.db)
        .await
        .map_err(ApiError::internal)?
        .len();
    if existing_count >= MAX_EXTRA_FETCH_HOSTS {
        return Err(ApiError::bad_request(
            "too_many_fetch_hosts",
            format!("At most {MAX_EXTRA_FETCH_HOSTS} extra fetch hosts are allowed per project"),
        ));
    }

    let now = Utc::now();
    project_fetch_host::ActiveModel {
        project_id: Set(project.id),
        host: Set(host.clone()),
        allow_private: Set(allow_private),
        created_by: Set(Some(viewer.id.clone())),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .map_err(ApiError::internal)?;

    Ok(ProjectFetchHostSummary {
        host,
        allow_private,
        created_at: now,
    })
}

pub(crate) async fn delete_fetch_host_inner(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    raw_host: &str,
) -> ApiResult<bool> {
    let project = resolve_maintainer_project(state, viewer, path).await?;
    let host = canonicalize_fetch_host(raw_host)?;
    let res = project_fetch_host::Entity::delete_by_id((project.id, host))
        .exec(&state.db)
        .await
        .map_err(ApiError::internal)?;
    Ok(res.rows_affected > 0)
}

pub(crate) async fn list_input_grants_inner(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
) -> ApiResult<Vec<ProjectInputGrantSummary>> {
    let target = resolve_maintainer_project(state, viewer, path).await?;
    let grants = project_input_grant::Entity::find()
        .filter(project_input_grant::Column::TargetProjectId.eq(grant_target(target)))
        .order_by_asc(project_input_grant::Column::CreatedAt)
        .all(&state.db)
        .await
        .map_err(ApiError::internal)?;
    let consumers = grants.iter().map(|grant| grant.consumer_project_id.clone());
    let mut paths: HashMap<ProjectId, String> = project::Entity::find()
        .filter(project::Column::Id.is_in(consumers))
        .filter(access::readable_by(&viewer.id))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|consumer| (consumer.id, consumer.path))
        .collect();
    Ok(grants
        .into_iter()
        .map(|grant| ProjectInputGrantSummary {
            consumer_path: paths.remove(&grant.consumer_project_id),
            consumer_project_id: grant.consumer_project_id.into_string(),
            created_at: grant.created_at,
        })
        .collect())
}

pub(crate) async fn add_input_grant_inner(
    state: &AppState,
    viewer: &user::Model,
    target_path: &str,
    consumer_path: &str,
) -> ApiResult<ProjectInputGrantSummary> {
    let target = resolve_maintainer_project(state, viewer, target_path).await?;
    let parsed_consumer = ProjectPath::parse(consumer_path.trim())
        .ok_or_else(|| ApiError::bad_request("bad_path", "Invalid consumer project path"))?;
    let consumer = projects::find_by_path(&state.db, parsed_consumer.as_str())
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("project_not_found", "Consumer project not found"))?;
    if !access::may_read(&state.db, &viewer.id, &consumer.id)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::not_found(
            "project_not_found",
            "Consumer project not found",
        ));
    }
    let target = grant_target(target);
    if consumer.id == target {
        return Err(ApiError::bad_request(
            "self_grant",
            "A project can already read its own commits without an input grant",
        ));
    }
    if let Some(existing) =
        project_input_grant::Entity::find_by_id((target.clone(), consumer.id.clone()))
            .one(&state.db)
            .await
            .map_err(ApiError::internal)?
    {
        return Ok(ProjectInputGrantSummary {
            consumer_project_id: consumer.id.into_string(),
            consumer_path: Some(consumer.path),
            created_at: existing.created_at,
        });
    }
    let now = Utc::now();
    project_input_grant::ActiveModel {
        target_project_id: Set(target),
        consumer_project_id: Set(consumer.id.clone()),
        granted_by_id: Set(Some(viewer.id.clone())),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .map_err(ApiError::internal)?;
    Ok(ProjectInputGrantSummary {
        consumer_project_id: consumer.id.into_string(),
        consumer_path: Some(consumer.path),
        created_at: now,
    })
}

/// Revokes the grant to `consumer`: a project's path, or its ID, as the viewer may not be able to read
/// a project that another maintainer granted access.
pub(crate) async fn revoke_input_grant_inner(
    state: &AppState,
    viewer: &user::Model,
    target_path: &str,
    consumer: &str,
) -> ApiResult<bool> {
    let target = resolve_maintainer_project(state, viewer, target_path).await?;
    let consumer = match ProjectId::parse(consumer) {
        Ok(id) => id,
        Err(_) => {
            let path = ProjectPath::parse(consumer.trim()).ok_or_else(|| {
                ApiError::bad_request("bad_path", "Invalid consumer project path")
            })?;
            match access::find(&state.db, &viewer.id, path.as_str()).await? {
                Some(consumer) => consumer.id,
                None => return Ok(false),
            }
        }
    };
    let res = project_input_grant::Entity::delete_by_id((grant_target(target), consumer))
        .exec(&state.db)
        .await
        .map_err(ApiError::internal)?;
    Ok(res.rows_affected > 0)
}

#[treat::rpc(browser)]
pub async fn project_fetch_hosts(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<Vec<ProjectFetchHostSummary>> {
    list_fetch_hosts_inner(state, viewer.user(), &path).await
}

#[treat::rpc(browser)]
pub async fn upsert_project_fetch_host(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    input: UpsertProjectFetchHost,
) -> ApiResult<ProjectFetchHostSummary> {
    upsert_fetch_host_inner(state, viewer.user(), &path, input).await
}

#[treat::rpc(browser)]
pub async fn delete_project_fetch_host(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    host: String,
) -> ApiResult<bool> {
    delete_fetch_host_inner(state, viewer.user(), &path, &host).await
}

#[treat::rpc(browser)]
pub async fn project_input_grants(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<Vec<ProjectInputGrantSummary>> {
    list_input_grants_inner(state, viewer.user(), &path).await
}

#[treat::rpc(browser)]
pub async fn grant_project_input(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    consumer_path: String,
) -> ApiResult<ProjectInputGrantSummary> {
    add_input_grant_inner(state, viewer.user(), &path, &consumer_path).await
}

#[treat::rpc(browser)]
pub async fn revoke_project_input(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    consumer: String,
) -> ApiResult<bool> {
    revoke_input_grant_inner(state, viewer.user(), &path, &consumer).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;

    #[tokio::test]
    async fn maintainer_can_add_public_host_but_only_admin_approves_allow_private() {
        let f = ProjectFixture::new("alice/app").await;
        let project_id = rows::project_id(&*f.project().await);
        let maintainer = f.alice.user.clone();
        let admin = f.dave.user.clone();

        let public_host = upsert_fetch_host_inner(
            &f.state,
            &maintainer,
            "alice/app",
            UpsertProjectFetchHost {
                host: "GIT.EXAMPLE.ORG:443".into(),
                allow_private: Some(false),
            },
        )
        .await
        .unwrap();
        assert_eq!(public_host.host, "git.example.org");
        assert!(!public_host.allow_private);

        // Non-admin maintainer cannot approve allow_private.
        let denied = upsert_fetch_host_inner(
            &f.state,
            &maintainer,
            "alice/app",
            UpsertProjectFetchHost {
                host: "git.internal:8443".into(),
                allow_private: Some(true),
            },
        )
        .await;
        assert!(denied.is_err());

        // Server admin can approve allow_private.
        let priv_host = upsert_fetch_host_inner(
            &f.state,
            &admin,
            "alice/app",
            UpsertProjectFetchHost {
                host: "git.internal:8443".into(),
                allow_private: Some(true),
            },
        )
        .await
        .unwrap();
        assert_eq!(priv_host.host, "git.internal:8443");
        assert!(priv_host.allow_private);

        let all = list_for_project(&f.state.db, &project_id).await.unwrap();
        assert_eq!(all.len(), 2);
    }
}
