//! Saving an edit of a file that a user made on the web: as a commit on a bookmark, as a new
//! proposal, or on top of an open proposal. The wiki's editor uses it
//! ([`wiki_edit`](crate::server::wiki_edit)); nothing here is about wikis. An edit that Shelter
//! computes may change more files at once ([`FileEdit::more`]), such as `flake.nix` with its lock
//! file.
//!
//! [`save`] gives nobody more than a push of the same commit would:
//!
//! - **A bookmark** moves with [`Authority::Protocol`] and the caller's [`push_context`], so the
//!   rules of trunk and of pinned bookmarks hold, with signatures and conflicts.
//! - **A new proposal** is an anonymous one from [`service::create_locked`]. Everyone who can read
//!   the project can open one.
//! - **An open proposal** takes the edit from its author or a maintainer, as a push does. The
//!   commit goes on top, so it belongs to the last merge group, and it is a new change, which no
//!   approval covers. The source, `pr-N` or a bookmark, moves with [`Authority::Protocol`] too.
//!
//! The server signs the commit, so a project that wants the signature of a user on each change
//! takes none (`409 signature_required`, [`MergeRules::web_commits`]).
//!
//! # What the edit goes on top of
//!
//! The caller names the commit whose version of the file they edited ([`FileEdit::base`]). When the
//! bookmark or the proposal is somewhere else by now, [`Snapshot::since`] compares that file, and
//! each other one of the edit; one that changed is enough to refuse it:
//!
//! - It is the same in both commits: the edit goes on top of the current one. Changes of other
//!   files don't matter, as nobody has to merge anything.
//! - It has the edited text already: nothing is written (`409 no_changes`).
//! - It changed: the edit would undo the change, so it is refused (`409 stale_state`). A new
//!   proposal goes on top of the base instead, whose conflict its reviewers see, if the base is in
//!   the history of the bookmark. Else it would propose other people's commits too, so it is
//!   refused as well.
//!
//! # Retries
//!
//! The work runs in a task of its own ([`uninterrupted`]) under the project's [`indexer::lock`], so
//! a request that is dropped still finishes it. The commit is published last, and a proposal whose
//! commit can't be published is deleted again. So after a failure there is nothing, or all of it.
//!
//! The caller can't always tell which, so an edit has a key ([`FileEdit::key`]). The change ID of
//! its commit follows from the key, the user, the file, the base, and the place to save to. When the
//! place has or had a commit with that change ID and the same text, a request is a retry, and gives
//! the same answer without writing anything:
//!
//! - **A bookmark** has it in its history.
//! - **A proposal** has it as the head of one of its revisions, as each edit makes one. So it is
//!   also found after the proposal merged, in whatever way, or was closed.
//!
//! With another text, it is no retry, and no second commit gets the change ID: the edit is refused
//! (`409 stale_state`) until its author has seen the first one.
//!
//! [`MergeRules::web_commits`]: crate::server::projects::MergeRules::web_commits

use bytes::Bytes;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use sha2::{Digest as _, Sha256};
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;

use super::access::push_context;
use super::indexer;
#[cfg(test)]
use super::merge;
use super::merge::uninterrupted;
use super::rows;
use super::service;
use super::service::{AnonymousSource, CreateProposal, ProposalSource, Target};
use crate::AppState;
use crate::server::access;
use crate::server::auth;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::lock_update;
use crate::server::project::SERVER_CLIENT;
use crate::server::projects;
use crate::server::push::{self, Authority, PushContext};
use crate::server::repo::edit::Since;
use crate::server::repo::snapshot::Snapshot;
use crate::server::server_commit::{self, NewCommit, Written};
use crate::server::storage::ProjectPath;
use crate::server::typeid::UserId;

/// How often an edit starts again because someone pushed while it was written.
const ATTEMPTS: usize = 3;

/// Among how many of their newest proposals a retry finds the one that it opened.
const MAX_OPENED: u64 = 100;

/// An edit of one file.
#[derive(Clone, Debug)]
pub struct FileEdit {
    pub file: RepoPathBuf,
    /// The commit whose version of the file the user edited.
    pub base: CommitId,
    /// The whole file after the edit.
    pub contents: String,
    /// The other files that the edit changes, each with its whole contents.
    pub more: Vec<(RepoPathBuf, String)>,
    /// The description of the commit. Its first line is the title of a new proposal, and the rest
    /// its body. Empty for a default.
    pub message: String,
    /// The same for each try to save this edit (see the module documentation).
    pub key: String,
    /// The lock updater made it, so its commit may fetch private inputs and merge by itself
    /// ([`lock_update::only_updates`]).
    pub updater: bool,
}

/// Where an edit goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveTo {
    Bookmark(String),
    /// A new proposal to a bookmark.
    NewProposal(String),
    /// The open proposal `number`, which has to be one to the bookmark `to`.
    Proposal {
        number: i32,
        to: String,
    },
}

/// An edit that is published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub commit_id: CommitId,
    /// The proposal that has it.
    pub proposal: Option<i32>,
}

/// Test hooks of saving.
#[cfg(test)]
pub mod hooks {
    use std::sync::LazyLock;

    use crate::server::proposals::merge::hooks::Hooks;

    /// Runs right before an edit in the project with the key as its ID moves its bookmark or
    /// proposal, e.g. to push concurrently.
    pub static BEFORE_PUBLISH: Hooks<()> = LazyLock::new(Default::default);
}

/// Saves `edit` of `caller` to `to`, in the project at `path` (see the module documentation).
pub async fn save(
    state: &AppState,
    caller: &UserId,
    path: &ProjectPath,
    edit: FileEdit,
    to: SaveTo,
) -> ApiResult<Saved> {
    let (state, caller, path) = (state.clone(), caller.clone(), path.clone());
    uninterrupted(async move {
        let (target, _guard) = service::locked(&state, &path).await?;
        // Waiting for the lock can take as long as a merge.
        let caller = auth::active_user(&state, &caller).await?;
        access::readable(&state.db, &caller.id, path.as_str()).await?;
        if !projects::merge_rules(&state.db, &target.row)
            .await?
            .web_commits()
        {
            return Err(ApiError::conflict(
                "signature_required",
                format!(
                    "{path} takes only changes signed with a user's own key, so they have to be \
                     pushed"
                ),
            ));
        }
        // Settles a merge that was interrupted, and an edit whose indexing failed.
        indexer::index_locked(&state, &target.project, &target.row.id, None).await?;
        let save = Save {
            state: &state,
            target: &target,
            caller: &caller,
            edit: &edit,
        };
        let saved = match &to {
            SaveTo::Bookmark(name) => save.onto_bookmark(name).await,
            SaveTo::NewProposal(bookmark) => save.propose(bookmark).await,
            SaveTo::Proposal { number, to } => save.onto_proposal(*number, to).await,
        }?;
        tracing::info!(
            project = %path,
            user = %caller.id,
            file = edit.file.as_internal_file_string(),
            proposal = saved.proposal,
            "saved an edit"
        );
        state.live.touch(path.as_str()).await;
        Ok(saved)
    })
    .await
}

fn stale(message: impl Into<String>) -> ApiError {
    ApiError::conflict("stale_state", message)
}

fn commit_id(id: &Bytes) -> CommitId {
    CommitId::new(id.to_vec())
}

fn normal(id: &CommitId) -> Option<pb::RefTarget> {
    Some(pb::RefTarget::normal(Bytes::copy_from_slice(id.as_bytes())))
}

/// The ref that an edit moves.
struct Ref<'a> {
    kind: pb::RefKind,
    name: &'a str,
    /// The proposal whose source it is.
    proposal: Option<i32>,
}

impl Ref<'_> {
    /// The place that it is for [`Save::change_id`].
    fn place(&self) -> String {
        format!("{} {}", self.kind.noun(), self.name)
    }

    /// What a message calls it.
    fn noun(&self) -> String {
        match self.proposal {
            Some(number) => format!("proposal #{number}"),
            None => self.name.to_owned(),
        }
    }
}

struct Save<'a> {
    state: &'a AppState,
    target: &'a Target,
    caller: &'a user::Model,
    edit: &'a FileEdit,
}

impl FileEdit {
    /// Every file that the edit changes, with its contents.
    fn files(&self) -> impl Iterator<Item = (&RepoPathBuf, &String)> {
        let more = self.more.iter().map(|(file, contents)| (file, contents));
        std::iter::once((&self.file, &self.contents)).chain(more)
    }
}

impl Save<'_> {
    fn file(&self) -> &str {
        self.edit.file.as_internal_file_string()
    }

    /// The change ID of the edit at the place `to`.
    fn change_id(&self, snapshot: &Snapshot, to: &str) -> ChangeId {
        let mut hash = Sha256::new();
        for part in [
            self.edit.key.as_bytes(),
            self.caller.id.as_str().as_bytes(),
            self.file().as_bytes(),
            self.edit.base.as_bytes(),
            to.as_bytes(),
        ] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        let mut id = hash.finalize().to_vec();
        id.truncate(snapshot.repo().store().change_id_length());
        ChangeId::new(id)
    }

    /// Compares the files in `commit` with the edit.
    async fn since(&self, snapshot: &Snapshot, commit: &CommitId) -> ApiResult<Since> {
        let mut all = Since::Edited;
        for (file, contents) in self.edit.files() {
            match (snapshot.since(&self.edit.base, commit, file, contents)).await? {
                Since::Edited => {}
                Since::Same => all = Since::Same,
                Since::Changed => return Ok(Since::Changed),
            }
        }
        Ok(all)
    }

    fn no_changes(&self, place: &str) -> ApiError {
        let message = format!("{:?} has this text already on {place}", self.file());
        ApiError::conflict("no_changes", message)
    }

    /// The visible commits with the change ID `change`.
    async fn commits_of(&self, snapshot: &Snapshot, change: &ChangeId) -> ApiResult<Vec<CommitId>> {
        let revset = format!("change_id({})", change.reverse_hex());
        let found = snapshot.evaluate(&revset, 0, 8).await?;
        Ok(found.items.into_iter().map(|commit| commit.id).collect())
    }

    /// Writes the commit on top of `parent`, with the change ID `change`.
    async fn write(
        &self,
        snapshot: &Snapshot,
        parent: &CommitId,
        change: ChangeId,
    ) -> ApiResult<(Written, String)> {
        let old = snapshot.editable(parent, &self.edit.file).await?;
        for (file, _) in &self.edit.more {
            snapshot.editable(parent, file).await?;
        }
        let message = match self.edit.message.trim() {
            "" => {
                let verb = if old.is_some() { "Edit" } else { "Add" };
                format!("{verb} {}", self.file())
            }
            message => message.to_owned(),
        };
        let commit = NewCommit {
            parent: parent.clone(),
            files: (self.edit.files())
                .map(|(file, contents)| (file.clone(), Bytes::from(contents.clone())))
                .collect(),
            description: format!("{message}\n"),
            change_id: Some(change),
        };
        let written = server_commit::write(self.state, snapshot, self.caller, commit).await?;
        if self.edit.updater {
            // Before anyone sees the commit, as its checks can start right after.
            let project = &self.target.row.id;
            lock_update::record_update(&self.state.db, project, &written.id).await?;
        }
        Ok((written, message))
    }

    async fn onto_bookmark(&self, name: &str) -> ApiResult<Saved> {
        let onto = Ref {
            kind: pb::RefKind::Bookmark,
            name,
            proposal: None,
        };
        self.push(&onto).await
    }

    async fn onto_proposal(&self, number: i32, to: &str) -> ApiResult<Saved> {
        let row = service::find(self.state, self.target, number).await?;
        service::authorize(self.state, self.target, &row, self.caller).await?;
        let proposal = &row.proposal;
        if proposal.to_bookmark != to {
            return Err(ApiError::conflict(
                "other_bookmark",
                format!(
                    "proposal #{number} goes to {}, and the edit is for {to}",
                    proposal.to_bookmark
                ),
            ));
        }
        let onto = Ref {
            kind: rows::source_kind(proposal),
            name: &proposal.source_ref,
            proposal: Some(number),
        };
        let snapshot = self
            .state
            .registry
            .snapshot(&self.target.project.key)
            .await?;
        let change = self.change_id(&snapshot, &onto.place());
        let heads = rows::revisions(&self.state.db, &proposal.id).await?;
        let heads = heads.iter().map(|revision| &*revision.head_commit_id);
        if let Some(saved) = self.saved_in(&snapshot, &row, heads, &change).await? {
            return Ok(saved);
        }
        service::ensure_mutable(&row, true)?;
        self.push(&onto).await
    }

    /// What an earlier try of the edit saved to the proposal `row`, whose revisions have the
    /// `heads`, oldest first, as the commit with the change ID `change`.
    async fn saved_in(
        &self,
        snapshot: &Snapshot,
        row: &rows::Row,
        heads: impl Iterator<Item = &str>,
        change: &ChangeId,
    ) -> ApiResult<Option<Saved>> {
        let heads = heads.map(rows::commit_id).collect::<ApiResult<Vec<_>>>()?;
        let FileEdit { file, contents, .. } = self.edit;
        let Some((commit_id, same)) = snapshot.find_edit(heads, change, file, contents).await?
        else {
            return Ok(None);
        };
        let number = row.number;
        if same {
            return Ok(Some(Saved {
                commit_id,
                proposal: Some(number),
            }));
        }
        let add = if row.is_active() {
            "; add this one to it"
        } else {
            ""
        };
        Err(stale(format!(
            "an earlier version of this edit is in proposal #{number} already{add}"
        )))
    }

    /// Puts the edit on top of `onto`, as a push by the caller.
    async fn push(&self, onto: &Ref<'_>) -> ApiResult<Saved> {
        let project = &self.target.project;
        let context = push_context(&self.state.db, &self.target.row.id, self.caller).await?;
        if onto.kind == pb::RefKind::Bookmark
            && let Some(refusal) = push::move_refusal(project, &context, onto.name).await?
        {
            return Err(refusal);
        }
        for _ in 0..ATTEMPTS {
            if let Some(commit_id) = self.try_push(onto, &context).await? {
                return Ok(Saved {
                    commit_id,
                    proposal: onto.proposal,
                });
            }
        }
        Err(stale(format!(
            "{} kept moving while the edit was saved; try again",
            onto.noun()
        )))
    }

    /// One try of [`Save::push`]; `None` if someone else moved the ref in the meantime.
    async fn try_push(&self, onto: &Ref<'_>, context: &PushContext) -> ApiResult<Option<CommitId>> {
        let project = &self.target.project;
        let (snapshot, view) = service::snapshot_view(self.state, project).await?;
        let head = match onto.kind {
            pb::RefKind::Bookmark => service::bookmark_head(&view, onto.name)?,
            kind => rows::view_target(&view, kind, onto.name)
                .and_then(pb::RefTarget::as_normal)
                .ok_or_else(|| {
                    let message = format!("the commits of {} can't be read", onto.noun());
                    ApiError::conflict("source_missing", message)
                })?,
        };
        let head = commit_id(head);
        let change = self.change_id(&snapshot, &onto.place());
        for commit in self.commits_of(&snapshot, &change).await? {
            if !snapshot.is_ancestor(&commit, &head).await? {
                continue;
            }
            if self.since(&snapshot, &commit).await? == Since::Edited {
                return Ok(Some(commit));
            }
            return Err(stale(format!(
                "an earlier version of this edit is on {} already",
                onto.noun()
            )));
        }
        match self.since(&snapshot, &head).await? {
            Since::Same => {}
            Since::Edited => return Err(self.no_changes(&onto.noun())),
            Since::Changed => {
                return Err(stale(match onto.proposal {
                    Some(number) => {
                        format!(
                            "proposal #{number} has another version of {:?}",
                            self.file()
                        )
                    }
                    None => format!(
                        "{:?} changed on {} since you opened it",
                        self.file(),
                        onto.name
                    ),
                }));
            }
        }
        let (Written { id, packs }, _) = self.write(&snapshot, &head, change).await?;
        #[cfg(test)]
        merge::hooks::run(&hooks::BEFORE_PUBLISH, self.target.row.id.as_str()).await;
        let update = pb::RefUpdate {
            name: onto.name.to_owned(),
            expected: normal(&head),
            new_target: normal(&id),
            force: false,
        };
        let response = push::publish(
            project,
            push::Publish {
                packs,
                pack: Bytes::new(),
                updates: vec![(onto.kind, update)],
                pins: Vec::new(),
                description: format!("edit {}", self.file()),
                client: SERVER_CLIENT.to_owned(),
                context,
                authority: Authority::Protocol,
            },
        )
        .await?;
        if !response.accepted {
            let moved = |result: &pb::RefUpdateResult| result.outcome() == Outcome::Stale;
            if response.results.iter().any(moved) {
                return Ok(None);
            }
            return Err(service::rejection(&response));
        }
        service::advance_projects_row(self.state, project).await;
        project.compact_soon();
        let actor = indexer::Actor {
            op_seq: response.op_seq,
            user: self.caller.id.clone(),
        };
        service::index(self.state, project, &self.target.row.id, Some(&actor)).await;
        Ok(Some(id))
    }

    /// Opens a proposal of the edit to `bookmark`.
    async fn propose(&self, bookmark: &str) -> ApiResult<Saved> {
        let (snapshot, view) = service::snapshot_view(self.state, &self.target.project).await?;
        let tip = commit_id(service::bookmark_head(&view, bookmark)?);
        let change = self.change_id(&snapshot, &format!("proposal to {bookmark}"));
        if let Some(saved) = self.proposed(&snapshot, bookmark, &change).await? {
            return Ok(saved);
        }
        let base = &self.edit.base;
        let parent = match self.since(&snapshot, &tip).await? {
            Since::Same => &tip,
            Since::Edited => return Err(self.no_changes(bookmark)),
            Since::Changed if snapshot.is_ancestor(base, &tip).await? => base,
            Since::Changed => {
                return Err(stale(format!(
                    "{:?} changed on {bookmark}, which doesn't have the version that you edited \
                     in its history",
                    self.file()
                )));
            }
        };
        let (Written { id, packs }, message) = self.write(&snapshot, parent, change).await?;
        let (title, body) = message.split_once('\n').unwrap_or((&message, ""));
        let input = CreateProposal {
            title: title.to_owned(),
            body: body.trim().to_owned(),
            to_bookmark: Some(bookmark.to_owned()),
            draft: false,
            cuts: Vec::new(),
            closes: Vec::new(),
            source: ProposalSource::Anonymous(AnonymousSource {
                head_commit_id: id.hex(),
                packs,
            }),
        };
        let number = service::create_locked(
            self.state,
            self.caller,
            self.target,
            input,
            push::Proof::Own,
        )
        .await?;
        Ok(Saved {
            commit_id: id,
            proposal: Some(number),
        })
    }

    /// The proposal that an earlier try of this edit opened, in whatever state it is now.
    async fn proposed(
        &self,
        snapshot: &Snapshot,
        bookmark: &str,
        change: &ChangeId,
    ) -> ApiResult<Option<Saved>> {
        let (project, author) = (&self.target.row.id, &self.caller.id);
        let opened = rows::opened(&self.state.db, project, author, bookmark, MAX_OPENED).await?;
        for (row, head) in &opened {
            let heads = std::iter::once(head.as_str());
            if let Some(saved) = self.saved_in(snapshot, row, heads, change).await? {
                return Ok(Some(saved));
            }
        }
        Ok(None)
    }
}
