//! One file of a commit, as an editor on the web reads and replaces it.
//!
//! [`Snapshot::editable`] has the rule of which path an edit may write: a text file without
//! conflicts, up to [`Limits::max_file_text`](crate::server::project::Limits::max_file_text), or a
//! path where nothing is. It never goes through a file or a symlink. The names of a new file and of
//! its new folders must work in a URL and in every checkout, which [`names`] decides. Files that
//! exist keep whatever name they have.

use bytes::Bytes;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathComponent;
use jj_lib::tree::Tree;
use shelter_proto::ObjectKind;
use shelter_proto::git;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::files;
use crate::server::repo::files::EntryKind;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::jj_repo::jj_err;
use crate::server::repo::job;
use crate::server::repo::merges;
use crate::server::repo::names;
use crate::server::repo::snapshot::Snapshot;

/// Longest path of a new file.
const MAX_PATH_BYTES: usize = 1024;

/// How a file of a commit compares with the one that somebody edited, and with their new contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Since {
    /// It has the new contents.
    Edited,
    /// It is as it was, also if it still doesn't exist.
    Same,
    Changed,
}

fn bad_path(message: impl Into<String>) -> ApiError {
    ApiError::bad_request("bad_path", message)
}

/// Fails unless the project has `commit`: jj panics on a commit that its index doesn't have.
fn known(repo: &ReadonlyRepo, commit: &CommitId) -> ApiResult<()> {
    if repo.index().has_id(commit).map_err(jj_err)? {
        return Ok(());
    }
    Err(ApiError::not_found(
        "object_not_found",
        format!("the project has no commit {}", commit.hex()),
    ))
}

/// Fails unless a new file can go to `path`, whose folder `dir` exists and doesn't have the first of
/// `names`, the names of the path from there on. The names before them are there already.
fn check_new(path: &RepoPath, dir: &Merge<Tree>, names: &[&str]) -> ApiResult<()> {
    if path.as_internal_file_string().len() > MAX_PATH_BYTES {
        return Err(bad_path(format!(
            "the path is longer than {MAX_PATH_BYTES} bytes"
        )));
    }
    for name in names {
        if let Some(problem) = names::refusal(name) {
            return Err(bad_path(format!("the name \"{name}\" {problem}")));
        }
    }
    let there = files::names(dir);
    let other = names.first().and_then(|name| {
        let mut there = there.iter().map(|other| other.as_internal_str());
        Some((name, there.find(|other| names::same(other, name))?))
    });
    match other {
        Some((name, other)) => Err(bad_path(format!(
            "{other:?} exists, and macOS or Windows can't have {name:?} beside it: they differ only \
             in upper and lower case, or in how Unicode writes them"
        ))),
        None => Ok(()),
    }
}

impl Snapshot {
    /// The text of the file `path` in `commit`; `None` if a new file can go there. An error says
    /// why an edit can't write the path (see the module documentation).
    pub async fn editable(&self, commit: &CommitId, path: &RepoPath) -> ApiResult<Option<String>> {
        let commit = commit.clone();
        let path = path.to_owned();
        let limits = self.project.limits();
        let max = limits.max_file_text;
        self.job(limits.revset_timeout, move |repo| async move {
            known(&repo, &commit)?;
            let store = repo.store();
            let commit = store.get_commit_async(&commit).await.map_err(backend_err)?;
            merges::check_width(&commit.tree())
                .await
                .map_err(backend_err)?;
            let mut dir = commit.tree().trees().await.map_err(backend_err)?;
            let text = path.as_internal_file_string();
            if path
                .components()
                .any(|name| matches!(name.as_internal_str(), "." | ".."))
            {
                return Err(bad_path(format!("{text:?} is no path of the repository")));
            }
            let mut names = path.components().peekable();
            let mut end = 0;
            while let Some(name) = names.next() {
                job::check()?;
                end += name.as_internal_str().len();
                let above = &text[..end];
                end += 1;
                let last = names.peek().is_none();
                let Some((kind, _)) = files::entry_kind(&dir, name) else {
                    let new: Vec<_> = std::iter::once(name)
                        .chain(names)
                        .map(RepoPathComponent::as_internal_str)
                        .collect();
                    check_new(&path, &dir, &new)?;
                    return Ok(None);
                };
                match kind {
                    EntryKind::Directory if last => {
                        return Err(ApiError::bad_request(
                            "is_directory",
                            format!("{text:?} is a folder"),
                        ));
                    }
                    EntryKind::Directory => {
                        let below = dir.sub_tree(name).await.map_err(backend_err)?;
                        dir = below.ok_or_else(|| {
                            ApiError::internal(format!("{above:?} is a folder without a tree"))
                        })?;
                    }
                    EntryKind::File if last => break,
                    EntryKind::Conflict if last => {
                        return Err(ApiError::conflict(
                            "file_conflicted",
                            format!("{text:?} has a conflict, which has to be resolved first"),
                        ));
                    }
                    kind => {
                        let kind = match kind {
                            EntryKind::Symlink => "a symlink",
                            EntryKind::Submodule => "a submodule",
                            EntryKind::Conflict => "in conflict",
                            _ => "a file",
                        };
                        let why = if last {
                            "can't be edited here"
                        } else {
                            "can't hold other files"
                        };
                        return Err(bad_path(format!("{above:?} is {kind}, so it {why}")));
                    }
                }
            }
            let value = commit.tree().path_value(&path).await.map_err(backend_err)?;
            let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() else {
                return Err(bad_path(format!("{text:?} is no file")));
            };
            let backend = ShelterBackend::of(store);
            let (head, size) = backend.read_file_head(id, max).await.map_err(backend_err)?;
            if head.len() as u64 != size {
                return Err(ApiError::bad_request(
                    "file_too_large",
                    format!("{text:?} has {size} bytes, and the web edits up to {max}"),
                ));
            }
            match files::text(&head) {
                Some(contents) => Ok(Some(contents.to_owned())),
                None => Err(ApiError::bad_request(
                    "file_not_text",
                    format!("{text:?} isn't text"),
                )),
            }
        })
        .await
    }

    /// Compares the file `path` in `commit` with the one in `base`, which somebody edited to
    /// `contents`.
    pub async fn since(
        &self,
        base: &CommitId,
        commit: &CommitId,
        path: &RepoPath,
        contents: &str,
    ) -> ApiResult<Since> {
        let (base, commit) = (base.clone(), commit.clone());
        let path = path.to_owned();
        let id_len = self.project.id_len();
        let edited = git::object_id(ObjectKind::File, contents.as_bytes(), id_len)
            .map_err(ApiError::internal)?;
        let timeout = self.project.limits().revset_timeout;
        self.job(timeout, move |repo| async move {
            let value = async |commit: &CommitId| {
                known(&repo, commit)?;
                let commit = repo.store().get_commit_async(commit).await;
                let tree = commit.map_err(backend_err)?.tree();
                tree.path_value(&path).await.map_err(backend_err)
            };
            let now = value(&commit).await?;
            if let Some(Some(TreeValue::File { id, .. })) = now.as_resolved()
                && id.as_bytes() == Bytes::from(edited)
            {
                return Ok(Since::Edited);
            }
            Ok(if commit == base || now == value(&base).await? {
                Since::Same
            } else {
                Since::Changed
            })
        })
        .await
    }

    /// The first of `commits` with the change ID `change`, and whether its file `path` has
    /// `contents`. The commits need not be visible, and ones that are gone don't count.
    pub async fn find_edit(
        &self,
        commits: Vec<CommitId>,
        change: &ChangeId,
        path: &RepoPath,
        contents: &str,
    ) -> ApiResult<Option<(CommitId, bool)>> {
        let (change, path) = (change.clone(), path.to_owned());
        let id_len = self.project.id_len();
        let edited = git::object_id(ObjectKind::File, contents.as_bytes(), id_len)
            .map_err(ApiError::internal)?;
        let timeout = self.project.limits().revset_timeout;
        self.job(timeout, move |repo| async move {
            for id in commits {
                job::check()?;
                if !repo.index().has_id(&id).map_err(jj_err)? {
                    continue;
                }
                let commit = repo.store().get_commit_async(&id).await;
                let commit = commit.map_err(backend_err)?;
                if *commit.change_id() != change {
                    continue;
                }
                let value = commit.tree().path_value(&path).await.map_err(backend_err)?;
                let file = value.as_resolved().and_then(Option::as_ref);
                let same = matches!(
                    file,
                    Some(TreeValue::File { id, .. }) if id.as_bytes() == &edited[..]
                );
                return Ok(Some((id, same)));
            }
            Ok(None)
        })
        .await
    }

    /// Whether `ancestor` is `commit` or in its history.
    pub async fn is_ancestor(&self, ancestor: &CommitId, commit: &CommitId) -> ApiResult<bool> {
        let (ancestor, commit) = (ancestor.clone(), commit.clone());
        let timeout = self.project.limits().revset_timeout;
        self.job(timeout, move |repo| async move {
            known(&repo, &ancestor)?;
            known(&repo, &commit)?;
            let found = repo.index().is_ancestor(&ancestor, &commit).await;
            found.map_err(jj_err)
        })
        .await
    }
}
