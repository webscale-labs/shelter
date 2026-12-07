//! Releases: a tag of a project with a title, Markdown notes, and downloads.
//!
//! A maintainer ([`can_maintain`]) writes a release as a draft or publishes it. A draft keeps the
//! revision as typed (`trunk()`) and nothing else happens. Publishing a release, from the form or
//! a draft:
//!
//! 1. resolves the revision to one commit: not the root commit (`409 bad_release_commit`), not
//!    conflicted (`409 release_conflicted`);
//! 2. checks the tag: absent, or already at that commit (it is adopted as it is); a tag at
//!    another commit or conflicted is `409 tag_exists`;
//! 3. builds the source archive of the commit ([`Snapshot::archive`]: `{name}-{version}.tar.gz`
//!    with every path under `{name}-{version}/`, where `name` is the project's name and
//!    `version` the tag without a `v` before a digit) and stores it for as long as the project
//!    lives ([`Storage::put_archive`](crate::server::storage::Storage::put_archive));
//! 4. creates the tag at the commit and pins the commit, in one server operation, so neither a
//!    later tag move nor `prune` takes the release's commit away;
//! 5. records the release as published, with the commit and the archive's SHA-256 and size.
//!
//! A published release doesn't change any more. Only drafts can be edited or deleted
//! (`409 release_published`). Tags are unique per project among releases, drafts included
//! (`409 release_exists`). Every signed-in user and API caller may read published releases and
//! download their archives; drafts are listed to maintainers only.
//!
//! Downloads are the source archive only: Shelter has no CI to build a flake's packages, and no
//! release key to sign them with.
//!
//! The REST API ([`crate::server::rest`]) serves:
//!
//! | Request | Answer |
//! | --- | --- |
//! | `GET releases` | [`ReleaseList`] |
//! | `GET releases/{tag}` | [`ReleaseView`]; `404 release_not_found` |
//! | `GET releases/{tag}/{file}` | the archive's bytes |
//! | `POST releases` [`ReleaseBody`] | `201`, the new draft or published release |
//! | `PATCH releases/{tag}` [`ReleasePatch`] | edits, and with `publish`, publishes the draft |
//! | `DELETE releases/{tag}` | `204`, deletes the draft |

use bytes::Bytes;
use chrono::{DateTime, Utc};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, DbErr, EntityTrait as _, PaginatorTrait as _,
    QueryFilter as _, QueryOrder as _, QuerySelect as _, Set, SqlErr,
};
use serde::Deserialize;
use shelter_proto::http::is_valid_ref_name;
use shelter_proto::pb;
use treat::axum::http::{HeaderValue, StatusCode, header};
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::compare;
use crate::server::entities::{project, release, user};
use crate::server::enums::ReleaseState;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::proposals::service::{publish_server, usernames};
use crate::server::reads::{self, CommitSummary, project_path};
use crate::server::repo::snapshot::{CommitInfo, Snapshot};
use crate::server::storage::{ProjectId as StorageProjectId, ProjectPath};
use crate::server::typeid::ReleaseId;

/// Most published releases a list holds, newest first.
pub const MAX_RELEASES: u64 = 100;

/// Most changes counted between two releases.
pub const MAX_COUNTED_CHANGES: usize = 1000;

/// Longest release title, in characters.
pub const MAX_TITLE_CHARS: usize = 200;

/// Longest release notes, in characters.
pub const MAX_NOTES_CHARS: usize = 50_000;

/// A project's releases.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseList {
    /// Published releases, newest first, at most [`MAX_RELEASES`].
    pub releases: Vec<ReleaseView>,
    /// All published releases.
    pub total: i64,
    /// Drafts, most recently edited first; only for maintainers.
    pub drafts: Vec<ReleaseView>,
    /// The caller may write releases.
    pub can_maintain: bool,
}

/// A release, published or a draft.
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
    /// Username of who created the draft or published the release.
    pub author: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub published_at: Option<DateTime<Utc>>,
    /// The tagged commit of a published release; `None` for a draft, or a commit the server
    /// can't read.
    pub commit: Option<CommitSummary>,
    /// Username of the commit's verified signer (registered signing keys).
    pub signer: Option<String>,
    /// The published release before this one.
    pub previous: Option<PreviousRelease>,
    pub downloads: Vec<ReleaseDownload>,
    /// The packages a draft selects, each with whether a build at its revision is ready; empty
    /// for a published release (its `downloads` carry the pinned artifacts).
    pub builds: Vec<ReleaseBuild>,
    /// The source archive is a flake (its root has a `flake.nix`), so `nix` can install from it.
    pub has_flake: bool,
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

/// The body of `POST releases`.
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
    /// Publish now instead of saving a draft.
    #[serde(default)]
    pub publish: bool,
}

/// The body of `PATCH releases/{tag}`: the fields to change, and whether to publish.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasePatch {
    pub tag: Option<String>,
    pub revision: Option<String>,
    pub title: Option<String>,
    pub notes: Option<String>,
    /// Replaces the draft's package selection.
    pub packages: Option<Vec<ReleasePackage>>,
    #[serde(default)]
    pub publish: bool,
}

/// What a draft or a release to publish holds, checked.
struct Fields {
    tag: String,
    revision: String,
    title: String,
    notes: String,
    packages: Vec<ReleasePackage>,
}

impl Fields {
    fn new(
        tag: &str,
        revision: &str,
        title: &str,
        notes: &str,
        packages: Vec<ReleasePackage>,
    ) -> ApiResult<Self> {
        let tag = tag.trim();
        if !is_valid_ref_name(tag) {
            return Err(ApiError::bad_request(
                "bad_tag",
                format!("{tag:?} is not a valid tag name"),
            ));
        }
        let title = title.trim();
        if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
            return Err(ApiError::bad_request(
                "bad_title",
                format!("a release title has 1 to {MAX_TITLE_CHARS} characters"),
            ));
        }
        if notes.chars().count() > MAX_NOTES_CHARS {
            return Err(ApiError::bad_request(
                "bad_notes",
                format!("release notes have at most {MAX_NOTES_CHARS} characters"),
            ));
        }
        let revision = match revision.trim() {
            "" => "trunk()",
            revision => revision,
        };
        let packages = check_packages(packages)?;
        Ok(Self {
            tag: tag.to_owned(),
            revision: revision.to_owned(),
            title: title.to_owned(),
            notes: notes.trim_end().to_owned(),
            packages,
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
    let mut seen = std::collections::HashSet::new();
    let mut checked = Vec::with_capacity(packages.len());
    for package in packages {
        let attr = package.attr.trim();
        let system = package.system.trim();
        if !valid_attr(attr) || !valid_system(system) {
            return Err(ApiError::bad_request(
                "bad_package",
                format!("{attr:?} of {system:?} is not a package attribute and system"),
            ));
        }
        if !seen.insert((attr.to_owned(), system.to_owned())) {
            continue;
        }
        checked.push(ReleasePackage {
            attr: attr.to_owned(),
            system: system.to_owned(),
        });
    }
    checked.sort_by(|a, b| (&a.system, &a.attr).cmp(&(&b.system, &b.attr)));
    Ok(checked)
}

/// A flake package attribute chain: non-empty `.`-separated Nix identifiers.
fn valid_attr(attr: &str) -> bool {
    !attr.is_empty()
        && attr.len() <= 256
        && attr.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_'".contains(&b))
        })
}

/// A Nix system: `<cpu>-<os>`, such as `x86_64-linux`.
fn valid_system(system: &str) -> bool {
    !system.is_empty()
        && system.len() <= 64
        && system
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.'".contains(&b))
}

fn db_err(err: DbErr) -> ApiError {
    ApiError::internal(format!("database error: {err}"))
}

fn not_found(tag: &str) -> ApiError {
    ApiError::not_found("release_not_found", format!("no release {tag}"))
}

fn int(n: impl TryInto<i64>) -> i64 {
    n.try_into().unwrap_or(i64::MAX)
}

/// The `projects` row of `path`.
async fn project_row(state: &AppState, path: &ProjectPath) -> ApiResult<project::Model> {
    project::Entity::find()
        .filter(project::Column::Path.eq(path.as_str()))
        .one(&state.db)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            ApiError::not_found("project_not_found", format!("project {path} not found"))
        })
}

/// The project row of `path`, if `caller` maintains it; else `403 forbidden`.
async fn maintained(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
) -> ApiResult<project::Model> {
    let row = project_row(state, path).await?;
    if !can_maintain(&state.db, &row.id, caller)
        .await
        .map_err(db_err)?
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("only maintainers of {path} write its releases"),
        ));
    }
    Ok(row)
}

/// The release `tag` of the project `row`.
async fn find(
    state: &AppState,
    row: &project::Model,
    tag: &str,
) -> ApiResult<Option<release::Model>> {
    release::Entity::find()
        .filter(release::Column::ProjectId.eq(row.id.clone()))
        .filter(release::Column::Tag.eq(tag))
        .one(&state.db)
        .await
        .map_err(db_err)
}

/// The file name of the source archive of release `tag` of the project at `path`:
/// `{name}-{version}.tar.gz`.
pub fn archive_name(path: &ProjectPath, tag: &str) -> String {
    let name = path.as_str().rsplit('/').next().unwrap_or_default();
    let version = match tag.strip_prefix('v') {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest,
        _ => tag,
    };
    format!("{name}-{}.tar.gz", version.replace('/', "-"))
}

/// The releases of the project at `path`, as `caller` may see them.
pub async fn list(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
) -> ApiResult<ReleaseList> {
    let row = project_row(state, path).await?;
    let maintainer = can_maintain(&state.db, &row.id, caller)
        .await
        .map_err(db_err)?;
    let published = release::Entity::find()
        .filter(release::Column::ProjectId.eq(row.id.clone()))
        .filter(release::Column::State.eq(ReleaseState::Published));
    let total = published.clone().count(&state.db).await.map_err(db_err)?;
    // One more than shown: the previous release of the last one shown.
    let rows = published
        .order_by_desc(release::Column::PublishedAt)
        .order_by_desc(release::Column::Id)
        .limit(MAX_RELEASES + 1)
        .all(&state.db)
        .await
        .map_err(db_err)?;
    let releases = if rows.is_empty() {
        Vec::new()
    } else {
        let snapshot = state.registry.snapshot(path, None).await?;
        published_views(state, &snapshot, &rows, MAX_RELEASES as usize).await?
    };
    let drafts = if maintainer {
        let rows = release::Entity::find()
            .filter(release::Column::ProjectId.eq(row.id.clone()))
            .filter(release::Column::State.eq(ReleaseState::Draft))
            .order_by_desc(release::Column::UpdatedAt)
            .all(&state.db)
            .await
            .map_err(db_err)?;
        draft_views(state, path, rows).await?
    } else {
        Vec::new()
    };
    Ok(ReleaseList {
        releases,
        total: int(total),
        drafts,
        can_maintain: maintainer,
    })
}

/// The release `tag` of the project at `path`; a draft only for a maintainer.
pub async fn detail(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    tag: &str,
) -> ApiResult<ReleaseView> {
    let row = project_row(state, path).await?;
    let found = find(state, &row, tag)
        .await?
        .ok_or_else(|| not_found(tag))?;
    view(state, caller, path, &row, found).await
}

/// The view of the release `found` of the project `row`, for `caller`.
async fn view(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    row: &project::Model,
    found: release::Model,
) -> ApiResult<ReleaseView> {
    if found.state == ReleaseState::Draft {
        if !can_maintain(&state.db, &row.id, caller)
            .await
            .map_err(db_err)?
        {
            return Err(not_found(&found.tag));
        }
        let tag = found.tag.clone();
        return draft_views(state, path, vec![found])
            .await?
            .pop()
            .ok_or_else(|| not_found(&tag));
    }
    let previous = release::Entity::find()
        .filter(release::Column::ProjectId.eq(row.id.clone()))
        .filter(release::Column::State.eq(ReleaseState::Published))
        .filter(release::Column::PublishedAt.lt(found.published_at))
        .order_by_desc(release::Column::PublishedAt)
        .order_by_desc(release::Column::Id)
        .one(&state.db)
        .await
        .map_err(db_err)?;
    let tag = found.tag.clone();
    let rows: Vec<release::Model> = std::iter::once(found).chain(previous).collect();
    let snapshot = state.registry.snapshot(path, None).await?;
    published_views(state, &snapshot, &rows, 1)
        .await?
        .pop()
        .ok_or_else(|| not_found(&tag))
}

/// The views of the first `shown` of the published releases `rows` (newest first), each with the
/// row after it as its previous release.
async fn published_views(
    state: &AppState,
    snapshot: &Snapshot,
    rows: &[release::Model],
    shown: usize,
) -> ApiResult<Vec<ReleaseView>> {
    let commit_id =
        |row: &release::Model| row.commit_id.as_deref().and_then(CommitId::try_from_hex);
    let mut infos: Vec<Option<CommitInfo>> = Vec::with_capacity(rows.len());
    for row in rows.iter().take(shown) {
        infos.push(match commit_id(row) {
            Some(id) => snapshot.commit(&id).await.ok(),
            None => None,
        });
    }
    let known: Vec<&CommitInfo> = infos.iter().flatten().collect();
    let mut signers = compare::signers(state, snapshot, &known).await?.into_iter();
    let names = usernames(state, rows.iter().filter_map(|row| row.author_id.clone())).await?;
    let path = snapshot.project().key.clone();
    let mut views = Vec::with_capacity(infos.len());
    for (at, (row, info)) in rows.iter().zip(infos).enumerate() {
        let signer = if info.is_some() {
            signers.next().flatten()
        } else {
            None
        };
        let previous = match (rows.get(at + 1), commit_id(row)) {
            (Some(older), Some(this)) => {
                let older_id = older.commit_id.clone().unwrap_or_default();
                let revset = format!("commit_id({older_id})..commit_id({})", this.hex());
                let counted = snapshot.count(&revset, MAX_COUNTED_CHANGES).await.ok();
                Some(PreviousRelease {
                    tag: older.tag.clone(),
                    commit_id: older_id,
                    changes: counted.map(|(count, _)| int(count)),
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
            }],
            _ => Vec::new(),
        };
        downloads.extend(
            artifacts_of(row)
                .into_iter()
                .map(|artifact| artifact.download(&row.tag)),
        );
        views.push(ReleaseView {
            commit: info.as_ref().map(CommitSummary::from),
            signer,
            previous,
            downloads,
            ..base_view(row, &names)
        });
    }
    Ok(views)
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
    let snapshot = state.registry.snapshot(path, None).await.ok();
    let project = state.registry.get(path).await.ok();
    let mut views = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut view = base_view(row, &names);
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
    let commit = match snapshot {
        Some(snapshot) => snapshot.resolve(&row.revision).await.ok(),
        None => None,
    };
    let builds = match (&commit, project) {
        (Some(commit), Some(project)) => project
            .storage
            .read_builds(project.id, &commit.hex())
            .await
            .unwrap_or_default(),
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
fn base_view(
    row: &release::Model,
    names: &std::collections::HashMap<crate::server::typeid::UserId, String>,
) -> ReleaseView {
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
    /// The download row of this artifact: bytes are the NAR of the output, named
    /// `<attr>-<system>.nar` (sanitized to a safe file name).
    fn download(&self, tag: &str) -> ReleaseDownload {
        let _ = tag;
        ReleaseDownload {
            label: self.attr.clone(),
            name: format!("{}.nar", artifact_file(&self.attr, &self.system)),
            system: self.system.clone(),
            size: self.size,
            sha256: self.nar_sha256.clone(),
            store_path: Some(self.store_path.clone()),
        }
    }
}

/// The file name (without extension) of a package download: `<attr>-<system>`, with anything
/// outside `[A-Za-z0-9._-]` replaced by `_` so it is a safe `Content-Disposition` file name.
fn artifact_file(attr: &str, system: &str) -> String {
    let clean = |text: &str| -> String {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    format!("{}-{}", clean(attr), clean(system))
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

/// The `packages` JSON of a selection; empty selection gives `[]`.
fn json_packages(packages: &[ReleasePackage]) -> sea_orm::entity::prelude::Json {
    serde_json::to_value(packages).unwrap_or_else(|_| serde_json::Value::Array(Vec::new()))
}

/// The `artifacts` JSON of a pinned manifest.
fn json_artifacts(artifacts: &[PinnedArtifact]) -> sea_orm::entity::prelude::Json {
    serde_json::to_value(artifacts).unwrap_or_else(|_| serde_json::Value::Array(Vec::new()))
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

/// Creates release `body.tag` as a draft, or publishes it with `body.publish`.
pub async fn create(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    body: ReleaseBody,
) -> ApiResult<ReleaseView> {
    let row = maintained(state, caller, path).await?;
    let fields = Fields::new(
        &body.tag,
        &body.revision,
        &body.title,
        &body.notes,
        body.packages,
    )?;
    save(state, caller, path, &row, None, fields, body.publish).await
}

/// Edits the draft `tag` with `patch`, and publishes it with `patch.publish`.
pub async fn update(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    tag: &str,
    patch: ReleasePatch,
) -> ApiResult<ReleaseView> {
    let row = maintained(state, caller, path).await?;
    let draft = find(state, &row, tag)
        .await?
        .ok_or_else(|| not_found(tag))?;
    let packages = patch.packages.unwrap_or_else(|| parse_packages(&draft));
    let fields = Fields::new(
        patch.tag.as_deref().unwrap_or(&draft.tag),
        patch.revision.as_deref().unwrap_or(&draft.revision),
        patch.title.as_deref().unwrap_or(&draft.title),
        patch.notes.as_deref().unwrap_or(&draft.notes),
        packages,
    )?;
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

/// Deletes the draft `tag`.
pub async fn delete(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    tag: &str,
) -> ApiResult<()> {
    let row = maintained(state, caller, path).await?;
    let draft = find(state, &row, tag)
        .await?
        .ok_or_else(|| not_found(tag))?;
    if draft.state != ReleaseState::Draft {
        return Err(published(tag));
    }
    release::Entity::delete_by_id(draft.id)
        .exec(&state.db)
        .await
        .map_err(db_err)?;
    Ok(())
}

fn published(tag: &str) -> ApiError {
    ApiError::conflict(
        "release_published",
        format!("release {tag} is published already"),
    )
}

fn exists(tag: &str) -> ApiError {
    ApiError::conflict(
        "release_exists",
        format!("the project has a release {tag} already"),
    )
}

/// Writes `fields` as the draft `draft` (a new one for `None`), or publishes them.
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
        return Err(published(&draft.tag));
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
    model.packages = Set(Some(json_packages(&fields.packages)));
    model.author_id = Set(Some(caller.id.clone()));
    model.updated_at = Set(now);
    if publish {
        let published = publish_tag(state, path, &fields).await?;
        model.state = Set(ReleaseState::Published);
        model.commit_id = Set(Some(published.commit.hex()));
        model.change_id = Set(Some(published.change.reverse_hex()));
        model.archive_sha256 = Set(Some(published.archive_sha256));
        model.archive_size = Set(Some(published.archive_size));
        model.artifacts = Set(Some(json_artifacts(&published.artifacts)));
        model.has_flake = Set(published.has_flake);
        model.published_at = Set(Some(now));
    }
    let written = match draft {
        Some(_) => model.update(&state.db).await,
        None => model.insert(&state.db).await,
    };
    let written = written.map_err(|err| match err.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => exists(&fields.tag),
        _ => db_err(err),
    })?;
    view(state, caller, path, row, written).await
}

/// What publishing wrote.
struct Published {
    commit: CommitId,
    change: jj_lib::backend::ChangeId,
    archive_sha256: String,
    archive_size: i64,
    artifacts: Vec<PinnedArtifact>,
    has_flake: bool,
}

/// Steps 1–4 of publishing (see the module documentation).
async fn publish_tag(
    state: &AppState,
    path: &ProjectPath,
    fields: &Fields,
) -> ApiResult<Published> {
    let snapshot = state.registry.snapshot(path, None).await?;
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
                format!("tag {} points at another commit", fields.tag),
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
    let archive_sha256 = project
        .storage
        .put_archive(project.id, &archive.bytes)
        .await?;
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
    Ok(Published {
        commit,
        change: info.change_id,
        archive_sha256,
        archive_size: int(archive.bytes.len()),
        artifacts,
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
    let missing = || ApiError::not_found("not_found", format!("release {tag} has no file {file}"));
    // The source archive, or a pinned package artifact (its NAR bytes).
    let (mut response, content_type, etag, size) = if file == source {
        let sha256 = found.archive_sha256.as_deref().ok_or_else(missing)?;
        let bytes = project
            .storage
            .read_archive(project.id, sha256)
            .await?
            .ok_or_else(missing)?;
        (
            bytes.into_body().into_response(),
            "application/gzip",
            sha256.to_owned(),
            found.archive_size,
        )
    } else {
        let artifact = artifacts_of(&found)
            .into_iter()
            .find(|artifact| artifact.download(tag).name == file)
            .ok_or_else(missing)?;
        let bytes = project
            .storage
            .read_nar(project.id, &artifact.nar_hash, None)
            .await?
            .ok_or_else(missing)?;
        (
            bytes.into_body().into_response(),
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
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    if let Some(size) = size
        && let Ok(value) = HeaderValue::from_str(&size.to_string())
    {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    let disposition = format!(
        "attachment; filename=\"{}\"",
        file.replace(['"', '\\'], "_")
    );
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    if let Ok(value) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        headers.insert(header::ETAG, value);
    }
    Ok(response)
}

/// The Treat error of a release call, with kebab-case codes.
fn rpc_error(err: ApiError) -> treat::Error {
    const CODES: [(&str, treat::ErrorCode); 10] = [
        (
            "archive_too_large",
            treat::ErrorCode::new("archive-too-large"),
        ),
        ("bad_notes", treat::ErrorCode::new("bad-notes")),
        (
            "bad_release_commit",
            treat::ErrorCode::new("bad-release-commit"),
        ),
        ("bad_tag", treat::ErrorCode::new("bad-tag")),
        ("bad_title", treat::ErrorCode::new("bad-title")),
        ("forbidden", treat::ErrorCode::new("forbidden")),
        (
            "release_conflicted",
            treat::ErrorCode::new("release-conflicted"),
        ),
        ("release_exists", treat::ErrorCode::new("release-exists")),
        (
            "release_published",
            treat::ErrorCode::new("release-published"),
        ),
        ("tag_exists", treat::ErrorCode::new("tag-exists")),
    ];
    let code = CODES
        .iter()
        .find(|(code, _)| *code == err.code)
        .map(|(_, code)| *code);
    let error = reads::rpc_error(err);
    match code {
        Some(code) => error.with_code(code),
        None => error,
    }
}

/// The releases of the project at `path`: the published ones newest first, and the drafts for a
/// maintainer.
#[treat::rpc]
pub async fn project_releases(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
) -> treat::Result<ReleaseList> {
    async { list(state, signed_in.0.0.user(), &project_path(&path)?).await }
        .await
        .map_err(rpc_error)
}

/// The newest published release of the project at `path`, if it has one.
#[treat::rpc]
pub async fn latest_release(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<ReleaseView>> {
    async {
        let path = project_path(&path)?;
        let row = project_row(state, &path).await?;
        let newest = release::Entity::find()
            .filter(release::Column::ProjectId.eq(row.id.clone()))
            .filter(release::Column::State.eq(ReleaseState::Published))
            .order_by_desc(release::Column::PublishedAt)
            .order_by_desc(release::Column::Id)
            .one(&state.db)
            .await
            .map_err(db_err)?;
        match newest {
            Some(newest) => view(state, signed_in.0.0.user(), &path, &row, newest)
                .await
                .map(Some),
            None => Ok(None),
        }
    }
    .await
    .map_err(rpc_error)
}

/// The release `tag` of the project at `path`, or `None` when it has none (or it is a draft and
/// the viewer doesn't maintain the project).
#[treat::rpc]
pub async fn project_release(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    tag: String,
) -> treat::Result<Option<ReleaseView>> {
    async {
        match detail(state, signed_in.0.0.user(), &project_path(&path)?, &tag).await {
            Ok(view) => Ok(Some(view)),
            Err(err) if err.code == "release_not_found" => Ok(None),
            Err(err) => Err(err),
        }
    }
    .await
    .map_err(rpc_error)
}

/// The packages a trunk build of `revision`'s commit recorded, ready to pin: the choices a
/// release form offers. Empty when the revision names no commit or has no build.
#[treat::rpc(browser)]
pub async fn release_builds(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    revision: String,
) -> treat::Result<Vec<ReleaseBuild>> {
    async {
        let path = project_path(&path)?;
        let row = project_row(state, &path).await?;
        if !can_maintain(&state.db, &row.id, signed_in.0.0.user())
            .await
            .map_err(db_err)?
        {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!("only maintainers of {path} write its releases"),
            ));
        }
        let project = state.registry.get(&path).await?;
        let snapshot = state.registry.snapshot(&path, None).await?;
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
    .await
    .map_err(rpc_error)
}

/// Saves a release of the project at `path`: the draft `draft` (its tag) or a new one, as a draft
/// or, with `publish`, published.
#[treat::rpc(browser)]
pub async fn save_release(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    draft: Option<String>,
    tag: String,
    revision: String,
    title: String,
    notes: String,
    packages: Vec<ReleasePackage>,
    publish: bool,
) -> treat::Result<ReleaseView> {
    let caller = signed_in.0.0.user();
    async {
        let path = project_path(&path)?;
        match draft {
            Some(draft) => {
                let patch = ReleasePatch {
                    tag: Some(tag),
                    revision: Some(revision),
                    title: Some(title),
                    notes: Some(notes),
                    packages: Some(packages),
                    publish,
                };
                update(state, caller, &path, &draft, patch).await
            }
            None => {
                let body = ReleaseBody {
                    tag,
                    revision,
                    title,
                    notes,
                    packages,
                    publish,
                };
                create(state, caller, &path, body).await
            }
        }
    }
    .await
    .map_err(rpc_error)
}

/// Deletes the draft release `tag` of the project at `path`.
#[treat::rpc(browser)]
pub async fn delete_release_draft(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    tag: String,
) -> treat::Result<bool> {
    async { delete(state, signed_in.0.0.user(), &project_path(&path)?, &tag).await }
        .await
        .map(|()| true)
        .map_err(rpc_error)
}
