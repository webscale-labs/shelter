//! Releases: a tag of a project with a title, Markdown notes, and downloads.
//!
//! A maintainer ([`can_maintain`]) writes a release as a draft or publishes it. A draft keeps the
//! revision as typed (`trunk()`), a selection of packages, and the version of the wiki to show,
//! and nothing else happens. Publishing a release, from the form or a draft:
//!
//! 1. finds the version of the wiki to show ([`release_pins::plan`]);
//! 2. resolves the revision to one commit: not the root commit (`409 bad_release_commit`), not
//!    conflicted (`409 release_conflicted`);
//! 3. checks the tag: absent, or already at that commit (it is adopted as it is); a tag at
//!    another commit or conflicted is `409 tag_exists`;
//! 4. builds the source archive of the commit ([`Snapshot::archive`]: `{name}-{version}.tar.gz`
//!    with every path under `{name}-{version}/`, where `name` is the project's name and
//!    `version` the tag without a `v` before a digit);
//! 5. pins each selected package to the CI build of that exact commit whose NAR is in the
//!    project's Nix cache (`409 build_not_ready` naming those without one);
//! 6. writes the SBOMs of those builds ([`release_sbom`]), and stores them and the archive for as
//!    long as the project lives
//!    ([`Storage::put_archive`](crate::server::storage::Storage::put_archive));
//! 7. creates the tag at the commit and pins the commit, in one server operation, so neither a
//!    later tag move nor `prune` takes the release's commit away;
//! 8. creates the wiki's bookmark, or keeps the commit of a fixed change from being pruned
//!    ([`release_pins::prepare`]);
//! 9. records the release as published, with the commit, the archive's SHA-256 and size, and the
//!    pinned artifacts, and the pin of the wiki ([`release_pins::store`]), in one transaction.
//!
//! The steps up to 5 write nothing. The others write to four places that share no transaction, in
//! this order, so that a second try succeeds after a failure at any point. If the revision names
//! another commit by then, as `trunk()` does after a push, it has to be the tag (`409 tag_exists`
//! says so):
//!
//! - The release row comes last, because it shows everything else. Before it exists, nothing
//!   refers to what a failed try left: publishing again gives the same archive, adopts the tag
//!   (step 3), and adopts the bookmark or finds the commit pinned.
//! - The wiki's bookmark comes right before the row. Until the pin protects it, anyone may move or
//!   delete it, and a second try adopts it wherever it is, while a tag at another commit is
//!   refused. If it changes between steps 8 and 9, publishing fails with `409 stale_state`.
//!
//! Step 9 also fails when a concurrent release took the tag (`409 release_exists`).
//!
//! A published release changes only in the version of the wiki that it shows, which a maintainer
//! can set, change, and drop at any time, because a release may be older than the wiki
//! ([`release_pins`]). Every other edit is `409 release_published`, and only drafts can be
//! deleted. A subproject has no releases: writing one is `400 no_releases`. Tags are unique per project among releases, drafts included (`409 release_exists`).
//! Everyone who may read the project may read its published releases and download their files: the
//! source archive, and the NAR of each pinned package (also served by the project's binary cache,
//! so `nix copy --from` fetches it with its dependencies); drafts are listed to maintainers only.
//! The REST API ([`crate::server::rest`]) serves releases.

use std::collections::HashMap;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, Condition, ConnectionTrait, DbErr, EntityTrait as _,
    FromQueryResult, IntoSimpleExpr as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
    Select, Set, SqlErr,
};
use serde::{Deserialize, Serialize};
use shelter_proto::http::is_valid_ref_name;
use shelter_proto::pb;
use shelter_proto::refs::is_commit_id_name;
use treat::axum::http::{HeaderValue, header};
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Extract;
use treat::form::{ActionError, ActionResult, ValidatedForm};
use treat::schema::{FieldPath, issue as field_issue};

use crate::AppState;
use crate::server::access;
use crate::server::api::{IMMUTABLE_PRIVATE, attachment};
use crate::server::auth::{SignedIn, Visitor};
use crate::server::ci_automation;
use crate::server::compare;
use crate::server::entities::{project, release, user};
use crate::server::enums::ReleaseState;
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_diff::{ClosureDiff, ClosureSnapshot};
use crate::server::nix_store;
use crate::server::num::saturating_i64;
use crate::server::project::Project;
use crate::server::projects::{self, can_maintain, maintains};
use crate::server::proposals::rows;
use crate::server::proposals::service::{publish_server, usernames};
use crate::server::query::{PAGE_SIZE, Page, statement};
use crate::server::reads::CommitSummary;
use crate::server::release_pins::{self, WikiVersion, WikiVersionKind};
use crate::server::release_sbom::{
    self, ProvenArtifact, ReleaseReproducibilitySummary, ReleaseSboms, ReproRow, SbomArtifact,
    SbomFile, SbomFormat,
};
use crate::server::repo::snapshot::{CommitInfo, Snapshot};
use crate::server::storage::{ProjectId as StorageProjectId, ProjectPath, stored_response};
use crate::server::subprojects;
use crate::server::typeid::{ProjectId, ReleaseId, UserId};
use crate::server::visitors;

/// Most releases of a page of a list.
pub const MAX_RELEASES: u64 = 100;

/// Most changes counted between two releases.
pub const MAX_COUNTED_CHANGES: usize = 1000;

/// In characters; [`ReleaseForm`] repeats it.
pub const MAX_TITLE_CHARS: usize = 200;

/// In characters; [`ReleaseForm`] repeats it.
pub const MAX_NOTES_CHARS: usize = 50_000;

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseList {
    /// A page of the published releases that match, newest first.
    pub releases: Vec<ReleaseView>,
    /// There are more of them after this page.
    pub more: bool,
    /// All published releases, and when the newest was published.
    pub total: i64,
    pub latest: Option<LatestRelease>,
    /// Drafts, most recently edited first; only for maintainers.
    pub drafts: Vec<ReleaseView>,
    /// The caller may write releases.
    pub can_maintain: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatestRelease {
    pub tag: String,
    pub published_at: Option<DateTime<Utc>>,
}

/// Which releases a list has.
#[derive(Clone, Debug)]
pub struct ReleaseQuery {
    /// What the tag, the title, or the notes contain; empty for all.
    pub search: String,
    pub offset: i64,
    /// Most releases of a page.
    pub limit: i64,
    /// Compare the packages of the first release with those of the one before it
    /// ([`ReleaseDownload::closure_diff`]).
    pub compare_first: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseView {
    pub id: String,
    pub tag: String,
    pub title: String,
    /// Markdown.
    pub notes: String,
    /// The revision as typed when the release was written.
    pub revision: String,
    pub state: ReleaseState,
    /// Username of who saved the draft last, or published the release.
    pub author: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub published_at: Option<DateTime<Utc>>,
    /// The tagged commit of a published release; `None` for a draft, or a commit the server
    /// can't read.
    pub commit: Option<CommitSummary>,
    /// The commit's verified signer (see [`compare::signers`]).
    pub signer: Option<String>,
    /// The published release before this one.
    pub previous: Option<PreviousRelease>,
    pub downloads: Vec<ReleaseDownload>,
    /// The packages a draft selects, each with whether a build at its revision is ready; empty
    /// for a published release (its `downloads` carry the pinned artifacts).
    pub builds: Vec<ReleaseBuild>,
    /// The source archive is a flake (its root has a `flake.nix`), so `nix` can install from it.
    pub has_flake: bool,
    /// The version of the wiki: what a draft chose, or what a published release shows, which is a
    /// bookmark or a change, and `None` without one.
    pub wiki: Option<WikiVersion>,
    /// The wiki's commit that a published release shows now; `None` without one, or if the server
    /// can't read it.
    pub wiki_commit: Option<CommitSummary>,
    /// Nobody may have reviewed `wiki_commit`: neither the wiki's trunk nor merged proposals have
    /// all of its history.
    pub wiki_unreviewed: bool,
    /// The file name of the SPDX 2.3 SBOM of the pinned packages, written when the release was
    /// published.
    pub sbom_spdx_name: Option<String>,
    /// The same as CycloneDX 1.5.
    pub sbom_cyclonedx_name: Option<String>,
    /// Why a release with packages has no SBOM.
    pub sbom_missing: Option<String>,
    /// Which of the packages were rebuilt with the same result; `None` if none was.
    pub reproducibility: Option<ReleaseReproducibilitySummary>,
}

/// The release before another one, and the changes between them.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviousRelease {
    pub tag: String,
    pub commit_id: String,
    /// Changes of `commit_id(previous)..commit_id(this)`, at most [`MAX_COUNTED_CHANGES`];
    /// `None` when they couldn't be counted.
    pub changes: Option<i64>,
    /// There are more changes than [`MAX_COUNTED_CHANGES`].
    pub more: bool,
}

/// A file of a release: the source archive, or an archive of a Nix output built at the release's
/// commit.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseDownload {
    /// What the file is: `Source`, or the package's attribute name.
    pub label: String,
    /// The file name, the last segment of its URL.
    pub name: String,
    /// The Nix system it is for, or `any` for the source archive.
    pub system: String,
    pub size: i64,
    /// Hex.
    pub sha256: String,
    /// For a package download, the Nix store path of the built output, so a reader can
    /// `nix copy --from` the NAR and its dependencies from the project's cache; `None` for the
    /// source archive.
    pub store_path: Option<String>,
    /// Closure size and dependency diff against the previous release's matching package, when
    /// closure snapshots were recorded for both releases. A list leaves it out.
    pub closure_diff: Option<ClosureDiff>,
}

/// A package a draft selects, by flake output attribute and Nix system.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleasePackage {
    /// The `packages.<system>.<attr>` attribute name.
    pub attr: String,
    /// The Nix system (`x86_64-linux`).
    pub system: String,
}

/// A build available at a commit, which a draft may select: shown with whether it is ready to
/// pin (built at this exact commit), and its facts if it is.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseBuild {
    pub attr: String,
    pub system: String,
    /// A build of this exact commit exists and its NAR is in the cache.
    pub ready: bool,
    pub size: Option<i64>,
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBody {
    pub tag: String,
    /// Default `trunk()`.
    #[serde(default)]
    pub revision: String,
    pub title: String,
    #[serde(default)]
    pub notes: String,
    /// The package selection; empty publishes the source archive only.
    #[serde(default)]
    pub packages: Vec<ReleasePackage>,
    /// The version of the wiki to show. The default is the wiki's bookmark with the tag's name.
    #[serde(default, deserialize_with = "release_pins::from_body")]
    pub wiki: Option<WikiVersion>,
    /// Publish now instead of saving a draft.
    #[serde(default)]
    pub publish: bool,
}

/// The body of `PATCH releases/{tag}`: the fields to change, and whether to publish. A published
/// release takes only `wiki`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasePatch {
    pub tag: Option<String>,
    pub revision: Option<String>,
    pub title: Option<String>,
    pub notes: Option<String>,
    /// Replaces the draft's package selection.
    pub packages: Option<Vec<ReleasePackage>>,
    #[serde(default, deserialize_with = "release_pins::from_body")]
    pub wiki: Option<WikiVersion>,
    #[serde(default)]
    pub publish: bool,
}

/// What a draft or a release to publish holds; [`Fields::check`] checks it.
struct Fields {
    tag: String,
    revision: String,
    title: String,
    notes: String,
    packages: Vec<ReleasePackage>,
    wiki: WikiVersion,
}

/// The field of a release that [`Fields::check`] refused.
enum Field {
    Tag,
    Title,
    Notes,
    Packages,
    Wiki,
}

/// A refused field of a release, and why.
struct Rejected {
    field: Field,
    error: ApiError,
}

impl From<Rejected> for ApiError {
    fn from(rejected: Rejected) -> Self {
        rejected.error
    }
}

/// The field issue of the [`ReleaseForm`] field.
impl From<Rejected> for ActionError {
    fn from(Rejected { field, error }: Rejected) -> Self {
        let issue = field_issue(error.code, error.message);
        match field {
            Field::Tag => issue.at(treat::field!(ReleaseForm.tag)),
            Field::Title => issue.at(treat::field!(ReleaseForm.title)),
            Field::Notes => issue.at(treat::field!(ReleaseForm.notes)),
            Field::Packages => issue.at(treat::field!(ReleaseForm.packages)),
            Field::Wiki => issue.at(treat::field!(ReleaseForm.wiki.name)),
        }
        .into()
    }
}

/// `err` as an issue of the form field at `field`, if it refuses the version of the wiki.
fn wiki_error<T>(err: ApiError, field: FieldPath<T>) -> ActionError {
    if release_pins::is_version_error(&err) {
        field_issue(err.code, err.message).at(field).into()
    } else {
        err.into()
    }
}

impl Fields {
    /// The fields trimmed, with `trunk()` for an empty revision, or the first one refused.
    fn check(self) -> Result<Self, Rejected> {
        let reject = |field, code, message: String| Rejected {
            field,
            error: ApiError::bad_request(code, message),
        };
        let tag = self.tag.trim();
        if !valid_tag(tag) {
            return Err(Rejected {
                field: Field::Tag,
                error: bad_tag(tag),
            });
        }
        let title = self.title.trim();
        if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
            return Err(reject(
                Field::Title,
                "bad_title",
                format!("a release title has 1 to {MAX_TITLE_CHARS} characters"),
            ));
        }
        if self.notes.chars().count() > MAX_NOTES_CHARS {
            return Err(reject(
                Field::Notes,
                "bad_notes",
                format!("release notes have at most {MAX_NOTES_CHARS} characters"),
            ));
        }
        let revision = match self.revision.trim() {
            "" => "trunk()",
            revision => revision,
        };
        let packages = check_packages(self.packages).map_err(|error| Rejected {
            field: Field::Packages,
            error,
        })?;
        self.wiki.check().map_err(|error| Rejected {
            field: Field::Wiki,
            error,
        })?;
        Ok(Self {
            tag: tag.to_owned(),
            revision: revision.to_owned(),
            title: title.to_owned(),
            notes: self.notes.trim_end().to_owned(),
            packages,
            wiki: self.wiki,
        })
    }
}

/// Most packages one release may pin.
pub const MAX_PACKAGES: usize = 64;

/// Checks a package selection: distinct, well-formed `packages.<system>.<attr>` attributes.
fn check_packages(packages: Vec<ReleasePackage>) -> ApiResult<Vec<ReleasePackage>> {
    if packages.len() > MAX_PACKAGES {
        return Err(ApiError::bad_request(
            "too_many_packages",
            format!("a release pins at most {MAX_PACKAGES} packages"),
        ));
    }
    let mut checked = packages
        .into_iter()
        .map(|package| {
            let attr = package.attr.as_str();
            let system = package.system.trim();
            if !valid_attr(attr) || !valid_system(system) {
                return Err(ApiError::bad_request(
                    "bad_package",
                    format!("{attr:?} of {system:?} is not a package attribute and system"),
                ));
            }
            Ok(ReleasePackage {
                attr: attr.to_owned(),
                system: system.to_owned(),
            })
        })
        .collect::<ApiResult<Vec<_>>>()?;
    checked.sort_by(|a, b| (&a.system, &a.attr).cmp(&(&b.system, &b.attr)));
    checked.dedup();
    Ok(checked)
}

/// Whether CI can have recorded a package with the attribute `attr`. Nix allows any name, such as
/// `gtk+`.
fn valid_attr(attr: &str) -> bool {
    !attr.is_empty() && attr.len() <= 256 && !attr.contains(char::is_control)
}

/// A Nix system: `<cpu>-<os>`, such as `x86_64-linux`.
fn valid_system(system: &str) -> bool {
    !system.is_empty()
        && system.len() <= 64
        && system
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.'".contains(&b))
}

fn valid_tag(tag: &str) -> bool {
    is_valid_ref_name(tag) && !is_commit_id_name(tag)
}

fn bad_tag(tag: &str) -> ApiError {
    ApiError::bad_request("bad_tag", format!("{tag:?} is not a valid tag name"))
}

fn not_found(tag: &str) -> ApiError {
    ApiError::not_found("release_not_found", format!("no release {tag}"))
}

async fn project_row(state: &AppState, path: &ProjectPath) -> ApiResult<project::Model> {
    projects::find_by_path(&state.db, path.as_str())
        .await?
        .ok_or_else(|| ApiError::project_not_found(path))
}

/// The project row of `path`, if `caller` may write its releases: it is no subproject
/// (`400 no_releases`), whose docs the releases of its parent show, and `caller` maintains it.
async fn writable(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
) -> ApiResult<project::Model> {
    if let Some(parent) = path.parent() {
        return Err(ApiError::bad_request(
            "no_releases",
            format!("{path} has no releases of its own. Write one in {parent}."),
        ));
    }
    maintained(state, caller, path).await
}

/// The project row of `path`, if `caller` maintains it; else `403 forbidden`.
async fn maintained(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
) -> ApiResult<project::Model> {
    let row = project_row(state, path).await?;
    if !can_maintain(&state.db, &row.id, caller).await? {
        return Err(ApiError::forbidden(format!(
            "only maintainers of {path} write its releases"
        )));
    }
    Ok(row)
}

/// The published releases of the project `row`, newest first.
pub(crate) fn published(row: &project::Model) -> Select<release::Entity> {
    release::Entity::find()
        .filter(release::Column::ProjectId.eq(row.id.clone()))
        .filter(release::Column::State.eq(ReleaseState::Published))
        .order_by_desc(release::Column::PublishedAt)
        .order_by_desc(release::Column::Id)
}

async fn find(
    state: &AppState,
    row: &project::Model,
    tag: &str,
) -> ApiResult<Option<release::Model>> {
    Ok(release::Entity::find()
        .filter(release::Column::ProjectId.eq(row.id.clone()))
        .filter(release::Column::Tag.eq(tag))
        .one(&state.db)
        .await?)
}

/// The file name of the source archive of release `tag` of the project at `path`:
/// `{name}-{version}.tar.gz`.
pub fn archive_name(path: &ProjectPath, tag: &str) -> String {
    let name = path.name();
    let version = match tag.strip_prefix('v') {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest,
        _ => tag,
    };
    format!("{name}-{}.tar.gz", version.replace('/', "-"))
}

/// The longest search of a release list, in bytes.
const MAX_SEARCH: usize = 512;

/// The published releases of the project at `path` that match `query`, and its drafts, which only a
/// maintainer gets. A search reads all notes, and needs an account.
pub async fn list(
    state: &AppState,
    caller: Option<&user::Model>,
    path: &ProjectPath,
    query: ReleaseQuery,
) -> ApiResult<ReleaseList> {
    let search = query.search.trim();
    if !search.is_empty() && caller.is_none() {
        return Err(access::sign_in_required());
    }
    if search.len() > MAX_SEARCH {
        return Err(ApiError::bad_request(
            "bad_search",
            "Release search is too long",
        ));
    }
    let row = project_row(state, path).await?;
    let maintainer = maintains(&state.db, &row.id, caller).await?;
    let known = published_commits(&state.db, &row).await?;
    let mut matching = published(&row);
    if !search.is_empty() {
        let contains = |column: release::Column| {
            Expr::cust_with_exprs(
                "instr(lower(?), lower(?)) > 0",
                [column.into_simple_expr(), Expr::val(search)],
            )
        };
        matching = matching.filter(
            Condition::any()
                .add(contains(release::Column::Tag))
                .add(contains(release::Column::Title))
                .add(contains(release::Column::Notes)),
        );
    }
    let limit = query.limit.clamp(1, MAX_RELEASES as i64) as usize;
    let mut rows = matching
        .offset(Page::at(query.offset).offset as u64)
        .limit(limit as u64 + 1)
        .all(&state.db)
        .await?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let releases = if rows.is_empty() {
        Vec::new()
    } else {
        let snapshot = state.registry.snapshot(path).await?;
        let mut views = published_views(state, &row, &snapshot, &rows, &known).await?;
        if query.compare_first {
            compare_packages(&snapshot, &rows[0], &mut views[0]).await?;
        }
        views
    };
    let drafts = if maintainer {
        let rows = release::Entity::find()
            .filter(release::Column::ProjectId.eq(row.id.clone()))
            .filter(release::Column::State.eq(ReleaseState::Draft))
            .order_by_desc(release::Column::UpdatedAt)
            .all(&state.db)
            .await?;
        draft_views(state, path, rows).await?
    } else {
        Vec::new()
    };
    Ok(ReleaseList {
        releases,
        more,
        total: saturating_i64(known.len()),
        latest: known.into_iter().next().map(|newest| LatestRelease {
            tag: newest.tag,
            published_at: newest.published_at,
        }),
        drafts,
        can_maintain: maintainer && path.parent().is_none(),
    })
}

/// A published release and the commit it tags.
#[derive(FromQueryResult)]
struct PublishedCommit {
    id: ReleaseId,
    tag: String,
    commit_id: Option<String>,
    published_at: Option<DateTime<Utc>>,
}

/// All published releases of `row`, newest first.
async fn published_commits(
    db: &impl ConnectionTrait,
    row: &project::Model,
) -> Result<Vec<PublishedCommit>, DbErr> {
    published(row)
        .select_only()
        .columns([
            release::Column::Id,
            release::Column::Tag,
            release::Column::CommitId,
            release::Column::PublishedAt,
        ])
        .into_model()
        .all(db)
        .await
}

/// The release `tag` of the project at `path`; a draft only for a maintainer.
pub async fn detail(
    state: &AppState,
    caller: Option<&user::Model>,
    path: &ProjectPath,
    tag: &str,
) -> ApiResult<ReleaseView> {
    let row = project_row(state, path).await?;
    let found = find(state, &row, tag)
        .await?
        .ok_or_else(|| not_found(tag))?;
    view(state, caller, path, &row, found).await
}

async fn view(
    state: &AppState,
    caller: Option<&user::Model>,
    path: &ProjectPath,
    row: &project::Model,
    found: release::Model,
) -> ApiResult<ReleaseView> {
    if found.state == ReleaseState::Draft {
        if !maintains(&state.db, &row.id, caller).await? {
            return Err(not_found(&found.tag));
        }
        let tag = found.tag.clone();
        return draft_views(state, path, vec![found])
            .await?
            .pop()
            .ok_or_else(|| not_found(&tag));
    }
    let known = published_commits(&state.db, row).await?;
    let snapshot = state.registry.snapshot(path).await?;
    let rows = [found];
    let mut view = published_views(state, row, &snapshot, &rows, &known)
        .await?
        .pop()
        .ok_or_else(|| not_found(&rows[0].tag))?;
    compare_packages(&snapshot, &rows[0], &mut view).await?;
    Ok(view)
}

/// The views of the published releases `rows` of `project`, without the comparisons of their
/// packages ([`compare_packages`]). `known` has all its published releases, newest first.
async fn published_views(
    state: &AppState,
    project: &project::Model,
    snapshot: &Snapshot,
    rows: &[release::Model],
    known: &[PublishedCommit],
) -> ApiResult<Vec<ReleaseView>> {
    let commit_id =
        |row: &release::Model| row.commit_id.as_deref().and_then(CommitId::try_from_hex);
    let mut infos: Vec<Option<CommitInfo>> = Vec::with_capacity(rows.len());
    for row in rows {
        infos.push(match commit_id(row) {
            Some(id) => snapshot.commit(&id).await.ok(),
            None => None,
        });
    }
    let found: Vec<&CommitInfo> = infos.iter().flatten().collect();
    let mut signers = compare::signers(state, snapshot, &found).await?.into_iter();
    // `signers` has one entry for each commit that was found, in order.
    let commits: Vec<Option<(CommitInfo, Option<String>)>> = infos
        .into_iter()
        .map(|info| info.map(|info| (info, signers.next().flatten())))
        .collect();
    let names = usernames(state, rows.iter().filter_map(|row| row.author_id.clone())).await?;
    let mut wiki = release_pins::shown(state, project, rows).await?;
    let path = snapshot.project().key.clone();
    let mut views = Vec::with_capacity(commits.len());
    for (row, commit) in rows.iter().zip(commits) {
        let (info, signer) = commit.unzip();
        let signer = signer.flatten();
        let older = known
            .iter()
            .position(|other| other.id == row.id)
            .and_then(|at| known.get(at + 1));
        let previous = match (older, commit_id(row)) {
            (Some(older), Some(this)) => {
                let older_id = older.commit_id.clone().unwrap_or_default();
                let revset = format!("commit_id({older_id})..commit_id({})", this.hex());
                let counted = snapshot.count(&revset, MAX_COUNTED_CHANGES).await.ok();
                Some(PreviousRelease {
                    tag: older.tag.clone(),
                    commit_id: older_id,
                    changes: counted.map(|(count, _)| saturating_i64(count)),
                    more: counted.is_some_and(|(_, more)| more),
                })
            }
            _ => None,
        };
        let mut downloads = match (&row.archive_sha256, row.archive_size) {
            (Some(sha256), Some(size)) => vec![ReleaseDownload {
                label: "Source".to_owned(),
                name: archive_name(&path, &row.tag),
                system: "any".to_owned(),
                size,
                sha256: sha256.clone(),
                store_path: None,
                closure_diff: None,
            }],
            _ => Vec::new(),
        };
        let pinned = artifacts_of(row);
        let sboms = sboms_of(row);
        let sbom_name = |format: SbomFormat| {
            sboms.as_ref()?.file(format)?;
            Some(format.filename(&path, &row.tag))
        };
        let sbom_missing = match &sboms {
            Some(ReleaseSboms::Missing(reason)) => Some(reason.clone()),
            None if !pinned.is_empty() => {
                Some("the release is older than SBOMs on this server".to_owned())
            }
            _ => None,
        };
        let repro_rows = match row.commit_id.as_deref() {
            Some(commit) if !pinned.is_empty() => {
                release_sbom::repro_rows(&state.db, &project.id, commit).await?
            }
            _ => Vec::new(),
        };
        let proofs: Vec<_> = pinned
            .iter()
            .filter_map(|artifact| artifact.proof(&repro_rows))
            .collect();
        let reproducibility = release_sbom::summarize_reproducibility(
            &state.signer,
            &path,
            &row.tag,
            &proofs,
            pinned.len(),
        );
        downloads.extend(pinned.iter().map(PinnedArtifact::download));
        let mut view = ReleaseView {
            commit: info.as_ref().map(CommitSummary::from),
            signer,
            previous,
            downloads,
            sbom_spdx_name: sbom_name(SbomFormat::Spdx),
            sbom_cyclonedx_name: sbom_name(SbomFormat::Cyclonedx),
            sbom_missing,
            reproducibility,
            ..base_view(row, &names)
        };
        if let Some(shown) = wiki.remove(&row.id) {
            view.wiki = Some(shown.version);
            view.wiki_commit = shown.commit;
            view.wiki_unreviewed = shown.unreviewed;
        }
        views.push(view);
    }
    Ok(views)
}

/// Compares the closure of each package of the published release `row` with that of the same package
/// in the release before it, for its `view`. Each may have thousands of paths, so it reads them one
/// package at a time, and only for one release of a page.
async fn compare_packages(
    snapshot: &Snapshot,
    row: &release::Model,
    view: &mut ReleaseView,
) -> ApiResult<()> {
    let (Some(previous), Some(commit)) = (&view.previous, &row.commit_id) else {
        return Ok(());
    };
    let project = snapshot.project();
    for file in &mut view.downloads {
        if file.store_path.is_none() {
            continue;
        }
        let read = async |commit: &str| {
            let (system, attr) = (&file.system, &file.label);
            project
                .storage
                .read_closure_snapshot(project.id, commit, system, attr)
                .await
        };
        let (Some(old), Some(new)) = (read(&previous.commit_id).await?, read(commit).await?) else {
            continue;
        };
        file.closure_diff = tokio::task::spawn_blocking(move || {
            let old = ClosureSnapshot::parse(&old).ok()?;
            let new = ClosureSnapshot::parse(&new).ok()?;
            Some(ClosureDiff::between(&old, &new))
        })
        .await
        .map_err(ApiError::internal)?;
    }
    Ok(())
}

/// The views of drafts: their selection, each package with whether a build at the draft's
/// revision is ready, resolved for a maintainer. A draft whose revision names no commit (or which
/// can't be evaluated) lists its selection as not ready.
async fn draft_views(
    state: &AppState,
    path: &ProjectPath,
    rows: Vec<release::Model>,
) -> ApiResult<Vec<ReleaseView>> {
    let names = usernames(state, rows.iter().filter_map(|row| row.author_id.clone())).await?;
    let snapshot = state.registry.snapshot(path).await.ok();
    let project = state.registry.get(path).await.ok();
    let mut views = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut view = base_view(row, &names);
        view.wiki = Some(WikiVersion::of_draft(row));
        let selection = parse_packages(row);
        if !selection.is_empty() {
            view.builds = draft_builds(snapshot.as_ref(), project.as_ref(), row, &selection).await;
        }
        views.push(view);
    }
    Ok(views)
}

/// The draft's packages, each with whether the build at its revision's commit is ready.
async fn draft_builds(
    snapshot: Option<&Snapshot>,
    project: Option<&std::sync::Arc<crate::server::project::Project>>,
    row: &release::Model,
    selection: &[ReleasePackage],
) -> Vec<ReleaseBuild> {
    let builds = match (snapshot, project) {
        (Some(snapshot), Some(project)) => match snapshot.resolve(&row.revision).await {
            Ok(commit) => project
                .storage
                .read_builds(project.id, &commit.hex())
                .await
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        },
        _ => Vec::new(),
    };
    selection
        .iter()
        .map(|package| {
            let found = builds
                .iter()
                .find(|build| build.attr == package.attr && build.system == package.system);
            ReleaseBuild {
                attr: package.attr.clone(),
                system: package.system.clone(),
                ready: found.is_some(),
                size: found.map(|build| build.nar_size),
                sha256: found.map(|build| build.nar_hash.clone()),
            }
        })
        .collect()
}

/// The view of `row` without anything from the repository.
fn base_view(row: &release::Model, names: &HashMap<UserId, String>) -> ReleaseView {
    ReleaseView {
        id: row.id.clone().into_string(),
        tag: row.tag.clone(),
        title: row.title.clone(),
        notes: row.notes.clone(),
        revision: row.revision.clone(),
        state: row.state,
        author: row.author_id.as_ref().and_then(|id| names.get(id).cloned()),
        created_at: row.created_at,
        updated_at: row.updated_at,
        published_at: row.published_at,
        commit: None,
        signer: None,
        previous: None,
        downloads: Vec::new(),
        builds: Vec::new(),
        has_flake: row.has_flake,
        wiki: None,
        wiki_commit: None,
        wiki_unreviewed: false,
        sbom_spdx_name: None,
        sbom_cyclonedx_name: None,
        sbom_missing: None,
        reproducibility: None,
    }
}

/// A package download pinned in a release manifest: the build at the release's exact commit.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PinnedArtifact {
    attr: String,
    system: String,
    store_path: String,
    /// Nix base32 hash of the NAR: the cache's name for it.
    nar_hash: String,
    /// Hex SHA-256 of the NAR bytes: the download's checksum.
    nar_sha256: String,
    size: i64,
}

impl PinnedArtifact {
    /// The rebuild among `rows` that proves this artifact reproducible.
    fn proof<'a>(&self, rows: &'a [ReproRow]) -> Option<&'a ReproRow> {
        let shipped = release_sbom::Shipped {
            system: &self.system,
            attr: &self.attr,
            store_path: &self.store_path,
            nar_hash: &self.nar_hash,
        };
        release_sbom::proof(rows, shipped)
    }

    /// The download row of this artifact: bytes are the NAR of the output, named
    /// `<attr>-<system>.nar` ([`artifact_file`]).
    fn download(&self) -> ReleaseDownload {
        ReleaseDownload {
            label: self.attr.clone(),
            name: format!("{}.nar", artifact_file(&self.attr, &self.system)),
            system: self.system.clone(),
            size: self.size,
            sha256: self.nar_sha256.clone(),
            store_path: Some(self.store_path.clone()),
            closure_diff: None,
        }
    }
}

/// The file name (without extension) of a package download: `<attr>-<system>`. Anything outside
/// `[A-Za-z0-9._+-]` is replaced by `_`, so it is a safe `Content-Disposition` file name, and a hash
/// of the package then tells it from others.
fn artifact_file(attr: &str, system: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+');
    let name = format!("{attr}-{system}");
    if name.chars().all(safe) {
        return name;
    }
    let hash = blake3::hash(format!("{attr}\0{system}").as_bytes()).to_hex();
    let attr = attr.replace(|c| !safe(c), "_");
    let system = system.replace(|c| !safe(c), "_");
    format!("{attr}-{}-{system}", &hash[..8])
}

/// The package selection stored in a draft's `packages` JSON.
fn parse_packages(row: &release::Model) -> Vec<ReleasePackage> {
    row.packages
        .as_ref()
        .and_then(|json| serde_json::from_value::<Vec<ReleasePackage>>(json.clone()).ok())
        .unwrap_or_default()
}

/// The pinned artifacts stored in a published release's `artifacts` JSON.
fn artifacts_of(row: &release::Model) -> Vec<PinnedArtifact> {
    row.artifacts
        .as_ref()
        .and_then(|json| serde_json::from_value::<Vec<PinnedArtifact>>(json.clone()).ok())
        .unwrap_or_default()
}

/// What publishing recorded about the SBOMs of a release; `None` for a draft, a release without
/// packages, and one from before SBOMs were stored.
fn sboms_of(row: &release::Model) -> Option<ReleaseSboms> {
    serde_json::from_value(row.sboms.clone()?).ok()
}

/// The JSON column value of the `packages` or `artifacts` list `items`.
fn json_list<T: Serialize>(items: &[T]) -> sea_orm::entity::prelude::Json {
    serde_json::json!(items)
}

/// Pins `selection` to builds recorded for the exact `commit`: each selected package must have a
/// build at this commit whose NAR is in the cache, else publishing is a `409 build_not_ready`
/// naming it. A system the server never built therefore can't be attached.
async fn pin_artifacts(
    storage: &crate::server::storage::Storage,
    project: StorageProjectId,
    commit: &CommitId,
    selection: &[ReleasePackage],
) -> ApiResult<Vec<PinnedArtifact>> {
    if selection.is_empty() {
        return Ok(Vec::new());
    }
    let builds = storage.read_builds(project, &commit.hex()).await?;
    let mut pinned = Vec::with_capacity(selection.len());
    let mut missing = Vec::new();
    for package in selection {
        match builds
            .iter()
            .find(|build| build.attr == package.attr && build.system == package.system)
        {
            Some(build) => pinned.push(PinnedArtifact {
                attr: build.attr.clone(),
                system: build.system.clone(),
                store_path: build.store_path.clone(),
                nar_hash: build.nar_hash.clone(),
                nar_sha256: build.nar_sha256.clone(),
                size: build.nar_size,
            }),
            None => missing.push(format!("{}.{}", package.system, package.attr)),
        }
    }
    if !missing.is_empty() {
        return Err(ApiError::conflict(
            "build_not_ready",
            format!(
                "no build of this commit for {}; run CI on the release's commit first, or remove \
                 them from the selection",
                missing.join(", ")
            ),
        ));
    }
    Ok(pinned)
}

/// Fails if the cache doesn't hold the NAR of each of `artifacts` any more, such as when it was
/// cleaned since they were pinned.
async fn require_cached(
    txn: &impl ConnectionTrait,
    project: &ProjectId,
    artifacts: &[PinnedArtifact],
) -> ApiResult<()> {
    for artifact in artifacts {
        let path_hash = nix_store::parse(&artifact.store_path).map_or("", |(hash, _)| hash);
        let held = txn
            .query_one_raw(statement(
                "SELECT 1 FROM shelter_nars
                 WHERE project_id = ? AND path_hash = ? AND nar_hash = ?",
                [
                    project.uuid().as_bytes().to_vec().into(),
                    path_hash.into(),
                    artifact.nar_hash.as_str().into(),
                ],
            ))
            .await?;
        if held.is_none() {
            return Err(ApiError::conflict(
                "build_not_ready",
                format!(
                    "the binary cache no longer has {}.{}; run CI on the release's commit again, or \
                     remove it from the selection",
                    artifact.system, artifact.attr
                ),
            ));
        }
    }
    Ok(())
}

/// Corrects the packages of published releases that older servers pinned with the hash of a build that
/// the cache didn't take, as it had another build of the same store path: they get the one it has.
///
/// A release whose SBOMs name the pinned hash, or whose attestation may have, stays as it is: people
/// may have these files. The download then says why it fails ([`gone`]).
pub async fn correct_pins(state: &AppState) -> ApiResult<()> {
    let txn = projects::write_txn(state).await?;
    let rows = release::Entity::find()
        .filter(release::Column::State.eq(ReleaseState::Published))
        .filter(release::Column::Artifacts.is_not_null())
        .all(&txn)
        .await?;
    for row in rows {
        if matches!(sboms_of(&row), Some(ReleaseSboms::Files(_))) {
            continue;
        }
        let mut artifacts = artifacts_of(&row);
        let mut changed = false;
        for artifact in &mut artifacts {
            let Some(held) = held_instead(&txn, &row.project_id, artifact).await? else {
                continue;
            };
            let commit = row.commit_id.as_deref().unwrap_or_default();
            let rebuilds = release_sbom::repro_rows(&txn, &row.project_id, commit).await?;
            let attested = rebuilds.iter().any(|rebuild| {
                rebuild.outputs.iter().any(|output| {
                    output.store_path == artifact.store_path
                        && output.original_hash == artifact.nar_hash
                        && output.rebuilt_hash == artifact.nar_hash
                })
            });
            if attested {
                continue;
            }
            tracing::info!(
                release = row.tag,
                package = artifact.attr,
                system = artifact.system,
                "corrected the hash of a release's package, which named a build that was never stored"
            );
            artifact.nar_hash = held.nar_hash;
            artifact.nar_sha256 = held.nar_sha256;
            artifact.size = held.size;
            changed = true;
        }
        if changed {
            release::ActiveModel {
                id: sea_orm::ActiveValue::Unchanged(row.id),
                artifacts: Set(Some(json_list(&artifacts))),
                ..Default::default()
            }
            .update(&txn)
            .await?;
        }
    }
    txn.commit().await?;
    Ok(())
}

/// A NAR of the cache.
struct Held {
    nar_hash: String,
    nar_sha256: String,
    size: i64,
}

/// The NAR that the cache holds for the store path of `artifact`, if it is another one than the release
/// pinned and the cache has none with the pinned hash.
async fn held_instead(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    artifact: &PinnedArtifact,
) -> ApiResult<Option<Held>> {
    let path_hash = nix_store::parse(&artifact.store_path).map_or("", |(hash, _)| hash);
    let row = db
        .query_one_raw(statement(
            "SELECT nar_hash, nar_id,
                    CAST(substr(narinfo, instr(narinfo, char(10) || 'NarSize: ') + 10) AS INTEGER)
             FROM shelter_nars WHERE project_id = ?1 AND path_hash = ?2 AND NOT EXISTS (
                 SELECT 1 FROM shelter_nars WHERE project_id = ?1 AND nar_hash = ?3)",
            [
                project.uuid().as_bytes().to_vec().into(),
                path_hash.into(),
                artifact.nar_hash.as_str().into(),
            ],
        ))
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(Held {
        nar_hash: row.try_get_by_index(0)?,
        nar_sha256: row.try_get_by_index(1)?,
        size: row.try_get_by_index(2)?,
    }))
}

/// Why the file of the pinned `artifact`, which the cache doesn't hold, can't be downloaded.
async fn gone(
    state: &AppState,
    project: &ProjectId,
    artifact: &PinnedArtifact,
) -> ApiResult<ApiError> {
    let PinnedArtifact {
        attr,
        system,
        store_path,
        ..
    } = artifact;
    Ok(match held_instead(&state.db, project, artifact).await? {
        Some(_) => ApiError::not_found(
            "package_never_stored",
            format!(
                "The release names a build of {attr} for {system} that was never stored: an earlier build \
                 of the same store path had other content, and the project's Nix cache kept that one. The \
                 release's SBOM or attestation describes the build that is missing, so the release can't \
                 name the other one instead. `nix copy` gets the one that is there, {store_path}, from the \
                 cache, and a new release can offer it as a download."
            ),
        ),
        None => ApiError::not_found(
            "package_removed",
            format!(
                "The project's Nix cache no longer has {store_path}, the build of {attr} for {system} that \
                 the release names: a cleanup by an older version of this server removed it. A new release \
                 can offer a new build."
            ),
        ),
    })
}

/// Writes and stores the SBOMs of `artifacts`, or records why one can't be made. Either way the
/// release can be published: its packages are what they are.
async fn store_sboms(
    state: &AppState,
    project: &Project,
    subject: release_sbom::Subject<'_>,
    artifacts: &[PinnedArtifact],
) -> ApiResult<ReleaseSboms> {
    let project_id = rows::project_id(project);
    let manifest =
        ci_automation::saved_manifest_for_commit(&state.db, project_id.as_str(), subject.commit)
            .await?
            .map(|json| ci_automation::decode_stored_manifest(&json))
            .transpose()
            .map_err(ApiError::internal)?;
    let storage = &project.storage;
    let mut described = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let PinnedArtifact { attr, system, .. } = artifact;
        let recorded = storage
            .read_closure_snapshot(project.id, subject.commit, system, attr)
            .await?;
        let closure = recorded
            .ok_or_else(|| "CI recorded no closure, or it was too large".to_owned())
            .and_then(|json| release_sbom::complete_closure(&json, &artifact.store_path));
        let closure = match closure {
            Ok(closure) => closure,
            Err(reason) => {
                return Ok(ReleaseSboms::Missing(format!(
                    "{attr} for {system}: {reason}"
                )));
            }
        };
        let derivation = manifest.as_ref().and_then(|manifest| {
            let output = manifest.outputs.iter().find(|output| {
                output.kind == "packages"
                    && output.name == *attr
                    && output.system.as_ref() == Some(system)
            })?;
            manifest.drvs.get(output.derivation.as_ref()?).cloned()
        });
        described.push(SbomArtifact {
            attr: attr.clone(),
            system: system.clone(),
            sha256: artifact.nar_sha256.clone(),
            closure,
            derivation,
        });
    }
    let mut files = Vec::new();
    for format in SbomFormat::ALL {
        let bytes = release_sbom::generate(format, subject, &described)?;
        files.push(SbomFile {
            format,
            sha256: storage.put_archive(project.id, &bytes).await?,
            size: saturating_i64(bytes.len()),
        });
    }
    Ok(ReleaseSboms::Files(files))
}

/// Creates release `body.tag` as a draft, or publishes it with `body.publish`.
pub async fn create(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    body: ReleaseBody,
) -> ApiResult<ReleaseView> {
    let row = writable(state, caller, path).await?;
    let fields = Fields {
        tag: body.tag,
        revision: body.revision,
        title: body.title,
        notes: body.notes,
        packages: body.packages,
        wiki: body.wiki.unwrap_or_default(),
    }
    .check()?;
    save(state, caller, path, &row, None, fields, body.publish).await
}

/// Edits the draft `tag` with `patch`, and publishes it with `patch.publish`; or gives the
/// published release `tag` another version of the wiki, if `patch` has nothing else.
pub async fn update(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    tag: &str,
    patch: ReleasePatch,
) -> ApiResult<ReleaseView> {
    let row = writable(state, caller, path).await?;
    let draft = find(state, &row, tag)
        .await?
        .ok_or_else(|| not_found(tag))?;
    if draft.state == ReleaseState::Published {
        let ReleasePatch {
            tag: None,
            revision: None,
            title: None,
            notes: None,
            packages: None,
            wiki: Some(version),
            publish: false,
        } = &patch
        else {
            return Err(already_published(tag));
        };
        return set_wiki(state, caller, path, &row, draft, version).await;
    }
    let fields = Fields {
        packages: patch.packages.unwrap_or_else(|| parse_packages(&draft)),
        wiki: patch.wiki.unwrap_or_else(|| WikiVersion::of_draft(&draft)),
        tag: patch.tag.unwrap_or_else(|| draft.tag.clone()),
        revision: patch.revision.unwrap_or_else(|| draft.revision.clone()),
        title: patch.title.unwrap_or_else(|| draft.title.clone()),
        notes: patch.notes.unwrap_or_else(|| draft.notes.clone()),
    }
    .check()?;
    save(
        state,
        caller,
        path,
        &row,
        Some(draft),
        fields,
        patch.publish,
    )
    .await
}

/// Gives the published release `published` the version `version` of the wiki, or none.
async fn set_wiki(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    row: &project::Model,
    published: release::Model,
    version: &WikiVersion,
) -> ApiResult<ReleaseView> {
    let planned = release_pins::plan(state, row, &published.tag, version, Some(&published)).await?;
    if let Some(planned) = &planned {
        release_pins::prepare(state, planned, &published.tag).await?;
    }
    #[cfg(test)]
    hooks::after(path, hooks::Step::Wiki).await?;
    let txn = projects::write_txn(state).await?;
    release_pins::store(&txn, &published.id, planned.as_ref()).await?;
    let written = release::ActiveModel {
        id: sea_orm::ActiveValue::Unchanged(published.id),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .update(&txn)
    .await?;
    txn.commit().await?;
    // An open page of the wiki may show another version now.
    state.live.touch(path.as_str()).await;
    tracing::info!(project = %path, tag = written.tag, user = %caller.id, "set the wiki version of a release");
    view(state, Some(caller), path, row, written).await
}

pub async fn delete(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    tag: &str,
) -> ApiResult<()> {
    let row = writable(state, caller, path).await?;
    let draft = find(state, &row, tag)
        .await?
        .ok_or_else(|| not_found(tag))?;
    if draft.state != ReleaseState::Draft {
        return Err(already_published(tag));
    }
    // Another request may have published or deleted it since.
    let deleted = release::Entity::delete_by_id(draft.id.clone())
        .filter(release::Column::State.eq(ReleaseState::Draft))
        .exec(&state.db)
        .await?;
    if deleted.rows_affected > 0 {
        return Ok(());
    }
    let left = release::Entity::find_by_id(draft.id).one(&state.db).await?;
    Err(match left {
        Some(_) => already_published(tag),
        None => not_found(tag),
    })
}

fn already_published(tag: &str) -> ApiError {
    ApiError::conflict(
        "release_published",
        format!("release {tag} is published already, so only its wiki version can change"),
    )
}

fn exists(tag: &str) -> ApiError {
    ApiError::conflict(
        "release_exists",
        format!("the project has a release {tag} already"),
    )
}

/// Writes `fields` as the draft `draft` (a new one for `None`), or publishes them (see the module
/// documentation for the order of the writes).
async fn save(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    row: &project::Model,
    draft: Option<release::Model>,
    fields: Fields,
    publish: bool,
) -> ApiResult<ReleaseView> {
    if let Some(draft) = &draft
        && draft.state != ReleaseState::Draft
    {
        return Err(already_published(&draft.tag));
    }
    if let Some(other) = find(state, row, &fields.tag).await?
        && draft.as_ref().is_none_or(|draft| draft.id != other.id)
    {
        return Err(exists(&fields.tag));
    }
    let now = Utc::now();
    let mut model = match &draft {
        Some(draft) => release::ActiveModel {
            id: sea_orm::ActiveValue::Unchanged(draft.id.clone()),
            ..Default::default()
        },
        None => release::ActiveModel {
            id: Set(ReleaseId::new()),
            project_id: Set(row.id.clone()),
            state: Set(ReleaseState::Draft),
            commit_id: Set(None),
            change_id: Set(None),
            archive_sha256: Set(None),
            archive_size: Set(None),
            packages: Set(None),
            artifacts: Set(None),
            sboms: Set(None),
            wiki: Set(None),
            has_flake: Set(false),
            created_at: Set(now),
            published_at: Set(None),
            ..Default::default()
        },
    };
    model.tag = Set(fields.tag.clone());
    model.title = Set(fields.title.clone());
    model.notes = Set(fields.notes.clone());
    model.revision = Set(fields.revision.clone());
    model.packages = Set(Some(json_list(&fields.packages)));
    model.author_id = Set(Some(caller.id.clone()));
    model.updated_at = Set(now);
    let mut planned = None;
    let mut artifacts = Vec::new();
    if publish {
        planned = release_pins::plan(state, row, &fields.tag, &fields.wiki, None).await?;
        let published = publish_tag(state, path, &fields, now).await?;
        if let Some(planned) = &planned {
            release_pins::prepare(state, planned, &fields.tag).await?;
        }
        #[cfg(test)]
        hooks::after(path, hooks::Step::Wiki).await?;
        // The pin says it from here on.
        model.wiki = Set(None);
        model.state = Set(ReleaseState::Published);
        model.commit_id = Set(Some(published.commit.hex()));
        model.change_id = Set(Some(published.change.reverse_hex()));
        model.archive_sha256 = Set(Some(published.archive_sha256));
        model.archive_size = Set(Some(published.archive_size));
        model.artifacts = Set(Some(json_list(&published.artifacts)));
        model.sboms = Set(published.sboms.map(|sboms| serde_json::json!(sboms)));
        model.has_flake = Set(published.has_flake);
        model.published_at = Set(Some(now));
        artifacts = published.artifacts;
    } else {
        model.wiki = Set(Some(serde_json::json!(fields.wiki)));
    }
    let txn = projects::write_txn(state).await?;
    // From this row on, a cleanup of the cache keeps them.
    require_cached(&txn, &row.id, &artifacts).await?;
    let written = match draft {
        Some(draft) => {
            // Another request may have published or deleted the draft since this one read it.
            let current = release::Entity::find_by_id(draft.id).one(&txn).await?;
            match current.map(|current| current.state) {
                Some(ReleaseState::Draft) => model.update(&txn).await,
                Some(ReleaseState::Published) => return Err(already_published(&draft.tag)),
                None => return Err(not_found(&draft.tag)),
            }
        }
        None => model.insert(&txn).await,
    };
    let written = written.map_err(|err| match err.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => exists(&fields.tag),
        _ => err.into(),
    })?;
    if publish {
        #[cfg(test)]
        hooks::after(path, hooks::Step::Row).await?;
        release_pins::store(&txn, &written.id, planned.as_ref()).await?;
    }
    txn.commit().await?;
    if publish {
        // It is the latest version of the wiki now.
        state.live.touch(path.as_str()).await;
    }
    view(state, Some(caller), path, row, written).await
}

/// Test hooks of publishing.
#[cfg(test)]
pub mod hooks {
    use std::collections::HashMap;
    use std::sync::LazyLock;

    use futures::future::BoxFuture;

    use crate::server::error::ApiResult;
    use crate::server::storage::ProjectPath;

    /// What publishing has just written.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Step {
        Archive,
        Tag,
        /// The bookmark or the pinned commit of the wiki.
        Wiki,
        /// The release row, whose transaction is still open.
        Row,
    }

    pub type After = Box<dyn FnMut(Step) -> BoxFuture<'static, ApiResult<()>> + Send>;

    /// Runs after each step of publishing a release of the project at the key's path, or of
    /// setting its wiki version, e.g. to push in between, or to fail there.
    pub static AFTER: LazyLock<parking_lot::Mutex<HashMap<String, After>>> =
        LazyLock::new(Default::default);

    pub(super) async fn after(path: &ProjectPath, step: Step) -> ApiResult<()> {
        let future = AFTER.lock().get_mut(path.as_str()).map(|hook| hook(step));
        match future {
            Some(future) => future.await,
            None => Ok(()),
        }
    }
}

struct Published {
    commit: CommitId,
    change: jj_lib::backend::ChangeId,
    archive_sha256: String,
    archive_size: i64,
    artifacts: Vec<PinnedArtifact>,
    sboms: Option<ReleaseSboms>,
    has_flake: bool,
}

/// Steps 2 to 7 of publishing at `now` (see the module documentation).
async fn publish_tag(
    state: &AppState,
    path: &ProjectPath,
    fields: &Fields,
    now: DateTime<Utc>,
) -> ApiResult<Published> {
    let snapshot = state.registry.snapshot(path).await?;
    let commit = snapshot.resolve(&fields.revision).await?;
    let info = snapshot.commit(&commit).await?;
    if info.parents.is_empty() {
        return Err(ApiError::conflict(
            "bad_release_commit",
            format!(
                "{} names the root commit, which can't be released",
                fields.revision
            ),
        ));
    }
    if info.conflicted {
        return Err(ApiError::conflict(
            "release_conflicted",
            format!("{} has conflicts", fields.revision),
        ));
    }
    let current = snapshot
        .refs()
        .tags
        .into_iter()
        .find(|tag| tag.name == fields.tag);
    let create = match current {
        None => true,
        Some(tag) if tag.target.as_normal() == Some(&commit) => false,
        Some(_) => {
            return Err(ApiError::conflict(
                "tag_exists",
                format!(
                    "tag {0} points at another commit; to release that one, set the revision to {0}",
                    fields.tag
                ),
            ));
        }
    };
    let name = archive_name(path, &fields.tag);
    let prefix = name.strip_suffix(".tar.gz").unwrap_or(&name);
    let archive = snapshot.archive(&commit, prefix).await?;
    let project = snapshot.project().clone();
    // Only builds recorded for this exact commit may attach; a selection without one blocks
    // publishing rather than silently becoming a source-only release.
    let artifacts = pin_artifacts(&project.storage, project.id, &commit, &fields.packages).await?;
    let sboms = if artifacts.is_empty() {
        None
    } else {
        let subject = release_sbom::Subject {
            origin: &state.auth_runtime.origin,
            path,
            tag: &fields.tag,
            commit: &commit.hex(),
            created: now,
        };
        Some(store_sboms(state, &project, subject, &artifacts).await?)
    };
    let archive_sha256 = project
        .storage
        .put_archive(project.id, &archive.bytes)
        .await?;
    #[cfg(test)]
    hooks::after(path, hooks::Step::Archive).await?;
    let id = Bytes::copy_from_slice(commit.as_bytes());
    let updates = if create {
        vec![(
            pb::RefKind::Tag,
            pb::RefUpdate {
                name: fields.tag.clone(),
                expected: None,
                new_target: Some(pb::RefTarget::normal(id.clone())),
                force: false,
            },
        )]
    } else {
        Vec::new()
    };
    let description = format!("release {}", fields.tag);
    publish_server(state, &project, updates, vec![id], Vec::new(), description).await?;
    #[cfg(test)]
    hooks::after(path, hooks::Step::Tag).await?;
    Ok(Published {
        commit,
        change: info.change_id,
        archive_sha256,
        archive_size: saturating_i64(archive.bytes.len()),
        artifacts,
        sboms,
        has_flake: archive.has_flake,
    })
}

/// `GET releases/{tag}/{file}`: the bytes of a published release's archive.
pub async fn download(
    state: &AppState,
    path: &ProjectPath,
    tag: &str,
    file: &str,
) -> ApiResult<Response> {
    let row = project_row(state, path).await?;
    let found = find(state, &row, tag)
        .await?
        .filter(|found| found.state == ReleaseState::Published)
        .ok_or_else(|| not_found(tag))?;
    let project = state.registry.get(path).await?;
    let source = archive_name(path, tag);
    let attest_name = release_sbom::attestation_filename(path, tag);
    let sbom = SbomFormat::ALL
        .into_iter()
        .find(|format| format.filename(path, tag) == file);
    let missing = || ApiError::not_found("not_found", format!("release {tag} has no file {file}"));
    // Later rebuilds of the packages change the attestation; everything else is fixed.
    let mut cache = IMMUTABLE_PRIVATE;
    let (mut response, content_type, etag, size) = if file == source {
        let sha256 = found.archive_sha256.as_deref().ok_or_else(missing)?;
        let bytes = project
            .storage
            .read_archive(project.id, sha256)
            .await?
            .ok_or_else(missing)?;
        (
            stored_response(bytes),
            "application/gzip",
            sha256.to_owned(),
            found.archive_size,
        )
    } else if let Some(format) = sbom {
        let sboms = sboms_of(&found);
        let stored = sboms
            .as_ref()
            .and_then(|sboms| sboms.file(format))
            .ok_or_else(missing)?;
        let bytes = project
            .storage
            .read_archive(project.id, &stored.sha256)
            .await?
            .ok_or_else(missing)?;
        (
            stored_response(bytes),
            format.content_type(),
            stored.sha256.clone(),
            Some(stored.size),
        )
    } else if file == attest_name {
        let commit = found.commit_id.as_deref().ok_or_else(missing)?;
        let rows = release_sbom::repro_rows(&state.db, &row.id, commit).await?;
        let proven: Vec<ProvenArtifact> = artifacts_of(&found)
            .iter()
            .filter_map(|artifact| {
                Some(ProvenArtifact {
                    proof: artifact.proof(&rows)?,
                    file: artifact.download().name,
                    sha256: artifact.nar_sha256.clone(),
                    store_path: artifact.store_path.clone(),
                })
            })
            .collect();
        if proven.is_empty() {
            return Err(missing());
        }
        state.signer.ensure_current(&state.db).await?;
        let envelope = release_sbom::sign_attestation(&state.signer, path, tag, commit, &proven)
            .map_err(ApiError::internal)?;
        let bytes = serde_json::to_vec_pretty(&envelope).map_err(ApiError::internal)?;
        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes));
        let len = saturating_i64(bytes.len());
        cache = "private, no-cache";
        (bytes.into_response(), "application/json", digest, Some(len))
    } else {
        let artifact = artifacts_of(&found)
            .into_iter()
            .find(|artifact| artifact.download().name == file)
            .ok_or_else(missing)?;
        let read = project
            .storage
            .read_nar(project.id, &artifact.nar_hash, None);
        let Some(bytes) = read.await? else {
            return Err(gone(state, &row.id, &artifact).await?);
        };
        (
            stored_response(bytes),
            "application/x-nix-nar",
            artifact.nar_sha256,
            Some(artifact.size),
        )
    };
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    if let Some(size) = size {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    }
    if let Some(value) = attachment(file) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    if let Ok(value) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        headers.insert(header::ETAG, value);
    }
    Ok(response)
}

#[treat::rpc]
pub async fn project_releases(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    search: String,
    offset: i64,
) -> ApiResult<ReleaseList> {
    // Each search is a page of its own.
    if !search.trim().is_empty() && visitor.user().is_none() {
        visitor.fail_page();
        return Err(access::sign_in_required());
    }
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    let query = ReleaseQuery {
        search,
        offset,
        limit: PAGE_SIZE,
        compare_first: true,
    };
    visitors::within(&permit, list(state, visitor.user(), &path, query)).await
}

/// The newest published release, without `closure_diff`.
#[treat::rpc]
pub async fn latest_release(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
) -> ApiResult<Option<ReleaseView>> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    let row = project_row(state, &path).await?;
    let newest = published(&row).one(&state.db).await?;
    let Some(newest) = newest else {
        return Ok(None);
    };
    let known = published_commits(&state.db, &row).await?;
    let views = async {
        let snapshot = state.registry.snapshot(&path).await?;
        published_views(state, &row, &snapshot, &[newest], &known).await
    };
    let views: Vec<ReleaseView> = visitors::within(&permit, views).await?;
    Ok(views.into_iter().next())
}

/// The release `tag` of the project at `path`, or `None` when it has none (or it is a draft and
/// the viewer doesn't maintain the project).
#[treat::rpc]
pub async fn project_release(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    tag: String,
) -> ApiResult<Option<ReleaseView>> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    match visitors::within(&permit, detail(state, visitor.user(), &path, &tag)).await {
        Ok(view) => Ok(Some(view)),
        Err(err) if err.code == "release_not_found" => Ok(None),
        Err(err) => Err(err),
    }
}

/// The packages a trunk build of `revision`'s commit recorded, ready to pin: the choices a
/// release form offers. Empty when the revision names no commit or has no build.
#[treat::rpc(browser)]
pub async fn release_builds(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    revision: String,
) -> ApiResult<Vec<ReleaseBuild>> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    maintained(state, signed_in.user(), &path).await?;
    let project = state.registry.get(&path).await?;
    let snapshot = state.registry.snapshot(&path).await?;
    let Ok(commit) = snapshot.resolve(&revision).await else {
        return Ok(Vec::new());
    };
    let builds = project
        .storage
        .read_builds(project.id, &commit.hex())
        .await?;
    Ok(builds
        .into_iter()
        .map(|build| ReleaseBuild {
            attr: build.attr,
            system: build.system,
            ready: true,
            size: Some(build.nar_size),
            sha256: Some(build.nar_hash),
        })
        .collect())
}

/// The bookmarks of the project's wiki that a release can show, for the maintainers' forms; `None`
/// without a wiki, or for a viewer who doesn't maintain the project.
#[treat::rpc]
pub async fn release_wiki_bookmarks(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
) -> ApiResult<Option<Vec<String>>> {
    let (path, _permit) = visitors::page_read(state, &visitor, &path).await?;
    let row = project_row(state, &path).await?;
    if !maintains(&state.db, &row.id, visitor.user()).await? {
        return Ok(None);
    }
    match subprojects::wiki(&state.db, &row).await? {
        Some(wiki) => release_pins::choices(state, &wiki).await.map(Some),
        None => Ok(None),
    }
}

/// What a release would show of the wiki.
#[treat::schema]
pub struct WikiPreview {
    /// `None` for a fixed change.
    pub bookmark: Option<String>,
    /// The wiki doesn't have the bookmark yet, so publishing creates it at `commit`.
    pub creates: bool,
    pub commit: CommitSummary,
    /// Nobody may have reviewed `commit`, as in [`ReleaseView::wiki_unreviewed`].
    pub unreviewed: bool,
    /// The release shows this fixed change at another commit than the change has now. `commit` is
    /// one of the two.
    pub rewritten: Option<RewrittenChange>,
}

/// The two commits of a fixed change that was rewritten after a release got it.
#[treat::schema]
pub struct RewrittenChange {
    /// What the release shows. It stays when the version names the change.
    pub pinned: CommitSummary,
    /// What the change has now. It replaces `pinned` when the version names it by its ID.
    pub current: CommitSummary,
}

/// What the release `tag` would show with the version `wiki`: `None` for nothing. It fails if the
/// version can't be pinned.
#[treat::rpc(browser)]
pub async fn preview_release_wiki(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    tag: String,
    wiki: WikiVersion,
) -> ApiResult<Option<WikiPreview>> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let row = maintained(state, signed_in.user(), &path).await?;
    let tag = tag.trim();
    if wiki.kind == WikiVersionKind::Tag && !valid_tag(tag) {
        return Err(bad_tag(tag));
    }
    let published = find(state, &row, tag)
        .await?
        .filter(|found| found.state == ReleaseState::Published);
    let planned = release_pins::plan(state, &row, tag, &wiki, published.as_ref()).await?;
    Ok(planned.map(|planned| WikiPreview {
        bookmark: planned.bookmark,
        creates: planned.creates,
        commit: CommitSummary::from(&planned.commit),
        unreviewed: planned.unreviewed,
        rewritten: planned.rewritten.map(|commits| RewrittenChange {
            pinned: CommitSummary::from(&commits.pinned),
            current: CommitSummary::from(&commits.current),
        }),
    }))
}

/// The form that sets the version of the wiki that the published release `tag` shows.
#[treat::schema]
pub struct ReleaseWikiForm {
    pub path: String,
    pub tag: String,
    pub wiki: WikiVersion,
}

#[treat::rpc(browser)]
pub async fn save_release_wiki(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<ReleaseWikiForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let path = access::project_path(state, &signed_in.user().id, &form.path).await?;
    let patch = ReleasePatch {
        wiki: Some(form.wiki),
        ..Default::default()
    };
    update(state, signed_in.user(), &path, &form.tag, patch)
        .await
        .map_err(|err| wiki_error(err, treat::field!(ReleaseWikiForm.wiki.name)))?;
    Ok(())
}

/// The release form: a new release or the draft `draft` (its tag), saved as a draft or, with
/// `publish`, published. The checks repeat [`MAX_TITLE_CHARS`], [`MAX_NOTES_CHARS`], and
/// [`MAX_PACKAGES`].
#[treat::schema]
pub struct ReleaseForm {
    pub path: String,
    pub draft: Option<String>,
    #[check(non_empty, max_length(255))]
    pub tag: String,
    pub revision: String,
    #[check(non_empty, max_chars(200))]
    pub title: String,
    #[check(max_chars(50000))]
    pub notes: String,
    #[check(max_items(64))]
    pub packages: Vec<ReleasePackage>,
    pub wiki: WikiVersion,
    pub publish: bool,
}

/// Saves the release form, and opens the release once published, else the release list.
#[treat::rpc(browser)]
pub async fn save_release(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<ReleaseForm>,
) -> ActionResult<()> {
    let caller = signed_in.user();
    let form = form.into_inner();
    let path = access::project_path(state, &signed_in.user().id, &form.path).await?;
    let row = writable(state, caller, &path).await?;
    let draft = match &form.draft {
        Some(tag) => Some(
            find(state, &row, tag)
                .await?
                .ok_or_else(|| not_found(tag))?,
        ),
        None => None,
    };
    let fields = Fields {
        tag: form.tag,
        revision: form.revision,
        title: form.title,
        notes: form.notes,
        packages: form.packages,
        wiki: form.wiki,
    }
    .check()?;
    let saved = save(state, caller, &path, &row, draft, fields, form.publish)
        .await
        .map_err(|err| wiki_error(err, treat::field!(ReleaseForm.wiki.name)))?;
    let (owner, project) = (path.owner(), path.name());
    let href = if form.publish {
        treat::href!(
            "/[owner]/[project]/releases/[...tag]",
            owner = owner,
            project = project,
            // As `releaseHref` in `src/lib/project-route.ts`.
            tag = match saved.tag.as_str() {
                "new" => "tag:new",
                tag => tag,
            }
            .split('/')
        )
    } else {
        treat::href!(
            "/[owner]/[project]/releases",
            owner = owner,
            project = project
        )
    }?;
    Err(treat::redirect_local(href).into())
}

#[treat::rpc(browser)]
pub async fn delete_release_draft(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    tag: String,
) -> ApiResult<()> {
    delete(
        state,
        signed_in.user(),
        &access::project_path(state, &signed_in.user().id, &path).await?,
        &tag,
    )
    .await
}
