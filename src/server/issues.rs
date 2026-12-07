//! Project issue lists, guided creation, and discussion.

use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, FromQueryResult,
    PaginatorTrait, QueryFilter, QueryOrder, Set, Statement, TransactionSession, TransactionTrait,
    Value,
};
use serde_json::{Map, Value as Json};
use treat::FailureStatus;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use uuid::Uuid;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::db::next_work_item_scoped_id;
use crate::server::entities::{
    issue, issue_assignee, issue_type, issue_type_form_field, issue_type_label, issue_upvote,
    label, project, project_collaborator, proposal, proposal_issue, thread_comment, user,
    work_item, work_item_label,
};
use crate::server::enums::{FormFieldType, IssueState, ProjectRole, WorkItemKind};
use crate::server::projects::{can_maintain, read_project_header};
use crate::server::typeid::{IssueId, IssueTypeId, ProjectId, ThreadCommentId, UserId, WorkItemId};
use crate::server::work_item_search::{SearchSnippet, WorkItemSearch, ranked_ids};

const PAGE_SIZE: usize = 25;
const BODY_LIMIT: usize = 32_000;

#[treat::schema]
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

#[treat::schema]
pub struct IssueQuery {
    pub state: IssueState,
    pub search: String,
    /// Labels an issue must all carry.
    pub labels: Vec<String>,
    pub author: String,
    pub sort: String,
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
pub struct IssuePerson {
    pub username: String,
    pub avatar_url: Option<String>,
    /// The user who made this assignment, or `None` for rows that predate attribution.
    pub assigned_by: Option<String>,
}

#[treat::schema]
pub struct IssueDetailLabel {
    pub name: String,
    pub color: String,
    /// Open issues of the project carrying this label.
    pub open_count: i64,
    /// When this issue got the label, or `None` while it is not attached.
    pub linked_at: Option<DateTime<Utc>>,
}

#[treat::schema]
pub struct IssueDetailProposal {
    pub number: i32,
    pub title: String,
    pub bookmark: String,
    pub state: String,
    pub linked: bool,
    pub linked_at: Option<DateTime<Utc>>,
}

#[treat::schema]
pub struct IssueDetail {
    pub summary: IssueSummary,
    pub state: IssueState,
    pub body: String,
    pub answers: Vec<IssueAnswer>,
    pub comments: Vec<IssueComment>,
    pub can_change_state: bool,
    /// `bug`, `feature`, `question`, or `other`, from the issue type or its labels.
    pub article_kind: String,
    /// The project-defined issue type name, when the issue was created from one.
    pub type_name: Option<String>,
    pub author_avatar: Option<String>,
    /// Project members who can be assigned: the owner, accepted collaborators, and current
    /// assignees.
    pub people: Vec<IssuePerson>,
    pub assignees: Vec<IssuePerson>,
    pub project_labels: Vec<IssueDetailLabel>,
    /// Draft and open proposals, plus any proposal already linked to this issue.
    pub proposals: Vec<IssueDetailProposal>,
    pub viewer: String,
    /// Upvotes in the last seven days.
    pub week_votes: i64,
    /// Position among the open issues by votes, or `None` while the project has no open issues.
    /// A closed issue keeps the place its votes would take.
    pub rank: Option<i64>,
    pub open_count: i64,
    pub answer_id: Option<String>,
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

#[derive(FromQueryResult)]
struct LabelRow {
    name: String,
    color: String,
    count: i64,
}

impl From<LabelRow> for IssueLabel {
    fn from(row: LabelRow) -> Self {
        Self {
            name: row.name,
            color: row.color,
            count: row.count,
        }
    }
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

fn statement(sql: impl Into<String>, values: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, sql, values)
}

fn bad(message: impl Into<String>) -> treat::Error {
    treat::Error::public(message.into()).with_status(FailureStatus::BAD_REQUEST)
}

fn missing(message: &str) -> treat::Error {
    treat::Error::public(message.to_owned()).with_status(FailureStatus::NOT_FOUND)
}

async fn find_project(db: &impl ConnectionTrait, path: &str) -> treat::Result<project::Model> {
    project::Entity::find()
        .filter(project::Column::Path.eq(path))
        .one(db)
        .await?
        .ok_or_else(|| missing("Project not found"))
}

async fn find_issue(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    number: i32,
) -> treat::Result<Option<issue::Model>> {
    Ok(issue::Entity::find()
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.eq(project_id.clone()))
        .filter(work_item::Column::ScopedId.eq(number))
        .one(db)
        .await?)
}

/// The proposals of the project `project_id` that an issue page offers: those linked to the issue
/// `issue_id` first, then the other open and draft ones. `bookmark` is each one's source ref.
async fn issue_proposals(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    issue_id: &IssueId,
) -> treat::Result<Vec<IssueDetailProposal>> {
    let rows = ProposalRow::find_by_statement(statement(
        "SELECT w.scoped_id AS number, p.name AS title, p.source_ref AS bookmark, p.state,
         EXISTS(SELECT 1 FROM proposal_issues pi
             WHERE pi.proposal_id = p.id AND pi.issue_id = ?) AS linked,
         (SELECT pi.created_at FROM proposal_issues pi
             WHERE pi.proposal_id = p.id AND pi.issue_id = ?) AS linked_at
         FROM proposals p JOIN work_items w ON w.id = p.work_item_id
         WHERE w.project_id = ? AND (p.state IN ('draft', 'open') OR EXISTS(
             SELECT 1 FROM proposal_issues pi WHERE pi.proposal_id = p.id AND pi.issue_id = ?))
         ORDER BY linked DESC, p.updated_at DESC, w.scoped_id DESC",
        [
            issue_id.as_str().into(),
            issue_id.as_str().into(),
            project_id.as_str().into(),
            issue_id.as_str().into(),
        ],
    ))
    .all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| IssueDetailProposal {
            number: row.number,
            title: row.title,
            bookmark: row.bookmark,
            state: row.state,
            linked: row.linked,
            linked_at: row.linked_at,
        })
        .collect())
}

impl IssueRow {
    fn into_summary(self, snippet: Option<SearchSnippet>) -> treat::Result<IssueSummary> {
        let labels = serde_json::from_str::<Vec<(String, String)>>(&self.labels)
            .map_err(|err| treat::Error::internal(format!("Reading issue labels: {err}")))?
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

fn issue_filter(sql: &mut String, values: &mut Vec<Value>, clause: &str, value: impl Into<Value>) {
    sql.push_str(clause);
    values.push(value.into());
}

async fn issue_rows(
    db: &impl ConnectionTrait,
    search: &WorkItemSearch,
    viewer: &UserId,
    project: &ProjectId,
    query: &IssueQuery,
    limit: usize,
) -> treat::Result<Vec<IssueSummary>> {
    let mut filters = String::new();
    let mut filter_values = Vec::new();
    let mut text = String::new();
    let mut in_phrase = false;
    for term in query.search.split_whitespace() {
        if !in_phrase
            && !term.contains('"')
            && issue_search_filter(&mut filters, &mut filter_values, term)
        {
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

    let mut values = vec![viewer.as_str().into()];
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
        values.push(
            ranked_ids(&hits)
                .map_err(|err| treat::Error::internal(err.to_string()))?
                .into(),
        );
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
    sql.push_str(&filters);
    values.extend(filter_values);
    for label in &query.labels {
        filter_label(&mut sql, &mut values, label);
    }
    if !query.author.is_empty() {
        filter_author(&mut sql, &mut values, &query.author);
    }
    sql.push_str(match query.sort.as_str() {
        "newest" => " ORDER BY i.created_at DESC, w.scoped_id DESC",
        "oldest" => " ORDER BY i.created_at, w.scoped_id",
        "replies" => " ORDER BY replies DESC, w.scoped_id DESC",
        "votes" => " ORDER BY votes DESC, w.scoped_id DESC",
        _ if !hits.is_empty() => " ORDER BY hit_position",
        _ => " ORDER BY votes DESC, w.scoped_id DESC",
    });
    sql.push_str(" LIMIT ? OFFSET ?");
    values.extend([
        (limit as i64).into(),
        query.offset.clamp(0, i64::from(i32::MAX)).into(),
    ]);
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

fn issue_search_filter(sql: &mut String, values: &mut Vec<Value>, term: &str) -> bool {
    if let Some(name) = term.strip_prefix("label:").filter(|s| !s.is_empty()) {
        filter_label(sql, values, name);
    } else if let Some(name) = term.strip_prefix("author:").filter(|s| !s.is_empty()) {
        filter_author(sql, values, name);
    } else if let Some(votes) = term
        .strip_prefix("votes:>")
        .and_then(|s| s.parse::<u32>().ok())
    {
        issue_filter(
            sql,
            values,
            " AND (SELECT count(*) FROM issue_upvotes v WHERE v.issue_id = i.id) > ?",
            i64::from(votes),
        );
    } else if let Some(number) = term.strip_prefix('#').and_then(|s| s.parse::<i32>().ok()) {
        issue_filter(sql, values, " AND w.scoped_id = ?", number);
    } else {
        return false;
    }
    true
}

fn filter_label(sql: &mut String, values: &mut Vec<Value>, name: &str) {
    issue_filter(
        sql,
        values,
        " AND EXISTS(SELECT 1 FROM work_item_labels wl JOIN labels l ON l.id = wl.label_id
                     WHERE wl.work_item_id = w.id AND lower(l.name) = lower(?))",
        name,
    );
}

fn filter_author(sql: &mut String, values: &mut Vec<Value>, name: &str) {
    issue_filter(
        sql,
        values,
        " AND lower(u.username) = lower(?)",
        name.trim_start_matches('@'),
    );
}

#[derive(FromQueryResult)]
struct IssueCount {
    state: String,
    count: i64,
}

#[derive(FromQueryResult)]
struct IssueAuthor {
    username: String,
}

#[treat::rpc]
pub async fn project_issues(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    query: IssueQuery,
) -> treat::Result<IssuePage> {
    if query.search.len() > 512
        || query.labels.len() > 20
        || query.labels.iter().any(|label| label.len() > 256)
        || query.author.len() > 128
    {
        return Err(bad("Issue search is too long"));
    }
    let db = &state.db;
    let project = find_project(db, &path).await?;
    let rows = issue_rows(
        db,
        &state.work_item_search,
        &viewer.0.0.user().id,
        &project.id,
        &query,
        PAGE_SIZE + 1,
    )
    .await?;
    let more = rows.len() > PAGE_SIZE;
    let issues = rows.into_iter().take(PAGE_SIZE).collect();
    let labels = LabelRow::find_by_statement(statement(
        "SELECT l.name, l.color, count(i.id) AS count FROM labels l
         LEFT JOIN work_item_labels wl ON wl.label_id = l.id
         LEFT JOIN issues i ON i.work_item_id = wl.work_item_id AND i.state = ?
         WHERE l.project_id = ? GROUP BY l.id ORDER BY count DESC, l.name",
        [query.state.as_str().into(), project.id.as_str().into()],
    ))
    .all(db)
    .await?
    .into_iter()
    .map(Into::into)
    .collect();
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
    let mut open = 0;
    let mut closed = 0;
    for row in IssueCount::find_by_statement(statement(
        "SELECT i.state, count(*) AS count FROM issues i JOIN work_items w ON w.id = i.work_item_id
         WHERE w.project_id = ? GROUP BY i.state",
        [project.id.as_str().into()],
    ))
    .all(db)
    .await?
    {
        match IssueState::parse(&row.state) {
            Some(IssueState::Open) => open = row.count,
            Some(IssueState::Closed) => closed = row.count,
            None => (),
        }
    }
    Ok(IssuePage {
        issues,
        templates: templates(db, &project.id).await?,
        labels,
        authors,
        open,
        closed,
        more,
    })
}

/// Where the label color of a new issue type label comes from.
pub(crate) fn label_color(name: &str) -> &'static str {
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

/// The saved type as guided creation sees it, with its ordered fields and labels.
async fn effective_from_model(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    model: issue_type::Model,
    builtin_key: Option<&'static str>,
) -> treat::Result<EffectiveTemplate> {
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
    let mut labels = Vec::new();
    for link in issue_type_label::Entity::find()
        .filter(issue_type_label::Column::IssueTypeId.eq(model.id.clone()))
        .all(db)
        .await?
    {
        if let Some(row) = label::Entity::find_by_id(link.label_id)
            .filter(label::Column::ProjectId.eq(project.clone()))
            .one(db)
            .await?
        {
            labels.push(row.name);
        }
    }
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
) -> treat::Result<Vec<EffectiveTemplate>> {
    let rows = issue_type::Entity::find()
        .filter(issue_type::Column::ProjectId.eq(project.clone()))
        .order_by_asc(issue_type::Column::CreatedAt)
        .order_by_asc(issue_type::Column::Name)
        .all(db)
        .await?;
    let mut materialized = std::collections::HashMap::new();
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

/// The issue types of `project` as the issue page shows them.
pub(crate) async fn templates(
    db: &impl ConnectionTrait,
    project: &ProjectId,
) -> treat::Result<Vec<IssueTemplate>> {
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

#[derive(FromQueryResult)]
struct PersonRow {
    username: String,
    avatar_url: Option<String>,
}

#[derive(FromQueryResult)]
struct AssigneeRow {
    username: String,
    avatar_url: Option<String>,
    assigned_by: Option<String>,
}

#[derive(FromQueryResult)]
struct DetailLabelRow {
    name: String,
    color: String,
    open_count: i64,
    linked_at: Option<DateTime<Utc>>,
}

#[derive(FromQueryResult)]
struct ProposalRow {
    number: i32,
    title: String,
    bookmark: String,
    state: String,
    linked: bool,
    linked_at: Option<DateTime<Utc>>,
}

#[derive(FromQueryResult)]
struct CountRow {
    count: i64,
}

/// The article kind drives the wording of the issue page and whether a reply can be the answer.
fn article_kind(type_name: Option<&str>, labels: &[IssueLabel]) -> &'static str {
    let classify = |name: &str| match name.to_ascii_lowercase() {
        name if name.contains("bug") || name.contains("crash") => Some("bug"),
        name if name.contains("feature") || name.contains("enhancement") => Some("feature"),
        name if name.contains("question") || name.contains("support") => Some("question"),
        _ => None,
    };
    type_name
        .and_then(classify)
        .or_else(|| labels.iter().find_map(|label| classify(&label.name)))
        .unwrap_or("other")
}

#[treat::rpc]
pub async fn issue_detail(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    number: i32,
) -> treat::Result<Option<IssueDetail>> {
    let db = &state.db;
    let viewer = viewer.0.0.user();
    let project = find_project(db, &path).await?;
    let Some(issue) = find_issue(db, &project.id, number).await? else {
        return Ok(None);
    };
    let summary = IssueRow::find_by_statement(statement(
        format!(
            "{ISSUE_COLUMNS}, NULL AS hit_position FROM issues i {ISSUE_SCOPE} AND w.scoped_id = ?"
        ),
        [
            viewer.id.as_str().into(),
            project.id.as_str().into(),
            number.into(),
        ],
    ))
    .one(db)
    .await?
    .ok_or_else(|| missing("Issue not found"))?
    .into_summary(None)?;

    // Project maintainers are the owner and accepted admin or maintainer collaborators.
    let mut maintainers = std::collections::HashSet::new();
    if let Some(owner) = &project.owner_id {
        maintainers.insert(owner.clone());
    }
    for collaborator in project_collaborator::Entity::find()
        .filter(project_collaborator::Column::ProjectId.eq(project.id.clone()))
        .filter(project_collaborator::Column::PendingInvite.eq(false))
        .filter(
            project_collaborator::Column::Role.is_in([ProjectRole::Admin, ProjectRole::Maintainer]),
        )
        .all(db)
        .await?
    {
        maintainers.insert(collaborator.user_id);
    }
    let comments = CommentRow::find_by_statement(statement(
        "SELECT c.id, u.username AS author, c.author_id, u.avatar_url, c.content AS body,
         c.created_at FROM thread_comments c JOIN users u ON u.id = c.author_id
         WHERE c.work_item_id = ? ORDER BY c.created_at, c.id",
        [issue.work_item_id.as_str().into()],
    ))
    .all(db)
    .await?
    .into_iter()
    .map(|c| IssueComment {
        id: c.id,
        author: c.author,
        avatar_url: c.avatar_url,
        body: c.body,
        created_at: c.created_at,
        is_maintainer: maintainers.contains(&c.author_id),
    })
    .collect();
    // Assignable people: the owner, accepted collaborators, whoever is already assigned, and the
    // viewer when they maintain the project (a server admin may be none of the others).
    let viewer_maintains = can_maintain(db, &project.id, viewer).await?;
    let people = PersonRow::find_by_statement(statement(
        "SELECT u.username, u.avatar_url FROM users u WHERE u.id IN (
             SELECT owner_id FROM projects WHERE id = ?
             UNION SELECT user_id FROM project_collaborators
                 WHERE project_id = ? AND pending_invite = 0
             UNION SELECT user_id FROM issue_assignees WHERE issue_id = ?
         ) OR (u.id = ? AND ?) ORDER BY u.username",
        [
            project.id.as_str().into(),
            project.id.as_str().into(),
            issue.id.as_str().into(),
            viewer.id.as_str().into(),
            viewer_maintains.into(),
        ],
    ))
    .all(db)
    .await?
    .into_iter()
    .map(|row| IssuePerson {
        username: row.username,
        avatar_url: row.avatar_url,
        assigned_by: None,
    })
    .collect();
    let assignees = AssigneeRow::find_by_statement(statement(
        "SELECT u.username, u.avatar_url, ab.username AS assigned_by
         FROM issue_assignees a JOIN users u ON u.id = a.user_id
         LEFT JOIN users ab ON ab.id = a.assigned_by
         WHERE a.issue_id = ? ORDER BY a.created_at, u.username",
        [issue.id.as_str().into()],
    ))
    .all(db)
    .await?
    .into_iter()
    .map(|row| IssuePerson {
        username: row.username,
        avatar_url: row.avatar_url,
        assigned_by: row.assigned_by,
    })
    .collect();
    let project_labels = DetailLabelRow::find_by_statement(statement(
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
    .await?
    .into_iter()
    .map(|row| IssueDetailLabel {
        name: row.name,
        color: row.color,
        open_count: row.open_count,
        linked_at: row.linked_at,
    })
    .collect();
    let proposals = issue_proposals(db, &project.id, &issue.id).await?;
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
    let type_name = match &issue.issue_type_id {
        Some(id) => issue_type::Entity::find_by_id(id.clone())
            .one(db)
            .await?
            .map(|model| model.name),
        None => None,
    };
    let can_change_state = can_change_state(db, viewer, &path, &issue).await?;
    let answers = issue
        .form_values
        .and_then(|v| serde_json::from_value::<Vec<(String, String)>>(v).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|(label, value)| IssueAnswer { label, value })
        .collect();
    Ok(Some(IssueDetail {
        article_kind: article_kind(type_name.as_deref(), &summary.labels).into(),
        type_name,
        author_avatar: viewer_avatar(db, &issue.author_id).await?,
        summary,
        state: issue.state,
        body: issue.body,
        answers,
        comments,
        can_change_state,
        people,
        assignees,
        project_labels,
        proposals,
        viewer: viewer.username.clone(),
        week_votes,
        rank,
        open_count,
        answer_id: issue.answer_comment_id.map(|id| id.into_string()),
    }))
}

async fn viewer_avatar(db: &impl ConnectionTrait, id: &UserId) -> treat::Result<Option<String>> {
    Ok(user::Entity::find_by_id(id.clone())
        .one(db)
        .await?
        .and_then(|user| user.avatar_url))
}

async fn can_change_state(
    db: &impl ConnectionTrait,
    viewer: &user::Model,
    path: &str,
    issue: &issue::Model,
) -> treat::Result<bool> {
    Ok(issue.author_id == viewer.id
        || read_project_header(db, viewer, path)
            .await?
            .is_some_and(|p| p.can_maintain))
}

/// The review step suggests a few closed issues with matching title words.
#[treat::rpc(browser)]
pub async fn related_issues(
    state: &AppState,
    _viewer: Extract<SignedIn>,
    path: String,
    title: String,
) -> treat::Result<Vec<RelatedIssue>> {
    if title.chars().count() > 160 {
        return Err(bad("Issue title is too long"));
    }
    let project = find_project(&state.db, &path).await?;
    let mut sql = String::from("SELECT w.scoped_id AS number, i.name AS title FROM issues i
        JOIN work_items w ON w.id = i.work_item_id WHERE w.project_id = ? AND i.state = 'closed' AND (");
    let mut values = vec![project.id.as_str().into()];
    for term in title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 4)
        .take(6)
    {
        if values.len() > 1 {
            sql.push_str(" OR ");
        }
        issue_filter(
            &mut sql,
            &mut values,
            "instr(lower(i.name), lower(?)) > 0",
            term,
        );
    }
    if values.len() == 1 {
        return Ok(Vec::new());
    }
    sql.push_str(") ORDER BY i.updated_at DESC LIMIT 3");
    Ok(RelatedIssue::find_by_statement(statement(sql, values))
        .all(&state.db)
        .await?)
}

#[treat::schema]
pub struct CreateIssueForm {
    pub path: String,
    pub template: String,
    pub title: String,
    pub body: String,
    /// Values keyed by field order, with the server supplying labels and validation.
    pub answers: String,
}

fn validate_answers(
    template: &EffectiveTemplate,
    answers: &str,
) -> treat::Result<Vec<(String, String)>> {
    if answers.len() > BODY_LIMIT {
        return Err(bad("Form answers are too long"));
    }
    let mut raw: Map<String, Json> =
        serde_json::from_str(answers).map_err(|_| bad("Invalid form answers"))?;
    let mut result = Vec::new();
    for f in &template.fields {
        let answer = raw.remove(&f.order.to_string());
        let value = match (f.kind, answer) {
            (FormFieldType::Checkbox, Some(Json::Bool(true))) => "Yes".into(),
            (FormFieldType::Checkbox, Some(Json::Bool(false)) | None) => String::new(),
            (FormFieldType::Select, Some(Json::String(s)))
                if !s.is_empty() && !f.options.contains(&s) =>
            {
                return Err(bad(format!("Choose an option for {}", f.label)));
            }
            (
                FormFieldType::ShortText | FormFieldType::LongText | FormFieldType::Select,
                Some(Json::String(s)),
            ) => s.trim().to_owned(),
            (_, None) => String::new(),
            _ => return Err(bad(format!("Invalid answer for {}", f.label))),
        };
        if value.is_empty() {
            if f.required {
                return Err(bad(format!("{} is required", f.label)));
            }
        } else {
            result.push((f.label.clone(), value));
        }
    }
    if !raw.is_empty() {
        return Err(bad("Issue fields changed; reopen the form"));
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
    let number = insert_issue(&state.db, &viewer.0.0.user().id, &form).await?;
    Err(treat::redirect_local(format!("/{}/issues/{number}", form.path)).into())
}

/// The title and body checks shared by issue creation and editing.
fn issue_text<'a>(title: &'a str, body: &'a str) -> treat::Result<(&'a str, &'a str)> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 160 {
        return Err(bad("Use a title of 1 to 160 characters"));
    }
    if body.len() > BODY_LIMIT {
        return Err(bad("Description is too long"));
    }
    Ok((title, body.trim()))
}

async fn insert_issue(
    db: &(impl ConnectionTrait + TransactionTrait),
    viewer: &UserId,
    form: &CreateIssueForm,
) -> treat::Result<i32> {
    let (title, body) = issue_text(&form.title, &form.body)?;
    let project = find_project(db, &form.path).await?;
    let template = effective_templates(db, &project.id)
        .await?
        .into_iter()
        .find(|t| t.key == form.template)
        .ok_or_else(|| bad("Choose an issue type from this project"))?;
    let answers = validate_answers(&template, &form.answers)?;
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
    for name in &template.labels {
        label::Entity::insert(label::ActiveModel {
            id: Set(crate::server::typeid::LabelId::new()),
            project_id: Set(project.id.clone()),
            name: Set(name.clone()),
            description: Set(String::new()),
            color: Set(label_color(name).into()),
            created_at: Set(now),
        })
        .on_conflict_do_nothing_on([label::Column::ProjectId, label::Column::Name])
        .exec(&tx)
        .await?;
        let label = label::Entity::find()
            .filter(label::Column::ProjectId.eq(project.id.clone()))
            .filter(label::Column::Name.eq(name.clone()))
            .one(&tx)
            .await?
            .ok_or_else(|| treat::Error::internal("Issue label not found"))?;
        work_item_label::ActiveModel {
            work_item_id: Set(work_item_id.clone()),
            label_id: Set(label.id),
            created_at: Set(now),
        }
        .insert(&tx)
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
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = &viewer.0.0.user().id;
    let project = find_project(&state.db, &form.path).await?;
    let issue = find_issue(&state.db, &project.id, form.number)
        .await?
        .ok_or_else(|| missing("Issue not found"))?;
    set_vote(&state.db, viewer, issue.id, form.voted).await?;
    Ok(())
}

async fn set_vote(
    db: &impl ConnectionTrait,
    viewer: &UserId,
    issue_id: IssueId,
    voted: bool,
) -> treat::Result<()> {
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
    if body.is_empty() || body.len() > BODY_LIMIT {
        return Err(bad("Use a non-empty comment of at most 32 KB").into());
    }
    let project = find_project(&state.db, &form.path).await?;
    let issue = find_issue(&state.db, &project.id, form.number)
        .await?
        .ok_or_else(|| missing("Issue not found"))?;
    let now = Utc::now();
    thread_comment::ActiveModel {
        id: Set(ThreadCommentId::new()),
        work_item_id: Set(issue.work_item_id),
        author_id: Set(viewer.0.0.user().id.clone()),
        content: Set(body.into()),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await
    .map_err(treat::Error::from)?;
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
) -> ActionResult<()> {
    let form = form.into_inner();
    let project = find_project(&state.db, &form.path).await?;
    let issue = find_issue(&state.db, &project.id, form.number)
        .await?
        .ok_or_else(|| missing("Issue not found"))?;
    if !can_change_state(&state.db, viewer.0.0.user(), &form.path, &issue).await? {
        return Err(treat::Error::public(
            "Only the author or a project maintainer can change issue state",
        )
        .with_status(FailureStatus::FORBIDDEN)
        .into());
    }
    let mut active: issue::ActiveModel = issue.into();
    active.state = Set(if form.closed {
        IssueState::Closed
    } else {
        IssueState::Open
    });
    active.updated_at = Set(Utc::now());
    active.update(&state.db).await.map_err(treat::Error::from)?;
    Ok(())
}

#[treat::schema]
pub struct EditIssueForm {
    pub path: String,
    pub number: i32,
    pub title: String,
    pub body: String,
}

#[treat::schema]
pub struct DeleteIssueForm {
    pub path: String,
    pub number: i32,
}

async fn manageable_issue(
    db: &impl ConnectionTrait,
    viewer: &user::Model,
    path: &str,
    number: i32,
) -> treat::Result<issue::Model> {
    let project = find_project(db, path).await?;
    let issue = find_issue(db, &project.id, number)
        .await?
        .ok_or_else(|| missing("Issue not found"))?;
    if !can_change_state(db, viewer, path, &issue).await? {
        return Err(treat::Error::public(
            "Only the author or a project maintainer can manage this issue",
        )
        .with_status(FailureStatus::FORBIDDEN));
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
    let issue = manageable_issue(&state.db, viewer.0.0.user(), &form.path, form.number).await?;
    let (title, body) = issue_text(&form.title, &form.body)?;
    let mut active: issue::ActiveModel = issue.into();
    active.name = Set(title.into());
    active.body = Set(body.into());
    active.updated_at = Set(Utc::now());
    active.update(&state.db).await.map_err(treat::Error::from)?;
    Err(treat::redirect_local(format!("/{}/issues/{}", form.path, form.number)).into())
}

#[treat::rpc(browser)]
pub async fn delete_issue(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<DeleteIssueForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let issue = manageable_issue(&state.db, viewer.0.0.user(), &form.path, form.number).await?;
    // The work item owns the issue, labels, and discussion; deleting it cascades to them.
    work_item::Entity::delete_by_id(issue.work_item_id)
        .exec(&state.db)
        .await
        .map_err(treat::Error::from)?;
    Err(treat::redirect_local(format!("/{}/issues", form.path)).into())
}

/// The kind of change the issue detail sidebar or reply menu asks for.
#[treat::schema]
pub struct IssueDetailForm {
    pub path: String,
    pub number: i32,
    /// `assignee`, `label`, `proposal`, or `answer`.
    pub kind: String,
    /// A username, label name, proposal number, or comment ID, depending on `kind`.
    pub target: String,
    pub enabled: bool,
}

#[treat::rpc(browser)]
pub async fn update_issue_detail(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<IssueDetailForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    if form.target.len() > 256 {
        return Err(bad("Choose a shorter value").into());
    }
    let db = &state.db;
    let viewer = viewer.0.0.user();
    let project = find_project(db, &form.path).await?;
    let issue = find_issue(db, &project.id, form.number)
        .await?
        .ok_or_else(|| missing("Issue not found"))?;
    let maintainer = can_change_state(db, viewer, &form.path, &issue).await?;
    match form.kind.as_str() {
        "assignee" => {
            update_assignee(
                db,
                viewer,
                &project,
                &issue,
                &form.target,
                form.enabled,
                maintainer,
            )
            .await?
        }
        "label" => {
            require_manager(
                maintainer,
                "Only the author or a project maintainer can change labels",
            )?;
            update_label(db, &project, &issue, &form.target, form.enabled).await?
        }
        "proposal" => {
            require_manager(
                maintainer,
                "Only the author or a project maintainer can link proposals",
            )?;
            update_proposal_link(db, &project, &issue, &form.target, form.enabled).await?
        }
        "answer" => {
            require_manager(
                maintainer,
                "Only the author or a project maintainer can mark the answer",
            )?;
            update_answer(db, &issue, &form.target, form.enabled).await?
        }
        _ => return Err(bad("Choose a supported issue change").into()),
    }
    Ok(())
}

fn require_manager(allowed: bool, message: &str) -> treat::Result<()> {
    if allowed {
        Ok(())
    } else {
        Err(treat::Error::public(message.to_owned()).with_status(FailureStatus::FORBIDDEN))
    }
}

async fn update_assignee(
    db: &impl ConnectionTrait,
    viewer: &user::Model,
    project: &project::Model,
    issue: &issue::Model,
    target: &str,
    enabled: bool,
    maintainer: bool,
) -> treat::Result<()> {
    let Some(assignee) = user::Entity::find()
        .filter(user::Column::Username.eq(target.trim_start_matches('@')))
        .one(db)
        .await?
    else {
        return Err(missing("No such user"));
    };
    if !maintainer && assignee.id != viewer.id {
        return require_manager(false, "Only a project maintainer can assign other people");
    }
    // Assignable people are the owner, accepted collaborators, whoever is already assigned, and
    // a viewer assigning themselves on a project they maintain.
    let member = project.owner_id.as_ref() == Some(&assignee.id)
        || project_collaborator::Entity::find()
            .filter(project_collaborator::Column::ProjectId.eq(project.id.clone()))
            .filter(project_collaborator::Column::UserId.eq(assignee.id.clone()))
            .filter(project_collaborator::Column::PendingInvite.eq(false))
            .count(db)
            .await?
            > 0
        || issue_assignee::Entity::find_by_id((issue.id.clone(), assignee.id.clone()))
            .one(db)
            .await?
            .is_some()
        || (assignee.id == viewer.id && can_maintain(db, &project.id, viewer).await?);
    if !member {
        return Err(bad("Only project contributors can be assigned"));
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

async fn update_label(
    db: &impl ConnectionTrait,
    project: &project::Model,
    issue: &issue::Model,
    target: &str,
    enabled: bool,
) -> treat::Result<()> {
    let Some(label) = label::Entity::find()
        .filter(label::Column::ProjectId.eq(project.id.clone()))
        .filter(label::Column::Name.eq(target))
        .one(db)
        .await?
    else {
        return Err(missing("No such label in this project"));
    };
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
) -> treat::Result<()> {
    let number: i32 = target
        .trim_start_matches('#')
        .parse()
        .map_err(|_| bad("Choose a proposal of this project"))?;
    let proposal = proposal::Entity::find()
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.eq(project.id.clone()))
        .filter(work_item::Column::ScopedId.eq(number))
        .one(db)
        .await?
        .ok_or_else(|| missing("No such proposal in this project"))?;
    let linked = proposal_issue::Entity::find_by_id((proposal.id.clone(), issue.id.clone()))
        .one(db)
        .await?
        .is_some();
    if enabled {
        if !matches!(
            proposal.state,
            crate::server::enums::ProposalState::Draft | crate::server::enums::ProposalState::Open
        ) && !linked
        {
            return Err(bad("Only open proposals can be linked"));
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
) -> treat::Result<()> {
    let kind = article_kind(
        match &issue.issue_type_id {
            Some(id) => issue_type::Entity::find_by_id(id.clone())
                .one(db)
                .await?
                .map(|model| model.name),
            None => None,
        }
        .as_deref(),
        &labels_of(db, issue).await?,
    );
    if kind != "question" {
        return Err(bad("Only a question can be answered"));
    }
    let comment_id =
        ThreadCommentId::parse(target).map_err(|_| bad("Choose a reply of this issue"))?;
    let comment = thread_comment::Entity::find_by_id(comment_id)
        .filter(thread_comment::Column::WorkItemId.eq(issue.work_item_id.clone()))
        .one(db)
        .await?
        .ok_or_else(|| missing("No such reply"))?;
    let next = if enabled { Some(comment.id) } else { None };
    let mut active: issue::ActiveModel = issue.clone().into();
    active.answer_comment_id = Set(next);
    active.updated_at = Set(Utc::now());
    active.update(db).await.map_err(treat::Error::from)?;
    Ok(())
}

async fn labels_of(
    db: &impl ConnectionTrait,
    issue: &issue::Model,
) -> treat::Result<Vec<IssueLabel>> {
    Ok(LabelRow::find_by_statement(statement(
        "SELECT l.name, l.color, 0 AS count FROM work_item_labels wl
         JOIN labels l ON l.id = wl.label_id WHERE wl.work_item_id = ? ORDER BY l.name",
        [issue.work_item_id.as_str().into()],
    ))
    .all(db)
    .await?
    .into_iter()
    .map(|row| IssueLabel {
        name: row.name,
        color: row.color,
        count: 0,
    })
    .collect())
}

async fn touch_issue(db: &impl ConnectionTrait, issue: &issue::Model) -> treat::Result<()> {
    let mut active: issue::ActiveModel = issue.clone().into();
    active.updated_at = Set(Utc::now());
    active.update(db).await.map_err(treat::Error::from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::enums::ProjectRole;
    use crate::server::project::Limits;
    use crate::tests::TestStore;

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
            answers: "{}".into(),
        };
        assert!(insert_issue(db, &viewer.id, &bug).await.is_err());
        bug.answers = r#"{"0":"Run clone","1":"Clone succeeds","2":"Clone hangs"}"#.into();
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
                    answers: bug.answers.clone(),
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
            sort: "relevance".into(),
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
            sort: "oldest".into(),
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

        let matches = search.palette(&ids[0], "clon").await.unwrap();
        assert_eq!(
            matches
                .iter()
                .map(|hit| (hit.kind, hit.number, hit.title.as_str()))
                .collect::<Vec<_>>(),
            [
                (crate::server::enums::WorkItemKind::Issue, 1, "Clone hangs"),
                (crate::server::enums::WorkItemKind::Issue, 2, "Server hangs"),
            ],
        );
        assert!(search.palette(&ids[1], "#2").await.unwrap().is_empty());
        let exact = search.palette(&ids[0], "#2").await.unwrap();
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
                    answers: r#"{"0":"Run clone","1":"Clone succeeds","2":"Clone hangs"}"#.into(),
                },
            )
            .await
            .unwrap(),
            3
        );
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
                answers: "{}".into(),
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
                answers: r#"{"0":"a","1":"b","2":"c"}"#.into(),
            },
        )
        .await
        .unwrap();
        let question = find_issue(db, &project.id, 1).await.unwrap().unwrap();
        let bug = find_issue(db, &project.id, 2).await.unwrap().unwrap();

        // A label of another project cannot be attached through the issue's project.
        label::ActiveModel {
            id: Set(crate::server::typeid::LabelId::new()),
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
            update_assignee(
                db,
                &owner,
                &project,
                &question,
                &outsider.username,
                true,
                true
            )
            .await
            .is_err()
        );
        update_assignee(db, &owner, &project, &question, "owner", true, true)
            .await
            .unwrap();
        let assignee = issue_assignee::Entity::find_by_id((question.id.clone(), owner.id.clone()))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(assignee.assigned_by, Some(owner.id.clone()));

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
        assert_eq!(
            article_kind(
                None,
                &[IssueLabel {
                    name: "bug".into(),
                    color: String::new(),
                    count: 0,
                }]
            ),
            "bug"
        );

        // A linked proposal shows on the issue with the ref it was opened from.
        let proposal_item = WorkItemId::new();
        work_item::ActiveModel {
            id: Set(proposal_item.clone()),
            project_id: Set(project.id.clone()),
            scoped_id: Set(3),
            kind: Set(crate::server::enums::WorkItemKind::Proposal),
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
            state: Set(crate::server::enums::ProposalState::Open),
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
