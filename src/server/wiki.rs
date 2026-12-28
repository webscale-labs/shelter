//! The Wiki tab of a project: setting its wiki up, and reading the pages of one version.
//!
//! The wiki is the subproject `owner/name+wiki` ([`subprojects`]). Its pages are at
//! `/{owner}/{project}/wiki/{version}/{page}`, and [`repo::pages`](crate::server::repo::pages) has
//! the rule of which file a page address finds.
//!
//! # Versions
//!
//! [`Wiki::version`] is the one place that says what a version of a URL means, tried in this order:
//!
//! | Version | Shows |
//! | --- | --- |
//! | `latest`, or none | what the newest release pins. Trunk, if that release has no wiki version or there is no release |
//! | `trunk` | the wiki's trunk bookmark, whatever its name |
//! | a release tag | what the release pins: a bookmark, which need not have the tag's name, or a fixed commit |
//! | a change ID or commit ID, or a unique prefix | that commit |
//!
//! `latest` and `trunk` never mean a release. A release with such a tag is at `tag:latest`, and
//! `tag:` works before any tag: no tag can contain a `:`. A tag that contains a `/` is one segment
//! of the URL. Bookmarks and other revisions are no versions, because anyone can push a bookmark.
//!
//! A version never turns into another one unseen. [`ShownVersion::problem`] says why a version has
//! no commit, and then no page is shown. The only version that falls back is `latest`, to trunk,
//! and [`ShownVersion::kind`] and [`ShownVersion::release_without`] say so. It doesn't when the
//! newest release has a version that can't be read.
//!
//! [`wiki_page`] reads the version, the page tree, and the page from one snapshot and at one commit.
//! [`wiki_edit`](crate::server::wiki_edit) edits a page of a version that follows a bookmark.
//!
//! # Setting up
//!
//! [`set_up`] creates the wiki and writes its first page, and does only what is missing of that. So
//! it can be repeated after a failure at any point, and of two at once, both succeed and one page
//! is written. A wiki without a trunk, after a failure or because nobody pushed to it, has no
//! pages, and the same action adds the first one.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use percent_encoding::percent_decode_str;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _, QuerySelect as _};
use shelter_proto::http::error_code;
use treat::axum::http::StatusCode;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};

use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::entities::{project, release, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::new_project::{first_commit, readme};
use crate::server::project::Project;
use crate::server::projects::{self, can_maintain, governing, maintains};
use crate::server::proposals::merge::uninterrupted;
use crate::server::proposals::rows::{project_id, view_target};
use crate::server::reads::{self, CommitSummary, FileView, Memoized};
use crate::server::release_pins::{self, Shown, WikiVersionKind};
use crate::server::releases::{MAX_RELEASES, published};
use crate::server::repo::files::PathRead;
use crate::server::repo::names::is_url_segment;
use crate::server::repo::pages::{Found, Page, Pages, file_address};
use crate::server::repo::snapshot::{CommitInfo, ResolveError, Snapshot};
use crate::server::storage::ProjectPath;
use crate::server::subprojects;
use crate::server::visitors;

/// The slug of the wiki.
const SLUG: &str = "wiki";

/// Most releases whose versions are searched for a page that the shown version doesn't have.
const NEARBY_RELEASES: usize = 20;

/// Longest change or commit ID that is looked up.
const MAX_ID_LEN: usize = 128;

/// Most links that one call of [`wiki_links`] looks up, and the longest one. The web client has the
/// same limits (`src/components/wiki/wiki-document.tsx`).
const MAX_LINKS: usize = 1_000;
const MAX_LINK_BYTES: usize = 2_048;

/// What a [`ShownVersion`] is.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShownKind {
    Release,
    Trunk,
    /// One commit, named by its change ID or commit ID.
    Commit,
}

/// Why a [`ShownVersion`] has no commit.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionProblem {
    /// Nothing has this name.
    Unknown,
    /// The ID names several commits.
    Ambiguous,
    /// The release shows no version of the wiki.
    NoVersion,
    /// The wiki doesn't have its trunk bookmark yet.
    NoPages,
    /// The bookmark points to several commits.
    Conflicted,
    /// The bookmark or the commit of the release is gone.
    Unreadable,
}

/// The version of the wiki that a page shows.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownVersion {
    /// The version of the URL, `latest` if it has none.
    pub requested: String,
    pub kind: ShownKind,
    /// The tag of the release, or the change ID. For trunk, and for a version that names nothing,
    /// `requested`.
    pub name: String,
    /// The release that the version belongs to.
    pub release: Option<WikiRelease>,
    /// The bookmark that the version follows; `None` for one that never changes.
    pub bookmark: Option<String>,
    pub commit: Option<CommitSummary>,
    /// Nobody may have reviewed `commit` ([`release_pins::unreviewed`]).
    pub unreviewed: bool,
    /// Why there is no `commit`.
    pub problem: Option<VersionProblem>,
    /// The tag of the newest release, if `latest` shows trunk because that release has no version.
    /// Without this, `latest` shows trunk because there is no release.
    pub release_without: Option<String>,
}

/// A published release, as the version selector lists it.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WikiRelease {
    pub tag: String,
    pub title: String,
    pub published_at: Option<DateTime<Utc>>,
    /// It shows a version of the wiki.
    pub has_version: bool,
}

impl WikiRelease {
    fn new(release: &release::Model, has_version: bool) -> Self {
        Self {
            tag: release.tag.clone(),
            title: release.title.clone(),
            published_at: release.published_at,
            has_version,
        }
    }
}

/// The project whose Wiki tab `path` means, if `user` may read it: the project at `path`, or its
/// parent for the path of the wiki.
pub async fn project_of<'a>(
    state: &AppState,
    user: impl Into<Option<&'a user::Model>>,
    path: &str,
) -> ApiResult<project::Model> {
    let user = user.into().map(|user| &user.id);
    let found = access::readable(&state.db, user, path).await?;
    Ok(governing(&state.db, &found).await?.into_owned())
}

/// The wiki of a project, at its current operation. The caller has checked that the user may read
/// the project ([`project_of`]).
pub struct Wiki {
    /// The parent.
    pub project: project::Model,
    pub row: project::Model,
    pub snapshot: Snapshot,
}

impl Wiki {
    /// The wiki of `project`, if it has one.
    pub async fn open(state: &AppState, project: &project::Model) -> ApiResult<Option<Self>> {
        let Some(row) = subprojects::wiki(&state.db, project).await? else {
            return Ok(None);
        };
        let snapshot = release_pins::snapshot(state, &row).await?;
        Ok(Some(Self {
            project: project.clone(),
            row,
            snapshot,
        }))
    }

    /// [`Wiki::open`] of a project that must have a wiki.
    pub async fn require(state: &AppState, project: &project::Model) -> ApiResult<Self> {
        Self::open(state, project).await?.ok_or_else(|| {
            ApiError::not_found("wiki_not_found", format!("{} has no wiki", project.path))
        })
    }

    fn trunk_name(&self) -> &str {
        self.snapshot.trunk()
    }

    fn bookmarks(&self) -> BTreeMap<String, RefTarget> {
        release_pins::bookmarks(&self.snapshot)
    }

    /// What the version `requested` shows (see the module documentation).
    pub async fn version(&self, state: &AppState, requested: &str) -> ApiResult<ShownVersion> {
        let requested = requested.trim();
        if !requested.is_empty() {
            check_segment(requested)?;
        }
        let named = |tag: &str| {
            published(&self.project)
                .filter(release::Column::Tag.eq(tag))
                .one(&state.db)
        };
        match requested {
            "" | "latest" => {
                let newest = published(&self.project).one(&state.db).await?;
                let Some(newest) = newest else {
                    return self.trunk("latest").await;
                };
                let shown = self.of_release("latest", &newest, state).await?;
                if shown.problem != Some(VersionProblem::NoVersion) {
                    return Ok(shown);
                }
                Ok(ShownVersion {
                    release_without: Some(newest.tag),
                    ..self.trunk("latest").await?
                })
            }
            "trunk" => self.trunk(requested).await,
            _ => {
                let tag = requested.strip_prefix("tag:");
                if let Some(release) = named(tag.unwrap_or(requested)).await? {
                    return self.of_release(requested, &release, state).await;
                }
                match tag {
                    Some(_) => Ok(without(requested, VersionProblem::Unknown)),
                    None => self.commit(state, requested).await,
                }
            }
        }
    }

    /// The version at the trunk bookmark.
    async fn trunk(&self, requested: &str) -> ApiResult<ShownVersion> {
        let trunk = self.trunk_name();
        let target = self.bookmarks().remove(trunk);
        let (commit, problem) = match target.as_ref().map(RefTarget::as_normal) {
            None => (None, Some(VersionProblem::NoPages)),
            Some(None) => (None, Some(VersionProblem::Conflicted)),
            Some(Some(id)) => (Some(self.snapshot.commit(id).await?), None),
        };
        Ok(ShownVersion {
            kind: ShownKind::Trunk,
            bookmark: Some(trunk.to_owned()),
            commit: commit.as_ref().map(CommitSummary::from),
            problem,
            ..without(requested, VersionProblem::NoPages)
        })
    }

    async fn of_release(
        &self,
        requested: &str,
        release: &release::Model,
        state: &AppState,
    ) -> ApiResult<ShownVersion> {
        let pins = release_pins::pins(state, &self.row, std::slice::from_ref(release)).await?;
        let shown = release_pins::show(state, Some(&self.snapshot), pins).await?;
        let shown = shown.into_values().next();
        let blank = ShownVersion {
            kind: ShownKind::Release,
            name: release.tag.clone(),
            release: Some(WikiRelease::new(release, shown.is_some())),
            ..without(requested, VersionProblem::NoVersion)
        };
        let Some(Shown {
            version,
            commit,
            unreviewed,
        }) = shown
        else {
            return Ok(blank);
        };
        let bookmark = version
            .name
            .filter(|_| version.kind == WikiVersionKind::Bookmark);
        let conflicted = || {
            let target = bookmark
                .as_ref()
                .and_then(|name| self.bookmarks().remove(name));
            target.is_some_and(|target| target.has_conflict())
        };
        let problem = match &commit {
            Some(_) => None,
            None if conflicted() => Some(VersionProblem::Conflicted),
            None => Some(VersionProblem::Unreadable),
        };
        Ok(ShownVersion {
            bookmark,
            commit,
            unreviewed,
            problem,
            ..blank
        })
    }

    /// The version that the change ID or commit ID `requested`, or a prefix of one, names.
    async fn commit(&self, state: &AppState, requested: &str) -> ApiResult<ShownVersion> {
        let id = requested.to_ascii_lowercase();
        // The letters of a change ID are no hex digits.
        let function = if id.len() > MAX_ID_LEN {
            None
        } else if id.bytes().all(|byte| matches!(byte, b'k'..=b'z')) {
            Some("change_id")
        } else if id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            Some("commit_id")
        } else {
            None
        };
        let Some(function) = function else {
            return Ok(without(requested, VersionProblem::Unknown));
        };
        let problem = match self.snapshot.resolve(&format!("{function}({id})")).await {
            Ok(id) => {
                let commit = self.snapshot.commit(&id).await?;
                if !commit.parents.is_empty() {
                    let outside =
                        release_pins::unreviewed(state, &self.snapshot, HashSet::from([id]))
                            .await?;
                    return Ok(at_commit(requested, &commit, !outside.is_empty()));
                }
                // The root commit has no pages.
                VersionProblem::Unknown
            }
            Err(ResolveError::NotFound(_)) => VersionProblem::Unknown,
            Err(
                ResolveError::Ambiguous(_)
                | ResolveError::Divergent { .. }
                | ResolveError::TooMany(_),
            ) => VersionProblem::Ambiguous,
            Err(err) => return Err(err.into()),
        };
        Ok(without(requested, problem))
    }

    /// The pages of `commit`.
    pub(crate) async fn pages(&self, state: &AppState, commit: &CommitId) -> ApiResult<Pages> {
        let path = projects::storage_path(&self.row).map_err(ApiError::internal)?;
        let memoized = Memoized::of(state, &path).await?;
        let key = commit.hex();
        memoized
            .read("wiki_pages", &key, self.snapshot.pages(commit))
            .await
    }

    /// What `address` finds in the commit of `version`. `releases` are the newest first.
    async fn page(
        &self,
        state: &AppState,
        commit: &CommitId,
        version: &ShownVersion,
        releases: &[release::Model],
        address: &str,
    ) -> ApiResult<WikiPage> {
        let address = self::address(address)?;
        let found = self.snapshot.find_pages(commit, vec![address.clone()]);
        let blank = WikiPage {
            state: PageState::Missing,
            path: address,
            file: None,
            content: None,
            last_change: None,
            elsewhere: PageElsewhere::default(),
        };
        let page = match found.await?.pop() {
            Some(Found::Page(page)) => page,
            Some(Found::Folder) => {
                return Ok(WikiPage {
                    state: PageState::Folder,
                    ..blank
                });
            }
            Some(Found::File) => {
                return Ok(WikiPage {
                    state: PageState::File,
                    ..blank
                });
            }
            Some(Found::Missing) | None => {
                let elsewhere = self.elsewhere(state, version, releases, &blank.path);
                return Ok(WikiPage {
                    elsewhere: elsewhere.await?,
                    ..blank
                });
            }
        };
        let file = reads::repo_path(&page.file)?;
        let cap = state.registry.limits().max_file_text;
        let read = self.snapshot.read_path(commit, &file, Some(cap)).await?;
        let PathRead::File(data) = read else {
            return Err(ApiError::internal(format!("{file:?} is no file any more")));
        };
        let last_change = self.snapshot.last_change(commit, &file).await?;
        Ok(WikiPage {
            state: PageState::Page,
            path: page.path,
            file: Some(page.file),
            content: Some(reads::file_view(data)),
            last_change: last_change.as_ref().map(CommitSummary::from),
            ..blank
        })
    }

    /// Which versions have the page `address`: trunk, and those of the releases around `version`.
    async fn elsewhere(
        &self,
        state: &AppState,
        version: &ShownVersion,
        releases: &[release::Model],
        address: &str,
    ) -> ApiResult<PageElsewhere> {
        let shown = version.release.as_ref();
        let at = releases
            .iter()
            .position(|release| shown.is_some_and(|shown| shown.tag == release.tag));
        let start = at.unwrap_or(0).saturating_sub(NEARBY_RELEASES / 2);
        let nearby = &releases[start..releases.len().min(start + NEARBY_RELEASES)];
        let pins = release_pins::pins(state, &self.row, nearby).await?;
        let shown = release_pins::show(state, Some(&self.snapshot), pins).await?;
        let trunk = self.trunk("trunk").await?.commit;
        let mut versions = Vec::with_capacity(nearby.len() + 1);
        versions.extend(trunk.map(|commit| (None, commit)));
        for release in nearby {
            let commit = shown
                .get(&release.id)
                .and_then(|shown| shown.commit.clone());
            versions.extend(commit.map(|commit| (Some(release.tag.clone()), commit)));
        }
        let mut commits: Vec<&str> = versions
            .iter()
            .map(|(_, commit)| commit.commit_id.as_str())
            .collect();
        commits.sort_unstable();
        commits.dedup();
        let ids = commits.iter().filter_map(CommitId::try_from_hex).collect();
        let having = self.snapshot.having_page(ids, address).await?;
        let having: HashSet<&str> = commits
            .into_iter()
            .zip(having)
            .filter_map(|(commit, has)| has.then_some(commit))
            .collect();
        let mut elsewhere = PageElsewhere::default();
        for (tag, commit) in &versions {
            if having.contains(commit.commit_id.as_str()) {
                match tag {
                    Some(tag) => elsewhere.releases.push(tag.clone()),
                    None => elsewhere.trunk = true,
                }
            }
        }
        Ok(elsewhere)
    }
}

/// The address `text` of a URL without empty names. A browser never asks for one with `.` or `..`,
/// and no link could lead back to it.
pub(crate) fn address(text: &str) -> ApiResult<String> {
    let names: Vec<_> = text.split('/').filter(|name| !name.is_empty()).collect();
    for name in &names {
        check_segment(name)?;
    }
    Ok(names.join("/"))
}

fn check_segment(name: &str) -> ApiResult<()> {
    if is_url_segment(name) {
        return Ok(());
    }
    Err(ApiError::bad_request(
        "bad_page_address",
        format!("no address in the wiki has the name {name:?}"),
    ))
}

/// A version of the name `requested` without a commit.
fn without(requested: &str, problem: VersionProblem) -> ShownVersion {
    ShownVersion {
        requested: requested.to_owned(),
        kind: ShownKind::Commit,
        name: requested.to_owned(),
        release: None,
        bookmark: None,
        commit: None,
        unreviewed: false,
        problem: Some(problem),
        release_without: None,
    }
}

fn at_commit(requested: &str, commit: &CommitInfo, unreviewed: bool) -> ShownVersion {
    ShownVersion {
        name: commit.change_id.reverse_hex(),
        commit: Some(CommitSummary::from(commit)),
        unreviewed,
        problem: None,
        ..without(requested, VersionProblem::Unknown)
    }
}

/// What the address of a page finds.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageState {
    Page,
    /// A folder without a page of its own.
    Folder,
    /// A file of the repository that is no page.
    File,
    Missing,
}

/// The page of a version at an address.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WikiPage {
    pub state: PageState,
    /// The page's own address, or the one asked for if it finds no page; `""` for the home page.
    pub path: String,
    /// The file of the page in the wiki's repository.
    pub file: Option<String>,
    pub content: Option<FileView>,
    /// The commit that changed the page last; `None` also when that took too long to find.
    pub last_change: Option<CommitSummary>,
    /// Where a missing page exists.
    pub elsewhere: PageElsewhere,
}

/// The versions that have a page.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageElsewhere {
    pub trunk: bool,
    /// The tags of releases near the shown one, newest first.
    pub releases: Vec<String>,
}

/// The Wiki tab of a project.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WikiView {
    /// The viewer maintains the project, so they may set the wiki up.
    pub can_maintain: bool,
    /// Shelter may write commits of the wiki ([`projects::MergeRules::web_commits`]).
    pub web_commits: bool,
    /// `None` until the wiki is set up.
    pub wiki: Option<ShownWiki>,
}

/// One version of a wiki, with one of its pages.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownWiki {
    /// The path of the wiki's own repository.
    pub path: String,
    pub default_bookmark: String,
    /// The published releases, newest first, at most [`MAX_RELEASES`].
    pub releases: Vec<WikiRelease>,
    pub more_releases: bool,
    pub version: ShownVersion,
    /// The pages of the version, sorted by file.
    pub pages: Vec<Page>,
    /// There are more pages than `pages`.
    pub pages_truncated: bool,
    /// `None` if the version has no commit.
    pub page: Option<WikiPage>,
}

/// The Wiki tab of the project at `path`, with the page at the address `page` of `version` (see the
/// module documentation; `None` is `latest`).
#[treat::rpc]
pub async fn wiki_page(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    version: Option<String>,
    page: String,
) -> ApiResult<WikiView> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    let version = version.unwrap_or_default();
    let view = view(state, visitor.user(), path.as_str(), &version, &page);
    visitors::within(&permit, view)
        .await
        // A user may read the version that a visitor may not.
        .inspect_err(|err| {
            if err.status == StatusCode::UNAUTHORIZED {
                visitor.fail_page();
            }
        })
}

/// [`wiki_page`] for `viewer`. A visitor (`None`) reads the trunk and the versions of releases: every
/// page at every commit would have no end.
pub async fn view<'a>(
    state: &AppState,
    viewer: impl Into<Option<&'a user::Model>>,
    path: &str,
    version: &str,
    page: &str,
) -> ApiResult<WikiView> {
    let viewer = viewer.into();
    let project = project_of(state, viewer, path).await?;
    let wiki = match Wiki::open(state, &project).await? {
        Some(wiki) => {
            if viewer.is_none() && wiki.version(state, version).await?.kind == ShownKind::Commit {
                return Err(access::sign_in_required());
            }
            Some(show(state, &wiki, version, page).await?)
        }
        None => None,
    };
    Ok(WikiView {
        can_maintain: maintains(&state.db, &project.id, viewer).await?,
        web_commits: projects::merge_rules(&state.db, &project)
            .await?
            .web_commits(),
        wiki,
    })
}

async fn show(state: &AppState, wiki: &Wiki, version: &str, page: &str) -> ApiResult<ShownWiki> {
    let version = wiki.version(state, version).await?;
    let mut releases = published(&wiki.project)
        .limit(MAX_RELEASES + 1)
        .all(&state.db)
        .await?;
    let more_releases = releases.len() > MAX_RELEASES as usize;
    releases.truncate(MAX_RELEASES as usize);
    let pins = release_pins::pins(state, &wiki.row, &releases).await?;
    let pinned: HashSet<_> = pins.into_iter().map(|pin| pin.release_id).collect();
    let mut shown = ShownWiki {
        path: wiki.row.path.clone(),
        default_bookmark: wiki.trunk_name().to_owned(),
        releases: releases
            .iter()
            .map(|release| WikiRelease::new(release, pinned.contains(&release.id)))
            .collect(),
        more_releases,
        version,
        pages: Vec::new(),
        pages_truncated: false,
        page: None,
    };
    let commit = shown.version.commit.as_ref();
    if let Some(id) = commit.and_then(|commit| CommitId::try_from_hex(&commit.commit_id)) {
        let found = wiki
            .page(state, &id, &shown.version, &releases, page)
            .await?;
        let Pages { pages, truncated } = wiki.pages(state, &id).await?;
        shown.page = Some(found);
        shown.pages = pages;
        shown.pages_truncated = truncated;
    }
    Ok(shown)
}

/// What a link of a page leads to.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    /// A page, or a folder with pages.
    Page,
    /// Another file or directory of the repository.
    File,
    Missing,
}

/// Where a relative link of a page leads.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WikiLink {
    pub kind: LinkKind,
    /// The address of the page, or the path of the file. For a missing page, the address that it
    /// would have; `None` if no path of the repository is meant, such as above its root.
    pub path: Option<String>,
}

/// Where each of `targets`, the relative URLs of the links and images of the page in `file`, leads
/// in the commit `commit_id` of the wiki of the project at `path`, in their order. The page of an
/// editor asks too, while its text changes.
#[treat::rpc(browser)]
pub async fn wiki_links(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    commit_id: String,
    file: String,
    targets: Vec<String>,
) -> ApiResult<Vec<WikiLink>> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    let project = project_of(state, visitor.user(), path.as_str()).await?;
    let mut texts = targets.iter().chain([&file]);
    if targets.len() > MAX_LINKS || texts.any(|text| text.len() > MAX_LINK_BYTES) {
        return Err(ApiError::too_large(format!(
            "a call takes up to {MAX_LINKS} links of {MAX_LINK_BYTES} bytes"
        )));
    }
    let wiki = Wiki::require(state, &project).await?;
    let id_len = wiki.snapshot.project().id_len();
    let commit = reads::full_commit_id(&commit_id, id_len)?;
    visitors::check_commit(
        state,
        visitor.id(),
        &wiki.snapshot.project().key,
        &commit_id,
    )
    .await?;
    visitors::within(&permit, wiki.links(state, &commit, &file, &targets)).await
}

impl Wiki {
    /// Where the relative URLs `targets` of the page in `file` lead in `commit`.
    pub async fn links(
        &self,
        state: &AppState,
        commit: &CommitId,
        file: &str,
        targets: &[String],
    ) -> ApiResult<Vec<WikiLink>> {
        let paths: Vec<Option<String>> = targets
            .iter()
            .map(|target| resolve_target(file, target))
            .collect();
        let inside = paths.iter().flatten().cloned().collect();
        let mut found = self.snapshot.find_pages(commit, inside).await?.into_iter();
        let mut links = Vec::with_capacity(paths.len());
        // Only folders need the list of all pages, which is long.
        let mut pages = None;
        for path in paths {
            // `found` has one entry for each path inside the repository.
            let found = path.as_ref().and_then(|_| found.next());
            let (kind, path) = match (found, path) {
                (Some(Found::Page(page)), _) => (LinkKind::Page, Some(page.path)),
                (Some(Found::Folder), Some(path)) => {
                    let pages = match &mut pages {
                        Some(pages) => pages,
                        pages => pages.insert(self.pages(state, commit).await?),
                    };
                    let below = format!("{path}/");
                    let has_pages = path.is_empty()
                        || pages.truncated
                        || pages.pages.iter().any(|page| page.file.starts_with(&below));
                    let kind = if has_pages {
                        LinkKind::Page
                    } else {
                        LinkKind::File
                    };
                    (kind, Some(path))
                }
                (Some(Found::File), path) => (LinkKind::File, path),
                (Some(Found::Missing) | None, path) => (
                    LinkKind::Missing,
                    path.map(|path| file_address(&path).to_owned()),
                ),
                (Some(Found::Folder), None) => (LinkKind::Missing, None),
            };
            links.push(WikiLink { kind, path });
        }
        Ok(links)
    }
}

/// The path in the repository that the relative URL `target` means in a page at `file`: from the
/// folder of the page, or from the root for one that starts with `/`. The query and the fragment
/// don't count. `None` for a target above the root, and for one with a malformed escape or an
/// escaped `/`, which names no file.
fn resolve_target(file: &str, target: &str) -> Option<String> {
    let target = target.split(['?', '#']).next().unwrap_or_default();
    let mut path: Vec<String> = if target.starts_with('/') {
        Vec::new()
    } else {
        let folder = file.rsplit_once('/').map_or("", |(folder, _)| folder);
        let names = folder.split('/').filter(|name| !name.is_empty());
        names.map(str::to_owned).collect()
    };
    for segment in target.split('/') {
        if has_malformed_escape(segment) {
            return None;
        }
        let name = percent_decode_str(segment).decode_utf8().ok()?;
        match &*name {
            "" | "." => {}
            ".." => {
                path.pop()?;
            }
            name if name.contains(['/', '\0']) => return None,
            name => path.push(name.to_owned()),
        }
    }
    Some(path.join("/"))
}

/// Whether a `%` of `segment` isn't followed by two hex digits.
fn has_malformed_escape(segment: &str) -> bool {
    segment.split('%').skip(1).any(|rest| {
        let digits = rest.as_bytes().get(..2);
        !digits.is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
    })
}

/// Sets up the wiki of `path`.
#[treat::schema]
pub struct SetUpWikiForm {
    pub path: String,
}

/// Sets up the wiki, or adds its first page ([`set_up`]), and opens the Wiki tab.
#[treat::rpc(browser)]
pub async fn set_up_wiki(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<SetUpWikiForm>,
) -> ActionResult<()> {
    let path = &form.into_inner().path;
    let path = access::project_path(state, &signed_in.user().id, path).await?;
    set_up(state, signed_in.user(), &path).await?;
    Err(treat::redirect_local(subprojects::home(&path)?).into())
}

/// Makes the project at `path` have a wiki with a page, for `caller`, who must maintain the project:
/// creates the wiki if there is none, and a first commit with `README.md` if it has no trunk. The
/// commit is by `caller` and signed by the server; it isn't written if the project's rules don't
/// accept that ([`projects::MergeRules::web_commits`]).
pub async fn set_up(state: &AppState, caller: &user::Model, path: &ProjectPath) -> ApiResult<()> {
    if let Some(parent) = path.parent() {
        return Err(ApiError::bad_request(
            "bad_project_path",
            format!("{path} belongs to {parent} and can't have a wiki"),
        ));
    }
    let parent = access::project(state, &caller.id, path).await?;
    // By the ID of the loaded project: another one could take the path in between.
    let row = project::Entity::find_by_id(project_id(&parent))
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::project_not_found(path))?;
    if !can_maintain(&state.db, &row.id, caller).await? {
        return Err(ApiError::forbidden(format!(
            "only maintainers of {path} can set up its wiki"
        )));
    }
    let commits = projects::merge_rules(&state.db, &row).await?.web_commits();
    if commits {
        // Before anything is written, as for a new project.
        state.signer.ensure_current(&state.db).await?;
    }
    let (state, caller) = (state.clone(), caller.clone());
    uninterrupted(async move {
        let wiki = match subprojects::create(&state, &parent, SLUG).await {
            Ok(wiki) => {
                tracing::info!(project = %wiki.key, user = %caller.id, "set up a wiki");
                wiki
            }
            Err(err) if err.code == error_code::PROJECT_EXISTS => {
                let key = parent.key.subproject(SLUG);
                let key = key.ok_or_else(|| ApiError::internal("the wiki has no path"))?;
                state.registry.get(&key).await?
            }
            Err(err) => return Err(err),
        };
        if !commits || has_trunk(&wiki).await? {
            return Ok(());
        }
        let text = "This is the home page of the wiki, the file `README.md`. Every Markdown file \
                    in this repository is a page, and folders group them.";
        let files = vec![(
            "README.md",
            readme(&format!("{} wiki", parent.key.name()), text),
        )];
        match first_commit(&state, &wiki.key, &caller, files).await {
            // Someone else has added a page in the meantime.
            Err(_) if has_trunk(&wiki).await? => {}
            written => written?,
        }
        state.live.touch(wiki.key.as_str()).await;
        Ok(())
    })
    .await
}

/// Whether `project` has its trunk bookmark.
async fn has_trunk(project: &Project) -> ApiResult<bool> {
    project.refresh().await?;
    let trunk = project.storage.default_bookmark(project.id).await?;
    let view = project.current_view();
    Ok(view_target(&view, shelter_proto::pb::RefKind::Bookmark, &trunk).is_some())
}
