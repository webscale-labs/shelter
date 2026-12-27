//! Raw Git object I/O between a jj repository and Shelter packs.
//!
//! Every payload on the wire is a Git object body, so objects are read from
//! and written to the Git object database byte for byte; their IDs reproduce
//! by construction. jj metadata is derived from raw commits the same way
//! jj's Git backend derives it.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::fmt::Write as _;
use std::hash::Hash;
use std::io::IsTerminal as _;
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
use reqwest::StatusCode;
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
use shelter_proto::rest::one_line;
use shelter_proto::varint;
use shelter_proto::walk::ObjectSource;
use shelter_proto::walk::PlanItem;
use shelter_proto::walk::WalkError;

use crate::client::Client;
use crate::client::FetchBody;
use crate::client::ServerError;
use crate::convert::id_bytes;
use crate::display::human_bytes;
use crate::remotes::local_format;

/// Largest object accepted from a remote.
const MAX_OBJECT_SIZE: u64 = 1 << 30;
/// Largest fetch response header accepted.
const MAX_HEADER_SIZE: usize = 256 << 20;
/// Resumptions of an interrupted fetch without a new commit in between.
const MAX_FETCH_RETRIES: u32 = 6;
/// The longest wait before a resumption; the first one takes a second, and each next one twice as
/// long.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);
/// Bytes of received payloads kept as delta bases for later frames. Others are read again from the
/// object database.
const RECENT_PAYLOADS: usize = 64 << 20;
/// Bytes of decoded trees kept for planning a push.
const TREE_CACHE: usize = 128 << 20;
/// Packs are cut at these sizes, although the server takes larger ones: a pack is built in memory,
/// and an interrupted push only has to repeat the pack it was sending. The objects of one commit
/// stay together, so they may exceed them.
const PACK_SIZE: u64 = 64 << 20;
const PACK_RAW_SIZE: u64 = 256 << 20;
const PACK_OBJECTS: usize = 250_000;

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

/// An LRU cache of at most `budget` bytes.
struct ByteLru<K: Hash + Eq, V> {
    map: LruCache<K, (V, usize)>,
    total: usize,
    budget: usize,
}

impl<K: Hash + Eq, V: Clone> ByteLru<K, V> {
    fn new(budget: usize) -> Self {
        Self {
            map: LruCache::unbounded(),
            total: 0,
            budget,
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        self.map.get(key).map(|(value, _)| value.clone())
    }

    /// Keeps `value`, which takes `size` bytes, unless it would push out most others.
    fn put(&mut self, key: K, value: V, size: usize) {
        if size > self.budget / 4 {
            return;
        }
        self.total += size;
        if let Some((_, old)) = self.map.put(key, (value, size)) {
            self.total -= old;
        }
        while self.total > self.budget {
            let Some((_, (_, evicted))) = self.map.pop_lru() else {
                break;
            };
            self.total -= evicted;
        }
    }
}

pub struct GitObjects {
    store: Arc<Store>,
    repo: Mutex<gix::Repository>,
    format: pb::ObjectFormat,
    trees: Mutex<ByteLru<Bytes, Arc<pb::Tree>>>,
}

impl GitObjects {
    pub fn new(store: &Arc<Store>) -> anyhow::Result<Self> {
        let backend = git_backend(store)?;
        let mut repo = backend.git_repo();
        repo.object_cache_size_if_unset(16 << 20);
        Ok(Self {
            store: store.clone(),
            repo: Mutex::new(repo),
            format: local_format(store),
            trees: Mutex::new(ByteLru::new(TREE_CACHE)),
        })
    }

    fn object_id(&self, kind: ObjectKind, id: &[u8]) -> Result<gix::ObjectId, WalkError> {
        gix::ObjectId::try_from(id).map_err(|_| WalkError::Malformed {
            kind,
            id: hex::encode(id),
            message: format!("object IDs are {} bytes", self.format.object_id_length),
        })
    }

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

    /// Whether jj keeps `id` and its history from Git's garbage collection.
    pub fn is_kept(&self, id: &CommitId) -> bool {
        let name = format!("refs/jj/keep/{}", id.hex());
        matches!(self.repo.lock().try_find_reference(&name), Ok(Some(_)))
    }

    fn has_object(&self, id: &[u8]) -> bool {
        gix::ObjectId::try_from(id).is_ok_and(|id| self.repo.lock().objects.exists(&id))
    }

    /// The commits whose parents Git left out of a shallow clone.
    pub fn shallow_roots(&self) -> anyhow::Result<HashSet<gix::ObjectId>> {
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

    async fn tree(&self, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError> {
        if let Some(tree) = self.trees.lock().get(id) {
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
        // Decoded, an entry takes a few times its raw size.
        let size = 4 * raw.len() + 64;
        self.trees.lock().put(id.clone(), tree.clone(), size);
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
    if !jj
        .parents
        .iter()
        .map(|id| id.as_bytes())
        .eq(derived.parents.iter().map(|id| &id[..]))
    {
        return Some(if shallow {
            Unreproducible::Shallow
        } else {
            Unreproducible::Other("parents")
        });
    }
    let legacy_conflict = !jj.root_tree.is_resolved() && !has_header(raw, "jj:trees");
    if !jj
        .root_tree
        .iter()
        .map(|id| id.as_bytes())
        .eq(derived.root_tree.iter().map(|id| &id[..]))
    {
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
        write!(
            message,
            "\n  {}: {}",
            short_hex(id.as_bytes()),
            problem.reason()
        )?;
    }
    if failures.len() > SHOWN {
        write!(message, "\n  … and {} more", failures.len() - SHOWN)?;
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
    pub bytes: Bytes,
    /// Total size of the decoded payloads.
    pub raw_size: u64,
    /// Commits in this pack, in pack order.
    pub commits: Vec<CommitId>,
    /// The earlier packs of the same [`PackBuilder`], by number from 0, that have the bases of
    /// deltas in this one.
    pub bases: BTreeSet<usize>,
}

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
    /// Objects of the group that later deltas may be based on.
    bases_for_later: Vec<Bytes>,
    /// The bases of the group's deltas.
    bases: Vec<Bytes>,
}

/// Distributes encoded frames over packs of about `target` bytes, ending each
/// pack right after a commit frame. A commit whose frames need more than
/// `max` bytes is an error.
struct PackSplitter {
    target: u64,
    max: u64,
    /// Finished packs that weren't taken yet.
    ready: VecDeque<BuiltPack>,
    /// How many packs were finished: the number of the one being filled.
    finished: usize,
    /// The packs that have the objects of [`FrameGroup::bases_for_later`].
    located: HashMap<Bytes, usize>,
    writer: PackWriter,
    frames_len: usize,
    objects: usize,
    raw_size: u64,
    commits: Vec<CommitId>,
    bases: BTreeSet<usize>,
    group: FrameGroup,
}

impl PackSplitter {
    fn new(target: u64, max: u64) -> Self {
        Self {
            target: target.min(max),
            max,
            ready: VecDeque::new(),
            finished: 0,
            located: HashMap::new(),
            writer: PackWriter::new(),
            frames_len: 0,
            objects: 0,
            raw_size: 0,
            commits: Vec::new(),
            bases: BTreeSet::new(),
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
        let objects = self.objects + group.frames.len();
        if self.objects > 0
            && (packed_len(self.frames_len + group.len, objects) > self.target
                || self.raw_size + group.raw_size > PACK_RAW_SIZE
                || objects > PACK_OBJECTS)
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
        let located = (group.bases.iter()).filter_map(|base| self.located.get(base).copied());
        self.bases
            .extend(located.filter(|pack| *pack != self.finished));
        for id in group.bases_for_later {
            self.located.insert(id, self.finished);
        }
        Ok(())
    }

    fn flush(&mut self) {
        let writer = std::mem::take(&mut self.writer);
        let (bytes, _) = writer.finish_to_vec();
        self.ready.push_back(BuiltPack {
            bytes: bytes.into(),
            raw_size: std::mem::take(&mut self.raw_size),
            commits: std::mem::take(&mut self.commits),
            bases: std::mem::take(&mut self.bases),
        });
        self.frames_len = 0;
        self.objects = 0;
        self.finished += 1;
    }

    fn finish(&mut self) -> anyhow::Result<()> {
        if !self.group.frames.is_empty() {
            self.close_group(None)?;
        }
        if self.objects > 0 {
            self.flush();
        }
        Ok(())
    }
}

/// Encodes planned items into packs, one at a time, split at commit
/// boundaries (a pack ends right after a commit frame). Delta bases may be in
/// earlier packs ([`BuiltPack::bases`]). A single commit whose objects exceed
/// the server's limit is an error naming the commit.
pub struct PackBuilder<'a> {
    objects: &'a GitObjects,
    items: std::slice::Iter<'a, PlanItem>,
    /// The bases that the items name.
    bases: HashSet<&'a Bytes>,
    /// Whether deltas may have bases that aren't in these packs.
    other_bases: bool,
    splitter: PackSplitter,
    /// Starts a pack of its own.
    last: Option<&'a CommitId>,
}

impl<'a> PackBuilder<'a> {
    /// Packs `items` for a server that takes packs of up to `max_pack_size`
    /// bytes.
    pub fn new(objects: &'a GitObjects, items: &'a [PlanItem], max_pack_size: u64) -> Self {
        Self {
            objects,
            items: items.iter(),
            bases: items.iter().filter_map(|item| item.base.as_ref()).collect(),
            other_bases: true,
            splitter: PackSplitter::new(PACK_SIZE, max_pack_size),
            last: None,
        }
    }

    /// Gives the last of `commits`, which are those of the items, a pack of
    /// its own.
    pub fn split_last(mut self, commits: &'a [CommitId]) -> Self {
        self.last = commits.last();
        self
    }

    /// Makes no delta whose base isn't in an earlier pack.
    pub fn without_other_bases(mut self) -> Self {
        self.other_bases = false;
        self
    }

    /// The next pack, or `None` after the last one.
    pub fn next(&mut self) -> anyhow::Result<Option<BuiltPack>> {
        while self.splitter.ready.is_empty() {
            let Some(item) = self.items.next() else {
                self.splitter.finish()?;
                break;
            };
            self.add(item)?;
        }
        Ok(self.splitter.ready.pop_front())
    }

    /// Whether [`Self::next`] has no more packs.
    pub fn is_finished(&self) -> bool {
        self.splitter.ready.is_empty()
            && self.items.len() == 0
            && self.splitter.objects == 0
            && self.splitter.group.frames.is_empty()
    }

    fn add(&mut self, item: &PlanItem) -> anyhow::Result<()> {
        let payload = self.objects.read_raw(item.kind, &item.id)?;
        let located = &self.splitter.located;
        let base =
            (item.base.as_ref()).filter(|base| self.other_bases || located.contains_key(*base));
        let base_payload = base
            .map(|base| self.objects.read_raw(item.kind, base))
            .transpose()?;
        let encoded = pack::encode_payload(
            &payload,
            base.map(|base| &base[..]).zip(base_payload.as_deref()),
            pack::DEFAULT_COMPRESSION_LEVEL,
        )?;
        let base = base.filter(|_| matches!(encoded.encoding, Encoding::ZstdDelta));
        let frame = Frame {
            kind: item.kind,
            encoding: encoded.encoding,
            id: &item.id,
            base: base.map(|base| &base[..]),
            size: payload.len() as u64,
            data: &encoded.data,
        };
        let mut bytes = Vec::with_capacity(frame.encoded_len());
        frame.write_to(&mut bytes);
        let splitter = &mut self.splitter;
        splitter.group.bases.extend(base.cloned());
        if self.bases.contains(&item.id) {
            splitter.group.bases_for_later.push(item.id.clone());
        }
        let commit = (item.kind == ObjectKind::Commit).then(|| CommitId::from_bytes(&item.id));
        if let Some(commit) = &commit
            && self.last == Some(commit)
            && splitter.objects > 0
        {
            splitter.flush();
        }
        splitter.push(bytes, payload.len() as u64, commit)
    }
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

/// A fetch that failed after all resumptions.
pub struct FetchFailure {
    pub error: anyhow::Error,
    /// The heads of the commits that arrived. Their history is complete, and jj keeps them.
    pub received: Vec<CommitId>,
}

impl From<anyhow::Error> for FetchFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            received: vec![],
        }
    }
}

/// Why a fetch attempt failed.
enum AttemptError {
    /// Transport failure or truncated response; the fetch can resume.
    Interrupted(anyhow::Error),
    /// The server left out something that a shallow clone lacks, since the clone has a descendant.
    Shallow,
    Fatal(anyhow::Error),
}

impl AttemptError {
    fn classify(err: anyhow::Error) -> Self {
        // What a proxy answers while the server restarts.
        let unavailable = err.downcast_ref::<ServerError>().is_some_and(|server| {
            matches!(
                server.status,
                StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            )
        });
        if unavailable || err.chain().any(|cause| cause.is::<reqwest::Error>()) {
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
                "the server failed while sending the fetch: {} (server error `{}`)",
                one_line(&message),
                one_line(&code)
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
            "\rReceiving objects: {objects} ({})\x1b[K",
            human_bytes(bytes)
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
    /// Whether Git left commits out of this repository.
    shallow: bool,
    recent: ByteLru<(ObjectKind, Bytes), Bytes>,
    commits: Vec<CommitId>,
    /// Parents of every received commit.
    parents: HashMap<Bytes, Vec<Bytes>>,
    object_count: usize,
    bytes: u64,
    wrote_empty_tree: bool,
    progress: Progress,
}

impl<'a> Importer<'a> {
    fn new(objects: &'a GitObjects, shallow: bool) -> Self {
        Self {
            objects,
            shallow,
            recent: ByteLru::new(RECENT_PAYLOADS),
            commits: Vec::new(),
            parents: HashMap::new(),
            object_count: 0,
            bytes: 0,
            wrote_empty_tree: false,
            progress: Progress::new(),
        }
    }

    fn base_payload(&mut self, kind: ObjectKind, base: &Bytes) -> Result<Bytes, AttemptError> {
        if let Some(payload) = self.recent.get(&(kind, base.clone())) {
            return Ok(payload);
        }
        match self.objects.read_raw(kind, base) {
            Ok(payload) => Ok(Bytes::from(payload)),
            Err(WalkError::NotFound { .. }) if self.shallow => Err(AttemptError::Shallow),
            Err(err) => Err(AttemptError::Fatal(anyhow!(
                "the server sent a delta against {kind} {}, which is missing locally: {err}",
                hex::encode(base)
            ))),
        }
    }

    /// Checks that `commit` has all its parents here. One that lacks them is no use, and `git gc`
    /// fails while a ref keeps it.
    fn check_parents(&self, commit: &pb::Commit, id: &Bytes) -> Result<(), AttemptError> {
        let root = &self.objects.format.root_commit_id;
        let missing = commit.parents.iter().find(|parent| {
            *parent != root
                && !self.parents.contains_key(*parent)
                && !self.objects.has_object(parent)
        });
        match missing {
            None => Ok(()),
            Some(_) if self.shallow => Err(AttemptError::Shallow),
            Some(parent) => Err(AttemptError::Fatal(anyhow!(
                "the server sent commit {} without its parent {}, which is missing locally",
                hex::encode(id),
                hex::encode(parent)
            ))),
        }
    }

    fn import(&mut self, frame: OwnedFrame) -> Result<(), AttemptError> {
        let kind = frame.kind;
        let base = frame
            .base
            .as_ref()
            .map(|base| self.base_payload(kind, base))
            .transpose()?;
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
        let parents = match kind {
            ObjectKind::Tree => {
                git::decode_tree(&payload, self.objects.format.object_id_length as usize)
                    .map_err(|err| malformed(err.to_string()))?;
                None
            }
            ObjectKind::Commit => {
                let commit = git::decode_commit(&id, &payload, &self.objects.format)
                    .map_err(|err| malformed(err.to_string()))?;
                self.check_parents(&commit, &id)?;
                if !self.wrote_empty_tree {
                    let empty = self.objects.format.empty_tree_id.clone();
                    self.objects.write_raw(ObjectKind::Tree, &empty, b"")?;
                    self.wrote_empty_tree = true;
                }
                Some(commit.parents)
            }
            ObjectKind::File | ObjectKind::Symlink => None,
        };
        self.objects.write_raw(kind, &id, &payload)?;
        if let Some(parents) = parents
            && let Entry::Vacant(entry) = self.parents.entry(id.clone())
        {
            self.commits.push(CommitId::from_bytes(entry.key()));
            entry.insert(parents);
        }
        self.finish_object(kind, id, payload);
        Ok(())
    }

    fn finish_object(&mut self, kind: ObjectKind, id: Bytes, payload: Vec<u8>) {
        self.object_count += 1;
        let size = payload.len();
        self.recent.put((kind, id), Bytes::from(payload), size);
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
        if self.shallow && !self.has_targets(&header, &request.wants) {
            return Err(AttemptError::Shallow);
        }
        Ok(header)
    }

    /// Whether everything that the fetch asked for is here. The server leaves out what is below
    /// the `haves`, also where Git cut it off.
    fn has_targets(&self, header: &pb::FetchResponseHeader, wants: &[Bytes]) -> bool {
        let refs = header
            .view
            .iter()
            .flat_map(|view| itertools::chain!(&view.bookmarks, &view.tags, &view.proposals));
        refs.filter_map(|r| r.target.as_ref())
            .flat_map(|target| &target.terms)
            .chain(wants)
            .all(|id| self.objects.has_object(id))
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
        Err(_) if buf.len() < varint::MAX_LEN => return Ok(None),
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

/// Fetches into the object database. An interrupted fetch resumes with the
/// heads of the commits received so far as `haves`, after a wait that grows
/// with each of up to [`MAX_FETCH_RETRIES`] attempts in a row that brought no
/// commit. The header of the last attempt wins; commits received before a
/// failure are imported either way.
///
/// `complete_haves` are the `haves` of `request` whose whole history is here,
/// which are fewer in a shallow clone of Git. If the server relies on
/// anything that the others lack, the fetch starts again with only these.
pub async fn fetch_and_import(
    client: &Client,
    objects: &GitObjects,
    mut request: pb::FetchRequest,
    complete_haves: &[Bytes],
) -> Result<FetchOutcome, FetchFailure> {
    let shallow = complete_haves.len() < request.haves.len();
    let mut importer = Importer::new(objects, shallow);
    let mut retries = 0;
    let mut commits_before = 0;
    let result = loop {
        let result = importer.attempt(client, &request).await;
        importer
            .progress
            .finish(importer.object_count, importer.bytes);
        let err = match result {
            Ok(header) => break Ok(header),
            Err(AttemptError::Shallow) => {
                eprintln!("This Git repository is shallow; fetching the history it lacks.");
                importer = Importer::new(objects, false);
                commits_before = 0;
                request.haves = complete_haves.to_vec();
                continue;
            }
            Err(AttemptError::Interrupted(err)) => err,
            Err(AttemptError::Fatal(err)) => break Err(err),
        };
        if importer.commits.len() > commits_before {
            commits_before = importer.commits.len();
            retries = 0;
        }
        // Without any answer yet, the server is rather unreachable than interrupted.
        if importer.bytes == 0 || retries == MAX_FETCH_RETRIES {
            break Err(err);
        }
        let wait = Duration::from_secs(1 << retries).min(MAX_RETRY_WAIT);
        retries += 1;
        let known: HashSet<Bytes> = request.haves.iter().cloned().collect();
        request.haves.extend(
            importer
                .heads()
                .into_iter()
                .map(id_bytes)
                .filter(|id| !known.contains(id)),
        );
        eprintln!(
            "Fetch interrupted ({err:#}); resuming in {} s ({retries}/{MAX_FETCH_RETRIES})",
            wait.as_secs()
        );
        tokio::time::sleep(wait).await;
    };
    // Commits received before a failure are complete; register them either way.
    let heads = importer.heads();
    if !heads.is_empty() {
        git_backend(&objects.store)?
            .import_head_commits(heads.iter().copied())
            .context("failed to import the received commits")?;
    }
    match result {
        Ok(header) => Ok(FetchOutcome {
            header,
            commits: importer.commits,
            objects: importer.object_count,
            bytes: importer.bytes,
        }),
        Err(error) => Err(FetchFailure {
            error,
            received: heads.into_iter().cloned().collect(),
        }),
    }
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
        let mut splitter = PackSplitter::new(max, max);
        for (i, &frames) in groups.iter().enumerate() {
            for j in 0..frames {
                let commit = (j + 1 == frames).then(|| commit_id(i as u8));
                splitter.push(frame(frame_len), frame_len as u64, commit)?;
            }
        }
        splitter.finish()?;
        Ok(splitter.ready.into())
    }

    #[test]
    fn single_pack_when_everything_fits() {
        let packs = split(&[2, 3, 1], 100, 1 << 20).unwrap();
        assert_eq!(packs.len(), 1);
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
        assert_eq!(packs[0].raw_size, 600);
        assert_eq!(packs[1].commits, [commit_id(2)]);
        assert_eq!(packs[1].raw_size, 300);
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
        let max = packed_len(200, 2);
        let mut splitter = PackSplitter::new(max, max);
        splitter.push(frame(100), 100, None).unwrap();
        splitter.push(frame(100), 100, Some(commit_id(0))).unwrap();
        splitter.push(frame(100), 100, None).unwrap();
        splitter.finish().unwrap();
        let packs = splitter.ready;
        assert_eq!(packs.len(), 2);
        assert_eq!(packs[0].commits, [commit_id(0)]);
        assert_eq!(packs[1].raw_size, 100);
        assert!(packs[1].commits.is_empty());
    }

    #[test]
    fn a_pack_names_the_packs_of_its_bases_only() {
        let id = |n: u8| Bytes::from(vec![n; 20]);
        let max = packed_len(200, 2);
        let mut splitter = PackSplitter::new(max, 10 * max);
        // Each group is a pack: the third has more than the target, but not more than the limit.
        for (group, bases) in [(0, vec![]), (1, vec![0]), (2, vec![9, 0, 2]), (3, vec![2])] {
            splitter.group.bases.extend(bases.into_iter().map(id));
            splitter.group.bases_for_later.push(id(group));
            for _ in 0..group {
                splitter.push(frame(100), 100, None).unwrap();
            }
            splitter
                .push(frame(100), 100, Some(commit_id(group)))
                .unwrap();
        }
        splitter.finish().unwrap();
        let packs: Vec<_> = (splitter.ready.iter())
            .map(|pack| (pack.commits.len(), Vec::from_iter(pack.bases.clone())))
            .collect();
        assert_eq!(
            packs,
            [(1, vec![]), (1, vec![0]), (1, vec![0]), (1, vec![2])]
        );
    }

    #[test]
    fn the_cache_is_limited_by_bytes() {
        let mut cache = ByteLru::new(100);
        for n in 0..10 {
            cache.put(n, n, 25);
        }
        assert_eq!((cache.total, cache.map.len()), (100, 4));
        assert_eq!((cache.get(&5), cache.get(&6)), (None, Some(6)));
        cache.put(6, 6, 5);
        cache.put(11, 11, 26);
        assert_eq!((cache.total, cache.get(&11)), (80, None));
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
