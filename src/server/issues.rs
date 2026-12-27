//! Project issue lists, guided creation, and discussion.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, JoinType,
    QueryFilter, QueryOrder, QuerySelect, RelationTrait, Set, TransactionSession, TransactionTrait,
    Value,
};
use shelter_proto::http::split_subproject_path;
use shelter_proto::rest::breaks_line;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue as field_issue;
use uuid::Uuid;

use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::db::next_work_item_scoped_id;
use crate::server::entities::{
    issue, issue_assignee, issue_type, issue_type_form_field, issue_type_label, issue_upvote,
    label, project, proposal, proposal_issue, thread_comment, user, work_item, work_item_label,
};
use crate::server::enums::{FormFieldType, IssueState, ProposalState, WorkItemKind};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::{self, can_maintain, maintainer_ids};
use crate::server::query::{PAGE_SIZE, Page, statement};
use crate::server::subprojects;
use crate::server::typeid::{
    IssueId, IssueTypeId, LabelId, ProjectId, ThreadCommentId, UserId, WorkItemId,
};
use crate::server::visitors;
use crate::server::work_item_search::{SearchSnippet, WorkItemSearch, ranked_ids};

#[treat::schema]
#[derive(FromQueryResult)]
pub struct IssueLabel {
    pub name: String,
    pub color: String,
    pub count: i64,
}

#[treat::schema]
pub struct IssueField {
    pub order: i32,
    pub label: String,
    pub description: Option<String>,
    pub required: bool,
    pub kind: FormFieldType,
    pub options: Vec<String>,
}

#[treat::schema]
pub struct IssueTemplate {
    pub key: String,
    pub name: String,
    pub description: String,
    pub form_title: String,
    pub form_intro: Option<String>,
    pub fields: Vec<IssueField>,
}

#[treat::schema]
pub struct IssueSummary {
    pub number: i32,
    pub title: String,
    pub author: String,
    pub created_at: DateTime<Utc>,
    pub votes: i64,
    pub voted: bool,
    pub replies: i64,
    pub linked_proposals: i64,
    pub labels: Vec<IssueLabel>,
    pub snippet: Option<SearchSnippet>,
}

#[treat::schema]
pub struct IssuePage {
    pub issues: Vec<IssueSummary>,
    pub templates: Vec<IssueTemplate>,
    pub labels: Vec<IssueLabel>,
    pub authors: Vec<String>,
    pub open: i64,
    pub closed: i64,
    pub more: bool,
}

/// The order of an issue list. `Relevance` ranks by the text search, and is `Votes` without one.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueSort {
    Relevance,
    Votes,
    Newest,
    Oldest,
    Replies,
}

#[treat::schema]
pub struct IssueQuery {
    pub state: IssueState,
    pub search: String,
    /// Labels an issue must all carry.
    pub labels: Vec<String>,
    pub author: String,
    pub sort: IssueSort,
    pub offset: i64,
}

#[treat::schema]
pub struct IssueAnswer {
    pub label: String,
    pub value: String,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct RelatedIssue {
    pub number: i32,
    pub title: String,
}

#[treat::schema]
pub struct IssueComment {
    pub id: String,
    pub author: String,
    pub avatar_url: Option<String>,
    pub body: String,
    pub created_at: DateTime<Utc>,
    pub is_maintainer: bool,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct IssuePerson {
    pub username: String,
    pub avatar_url: Option<String>,
    /// The user who made this assignment, or `None` for rows that predate attribution.
    pub assigned_by: Option<String>,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct IssueDetailLabel {
    pub name: String,
    pub color: String,
    /// Open issues of the project carrying this label.
    pub open_count: i64,
    /// When this issue got the label, or `None` while it is not attached.
    pub linked_at: Option<DateTime<Utc>>,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct IssueDetailProposal {
    pub number: i32,
    pub title: String,
    pub bookmark: String,
    pub state: ProposalState,
    pub linked: bool,
    pub linked_at: Option<DateTime<Utc>>,
}

/// What an issue is about, from its issue type or its labels. It drives the wording of the issue
/// page, and only a question takes a reply as its answer.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArticleKind {
    Bug,
    Feature,
    Question,
    Other,
}

#[treat::schema]
pub struct IssueDetail {
    pub summary: IssueSummary,
    pub state: IssueState,
    pub body: String,
    pub answers: Vec<IssueAnswer>,
    /// A page of the replies, oldest first ([`replies`]).
    pub comments: Vec<IssueComment>,
    /// The last reply of the page before this one, if there is one.
    pub earlier: Option<String>,
    /// There are replies after this page.
    pub later: bool,
    /// Who wrote the issue and its replies, in the order of their first one.
    pub participants: Vec<IssuePerson>,
    pub can_change_state: bool,
    pub article_kind: ArticleKind,
    /// The project-defined issue type name, when the issue was created from one.
    pub type_name: Option<String>,
    pub author_avatar: Option<String>,
    /// Whom the viewer can assign: a maintainer the people [`ASSIGNABLE_IDS`] names, anyone else
    /// themselves, if they are one of them.
    pub people: Vec<IssuePerson>,
    pub assignees: Vec<IssuePerson>,
    pub project_labels: Vec<IssueDetailLabel>,
    /// Draft and open proposals, plus any proposal already linked to this issue.
    pub proposals: Vec<IssueDetailProposal>,
    /// `None` for a visitor without an account.
    pub viewer: Option<String>,
    /// Upvotes in the last seven days.
    pub week_votes: i64,
    /// Position among the open issues by votes, or `None` while the project has no open issues.
    /// A closed issue keeps the place its votes would take.
    pub rank: Option<i64>,
    pub open_count: i64,
    /// The reply that answers the question, also when it is on another page.
    pub answer: Option<IssueComment>,
}

#[derive(FromQueryResult)]
struct IssueRow {
    number: i32,
    title: String,
    author: String,
    created_at: DateTime<Utc>,
    votes: i64,
    voted: bool,
    replies: i64,
    linked_proposals: i64,
    labels: String,
    hit_position: Option<i64>,
}

const ISSUE_COLUMNS: &str = "SELECT w.scoped_id AS number, i.name AS title, u.username AS author,
    i.created_at, (SELECT count(*) FROM issue_upvotes v WHERE v.issue_id = i.id) AS votes,
    EXISTS(SELECT 1 FROM issue_upvotes v WHERE v.issue_id = i.id AND v.user_id = ?) AS voted,
    (SELECT count(*) FROM thread_comments c WHERE c.work_item_id = w.id) AS replies,
    (SELECT count(*) FROM proposal_issues p WHERE p.issue_id = i.id) AS linked_proposals,
    coalesce((SELECT json_group_array(json_array(name, color)) FROM (
        SELECT l.name, l.color FROM work_item_labels wl JOIN labels l ON l.id = wl.label_id
        WHERE wl.work_item_id = w.id ORDER BY l.name
    )), '[]') AS labels";
const ISSUE_SCOPE: &str =
    "JOIN work_items w ON w.id = i.work_item_id JOIN users u ON u.id = i.author_id
     WHERE w.project_id = ?";

/// The people an issue can be assigned to: the project owner, accepted collaborators, whoever is
/// already assigned, and the viewer when they maintain the project (a server admin may be none
/// of the others). Its parameters are [`assignable_values`], which take the owner and the
/// collaborators from [`projects::governing_id`].
const ASSIGNABLE_IDS: &str = "SELECT owner_id FROM projects WHERE id = ?1
    UNION SELECT user_id FROM project_collaborators WHERE project_id = ?1 AND pending_invite = 0
    UNION SELECT user_id FROM issue_assignees WHERE issue_id = ?2
    UNION SELECT ?3 WHERE ?4";

fn assignable_values(
    project: &project::Model,
    issue: &IssueId,
    viewer: &UserId,
    viewer_maintains: bool,
) -> [Value; 4] {
    [
        projects::governing_id(project).as_str().into(),
        issue.as_str().into(),
        viewer.as_str().into(),
        viewer_maintains.into(),
    ]
}

async fn find_issue(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    number: i32,
) -> Result<Option<issue::Model>, DbErr> {
    issue::Entity::find()
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.eq(project_id.clone()))
        .filter(work_item::Column::ScopedId.eq(number))
        .one(db)
        .await
}

fn issue_not_found(number: i32) -> ApiError {
    ApiError::not_found("issue_not_found", format!("Issue #{number} not found"))
}

/// The project at `path`, which `viewer` may read, and its issue `number`.
async fn require_issue(
    db: &impl ConnectionTrait,
    viewer: &UserId,
    path: &str,
    number: i32,
) -> ApiResult<(project::Model, issue::Model)> {
    let project = access::readable(db, viewer, path).await?;
    let issue = find_issue(db, &project.id, number)
        .await?
        .ok_or_else(|| issue_not_found(number))?;
    Ok((project, issue))
}

/// The issue list of the project at `path`, or its issue `number`.
fn issues_href(path: &str, number: Option<i32>) -> treat::Result<treat::LocalPath> {
    let (owner, project) = path
        .split_once('/')
        .ok_or_else(|| treat::Error::internal(format!("bad project path {path:?}")))?;
    match number {
        Some(number) => treat::href!(
            "/[owner]/[project]/issues/[number]",
            owner = owner,
            project = project,
            number = number
        ),
        None => treat::href!(
            "/[owner]/[project]/issues",
            owner = owner,
            project = project
        ),
    }
}

/// The proposals of the project `project_id` and its subprojects that an issue page offers: those
/// linked to the issue `issue_id` first, then the other open and draft ones. `bookmark` is each
/// one's source ref.
async fn issue_proposals(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    issue_id: &IssueId,
) -> Result<Vec<IssueDetailProposal>, DbErr> {
    let family = subprojects::family_sql("?2");
    IssueDetailProposal::find_by_statement(statement(
        format!(
            "SELECT w.scoped_id AS number, p.name AS title, p.source_ref AS bookmark, p.state,
             EXISTS(SELECT 1 FROM proposal_issues pi
                 WHERE pi.proposal_id = p.id AND pi.issue_id = ?1) AS linked,
             (SELECT pi.created_at FROM proposal_issues pi
                 WHERE pi.proposal_id = p.id AND pi.issue_id = ?1) AS linked_at
             FROM proposals p JOIN work_items w ON w.id = p.work_item_id
             WHERE w.project_id IN {family} AND (p.state IN ('draft', 'open') OR EXISTS(
                 SELECT 1 FROM proposal_issues pi WHERE pi.proposal_id = p.id AND pi.issue_id = ?1))
             ORDER BY linked DESC, p.updated_at DESC, w.scoped_id DESC"
        ),
        [issue_id.as_str().into(), project_id.as_str().into()],
    ))
    .all(db)
    .await
}

impl IssueRow {
    fn into_summary(self, snippet: Option<SearchSnippet>) -> ApiResult<IssueSummary> {
        let labels = serde_json::from_str::<Vec<(String, String)>>(&self.labels)
            .map_err(|err| ApiError::internal(format!("Reading issue labels: {err}")))?
            .into_iter()
            .map(|(name, color)| IssueLabel {
                name,
                color,
                count: 0,
            })
            .collect();
        Ok(IssueSummary {
            number: self.number,
            title: self.title,
            author: self.author,
            created_at: self.created_at,
            votes: self.votes,
            voted: self.voted,
            replies: self.replies,
            linked_proposals: self.linked_proposals,
            labels,
            snippet,
        })
    }
}

/// The `AND` clauses of an issue query, with their values.
#[derive(Default)]
struct Filters {
    sql: String,
    values: Vec<Value>,
}

impl Filters {
    fn and(&mut self, clause: &str, value: impl Into<Value>) {
        self.sql.push_str(" AND ");
        self.sql.push_str(clause);
        self.values.push(value.into());
    }

    fn label(&mut self, name: &str) {
        self.and(
            "EXISTS(SELECT 1 FROM work_item_labels wl JOIN labels l ON l.id = wl.label_id
                 WHERE wl.work_item_id = w.id AND lower(l.name) = lower(?))",
            name,
        );
    }

    fn author(&mut self, name: &str) {
        self.and("lower(u.username) = lower(?)", name.trim_start_matches('@'));
    }

    /// Adds the filter that the search term `term` names (`label:`, `author:`, `votes:>N`,
    /// `#N`), or tells that it is a text term.
    fn search_term(&mut self, term: &str) -> bool {
        if let Some(name) = term.strip_prefix("label:").filter(|s| !s.is_empty()) {
            self.label(name);
        } else if let Some(name) = term.strip_prefix("author:").filter(|s| !s.is_empty()) {
            self.author(name);
        } else if let Some(votes) = term
            .strip_prefix("votes:>")
            .and_then(|s| s.parse::<u32>().ok())
        {
            self.and(
                "(SELECT count(*) FROM issue_upvotes v WHERE v.issue_id = i.id) > ?",
                i64::from(votes),
            );
        } else if let Some(number) = term.strip_prefix('#').and_then(|s| s.parse::<i32>().ok()) {
            self.and("w.scoped_id = ?", number);
        } else {
            return false;
        }
        true
    }
}

async fn issue_rows<'a>(
    db: &impl ConnectionTrait,
    search: &WorkItemSearch,
    viewer: impl Into<Option<&'a UserId>>,
    project: &ProjectId,
    query: &IssueQuery,
    limit: i64,
) -> ApiResult<Vec<IssueSummary>> {
    let mut filters = Filters::default();
    let mut text = String::new();
    let mut in_phrase = false;
    for term in query.search.split_whitespace() {
        if !in_phrase && !term.contains('"') && filters.search_term(term) {
            continue;
        }
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(term);
        if term.bytes().filter(|&byte| byte == b'"').count() % 2 != 0 {
            in_phrase = !in_phrase;
        }
    }
    for label in &query.labels {
        filters.label(label);
    }
    if !query.author.is_empty() {
        filters.author(&query.author);
    }

    let viewer = viewer.into().map(|viewer| viewer.as_str().to_owned());
    let mut values = vec![viewer.into()];
    let (mut sql, mut hits) = if text.is_empty() {
        (
            format!("{ISSUE_COLUMNS}, NULL AS hit_position FROM issues i {ISSUE_SCOPE}"),
            Vec::new(),
        )
    } else {
        let hits = search.issues(project, &text).await?;
        if hits.is_empty() {
            return Ok(Vec::new());
        }
        // Join authoritative rows and filter before LIMIT/OFFSET.
        values.push(ranked_ids(&hits).map_err(ApiError::internal)?.into());
        (
            format!(
                "{ISSUE_COLUMNS}, hit.key AS hit_position
                     FROM json_each(?) hit CROSS JOIN issues i ON i.id = hit.value {ISSUE_SCOPE}"
            ),
            hits,
        )
    };
    values.extend([project.as_str().into(), query.state.as_str().into()]);
    sql.push_str(" AND i.state = ?");
    sql.push_str(&filters.sql);
    values.extend(filters.values);
    sql.push_str(match query.sort {
        IssueSort::Newest => " ORDER BY i.created_at DESC, w.scoped_id DESC",
        IssueSort::Oldest => " ORDER BY i.created_at, w.scoped_id",
        IssueSort::Replies => " ORDER BY replies DESC, w.scoped_id DESC",
        IssueSort::Relevance if !hits.is_empty() => " ORDER BY hit_position",
        IssueSort::Relevance | IssueSort::Votes => " ORDER BY votes DESC, w.scoped_id DESC",
    });
    sql.push_str(" LIMIT ? OFFSET ?");
    values.extend([limit.into(), Page::at(query.offset).offset.into()]);
    IssueRow::find_by_statement(statement(sql, values))
        .all(db)
        .await?
        .into_iter()
        .map(|row| {
            let snippet = row
                .hit_position
                .map(|position| SearchSnippet::from_hit(&mut hits[position as usize]));
            row.into_summary(snippet)
        })
        .collect()
}

#[derive(FromQueryResult)]
struct IssueAuthor {
    username: String,
}

#[derive(FromQueryResult)]
struct IssueCount {
    state: IssueState,
    count: i64,
}

#[treat::rpc]
pub async fn project_issues(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    query: IssueQuery,
) -> ApiResult<IssuePage> {
    if query.search.len() > 512
        || query.labels.len() > 20
        || query.labels.iter().any(|label| label.len() > 256)
        || query.author.len() > 128
    {
        return Err(ApiError::bad_request(
            "bad_search",
            "Issue search is too long",
        ));
    }
    // Each search, and each set of filters, is a page of its own.
    let narrowed = !query.search.is_empty() || !query.author.is_empty() || query.labels.len() > 1;
    if narrowed && visitor.user().is_none() {
        visitor.fail_page();
        return Err(access::sign_in_required());
    }
    let (path, _permit) = visitors::page_read(state, &visitor, &path).await?;
    let db = &state.db;
    let project = access::readable(db, visitor.id(), path.as_str()).await?;
    let rows = issue_rows(
        db,
        &state.work_item_search,
        visitor.id(),
        &project.id,
        &query,
        PAGE_SIZE + 1,
    )
    .await?;
    let more = rows.len() > PAGE_SIZE as usize;
    let issues = rows.into_iter().take(PAGE_SIZE as usize).collect();
    let labels = IssueLabel::find_by_statement(statement(
        "SELECT l.name, l.color, count(i.id) AS count FROM labels l
         LEFT JOIN work_item_labels wl ON wl.label_id = l.id
         LEFT JOIN issues i ON i.work_item_id = wl.work_item_id AND i.state = ?
         WHERE l.project_id = ? GROUP BY l.id ORDER BY count DESC, l.name",
        [query.state.as_str().into(), project.id.as_str().into()],
    ))
    .all(db)
    .await?;
    let authors = IssueAuthor::find_by_statement(statement(
        "SELECT DISTINCT u.username FROM users u JOIN issues i ON i.author_id = u.id
         JOIN work_items w ON w.id = i.work_item_id WHERE w.project_id = ? ORDER BY u.username",
        [project.id.as_str().into()],
    ))
    .all(db)
    .await?
    .into_iter()
    .map(|row| row.username)
    .collect();
    let counts = IssueCount::find_by_statement(statement(
        "SELECT i.state, count(*) AS count FROM issues i JOIN work_items w ON w.id = i.work_item_id
         WHERE w.project_id = ? GROUP BY i.state",
        [project.id.as_str().into()],
    ))
    .all(db)
    .await?;
    let count = |state| {
        counts
            .iter()
            .find(|row| row.state == state)
            .map_or(0, |row| row.count)
    };
    Ok(IssuePage {
        issues,
        templates: templates(db, &project.id).await?,
        labels,
        authors,
        open: count(IssueState::Open),
        closed: count(IssueState::Closed),
        more,
    })
}

/// The default color of a label that issue creation adds: red for `bug`, purple for `feature`,
/// blue otherwise.
fn label_color(name: &str) -> &'static str {
    match name.to_ascii_lowercase().as_str() {
        "bug" => "#ba535b",
        "feature" => "#7861ad",
        _ => "#547b98",
    }
}

fn field(order: i32, label: &str, kind: FormFieldType, required: bool) -> IssueField {
    IssueField {
        order,
        label: label.into(),
        description: None,
        required,
        kind,
        options: Vec::new(),
    }
}

/// The built-in template keys, in the order guided creation offers them.
pub(crate) const BUILTIN_KEYS: [&str; 3] = ["bug", "feature", "question"];

/// An issue type as guided creation uses it, before mapping to the wire [`IssueTemplate`].
pub(crate) struct EffectiveTemplate {
    pub key: String,
    /// The saved `issue_types` row, or `None` for an untouched built-in template.
    pub type_id: Option<IssueTypeId>,
    pub name: String,
    pub description: String,
    pub form_title: String,
    pub form_intro: Option<String>,
    /// Label names attached to new issues of this type.
    pub labels: Vec<String>,
    pub fields: Vec<IssueField>,
}

/// The stable ID a built-in template takes when a maintainer edits it, so the row stays
/// recognizable as that default even after its name changes.
pub(crate) fn builtin_type_id(project: &ProjectId, key: &str) -> IssueTypeId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"shelter:settings:issue-type:v1");
    hasher.update(project.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(key.as_bytes());
    let hash = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    // A conventional UUID version and variant keep the value a valid TypeID.
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    IssueTypeId::from_uuid(Uuid::from_bytes(bytes))
}

/// The built-in key of a materialized default type, or `None` for a custom type.
pub(crate) fn builtin_key_for(project: &ProjectId, id: &IssueTypeId) -> Option<&'static str> {
    BUILTIN_KEYS
        .into_iter()
        .find(|key| builtin_type_id(project, key) == *id)
}

fn builtin_template(key: &str) -> EffectiveTemplate {
    use FormFieldType::{LongText, ShortText};
    let (name, description, fields) = match key {
        "bug" => (
            "Report a bug",
            "Is something not working like you’d expect?",
            vec![
                field(0, "Steps to reproduce", LongText, true),
                field(1, "Expected behavior", LongText, true),
                field(2, "Actual behavior", LongText, true),
                field(3, "Version", ShortText, false),
            ],
        ),
        "feature" => (
            "Suggest a feature",
            "Would you like something improved?",
            vec![
                field(0, "Problem to solve", LongText, true),
                field(1, "Suggested change", LongText, true),
            ],
        ),
        _ => (
            "Ask a question",
            "Just need some help from a maintainer?",
            vec![field(0, "What have you tried?", LongText, false)],
        ),
    };
    EffectiveTemplate {
        key: key.into(),
        type_id: None,
        name: name.into(),
        description: description.into(),
        form_title: name.into(),
        form_intro: None,
        labels: vec![key.into()],
        fields,
    }
}

async fn effective_from_model(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    model: issue_type::Model,
    builtin_key: Option<&'static str>,
) -> Result<EffectiveTemplate, DbErr> {
    let fields = issue_type_form_field::Entity::find()
        .filter(issue_type_form_field::Column::IssueTypeId.eq(model.id.clone()))
        .order_by_asc(issue_type_form_field::Column::Order)
        .all(db)
        .await?
        .into_iter()
        .map(|f| IssueField {
            order: f.order,
            label: f.label,
            description: f.description,
            required: f.required,
            kind: f.field_type,
            options: f
                .options
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
        })
        .collect();
    let label_ids = issue_type_label::Entity::find()
        .select_only()
        .column(issue_type_label::Column::LabelId)
        .filter(issue_type_label::Column::IssueTypeId.eq(model.id.clone()))
        .into_tuple::<LabelId>()
        .all(db)
        .await?;
    let mut labels = label::Entity::find()
        .select_only()
        .column(label::Column::Name)
        .filter(label::Column::Id.is_in(label_ids))
        .filter(label::Column::ProjectId.eq(project.clone()))
        .into_tuple::<String>()
        .all(db)
        .await?;
    labels.sort_by_key(|name| name.to_lowercase());
    let type_id = model.id;
    Ok(EffectiveTemplate {
        key: builtin_key
            .map(str::to_owned)
            .unwrap_or_else(|| type_id.as_str().to_owned()),
        type_id: Some(type_id),
        name: model.name,
        description: model.description,
        form_title: model.form_title,
        form_intro: model.form_intro,
        labels,
        fields,
    })
}

/// The effective issue types of `project`: every unchanged built-in template in its usual place,
/// materialized defaults where they were edited, then custom types in creation order.
pub(crate) async fn effective_templates(
    db: &impl ConnectionTrait,
    project: &ProjectId,
) -> Result<Vec<EffectiveTemplate>, DbErr> {
    let rows = issue_type::Entity::find()
        .filter(issue_type::Column::ProjectId.eq(project.clone()))
        .order_by_asc(issue_type::Column::CreatedAt)
        .order_by_asc(issue_type::Column::Name)
        .all(db)
        .await?;
    let mut materialized = HashMap::new();
    let mut custom = Vec::new();
    for row in rows {
        match builtin_key_for(project, &row.id) {
            Some(_) => {
                materialized.insert(row.id.clone(), row);
            }
            None => custom.push(row),
        }
    }
    let mut result = Vec::with_capacity(BUILTIN_KEYS.len() + custom.len());
    for key in BUILTIN_KEYS {
        let id = builtin_type_id(project, key);
        match materialized.remove(&id) {
            Some(model) => result.push(effective_from_model(db, project, model, Some(key)).await?),
            None => result.push(builtin_template(key)),
        }
    }
    for model in custom {
        result.push(effective_from_model(db, project, model, None).await?);
    }
    Ok(result)
}

pub(crate) async fn templates(
    db: &impl ConnectionTrait,
    project: &ProjectId,
) -> Result<Vec<IssueTemplate>, DbErr> {
    Ok(effective_templates(db, project)
        .await?
        .into_iter()
        .map(|template| IssueTemplate {
            key: template.key,
            name: template.name,
            description: template.description,
            form_title: template.form_title,
            form_intro: template.form_intro,
            fields: template.fields,
        })
        .collect())
}

#[derive(FromQueryResult)]
struct CommentRow {
    id: String,
    author: String,
    author_id: UserId,
    avatar_url: Option<String>,
    body: String,
    created_at: DateTime<Utc>,
}

impl CommentRow {
    fn into_comment(self, maintainers: &HashSet<UserId>) -> IssueComment {
        IssueComment {
            is_maintainer: maintainers.contains(&self.author_id),
            id: self.id,
            author: self.author,
            avatar_url: self.avatar_url,
            body: self.body,
            created_at: self.created_at,
        }
    }
}

const COMMENT_COLUMNS: &str = "SELECT c.id, u.username AS author, c.author_id, u.avatar_url,
    c.content AS body, c.created_at FROM thread_comments c JOIN users u ON u.id = c.author_id";

/// A page has at most [`PAGE_SIZE`] replies, and fewer when their text is longer than that together:
/// every page of the server waits while one is rendered.
const MAX_REPLY_BYTES: usize = 128 << 10;

/// How many of the texts with these `lengths` a page takes, at least one: [`PAGE_SIZE`], or as many as
/// fit in [`MAX_REPLY_BYTES`].
pub(crate) fn page_length(lengths: impl Iterator<Item = usize>) -> usize {
    let mut bytes = 0;
    let fitting = lengths.take(PAGE_SIZE as usize).take_while(|length| {
        bytes += length;
        bytes <= MAX_REPLY_BYTES
    });
    fitting.count().max(1)
}

/// The last replies of the work item `item` up to the one with the ID `until`, newest first, and the
/// ID of the one before them.
async fn replies(
    db: &impl ConnectionTrait,
    item: &WorkItemId,
    until: Option<&str>,
) -> Result<(Vec<CommentRow>, Option<String>), DbErr> {
    let mut rows = CommentRow::find_by_statement(statement(
        format!(
            "{COMMENT_COLUMNS} WHERE c.work_item_id = ?1 AND (?2 IS NULL OR (c.created_at, c.id) <= (
                 SELECT created_at, id FROM thread_comments WHERE id = ?2 AND work_item_id = ?1))
             ORDER BY c.created_at DESC, c.id DESC LIMIT ?3"
        ),
        [
            item.as_str().into(),
            until.map(str::to_owned).into(),
            (PAGE_SIZE + 1).into(),
        ],
    ))
    .all(db)
    .await?;
    let shown = page_length(rows.iter().map(|row| row.body.len()));
    let earlier = rows.get(shown).map(|row| row.id.clone());
    rows.truncate(shown);
    Ok((rows, earlier))
}

#[derive(FromQueryResult)]
struct CountRow {
    count: i64,
}

fn article_kind(type_name: Option<&str>, labels: &[IssueLabel]) -> ArticleKind {
    let classify = |name: &str| match name.to_ascii_lowercase() {
        name if name.contains("bug") || name.contains("crash") => Some(ArticleKind::Bug),
        name if name.contains("feature") || name.contains("enhancement") => {
            Some(ArticleKind::Feature)
        }
        name if name.contains("question") || name.contains("support") => {
            Some(ArticleKind::Question)
        }
        _ => None,
    };
    type_name
        .and_then(classify)
        .or_else(|| labels.iter().find_map(|label| classify(&label.name)))
        .unwrap_or(ArticleKind::Other)
}

async fn issue_type_name(
    db: &impl ConnectionTrait,
    issue: &issue::Model,
) -> Result<Option<String>, DbErr> {
    let Some(id) = &issue.issue_type_id else {
        return Ok(None);
    };
    Ok(issue_type::Entity::find_by_id(id.clone())
        .one(db)
        .await?
        .map(|model| model.name))
}

/// The issue `number` with its last replies, or with the page that ends with the reply `reply`, if
/// that isn't one of the last.
#[treat::rpc]
pub async fn issue_detail(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    number: i32,
    reply: Option<String>,
) -> ApiResult<Option<IssueDetail>> {
    let (path, _permit) = visitors::page_read(state, &visitor, &path).await?;
    let db = &state.db;
    let viewer = visitor.user();
    let project = access::readable(db, visitor.id(), path.as_str()).await?;
    let Some(issue) = find_issue(db, &project.id, number).await? else {
        return Ok(None);
    };
    let summary = IssueRow::find_by_statement(statement(
        format!(
            "{ISSUE_COLUMNS}, NULL AS hit_position FROM issues i {ISSUE_SCOPE} AND w.scoped_id = ?"
        ),
        [
            visitor.id().map(|id| id.as_str().to_owned()).into(),
            project.id.as_str().into(),
            number.into(),
        ],
    ))
    .one(db)
    .await?
    .ok_or_else(|| issue_not_found(number))?
    .into_summary(None)?;

    let maintainers = maintainer_ids(db, &project).await?;
    let item = &issue.work_item_id;
    let (mut page, mut earlier) = replies(db, item, None).await?;
    let mut later = false;
    if let Some(reply) = reply
        && earlier.is_some()
        && page.iter().all(|row| row.id != reply)
    {
        let (older, before) = replies(db, item, Some(&reply)).await?;
        if !older.is_empty() {
            (page, earlier, later) = (older, before, true);
        }
    }
    let comments: Vec<_> = page
        .into_iter()
        .rev()
        .map(|row| row.into_comment(&maintainers))
        .collect();
    let answer = match &issue.answer_comment_id {
        Some(id) => CommentRow::find_by_statement(statement(
            format!("{COMMENT_COLUMNS} WHERE c.id = ?"),
            [id.as_str().into()],
        ))
        .one(db)
        .await?
        .map(|row| row.into_comment(&maintainers)),
        None => None,
    };
    let participants = IssuePerson::find_by_statement(statement(
        "SELECT u.username, u.avatar_url, NULL AS assigned_by FROM (
             SELECT ?1 AS id, '' AS at
             UNION ALL SELECT author_id, min(created_at) FROM thread_comments
                 WHERE work_item_id = ?2 AND author_id <> ?1 GROUP BY author_id
         ) p JOIN users u ON u.id = p.id ORDER BY p.at, u.username",
        [issue.author_id.as_str().into(), item.as_str().into()],
    ))
    .all(db)
    .await?;
    let viewer_maintains = viewer.is_some_and(|viewer| maintainers.contains(&viewer.id));
    let people = match viewer {
        Some(viewer) => {
            let sql = format!(
                "SELECT u.username, u.avatar_url, NULL AS assigned_by FROM users u
                 WHERE u.id IN ({ASSIGNABLE_IDS}) AND (?4 OR u.id = ?3) ORDER BY u.username"
            );
            let values = assignable_values(&project, &issue.id, &viewer.id, viewer_maintains);
            IssuePerson::find_by_statement(statement(sql, values))
                .all(db)
                .await?
        }
        None => Vec::new(),
    };
    let assignees = IssuePerson::find_by_statement(statement(
        "SELECT u.username, u.avatar_url, ab.username AS assigned_by
         FROM issue_assignees a JOIN users u ON u.id = a.user_id
         LEFT JOIN users ab ON ab.id = a.assigned_by
         WHERE a.issue_id = ? ORDER BY a.created_at, u.username",
        [issue.id.as_str().into()],
    ))
    .all(db)
    .await?;
    let project_labels = IssueDetailLabel::find_by_statement(statement(
        "SELECT l.name, l.color,
         (SELECT count(*) FROM work_item_labels wl2 JOIN issues i2 ON i2.work_item_id = wl2.work_item_id
          WHERE wl2.label_id = l.id AND i2.state = 'open') AS open_count,
         wl.created_at AS linked_at
         FROM labels l LEFT JOIN work_item_labels wl
             ON wl.label_id = l.id AND wl.work_item_id = ?
         WHERE l.project_id = ? ORDER BY l.name",
        [
            issue.work_item_id.as_str().into(),
            project.id.as_str().into(),
        ],
    ))
    .all(db)
    .await?;
    let mut proposals = issue_proposals(db, &project.id, &issue.id).await?;
    if viewer.is_none() {
        // The others are choices for a link.
        proposals.retain(|proposal| proposal.linked);
    }
    let week_votes = CountRow::find_by_statement(statement(
        "SELECT count(*) AS count FROM issue_upvotes
         WHERE issue_id = ? AND created_at >= ?",
        [
            issue.id.as_str().into(),
            (Utc::now() - Duration::days(7)).into(),
        ],
    ))
    .one(db)
    .await?
    .map_or(0, |row| row.count);
    let open_count = CountRow::find_by_statement(statement(
        "SELECT count(*) AS count FROM issues i JOIN work_items w ON w.id = i.work_item_id
         WHERE w.project_id = ? AND i.state = 'open'",
        [project.id.as_str().into()],
    ))
    .one(db)
    .await?
    .map_or(0, |row| row.count);
    // A closed issue keeps the place its votes would take among the open ones; a project with no
    // open issues has no rank to show.
    let rank = CountRow::find_by_statement(statement(
        "SELECT count(*) + 1 AS count FROM issues i JOIN work_items w ON w.id = i.work_item_id
         WHERE w.project_id = ? AND i.state = 'open' AND (
             SELECT count(*) FROM issue_upvotes v WHERE v.issue_id = i.id) > (
             SELECT count(*) FROM issue_upvotes v WHERE v.issue_id = ?)",
        [project.id.as_str().into(), issue.id.as_str().into()],
    ))
    .one(db)
    .await?
    .map(|row| row.count)
    .filter(|_| open_count > 0);
    let type_name = issue_type_name(db, &issue).await?;
    let can_change_state =
        viewer.is_some_and(|viewer| issue.author_id == viewer.id) || viewer_maintains;
    let answers = issue
        .form_values
        .and_then(|v| serde_json::from_value::<Vec<(String, String)>>(v).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|(label, value)| IssueAnswer { label, value })
        .collect();
    Ok(Some(IssueDetail {
        article_kind: article_kind(type_name.as_deref(), &summary.labels),
        type_name,
        author_avatar: author_avatar(db, &issue.author_id).await?,
        summary,
        state: issue.state,
        body: issue.body,
        answers,
        comments,
        earlier,
        later,
        participants,
        can_change_state,
        people,
        assignees,
        project_labels,
        proposals,
        viewer: viewer.map(|viewer| viewer.username.clone()),
        week_votes,
        rank,
        open_count,
        answer,
    }))
}

async fn author_avatar(db: &impl ConnectionTrait, id: &UserId) -> Result<Option<String>, DbErr> {
    Ok(user::Entity::find_by_id(id.clone())
        .one(db)
        .await?
        .and_then(|user| user.avatar_url))
}

/// Whether `viewer` may manage `issue` of the project `project_id`: its author, or a maintainer.
async fn can_change_state(
    db: &impl ConnectionTrait,
    viewer: &user::Model,
    project_id: &ProjectId,
    issue: &issue::Model,
) -> Result<bool, DbErr> {
    Ok(issue.author_id == viewer.id || can_maintain(db, project_id, viewer).await?)
}

/// The review step suggests a few closed issues with matching title words.
#[treat::rpc(browser)]
pub async fn related_issues(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    title: String,
) -> ApiResult<Vec<RelatedIssue>> {
    if title.chars().count() > 160 {
        return Err(ApiError::bad_request(
            "bad_title",
            "Issue title is too long",
        ));
    }
    let terms: Vec<&str> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 4)
        .take(6)
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let project = access::readable(&state.db, &viewer.user().id, &path).await?;
    let matches = vec!["instr(lower(i.name), lower(?)) > 0"; terms.len()].join(" OR ");
    let values =
        std::iter::once(project.id.as_str().into()).chain(terms.into_iter().map(Value::from));
    Ok(RelatedIssue::find_by_statement(statement(
        format!(
            "SELECT w.scoped_id AS number, i.name AS title FROM issues i
             JOIN work_items w ON w.id = i.work_item_id
             WHERE w.project_id = ? AND i.state = 'closed' AND ({matches})
             ORDER BY i.updated_at DESC LIMIT 3"
        ),
        values,
    ))
    .all(&state.db)
    .await?)
}

/// The answer to the field with the label `label` of an issue type's form: `text` for a text or
/// select field, `checked` for a checkbox. No two fields of a form have the same label.
#[treat::schema]
pub struct IssueAnswerInput {
    pub label: String,
    #[check(max_bytes(32000))]
    pub text: String,
    pub checked: bool,
}

#[treat::schema]
pub struct CreateIssueForm {
    pub path: String,
    pub template: String,
    #[check(non_empty, max_chars(160))]
    pub title: String,
    #[check(max_bytes(32000))]
    pub body: String,
    /// The server supplies the labels and the required fields.
    #[check(max_items(64))]
    pub answers: Vec<IssueAnswerInput>,
}

/// The `(label, value)` pairs of the answers to `template`'s fields, or the message of the first
/// wrong answer. The form may have changed since the answers were written.
fn validate_answers(
    template: &EffectiveTemplate,
    answers: &[IssueAnswerInput],
) -> Result<Vec<(String, String)>, String> {
    let changed = || "Issue fields changed; reopen the form".to_owned();
    let mut given: HashMap<&str, &IssueAnswerInput> = HashMap::with_capacity(answers.len());
    for answer in answers {
        if given.insert(&answer.label, answer).is_some() {
            return Err(changed());
        }
    }
    let mut result = Vec::new();
    for f in &template.fields {
        let value = match (f.kind, given.remove(f.label.as_str())) {
            (_, None) => String::new(),
            (kind, Some(answer))
                if answer.checked && kind != FormFieldType::Checkbox
                    || !answer.text.is_empty() && kind == FormFieldType::Checkbox =>
            {
                return Err(changed());
            }
            (FormFieldType::Checkbox, Some(answer)) => {
                if answer.checked { "Yes" } else { "" }.to_owned()
            }
            (FormFieldType::Select, Some(answer))
                if !answer.text.is_empty() && !f.options.contains(&answer.text) =>
            {
                return Err(format!("Choose an option for {}", f.label));
            }
            (_, Some(answer)) => answer.text.trim().to_owned(),
        };
        if value.is_empty() {
            if f.required {
                return Err(format!("{} is required", f.label));
            }
        } else {
            result.push((f.label.clone(), value));
        }
    }
    if !given.is_empty() {
        return Err(changed());
    }
    Ok(result)
}

#[treat::rpc(browser)]
pub async fn create_issue(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<CreateIssueForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let number = insert_issue(&state.db, &viewer.user().id, &form).await?;
    state.live.touch(&form.path).await;
    Err(treat::redirect_local(issues_href(&form.path, Some(number))?).into())
}

/// `title` trimmed, as the new title of an issue: one line of text without control characters, or
/// the issue of the form field that has it.
fn new_title(title: &str) -> Result<&str, treat::schema::Issue> {
    let title = title.trim();
    if title.is_empty() {
        Err(field_issue("empty_title", "Enter a title"))
    } else if title.contains(breaks_line) {
        Err(field_issue(
            "bad_title",
            "A title can’t contain line breaks, tabs, or other control characters",
        ))
    } else {
        Ok(title)
    }
}

async fn insert_issue(
    db: &(impl ConnectionTrait + TransactionTrait),
    viewer: &UserId,
    form: &CreateIssueForm,
) -> ActionResult<i32> {
    let title =
        new_title(&form.title).map_err(|issue| issue.at(treat::field!(CreateIssueForm.title)))?;
    let project = access::readable(db, viewer, &form.path).await?;
    if let Some((parent, _)) = split_subproject_path(&project.path) {
        return Err(ApiError::bad_request(
            "no_issues",
            format!(
                "{} has no issues of its own. Open one in {parent}.",
                project.path
            ),
        )
        .into());
    }
    let template = effective_templates(db, &project.id)
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .find(|t| t.key == form.template)
        .ok_or_else(|| {
            field_issue("bad_template", "Choose an issue type from this project")
                .at(treat::field!(CreateIssueForm.template))
        })?;
    let answers = validate_answers(&template, &form.answers).map_err(|message| {
        field_issue("bad_answer", message).at(treat::field!(CreateIssueForm.answers))
    })?;
    Ok(write_issue(
        db,
        viewer,
        &project,
        &template,
        title,
        form.body.trim(),
        answers,
    )
    .await?)
}

/// The labels `names` of `project`, which differ in more than case. Those that it has in no case are
/// created. `tx` holds the write lock.
pub(crate) async fn label_ids(
    tx: &impl ConnectionTrait,
    project: &ProjectId,
    names: &[String],
) -> Result<Vec<LabelId>, DbErr> {
    let known: HashMap<String, LabelId> = label::Entity::find()
        .filter(label::Column::ProjectId.eq(project.clone()))
        .all(tx)
        .await?
        .into_iter()
        .map(|row| (row.name.to_lowercase(), row.id))
        .collect();
    let mut ids = Vec::with_capacity(names.len());
    for name in names {
        if let Some(id) = known.get(&name.to_lowercase()) {
            ids.push(id.clone());
            continue;
        }
        let created = label::ActiveModel {
            id: Set(LabelId::new()),
            project_id: Set(project.clone()),
            name: Set(name.clone()),
            description: Set(String::new()),
            color: Set(label_color(name).into()),
            created_at: Set(Utc::now()),
        };
        ids.push(created.insert(tx).await?.id);
    }
    Ok(ids)
}

async fn write_issue(
    db: &(impl ConnectionTrait + TransactionTrait),
    viewer: &UserId,
    project: &project::Model,
    template: &EffectiveTemplate,
    title: &str,
    body: &str,
    answers: Vec<(String, String)>,
) -> ApiResult<i32> {
    let tx = db.begin().await?;
    let work_item_id = WorkItemId::new();
    let now = Utc::now();
    let number = next_work_item_scoped_id(&tx, &project.id).await?;
    work_item::ActiveModel {
        id: Set(work_item_id.clone()),
        project_id: Set(project.id.clone()),
        scoped_id: Set(number),
        kind: Set(WorkItemKind::Issue),
        created_at: Set(now),
    }
    .insert(&tx)
    .await?;
    issue::ActiveModel {
        id: Set(IssueId::new()),
        work_item_id: Set(work_item_id.clone()),
        author_id: Set(viewer.clone()),
        issue_type_id: Set(template.type_id.clone()),
        name: Set(title.into()),
        body: Set(body.into()),
        form_values: Set(Some(serde_json::json!(answers))),
        answer_comment_id: Set(None),
        state: Set(IssueState::Open),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&tx)
    .await?;
    // A default template that was never edited has no saved label yet, so its single label is
    // created on first use; a customized type supplies its own default labels.
    let labels = label_ids(&tx, &project.id, &template.labels).await?;
    if !labels.is_empty() {
        work_item_label::Entity::insert_many(labels.into_iter().map(|label| {
            work_item_label::ActiveModel {
                work_item_id: Set(work_item_id.clone()),
                label_id: Set(label),
                created_at: Set(now),
            }
        }))
        .exec(&tx)
        .await?;
    }
    tx.commit().await?;
    Ok(number)
}

#[treat::schema]
pub struct IssueVoteForm {
    pub path: String,
    pub number: i32,
    pub voted: bool,
}

#[treat::rpc(browser)]
pub async fn vote_on_issue(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<IssueVoteForm>,
) -> ApiResult<()> {
    let form = form.into_inner();
    let (_, issue) = require_issue(&state.db, &viewer.user().id, &form.path, form.number).await?;
    set_vote(&state.db, &viewer.user().id, issue.id, form.voted).await?;
    state.live.touch(&form.path).await;
    Ok(())
}

async fn set_vote(
    db: &impl ConnectionTrait,
    viewer: &UserId,
    issue_id: IssueId,
    voted: bool,
) -> Result<(), DbErr> {
    if voted {
        issue_upvote::Entity::insert(issue_upvote::ActiveModel {
            issue_id: Set(issue_id),
            user_id: Set(viewer.clone()),
            created_at: Set(Utc::now()),
        })
        .on_conflict_do_nothing()
        .exec(db)
        .await?;
    } else {
        issue_upvote::Entity::delete_by_id((issue_id, viewer.clone()))
            .exec(db)
            .await?;
    }
    Ok(())
}

#[treat::schema]
pub struct IssueCommentForm {
    pub path: String,
    pub number: i32,
    #[check(non_empty, max_bytes(32000))]
    pub body: String,
}

#[treat::rpc(browser)]
pub async fn comment_on_issue(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<IssueCommentForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let body = form.body.trim();
    if body.is_empty() {
        return Err(field_issue("empty_comment", "Write a comment")
            .at(treat::field!(IssueCommentForm.body))
            .into());
    }
    let (_, issue) = require_issue(&state.db, &viewer.user().id, &form.path, form.number).await?;
    let now = Utc::now();
    thread_comment::ActiveModel {
        id: Set(ThreadCommentId::new()),
        work_item_id: Set(issue.work_item_id),
        author_id: Set(viewer.user().id.clone()),
        content: Set(body.into()),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await
    .map_err(ApiError::from)?;
    state.live.touch(&form.path).await;
    Ok(())
}

#[treat::schema]
pub struct IssueStateForm {
    pub path: String,
    pub number: i32,
    pub closed: bool,
}

#[treat::rpc(browser)]
pub async fn change_issue_state(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<IssueStateForm>,
) -> ApiResult<()> {
    let form = form.into_inner();
    let issue = manageable_issue(&state.db, viewer.user(), &form.path, form.number).await?;
    let mut active: issue::ActiveModel = issue.into();
    active.state = Set(if form.closed {
        IssueState::Closed
    } else {
        IssueState::Open
    });
    active.updated_at = Set(Utc::now());
    active.update(&state.db).await?;
    state.live.touch(&form.path).await;
    Ok(())
}

#[treat::schema]
pub struct EditIssueForm {
    pub path: String,
    pub number: i32,
    #[check(non_empty, max_chars(160))]
    pub title: String,
    #[check(max_bytes(32000))]
    pub body: String,
}

#[treat::schema]
pub struct DeleteIssueForm {
    pub path: String,
    pub number: i32,
}

/// The issue `number` of the project at `path`, which `viewer` may manage ([`can_change_state`]).
async fn manageable_issue(
    db: &impl ConnectionTrait,
    viewer: &user::Model,
    path: &str,
    number: i32,
) -> ApiResult<issue::Model> {
    let (project, issue) = require_issue(db, &viewer.id, path, number).await?;
    if !can_change_state(db, viewer, &project.id, &issue).await? {
        return Err(ApiError::forbidden(
            "Only the author or a project maintainer can manage this issue",
        ));
    }
    Ok(issue)
}

#[treat::rpc(browser)]
pub async fn edit_issue(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<EditIssueForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let issue = manageable_issue(&state.db, viewer.user(), &form.path, form.number).await?;
    // The form sends the title back as it is, also one from before the rules of `new_title`.
    let title = (form.title != issue.name)
        .then(|| new_title(&form.title))
        .transpose()
        .map_err(|issue| issue.at(treat::field!(EditIssueForm.title)))?;
    let mut active: issue::ActiveModel = issue.into();
    if let Some(title) = title {
        active.name = Set(title.into());
    }
    active.body = Set(form.body.trim().into());
    active.updated_at = Set(Utc::now());
    active.update(&state.db).await.map_err(ApiError::from)?;
    state.live.touch(&form.path).await;
    Err(treat::redirect_local(issues_href(&form.path, Some(form.number))?).into())
}

#[treat::rpc(browser)]
pub async fn delete_issue(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<DeleteIssueForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let issue = manageable_issue(&state.db, viewer.user(), &form.path, form.number).await?;
    // The work item owns the issue, labels, and discussion; deleting it cascades to them.
    work_item::Entity::delete_by_id(issue.work_item_id)
        .exec(&state.db)
        .await
        .map_err(ApiError::from)?;
    state.live.touch(&form.path).await;
    Err(treat::redirect_local(issues_href(&form.path, None)?).into())
}

/// What an issue detail change attaches or detaches; `IssueDetailForm.target` names it.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueChange {
    /// A username.
    Assignee,
    /// A label name.
    Label,
    /// A proposal number.
    Proposal,
    /// A reply's comment ID, as the issue's answer.
    Answer,
}

/// A change of the issue detail sidebar or reply menu.
#[treat::schema]
pub struct IssueDetailForm {
    pub path: String,
    pub number: i32,
    pub kind: IssueChange,
    #[check(max_length(256))]
    pub target: String,
    /// Attach the target, or detach it.
    pub enabled: bool,
}

#[treat::rpc(browser)]
pub async fn update_issue_detail(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<IssueDetailForm>,
) -> ApiResult<()> {
    let form = form.into_inner();
    let db = &state.db;
    let viewer = viewer.user();
    let (project, issue) = require_issue(db, &viewer.id, &form.path, form.number).await?;
    let manager = can_change_state(db, viewer, &project.id, &issue).await?;
    let managed = match form.kind {
        IssueChange::Assignee => None,
        IssueChange::Label => Some("change labels"),
        IssueChange::Proposal => Some("link proposals"),
        IssueChange::Answer => Some("mark the answer"),
    };
    if let Some(action) = managed
        && !manager
    {
        return Err(ApiError::forbidden(format!(
            "Only the author or a project maintainer can {action}"
        )));
    }
    let (target, enabled) = (form.target.as_str(), form.enabled);
    let outcome = match form.kind {
        IssueChange::Assignee => {
            // In one transaction, as whoever is assigned can lose their role in between.
            let txn = projects::write_txn(state).await?;
            update_assignee(&txn, viewer, &project, &issue, target, enabled).await?;
            Ok(txn.commit().await?)
        }
        IssueChange::Label => update_label(db, &project, &issue, target, enabled).await,
        IssueChange::Proposal => update_proposal_link(db, &project, &issue, target, enabled).await,
        IssueChange::Answer => update_answer(db, &issue, target, enabled).await,
    };
    outcome?;
    state.live.touch(&form.path).await;
    Ok(())
}

#[derive(FromQueryResult)]
struct Found {
    found: bool,
}

/// Assigns or unassigns `target` as `viewer`. Only a maintainer may assign someone other than
/// themselves, and only people [`ASSIGNABLE_IDS`] names.
async fn update_assignee(
    db: &impl ConnectionTrait,
    viewer: &user::Model,
    project: &project::Model,
    issue: &issue::Model,
    target: &str,
    enabled: bool,
) -> ApiResult<()> {
    let assignee = user::Entity::find()
        .filter(user::Column::Username.eq(target.trim_start_matches('@')))
        .one(db)
        .await?
        .ok_or_else(|| ApiError::not_found("user_not_found", "No such user"))?;
    let viewer_maintains = can_maintain(db, &project.id, viewer).await?;
    if !viewer_maintains && assignee.id != viewer.id {
        return Err(ApiError::forbidden(
            "Only a project maintainer can assign other people",
        ));
    }
    let mut values = assignable_values(project, &issue.id, &viewer.id, viewer_maintains).to_vec();
    values.push(assignee.id.as_str().into());
    let assignable = Found::find_by_statement(statement(
        format!("SELECT ?5 IN ({ASSIGNABLE_IDS}) AS found"),
        values,
    ))
    .one(db)
    .await?
    .is_some_and(|row| row.found);
    if !assignable {
        return Err(ApiError::bad_request(
            "bad_assignee",
            "Only project contributors can be assigned",
        ));
    }
    if enabled {
        issue_assignee::Entity::insert(issue_assignee::ActiveModel {
            issue_id: Set(issue.id.clone()),
            user_id: Set(assignee.id),
            assigned_by: Set(Some(viewer.id.clone())),
            created_at: Set(Utc::now()),
        })
        .on_conflict_do_nothing()
        .exec(db)
        .await?;
    } else {
        issue_assignee::Entity::delete_by_id((issue.id.clone(), assignee.id))
            .exec(db)
            .await?;
    }
    touch_issue(db, issue).await
}

/// Unassigns `user`, who left the people of `project` (no subproject), from its open issues and
/// those of its subprojects, unless they can still be assigned: a role is what [`ASSIGNABLE_IDS`]
/// asks of whoever isn't assigned yet, and the owner and server admins always have one. Closed
/// issues keep their assignees. Returns the paths of the projects whose issues changed.
pub(crate) async fn unassign_outsider(
    db: &impl ConnectionTrait,
    project: &project::Model,
    user: &UserId,
) -> Result<Vec<String>, DbErr> {
    let Some(user) = user::Entity::find_by_id(user.clone()).one(db).await? else {
        return Ok(Vec::new());
    };
    if projects::role_of(db, &project.id, &user).await?.is_some() {
        return Ok(Vec::new());
    }
    let assigned: Vec<(IssueId, String)> = issue_assignee::Entity::find()
        .inner_join(issue::Entity)
        .join(JoinType::InnerJoin, issue::Relation::WorkItem.def())
        .join(JoinType::InnerJoin, work_item::Relation::Project.def())
        .filter(issue_assignee::Column::UserId.eq(user.id.clone()))
        .filter(issue::Column::State.eq(IssueState::Open))
        .filter(work_item::Column::ProjectId.in_subquery(subprojects::family_ids(&project.id)))
        .select_only()
        .column(issue_assignee::Column::IssueId)
        .column(project::Column::Path)
        .into_tuple()
        .all(db)
        .await?;
    if assigned.is_empty() {
        return Ok(Vec::new());
    }
    let (issues, mut paths): (Vec<_>, Vec<_>) = assigned.into_iter().unzip();
    issue_assignee::Entity::delete_many()
        .filter(issue_assignee::Column::UserId.eq(user.id))
        .filter(issue_assignee::Column::IssueId.is_in(issues.iter().cloned()))
        .exec(db)
        .await?;
    issue::Entity::update_many()
        .col_expr(issue::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(issue::Column::Id.is_in(issues))
        .exec(db)
        .await?;
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

async fn update_label(
    db: &impl ConnectionTrait,
    project: &project::Model,
    issue: &issue::Model,
    target: &str,
    enabled: bool,
) -> ApiResult<()> {
    let label = label::Entity::find()
        .filter(label::Column::ProjectId.eq(project.id.clone()))
        .filter(label::Column::Name.eq(target))
        .one(db)
        .await?
        .ok_or_else(|| ApiError::not_found("label_not_found", "No such label in this project"))?;
    if enabled {
        work_item_label::Entity::insert(work_item_label::ActiveModel {
            work_item_id: Set(issue.work_item_id.clone()),
            label_id: Set(label.id),
            created_at: Set(Utc::now()),
        })
        .on_conflict_do_nothing()
        .exec(db)
        .await?;
    } else {
        work_item_label::Entity::delete_by_id((issue.work_item_id.clone(), label.id))
            .exec(db)
            .await?;
    }
    touch_issue(db, issue).await
}

async fn update_proposal_link(
    db: &impl ConnectionTrait,
    project: &project::Model,
    issue: &issue::Model,
    target: &str,
    enabled: bool,
) -> ApiResult<()> {
    let number: i32 = target
        .trim_start_matches('#')
        .parse()
        .map_err(|_| ApiError::bad_request("bad_proposal", "Choose a proposal of this project"))?;
    let proposal = proposal::Entity::find()
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.in_subquery(subprojects::family_ids(&project.id)))
        .filter(work_item::Column::ScopedId.eq(number))
        .one(db)
        .await?
        .ok_or_else(|| {
            ApiError::not_found("proposal_not_found", "No such proposal in this project")
        })?;
    let linked = proposal_issue::Entity::find_by_id((proposal.id.clone(), issue.id.clone()))
        .one(db)
        .await?
        .is_some();
    if enabled {
        if !matches!(proposal.state, ProposalState::Draft | ProposalState::Open) && !linked {
            return Err(ApiError::bad_request(
                "bad_proposal",
                "Only open proposals can be linked",
            ));
        }
        proposal_issue::Entity::insert(proposal_issue::ActiveModel {
            proposal_id: Set(proposal.id),
            issue_id: Set(issue.id.clone()),
            created_at: Set(Utc::now()),
        })
        .on_conflict_do_nothing()
        .exec(db)
        .await?;
    } else {
        proposal_issue::Entity::delete_by_id((proposal.id, issue.id.clone()))
            .exec(db)
            .await?;
    }
    touch_issue(db, issue).await
}

async fn update_answer(
    db: &impl ConnectionTrait,
    issue: &issue::Model,
    target: &str,
    enabled: bool,
) -> ApiResult<()> {
    let type_name = issue_type_name(db, issue).await?;
    if article_kind(type_name.as_deref(), &labels_of(db, issue).await?) != ArticleKind::Question {
        return Err(ApiError::bad_request(
            "not_a_question",
            "Only a question can be answered",
        ));
    }
    let comment_id = ThreadCommentId::parse(target)
        .map_err(|_| ApiError::bad_request("bad_reply", "Choose a reply of this issue"))?;
    let comment = thread_comment::Entity::find_by_id(comment_id)
        .filter(thread_comment::Column::WorkItemId.eq(issue.work_item_id.clone()))
        .one(db)
        .await?
        .ok_or_else(|| ApiError::not_found("comment_not_found", "No such reply"))?;
    let mut update = issue::Entity::update_many()
        .set(issue::ActiveModel {
            answer_comment_id: Set(enabled.then(|| comment.id.clone())),
            updated_at: Set(Utc::now()),
            ..Default::default()
        })
        .filter(issue::Column::Id.eq(issue.id.clone()));
    if !enabled {
        // Another reply may be the answer by now.
        update = update.filter(issue::Column::AnswerCommentId.eq(comment.id));
    }
    update.exec(db).await?;
    Ok(())
}

async fn labels_of(
    db: &impl ConnectionTrait,
    issue: &issue::Model,
) -> Result<Vec<IssueLabel>, DbErr> {
    IssueLabel::find_by_statement(statement(
        "SELECT l.name, l.color, 0 AS count FROM work_item_labels wl
         JOIN labels l ON l.id = wl.label_id WHERE wl.work_item_id = ? ORDER BY l.name",
        [issue.work_item_id.as_str().into()],
    ))
    .all(db)
    .await
}

async fn touch_issue(db: &impl ConnectionTrait, issue: &issue::Model) -> ApiResult<()> {
    let mut active: issue::ActiveModel = issue.clone().into();
    active.updated_at = Set(Utc::now());
    active.update(db).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::enums::ProjectRole;
    use crate::server::project::Limits;
    use crate::tests::{TestStore, insert_user};

    /// The answers to the fields of a bug, in another order than the form has.
    fn answers(texts: &[&str; 3]) -> Vec<IssueAnswerInput> {
        let labels = ["Steps to reproduce", "Expected behavior", "Actual behavior"];
        labels
            .iter()
            .zip(texts)
            .rev()
            .map(|(label, text)| IssueAnswerInput {
                label: (*label).into(),
                text: (*text).into(),
                checked: false,
            })
            .collect()
    }

    #[tokio::test]
    async fn guided_creation_search_and_votes_stay_in_the_project() {
        let store = TestStore::new().await;
        let db = &crate::server::db::connect_sqlite(store.storage.pool().clone());
        crate::server::db::sync_schema(db).await.unwrap();
        let now = Utc::now();
        let viewer = user::ActiveModel {
            id: Set(UserId::new()),
            username: Set("mira".into()),
            display_name: Set("Mira".into()),
            email: Set("mira@example.test".into()),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let mut ids = Vec::new();
        for name in ["first", "other"] {
            let row = project::ActiveModel {
                id: Set(ProjectId::new()),
                owner_id: Set(Some(viewer.id.clone())),
                name: Set(name.into()),
                path: Set(format!("mira/{name}")),
                trunk_merge_role: Set(ProjectRole::Maintainer),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db)
            .await
            .unwrap();
            ids.push(row.id);
        }
        let mut bug = CreateIssueForm {
            path: "mira/first".into(),
            template: "bug".into(),
            title: "Clone hangs".into(),
            body: "Fresh repository".into(),
            answers: Vec::new(),
        };
        assert!(insert_issue(db, &viewer.id, &bug).await.is_err());
        bug.answers = answers(&["Run clone", "Clone succeeds", "Clone hangs"]);
        assert_eq!(insert_issue(db, &viewer.id, &bug).await.unwrap(), 1);
        // This issue predates the index; the next inserts use the installed change queue.
        let search = WorkItemSearch::open(store.storage.pool()).await.unwrap();
        assert_eq!(
            insert_issue(
                db,
                &viewer.id,
                &CreateIssueForm {
                    title: "Server hangs".into(),
                    body: "Fresh cloning".into(),
                    path: bug.path.clone(),
                    template: bug.template.clone(),
                    answers: answers(&["Run clone", "Clone succeeds", "Clone hangs"]),
                },
            )
            .await
            .unwrap(),
            2,
        );
        assert_eq!(
            insert_issue(
                db,
                &viewer.id,
                &CreateIssueForm {
                    path: "mira/other".into(),
                    title: "Clone returns an error".into(),
                    ..bug
                }
            )
            .await
            .unwrap(),
            1
        );
        let issue = find_issue(db, &ids[0], 1).await.unwrap().unwrap();
        for _ in 0..2 {
            set_vote(db, &viewer.id, issue.id.clone(), true)
                .await
                .unwrap();
        }
        let query = IssueQuery {
            state: IssueState::Open,
            search: "clon label:bug author:@mira votes:>0".into(),
            labels: Vec::new(),
            author: String::new(),
            sort: IssueSort::Relevance,
            offset: 0,
        };
        let row = issue_rows(db, &search, &viewer.id, &ids[0], &query, PAGE_SIZE)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(row.title, "Clone hangs");
        assert!(
            row.snippet
                .unwrap()
                .title
                .iter()
                .any(|part| part.matched && part.text == "Clone")
        );
        assert_eq!(row.labels[0].name, "bug");
        assert!(row.voted);
        assert_eq!(row.votes, 1);
        assert!(
            issue_rows(db, &search, &viewer.id, &ids[1], &query, PAGE_SIZE)
                .await
                .unwrap()
                .is_empty()
        );
        let by_labels = |labels: &[&str]| IssueQuery {
            state: IssueState::Open,
            search: String::new(),
            labels: labels.iter().map(|label| (*label).into()).collect(),
            author: String::new(),
            sort: IssueSort::Oldest,
            offset: 0,
        };
        let numbers =
            |rows: Vec<IssueSummary>| rows.iter().map(|row| row.number).collect::<Vec<_>>();
        assert_eq!(
            numbers(
                issue_rows(
                    db,
                    &search,
                    &viewer.id,
                    &ids[0],
                    &by_labels(&["BUG"]),
                    PAGE_SIZE
                )
                .await
                .unwrap()
            ),
            [1, 2]
        );
        // Every label must match, not any of them.
        assert!(
            issue_rows(
                db,
                &search,
                &viewer.id,
                &ids[0],
                &by_labels(&["bug", "question"]),
                PAGE_SIZE
            )
            .await
            .unwrap()
            .is_empty()
        );
        set_vote(db, &viewer.id, issue.id.clone(), false)
            .await
            .unwrap();
        assert!(
            issue_rows(db, &search, &viewer.id, &ids[0], &query, PAGE_SIZE)
                .await
                .unwrap()
                .is_empty()
        );

        let mut query = IssueQuery {
            search: "clon".into(),
            ..query
        };
        let results = issue_rows(db, &search, &viewer.id, &ids[0], &query, 2)
            .await
            .unwrap();
        assert_eq!(
            results.iter().map(|row| row.number).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(
            results[1]
                .snippet
                .as_ref()
                .unwrap()
                .body
                .iter()
                .any(|part| part.matched && part.text == "cloning")
        );
        query.offset = 1;
        let results = issue_rows(db, &search, &viewer.id, &ids[0], &query, 1)
            .await
            .unwrap();
        assert_eq!(results[0].number, 2);
        query.offset = 0;
        query.search = "\"fresh cloning\" #2".into();
        let results = issue_rows(db, &search, &viewer.id, &ids[0], &query, 1)
            .await
            .unwrap();
        assert_eq!(results[0].number, 2);
        query.search = "clon #2".into();
        let results = issue_rows(db, &search, &viewer.id, &ids[0], &query, 1)
            .await
            .unwrap();
        assert_eq!(results[0].number, 2);
        assert!(search.issues(&ids[0], "lon").await.unwrap().is_empty());

        let matches = search.palette(&ids[..1], "clon").await.unwrap();
        assert_eq!(
            matches
                .iter()
                .map(|hit| (hit.kind, hit.number, hit.title.as_str()))
                .collect::<Vec<_>>(),
            [
                (WorkItemKind::Issue, 1, "Clone hangs"),
                (WorkItemKind::Issue, 2, "Server hangs"),
            ],
        );
        assert!(search.palette(&ids[1..2], "#2").await.unwrap().is_empty());
        let exact = search.palette(&ids[..1], "#2").await.unwrap();
        assert_eq!(
            exact
                .iter()
                .map(|hit| hit.title.as_str())
                .collect::<Vec<_>>(),
            ["Server hangs"]
        );

        let work_item = issue.work_item_id.clone();
        let mut edit: issue::ActiveModel = issue.into();
        edit.name = Set("Fetch stalls".into());
        let tx = db.begin().await.unwrap();
        edit.clone().update(&tx).await.unwrap();
        tx.rollback().await.unwrap();
        assert!(search.issues(&ids[0], "fetch").await.unwrap().is_empty());
        edit.update(db).await.unwrap();
        assert_eq!(search.issues(&ids[0], "fetch").await.unwrap().len(), 1);
        assert_eq!(search.issues(&ids[0], "clon").await.unwrap().len(), 1);
        work_item::Entity::delete_by_id(work_item)
            .exec(db)
            .await
            .unwrap();
        assert!(search.issues(&ids[0], "fetch").await.unwrap().is_empty());
        let latest = find_issue(db, &ids[0], 2).await.unwrap().unwrap();
        work_item::Entity::delete_by_id(latest.work_item_id)
            .exec(db)
            .await
            .unwrap();
        assert_eq!(
            insert_issue(
                db,
                &viewer.id,
                &CreateIssueForm {
                    path: "mira/first".into(),
                    template: "bug".into(),
                    title: "Still hangs after restart".into(),
                    body: String::new(),
                    answers: answers(&["Run clone", "Clone succeeds", "Clone hangs"]),
                },
            )
            .await
            .unwrap(),
            3
        );
    }

    #[tokio::test]
    async fn replies_come_in_pages_that_end_with_the_last_one() {
        let store = TestStore::new().await;
        let state = store.state(Limits::default()).await;
        let owner = insert_user(&state, "owner", false).await;
        let now = Utc::now();
        let project = ProjectId::new();
        project::ActiveModel {
            id: Set(project.clone()),
            owner_id: Set(Some(owner.id.clone())),
            name: Set("home".into()),
            path: Set("owner/home".into()),
            trunk_merge_role: Set(ProjectRole::Maintainer),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&state.db)
        .await
        .unwrap();
        let form = CreateIssueForm {
            path: "owner/home".into(),
            template: "question".into(),
            title: "Can I?".into(),
            body: String::new(),
            answers: Vec::new(),
        };
        insert_issue(&state.db, &owner.id, &form).await.unwrap();
        let issue = find_issue(&state.db, &project, 1).await.unwrap().unwrap();
        let add = async |seconds: i64, text: String| {
            let id = ThreadCommentId::new();
            thread_comment::ActiveModel {
                id: Set(id.clone()),
                work_item_id: Set(issue.work_item_id.clone()),
                author_id: Set(owner.id.clone()),
                content: Set(text),
                created_at: Set(now + Duration::seconds(seconds)),
                updated_at: Set(now),
            }
            .insert(&state.db)
            .await
            .unwrap();
            id.into_string()
        };
        // Long ones come fewer at a time.
        let mut ids = Vec::new();
        for index in 0..70 {
            let text = if index < 60 {
                "Yes.".into()
            } else {
                "x".repeat(32_000)
            };
            ids.push(add(index, text).await);
        }
        let page = async |until: Option<&str>| {
            let (rows, earlier) = replies(&state.db, &issue.work_item_id, until)
                .await
                .unwrap();
            (
                rows.into_iter().map(|row| row.id).collect::<Vec<_>>(),
                earlier,
            )
        };
        let newest_first = |range: std::ops::Range<usize>| -> Vec<String> {
            ids[range].iter().rev().cloned().collect()
        };
        assert_eq!(
            page(None).await,
            (newest_first(66..70), Some(ids[65].clone()))
        );
        assert_eq!(
            page(Some(&ids[59])).await,
            (newest_first(35..60), Some(ids[34].clone()))
        );
        assert_eq!(
            page(Some(&ids[34])).await,
            (newest_first(10..35), Some(ids[9].clone()))
        );
        assert_eq!(page(Some(&ids[9])).await, (newest_first(0..10), None));
        assert_eq!(page(Some("nothing")).await, (Vec::new(), None));
    }

    #[tokio::test]
    async fn a_new_issue_takes_a_label_that_differs_only_in_case() {
        let store = TestStore::new().await;
        let state = store.state(Limits::default()).await;
        let project = ProjectId::new();
        project::ActiveModel {
            id: Set(project.clone()),
            name: Set("home".into()),
            path: Set("owner/home".into()),
            trunk_merge_role: Set(ProjectRole::Maintainer),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&state.db)
        .await
        .unwrap();
        let first = label_ids(&state.db, &project, &["Bug".into()])
            .await
            .unwrap();
        let again = label_ids(&state.db, &project, &["bug".into()])
            .await
            .unwrap();
        assert_eq!(first, again);
    }

    #[test]
    fn answers_find_their_question_or_are_refused() {
        let bug = builtin_template("bug");
        let given = answers(&["steps", "expected", "actual"]);
        let pairs = validate_answers(&bug, &given).unwrap();
        let expected = [
            ("Steps to reproduce", "steps"),
            ("Expected behavior", "expected"),
            ("Actual behavior", "actual"),
        ];
        assert_eq!(
            pairs,
            expected.map(|(label, value)| (label.to_owned(), value.to_owned()))
        );
        let feature = builtin_template("feature");
        assert!(validate_answers(&feature, &given).is_err());
    }

    #[tokio::test]
    async fn detail_changes_stay_in_the_project_and_only_questions_take_answers() {
        let store = TestStore::new().await;
        let state = store.state(Limits::default()).await;
        let db = &state.db;
        let now = Utc::now();
        let owner = user::ActiveModel {
            id: Set(UserId::new()),
            username: Set("owner".into()),
            display_name: Set("Owner".into()),
            email: Set("owner@example.test".into()),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let outsider = user::ActiveModel {
            id: Set(UserId::new()),
            username: Set("outsider".into()),
            display_name: Set("Outsider".into()),
            email: Set("outsider@example.test".into()),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let project = project::ActiveModel {
            id: Set(ProjectId::new()),
            owner_id: Set(Some(owner.id.clone())),
            name: Set("home".into()),
            path: Set("owner/home".into()),
            trunk_merge_role: Set(ProjectRole::Maintainer),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let other = project::ActiveModel {
            id: Set(ProjectId::new()),
            owner_id: Set(Some(owner.id.clone())),
            name: Set("other".into()),
            path: Set("owner/other".into()),
            trunk_merge_role: Set(ProjectRole::Maintainer),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        insert_issue(
            db,
            &owner.id,
            &CreateIssueForm {
                path: "owner/home".into(),
                template: "question".into(),
                title: "Can I? ".into(),
                body: String::new(),
                answers: Vec::new(),
            },
        )
        .await
        .unwrap();
        insert_issue(
            db,
            &owner.id,
            &CreateIssueForm {
                path: "owner/home".into(),
                template: "bug".into(),
                title: "It broke".into(),
                body: String::new(),
                answers: answers(&["a", "b", "c"]),
            },
        )
        .await
        .unwrap();
        let question = find_issue(db, &project.id, 1).await.unwrap().unwrap();
        let bug = find_issue(db, &project.id, 2).await.unwrap().unwrap();

        // A label of another project cannot be attached through the issue's project.
        label::ActiveModel {
            id: Set(LabelId::new()),
            project_id: Set(other.id.clone()),
            name: Set("elsewhere".into()),
            description: Set(String::new()),
            color: Set("#888888".into()),
            created_at: Set(now),
        }
        .insert(db)
        .await
        .unwrap();
        assert!(
            update_label(db, &other, &question, "question", true)
                .await
                .is_err()
        );
        assert!(
            update_label(db, &project, &question, "elsewhere", true)
                .await
                .is_err()
        );
        update_label(db, &project, &question, "question", true)
            .await
            .unwrap();
        assert!(
            work_item_label::Entity::find_by_id((
                question.work_item_id.clone(),
                label::Entity::find()
                    .filter(label::Column::ProjectId.eq(project.id.clone()))
                    .filter(label::Column::Name.eq("question"))
                    .one(db)
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
            ))
            .one(db)
            .await
            .unwrap()
            .is_some()
        );

        // Only the project owner or an accepted collaborator can be assigned.
        assert!(
            update_assignee(db, &owner, &project, &question, &outsider.username, true)
                .await
                .is_err()
        );
        update_assignee(db, &owner, &project, &question, "owner", true)
            .await
            .unwrap();
        let assignee = issue_assignee::Entity::find_by_id((question.id.clone(), owner.id.clone()))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(assignee.assigned_by, Some(owner.id.clone()));

        // In a subproject it is the owner of the parent, not one of its own.
        let wiki = project::ActiveModel {
            id: Set(ProjectId::new()),
            owner_id: Set(Some(outsider.id.clone())),
            parent_id: Set(Some(project.id.clone())),
            name: Set("home+wiki".into()),
            path: Set("owner/home+wiki".into()),
            trunk_merge_role: Set(ProjectRole::Maintainer),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        for (target, assignable) in [("owner", true), ("outsider", false)] {
            let assigned = update_assignee(db, &owner, &wiki, &bug, target, true).await;
            assert_eq!(assigned.is_ok(), assignable, "{target}");
        }

        // Answering only applies to questions and only to replies of the same issue.
        let comment = thread_comment::ActiveModel {
            id: Set(ThreadCommentId::new()),
            work_item_id: Set(question.work_item_id.clone()),
            author_id: Set(owner.id.clone()),
            content: Set("Yes.".into()),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .unwrap();
        assert!(
            update_answer(db, &bug, comment.id.as_str(), true)
                .await
                .is_err()
        );
        update_answer(db, &question, comment.id.as_str(), true)
            .await
            .unwrap();
        assert_eq!(
            find_issue(db, &project.id, 1)
                .await
                .unwrap()
                .unwrap()
                .answer_comment_id,
            Some(comment.id.clone())
        );
        update_answer(db, &question, comment.id.as_str(), false)
            .await
            .unwrap();
        assert_eq!(
            find_issue(db, &project.id, 1)
                .await
                .unwrap()
                .unwrap()
                .answer_comment_id,
            None
        );
        // Unmarking the answer that an old page shows leaves the one that somebody chose since.
        let newer = thread_comment::ActiveModel {
            id: Set(ThreadCommentId::new()),
            work_item_id: Set(question.work_item_id.clone()),
            author_id: Set(owner.id.clone()),
            content: Set("No.".into()),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .unwrap();
        update_answer(db, &question, newer.id.as_str(), true)
            .await
            .unwrap();
        update_answer(db, &question, comment.id.as_str(), false)
            .await
            .unwrap();
        assert_eq!(
            find_issue(db, &project.id, 1)
                .await
                .unwrap()
                .unwrap()
                .answer_comment_id,
            Some(newer.id.clone())
        );
        assert_eq!(
            article_kind(
                None,
                &[IssueLabel {
                    name: "bug".into(),
                    color: String::new(),
                    count: 0,
                }]
            ),
            ArticleKind::Bug
        );

        // A linked proposal shows on the issue with the ref it was opened from.
        let proposal_item = WorkItemId::new();
        work_item::ActiveModel {
            id: Set(proposal_item.clone()),
            project_id: Set(project.id.clone()),
            scoped_id: Set(3),
            kind: Set(WorkItemKind::Proposal),
            created_at: Set(now),
        }
        .insert(db)
        .await
        .unwrap();
        proposal::ActiveModel {
            id: Set(crate::server::typeid::ProposalId::new()),
            work_item_id: Set(proposal_item),
            author_id: Set(owner.id.clone()),
            name: Set("Fix the hang".into()),
            body: Set(String::new()),
            state: Set(ProposalState::Open),
            source_kind: Set(crate::server::enums::ProposalSourceKind::Bookmark),
            source_ref: Set("fix/hang".into()),
            to_bookmark: Set("main".into()),
            last_op_seq: Set(None),
            pending_merge: Set(None),
            merged_at: Set(None),
            closed_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .unwrap();
        update_proposal_link(db, &project, &bug, "#3", true)
            .await
            .unwrap();
        let proposals = issue_proposals(db, &project.id, &bug.id).await.unwrap();
        assert_eq!(
            proposals
                .iter()
                .map(|item| (item.number, item.bookmark.as_str(), item.linked))
                .collect::<Vec<_>>(),
            [(3, "fix/hang", true)]
        );
    }
}
