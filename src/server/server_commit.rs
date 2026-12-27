//! A commit that the server writes for a signed-in user: the first one of a project or a wiki, and
//! an edit on the web.
//!
//! [`write`] makes it ready to publish. The user is its author and its committer, and the server
//! signs it as their own work ([`crate::server::server_signing`]). Nothing is visible until the
//! caller publishes its packs with a ref. A commit that is never published is unreachable, as after
//! an upload that is never pushed.

use bytes::Bytes;
use jj_lib::backend::{ChangeId, CommitId, CopyId, TreeValue};
use jj_lib::merge::Merge;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::signing::SignBehavior;
use shelter_proto::pack::PackWriter;

use crate::AppState;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::ingest::ingest_pack;
use crate::server::proposals::merge::signature;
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
    /// The packs to publish with it.
    pub packs: Vec<String>,
}

/// Writes `commit` for `author` in the project of `snapshot`, which knows its parent. It fails
/// before that if the server can't sign.
pub(crate) async fn write(
    state: &AppState,
    snapshot: &Snapshot,
    author: &user::Model,
    commit: NewCommit,
) -> ApiResult<Written> {
    write_with_removals(state, snapshot, author, commit, Vec::new()).await
}

/// Like [`write`], also removing each path in `removals` from the tree.
pub(crate) async fn write_with_removals(
    state: &AppState,
    snapshot: &Snapshot,
    author: &user::Model,
    commit: NewCommit,
    removals: Vec<RepoPathBuf>,
) -> ApiResult<Written> {
    state.signer.ensure_current(&state.db).await?;
    let project = snapshot.project().clone();
    let repo = snapshot.repo().clone();
    let signature = signature(author);
    let signer = state.signer.clone();
    let timeout = project.limits().revset_timeout;
    let (id, objects) = job::run(&project, Some(timeout), move || {
        futures::executor::block_on(async move {
            let store = repo.store().clone();
            let parent = store.get_commit_async(&commit.parent).await;
            let base = parent.map_err(backend_err)?.tree();
            let mut tree = MergedTreeBuilder::new(base.clone());
            for path in removals {
                tree.set_or_remove(path, Merge::absent());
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
            let objects = job::current()
                .map(|job| job.scratch().objects())
                .unwrap_or_default();
            Ok::<_, ApiError>((written.id().clone(), objects))
        })
    })
    .await?;

    let signed = server_signing::Signed {
        commit_id: id.hex(),
        originals: Vec::new(),
    };
    server_signing::record(&state.db, &project_id(&project), &author.id, &[signed]).await?;
    let level = project.limits().compression_level;
    let mut writer = PackWriter::new();
    for (kind, id, payload) in &objects {
        writer.push_object(*kind, id, payload, None, level)?;
    }
    let pack = Bytes::from(writer.finish_to_vec().0);
    let pack_id = ingest_pack(&project, pack, &[]).await?.response.pack_id;
    let packs = Some(pack_id).filter(|id| !id.is_empty());
    Ok(Written {
        id,
        packs: packs.into_iter().collect(),
    })
}
