//! The editor of the Wiki tab: what it opens, and saving a page.
//!
//! An editor belongs to one version and one address ([`wiki_editor`]). It edits the bookmark that
//! the version follows, so a version without one, a fixed change, is read-only. The rule of
//! addresses ([`pages`](crate::server::repo::pages)) says which file the page is, or would be: a
//! new page at `guides/setup` is the file `guides/setup.md`, and one for the folder `guides` is
//! `guides/README.md`.
//!
//! [`save`] checks the page and hands it to
//! [`proposals::file_edit`](crate::server::proposals::file_edit), which has the rules of who may
//! save where, of edits that meet, and of retries. The page keeps the kind of line endings it has,
//! and its final newline. [`page_source`] reads the page again where an edit met another one, so
//! that the editor can show both.

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use shelter_proto::pb::RefTarget;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::user;
use crate::server::enums::{ProposalSourceKind, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects;
use crate::server::proposals::access::push_context;
use crate::server::proposals::file_edit::{self, FileEdit};
use crate::server::proposals::rows;
use crate::server::proposals::service::{bookmark_head, snapshot_view};
use crate::server::push;
use crate::server::reads::{self, CommitSummary};
use crate::server::repo::files;
use crate::server::repo::pages::{Found, is_page_file, new_page_file};
use crate::server::repo::snapshot::Snapshot;
use crate::server::wiki::{ShownVersion, Wiki, address, project_of};

/// Longest description of an edit, as of a proposal's text.
const MAX_MESSAGE_BYTES: usize = 20_000;

/// Longest first line of a description, as of a proposal's title.
const MAX_TITLE_CHARS: usize = 200;

const MAX_KEY_BYTES: usize = 64;

/// The page of a version for the editor.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WikiEditor {
    /// The path of the wiki's own repository.
    pub path: String,
    pub version: ShownVersion,
    /// The page's own address, or the one asked for if the page is new.
    pub page: String,
    /// `None` if the page can't be edited.
    pub source: Option<PageSource>,
    /// Why there is no `source`. `None` also when `version` says why.
    pub refusal: Option<String>,
    /// The server may write commits of the wiki. If not, pages are pushed.
    pub web_commits: bool,
    /// The viewer may commit to the bookmark of `version`.
    pub may_commit: bool,
    /// The proposals that the viewer can add the edit to, newest first.
    pub proposals: Vec<OwnProposal>,
}

/// The text of a page where an edit starts.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageSource {
    pub commit_id: String,
    /// Its file in the wiki's repository.
    pub file: String,
    /// With `\n` as line endings, unless it mixes several. `None` if there is no such page there.
    pub text: Option<String>,
    /// The commit that changed the page last, if it was found in time.
    pub last_change: Option<CommitSummary>,
}

/// An open proposal of the viewer.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnProposal {
    pub number: i32,
    pub title: String,
    pub draft: bool,
}

/// An edit of a page.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct PageEdit {
    /// The path of the project.
    pub path: String,
    /// The bookmark of the version that was edited.
    pub bookmark: String,
    pub file: String,
    /// The commit whose version of the page was edited.
    pub commit_id: String,
    pub text: String,
    /// Describes the change; empty for a default. The first line is the title of a new proposal.
    pub message: String,
    /// A random text, the same for each try to save this edit, so that a retry saves it once.
    pub key: String,
}

/// Where a [`PageEdit`] goes.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveTo {
    /// The bookmark, directly.
    Commit,
    /// A new proposal to the bookmark.
    Propose,
    /// The open proposal with this number. It has to be one to the bookmark that was edited.
    Proposal(i32),
}

/// A page that was saved.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedPage {
    pub commit_id: String,
    /// The text of the page as an editor has it, as in [`PageSource::text`]. The next edit starts
    /// from it.
    pub text: String,
    /// The proposal that has the edit; `None` if it was committed.
    pub proposal: Option<i32>,
}

/// The page at the address `page` of `version` of the wiki of the project at `path`, for the
/// editor. `version` is as [`wiki_page`](crate::server::wiki::wiki_page) has it.
#[treat::rpc]
pub async fn wiki_editor(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    version: Option<String>,
    page: String,
) -> ApiResult<WikiEditor> {
    let version = version.unwrap_or_default();
    editor(state, signed_in.user(), &path, &version, &page).await
}

/// [`wiki_editor`] for `viewer`.
pub async fn editor(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    version: &str,
    page: &str,
) -> ApiResult<WikiEditor> {
    let project = project_of(state, viewer, path).await?;
    let wiki = Wiki::require(state, &project).await?;
    let version = wiki.version(state, version).await?;
    let rules = projects::merge_rules(&state.db, &project).await?;
    let mut editor = WikiEditor {
        path: wiki.row.path.clone(),
        page: address(page)?,
        source: None,
        refusal: None,
        web_commits: rules.web_commits(),
        may_commit: false,
        proposals: Vec::new(),
        version,
    };
    let commit = editor.version.commit.as_ref();
    let commit = commit.and_then(|commit| CommitId::try_from_hex(&commit.commit_id));
    let (Some(commit), Some(bookmark)) = (commit, editor.version.bookmark.clone()) else {
        return Ok(editor);
    };
    let found = wiki.snapshot.find_pages(&commit, vec![editor.page.clone()]);
    let found = found.await?.pop().unwrap_or(Found::Missing);
    let file = match &found {
        Found::Page(page) => {
            editor.page = page.path.clone();
            page.file.clone()
        }
        found => match new_page_file(&editor.page, found) {
            Some(file) => file,
            None => {
                editor.refusal = Some(format!("{:?} is a file that is no page", editor.page));
                return Ok(editor);
            }
        },
    };
    match source(&wiki.snapshot, &commit, &file).await {
        Ok(source) => editor.source = Some(source),
        Err(err) if err.status.is_client_error() => {
            editor.refusal = Some(err.message);
            return Ok(editor);
        }
        Err(err) => return Err(err),
    }

    let project = wiki.snapshot.project();
    let context = push_context(&state.db, &wiki.row.id, viewer).await?;
    let may_move = async |name: &str| {
        let refusal = push::move_refusal(project, &context, name).await?;
        Ok::<_, ApiError>(refusal.is_none())
    };
    editor.may_commit = may_move(&bookmark).await?;
    for row in rows::active(&state.db, &wiki.row.id)
        .await?
        .into_iter()
        .rev()
    {
        let proposal = row.proposal;
        if proposal.author_id != viewer.id || proposal.to_bookmark != bookmark {
            continue;
        }
        if proposal.source_kind == ProposalSourceKind::Bookmark
            && !may_move(&proposal.source_ref).await?
        {
            continue;
        }
        editor.proposals.push(OwnProposal {
            number: row.number,
            title: proposal.name,
            draft: proposal.state == ProposalState::Draft,
        });
    }
    Ok(editor)
}

/// The page file at `file`, as the text of a request names it. `..`, an empty name, and a leading
/// `/` are refused rather than resolved.
fn page_file(file: &str) -> ApiResult<RepoPathBuf> {
    if !is_page_file(file) {
        return Err(ApiError::bad_request(
            "bad_path",
            format!("{file:?} is no page: the file of a page ends in .md"),
        ));
    }
    RepoPathBuf::from_internal_string(file)
        .map_err(|_| ApiError::bad_request("bad_path", format!("{file:?} is no path of the wiki")))
}

/// The page file `file` in `commit`, if it can be edited, or a new page can go there.
async fn source(snapshot: &Snapshot, commit: &CommitId, file: &str) -> ApiResult<PageSource> {
    let path = page_file(file)?;
    let text = snapshot.editable(commit, &path).await?;
    let last_change = match text {
        Some(_) => snapshot.last_change(commit, &path).await?,
        None => None,
    };
    Ok(PageSource {
        commit_id: commit.hex(),
        file: file.to_owned(),
        text: text.map(for_editor),
        last_change: last_change.as_ref().map(CommitSummary::from),
    })
}

/// The page file `file` as it is now on `bookmark`, or in the proposal `#proposal`, of the wiki of
/// the project at `path`.
#[treat::rpc(browser)]
pub async fn wiki_source(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    bookmark: String,
    proposal: Option<i32>,
    file: String,
) -> ApiResult<PageSource> {
    page_source(state, signed_in.user(), &path, &bookmark, proposal, &file).await
}

/// [`wiki_source`] for `viewer`.
pub async fn page_source(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    bookmark: &str,
    proposal: Option<i32>,
    file: &str,
) -> ApiResult<PageSource> {
    let project = project_of(state, viewer, path).await?;
    let wiki = Wiki::require(state, &project).await?;
    let (snapshot, view) = snapshot_view(state, wiki.snapshot.project()).await?;
    let head = match proposal {
        None => bookmark_head(&view, bookmark)?.clone(),
        Some(number) => {
            let missing = || {
                let message = format!("proposal #{number} is no open proposal of the wiki");
                ApiError::not_found("proposal_not_found", message)
            };
            let row = rows::by_number(&state.db, &wiki.row.id, number).await?;
            let proposal = row
                .filter(rows::Row::is_active)
                .ok_or_else(missing)?
                .proposal;
            rows::view_target(&view, rows::source_kind(&proposal), &proposal.source_ref)
                .and_then(RefTarget::as_normal)
                .cloned()
                .ok_or_else(missing)?
        }
    };
    source(&snapshot, &CommitId::new(head.to_vec()), file).await
}

/// Saves `edit` to `to`. The error `stale_state` means that someone else changed the page
/// ([`wiki_source`] has their version), and `signature_required` that the project takes no commits
/// of the server any more.
#[treat::rpc(browser)]
pub async fn save_wiki_page(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    edit: PageEdit,
    to: SaveTo,
) -> ApiResult<SavedPage> {
    save(state, signed_in.user(), edit, to).await
}

/// [`save_wiki_page`] for `caller`.
pub async fn save(
    state: &AppState,
    caller: &user::Model,
    edit: PageEdit,
    to: SaveTo,
) -> ApiResult<SavedPage> {
    let project = project_of(state, caller, &edit.path).await?;
    let wiki = Wiki::require(state, &project).await?;
    let file = page_file(&edit.file)?;
    let id_len = wiki.snapshot.project().id_len();
    let base = reads::full_commit_id(&edit.commit_id, id_len)?;
    let message = message(&edit.message)?;
    if edit.key.is_empty() || edit.key.len() > MAX_KEY_BYTES {
        return Err(ApiError::bad_request(
            "bad_parameter",
            format!("the key of an edit has 1 to {MAX_KEY_BYTES} bytes"),
        ));
    }
    let old = wiki.snapshot.editable(&base, &file).await?;
    let contents = keep_format(old.as_deref(), &edit.text);
    let max = state.registry.limits().max_file_text;
    if contents.len() > max {
        return Err(ApiError::bad_request(
            "file_too_large",
            format!(
                "the page has {} bytes, and a page has up to {max}",
                contents.len()
            ),
        ));
    }
    if files::is_binary(contents.as_bytes()) {
        return Err(ApiError::bad_request(
            "file_not_text",
            "the page has a character that isn't text",
        ));
    }
    let to = match to {
        SaveTo::Commit => file_edit::SaveTo::Bookmark(edit.bookmark),
        SaveTo::Propose => file_edit::SaveTo::NewProposal(edit.bookmark),
        SaveTo::Proposal(number) => file_edit::SaveTo::Proposal {
            number,
            to: edit.bookmark,
        },
    };
    let text = for_editor(contents.clone());
    let edit = FileEdit {
        file,
        base,
        contents,
        more: Vec::new(),
        message,
        key: edit.key,
        updater: false,
    };
    let path = projects::storage_path(&wiki.row).map_err(ApiError::internal)?;
    let saved = file_edit::save(state, &caller.id, &path, edit, to).await?;
    Ok(SavedPage {
        commit_id: saved.commit_id.hex(),
        text,
        proposal: saved.proposal,
    })
}

/// The description of an edit, without space around it.
fn message(text: &str) -> ApiResult<String> {
    let bad = |message: String| Err(ApiError::bad_request("bad_message", message));
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    if text.len() > MAX_MESSAGE_BYTES {
        return bad(format!(
            "the description is longer than {MAX_MESSAGE_BYTES} bytes"
        ));
    }
    if text.contains(|char: char| char.is_control() && !matches!(char, '\n' | '\t')) {
        return bad("the description has a control character".to_owned());
    }
    let title = text.lines().next().unwrap_or_default();
    if title.chars().count() > MAX_TITLE_CHARS {
        return bad(format!(
            "the first line of the description is the title, which has up to {MAX_TITLE_CHARS} \
             characters"
        ));
    }
    if title.contains('\t') {
        return bad("the first line of the description has a tab".to_owned());
    }
    Ok(text.to_owned())
}

/// The kind of line endings of a text. One without any counts as [`LineEndings::Lf`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineEndings {
    Lf,
    Crlf,
    Mixed,
}

impl LineEndings {
    fn of(text: &str) -> Self {
        match text.matches("\r\n").count() {
            0 => Self::Lf,
            crlf if crlf == text.matches('\n').count() => Self::Crlf,
            _ => Self::Mixed,
        }
    }
}

/// The contents `text` of a page for an editor: with `\n` as line endings, unless it mixes several.
fn for_editor(text: String) -> String {
    match LineEndings::of(&text) {
        LineEndings::Crlf => text.replace("\r\n", "\n"),
        LineEndings::Lf | LineEndings::Mixed => text,
    }
}

/// `text` as the new contents of a page that was `old`, or is new: with the line endings of `old`
/// if they are of one kind, and with a final newline if `old` had one. A new page has both as Unix
/// tools write them.
fn keep_format(old: Option<&str>, text: &str) -> String {
    let old = old.filter(|old| !old.is_empty()).unwrap_or("\n");
    let endings = LineEndings::of(old);
    let mut text = match endings {
        LineEndings::Lf => text.replace("\r\n", "\n"),
        LineEndings::Crlf => text.replace("\r\n", "\n").replace('\n', "\r\n"),
        LineEndings::Mixed => text.to_owned(),
    };
    if old.ends_with('\n') && !text.is_empty() && !text.ends_with('\n') {
        text.push_str(match endings {
            LineEndings::Crlf => "\r\n",
            LineEndings::Lf | LineEndings::Mixed => "\n",
        });
    }
    text
}

#[cfg(test)]
mod tests {
    use super::keep_format;

    #[test]
    fn a_page_keeps_its_line_endings_and_final_newline() {
        for (old, text, new) in [
            (None, "a\r\nb", "a\nb\n"),
            (Some(""), "a", "a\n"),
            (Some("a\n"), "a\r\nb", "a\nb\n"),
            (Some("a"), "a\nb", "a\nb"),
            (Some("a\r\nb\r\n"), "a\nc", "a\r\nc\r\n"),
            (Some("a\r\nb"), "a\nc\r\nd", "a\r\nc\r\nd"),
            // Of two kinds, the text says which line has which.
            (Some("a\r\nb\n"), "a\r\nb\nc", "a\r\nb\nc\n"),
            (Some("a\n"), "", ""),
        ] {
            assert_eq!(keep_format(old, text), new, "{old:?} {text:?}");
        }
    }
}
