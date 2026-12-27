//! `ShelterBackend`: jj's commit backend over a hosted [`Project`].
//!
//! Reads come from the project: commits from its [`CommitGraph`](crate::server::graph::CommitGraph)
//! (decoded like jj's Git backend decodes them, see `shelter_proto::git`), trees and files from
//! its packs. Objects jj writes while it merges or rebases go to the scratch [`Session`] of the
//! current [job](super::job), keyed by their Git object IDs, which reads consult after the
//! project. They are never published, and they are gone when the job ends; writing outside a
//! job fails.
//!
//! Every read checks the current job ([`job::check`]), so a cancelled or timed-out job stops at
//! its next read.
//!
//! The backend holds the project weakly: the project owns its jj repository (see
//! [`JjCache`](super::jj_repo::JjCache)), whose store owns this backend.
//!
//! [`Session`]: super::job::Session

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Weak;
use std::task::Poll;
use std::time::SystemTime;

use async_trait::async_trait;
use bytes::Bytes;
use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::io::Cursor;
use futures::stream;
use futures::stream::BoxStream;
use jj_lib::backend::Backend;
use jj_lib::backend::BackendError;
use jj_lib::backend::BackendResult;
use jj_lib::backend::ChangeId;
use jj_lib::backend::Commit;
use jj_lib::backend::CommitId;
use jj_lib::backend::CopyHistory;
use jj_lib::backend::CopyId;
use jj_lib::backend::CopyRecord;
use jj_lib::backend::FileId;
use jj_lib::backend::MillisSinceEpoch;
use jj_lib::backend::RelatedCopy;
use jj_lib::backend::SecureSig;
use jj_lib::backend::Signature;
use jj_lib::backend::SigningFn;
use jj_lib::backend::SymlinkId;
use jj_lib::backend::Timestamp;
use jj_lib::backend::Tree;
use jj_lib::backend::TreeId;
use jj_lib::backend::TreeValue;
use jj_lib::backend::make_root_commit;
use jj_lib::index::Index;
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::repo_path::RepoPathComponentBuf;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pb;
use shelter_proto::pb::tree_entry::Value;
use shelter_proto::walk::MAX_PATH_BYTES;
use shelter_proto::walk::MAX_TREE_DEPTH;

use crate::server::error::ApiError;
use crate::server::project::Project;
use crate::server::repo::job;

/// The name jj records for this backend in `store/type`.
pub const BACKEND_NAME: &str = "shelter";

/// Memory that jj takes for an entry of a folder, besides its path.
const ENTRY_BYTES: u64 = 400;

/// jj's commit backend over one project.
pub struct ShelterBackend {
    project: Weak<Project>,
    format: pb::ObjectFormat,
    root_commit_id: CommitId,
    root_change_id: ChangeId,
    empty_tree_id: TreeId,
}

impl fmt::Debug for ShelterBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key = self
            .project
            .upgrade()
            .map(|project| project.key.to_string());
        f.debug_struct("ShelterBackend")
            .field("project", &key)
            .finish_non_exhaustive()
    }
}

impl ShelterBackend {
    pub fn new(project: &Arc<Project>) -> Self {
        let format = project.format().clone();
        Self {
            project: Arc::downgrade(project),
            root_commit_id: CommitId::from_bytes(&format.root_commit_id),
            root_change_id: ChangeId::from_bytes(&format.root_change_id),
            empty_tree_id: TreeId::from_bytes(&format.empty_tree_id),
            format,
        }
    }

    /// The project whose objects it reads.
    pub fn project(&self) -> BackendResult<Arc<Project>> {
        self.project
            .upgrade()
            .ok_or_else(|| BackendError::Other("the project was unloaded".into()))
    }

    fn id_len(&self) -> usize {
        self.format.object_id_length as usize
    }

    /// Checks the length of an ID, and that the current job may go on.
    fn check_id(&self, id: &[u8], object_type: &str) -> BackendResult<()> {
        job::check().map_err(|err| BackendError::Other(err.into()))?;
        if id.len() == self.id_len() {
            return Ok(());
        }
        Err(BackendError::InvalidHashLength {
            expected: self.id_len(),
            actual: id.len(),
            object_type: object_type.to_owned(),
            hash: hex::encode(id),
        })
    }

    /// An object the current job wrote.
    fn scratch(kind: ObjectKind, id: &[u8]) -> Option<Bytes> {
        job::current().and_then(|job| job.scratch().get(kind, id))
    }

    /// Counts the blob `id` of `path`, which jj is about to read, for the current job.
    async fn count(&self, path: &RepoPath, id: &[u8]) -> BackendResult<()> {
        let Some(job) = job::current() else {
            return Ok(());
        };
        let project = self.project()?;
        let stored = Self::stored_blob_kind(&project, id).await;
        let size = match stored.map_err(|err| read_err(ObjectKind::File, id, err))? {
            Some(kind) => {
                (project.payload_size(kind, id).await).map_err(|err| read_err(kind, id, err))?
            }
            // If it is nowhere, the read says so.
            None => Self::scratch(ObjectKind::File, id).map_or(0, |payload| payload.len() as u64),
        };
        job.read(path, size)
    }

    /// The payload of an object, from the project if it has it, else from the scratch session.
    /// Blobs are looked up under both kinds, since one Git blob may be stored as either.
    async fn read_object(&self, kind: ObjectKind, id: &[u8]) -> BackendResult<Bytes> {
        let project = self.project()?;
        let kinds: &[ObjectKind] = match kind {
            ObjectKind::File | ObjectKind::Symlink => &[ObjectKind::File, ObjectKind::Symlink],
            ObjectKind::Commit => &[ObjectKind::Commit],
            ObjectKind::Tree => &[ObjectKind::Tree],
        };
        let stored = Self::stored_kind(&project, kinds, id).await;
        match stored.map_err(|err| read_err(kind, id, err))? {
            Some(stored) => project
                .read_payload(None, stored, id)
                .await
                .map_err(|err| read_err(kind, id, err)),
            None => Self::scratch(kind, id).ok_or_else(|| not_found(kind, id)),
        }
    }

    /// The backend of `store`: every jj store of this server has a [`ShelterBackend`].
    pub fn of(store: &jj_lib::store::Store) -> &Self {
        store
            .backend_impl()
            .expect("the jj stores of the server use ShelterBackend")
    }

    /// The kind a blob is stored under in the project, if the project has it.
    pub(crate) async fn stored_blob_kind(
        project: &Project,
        id: &[u8],
    ) -> Result<Option<ObjectKind>, ApiError> {
        Self::stored_kind(project, &[ObjectKind::File, ObjectKind::Symlink], id).await
    }

    /// The one of `kinds` that the project has the object `id` under. `None` for one that the current
    /// job wrote, or that is nowhere.
    async fn stored_kind(
        project: &Project,
        kinds: &[ObjectKind],
        id: &[u8],
    ) -> Result<Option<ObjectKind>, ApiError> {
        if let Some(&kind) = kinds.iter().find(|&&kind| project.can_read(kind, id)) {
            return Ok(Some(kind));
        }
        if kinds.iter().any(|&kind| Self::scratch(kind, id).is_some()) {
            return Ok(None);
        }
        Ok(project.recall(kinds, id).await?.map(|(kind, _)| kind))
    }

    /// The size of the file `id`, from the header of its frame: nothing is decoded.
    pub async fn file_size(&self, id: &FileId) -> BackendResult<u64> {
        self.check_id(id.as_bytes(), "file")?;
        let project = self.project()?;
        let id = id.as_bytes();
        let stored = Self::stored_blob_kind(&project, id).await;
        match stored.map_err(|err| read_err(ObjectKind::File, id, err))? {
            Some(kind) => project
                .payload_size(kind, id)
                .await
                .map_err(|err| read_err(ObjectKind::File, id, err)),
            None => Self::scratch(ObjectKind::File, id)
                .map(|payload| payload.len() as u64)
                .ok_or_else(|| not_found(ObjectKind::File, id)),
        }
    }

    /// At most the first `max` bytes of the file `id`, and its size. A file over `max` bytes is
    /// decoded no further than that.
    pub async fn read_file_head(&self, id: &FileId, max: usize) -> BackendResult<(Bytes, u64)> {
        self.check_id(id.as_bytes(), "file")?;
        let project = self.project()?;
        let id = id.as_bytes();
        let stored = Self::stored_blob_kind(&project, id).await;
        match stored.map_err(|err| read_err(ObjectKind::File, id, err))? {
            Some(kind) => project
                .read_payload_head(kind, id, max)
                .await
                .map_err(|err| read_err(ObjectKind::File, id, err)),
            None => Self::scratch(ObjectKind::File, id)
                .map(|payload| {
                    let size = payload.len() as u64;
                    (payload.slice(..payload.len().min(max)), size)
                })
                .ok_or_else(|| not_found(ObjectKind::File, id)),
        }
    }

    /// The whole content of the file `id`, shared with the payload cache rather than copied.
    pub async fn read_file_bytes(&self, id: &FileId) -> BackendResult<Bytes> {
        self.check_id(id.as_bytes(), "file")?;
        self.read_object(ObjectKind::File, id.as_bytes()).await
    }

    async fn read_pb_tree(&self, id: &[u8]) -> BackendResult<Arc<pb::Tree>> {
        let project = self.project()?;
        let id = Bytes::copy_from_slice(id);
        let stored = Self::stored_kind(&project, &[ObjectKind::Tree], &id).await;
        let stored = stored.map_err(|err| read_err(ObjectKind::Tree, &id, err))?;
        if stored.is_some() {
            let of_tree = id.clone();
            let mut read = Box::pin(async move { project.read_tree(None, &of_tree).await });
            // jj reads trees ahead of what it diffs, and doesn't go on with those reads while it
            // waits for a file. As a task of its own, a read that has to wait never keeps the
            // database connection that the file needs.
            let tree = match futures::poll!(&mut read) {
                Poll::Ready(tree) => tree,
                Poll::Pending => (tokio::spawn(read).await)
                    .map_err(|err| read_err(ObjectKind::Tree, &id, err.to_string()))?,
            };
            return tree.map_err(|err| read_err(ObjectKind::Tree, &id, err));
        }
        let payload =
            Self::scratch(ObjectKind::Tree, &id).ok_or_else(|| not_found(ObjectKind::Tree, &id))?;
        let tree = git::decode_tree(&payload, self.id_len())
            .map_err(|err| read_err(ObjectKind::Tree, &id, err.to_string()))?;
        Ok(Arc::new(tree))
    }

    /// Keeps a written object in the current job's scratch session, unless the project already
    /// has it.
    fn keep(&self, kind: ObjectKind, payload: Vec<u8>) -> BackendResult<Vec<u8>> {
        let project = self.project()?;
        let id =
            git::object_id(kind, &payload, self.id_len()).map_err(|err| write_err(kind, err))?;
        if project.has_object(kind, &id) {
            return Ok(id);
        }
        let job = job::current().ok_or_else(|| {
            write_err(
                kind,
                "jj may only write objects inside a job (see `crate::server::repo::job`)",
            )
        })?;
        job.scratch().insert(kind, &id, Bytes::from(payload))?;
        Ok(id)
    }

    /// The signature of the raw commit `id`: prefetched by the current job, or read now.
    async fn secure_sig(&self, id: &[u8]) -> BackendResult<Option<SecureSig>> {
        if let Some(signature) = job::current().and_then(|job| job.signature(id)) {
            return Ok(signature);
        }
        let payload = self.read_object(ObjectKind::Commit, id).await?;
        signature_of(&payload)
    }

    fn to_commit(&self, commit: &pb::Commit, secure_sig: Option<SecureSig>) -> Commit {
        let labels = if commit.conflict_labels.is_empty() {
            Merge::resolved(String::new())
        } else {
            Merge::from_vec(commit.conflict_labels.clone())
        };
        Commit {
            parents: commit
                .parents
                .iter()
                .map(|id| CommitId::from_bytes(id))
                .collect(),
            predecessors: vec![],
            root_tree: Merge::from_vec(
                commit
                    .root_tree
                    .iter()
                    .map(|id| TreeId::from_bytes(id))
                    .collect::<Vec<_>>(),
            ),
            conflict_labels: labels,
            change_id: ChangeId::from_bytes(&commit.change_id),
            description: commit.description.clone(),
            author: signature(commit.author.as_ref()),
            committer: signature(commit.committer.as_ref()),
            secure_sig,
        }
    }
}

fn signature_of(payload: &[u8]) -> BackendResult<Option<SecureSig>> {
    Ok(git::commit_signature(payload)
        .map_err(|err| BackendError::Other(err.into()))?
        .map(|(data, sig)| SecureSig { data, sig }))
}

fn signature(signature: Option<&pb::Signature>) -> Signature {
    let signature = signature.cloned().unwrap_or_default();
    Signature {
        name: signature.name,
        email: signature.email,
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(signature.timestamp_millis),
            tz_offset: signature.tz_offset_minutes,
        },
    }
}

fn to_pb_signature(signature: &Signature) -> pb::Signature {
    pb::Signature {
        name: signature.name.clone(),
        email: signature.email.clone(),
        timestamp_millis: signature.timestamp.timestamp.0,
        tz_offset_minutes: signature.timestamp.tz_offset,
    }
}

fn not_found(kind: ObjectKind, id: &[u8]) -> BackendError {
    BackendError::ObjectNotFound {
        object_type: kind.name().to_owned(),
        hash: hex::encode(id),
        source: format!("{kind} {} is not in the project", hex::encode(id)).into(),
    }
}

fn read_err(kind: ObjectKind, id: &[u8], err: impl Into<ReadError>) -> BackendError {
    match err.into() {
        ReadError::Api(err) if err.code == "object_not_found" => not_found(kind, id),
        err => BackendError::ReadObject {
            object_type: kind.name().to_owned(),
            hash: hex::encode(id),
            source: err.into(),
        },
    }
}

fn write_err(
    kind: ObjectKind,
    err: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> BackendError {
    BackendError::WriteObject {
        object_type: kind.name(),
        source: err.into(),
    }
}

fn no_copies() -> BackendError {
    BackendError::Unsupported("The Shelter backend doesn't support tracked copies".to_owned())
}

/// A failed read: from the project, or a malformed object.
#[derive(Debug, thiserror::Error)]
enum ReadError {
    #[error(transparent)]
    Api(ApiError),
    #[error("{0}")]
    Malformed(String),
}

impl From<ApiError> for ReadError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

impl From<String> for ReadError {
    fn from(err: String) -> Self {
        Self::Malformed(err)
    }
}

#[async_trait]
impl Backend for ShelterBackend {
    fn name(&self) -> &str {
        BACKEND_NAME
    }

    fn commit_id_length(&self) -> usize {
        self.id_len()
    }

    fn change_id_length(&self) -> usize {
        self.format.change_id_length as usize
    }

    fn root_commit_id(&self) -> &CommitId {
        &self.root_commit_id
    }

    fn root_change_id(&self) -> &ChangeId {
        &self.root_change_id
    }

    fn empty_tree_id(&self) -> &TreeId {
        &self.empty_tree_id
    }

    fn concurrency(&self) -> usize {
        // Reads of uncached objects are storage requests (S3 included); a few may overlap.
        4
    }

    async fn read_file(
        &self,
        path: &RepoPath,
        id: &FileId,
    ) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        self.check_id(id.as_bytes(), "file")?;
        let job = job::current();
        let version = job.as_ref().and_then(|job| job.next_version(path));
        self.count(path, id.as_bytes()).await?;
        let payload = self.read_object(ObjectKind::File, id.as_bytes()).await?;
        if let (Some(job), Some(version)) = (job, version) {
            job.version(path, version, payload.clone())?;
        }
        Ok(Box::pin(Cursor::new(payload)))
    }

    async fn write_file(
        &self,
        _path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        let mut bytes = Vec::new();
        contents
            .read_to_end(&mut bytes)
            .await
            .map_err(|err| write_err(ObjectKind::File, err.to_string()))?;
        Ok(FileId::new(self.keep(ObjectKind::File, bytes)?))
    }

    async fn read_symlink(&self, path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        self.check_id(id.as_bytes(), "symlink")?;
        self.count(path, id.as_bytes()).await?;
        let payload = self.read_object(ObjectKind::Symlink, id.as_bytes()).await?;
        String::from_utf8(payload.to_vec()).map_err(|err| BackendError::InvalidUtf8 {
            object_type: "symlink".to_owned(),
            hash: id.hex(),
            source: err.utf8_error(),
        })
    }

    async fn write_symlink(&self, _path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        let id = self.keep(ObjectKind::Symlink, target.as_bytes().to_vec())?;
        Ok(SymlinkId::new(id))
    }

    async fn read_copy(&self, _id: &CopyId) -> BackendResult<CopyHistory> {
        Err(no_copies())
    }

    async fn write_copy(&self, _contents: &CopyHistory) -> BackendResult<CopyId> {
        Err(no_copies())
    }

    async fn get_related_copies(&self, _copy_id: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        Err(no_copies())
    }

    async fn read_tree(&self, path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        if *id == self.empty_tree_id {
            return Ok(Tree::default());
        }
        self.check_id(id.as_bytes(), "tree")?;
        // A push refuses such trees. One that is stored anyway must not fill the memory with the
        // whole path that jj keeps for each entry.
        if path.as_internal_file_string().len() > MAX_PATH_BYTES as usize
            || path.components().count() > MAX_TREE_DEPTH as usize
        {
            return Err(read_err(
                ObjectKind::Tree,
                id.as_bytes(),
                format!(
                    "its path is longer than {MAX_PATH_BYTES} bytes or has more than \
                     {MAX_TREE_DEPTH} folders"
                ),
            ));
        }
        let tree = self.read_pb_tree(id.as_bytes()).await?;
        if let Some(job) = job::current() {
            let entry = |entry: &pb::TreeEntry| (entry.name.len() + self.id_len()) as u64;
            job.read(path, tree.entries.iter().map(entry).sum())?;
            // jj keeps the whole path of each entry that it lists or compares.
            let each = (path.as_internal_file_string().len() as u64) + ENTRY_BYTES;
            let listed = |entry: &pb::TreeEntry| each + entry.name.len() as u64;
            let bytes = tree.entries.iter().map(listed).sum();
            job.read_folder(bytes)?;
            self.project()?.jj.read_folder(bytes);
        }
        let mut entries = tree
            .entries
            .iter()
            .map(|entry| {
                let name = RepoPathComponentBuf::new(entry.name.clone())
                    .map_err(|err| read_err(ObjectKind::Tree, id.as_bytes(), err.to_string()))?;
                let value = match &entry.value {
                    Some(Value::File(file)) => TreeValue::File {
                        id: FileId::from_bytes(&file.id),
                        executable: file.executable,
                        copy_id: CopyId::placeholder(),
                    },
                    Some(Value::SymlinkId(id)) => TreeValue::Symlink(SymlinkId::from_bytes(id)),
                    Some(Value::TreeId(id)) => TreeValue::Tree(TreeId::from_bytes(id)),
                    Some(Value::SubmoduleId(id)) => {
                        TreeValue::GitSubmodule(CommitId::from_bytes(id))
                    }
                    None => {
                        return Err(read_err(
                            ObjectKind::Tree,
                            id.as_bytes(),
                            format!("entry {:?} has no value", entry.name),
                        ));
                    }
                };
                Ok((name, value))
            })
            .collect::<BackendResult<Vec<_>>>()?;
        // Git sorts a directory as if its name ended in `/`; jj sorts by name.
        if !entries.is_sorted_by(|(a, _), (b, _)| a < b) {
            entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        }
        Ok(Tree::from_sorted_entries(entries))
    }

    async fn write_tree(&self, _path: &RepoPath, contents: &Tree) -> BackendResult<TreeId> {
        let entries = contents
            .entries()
            .map(|entry| {
                let value = match entry.value() {
                    TreeValue::File {
                        id,
                        executable,
                        copy_id: _,
                    } => Value::File(pb::File {
                        id: Bytes::copy_from_slice(id.as_bytes()),
                        executable: *executable,
                    }),
                    TreeValue::Symlink(id) => {
                        Value::SymlinkId(Bytes::copy_from_slice(id.as_bytes()))
                    }
                    TreeValue::Tree(id) => Value::TreeId(Bytes::copy_from_slice(id.as_bytes())),
                    TreeValue::GitSubmodule(id) => {
                        Value::SubmoduleId(Bytes::copy_from_slice(id.as_bytes()))
                    }
                };
                pb::TreeEntry {
                    name: entry.name().as_internal_str().to_owned(),
                    value: Some(value),
                }
            })
            .collect();
        let payload = git::encode_tree(&pb::Tree { entries })
            .map_err(|err| write_err(ObjectKind::Tree, err))?;
        Ok(TreeId::new(self.keep(ObjectKind::Tree, payload)?))
    }

    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        if *id == self.root_commit_id {
            return Ok(make_root_commit(
                self.root_change_id.clone(),
                self.empty_tree_id.clone(),
            ));
        }
        self.check_id(id.as_bytes(), "commit")?;
        let project = self.project()?;
        if let Some(commit) = project.with_graph(|graph| graph.commit(id.as_bytes()).cloned()) {
            let secure_sig = if commit.signed {
                self.secure_sig(id.as_bytes()).await?
            } else {
                None
            };
            return Ok(self.to_commit(&commit, secure_sig));
        }
        let Some(payload) = Self::scratch(ObjectKind::Commit, id.as_bytes()) else {
            // Not one that the graph shows: the commit of a hidden ref, or none.
            let hidden = project.hidden_commit(id.as_bytes()).await;
            let hidden = hidden
                .map_err(|err| read_err(ObjectKind::Commit, id.as_bytes(), err))?
                .ok_or_else(|| not_found(ObjectKind::Commit, id.as_bytes()))?;
            let secure_sig = if hidden.signed {
                self.secure_sig(id.as_bytes()).await?
            } else {
                None
            };
            return Ok(self.to_commit(&hidden, secure_sig));
        };
        let commit = git::decode_commit(id.as_bytes(), &payload, &self.format)
            .map_err(|err| read_err(ObjectKind::Commit, id.as_bytes(), err.to_string()))?;
        let secure_sig = if commit.signed {
            signature_of(&payload)?
        } else {
            None
        };
        Ok(self.to_commit(&commit, secure_sig))
    }

    /// Encodes the commit like jj's Git backend and keeps it, with the objects the encoding
    /// needs, in the job's scratch session. While [`job::sign_with`] is in effect, the commit is
    /// signed with the server's key.
    ///
    /// Returns the commit as it reads back, which differs from what jj's Git backend returns in
    /// two ways: `predecessors` is empty (this backend keeps no metadata beside the Git object,
    /// so jj's `record-predecessors-in-commit` has no effect), and the author's timestamp is
    /// truncated to whole seconds like the committer's (the Git backend truncates only the
    /// committer's in its return value, though both are written in seconds).
    async fn write_commit(
        &self,
        contents: Commit,
        sign_with: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        if contents.secure_sig.is_some() {
            return Err(BackendError::Other(
                "commit.secure_sig was set when writing a commit".into(),
            ));
        }
        if sign_with.is_some() {
            // Shelter's settings configure no signing backend, so jj never asks for this.
            return Err(BackendError::Unsupported(
                "The Shelter backend signs commits only with the server's key".to_owned(),
            ));
        }
        fn ids<'a>(ids: impl Iterator<Item = &'a [u8]>) -> Vec<Bytes> {
            ids.map(Bytes::copy_from_slice).collect()
        }
        let labels = if contents.conflict_labels.is_resolved() {
            vec![]
        } else {
            contents.conflict_labels.iter().cloned().collect()
        };
        let commit = pb::Commit {
            parents: ids(contents.parents.iter().map(|id| id.as_bytes())),
            root_tree: ids(contents.root_tree.iter().map(|id| id.as_bytes())),
            extra_trees: vec![],
            conflict_labels: labels,
            change_id: Bytes::copy_from_slice(contents.change_id.as_bytes()),
            description: contents.description,
            author: Some(to_pb_signature(&contents.author)),
            committer: Some(to_pb_signature(&contents.committer)),
            signed: false,
        };
        let first_tree = match commit.root_tree.as_slice() {
            [_] | [] => None,
            [first, ..] => Some(self.read_pb_tree(first).await?),
        };
        let encoded = git::encode_commit(&commit, &self.format, first_tree.as_deref())
            .map_err(|err| write_err(ObjectKind::Commit, err))?;
        for (kind, payload) in encoded.extra_objects {
            self.keep(kind, payload)?;
        }
        let mut payload = encoded.payload;
        let mut secure_sig = None;
        if let Some(signer) = job::current().and_then(|job| job.signer()) {
            let sig = signer
                .sign(&payload)
                .map_err(|err| write_err(ObjectKind::Commit, err))?;
            payload = git::add_commit_signature(&payload, &sig)
                .map_err(|err| write_err(ObjectKind::Commit, err))?;
            secure_sig = signature_of(&payload)?;
        }
        let id = self.keep(ObjectKind::Commit, payload.clone())?;
        let reread = git::decode_commit(&id, &payload, &self.format)
            .map_err(|err| write_err(ObjectKind::Commit, err))?;
        Ok((CommitId::new(id), self.to_commit(&reread, secure_sig)))
    }

    fn get_copy_records(
        &self,
        _paths: Option<&[RepoPathBuf]>,
        _root: &CommitId,
        _head: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        Ok(Box::pin(stream::empty()))
    }

    fn gc(&self, _index: &dyn Index, _keep_newer: SystemTime) -> BackendResult<()> {
        Ok(())
    }
}
