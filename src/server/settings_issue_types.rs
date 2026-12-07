//! Maintainer-defined issue types: the forms a project offers in guided issue creation.
//!
//! A project starts with the three built-in templates (`bug`, `feature`, `question`). Editing
//! one materializes it as an `issue_types` row whose ID is derived from the project and the
//! built-in key, so the row stays recognizable even when its name changes. Custom types are
//! ordinary rows with random TypeIDs. The effective list keeps every untouched default between
//! the materialized ones and appends custom types.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, Set, SqlErr,
    SqliteTransactionMode, TransactionOptions, TransactionTrait,
};
use serde_json::Value;
use treat::FailureStatus;
use treat::form::{ActionError, ActionResult};
use treat::schema::{Issue, issue};

use crate::AppState;
use crate::server::entities::{
    issue_type, issue_type_form_field, issue_type_label, label, project,
};
use crate::server::enums::FormFieldType;
use crate::server::issues::{self, BUILTIN_KEYS, EffectiveTemplate, IssueField};
use crate::server::settings::SaveProjectIssueType;
use crate::server::typeid::{IssueTypeId, LabelId, ProjectId};

const MAX_NAME: usize = 80;
const MAX_DESCRIPTION: usize = 2_048;
const MAX_FORM_TITLE: usize = 160;
const MAX_FORM_INTRO: usize = 2_048;
const MAX_FIELD_LABEL: usize = 200;
const MAX_FIELD_DESCRIPTION: usize = 1_000;
const MAX_OPTION: usize = 100;
const MAX_LABEL_NAME: usize = 64;
const NAME_CONFLICT: &str = "An issue type with this name already exists";

/// One issue type as the project settings editor sees it.
#[treat::schema]
pub struct SettingsIssueType {
    /// Empty when creating, a built-in key when editing a default, or the TypeID of a saved type.
    pub key: String,
    pub name: String,
    pub description: String,
    pub form_title: String,
    pub form_intro: Option<String>,
    /// Label names attached to new issues of this type, ordered by name.
    pub labels: Vec<String>,
    /// The ordered custom questions. The title is a fixed system field and is not part of this
    /// list.
    pub fields: Vec<IssueField>,
}

impl From<EffectiveTemplate> for SettingsIssueType {
    fn from(template: EffectiveTemplate) -> Self {
        Self {
            key: template.key,
            name: template.name,
            description: template.description,
            form_title: template.form_title,
            form_intro: template.form_intro,
            labels: template.labels,
            fields: template.fields,
        }
    }
}

/// One custom question of an issue type, as the settings editor submits it.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct IssueFieldInput {
    pub label: String,
    /// Empty for none.
    pub description: String,
    pub required: bool,
    pub kind: FormFieldType,
    /// The choices of a select field; other kinds drop them.
    #[check(max_items(50))]
    pub options: Vec<String>,
}

/// The effective issue types of `project`, in the order guided creation offers them.
pub(crate) async fn issue_types(
    state: &AppState,
    project: &project::Model,
) -> treat::Result<Vec<SettingsIssueType>> {
    Ok(issues::effective_templates(&state.db, &project.id)
        .await?
        .into_iter()
        .map(SettingsIssueType::from)
        .collect())
}

struct FieldSpec {
    label: String,
    description: Option<String>,
    required: bool,
    kind: FormFieldType,
    options: Vec<String>,
}

/// The issue of `value` when it is longer than `max` characters or holds a control character.
fn text_issue(value: &str, what: &str, max: usize) -> Option<Issue> {
    if value.chars().count() > max {
        Some(issue("too_long", format!("{what} is too long")))
    } else if value.chars().any(char::is_control) {
        Some(issue(
            "control_character",
            format!("{what} contains a control character"),
        ))
    } else {
        None
    }
}

fn parse_fields(fields: &[IssueFieldInput]) -> Result<Vec<FieldSpec>, Issue> {
    let mut seen = HashSet::new();
    let mut specs = Vec::with_capacity(fields.len());
    for (index, field) in fields.iter().enumerate() {
        let label = field.label.trim();
        if label.is_empty() {
            return Err(issue("empty_label", "Every form field needs a label")
                .at(treat::field!(SaveProjectIssueType.fields[index].label)));
        }
        if let Some(problem) = text_issue(label, "A form field label", MAX_FIELD_LABEL) {
            return Err(problem.at(treat::field!(SaveProjectIssueType.fields[index].label)));
        }
        if !seen.insert(label.to_lowercase()) {
            return Err(issue(
                "repeated_label",
                format!("The form field {label:?} is repeated"),
            )
            .at(treat::field!(SaveProjectIssueType.fields[index].label)));
        }
        let description = field.description.trim();
        if description.chars().count() > MAX_FIELD_DESCRIPTION {
            return Err(issue(
                "too_long",
                format!("The description of {label:?} is too long"),
            )
            .at(treat::field!(
                SaveProjectIssueType.fields[index].description
            )));
        }
        let mut options = Vec::new();
        if field.kind == FormFieldType::Select {
            for (option_index, option) in field.options.iter().enumerate() {
                let option = option.trim();
                if option.is_empty() {
                    continue;
                }
                if option.chars().count() > MAX_OPTION {
                    return Err(
                        issue("too_long", format!("An option of {label:?} is too long")).at(
                            treat::field!(SaveProjectIssueType.fields[index].options[option_index]),
                        ),
                    );
                }
                if !options.iter().any(|known| known == option) {
                    options.push(option.to_owned());
                }
            }
            if options.is_empty() {
                return Err(issue(
                    "no_options",
                    format!("Add at least one option to {label:?}"),
                )
                .at(treat::field!(SaveProjectIssueType.fields[index].options)));
            }
        }
        specs.push(FieldSpec {
            label: label.to_owned(),
            description: (!description.is_empty()).then(|| description.to_owned()),
            required: field.required,
            kind: field.kind,
            options,
        });
    }
    Ok(specs)
}

fn parse_labels(names: &[String]) -> Result<Vec<String>, Issue> {
    let mut seen = HashSet::new();
    let mut labels = Vec::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        let name = name.trim();
        if name.is_empty() {
            return Err(issue("empty_label", "A default label needs a name")
                .at(treat::field!(SaveProjectIssueType.labels[index])));
        }
        if let Some(problem) = text_issue(name, &format!("The label {name:?}"), MAX_LABEL_NAME) {
            return Err(problem.at(treat::field!(SaveProjectIssueType.labels[index])));
        }
        if seen.insert(name.to_lowercase()) {
            labels.push(name.to_owned());
        }
    }
    Ok(labels)
}

/// Replaces the labels of `issue_type_id` with `names`, creating missing project labels.
/// Existing issues keep the labels they already carry.
async fn replace_labels(
    tx: &impl ConnectionTrait,
    project: &ProjectId,
    issue_type_id: &IssueTypeId,
    names: &[String],
) -> treat::Result<()> {
    let mut known: HashMap<String, LabelId> = label::Entity::find()
        .filter(label::Column::ProjectId.eq(project.clone()))
        .all(tx)
        .await?
        .into_iter()
        .map(|row| (row.name.to_lowercase(), row.id))
        .collect();
    let mut ids = Vec::with_capacity(names.len());
    for name in names {
        let key = name.to_lowercase();
        if let Some(id) = known.get(&key) {
            ids.push(id.clone());
            continue;
        }
        label::Entity::insert(label::ActiveModel {
            id: Set(LabelId::new()),
            project_id: Set(project.clone()),
            name: Set(name.clone()),
            description: Set(String::new()),
            color: Set(issues::label_color(name).into()),
            created_at: Set(Utc::now()),
        })
        .on_conflict_do_nothing_on([label::Column::ProjectId, label::Column::Name])
        .exec(tx)
        .await?;
        let stored = label::Entity::find()
            .filter(label::Column::ProjectId.eq(project.clone()))
            .all(tx)
            .await?
            .into_iter()
            .find(|row| row.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| treat::Error::internal("Issue label not found"))?;
        known.insert(key, stored.id.clone());
        ids.push(stored.id);
    }
    issue_type_label::Entity::delete_many()
        .filter(issue_type_label::Column::IssueTypeId.eq(issue_type_id.clone()))
        .exec(tx)
        .await?;
    if !ids.is_empty() {
        issue_type_label::Entity::insert_many(ids.into_iter().map(|label_id| {
            issue_type_label::ActiveModel {
                issue_type_id: Set(issue_type_id.clone()),
                label_id: Set(label_id),
            }
        }))
        .exec(tx)
        .await?;
    }
    Ok(())
}

async fn replace_fields(
    tx: &impl ConnectionTrait,
    issue_type_id: &IssueTypeId,
    fields: &[FieldSpec],
) -> treat::Result<()> {
    issue_type_form_field::Entity::delete_many()
        .filter(issue_type_form_field::Column::IssueTypeId.eq(issue_type_id.clone()))
        .exec(tx)
        .await?;
    if fields.is_empty() {
        return Ok(());
    }
    issue_type_form_field::Entity::insert_many((0..).zip(fields).map(|(order, field)| {
        issue_type_form_field::ActiveModel {
            issue_type_id: Set(issue_type_id.clone()),
            order: Set(order),
            label: Set(field.label.clone()),
            description: Set(field.description.clone()),
            required: Set(field.required),
            field_type: Set(field.kind),
            options: Set(
                (field.kind == FormFieldType::Select).then(|| Value::from(field.options.clone()))
            ),
        }
    }))
    .exec(tx)
    .await?;
    Ok(())
}

fn name_taken() -> Issue {
    issue("name_taken", NAME_CONFLICT).at(treat::field!(SaveProjectIssueType.name))
}

fn map_db(err: DbErr) -> ActionError {
    match err.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => name_taken().into(),
        _ => treat::Error::from(err).into(),
    }
}

/// Where a save of `key` goes: the key the effective list knows the type by, the ID of its row
/// (`None` for a new type), and whether that row exists. An empty key creates a type, a
/// built-in key materializes or edits a default, and a TypeID edits a saved type.
async fn resolve_target(
    tx: &impl ConnectionTrait,
    project: &project::Model,
    key: &str,
) -> treat::Result<(String, Option<IssueTypeId>, bool)> {
    if key.is_empty() {
        return Ok((String::new(), None, false));
    }
    if let Some(builtin) = BUILTIN_KEYS.into_iter().find(|builtin| *builtin == key) {
        let id = issues::builtin_type_id(&project.id, builtin);
        let exists = issue_type::Entity::find_by_id(id.clone())
            .filter(issue_type::Column::ProjectId.eq(project.id.clone()))
            .one(tx)
            .await?
            .is_some();
        return Ok((builtin.to_owned(), Some(id), exists));
    }
    let foreign = || {
        treat::Error::public("Choose an issue type from this project")
            .with_status(FailureStatus::BAD_REQUEST)
    };
    let id = IssueTypeId::parse(key).map_err(|_| foreign())?;
    let Some(row) = issue_type::Entity::find_by_id(id.clone()).one(tx).await? else {
        return Err(treat::Error::public(
            "This issue type is no longer available. Reload the settings.",
        )
        .with_status(FailureStatus::CONFLICT));
    };
    if row.project_id != project.id {
        return Err(foreign());
    }
    let effective_key = issues::builtin_key_for(&project.id, &id)
        .map_or_else(|| id.as_str().to_owned(), str::to_owned);
    Ok((effective_key, Some(id), true))
}

/// Saves the issue type of `form` in `project` (see [`resolve_target`] for what its key does).
pub(crate) async fn save_issue_type(
    state: &AppState,
    project: &project::Model,
    form: &SaveProjectIssueType,
) -> ActionResult<()> {
    let name = form.name.trim();
    if name.is_empty() {
        return Err(issue("empty_name", "Give the issue type a name")
            .at(treat::field!(SaveProjectIssueType.name))
            .into());
    }
    if let Some(problem) = text_issue(name, "The issue type name", MAX_NAME) {
        return Err(problem.at(treat::field!(SaveProjectIssueType.name)).into());
    }
    let description = form.description.trim();
    if description.chars().count() > MAX_DESCRIPTION {
        return Err(issue("too_long", "The issue type description is too long")
            .at(treat::field!(SaveProjectIssueType.description))
            .into());
    }
    let title = form.form_title.trim();
    if title.is_empty() {
        return Err(issue("empty_title", "Give the form a title")
            .at(treat::field!(SaveProjectIssueType.form_title))
            .into());
    }
    if let Some(problem) = text_issue(title, "The form title", MAX_FORM_TITLE) {
        return Err(problem
            .at(treat::field!(SaveProjectIssueType.form_title))
            .into());
    }
    let intro = form.form_intro.trim();
    if intro.chars().count() > MAX_FORM_INTRO {
        return Err(issue("too_long", "The form introduction is too long")
            .at(treat::field!(SaveProjectIssueType.form_intro))
            .into());
    }
    let fields = parse_fields(&form.fields)?;
    let labels = parse_labels(&form.labels)?;

    let tx = state
        .db
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        })
        .await
        .map_err(treat::Error::from)?;
    let (effective_key, target_id, exists) = resolve_target(&tx, project, form.key.trim()).await?;

    let effective = issues::effective_templates(&tx, &project.id)
        .await
        .map_err(treat::Error::from)?;
    if effective
        .iter()
        .any(|template| template.key != effective_key && template.name.eq_ignore_ascii_case(name))
    {
        return Err(name_taken().into());
    }

    let id = target_id.unwrap_or_else(IssueTypeId::new);
    let intro = (!intro.is_empty()).then(|| intro.to_owned());
    if exists {
        issue_type::ActiveModel {
            id: Set(id.clone()),
            name: Set(name.to_owned()),
            description: Set(description.to_owned()),
            form_title: Set(title.to_owned()),
            form_intro: Set(intro),
            ..Default::default()
        }
        .update(&tx)
        .await
        .map_err(map_db)?;
    } else {
        issue_type::ActiveModel {
            id: Set(id.clone()),
            project_id: Set(project.id.clone()),
            name: Set(name.to_owned()),
            description: Set(description.to_owned()),
            form_title: Set(title.to_owned()),
            form_intro: Set(intro),
            created_at: Set(Utc::now()),
        }
        .insert(&tx)
        .await
        .map_err(map_db)?;
    }
    replace_fields(&tx, &id, &fields).await?;
    replace_labels(&tx, &project.id, &id, &labels).await?;
    tx.commit().await.map_err(treat::Error::from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::enums::ProjectRole;
    use crate::server::project::Limits;
    use crate::tests::TestStore;
    use treat::axum::http::StatusCode;

    async fn new_project(state: &AppState, path: &str) -> project::Model {
        let now = Utc::now();
        project::ActiveModel {
            id: Set(ProjectId::new()),
            name: Set(path.rsplit('/').next().unwrap_or(path).into()),
            path: Set(path.into()),
            trunk_merge_role: Set(ProjectRole::Maintainer),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&state.db)
        .await
        .unwrap()
    }

    fn field(label: &str, kind: FormFieldType, options: &[&str]) -> IssueFieldInput {
        IssueFieldInput {
            label: label.into(),
            description: String::new(),
            required: false,
            kind,
            options: options.iter().map(|&option| option.into()).collect(),
        }
    }

    fn form(
        project: &project::Model,
        key: &str,
        name: &str,
        fields: Vec<IssueFieldInput>,
        labels: &[&str],
    ) -> SaveProjectIssueType {
        SaveProjectIssueType {
            path: project.path.clone(),
            project_id: project.id.to_string(),
            key: key.into(),
            name: name.into(),
            description: String::new(),
            form_title: "Title".into(),
            form_intro: String::new(),
            fields,
            labels: labels.iter().map(|&label| label.into()).collect(),
        }
    }

    fn issue_code(err: ActionError) -> String {
        match err {
            ActionError::Issues(issues) => issues[0].code().to_owned(),
            ActionError::Error(err) => panic!("expected an issue, got {err}"),
        }
    }

    #[tokio::test]
    async fn issue_types_round_trip_keep_defaults_and_guard_projects() {
        let store = TestStore::new().await;
        let state = store.state(Limits::default()).await;
        let project = new_project(&state, "alice/alpha").await;
        let other = new_project(&state, "alice/beta").await;

        let defaults = issue_types(&state, &project).await.unwrap();
        assert_eq!(
            defaults.iter().map(|t| t.key.as_str()).collect::<Vec<_>>(),
            BUILTIN_KEYS.to_vec()
        );
        assert_eq!(defaults[0].labels, ["bug"]);
        assert_eq!(defaults[0].fields.len(), 4);

        let mut triage = form(
            &project,
            "",
            "Triage",
            vec![
                IssueFieldInput {
                    description: "Screen or file".into(),
                    required: true,
                    ..field("Where?", FormFieldType::ShortText, &[])
                },
                field("Severity", FormFieldType::Select, &["Low", "High"]),
            ],
            &["bug", "needs triage"],
        );
        triage.description = "Triage notes".into();
        triage.form_title = "Triage form".into();
        triage.form_intro = "Tell us about the problem.".into();
        save_issue_type(&state, &project, &triage).await.unwrap();

        let types = issue_types(&state, &project).await.unwrap();
        assert_eq!(types.len(), 4);
        let custom = types.last().unwrap();
        assert_eq!(custom.name, "Triage");
        assert!(IssueTypeId::parse(&custom.key).is_ok());
        assert_eq!(custom.labels, ["bug", "needs triage"]);
        assert_eq!(custom.fields[1].order, 1);
        assert_eq!(custom.fields[1].kind, FormFieldType::Select);
        assert_eq!(custom.fields[1].options, ["Low", "High"]);

        let err = save_issue_type(&state, &project, &form(&project, "", "triage", vec![], &[]))
            .await
            .unwrap_err();
        assert_eq!(issue_code(err), "name_taken");

        let err = save_issue_type(
            &state,
            &other,
            &form(&other, &custom.key, "Triage", vec![], &[]),
        )
        .await
        .unwrap_err();
        let ActionError::Error(err) = err else {
            panic!("expected an error");
        };
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        save_issue_type(
            &state,
            &project,
            &form(
                &project,
                "question",
                "Ask a question",
                vec![field(
                    "What have you tried?",
                    FormFieldType::LongText,
                    &["dropped"],
                )],
                &["question", "support"],
            ),
        )
        .await
        .unwrap();

        let types = issue_types(&state, &project).await.unwrap();
        assert_eq!(types.len(), 4);
        let question = types.iter().find(|t| t.key == "question").unwrap();
        assert_eq!(question.labels, ["question", "support"]);
        assert_eq!(question.fields.len(), 1);
        assert!(question.fields[0].options.is_empty());
        assert_eq!(
            types.iter().find(|t| t.key == "bug").unwrap().fields.len(),
            4
        );

        let long = "x".repeat(MAX_FIELD_LABEL + 1);
        let err = save_issue_type(
            &state,
            &project,
            &form(
                &project,
                "",
                "Long",
                vec![field(&long, FormFieldType::ShortText, &[])],
                &[],
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(issue_code(err), "too_long");

        let err = save_issue_type(
            &state,
            &project,
            &form(
                &project,
                "",
                "No options",
                vec![field("Pick", FormFieldType::Select, &[" "])],
                &[],
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(issue_code(err), "no_options");
    }
}
