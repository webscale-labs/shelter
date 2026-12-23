//! Embedded subprojects: repositories that belong to a parent project, such as its wiki.
//!
//! The path `owner/parent+slug` alone says that a project is a subproject and of which parent;
//! `projects.parent_id` follows from it. A subproject never exists without its parent: it moves
//! and is deleted with the parent, in the same storage transaction (`Storage::update_project`,
//! `Storage::delete_project`, `Storage::delete_due`). It can be deleted by itself, but not moved.
//! Its row can outlive it, when the row couldn't be deleted. The functions here leave out a row
//! that storage has no project for, so the pages of the parent work without it.
//!
//! Its roles and merge rules are its parent's ([`projects::governing`]).
//!
//! A project and its subprojects are a family: their issues and proposals share one number
//! sequence ([`next_work_item_scoped_id`](crate::server::db::next_work_item_scoped_id)), and the
//! parent's pages show them together. [`locate`] finds the repository of a proposal by its number.
//! A subproject has no issues of its own.
//!
//! The web shows a subproject under its parent's URL and header: the pages of the wiki are the
//! parent's `/wiki` ([`crate::server::wiki`]). Only the `code`, `changes`, and `compare` pages keep
//! the path of the subproject; [`page_redirect`] leads the others to the parent's.

use std::sync::Arc;

use percent_encoding::percent_decode_str;
use sea_orm::sea_query::{Expr, ExprTrait, SelectStatement, SimpleExpr};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, JoinType, QueryFilter, QueryOrder,
    QuerySelect, QueryTrait, RelationTrait,
};
use shelter_proto::http::{SubprojectKind, split_subproject_path};
use treat::axum::http::Uri;

use crate::AppState;
use crate::server::entities::{project, work_item};
use crate::server::enums::WorkItemKind;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::projects;
use crate::server::proposals::merge::uninterrupted;
use crate::server::proposals::rows::project_id;
use crate::server::storage::{ProjectId as StorageProjectId, ProjectPath};
use crate::server::typeid::ProjectId;

/// Whether the project at `path` is a wiki. The server runs no sandbox checks for one.
pub fn is_wiki(path: &str) -> bool {
    split_subproject_path(path)
        .and_then(|(_, slug)| SubprojectKind::from_slug(slug))
        .is_some_and(|kind| kind == SubprojectKind::Wiki)
}

/// The SQL condition of a `projects` row whose project storage has at its path.
const STORED: &str = "EXISTS (SELECT 1 FROM shelter_projects s WHERE s.path = projects.path)";

/// The condition of the `projects` rows of the subprojects of the project `parent`.
fn below(parent: &ProjectId) -> SimpleExpr {
    let child = project::Column::ParentId.eq(parent.clone());
    child.and(Expr::cust(STORED))
}

/// The condition of the `projects` rows of the family of the project `parent`.
fn in_family(parent: &ProjectId) -> SimpleExpr {
    project::Column::Id.eq(parent.clone()).or(below(parent))
}

/// A subquery: the IDs of the project `parent` and its subprojects. `parent` is no subproject
/// itself ([`projects::governing_id`]).
pub(crate) fn family_ids(parent: &ProjectId) -> SelectStatement {
    project::Entity::find()
        .select_only()
        .column(project::Column::Id)
        .filter(in_family(parent))
        .into_query()
}

/// [`family_ids`] for a query written in SQL. `parent` is an SQL expression, which appears twice.
pub(crate) fn family_sql(parent: &str) -> String {
    format!("(SELECT id FROM projects WHERE id = {parent} OR parent_id = {parent} AND {STORED})")
}

/// The family of `project`: the project that is no subproject first, then its subprojects.
pub async fn family<C: ConnectionTrait>(
    db: &C,
    project: &project::Model,
) -> Result<Vec<project::Model>, DbErr> {
    project::Entity::find()
        .filter(in_family(projects::governing_id(project)))
        .order_by_asc(project::Column::Path)
        .all(db)
        .await
}

/// The wiki of `project`, if it has one. A subproject has none.
pub async fn wiki<C: ConnectionTrait>(
    db: &C,
    project: &project::Model,
) -> Result<Option<project::Model>, DbErr> {
    let subprojects = project::Entity::find()
        .filter(below(&project.id))
        .all(db)
        .await?;
    Ok(subprojects.into_iter().find(|row| is_wiki(&row.path)))
}

/// The project of the family of `project` that holds proposal `#number`, which is the only one in
/// the family with that number.
pub async fn locate<C: ConnectionTrait>(
    db: &C,
    project: &project::Model,
    number: i32,
) -> Result<Option<project::Model>, DbErr> {
    project::Entity::find()
        .join(
            JoinType::InnerJoin,
            work_item::Relation::Project.def().rev(),
        )
        .filter(in_family(projects::governing_id(project)))
        .filter(work_item::Column::ScopedId.eq(number))
        .filter(work_item::Column::Kind.eq(WorkItemKind::Proposal))
        .one(db)
        .await
}

/// The Wiki tab of the project at `parent`, where `/{owner}/{project}+wiki` leads too.
pub fn home(parent: &ProjectPath) -> treat::Result<treat::LocalPath> {
    treat::href!(
        "/[owner]/[project]/wiki",
        owner = parent.owner(),
        project = parent.name()
    )
}

/// The project path that the page at `uri` is below, if it is one, and the rest of the page's path.
pub fn page_project(uri: &Uri) -> Option<(ProjectPath, &str)> {
    let mut segments = uri.path().trim_start_matches('/').splitn(3, '/');
    let path = format!("{}/{}", segments.next()?, segments.next()?);
    let page = segments.next().unwrap_or_default().trim_end_matches('/');
    let path = percent_decode_str(&path).decode_utf8().ok()?;
    Some((ProjectPath::parse(&path)?, page))
}

/// The location that the page at `uri` of a subproject redirects to. `None` for a page that the
/// subproject shows itself, for a page that no project has, and for any other project.
///
/// It looks at the path alone, so the answer tells nobody whether the subproject exists. An issue
/// or a proposal keeps its number, which is the same in the parent. The list of proposals opens
/// with the subproject's alone.
pub fn page_redirect(uri: &Uri) -> treat::Result<Option<String>> {
    let Some((path, page)) = page_project(uri) else {
        return Ok(None);
    };
    let Some((_, slug)) = split_subproject_path(path.as_str()) else {
        return Ok(None);
    };
    let parent = path.root();
    let base = treat::href!(
        "/[owner]/[project]",
        owner = parent.owner(),
        project = parent.name()
    )?;
    let base = base.as_str();
    let query = uri.query().filter(|query| !query.is_empty());
    let with_query = |mut url: String, mark: char| {
        if let Some(query) = query {
            url.push(mark);
            url.push_str(query);
        }
        url
    };
    let (section, below) = page.split_once('/').unwrap_or((page, ""));
    Ok(Some(match (section, below) {
        ("", _) => home(&parent)?.into(),
        ("proposals", "") => with_query(format!("{base}/proposals?repo={slug}"), '&'),
        // The query names a bookmark of the subproject, and the web proposes only the parent's.
        ("proposals", "new") => format!("{base}/proposals?repo={slug}"),
        // The rest of the path is a revision of the subproject.
        ("flake", _) => format!("{base}/flake"),
        ("issues" | "proposals" | "releases" | "settings" | "wiki", _) => {
            with_query(format!("{base}/{page}"), '?')
        }
        _ => return Ok(None),
    }))
}

/// Creates the empty subproject `slug` of `parent`, with its row, which has no owner, or neither
/// of them, as [`projects::create`] does. The slug must name a [`SubprojectKind`]. The caller has
/// checked that the user may do this.
///
/// Fails with `project_exists` if the parent has this subproject, and with `project_not_found`
/// or `project_id_mismatch` if the parent was moved or deleted since the caller loaded it.
pub async fn create(
    state: &AppState,
    parent: &Arc<Project>,
    slug: &str,
) -> ApiResult<Arc<Project>> {
    if SubprojectKind::from_slug(slug).is_none() {
        return Err(ApiError::bad_request(
            "unknown_subproject_kind",
            format!("{slug:?} is not a kind of subproject"),
        ));
    }
    let (state, parent, slug) = (state.clone(), parent.clone(), slug.to_owned());
    uninterrupted(async move {
        let mirror = async |project: &Project| {
            let mut row = projects::new_row(project)?;
            row.parent_id = Some(project_id(&parent));
            Ok(projects::insert(&state, row).await?)
        };
        let undo = async |stored: &[(StorageProjectId, ProjectPath)]| {
            projects::remove(&state, stored).await;
        };
        let registry = &state.registry;
        let created = registry
            .create_subproject(&parent, &slug, mirror, undo)
            .await?;
        // The pages of the parent show it.
        state.live.touch(created.key.as_str()).await;
        Ok(created)
    })
    .await
}
