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
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, SqlErr,
    SqliteTransactionMode, TransactionOptions, TransactionTrait,
};
use serde::Deserialize;
use serde_json::Value;
use treat::FailureStatus;

use crate::AppState;
use crate::server::entities::{
    issue_type, issue_type_form_field, issue_type_label, label, project,
};
use crate::server::enums::FormFieldType;
use crate::server::issues::{self, BUILTIN_KEYS, IssueField};
use crate::server::typeid::{IssueTypeId, LabelId, ProjectId};

const MAX_NAME: usize = 80;
const MAX_DESCRIPTION: usize = 2_048;
const MAX_FORM_TITLE: usize = 160;
const MAX_FORM_INTRO: usize = 2_048;
const MAX_FIELDS_JSON: usize = 64 * 1_024;
const MAX_LABELS_JSON: usize = 8 * 1_024;
const MAX_FIELDS: usize = 50;
const MAX_FIELD_LABEL: usize = 200;
const MAX_FIELD_DESCRIPTION: usize = 1_000;
const MAX_OPTIONS: usize = 50;
const MAX_OPTION: usize = 100;
const MAX_LABELS: usize = 20;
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

fn bad(message: impl Into<String>) -> treat::Error {
    treat::Error::public(message.into()).with_status(FailureStatus::BAD_REQUEST)
}

fn conflict(message: impl Into<String>) -> treat::Error {
    treat::Error::public(message.into()).with_status(FailureStatus::CONFLICT)
}

fn map_db(err: sea_orm::DbErr) -> treat::Error {
    match err.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => conflict(NAME_CONFLICT),
        _ => treat::Error::from(err),
    }
}

/// The effective issue types of `project`, in the order guided creation offers them.
pub(crate) async fn issue_types(
    state: &AppState,
    project: &project::Model,
) -> treat::Result<Vec<SettingsIssueType>> {
    Ok(issues::effective_templates(&state.db, &project.id)
        .await?
        .into_iter()
        .map(|template| SettingsIssueType {
            key: template.key,
            name: template.name,
            description: template.description,
            form_title: template.form_title,
            form_intro: template.form_intro,
            labels: template.labels,
            fields: template.fields,
        })
        .collect())
}

#[derive(Deserialize)]
struct RawField {
    label: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    required: bool,
    kind: String,
    #[serde(default)]
    options: Vec<String>,
}

struct FieldSpec {
    label: String,
    description: Option<String>,
    required: bool,
    kind: FormFieldType,
    options: Vec<String>,
}

fn check_text(value: &str, field: &str, max: usize) -> treat::Result<()> {
    if value.chars().count() > max {
        return Err(bad(format!("{field} is too long")));
    }
    if value.chars().any(char::is_control) {
        return Err(bad(format!("{field} contains a control character")));
    }
    Ok(())
}

fn parse_fields(fields_json: &str) -> treat::Result<Vec<FieldSpec>> {
    if fields_json.len() > MAX_FIELDS_JSON {
        return Err(bad("The form fields are too long"));
    }
    let raw: Vec<RawField> =
        serde_json::from_str(fields_json).map_err(|_| bad("Invalid form fields"))?;
    if raw.len() > MAX_FIELDS {
        return Err(bad(format!("Use at most {MAX_FIELDS} form fields")));
    }
    let mut seen = HashSet::new();
    let mut fields = Vec::with_capacity(raw.len());
    for field in raw {
        let label = field.label.trim();
        if label.is_empty() {
            return Err(bad("Every form field needs a label"));
        }
        check_text(label, "A form field label", MAX_FIELD_LABEL)?;
        if !seen.insert(label.to_lowercase()) {
            return Err(bad(format!("The form field {label:?} is repeated")));
        }
        let kind = FormFieldType::parse(&field.kind)
            .ok_or_else(|| bad(format!("Choose a kind for the form field {label:?}")))?;
        let description = field
            .description
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        if let Some(description) = &description
            && description.chars().count() > MAX_FIELD_DESCRIPTION
        {
            return Err(bad(format!("The description of {label:?} is too long")));
        }
        let mut options = Vec::new();
        let mut option_seen = HashSet::new();
        for option in field.options {
            let option = option.trim();
            if option.is_empty() {
                continue;
            }
            if option.chars().count() > MAX_OPTION {
                return Err(bad(format!("An option of {label:?} is too long")));
            }
            if option_seen.insert(option.to_owned()) {
                options.push(option.to_owned());
            }
        }
        if options.len() > MAX_OPTIONS {
            return Err(bad(format!("{label:?} has too many options")));
        }
        match kind {
            FormFieldType::Select if options.is_empty() => {
                return Err(bad(format!("Add at least one option to {label:?}")));
            }
            FormFieldType::Select => (),
            _ if !options.is_empty() => {
                return Err(bad(format!("Only select fields take options ({label:?})")));
            }
            _ => (),
        }
        fields.push(FieldSpec {
            label: label.to_owned(),
            description,
            required: field.required,
            kind,
            options,
        });
    }
    Ok(fields)
}

fn parse_labels(labels_json: &str) -> treat::Result<Vec<String>> {
    if labels_json.len() > MAX_LABELS_JSON {
        return Err(bad("The default labels are too long"));
    }
    let raw: Vec<String> =
        serde_json::from_str(labels_json).map_err(|_| bad("Invalid default labels"))?;
    if raw.len() > MAX_LABELS {
        return Err(bad(format!("Use at most {MAX_LABELS} default labels")));
    }
    let mut seen = HashSet::new();
    let mut labels = Vec::with_capacity(raw.len());
    for name in raw {
        let name = name.trim();
        if name.is_empty() {
            return Err(bad("A default label needs a name"));
        }
        if name.chars().count() > MAX_LABEL_NAME {
            return Err(bad(format!("The label {name:?} is too long")));
        }
        check_text(name, &format!("The label {name:?}"), MAX_LABEL_NAME)?;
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
    for label_id in ids {
        issue_type_label::ActiveModel {
            issue_type_id: Set(issue_type_id.clone()),
            label_id: Set(label_id),
        }
        .insert(tx)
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
    for (order, field) in fields.iter().enumerate() {
        let options = match field.kind {
            FormFieldType::Select => Some(Value::Array(
                field
                    .options
                    .iter()
                    .map(|option| Value::String(option.clone()))
                    .collect(),
            )),
            _ => None,
        };
        issue_type_form_field::ActiveModel {
            issue_type_id: Set(issue_type_id.clone()),
            order: Set(i32::try_from(order).map_err(|_| bad("Too many form fields"))?),
            label: Set(field.label.clone()),
            description: Set(field.description.clone()),
            required: Set(field.required),
            field_type: Set(field.kind),
            options: Set(options),
        }
        .insert(tx)
        .await?;
    }
    Ok(())
}

/// Creates a type when `key` is empty, materializes or edits a default when `key` is a built-in
/// key, and edits a saved type when `key` is its TypeID.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn save_issue_type(
    state: &AppState,
    project: &project::Model,
    key: &str,
    name: &str,
    description: &str,
    title: &str,
    intro: &str,
    fields_json: &str,
    labels_json: &str,
) -> treat::Result<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(bad("Give the issue type a name"));
    }
    check_text(name, "The issue type name", MAX_NAME)?;
    let description = description.trim();
    if description.chars().count() > MAX_DESCRIPTION {
        return Err(bad("The issue type description is too long"));
    }
    let title = title.trim();
    if title.is_empty() || title.chars().count() > MAX_FORM_TITLE {
        return Err(bad(format!(
            "Use a form title of 1 to {MAX_FORM_TITLE} characters"
        )));
    }
    check_text(title, "The form title", MAX_FORM_TITLE)?;
    let intro = intro.trim();
    if intro.chars().count() > MAX_FORM_INTRO {
        return Err(bad("The form introduction is too long"));
    }
    let fields = parse_fields(fields_json)?;
    let labels = parse_labels(labels_json)?;

    let tx = state
        .db
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        })
        .await?;

    let key = key.trim();
    let mut existing = None;
    let mut target_id = None;
    let effective_key: String;
    if key.is_empty() {
        effective_key = String::new();
    } else if let Some(builtin) = BUILTIN_KEYS.into_iter().find(|builtin| *builtin == key) {
        let id = issues::builtin_type_id(&project.id, builtin);
        existing = issue_type::Entity::find_by_id(id.clone())
            .filter(issue_type::Column::ProjectId.eq(project.id.clone()))
            .one(&tx)
            .await?;
        target_id = Some(id);
        effective_key = builtin.to_owned();
    } else {
        let id =
            IssueTypeId::parse(key).map_err(|_| bad("Choose an issue type from this project"))?;
        let Some(row) = issue_type::Entity::find_by_id(id.clone()).one(&tx).await? else {
            return Err(conflict(
                "This issue type is no longer available. Reload the settings.",
            ));
        };
        if row.project_id != project.id {
            return Err(bad("Choose an issue type from this project"));
        }
        effective_key = issues::builtin_key_for(&project.id, &id)
            .map(str::to_owned)
            .unwrap_or_else(|| id.as_str().to_owned());
        target_id = Some(id);
        existing = Some(row);
    }

    let effective = issues::effective_templates(&tx, &project.id).await?;
    if effective
        .iter()
        .any(|template| template.key != effective_key && template.name.eq_ignore_ascii_case(name))
    {
        return Err(conflict(NAME_CONFLICT));
    }

    let id = target_id.unwrap_or_else(IssueTypeId::new);
    let intro = (!intro.is_empty()).then(|| intro.to_owned());
    match existing {
        Some(_) => {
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
        }
        None => {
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
    }
    replace_fields(&tx, &id, &fields).await?;
    replace_labels(&tx, &project.id, &id, &labels).await?;
    tx.commit().await?;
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

        let fields_json = r#"[
            {"label":"Where?","description":"Screen or file","required":true,"kind":"short_text","options":[]},
            {"label":"Severity","required":false,"kind":"select","options":["Low","High"]}
        ]"#;
        save_issue_type(
            &state,
            &project,
            "",
            "Triage",
            "Triage notes",
            "Triage form",
            "Tell us about the problem.",
            fields_json,
            r#"["bug","needs triage"]"#,
        )
        .await
        .unwrap();

        let types = issue_types(&state, &project).await.unwrap();
        assert_eq!(types.len(), 4);
        let custom = types.last().unwrap();
        assert_eq!(custom.name, "Triage");
        assert!(IssueTypeId::parse(&custom.key).is_ok());
        assert_eq!(custom.labels, ["bug", "needs triage"]);
        assert_eq!(custom.fields[1].order, 1);
        assert_eq!(custom.fields[1].kind, FormFieldType::Select);
        assert_eq!(custom.fields[1].options, ["Low", "High"]);

        let err = save_issue_type(
            &state,
            &project,
            "",
            "triage",
            "",
            "Triage form",
            "",
            "[]",
            "[]",
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::CONFLICT);

        let err = save_issue_type(
            &state,
            &other,
            &custom.key,
            "Triage",
            "",
            "Triage form",
            "",
            "[]",
            "[]",
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        save_issue_type(
            &state,
            &project,
            "question",
            "Ask a question",
            "Get help from maintainers.",
            "Ask a question",
            "Read related docs first.",
            r#"[{"label":"What have you tried?","required":false,"kind":"long_text"}]"#,
            r#"["question","support"]"#,
        )
        .await
        .unwrap();

        let types = issue_types(&state, &project).await.unwrap();
        assert_eq!(types.len(), 4);
        let question = types.iter().find(|t| t.key == "question").unwrap();
        assert_eq!(question.labels, ["question", "support"]);
        assert_eq!(question.fields.len(), 1);
        assert_eq!(
            types.iter().find(|t| t.key == "bug").unwrap().fields.len(),
            4
        );

        let err = save_issue_type(
            &state,
            &project,
            "",
            "Long",
            "",
            "Title",
            "",
            &format!("[{}]", "x".repeat(MAX_FIELDS_JSON + 1)),
            "[]",
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        let err = save_issue_type(
            &state,
            &project,
            "",
            "No options",
            "",
            "Title",
            "",
            r#"[{"label":"Pick","required":true,"kind":"select","options":[]}]"#,
            "[]",
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
    }
}
