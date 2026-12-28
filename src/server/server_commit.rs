//! A commit that the server writes for a signed-in user: the first one of a project or a wiki, and
//! an edit on the web.
//!
//! [`write`] makes it ready to publish. The user is its author and its committer, and the server
//! signs it as their own work ([`crate::server::server_signing`]). Nothing is visible until the
//! caller publishes its packs with a ref. A commit that is never published is unreachable, as after
//! an upload that is never pushed.

use std::collections::HashSet;

use bytes::Bytes;
use jj_lib::backend::{ChangeId, CommitId, CopyId, Signature, Timestamp, TreeValue};
use jj_lib::merge::Merge;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::signing::SignBehavior;
use shelter_proto::ObjectKind;
use shelter_proto::pack::PackWriter;

use crate::AppState;
use crate::server::auth::GITHUB_PROVIDER;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::ingest::ingest_pack;
use crate::server::project::Project;
use crate::server::proposals::rows::project_id;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::Snapshot;
use crate::server::server_signing;

/// The commit to [`write`].
pub(crate) struct NewCommit {
    pub parent: CommitId,
    /// The files that it adds or replaces. A replaced file stays executable.
    pub files: Vec<(RepoPathBuf, Bytes)>,
    pub description: String,
    /// `None` for a random one.
    pub change_id: Option<ChangeId>,
}

/// A commit that no ref has yet.
pub(crate) struct Written {
    pub id: CommitId,
    /// The packs to publish with it. On top of a commit that only a hidden ref keeps
    /// ([`HiddenRef`](crate::server::storage::HiddenRef)), those of that ref too.
    pub packs: Vec<String>,
}

/// `user` as a committer: of a merge, and of a commit that the server writes (also its author).
/// Git has no way to write `<`, `>`, or a line break in a name or an address, and leaves them out of
/// `user.name` too. Without anything else in the display name, it is the username.
///
/// Whoever may read the project sees the address, and that of the account is private. So it is the
/// noreply address of their GitHub account, by which GitHub knows whose commit it is.
pub(crate) async fn signature(state: &AppState, user: &user::Model) -> ApiResult<Signature> {
    let clean = |text: &str| {
        let text = text.replace(|c: char| matches!(c, '<' | '>') || c.is_control(), "");
        text.trim().to_owned()
    };
    let accounts = state.auth.external_accounts(user).await;
    let github = accounts.map_err(ApiError::internal)?.into_iter();
    let id = github
        .filter(|account| account.issuer.strip_prefix("oauth2:") == Some(GITHUB_PROVIDER))
        .map(|account| account.subject + "+")
        .next();
    let login = clean(&user.username).to_lowercase();
    let name = clean(&user.display_name);
    Ok(Signature {
        name: if name.is_empty() {
            user.username.clone()
        } else {
            name
        },
        email: format!("{}{login}@users.noreply.github.com", id.unwrap_or_default()),
        timestamp: Timestamp::now(),
    })
}

/// Writes `commit` for `author` in the project of `snapshot`, which knows its parent. It fails
/// before that if the server can't sign.
pub(crate) async fn write(
    state: &AppState,
    snapshot: &Snapshot,
    author: &user::Model,
    commit: NewCommit,
) -> ApiResult<Written> {
    write_entries(state, snapshot, author, commit, Vec::new()).await
}

/// What becomes of a path in [`write_entries`].
pub(crate) enum Entry {
    Removed,
    File { contents: Bytes, executable: bool },
    Symlink { target: String },
}

/// Like [`write`], also with `entries`, which say all about their paths.
pub(crate) async fn write_entries(
    state: &AppState,
    snapshot: &Snapshot,
    author: &user::Model,
    commit: NewCommit,
    entries: Vec<(RepoPathBuf, Entry)>,
) -> ApiResult<Written> {
    state.signer.ensure_current(&state.db).await?;
    let project = snapshot.project().clone();
    let repo = snapshot.repo().clone();
    let signature = signature(state, author).await?;
    let signer = state.signer.clone();
    let timeout = project.limits().revset_timeout;
    let parent = commit.parent.clone();
    let (id, objects) = job::run(&project, Some(timeout), move || {
        futures::executor::block_on(async move {
            let store = repo.store().clone();
            let parent = store.get_commit_async(&commit.parent).await;
            let base = parent.map_err(backend_err)?.tree();
            let mut tree = MergedTreeBuilder::new(base.clone());
            let mut symlinks = HashSet::new();
            for (path, entry) in entries {
                let value = match entry {
                    Entry::Removed => Merge::absent(),
                    Entry::File {
                        contents,
                        executable,
                    } => {
                        let id = store.write_file(&path, &mut &contents[..]).await;
                        Merge::normal(TreeValue::File {
                            id: id.map_err(backend_err)?,
                            executable,
                            copy_id: CopyId::placeholder(),
                        })
                    }
                    Entry::Symlink { target } => {
                        let id = store.write_symlink(&path, &target).await;
                        let id = id.map_err(backend_err)?;
                        symlinks.insert(id.to_bytes());
                        Merge::normal(TreeValue::Symlink(id))
                    }
                };
                tree.set_or_remove(path, value);
            }
            for (path, contents) in commit.files {
                let old = base.path_value(&path).await.map_err(backend_err)?;
                let executable = matches!(
                    old.as_resolved(),
                    Some(Some(TreeValue::File {
                        executable: true,
                        ..
                    }))
                );
                let id = store.write_file(&path, &mut &contents[..]).await;
                let file = TreeValue::File {
                    id: id.map_err(backend_err)?,
                    executable,
                    copy_id: CopyId::placeholder(),
                };
                tree.set_or_remove(path, Merge::normal(file));
            }
            let tree = tree.write_tree().await.map_err(backend_err)?;
            let mut tx = repo.start_transaction();
            let _signing = job::sign_with(&signer);
            let mut builder = tx
                .repo_mut()
                .new_commit(vec![commit.parent], tree)
                .set_description(commit.description)
                .set_author(signature.clone())
                .set_committer(signature)
                .set_sign_behavior(SignBehavior::Drop);
            if let Some(change_id) = commit.change_id {
                builder = builder.set_change_id(change_id);
            }
            let written = builder.write().await.map_err(backend_err)?;
            let mut objects = written_objects();
            // The job keeps every blob as a file, and the same blob may be both.
            let links: Vec<_> = objects
                .iter()
                .filter(|(_, id, _)| symlinks.contains(&id[..]))
                .map(|(_, id, target)| (ObjectKind::Symlink, id.clone(), target.clone()))
                .collect();
            objects.extend(links);
            Ok::<_, ApiError>((written.id().clone(), objects))
        })
    })
    .await?;

    let signed = server_signing::Signed {
        commit_id: id.hex(),
        originals: Vec::new(),
    };
    server_signing::record(&state.db, &project_id(&project), &author.id, &[signed]).await?;
    let mut packs = store(&project, &objects).await?;
    if !project.has_object(ObjectKind::Commit, parent.as_bytes()) {
        let hidden = project.storage.hidden_packs(project.id, parent.as_bytes());
        packs.extend(hidden.await?.ok_or_else(|| {
            ApiError::not_found("unknown_commit", format!("commit {parent} not found"))
        })?);
    }
    Ok(Written { id, packs })
}

/// The objects that the job on this thread wrote: `(kind, id, payload)`.
pub(crate) fn written_objects() -> Vec<(ObjectKind, Bytes, Bytes)> {
    job::current()
        .map(|job| job.scratch().objects())
        .unwrap_or_default()
}

/// Stores `objects` in a pack of `project`, and gives its ID, or none if there was nothing to store.
pub(crate) async fn store(
    project: &Project,
    objects: &[(ObjectKind, Bytes, Bytes)],
) -> ApiResult<Vec<String>> {
    if objects.is_empty() {
        return Ok(Vec::new());
    }
    let level = project.limits().compression_level;
    let mut writer = PackWriter::new();
    for (kind, id, payload) in objects {
        writer.push_object(*kind, id, payload, None, level)?;
    }
    let pack = Bytes::from(writer.finish_to_vec().0);
    let pack_id = ingest_pack(project, pack, &[]).await?.pack_id;
    Ok(Vec::from_iter((!pack_id.is_empty()).then_some(pack_id)))
}
