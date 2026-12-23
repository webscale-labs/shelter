//! Release pins: the version of a project's wiki that each of its published releases shows.
//!
//! A pin (`release_subproject_pins`) is one of two kinds:
//!
//! - **A bookmark** of the wiki. Readers see its current target, so the docs of a release can
//!   still be corrected. The bookmark is protected like the wiki's trunk for as long as a release
//!   pins it, and nobody can delete it ([`push`](crate::server::push)).
//! - **A fixed change.** Readers see the commit that the change had when the pin was set. The pin
//!   records that commit, because a rewrite gives the change a new one, and the wiki keeps it from
//!   being pruned, also after the release gets another pin. Setting the same change again keeps
//!   the commit, whatever the change has by then. Another commit of the change has to be named by
//!   its ID ([`fixed`]).
//!
//! Maintainers name the version with a [`WikiVersion`]. The default is the wiki bookmark with the
//! name of the release's tag, which publishing creates at the wiki's trunk. If the bookmark exists
//! already, it is pinned where it is and never moved. Anyone may have pushed it there without a
//! review, so previews and releases say when neither the wiki's trunk nor merged proposals have
//! its commits ([`unreviewed`]).
//!
//! Setting a pin takes three steps, so that a failure leaves nothing that a second try can't use:
//!
//! 1. [`plan`] finds the commit and refuses a version that can't be pinned. It writes nothing.
//! 2. [`prepare`] creates the bookmark, or keeps the commit of a fixed change from being pruned.
//! 3. [`store`] writes the pin, in the transaction of the release row. That transaction holds
//!    SQLite's write lock and reads the wiki's latest operation, so the pin is stored only if the
//!    bookmark is still where [`plan`] found it (else `409 stale_state`). A push or a merge that
//!    looked for pins before is refused by
//!    [`Storage::publish_op_under`](crate::server::storage::Storage::publish_op_under), and looks
//!    again.
//!
//! What a release without an explicit version gets depends on the wiki:
//!
//! | Wiki | Release |
//! | --- | --- |
//! | None, or one without bookmarks (no pages yet) | is published without a pin |
//! | Has the bookmark with the tag's name | pins it where it is |
//! | Can't have such a bookmark (`pr-N`, or `v1/x` beside `v1`), or has no trunk | needs an explicit version (`409 wiki_version_required`) |
//! | Has a conflicted trunk | is refused (`409 wiki_conflicted`), as for any conflicted version |
//!
//! The pins of a wiki go with it, and those of a release with its project. The releases of a
//! deleted wiki have no version then, also after the project gets a new wiki, until a maintainer
//! sets one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use jj_lib::backend::CommitId;
use jj_lib::index::IndexError;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::repo::Repo as _;
use prost::Message as _;
use sea_orm::{
    ActiveValue::Set, ColumnTrait as _, DatabaseTransaction, EntityTrait as _, FromQueryResult,
    QueryFilter as _,
};
use serde::{Deserialize, Deserializer};
use shelter_proto::pb;
use shelter_proto::refs::is_reserved_bookmark_name;

use crate::AppState;
use crate::server::entities::{project, release, release_subproject_pin};
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::projects;
use crate::server::proposals::rows::{self, project_id, view_target};
use crate::server::proposals::service::publish_server;
use crate::server::push::path_conflict;
use crate::server::query::statement;
use crate::server::reads::CommitSummary;
use crate::server::repo::jj_repo::jj_err;
use crate::server::repo::snapshot::{CommitInfo, ResolveError, Snapshot};
use crate::server::subprojects;
use crate::server::typeid::ReleaseId;

/// What a [`WikiVersion`] names.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WikiVersionKind {
    /// The bookmark with the name of the release's tag, created at the wiki's trunk if the wiki
    /// doesn't have it.
    #[default]
    Tag,
    /// The bookmark `name`.
    Bookmark,
    /// The commit that `name` has now: a change ID, or any other revision of the wiki that names
    /// one commit. A release that shows this change already keeps its commit, unless `name` is
    /// the ID of another commit of it.
    Change,
    /// No version of the wiki.
    None,
}

/// The version of the wiki that a release shows.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WikiVersion {
    pub kind: WikiVersionKind,
    /// Only for a bookmark or a change, which need it.
    pub name: Option<String>,
}

/// The `wiki` of a REST body, whose `name` can be left out.
pub fn from_body<'de, D: Deserializer<'de>>(body: D) -> Result<Option<WikiVersion>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Body {
        kind: WikiVersionKind,
        #[serde(default)]
        name: Option<String>,
    }
    let body = Option::<Body>::deserialize(body)?;
    Ok(body.map(|Body { kind, name }| WikiVersion { kind, name }))
}

/// A [`WikiVersion`] with the name that its kind needs.
enum Choice<'a> {
    Tag,
    Bookmark(&'a str),
    Change(&'a str),
    None,
}

impl WikiVersion {
    /// The version that a draft stored in its `wiki` column.
    pub fn of_draft(draft: &release::Model) -> Self {
        draft
            .wiki
            .as_ref()
            .and_then(|json| serde_json::from_value(json.clone()).ok())
            .unwrap_or_default()
    }

    fn of_pin(pin: &release_subproject_pin::Model) -> Self {
        let (kind, name) = match &pin.bookmark {
            Some(bookmark) => (WikiVersionKind::Bookmark, Some(bookmark.clone())),
            None => (WikiVersionKind::Change, pin.change_id.clone()),
        };
        Self { kind, name }
    }

    /// Fails with `bad_wiki_version` if the name is missing, or given without need.
    pub fn check(&self) -> ApiResult<()> {
        self.choice().map(drop)
    }

    fn choice(&self) -> ApiResult<Choice<'_>> {
        let name = self.name.as_deref().map(str::trim).unwrap_or_default();
        match (self.kind, name) {
            (WikiVersionKind::Tag, "") => Ok(Choice::Tag),
            (WikiVersionKind::None, "") => Ok(Choice::None),
            (WikiVersionKind::Tag | WikiVersionKind::None, _) => {
                Err(bad_version("this kind of wiki version takes no name"))
            }
            (WikiVersionKind::Bookmark, "") => Err(bad_version("name a bookmark of the wiki")),
            (WikiVersionKind::Change, "") => Err(bad_version("name a change of the wiki")),
            (WikiVersionKind::Bookmark, name) => Ok(Choice::Bookmark(name)),
            (WikiVersionKind::Change, name) => Ok(Choice::Change(name)),
        }
    }
}

fn bad_version(message: impl Into<String>) -> ApiError {
    ApiError::bad_request("bad_wiki_version", message)
}

fn version_not_found(message: String) -> ApiError {
    ApiError::not_found("wiki_version_not_found", message)
}

fn version_required(why: &str) -> ApiError {
    ApiError::conflict(
        "wiki_version_required",
        format!("{why}; choose a bookmark or a change of the wiki, or no wiki version"),
    )
}

fn conflicted(what: impl std::fmt::Display) -> ApiError {
    ApiError::conflict(
        "wiki_conflicted",
        format!("{what} of the wiki has conflicts; resolve them, or choose another version"),
    )
}

/// Whether `err` says that a [`WikiVersion`] can't be pinned.
pub fn is_version_error(err: &ApiError) -> bool {
    matches!(
        err.code,
        "bad_wiki_version"
            | "wiki_conflicted"
            | "wiki_not_found"
            | "wiki_version_not_found"
            | "wiki_version_required"
    )
}

/// A pin that [`plan`] found possible.
pub struct Planned {
    wiki: Arc<Project>,
    /// The bookmark; `None` for a fixed change.
    pub bookmark: Option<String>,
    /// The wiki doesn't have the bookmark yet.
    pub creates: bool,
    /// The commit that the release would show now.
    pub commit: CommitInfo,
    /// Nobody may have reviewed `commit` ([`unreviewed`]).
    pub unreviewed: bool,
    /// The release shows a fixed change at another commit than the change has now.
    pub rewritten: Option<Rewritten>,
    /// The release shows `commit` as a fixed change already.
    kept: bool,
}

/// The two commits between which a release that shows a fixed change can choose, once the change
/// was rewritten.
pub struct Rewritten {
    /// What the release shows.
    pub pinned: CommitInfo,
    /// What the change has now.
    pub current: CommitInfo,
}

impl Planned {
    fn commit_id(&self) -> Bytes {
        Bytes::copy_from_slice(self.commit.id.as_bytes())
    }
}

/// The pin for the release `tag` of `project` with the version `version`, or `None` for no pin
/// (see the module documentation). `published` is the release if it is published already: then a
/// [`WikiVersionKind::Tag`] that the wiki can't give is an error too, not a release without a pin.
pub async fn plan(
    state: &AppState,
    project: &project::Model,
    tag: &str,
    version: &WikiVersion,
    published: Option<&release::Model>,
) -> ApiResult<Option<Planned>> {
    let required = published.is_some();
    let choice = version.choice()?;
    let Some(wiki) = subprojects::wiki(&state.db, project).await? else {
        return match choice {
            Choice::None => Ok(None),
            Choice::Tag if !required => Ok(None),
            _ => Err(ApiError::not_found(
                "wiki_not_found",
                format!("{} has no wiki", project.path),
            )),
        };
    };
    if matches!(choice, Choice::None) {
        return Ok(None);
    }
    let snapshot = snapshot(state, &wiki).await?;
    let bookmarks = bookmarks(&snapshot);
    let single = |name: &str, target: &RefTarget| {
        let commit = target.as_normal().cloned();
        commit.ok_or_else(|| conflicted(format_args!("the bookmark {name}")))
    };
    let mut pinned = None;
    let mut rewritten = None;
    let (bookmark, creates, commit) = match choice {
        Choice::Change(revision) => {
            if let Some(release) = published {
                pinned = fixed_commit(state, release, &wiki, &snapshot).await?;
            }
            let commit;
            (commit, rewritten) = fixed(&snapshot, revision, pinned.as_ref()).await?;
            (None, false, commit)
        }
        Choice::Bookmark(name) if name != tag => {
            let target = bookmarks
                .get(name)
                .ok_or_else(|| version_not_found(format!("the wiki has no bookmark {name}")))?;
            (Some(name.to_owned()), false, single(name, target)?)
        }
        // The release's own bookmark, also when it is named.
        _ => {
            let own = Some(tag.to_owned());
            if let Some(target) = bookmarks.get(tag) {
                (own, false, single(tag, target)?)
            } else if bookmarks.is_empty() && matches!(choice, Choice::Tag) && !required {
                return Ok(None);
            } else {
                let refused = |why: String| {
                    version_required(&format!("the wiki can't have a bookmark {tag}, {why}"))
                };
                if is_reserved_bookmark_name(tag) {
                    let why = "because names like pr-1 belong to proposals";
                    return Err(refused(why.to_owned()));
                }
                if let Some(other) = path_conflict(&bookmarks, tag) {
                    return Err(refused(format!("because it has the bookmark {other}")));
                }
                let trunk = snapshot.trunk();
                let target = bookmarks.get(trunk).ok_or_else(|| {
                    version_required(&format!(
                        "the wiki has no bookmark {trunk} to create {tag} from"
                    ))
                })?;
                (own, true, single(trunk, target)?)
            }
        }
    };
    let commit = snapshot.commit(&commit).await?;
    if commit.parents.is_empty() {
        return Err(bad_version("the root commit has no pages"));
    }
    if commit.conflicted {
        return Err(conflicted(format_args!(
            "the commit {}",
            &commit.id.hex()[..12]
        )));
    }
    Ok(Some(Planned {
        wiki: snapshot.project().clone(),
        bookmark,
        creates,
        unreviewed: unreviewed(state, &snapshot, HashSet::from([commit.id.clone()]))
            .await?
            .contains(&commit.id),
        rewritten,
        kept: pinned.is_some_and(|pinned| pinned.id == commit.id),
        commit,
    }))
}

/// The commit that the published `release` shows as a fixed change of its wiki; `None` if it
/// shows none, or one that the server can't read any more.
async fn fixed_commit(
    state: &AppState,
    release: &release::Model,
    wiki: &project::Model,
    snapshot: &Snapshot,
) -> ApiResult<Option<CommitInfo>> {
    let id = (release.id.clone(), wiki.id.clone());
    let pin = release_subproject_pin::Entity::find_by_id(id)
        .one(&state.db)
        .await?;
    let commit = pin.and_then(|pin| CommitId::try_from_hex(pin.commit_id?));
    Ok(match commit {
        Some(id) => snapshot.commit(&id).await.ok(),
        None => None,
    })
}

/// The commit of the fixed change that `revision` names, for a release that shows the commit
/// `pinned` as a fixed change now. As long as both are of one change, the release keeps `pinned`.
/// Only the ID of another commit of the change ([`names_commit`]) moves the release to it. The
/// second value has both commits, if they differ.
async fn fixed(
    snapshot: &Snapshot,
    revision: &str,
    pinned: Option<&CommitInfo>,
) -> ApiResult<(CommitId, Option<Rewritten>)> {
    let resolve = async || {
        let named = snapshot.resolve(revision).await;
        named.map_err(|err| unresolved(revision, err))
    };
    let Some(pinned) = pinned else {
        return Ok((resolve().await?, None));
    };
    let current = if revision == pinned.change_id.reverse_hex() {
        // It may name no commit any more, or several, one of them `pinned`.
        let revset = format!("change_id({revision})");
        let commits = snapshot.evaluate(&revset, 0, 3).await?.items.into_iter();
        let mut others = commits.filter(|commit| commit.id != pinned.id);
        match (others.next(), others.next()) {
            (Some(current), None) => current,
            _ => return Ok((pinned.id.clone(), None)),
        }
    } else {
        snapshot.commit(&resolve().await?).await?
    };
    if current.change_id != pinned.change_id || current.id == pinned.id {
        return Ok((current.id, None));
    }
    let commit = if names_commit(revision, &current.id) {
        current.id.clone()
    } else {
        pinned.id.clone()
    };
    let pinned = pinned.clone();
    Ok((commit, Some(Rewritten { pinned, current })))
}

/// Whether `revision` names `commit` by its ID, as `1a2f3842` or `commit_id(1a2f3842)`.
fn names_commit(revision: &str, commit: &CommitId) -> bool {
    let id = revision
        .strip_prefix("commit_id(")
        .and_then(|id| id.strip_suffix(')'))
        .unwrap_or(revision);
    !id.is_empty() && commit.hex().starts_with(&id.to_ascii_lowercase())
}

/// Those of `commits` that nobody may have reviewed: they, or something below them, are neither in
/// the history of the wiki's trunk nor among the commits that merged proposals put on a bookmark.
/// A merge into any bookmark needs the role, approvals, and checks of one into trunk.
pub(crate) async fn unreviewed(
    state: &AppState,
    snapshot: &Snapshot,
    commits: HashSet<CommitId>,
) -> ApiResult<HashSet<CommitId>> {
    let outside = outside_trunk(snapshot, commits).await?;
    if outside.is_empty() {
        return Ok(outside);
    }
    let merges = rows::merges(&state.db, &project_id(snapshot.project())).await?;
    let ids = merges.iter().map(|(base, _)| base.clone()).collect();
    let bases_outside = outside_trunk(snapshot, ids).await?;
    // Each merge put `base..head` on its bookmark. So its head is reviewed if its base is, which
    // trunk has, or a merge before it.
    let mut reviewed = HashSet::new();
    for (base, head) in merges {
        if !bases_outside.contains(&base) || reviewed.contains(&base) {
            reviewed.insert(head);
        }
    }
    outside_of(snapshot, outside, reviewed.into_iter().collect()).await
}

/// Those of `commits` that aren't in the history of the wiki's trunk. A wiki without a trunk has
/// none of them there.
async fn outside_trunk(
    snapshot: &Snapshot,
    commits: HashSet<CommitId>,
) -> ApiResult<HashSet<CommitId>> {
    let trunk = bookmarks(snapshot)
        .remove(snapshot.trunk())
        .unwrap_or_default();
    outside_of(snapshot, commits, trunk.added_ids().cloned().collect()).await
}

/// Those of `commits` that aren't in the history of any of the `heads`.
async fn outside_of(
    snapshot: &Snapshot,
    commits: HashSet<CommitId>,
    heads: Vec<CommitId>,
) -> ApiResult<HashSet<CommitId>> {
    let outside = snapshot.with_repo(move |repo| {
        let index = repo.index();
        // jj panics on a commit that the index doesn't have.
        let mut known = Vec::with_capacity(heads.len());
        for head in heads {
            if index.has_id(&head)? {
                known.push(head);
            }
        }
        let mut outside = HashSet::new();
        for commit in commits {
            let mut inside = false;
            if index.has_id(&commit)? {
                for head in &known {
                    if futures::executor::block_on(index.is_ancestor(&commit, head))? {
                        inside = true;
                        break;
                    }
                }
            }
            if !inside {
                outside.insert(commit);
            }
        }
        Ok(outside)
    });
    outside.await?.map_err(|err: IndexError| jj_err(err))
}

pub(crate) async fn snapshot(state: &AppState, wiki: &project::Model) -> ApiResult<Snapshot> {
    let path = projects::storage_path(wiki).map_err(ApiError::internal)?;
    state.registry.snapshot(&path).await
}

pub(crate) fn bookmarks(snapshot: &Snapshot) -> BTreeMap<String, RefTarget> {
    let bookmarks = snapshot.refs().bookmarks.into_iter();
    bookmarks.map(|found| (found.name, found.target)).collect()
}

/// Why `revision` names no commit of the wiki.
fn unresolved(revision: &str, err: ResolveError) -> ApiError {
    match err {
        ResolveError::NotFound(_) => {
            version_not_found(format!("the wiki has no revision {revision}"))
        }
        ResolveError::Timeout | ResolveError::Internal(_) => err.into(),
        _ => bad_version(format!(
            "{revision} doesn't name one change of the wiki: {err}"
        )),
    }
}

/// Makes the wiki hold what `planned` pins: creates its bookmark, or keeps the commit of a fixed
/// change from being pruned. It writes nothing for a bookmark that exists.
pub async fn prepare(state: &AppState, planned: &Planned, tag: &str) -> ApiResult<()> {
    let commit = planned.commit_id();
    let (updates, pins) = match &planned.bookmark {
        Some(_) if !planned.creates => return Ok(()),
        Some(name) => {
            let update = pb::RefUpdate {
                name: name.clone(),
                expected: None,
                new_target: Some(pb::RefTarget::normal(commit)),
                force: false,
            };
            (vec![(pb::RefKind::Bookmark, update)], Vec::new())
        }
        None => (Vec::new(), vec![commit]),
    };
    let description = format!("wiki version of release {tag}");
    publish_server(state, &planned.wiki, updates, pins, Vec::new(), description).await?;
    Ok(())
}

/// Replaces the pin of `release` with `planned`, or drops it for `None`. `txn` must hold SQLite's
/// write lock from its start ([`projects::write_txn`]). It fails with `409 stale_state` if the
/// bookmark is no longer where [`plan`] found it, if the wiki is gone, or if the release no longer
/// shows the commit that it should keep.
pub async fn store(
    txn: &DatabaseTransaction,
    release: &ReleaseId,
    planned: Option<&Planned>,
) -> ApiResult<()> {
    let stale = || {
        ApiError::conflict(
            "stale_state",
            "the wiki changed in the meantime; look at its version again, and try again",
        )
    };
    if let Some(planned) = planned
        && planned.kept
    {
        let id = (release.clone(), project_id(&planned.wiki));
        let pin = release_subproject_pin::Entity::find_by_id(id)
            .one(txn)
            .await?;
        let shown = pin.and_then(|pin| pin.commit_id);
        if shown != Some(planned.commit.id.hex()) {
            return Err(stale());
        }
        return Ok(());
    }
    release_subproject_pin::Entity::delete_many()
        .filter(release_subproject_pin::Column::ReleaseId.eq(release.clone()))
        .exec(txn)
        .await?;
    let Some(planned) = planned else {
        return Ok(());
    };
    let view = latest_view(txn, &planned.wiki).await?.ok_or_else(stale)?;
    if let Some(name) = &planned.bookmark {
        let target = view_target(&view, pb::RefKind::Bookmark, name);
        if target.and_then(pb::RefTarget::as_normal) != Some(&planned.commit_id()) {
            return Err(stale());
        }
    }
    let fixed = planned.bookmark.is_none().then_some(&planned.commit);
    release_subproject_pin::Entity::insert(release_subproject_pin::ActiveModel {
        release_id: Set(release.clone()),
        subproject_id: Set(project_id(&planned.wiki)),
        bookmark: Set(planned.bookmark.clone()),
        change_id: Set(fixed.map(|commit| commit.change_id.reverse_hex())),
        commit_id: Set(fixed.map(|commit| commit.id.hex())),
    })
    .exec_without_returning(txn)
    .await?;
    Ok(())
}

/// The view of the latest operation of `project`, as `txn` sees it; `None` if the project was
/// deleted.
async fn latest_view(txn: &DatabaseTransaction, project: &Project) -> ApiResult<Option<pb::View>> {
    #[derive(FromQueryResult)]
    struct Latest {
        operation: Vec<u8>,
    }
    let latest = Latest::find_by_statement(statement(
        "SELECT operation FROM shelter_operations WHERE project_id = ? ORDER BY seq DESC LIMIT 1",
        [project.id.as_bytes().to_vec().into()],
    ))
    .one(txn)
    .await?;
    let Some(latest) = latest else {
        return Ok(None);
    };
    let op = pb::StoredOperation::decode(&latest.operation[..]).map_err(ApiError::internal)?;
    Ok(Some(op.view.unwrap_or_default()))
}

/// The version of the wiki that a published release shows.
pub struct Shown {
    pub version: WikiVersion,
    /// The commit it shows now; `None` if the server can't read it, such as one that an operator
    /// unpinned and pruned.
    pub commit: Option<CommitSummary>,
    /// Nobody may have reviewed `commit` ([`unreviewed`]).
    pub unreviewed: bool,
}

/// What each of the published `releases` of `project` shows of its wiki; those without a pin are
/// missing.
pub async fn shown(
    state: &AppState,
    project: &project::Model,
    releases: &[release::Model],
) -> ApiResult<HashMap<ReleaseId, Shown>> {
    let Some(wiki) = subprojects::wiki(&state.db, project).await? else {
        return Ok(HashMap::new());
    };
    let pins = pins(state, &wiki, releases).await?;
    if pins.is_empty() {
        return Ok(HashMap::new());
    }
    // A wiki that can't be read, such as one that is being deleted, doesn't hide the releases.
    let snapshot = match snapshot(state, &wiki).await {
        Ok(snapshot) => Some(snapshot),
        Err(err) => {
            tracing::warn!(
                project = wiki.path,
                "releases can't show the wiki: {}",
                err.message
            );
            None
        }
    };
    show(state, snapshot.as_ref(), pins).await
}

/// The pins of `releases` in the wiki `wiki`.
pub(crate) async fn pins(
    state: &AppState,
    wiki: &project::Model,
    releases: &[release::Model],
) -> ApiResult<Vec<release_subproject_pin::Model>> {
    Ok(release_subproject_pin::Entity::find()
        .filter(release_subproject_pin::Column::SubprojectId.eq(wiki.id.clone()))
        .filter(
            release_subproject_pin::Column::ReleaseId
                .is_in(releases.iter().map(|release| release.id.clone())),
        )
        .all(&state.db)
        .await?)
}

/// What the releases of `pins` show of their wiki, read from its `snapshot`; without one, their
/// commits are unknown.
pub(crate) async fn show(
    state: &AppState,
    snapshot: Option<&Snapshot>,
    pins: Vec<release_subproject_pin::Model>,
) -> ApiResult<HashMap<ReleaseId, Shown>> {
    let bookmarks = snapshot.map(bookmarks).unwrap_or_default();
    let mut found = Vec::with_capacity(pins.len());
    for pin in pins {
        let commit = match &pin.bookmark {
            Some(name) => bookmarks
                .get(name)
                .and_then(|target| target.as_normal().cloned()),
            None => pin.commit_id.as_deref().and_then(CommitId::try_from_hex),
        };
        let commit = match (snapshot, commit) {
            (Some(snapshot), Some(id)) => snapshot.commit(&id).await.ok(),
            _ => None,
        };
        found.push((pin, commit));
    }
    let unreviewed = match snapshot {
        Some(snapshot) => {
            let commits = found.iter().flat_map(|(_, commit)| commit);
            unreviewed(
                state,
                snapshot,
                commits.map(|commit| commit.id.clone()).collect(),
            )
            .await?
        }
        None => HashSet::new(),
    };
    let shown = found.into_iter().map(|(pin, commit)| {
        let shown = Shown {
            version: WikiVersion::of_pin(&pin),
            unreviewed: (commit.as_ref()).is_some_and(|commit| unreviewed.contains(&commit.id)),
            commit: commit.as_ref().map(CommitSummary::from),
        };
        (pin.release_id, shown)
    });
    Ok(shown.collect())
}

/// The names of the wiki's bookmarks that a release can pin.
pub async fn choices(state: &AppState, wiki: &project::Model) -> ApiResult<Vec<String>> {
    let snapshot = snapshot(state, wiki).await?;
    Ok(bookmarks(&snapshot)
        .into_iter()
        .filter(|(_, target)| target.as_normal().is_some())
        .map(|(name, _)| name)
        .collect())
}
