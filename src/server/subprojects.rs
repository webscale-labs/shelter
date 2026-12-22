//! Embedded subprojects: repositories that belong to a parent project, such as its wiki.
//!
//! The path `owner/parent+slug` alone says that a project is a subproject and of which parent;
//! `projects.parent_id` follows from it. A subproject never exists without its parent: it moves
//! and is deleted with the parent, in the same storage transaction (`Storage::update_project`,
//! `Storage::delete_project`, `Storage::delete_due`). It can be deleted by itself, but not moved.

use std::sync::Arc;

use shelter_proto::http::SubprojectKind;

use crate::AppState;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::projects;
use crate::server::proposals::rows::project_id;

/// Creates the empty subproject `slug` of `parent`, with its row, which has no owner. The slug
/// must name a [`SubprojectKind`]. The caller has checked that the user may do this.
///
/// Fails with `project_exists` if the parent has this subproject, and with `project_not_found`
/// or `project_id_mismatch` if the parent was moved or deleted since the caller loaded it.
pub async fn create(state: &AppState, parent: &Project, slug: &str) -> ApiResult<Arc<Project>> {
    if SubprojectKind::from_slug(slug).is_none() {
        return Err(ApiError::bad_request(
            "unknown_subproject_kind",
            format!("{slug:?} is not a kind of subproject"),
        ));
    }
    state
        .registry
        .create_subproject(parent, slug, async |project: &Project| {
            let mut row = projects::from_info(&project.info(), project.config.created_at_millis)
                .ok_or_else(|| {
                    ApiError::internal(format!("project {} has a bad record", project.key))
                })?;
            row.parent_id = Some(project_id(parent));
            Ok(projects::insert(state, row).await?)
        })
        .await
}
