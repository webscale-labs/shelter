//! Raw Git object I/O between a jj repository and Shelter packs.
//!
//! Every payload on the wire is a Git object body, so objects are read from
//! and written to the Git object database byte for byte; their IDs reproduce
//! by construction. jj metadata is derived from raw commits the same way
//! jj's Git backend derives it.

use std::collections::HashMap;
use std::collections::HashSet;
use std::io::IsTerminal as _;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context as _;
use anyhow::anyhow;
use anyhow::bail;
use async_trait::async_trait;
use bytes::Bytes;
use gix::objs::Exists as _;
use gix::objs::Write as _;
use jj_lib::backend;
use jj_lib::backend::CommitId;
use jj_lib::git_backend::GitBackend;
use jj_lib::object_id::ObjectId as _;
use jj_lib::store::Store;
use lru::LruCache;
use parking_lot::Mutex;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::ids::short_hex;
use shelter_proto::pack;
use shelter_proto::pack::Encoding;
use shelter_proto::pack::Frame;
use shelter_proto::pack::OwnedFrame;
use shelter_proto::pack::PackDecoder;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_proto::varint;
use shelter_proto::walk::ObjectSource;
use shelter_proto::walk::PlanItem;
use shelter_proto::walk::WalkError;

use crate::client::Client;
use crate::client::FetchBody;

/// Largest object accepted from a remote.
const MAX_OBJECT_SIZE: u64 = 1 << 30;
/// Largest fetch response header accepted.
const MAX_HEADER_SIZE: usize = 256 << 20;
/// Resumptions of an interrupted fetch.
const MAX_FETCH_RETRIES: usize = 3;
/// Received payloads kept as delta bases for later frames.
const RECENT_PAYLOADS: usize = 1024;
/// Payloads larger than this are re-read from the object database when
/// needed as a delta base instead of being kept in memory.
const MAX_RECENT_PAYLOAD: usize = 4 << 20;

fn git_kind(kind: ObjectKind) -> gix::objs::Kind {
    match kind {
        ObjectKind::Commit => gix::objs::Kind::Commit,
        ObjectKind::Tree => gix::objs::Kind::Tree,
        ObjectKind::File | ObjectKind::Symlink => gix::objs::Kind::Blob,
    }
}

fn git_backend(store: &Store) -> anyhow::Result<&GitBackend> {
    store.backend_impl::<GitBackend>().with_context(|| {
        format!(
            "this repository uses the `{}` backend; Shelter requires the Git backend",
            store.backend().name()
        )
    })
}

/// Raw object access to a jj repository's Git object database.
pub struct GitObjects {
    store: Arc<Store>,
    repo: Mutex<gix::Repository>,
    format: pb::ObjectFormat,
    trees: Mutex<LruCache<Bytes, Arc<pb::Tree>>>,
}

impl GitObjects {
    pub fn new(store: &Arc<Store>) -> anyhow::Result<Self> {
        let backend = git_backend(store)?;
        let mut repo = backend.git_repo();
        repo.object_cache_size_if_unset(16 << 20);
        let format = pb::ObjectFormat {
            name: store.backend().name().to_owned(),
            object_id_length: store.commit_id_length() as u32,
            change_id_length: store.change_id_length() as u32,
            root_commit_id: store.root_commit_id().to_bytes().into(),
            root_change_id: store.root_change_id().to_bytes().into(),
            empty_tree_id: store.empty_tree_id().to_bytes().into(),
        };
        Ok(Self {
            store: store.clone(),
            repo: Mutex::new(repo),
            format,
            trees: Mutex::new(LruCache::new(NonZeroUsize::new(10_000).unwrap())),
        })
    }

    fn object_id(&self, kind: ObjectKind, id: &[u8]) -> Result<gix::ObjectId, WalkError> {
        gix::ObjectId::try_from(id).map_err(|_| WalkError::Malformed {
            kind,
            id: hex::encode(id),
            message: format!("object IDs are {} bytes", self.format.object_id_length),
        })
    }

    /// Reads the raw Git object body of an object.
    fn read_raw(&self, kind: ObjectKind, id: &[u8]) -> Result<Vec<u8>, WalkError> {
        let oid = self.object_id(kind, id)?;
        let repo = self.repo.lock();
        let object = repo
            .try_find_object(oid)
            .map_err(WalkError::other)?
            .ok_or_else(|| WalkError::not_found(kind, id))?
            .detach();
        if object.kind != git_kind(kind) {
            return Err(WalkError::Malformed {
                kind,
                id: hex::encode(id),
                message: format!("the Git object is a {}", object.kind),
            });
        }
        Ok(object.data)
    }

    /// Writes a raw Git object body, verifying that it hashes to `id`.
    fn write_raw(&self, kind: ObjectKind, id: &[u8], payload: &[u8]) -> anyhow::Result<()> {
        let git_kind = git_kind(kind);
        let repo = self.repo.lock();
        let actual = gix::objs::compute_hash(repo.object_hash(), git_kind, payload)
            .map_err(|err| anyhow!("failed to hash {kind} {}: {err}", short_hex(id)))?;
        if actual.as_bytes() != id {
            bail!(
                "the server sent {kind} {} with content that hashes to {}; the server's copy is \
                 corrupt or was altered in transit",
                hex::encode(id),
                actual.to_hex()
            );
        }
        if repo.objects.exists(&actual) {
            return Ok(());
        }
        let written = repo
            .objects
            .write_buf(git_kind, payload)
            .map_err(|err| anyhow!("failed to write {kind} {}: {err}", short_hex(id)))?;
        if written != actual {
            bail!(
                "the Git object database stored {kind} {} as {}",
                hex::encode(id),
                written.to_hex()
            );
        }
        Ok(())
    }

    fn shallow_roots(&self) -> anyhow::Result<HashSet<gix::ObjectId>> {
        let repo = self.repo.lock();
        let roots = repo
            .shallow_commits()
            .context("failed to read the Git repository's shallow commits")?;
        Ok(roots
            .map(|roots| roots.iter().copied().collect())
            .unwrap_or_default())
    }
}

#[async_trait]
impl ObjectSource for GitObjects {
    async fn commit(&self, id: &Bytes) -> Result<Arc<pb::Commit>, WalkError> {
        let raw = self.read_raw(ObjectKind::Commit, id)?;
        let commit =
            git::decode_commit(id, &raw, &self.format).map_err(|message| WalkError::Malformed {
                kind: ObjectKind::Commit,
                id: hex::encode(id),
                message: message.to_string(),
            })?;
        Ok(Arc::new(commit))
    }

    async fn tree(&self, _path: &str, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError> {
        if let Some(tree) = self.trees.lock().get(id).cloned() {
            return Ok(tree);
        }
        let raw = self.read_raw(ObjectKind::Tree, id)?;
        let tree =
            git::decode_tree(&raw, self.format.object_id_length as usize).map_err(|message| {
                WalkError::Malformed {
                    kind: ObjectKind::Tree,
                    id: hex::encode(id),
                    message: message.to_string(),
                }
            })?;
        let tree = Arc::new(tree);
        self.trees.lock().put(id.clone(), tree.clone());
        Ok(tree)
    }
}

/// Why a commit's jj metadata can't be derived from its Git object.
#[derive(Clone, Copy)]
enum Unreproducible {
    ChangeIdNotInHeader,
    LegacyConflict,
    Shallow,
    Other(&'static str),
}

impl Unreproducible {
    fn reason(self) -> String {
        match self {
            Self::ChangeIdNotInHeader => "its change ID is only recorded in jj's local metadata \
                                          (it was written with `git.write-change-id-header = false`)"
                .to_owned(),
            Self::LegacyConflict => "its conflict is only recorded in jj's local metadata (it \
                                     was written by a jj release from before March 2024)"
                .to_owned(),
            Self::Shallow => "it is a shallow commit whose parents are missing locally".to_owned(),
            Self::Other(what) => {
                format!("its {what} recorded by jj differ from those in its Git object")
            }
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::ChangeIdNotInHeader => {
                "Set `git.write-change-id-header = true` (the default) and rewrite these commits, \
                 e.g. `jj metaedit --force-rewrite -r <commits>`."
            }
            Self::LegacyConflict | Self::Other(_) => {
                "Rewrite these commits with this jj version, e.g. `jj metaedit --force-rewrite -r \
                 <commits>`."
            }
            Self::Shallow => {
                "Fetch the complete history into the backing Git repository (e.g. `git fetch \
                 --unshallow`) and run `jj git import`."
            }
        }
    }
}

/// Whether the raw commit has a header named `name`.
fn has_header(raw: &[u8], name: &str) -> bool {
    raw.split(|&b| b == b'\n')
        .take_while(|line| !line.is_empty())
        .any(|line| {
            line.strip_prefix(name.as_bytes())
                .is_some_and(|rest| rest.first() == Some(&b' '))
        })
}

fn conflict_label_terms(labels: &jj_lib::merge::Merge<String>) -> Vec<&str> {
    match labels.as_resolved() {
        Some(label) if label.is_empty() => vec![],
        _ => labels.iter().map(String::as_str).collect(),
    }
}

fn check_commit(
    jj: &backend::Commit,
    derived: &pb::Commit,
    raw: &[u8],
    shallow: bool,
) -> Option<Unreproducible> {
    let same_ids = |left: &mut dyn Iterator<Item = &[u8]>, right: &[Bytes]| {
        left.eq(right.iter().map(|id| &id[..]))
    };
    if !same_ids(
        &mut jj.parents.iter().map(|id| id.as_bytes()),
        &derived.parents,
    ) {
        return Some(if shallow {
            Unreproducible::Shallow
        } else {
            Unreproducible::Other("parents")
        });
    }
    let legacy_conflict = !jj.root_tree.is_resolved() && !has_header(raw, "jj:trees");
    if !same_ids(
        &mut jj.root_tree.iter().map(|id| id.as_bytes()),
        &derived.root_tree,
    ) {
        return Some(if legacy_conflict {
            Unreproducible::LegacyConflict
        } else {
            Unreproducible::Other("root trees")
        });
    }
    if conflict_label_terms(&jj.conflict_labels) != derived.conflict_labels {
        return Some(if legacy_conflict {
            Unreproducible::LegacyConflict
        } else {
            Unreproducible::Other("conflict labels")
        });
    }
    if jj.change_id.as_bytes() != &derived.change_id[..] {
        return Some(if has_header(raw, "change-id") {
            Unreproducible::Other("change IDs")
        } else {
            Unreproducible::ChangeIdNotInHeader
        });
    }
    None
}

/// Refuses commits whose jj metadata (parents, root tree terms, conflict
/// labels, change ID) can't be derived from their raw Git object, because
/// receivers would see different commits.
pub async fn check_reproducible(
    objects: &GitObjects,
    store: &Arc<Store>,
    commits: &[CommitId],
) -> anyhow::Result<()> {
    const SHOWN: usize = 10;
    let shallow_roots = objects.shallow_roots()?;
    let mut failures: Vec<(CommitId, Unreproducible)> = Vec::new();
    for id in commits {
        if id == store.root_commit_id() {
            continue;
        }
        let commit = store.get_commit_async(id).await?;
        let raw = objects.read_raw(ObjectKind::Commit, id.as_bytes())?;
        let derived = git::decode_commit(id.as_bytes(), &raw, &objects.format)
            .map_err(|message| anyhow!("commit {} can't be sent: {message}", id.hex()))?;
        let shallow =
            shallow_roots.contains(&objects.object_id(ObjectKind::Commit, id.as_bytes())?);
        if let Some(problem) = check_commit(commit.store_commit(), &derived, &raw, shallow) {
            failures.push((id.clone(), problem));
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    let mut message = format!(
        "{} commit(s) can't be pushed because receivers would not see the same jj metadata:",
        failures.len()
    );
    for (id, problem) in failures.iter().take(SHOWN) {
        message.push_str(&format!(
            "\n  {}: {}",
            short_hex(id.as_bytes()),
            problem.reason()
        ));
    }
    if failures.len() > SHOWN {
        message.push_str(&format!("\n  … and {} more", failures.len() - SHOWN));
    }
    let mut hints: Vec<&str> = failures.iter().map(|(_, problem)| problem.hint()).collect();
    hints.sort_unstable();
    hints.dedup();
    for hint in hints {
        message.push_str("\nHint: ");
        message.push_str(hint);
    }
    Err(anyhow!(message))
}

pub struct BuiltPack {
    pub bytes: Vec<u8>,
    pub objects: usize,
    /// Total size of the decoded payloads.
    pub raw_size: u64,
    /// Commits in this pack, in pack order.
    pub commits: Vec<CommitId>,
}

/// Size of a pack holding `objects` frames of `frames_len` bytes in total.
fn packed_len(frames_len: usize, objects: usize) -> u64 {
    (pack::HEADER_LEN + frames_len + 1 + varint::encoded_len(objects as u64) + pack::CHECKSUM_LEN)
        as u64
}

/// Frames up to and including the next commit frame.
#[derive(Default)]
struct FrameGroup {
    frames: Vec<Vec<u8>>,
    len: usize,
    raw_size: u64,
}

/// Distributes encoded frames over packs of at most `max` bytes, ending each
/// pack right after a commit frame.
struct PackSplitter {
    max: u64,
    packs: Vec<BuiltPack>,
    writer: PackWriter,
    frames_len: usize,
    objects: usize,
    raw_size: u64,
    commits: Vec<CommitId>,
    group: FrameGroup,
}

impl PackSplitter {
    fn new(max: u64) -> Self {
        Self {
            max,
            packs: Vec::new(),
            writer: PackWriter::new(),
            frames_len: 0,
            objects: 0,
            raw_size: 0,
            commits: Vec::new(),
            group: FrameGroup::default(),
        }
    }

    /// Adds one encoded frame; `commit` is set for commit frames.
    fn push(
        &mut self,
        frame: Vec<u8>,
        raw_size: u64,
        commit: Option<CommitId>,
    ) -> anyhow::Result<()> {
        self.group.len += frame.len();
        self.group.raw_size += raw_size;
        self.group.frames.push(frame);
        match commit {
            Some(commit) => self.close_group(Some(commit)),
            None => Ok(()),
        }
    }

    fn close_group(&mut self, commit: Option<CommitId>) -> anyhow::Result<()> {
        let group = std::mem::take(&mut self.group);
        let needed = packed_len(group.len, group.frames.len());
        if needed > self.max {
            let what = match &commit {
                Some(commit) => format!("commit {} and the objects it introduces", commit.hex()),
                None => "the objects after the last commit".to_owned(),
            };
            bail!(
                "{what} need a {needed}-byte pack, more than the server's limit of {} bytes",
                self.max
            );
        }
        if self.objects > 0
            && packed_len(
                self.frames_len + group.len,
                self.objects + group.frames.len(),
            ) > self.max
        {
            self.flush();
        }
        self.frames_len += group.len;
        self.objects += group.frames.len();
        self.raw_size += group.raw_size;
        for frame in &group.frames {
            self.writer.push_encoded_frame(frame);
        }
        self.commits.extend(commit);
        Ok(())
    }

    fn flush(&mut self) {
        let writer = std::mem::take(&mut self.writer);
        let (bytes, _) = writer.finish_to_vec();
        self.packs.push(BuiltPack {
            bytes,
            objects: std::mem::take(&mut self.objects),
            raw_size: std::mem::take(&mut self.raw_size),
            commits: std::mem::take(&mut self.commits),
        });
        self.frames_len = 0;
    }

    fn finish(mut self) -> anyhow::Result<Vec<BuiltPack>> {
        if !self.group.frames.is_empty() {
            self.close_group(None)?;
        }
        if self.objects > 0 {
            self.flush();
        }
        Ok(self.packs)
    }
}

/// Encodes planned items into packs of at most `max_pack_size` bytes, split
/// at commit boundaries (a pack ends right after a commit frame). Delta
/// bases may be in earlier packs of the same call. A single commit whose
/// objects exceed the limit is an error naming the commit.
pub async fn build_packs(
    objects: &GitObjects,
    items: &[PlanItem],
    max_pack_size: u64,
) -> anyhow::Result<Vec<BuiltPack>> {
    let mut splitter = PackSplitter::new(max_pack_size);
    for item in items {
        let payload = objects.read_raw(item.kind, &item.id)?;
        let base_payload = match &item.base {
            Some(base) => Some(objects.read_raw(item.kind, base)?),
            None => None,
        };
        let encoded = pack::encode_payload(
            &payload,
            item.base.as_deref().zip(base_payload.as_deref()),
            pack::DEFAULT_COMPRESSION_LEVEL,
        )?;
        let frame = Frame {
            kind: item.kind,
            encoding: encoded.encoding,
            id: &item.id,
            base: match encoded.encoding {
                Encoding::ZstdDelta => item.base.as_deref(),
                _ => None,
            },
            size: payload.len() as u64,
            data: &encoded.data,
        };
        let mut bytes = Vec::with_capacity(frame.encoded_len());
        frame.write_to(&mut bytes);
        let commit = (item.kind == ObjectKind::Commit).then(|| CommitId::from_bytes(&item.id));
        splitter.push(bytes, payload.len() as u64, commit)?;
    }
    splitter.finish()
}

pub struct FetchOutcome {
    /// Header of the last attempt.
    pub header: pb::FetchResponseHeader,
    /// Received commits, in the order they arrived.
    pub commits: Vec<CommitId>,
    pub objects: usize,
    /// Bytes received over the wire.
    pub bytes: u64,
}

/// Why a fetch attempt failed.
enum AttemptError {
    /// Transport failure or truncated response; the fetch can resume.
    Interrupted(anyhow::Error),
    Fatal(anyhow::Error),
}

impl AttemptError {
    fn classify(err: anyhow::Error) -> Self {
        if err.chain().any(|cause| cause.is::<reqwest::Error>()) {
            Self::Interrupted(err)
        } else {
            Self::Fatal(err)
        }
    }
}

impl From<anyhow::Error> for AttemptError {
    fn from(err: anyhow::Error) -> Self {
        Self::Fatal(err)
    }
}

impl From<pack::PackError> for AttemptError {
    fn from(err: pack::PackError) -> Self {
        match err {
            pack::PackError::Aborted { code, message } => Self::Fatal(anyhow!(
                "the server failed while sending the fetch: {message} (server error `{code}`)"
            )),
            err => Self::Fatal(anyhow::Error::new(err).context("the server sent a corrupt pack")),
        }
    }
}

/// Progress line on stderr (terminals only).
struct Progress {
    enabled: bool,
    shown: bool,
    last: Instant,
}

impl Progress {
    fn new() -> Self {
        Self {
            enabled: std::io::stderr().is_terminal(),
            shown: false,
            last: Instant::now(),
        }
    }

    fn update(&mut self, objects: usize, bytes: u64, force: bool) {
        if !self.enabled || (!force && self.last.elapsed() < Duration::from_millis(100)) {
            return;
        }
        self.last = Instant::now();
        self.shown = true;
        eprint!(
            "\rReceiving objects: {objects} ({:.1} MiB)\x1b[K",
            bytes as f64 / (1024.0 * 1024.0)
        );
    }

    fn finish(&mut self, objects: usize, bytes: u64) {
        if self.shown {
            self.update(objects, bytes, true);
            eprintln!();
            self.shown = false;
        }
    }
}

/// Import state shared by all attempts of one fetch.
struct Importer<'a> {
    objects: &'a GitObjects,
    recent: LruCache<(ObjectKind, Bytes), Bytes>,
    commits: Vec<CommitId>,
    /// Parents of every received commit.
    parents: HashMap<Bytes, Vec<Bytes>>,
    object_count: usize,
    bytes: u64,
    wrote_empty_tree: bool,
    progress: Progress,
}

impl<'a> Importer<'a> {
    fn new(objects: &'a GitObjects) -> Self {
        Self {
            objects,
            recent: LruCache::new(NonZeroUsize::new(RECENT_PAYLOADS).unwrap()),
            commits: Vec::new(),
            parents: HashMap::new(),
            object_count: 0,
            bytes: 0,
            wrote_empty_tree: false,
            progress: Progress::new(),
        }
    }

    fn base_payload(&mut self, kind: ObjectKind, base: &Bytes) -> anyhow::Result<Bytes> {
        if let Some(payload) = self.recent.get(&(kind, base.clone())) {
            return Ok(payload.clone());
        }
        let payload = self.objects.read_raw(kind, base).map_err(|err| {
            anyhow!(
                "the server sent a delta against {kind} {}, which is missing locally: {err}",
                hex::encode(base)
            )
        })?;
        Ok(Bytes::from(payload))
    }

    fn import(&mut self, frame: OwnedFrame) -> anyhow::Result<()> {
        let kind = frame.kind;
        let base = match &frame.base {
            Some(base) => Some(self.base_payload(kind, base)?),
            None => None,
        };
        let payload = frame
            .decode(base.as_deref(), MAX_OBJECT_SIZE)
            .context("the server sent a corrupt pack")?;
        let id = frame.id;
        let malformed = |message: String| {
            anyhow!(
                "the server sent a malformed {kind} {}: {message}",
                hex::encode(&id)
            )
        };
        match kind {
            ObjectKind::Tree => {
                git::decode_tree(&payload, self.objects.format.object_id_length as usize)
                    .map_err(|err| malformed(err.to_string()))?;
            }
            ObjectKind::Commit => {
                let commit =
                    git::decode_commit(&id, &payload, &self.objects.format)
                        .map_err(|err| malformed(err.to_string()))?;
                if !self.wrote_empty_tree {
                    let empty = self.objects.format.empty_tree_id.clone();
                    self.objects.write_raw(ObjectKind::Tree, &empty, b"")?;
                    self.wrote_empty_tree = true;
                }
                self.objects.write_raw(kind, &id, &payload)?;
                if !self.parents.contains_key(&id) {
                    self.commits.push(CommitId::from_bytes(&id));
                    self.parents.insert(id.clone(), commit.parents);
                }
                self.finish_object(kind, id, payload);
                return Ok(());
            }
            ObjectKind::File | ObjectKind::Symlink => {}
        }
        self.objects.write_raw(kind, &id, &payload)?;
        self.finish_object(kind, id, payload);
        Ok(())
    }

    fn finish_object(&mut self, kind: ObjectKind, id: Bytes, payload: Vec<u8>) {
        self.object_count += 1;
        if payload.len() <= MAX_RECENT_PAYLOAD {
            self.recent.put((kind, id), Bytes::from(payload));
        }
        self.progress.update(self.object_count, self.bytes, false);
    }

    /// Received commits that aren't a parent of another received commit.
    fn heads(&self) -> Vec<&CommitId> {
        let non_heads: HashSet<&[u8]> = self.parents.values().flatten().map(|id| &id[..]).collect();
        self.commits
            .iter()
            .filter(|id| !non_heads.contains(id.as_bytes()))
            .collect()
    }

    async fn next_chunk(&mut self, body: &mut FetchBody) -> Result<Bytes, AttemptError> {
        match body.chunk().await {
            Ok(Some(chunk)) => {
                self.bytes += chunk.len() as u64;
                self.progress.update(self.object_count, self.bytes, false);
                Ok(chunk)
            }
            Ok(None) => Err(AttemptError::Interrupted(anyhow!(
                "the connection closed before the end of the fetch response"
            ))),
            Err(err) => Err(AttemptError::classify(err)),
        }
    }

    async fn attempt(
        &mut self,
        client: &Client,
        request: &pb::FetchRequest,
    ) -> Result<pb::FetchResponseHeader, AttemptError> {
        let mut body = client
            .fetch(request)
            .await
            .map_err(AttemptError::classify)?;
        let mut buf = Vec::new();
        let (header, consumed) = loop {
            if let Some(decoded) = decode_header(&buf)? {
                break decoded;
            }
            let chunk = self.next_chunk(&mut body).await?;
            buf.extend_from_slice(&chunk);
        };
        let mut decoder = PackDecoder::with_abort_records();
        decoder.push(&buf[consumed..]);
        drop(buf);
        loop {
            while let Some(frame) = decoder.next_frame()? {
                self.import(frame)?;
            }
            if decoder.is_finished() {
                break;
            }
            let chunk = self.next_chunk(&mut body).await?;
            decoder.push(&chunk);
        }
        decoder.finish()?;
        Ok(header)
    }
}

/// Decodes the length-delimited response header at the start of `buf`.
/// Returns the header and its encoded length, or `None` if `buf` is
/// incomplete.
fn decode_header(buf: &[u8]) -> anyhow::Result<Option<(pb::FetchResponseHeader, usize)>> {
    use prost::Message as _;
    let mut cursor = buf;
    let len = match prost::decode_length_delimiter(&mut cursor) {
        Ok(len) => len,
        Err(_) if buf.len() < 10 => return Ok(None),
        Err(err) => bail!("malformed fetch response: {err}"),
    };
    if len > MAX_HEADER_SIZE {
        bail!("malformed fetch response: {len}-byte header");
    }
    if cursor.len() < len {
        return Ok(None);
    }
    let header = pb::FetchResponseHeader::decode(&cursor[..len])
        .context("malformed fetch response header")?;
    Ok(Some((header, buf.len() - cursor.len() + len)))
}

/// POSTs the fetch, decodes the stream with [`PackDecoder`], writes each
/// object raw into the odb as it arrives (verifying its ID), writes the empty
/// tree once, registers commits with `import_head_commits`, and reports
/// progress on stderr. On a transport/truncation failure it retries (max 3)
/// with `haves` += heads of the commits fully imported so far. The header of
/// the last attempt wins.
pub async fn fetch_and_import(
    client: &Client,
    objects: &GitObjects,
    mut request: pb::FetchRequest,
) -> anyhow::Result<FetchOutcome> {
    let mut importer = Importer::new(objects);
    let mut retries = 0;
    let result = loop {
        match importer.attempt(client, &request).await {
            Ok(header) => break Ok(header),
            Err(AttemptError::Interrupted(err)) if retries < MAX_FETCH_RETRIES => {
                retries += 1;
                let known: HashSet<Bytes> = request.haves.iter().cloned().collect();
                request.haves.extend(
                    importer
                        .heads()
                        .into_iter()
                        .map(|id| Bytes::from(id.to_bytes()))
                        .filter(|id| !known.contains(id)),
                );
                importer
                    .progress
                    .finish(importer.object_count, importer.bytes);
                eprintln!("Fetch interrupted ({err:#}); resuming ({retries}/{MAX_FETCH_RETRIES})");
            }
            Err(AttemptError::Interrupted(err) | AttemptError::Fatal(err)) => break Err(err),
        }
    };
    importer
        .progress
        .finish(importer.object_count, importer.bytes);
    // Commits received before a failure are complete; register them either way.
    let heads = importer.heads();
    if !heads.is_empty() {
        git_backend(&objects.store)?
            .import_head_commits(heads)
            .context("failed to import the received commits")?;
    }
    let header = result?;
    Ok(FetchOutcome {
        header,
        commits: importer.commits,
        objects: importer.object_count,
        bytes: importer.bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit_id(n: u8) -> CommitId {
        CommitId::from_bytes(&[n; 20])
    }

    fn frame(len: usize) -> Vec<u8> {
        vec![0xab; len]
    }

    /// Pushes `groups` (frames per commit, each `frame_len` bytes).
    fn split(groups: &[usize], frame_len: usize, max: u64) -> anyhow::Result<Vec<BuiltPack>> {
        let mut splitter = PackSplitter::new(max);
        for (i, &frames) in groups.iter().enumerate() {
            for j in 0..frames {
                let commit = (j + 1 == frames).then(|| commit_id(i as u8));
                splitter.push(frame(frame_len), frame_len as u64, commit)?;
            }
        }
        splitter.finish()
    }

    #[test]
    fn single_pack_when_everything_fits() {
        let packs = split(&[2, 3, 1], 100, 1 << 20).unwrap();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].objects, 6);
        assert_eq!(packs[0].raw_size, 600);
        assert_eq!(packs[0].commits, [commit_id(0), commit_id(1), commit_id(2)]);
        assert_eq!(packs[0].bytes.len() as u64, packed_len(600, 6));
    }

    #[test]
    fn splits_at_commit_boundaries() {
        // Two groups of 3 frames fit exactly; a third doesn't.
        let max = packed_len(600, 6);
        let packs = split(&[3, 3, 3], 100, max).unwrap();
        assert_eq!(packs.len(), 2);
        assert_eq!(packs[0].commits, [commit_id(0), commit_id(1)]);
        assert_eq!(packs[0].objects, 6);
        assert_eq!(packs[1].commits, [commit_id(2)]);
        assert_eq!(packs[1].objects, 3);
        assert!(packs.iter().all(|pack| pack.bytes.len() as u64 <= max));

        let packs = split(&[3, 3, 3], 100, max - 1).unwrap();
        assert_eq!(packs.len(), 3);
        assert!(packs.iter().all(|pack| pack.commits.len() == 1));
    }

    #[test]
    fn oversized_commit_is_named() {
        let max = packed_len(300, 3);
        let err = split(&[3, 4], 100, max).err().unwrap();
        assert!(err.to_string().contains(&commit_id(1).hex()), "{err}");
    }

    #[test]
    fn trailing_objects_without_commit() {
        let mut splitter = PackSplitter::new(packed_len(200, 2));
        splitter.push(frame(100), 100, None).unwrap();
        splitter.push(frame(100), 100, Some(commit_id(0))).unwrap();
        splitter.push(frame(100), 100, None).unwrap();
        let packs = splitter.finish().unwrap();
        assert_eq!(packs.len(), 2);
        assert_eq!(packs[0].commits, [commit_id(0)]);
        assert_eq!(packs[1].objects, 1);
        assert!(packs[1].commits.is_empty());
    }

    #[test]
    fn empty_plan_builds_no_packs() {
        assert!(split(&[], 100, 1 << 20).unwrap().is_empty());
    }

    const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    fn git_format() -> pb::ObjectFormat {
        pb::ObjectFormat {
            name: "git".into(),
            object_id_length: 20,
            change_id_length: 16,
            root_commit_id: vec![0; 20].into(),
            root_change_id: vec![0; 16].into(),
            empty_tree_id: hex::decode(EMPTY_TREE).unwrap().into(),
        }
    }

    /// Decodes `raw` and returns it with the commit jj would read for it.
    fn commits(raw: &str) -> (CommitId, pb::Commit, backend::Commit) {
        let id = git::object_id(ObjectKind::Commit, raw.as_bytes(), 20).unwrap();
        let derived = git::decode_commit(&id, raw.as_bytes(), &git_format()).unwrap();
        let signature = backend::Signature {
            name: "A".into(),
            email: "a@b".into(),
            timestamp: backend::Timestamp {
                timestamp: backend::MillisSinceEpoch(0),
                tz_offset: 0,
            },
        };
        let jj = backend::Commit {
            parents: derived
                .parents
                .iter()
                .map(|id| CommitId::from_bytes(id))
                .collect(),
            predecessors: vec![],
            root_tree: jj_lib::merge::Merge::from_vec(
                derived
                    .root_tree
                    .iter()
                    .map(|id| backend::TreeId::from_bytes(id))
                    .collect::<Vec<_>>(),
            ),
            conflict_labels: jj_lib::merge::Merge::resolved(String::new()),
            change_id: backend::ChangeId::from_bytes(&derived.change_id),
            description: derived.description.clone(),
            author: signature.clone(),
            committer: signature,
            secure_sig: None,
        };
        (CommitId::from_bytes(&id), derived, jj)
    }

    #[test]
    fn reproducible_commit_passes() {
        let raw = format!(
            "tree {EMPTY_TREE}\nauthor A <a@b> 0 +0000\ncommitter A <a@b> 0 +0000\n\nmsg\n"
        );
        let (_, derived, jj) = commits(&raw);
        assert_eq!(jj.parents, [commit_id(0)]);
        assert!(check_commit(&jj, &derived, raw.as_bytes(), false).is_none());
    }

    #[test]
    fn change_id_only_in_extras() {
        let raw = format!(
            "tree {EMPTY_TREE}\nauthor A <a@b> 0 +0000\ncommitter A <a@b> 0 +0000\n\nmsg\n"
        );
        let (_, derived, mut jj) = commits(&raw);
        jj.change_id = backend::ChangeId::from_bytes(&[7; 16]);
        assert!(matches!(
            check_commit(&jj, &derived, raw.as_bytes(), false),
            Some(Unreproducible::ChangeIdNotInHeader)
        ));
    }

    #[test]
    fn legacy_conflict_and_shallow() {
        let raw = format!(
            "tree {EMPTY_TREE}\nparent {}\nauthor A <a@b> 0 +0000\ncommitter A <a@b> 0 +0000\n\n\
             msg\n",
            "11".repeat(20)
        );
        let (_, derived, mut jj) = commits(&raw);
        let tree = backend::TreeId::from_hex(EMPTY_TREE);
        jj.root_tree = jj_lib::merge::Merge::from_vec(vec![tree.clone(), tree.clone(), tree]);
        assert!(matches!(
            check_commit(&jj, &derived, raw.as_bytes(), false),
            Some(Unreproducible::LegacyConflict)
        ));
        jj.parents = vec![commit_id(0)];
        assert!(matches!(
            check_commit(&jj, &derived, raw.as_bytes(), true),
            Some(Unreproducible::Shallow)
        ));
    }

    #[test]
    fn header_detection() {
        let raw = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor A <a> 1 +0000\n\
                    gpgsig -----BEGIN-----\n change-id fake\n -----END-----\n\
                    change-id zzzz\n\nchange-id in message\n";
        assert!(has_header(raw, "change-id"));
        assert!(has_header(raw, "gpgsig"));
        assert!(!has_header(raw, "jj:trees"));
        let raw = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\nchange-id x\n";
        assert!(!has_header(raw, "change-id"));
    }

    #[test]
    fn decodes_split_headers() {
        use prost::Message as _;
        let header = pb::FetchResponseHeader {
            view: None,
            partial: true,
        };
        let mut encoded = header.encode_length_delimited_to_vec();
        encoded.extend_from_slice(b"SHPK");
        let len = encoded.len() - 4;
        for cut in 0..len {
            assert!(decode_header(&encoded[..cut]).unwrap().is_none());
        }
        let (decoded, consumed) = decode_header(&encoded).unwrap().unwrap();
        assert_eq!(decoded, header);
        assert_eq!(consumed, len);
    }
}
