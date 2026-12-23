//! Contributor profiles, visible to signed-in users. Account email and key details stay private,
//! and projects, proposals, and activity cover only the projects that the viewer may read.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{
    ActiveModelTrait,
    ActiveValue::{Set, Unchanged},
    ColumnTrait, Condition, DbErr, EntityTrait, FromQueryResult, JoinType, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, QueryTrait, RelationTrait,
};
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue as field_issue;

use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::entities::{
    issue, project, project_collaborator, proposal, proposal_event, proposal_review, signing_key,
    user, work_item,
};
use crate::server::enums::{ProjectRole, ProposalEventKind, ProposalReviewState, ProposalState};
use crate::server::typeid::{ProjectId, UserId};

/// Most activity entries beside a profile's projects.
const PROJECTS_ACTIVITY: u64 = 3;

/// Most activity entries of a profile's activity section.
const ACTIVITY: u64 = 30;

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProfileSection {
    Projects,
    Proposals,
    Activity,
}

#[treat::schema]
pub struct Profile {
    pub username: String,
    pub display_name: String,
    pub bio: String,
    pub avatar_url: Option<String>,
    pub joined_at: DateTime<Utc>,
    pub is_self: bool,
    pub signing_keys: u64,
    pub project_count: u64,
    pub proposal_count: u64,
    pub projects: Vec<ProfileProject>,
    pub proposals: Vec<ProfileProposal>,
    pub activity: Vec<ProfileActivity>,
}

#[treat::schema]
pub struct ProfileProject {
    pub path: String,
    pub description: String,
    pub updated_at: DateTime<Utc>,
    pub open_proposals: i64,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct ProfileProposal {
    pub path: String,
    pub number: i32,
    pub title: String,
    pub state: ProposalState,
    pub updated_at: DateTime<Utc>,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy)]
pub enum ProfileActivityKind {
    OpenedIssue,
    OpenedProposal,
    ApprovedProposal,
    MergedProposal,
}

#[treat::schema]
pub struct ProfileActivity {
    pub id: String,
    pub kind: ProfileActivityKind,
    pub path: String,
    pub number: i32,
    pub title: String,
    pub at: DateTime<Utc>,
}

#[treat::schema]
pub struct EditProfileForm {
    #[check(max_length(80))]
    pub display_name: String,
    #[check(max_length(500))]
    pub bio: String,
}

#[treat::rpc(browser)]
pub async fn edit_profile(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<EditProfileForm>,
) -> ActionResult<()> {
    let viewer = viewer.user();
    let form = form.into_inner();
    let display_name = form.display_name.trim();
    if display_name.is_empty() {
        return Err(field_issue("empty_name", "Enter a display name")
            .at(treat::field!(EditProfileForm.display_name))
            .into());
    }
    user::ActiveModel {
        id: Unchanged(viewer.id.clone()),
        display_name: Set(display_name.to_owned()),
        bio: Set(form.bio.trim().to_owned()),
        profile_customized: Set(true),
        ..Default::default()
    }
    .update(&state.db)
    .await
    .map_err(treat::Error::from)?;
    Err(treat::redirect_local(format!("/@{}", viewer.username)).into())
}

/// Most usernames one [`user_avatars`] call looks up.
const MAX_AVATAR_LOOKUPS: usize = 200;

#[treat::schema]
pub struct UserAvatar {
    pub username: String,
    pub avatar_url: Option<String>,
}

/// The avatars of the users among `usernames`, for pages that name people (a proposal's author,
/// reviewers, and timeline), also to a visitor. Names that match no user are left out; past
/// [`MAX_AVATAR_LOOKUPS`] names, the rest are ignored.
#[treat::rpc]
pub async fn user_avatars(
    state: &AppState,
    _visitor: Extract<Visitor>,
    mut usernames: Vec<String>,
) -> treat::Result<Vec<UserAvatar>> {
    usernames.truncate(MAX_AVATAR_LOOKUPS);
    Ok(user::Entity::find()
        .filter(user::Column::Username.is_in(usernames))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|person| UserAvatar {
            username: person.username,
            avatar_url: person.avatar_url,
        })
        .collect())
}

#[treat::rpc]
pub async fn user_profile(
    state: &AppState,
    viewer: Extract<SignedIn>,
    username: String,
    section: ProfileSection,
) -> treat::Result<Option<Profile>> {
    let db = &state.db;
    let exact = user::Entity::find()
        .filter(user::Column::Username.eq(&username))
        .one(db)
        .await?;
    let person = match exact {
        Some(person) => person,
        None => {
            let matches = user::Entity::find_by_username_ci(&username)
                .limit(2)
                .all(db)
                .await?;
            let mut matches = matches.into_iter();
            match (matches.next(), matches.next()) {
                (Some(person), None) => person,
                _ => return Ok(None),
            }
        }
    };
    let id = &person.id;
    let viewer = &viewer.user().id;
    let is_self = viewer == id;
    let administered = project_collaborator::Entity::find()
        .select_only()
        .column(project_collaborator::Column::ProjectId)
        .filter(project_collaborator::Column::UserId.eq(id.clone()))
        .filter(project_collaborator::Column::PendingInvite.eq(false))
        .filter(
            project_collaborator::Column::Role.is_in([ProjectRole::Admin, ProjectRole::Maintainer]),
        );
    let maintained = project::Entity::find()
        .filter(project::Column::ParentId.is_null())
        .filter(access::readable_by(viewer))
        .filter(
            Condition::any()
                .add(project::Column::OwnerId.eq(id.clone()))
                .add(project::Column::Id.in_subquery(administered.into_query())),
        );
    let authored = proposal::Entity::find()
        .filter(proposal::Column::AuthorId.eq(id.clone()))
        .inner_join(work_item::Entity)
        .join(JoinType::InnerJoin, work_item::Relation::Project.def())
        .filter(access::readable_by(viewer));
    let (signing_keys, proposal_count, project_count) = tokio::try_join!(
        signing_key::Entity::find()
            .filter(signing_key::Column::UserId.eq(id.clone()))
            .count(db),
        authored.clone().count(db),
        maintained.clone().count(db),
    )?;

    let mut projects = Vec::new();
    let mut proposals = Vec::new();
    if section == ProfileSection::Projects && project_count > 0 {
        let project_ids = maintained
            .clone()
            .select_only()
            .column(project::Column::Id)
            .into_query();
        let maintained = maintained
            .order_by_desc(project::Column::UpdatedAt)
            .order_by_asc(project::Column::Path)
            .all(db)
            .await?;
        // The proposals of a subproject count for its parent, as in the project's header.
        let counted_for = Expr::cust("coalesce(projects.parent_id, projects.id)");
        let open_counts = proposal::Entity::find()
            .inner_join(work_item::Entity)
            .join(JoinType::InnerJoin, work_item::Relation::Project.def())
            .filter(proposal::Column::State.is_in([ProposalState::Draft, ProposalState::Open]))
            .filter(counted_for.clone().in_subquery(project_ids))
            .select_only()
            .column_as(counted_for.clone(), "project_id")
            .column_as(proposal::Column::Id.count(), "total")
            .group_by(counted_for)
            .into_tuple::<(ProjectId, i64)>()
            .all(db)
            .await?
            .into_iter()
            .collect::<HashMap<_, _>>();
        projects = maintained
            .into_iter()
            .map(|row| ProfileProject {
                open_proposals: open_counts.get(&row.id).copied().unwrap_or(0),
                path: row.path,
                description: row.description,
                updated_at: row.updated_at,
            })
            .collect();
    } else if section == ProfileSection::Proposals {
        proposals = authored
            .select_only()
            .column(project::Column::Path)
            .column_as(work_item::Column::ScopedId, "number")
            .column_as(proposal::Column::Name, "title")
            .column(proposal::Column::State)
            .column(proposal::Column::UpdatedAt)
            .order_by_desc(proposal::Column::UpdatedAt)
            .order_by_desc(proposal::Column::Id)
            .into_model::<ProfileProposal>()
            .all(db)
            .await?;
    }
    let activity = if section == ProfileSection::Proposals {
        Vec::new()
    } else {
        let limit = if section == ProfileSection::Projects {
            PROJECTS_ACTIVITY
        } else {
            ACTIVITY
        };
        recent_activity(state, viewer, id, limit).await?
    };
    Ok(Some(Profile {
        username: person.username,
        display_name: person.display_name,
        bio: person.bio,
        avatar_url: person.avatar_url,
        joined_at: person.created_at,
        is_self,
        signing_keys,
        project_count,
        proposal_count,
        projects,
        proposals,
        activity,
    }))
}

/// The latest activity of `user_id` in the projects that `viewer` may read.
async fn recent_activity(
    state: &AppState,
    viewer: &UserId,
    user_id: &UserId,
    limit: u64,
) -> Result<Vec<ProfileActivity>, DbErr> {
    use ProfileActivityKind::*;

    let db = &state.db;
    let issues = activity_rows(
        issue::Entity::find()
            .filter(issue::Column::AuthorId.eq(user_id.clone()))
            .inner_join(work_item::Entity),
        viewer,
        issue::Column::Id,
        issue::Column::Name,
        issue::Column::CreatedAt,
        limit,
    )
    .all(db);
    let opened = activity_rows(
        proposal::Entity::find()
            .filter(proposal::Column::AuthorId.eq(user_id.clone()))
            .inner_join(work_item::Entity),
        viewer,
        proposal::Column::Id,
        proposal::Column::Name,
        proposal::Column::CreatedAt,
        limit,
    )
    .all(db);
    let approved = activity_rows(
        proposal_review::Entity::find()
            .filter(proposal_review::Column::UserId.eq(user_id.clone()))
            .filter(proposal_review::Column::State.eq(ProposalReviewState::Approved))
            .inner_join(proposal::Entity)
            .join(JoinType::InnerJoin, proposal::Relation::WorkItem.def()),
        viewer,
        proposal_review::Column::Id,
        proposal::Column::Name,
        proposal_review::Column::CreatedAt,
        limit,
    )
    .all(db);
    let merged = activity_rows(
        proposal_event::Entity::find()
            .filter(proposal_event::Column::ActorId.eq(user_id.clone()))
            .filter(proposal_event::Column::Kind.eq(ProposalEventKind::StateChanged))
            .filter(
                Expr::cust("json_extract(proposal_events.payload, '$.to')")
                    .eq(ProposalState::Merged.as_str()),
            )
            .inner_join(proposal::Entity)
            .join(JoinType::InnerJoin, proposal::Relation::WorkItem.def()),
        viewer,
        proposal_event::Column::Id,
        proposal::Column::Name,
        proposal_event::Column::CreatedAt,
        limit,
    )
    .all(db);
    let (issues, opened, approved, merged) = tokio::try_join!(issues, opened, approved, merged)?;
    let mut activity: Vec<_> = [
        (OpenedIssue, issues),
        (OpenedProposal, opened),
        (ApprovedProposal, approved),
        (MergedProposal, merged),
    ]
    .into_iter()
    .flat_map(|(kind, rows)| {
        rows.into_iter().map(move |row| ProfileActivity {
            id: row.id,
            kind,
            path: row.path,
            number: row.number,
            title: row.title,
            at: row.at,
        })
    })
    .collect();
    activity.sort_unstable_by(|a, b| b.at.cmp(&a.at).then_with(|| b.id.cmp(&a.id)));
    activity.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    Ok(activity)
}

#[derive(FromQueryResult)]
struct ActivityRow {
    id: String,
    path: String,
    number: i32,
    title: String,
    at: DateTime<Utc>,
}

fn activity_rows<E: EntityTrait>(
    query: sea_orm::Select<E>,
    viewer: &UserId,
    id: E::Column,
    title: impl ColumnTrait,
    at: E::Column,
    limit: u64,
) -> sea_orm::Selector<sea_orm::SelectModel<ActivityRow>> {
    query
        .join(JoinType::InnerJoin, work_item::Relation::Project.def())
        .filter(access::readable_by(viewer))
        .select_only()
        .column_as(id, "id")
        .column_as(project::Column::Path, "path")
        .column_as(work_item::Column::ScopedId, "number")
        .column_as(title, "title")
        .column_as(at, "at")
        .order_by_desc(at)
        .order_by_desc(id)
        .limit(limit)
        .into_model()
}
