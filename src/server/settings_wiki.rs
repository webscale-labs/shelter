//! The settings of a project's wiki, a section of the settings page of the project.
//!
//! The description and the trunk bookmark are the wiki's own. As in any project, a maintainer
//! changes the first, and a project admin the second. Its roles and merge rules are the project's.
//! Its deletion is scheduled and cancelled with [`change_project_deletion`], by the path of the
//! wiki.
//!
//! [`change_project_deletion`]: crate::server::settings::change_project_deletion

use chrono::{DateTime, Utc};
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::entities::{project, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects;
use crate::server::settings::{bookmark_choices, opened, save_form_details};
use crate::server::settings_deletion::deletion_due;
use crate::server::subprojects;

#[treat::schema]
pub struct WikiSettings {
    pub path: String,
    pub project_id: String,
    pub description: String,
    pub default_bookmark: String,
    /// The bookmarks that can be the trunk.
    pub bookmarks: Vec<String>,
    /// The viewer is a project admin, who alone can change the trunk bookmark.
    pub can_edit_trunk: bool,
    pub delete_at: Option<DateTime<Utc>>,
    /// For [`SaveWikiSettings::opened`].
    pub opened: String,
}

/// The wiki of the project at `path`, for a maintainer; `None` for anyone else who may read the
/// project, and without a wiki.
async fn maintained_wiki(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
) -> ApiResult<Option<project::Model>> {
    let project = access::readable(&state.db, &viewer.id, path).await?;
    if !projects::can_maintain(&state.db, &project.id, viewer).await? {
        return Ok(None);
    }
    Ok(subprojects::wiki(&state.db, &project).await?)
}

/// The settings of the wiki of the project at `path`; `None` without a wiki, or for a viewer who
/// doesn't maintain the project.
#[treat::rpc]
pub async fn wiki_settings(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
) -> ApiResult<Option<WikiSettings>> {
    let viewer = signed_in.user();
    let Some(wiki) = maintained_wiki(state, viewer, &path).await? else {
        return Ok(None);
    };
    Ok(Some(WikiSettings {
        bookmarks: bookmark_choices(state, &wiki).await?,
        can_edit_trunk: projects::project_admin(&state.db, &wiki.id, viewer).await?,
        delete_at: deletion_due(&state.db, &wiki.id).await?,
        opened: opened(&wiki, ())?,
        path: wiki.path,
        project_id: wiki.id.into_string(),
        description: wiki.description,
        default_bookmark: wiki.default_bookmark,
    }))
}

#[treat::schema]
pub struct SaveWikiSettings {
    /// The path of the project that has the wiki.
    pub path: String,
    /// The ID of the wiki.
    pub project_id: String,
    /// [`WikiSettings::opened`] of the page with the form.
    pub opened: String,
    #[check(max_bytes(2048))]
    pub description: String,
    #[check(min_length(1))]
    pub default_bookmark: String,
}

#[treat::rpc(browser)]
pub async fn save_wiki_settings(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<SaveWikiSettings>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = signed_in.user();
    let wiki = maintained_wiki(state, viewer, &form.path).await?;
    let wiki = wiki.ok_or_else(|| {
        ApiError::forbidden(format!("only maintainers of {} change its wiki", form.path))
    })?;
    if wiki.id.as_str() != form.project_id {
        return Err(ApiError::conflict(
            "stale_state",
            "The wiki was deleted and set up again. Reload its settings.",
        )
        .into());
    }
    let saved = save_form_details(
        state,
        viewer,
        &wiki,
        &form.opened,
        &form.description,
        &form.default_bookmark,
    );
    saved.await.map_err(|err| {
        if err.code != "unknown_bookmark" {
            return err.into();
        }
        issue(err.code, err.message)
            .at(treat::field!(SaveWikiSettings.default_bookmark))
            .into()
    })
}
