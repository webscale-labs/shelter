//! `POST .../fetch`: negotiation and pack streaming.
//!
//! The server answers a fetch in a single round trip:
//!
//! 1. Resolve the requested refs in the current view to commit IDs
//!    (`wants`), drop unknown `haves`, and compute
//!    `ancestors(wants) - ancestors(haves)` on the commit graph.
//! 2. Send a length-delimited `FetchResponseHeader` right away.
//! 3. Plan the objects commit by commit with the shared
//!    [`Planner`](shelter_proto::walk::Planner), and stream each commit's
//!    frames as soon as they are planned: the delta frame the pusher
//!    uploaded if the receiver is guaranteed to have its base, the full
//!    frame otherwise. The pack's end record carries the object count.
//!
//! Nothing is compressed or decompressed on this path: the pack is a
//! byte-for-byte concatenation of stored frames. It is read at most
//! [`MAX_READ`] bytes at a time, and sent in chunks of [`CHUNK_SIZE`] as the
//! client takes them. Full clones (no haves, no
//! filters) are additionally cached in storage per view ([`clone_snapshot`]), so repeated clones
//! (CI, mirrors, scrapers) cost one sequential read instead of a walk of
//! the whole project.
//!
//! Proposal refs (`View.proposals`) are sent only when requested by name
//! (`FetchRequest.proposals`): the response holds exactly the requested
//! names that exist, and their commits join the wants. Full clones request
//! none, so the clone cache key covers bookmarks and tags only.
//!
//! `FetchRequest.wants` names commits by ID. One that only a hidden ref keeps
//! ([`hidden_refs`](crate::server::hidden_refs)) is sent to those who may read that ref, and is
//! unknown to everyone else.
//!
//! `FetchRequest.capabilities` lists optional features the client handles;
//! with `abort-record`, a failure after the response started ends the pack
//! with an abort record carrying the error instead of cutting the
//! connection.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use parking_lot::Mutex;
use prost::Message as _;
use shelter_proto::ObjectKind;
use shelter_proto::http::CAPABILITY_ABORT_RECORD;
use shelter_proto::http::CONTENT_TYPE_FETCH;
use shelter_proto::http::error_code;
use shelter_proto::pack;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_proto::walk::PlanItem;
use shelter_proto::walk::Planner;
use tokio::io::AsyncSeekExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;
use tracing::Instrument as _;
use treat::assets::AssetId;
use treat::axum::body::Body;
use treat::axum::http::HeaderMap;
use treat::axum::http::header;
use treat::axum::response::IntoResponse;
use treat::axum::response::Response;

use crate::server::api::{IMMUTABLE_PRIVATE, if_none_match};
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::project::Overlay;
use crate::server::project::PackMeta;
use crate::server::project::Project;
use crate::server::project::ProjectSource;
use crate::server::storage::{CloneKind, stored_response};
use crate::server::typeid::UserId;

/// Change ID -> commits the client has with that change ID.
type PredecessorHints = HashMap<Bytes, Vec<Bytes>>;

type Chunk = Result<Bytes, std::io::Error>;
type Chunks = mpsc::Sender<Chunk>;

/// Flush the pack writer to the response once this much is buffered.
const CHUNK_SIZE: usize = 256 * 1024;

/// Stored frames are copied with reads of at most this size, adjacent ones together.
const MAX_READ: u64 = 4 << 20;

/// Most commits the client has, outside the wanted history, offered to the planner as bases.
const MAX_HINTS: usize = 10_000;

/// A stored frame to copy into the response.
struct FrameRef {
    pack: Arc<PackMeta>,
    offset: u64,
    len: u32,
}

/// What a fetch sends: the header and the commits to plan, in topological
/// order.
struct Selection {
    header: pb::FetchResponseHeader,
    commits: Vec<Bytes>,
    hints: PredecessorHints,
    /// The packs of the hidden refs that hold some of `commits`.
    hidden: Arc<Overlay>,
}

/// Answers a fetch. `hidden` has the packs of the hidden refs whose commits the caller may fetch.
pub async fn fetch(
    project: Arc<Project>,
    request: pb::FetchRequest,
    hidden: Arc<Overlay>,
    user: Option<&UserId>,
) -> ApiResult<Response> {
    project.refresh().await?;
    let full_clone = request.haves.is_empty()
        && request.wants.is_empty()
        && request.bookmarks.is_empty()
        && request.proposals.is_empty()
        && !request.skip_tags;
    if full_clone && project.limits().clone_cache_max > 0 {
        return cached_clone(project, request, user).await;
    }
    let place = place(&project, user, Some(PLACE_WAIT)).await?;
    let selection = select(&project, project.current_view(), &request, hidden)?;
    let abort_record = takes_abort_record(&request);
    Ok(stream_response(project, selection, abort_record, place))
}

/// How long a fetch waits for a [`place`]. `shl` leaves when it gets nothing for a minute, of which
/// a clone may have waited [`Limits::clone_wait`](crate::server::project::Limits::clone_wait).
pub(crate) const PLACE_WAIT: Duration = Duration::from_secs(30);

/// The place of a fetch that is planned for one client of `user` ([`Work::admit_fetch`]), to be held
/// until its response is sent. Visitors have the limit of all their requests instead.
///
/// [`Work::admit_fetch`]: crate::server::work::Work::admit_fetch
pub(crate) async fn place(
    project: &Project,
    user: Option<&UserId>,
    patience: Option<Duration>,
) -> ApiResult<Option<OwnedSemaphorePermit>> {
    match user {
        Some(user) => (project.caches().work.admit_fetch(user, patience).await).map(Some),
        None => Ok(None),
    }
}

fn takes_abort_record(request: &pb::FetchRequest) -> bool {
    let mut capabilities = request.capabilities.iter();
    capabilities.any(|capability| capability == CAPABILITY_ABORT_RECORD)
}

/// Selects what a fetch of `view` (the project's current view) sends.
fn select(
    project: &Project,
    view: pb::View,
    request: &pb::FetchRequest,
    hidden: Arc<Overlay>,
) -> ApiResult<Selection> {
    let unpublished = wanted_hidden(project, &hidden, &request.wants);
    let partial = !request.bookmarks.is_empty();
    let requested: HashSet<&str> = request.bookmarks.iter().map(String::as_str).collect();
    let bookmarks: Vec<pb::Ref> = view
        .bookmarks
        .into_iter()
        .filter(|r| !partial || requested.contains(r.name.as_str()))
        .collect();
    let tags: Vec<pb::Ref> = if request.skip_tags {
        Vec::new()
    } else {
        view.tags
    };
    let requested_proposals: HashSet<&str> = request.proposals.iter().map(String::as_str).collect();
    let proposals: Vec<pb::Ref> = view
        .proposals
        .into_iter()
        .filter(|r| requested_proposals.contains(r.name.as_str()))
        .collect();

    let (commits, hints) =
        project.with_graph(|graph| -> ApiResult<(Vec<Bytes>, PredecessorHints)> {
            let mut wants = Vec::new();
            for target in bookmarks
                .iter()
                .chain(&tags)
                .chain(&proposals)
                .filter_map(|r| r.target.as_ref())
            {
                for id in target.added_ids() {
                    let node = graph.lookup(id).ok_or_else(|| {
                        ApiError::internal(format!(
                            "ref target {} is not in the graph",
                            hex::encode(id)
                        ))
                    })?;
                    wants.push(node);
                }
            }
            // The parents of the hidden commits are published, or hidden commits themselves.
            let new: HashSet<&Bytes> = unpublished.iter().collect();
            let parents = unpublished
                .iter()
                .flat_map(|id| &hidden.commits[id].parents)
                .chain(&request.wants)
                .filter(|id| !new.contains(id));
            for id in parents {
                let node = graph.lookup(id).ok_or_else(|| unknown_commit(id))?;
                wants.push(node);
            }
            let haves: Vec<_> = request
                .haves
                .iter()
                .filter_map(|id| graph.lookup(id))
                .collect();
            let missing = graph.missing(&wants, &haves);
            // Commits the client has that are not in the wanted history are
            // mostly earlier versions of rewritten changes; index them by
            // change ID so the planner can use them as bases.
            let mut hints: PredecessorHints = HashMap::new();
            if !missing.is_empty() && !haves.is_empty() {
                for node in graph.missing(&haves, &wants).into_iter().take(MAX_HINTS) {
                    if let Some(commit) = graph.commit(graph.id(node)) {
                        hints
                            .entry(commit.change_id.clone())
                            .or_default()
                            .push(graph.id(node).clone());
                    }
                }
            }
            let ids = missing
                .into_iter()
                .map(|node| graph.id(node).clone())
                .chain(unpublished.iter().cloned())
                .collect();
            Ok((ids, hints))
        })?;
    tracing::info!(
        project = %project.key,
        commits = commits.len(),
        haves = request.haves.len(),
        "fetch selected"
    );
    Ok(Selection {
        header: pb::FetchResponseHeader {
            view: Some(pb::View {
                op_seq: view.op_seq,
                bookmarks,
                tags,
                proposals,
                restores: project.restores.clone(),
            }),
            partial,
        },
        commits,
        hints,
        hidden,
    })
}

/// The error of a wanted commit that doesn't exist, or that the caller may not have.
pub fn unknown_commit(id: &[u8]) -> ApiError {
    ApiError::not_found(
        "unknown_commit",
        format!("commit {} not found", hex::encode(id)),
    )
}

/// The commits of `hidden` that `wants` reach and that are not published, parents first.
fn wanted_hidden(project: &Project, hidden: &Overlay, wants: &[Bytes]) -> Vec<Bytes> {
    project.with_graph(|graph| {
        let new = |id: &Bytes| !graph.contains(id) && hidden.commits.contains_key(id);
        let mut order = Vec::new();
        let mut seen = HashSet::new();
        let wanted = wants.iter().filter(|id| new(id));
        let mut stack: Vec<(&Bytes, bool)> = wanted.map(|id| (id, false)).collect();
        while let Some((id, expanded)) = stack.pop() {
            if expanded {
                order.push(id.clone());
            } else if seen.insert(id) {
                stack.push((id, true));
                let parents = hidden.commits[id].parents.iter();
                stack.extend(parents.filter(|id| new(id)).map(|id| (id, false)));
            }
        }
        order
    })
}

/// Picks the stored frame to send for each planned object. A delta frame
/// is only usable if the receiver is guaranteed to have its base: the
/// planner's suggested base (which the receiver has by construction), or an
/// object sent earlier in this response.
fn choose_frames(
    project: &Project,
    hidden: &Overlay,
    items: &[PlanItem],
    sent: &mut HashSet<(ObjectKind, Bytes)>,
) -> ApiResult<Vec<FrameRef>> {
    let mut frames = Vec::with_capacity(items.len());
    for item in items {
        let loc = project
            .locate_in(Some(hidden), item.kind, &item.id)
            .ok_or_else(|| {
                ApiError::internal(format!("{} {} vanished", item.kind, hex::encode(&item.id)))
            })?;
        let frame = match &loc.delta {
            Some(delta)
                if item.base.as_ref() == Some(&delta.base)
                    || sent.contains(&(item.kind, delta.base.clone())) =>
            {
                FrameRef {
                    pack: loc.pack.clone(),
                    offset: delta.offset,
                    len: delta.len,
                }
            }
            _ => FrameRef {
                pack: loc.pack.clone(),
                offset: loc.offset,
                len: loc.len,
            },
        };
        frames.push(frame);
        sent.insert((item.kind, item.id.clone()));
    }
    Ok(frames)
}

/// The pack of a response, which goes to the client in chunks.
struct Sender<'a> {
    project: &'a Project,
    writer: PackWriter,
    tx: &'a Chunks,
}

/// The client went away.
struct Gone;

impl Sender<'_> {
    /// Sends what the writer has.
    async fn flush(&mut self) -> Result<(), Gone> {
        let chunk = Bytes::from(self.writer.take_buffered());
        self.tx.send(Ok(chunk)).await.map_err(|_| Gone)
    }

    /// Appends the next bytes of a frame, which `last` ends.
    async fn push(&mut self, bytes: &[u8], last: bool) -> Result<(), Gone> {
        let mut pieces = bytes.chunks(CHUNK_SIZE).peekable();
        while let Some(piece) = pieces.next() {
            self.writer
                .push_frame_part(piece, last && pieces.peek().is_none());
            if self.writer.buffered_len() >= CHUNK_SIZE {
                self.flush().await?;
            }
        }
        Ok(())
    }

    /// Copies stored `frames`. Adjacent ones of the same pack are fetched with a single read.
    async fn copy(&mut self, frames: &[FrameRef]) -> ApiResult<Result<(), Gone>> {
        let mut i = 0;
        while i < frames.len() {
            let first = &frames[i];
            let mut end = first.offset + u64::from(first.len);
            let mut j = i + 1;
            while let Some(next) = frames.get(j)
                && Arc::ptr_eq(&next.pack, &first.pack)
                && next.offset == end
                && end + u64::from(next.len) - first.offset <= MAX_READ
            {
                end += u64::from(next.len);
                j += 1;
            }
            // More than one read is only for a single large frame.
            let mut at = first.offset;
            while at < end {
                let len = MAX_READ.min(end - at);
                let run = self.project.read_pack_range(&first.pack, at, len as u32);
                let mut run = run.await?;
                at += len;
                for frame in &frames[i..j] {
                    let part = run.split_to(run.len().min(frame.len as usize));
                    let last = j - i > 1 || at == end;
                    if self.push(&part, last).await.is_err() {
                        return Ok(Err(Gone));
                    }
                }
            }
            i = j;
        }
        Ok(Ok(()))
    }
}

/// Plans and writes the pack commit by commit, sending it in chunks.
async fn write_pack(project: &Project, selection: &Selection, tx: &Chunks) -> ApiResult<()> {
    let source = ProjectSource {
        project,
        overlay: Some(&selection.hidden),
    };
    let mut planner = Planner::new(&source, project.root_commit_id(), project.empty_tree_id());
    let mut pack = Sender {
        project,
        writer: PackWriter::new(),
        tx,
    };
    // Send the pack header at once, so an abort record always follows it.
    if pack.flush().await.is_err() {
        return Ok(());
    }
    let mut sent = HashSet::new();
    for id in &selection.commits {
        let change_id = project.with_graph(|graph| graph.commit(id).map(|c| c.change_id.clone()));
        let hints = change_id
            .and_then(|change_id| selection.hints.get(&change_id))
            .map(Vec::as_slice)
            .unwrap_or_default();
        planner.add_commit_with_hints(id, hints).await?;
        let frames = choose_frames(project, &selection.hidden, &planner.take_items(), &mut sent)?;
        if pack.copy(&frames).await?.is_err() {
            return Ok(());
        }
    }
    let mut writer = pack.writer;
    let objects = writer.object_count();
    let mut last = writer.take_buffered();
    let (rest, _) = writer.finish();
    last.extend_from_slice(&rest);
    let _ = tx.send(Ok(Bytes::from(last))).await;
    tracing::info!(
        project = %project.key,
        commits = selection.commits.len(),
        objects,
        "fetch sent"
    );
    Ok(())
}

/// Sends the header, then the pack, from a background task. A failure ends
/// the pack with an abort record if `abort_record` is set, and aborts the
/// body otherwise.
fn spawn_producer(
    project: Arc<Project>,
    selection: Selection,
    abort_record: bool,
) -> mpsc::Receiver<Chunk> {
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(async move {
        let header = Bytes::from(selection.header.encode_length_delimited_to_vec());
        if tx.send(Ok(header)).await.is_err() {
            return;
        }
        if let Err(err) = write_pack(&project, &selection, &tx).await {
            tracing::error!(project = %project.key, "fetch stream failed: {err}");
            let chunk = if abort_record {
                Ok(Bytes::from(pack::abort_record(err.code, &err.message)))
            } else {
                // Aborting the body makes the client see a truncated pack.
                Err(std::io::Error::other(err.to_string()))
            };
            let _ = tx.send(chunk).await;
        }
    });
    rx
}

fn fetch_response(body: Body) -> Response {
    ([(header::CONTENT_TYPE, CONTENT_TYPE_FETCH)], body).into_response()
}

fn stream_response(
    project: Arc<Project>,
    selection: Selection,
    abort_record: bool,
    place: Option<OwnedSemaphorePermit>,
) -> Response {
    let chunks = ReceiverStream::new(spawn_producer(project, selection, abort_record));
    let chunks = chunks.inspect(move |_| {
        let _held = &place;
    });
    fetch_response(Body::from_stream(chunks))
}

/// Answers a full clone with `303 See Other` to its content-addressed,
/// immutable cache entry (`clones/{hash}`, relative to `.../fetch`),
/// building the entry if needed. The redirect target is a plain `GET` that
/// the client may cache forever ([`IMMUTABLE_PRIVATE`]), and repeated clones of one view cost the
/// server one tiny lookup. Responses larger than the cache limit are streamed
/// instead. Storing an entry retires the entries of earlier views; they stay
/// downloadable for the superseded grace period.
async fn cached_clone(
    project: Arc<Project>,
    request: pb::FetchRequest,
    user: Option<&UserId>,
) -> ApiResult<Response> {
    // One read of the view: the snapshot must hold exactly the view it is stored under. Any number
    // of clients may wait here, so none has a copy.
    let op = project.current_op();
    let produce = {
        let (project, op, request) = (project.clone(), op.clone(), request.clone());
        move || async move {
            let selection = select(&project, view_of(&op), &request, Arc::default())?;
            // Snapshots are shared by every cloner, so they never carry an abort record.
            Ok(spawn_producer(project, selection, false))
        }
    };
    let kind = CloneKind::Shelter;
    let mut build = match clone_snapshot(&project, kind, &op, produce).await? {
        Snapshot::Stored(hash) => return Ok(redirect_to_clone(&hash)),
        Snapshot::Building(build) => Some(build),
        Snapshot::Missing => None,
    };
    if let Some(running) = &mut build {
        match timeout(project.limits().clone_wait, running.done()).await {
            Ok(Some(hash)) => return Ok(redirect_to_clone(&hash)),
            Ok(None) => build = None,
            Err(_) => {}
        }
    }
    // Whatever comes first: the snapshot may still be ready before a place is free.
    let ready = async {
        match &mut build {
            Some(build) => match build.done().await {
                Some(hash) => hash,
                None => std::future::pending().await,
            },
            None => std::future::pending().await,
        }
    };
    let place = tokio::select! {
        biased;
        place = place(&project, user, Some(PLACE_WAIT)) => place?,
        hash = ready => return Ok(redirect_to_clone(&hash)),
    };
    let selection = select(&project, view_of(&op), &request, Arc::default())?;
    let abort_record = takes_abort_record(&request);
    Ok(stream_response(project, selection, abort_record, place))
}

pub(crate) fn view_of(op: &pb::StoredOperation) -> pb::View {
    op.view.clone().unwrap_or_default()
}

/// The builds of clone snapshots that run in a project, by the protocol and the [`view_key`].
#[derive(Default)]
pub struct CloneBuilds(pub(crate) Mutex<HashMap<(CloneKind, String), BuildState>>);

/// `None` until the build is done, then the hash of the snapshot, if there is one.
type BuildState = watch::Sender<Option<Option<String>>>;

/// The build of a clone snapshot, for one of those who share it. A build whose last client leaves
/// goes on for [`Limits::clone_build_kept`](crate::server::project::Limits::clone_build_kept), and
/// then ends.
pub(crate) struct CloneBuild(watch::Receiver<Option<Option<String>>>);

impl CloneBuild {
    /// The hash of the snapshot once it is stored, or `None` if that failed.
    pub(crate) async fn done(&mut self) -> Option<String> {
        // An error is a build that panicked.
        let done = self.0.wait_for(Option::is_some).await.ok()?;
        done.clone().flatten()
    }
}

/// What [`clone_snapshot`] found.
pub(crate) enum Snapshot {
    /// The hash of the stored snapshot.
    Stored(String),
    /// It is being built.
    Building(CloneBuild),
    /// There will be none, so the caller sends the clone itself.
    Missing,
}

/// The snapshot of the full clone of `kind` of the view of `op`. If there is none, it is built from
/// the chunks of `produce`. All who ask for the same one share one build.
///
/// A snapshot only saves work: without one, the clone is streamed. So a build that fails is logged,
/// and fails no clone. One that outgrows the cache limit is remembered until a prune, or until the
/// clone has fewer commits ([`Storage::clone_exceeds`]). While
/// [`Limits::clone_builds`](crate::server::project::Limits::clone_builds) others run, none is built:
/// that bounds the memory of their plans and their files.
///
/// [`Storage::clone_exceeds`]: crate::server::storage::Storage::clone_exceeds
pub(crate) async fn clone_snapshot<E, F>(
    project: &Arc<Project>,
    kind: CloneKind,
    op: &pb::StoredOperation,
    produce: impl FnOnce() -> F + Send + 'static,
) -> ApiResult<Snapshot>
where
    E: Send + 'static,
    F: Future<Output = ApiResult<mpsc::Receiver<Result<Bytes, E>>>> + Send + 'static,
    ApiError: From<E>,
{
    let storage = &project.storage;
    let view_key = op
        .view
        .as_ref()
        .map_or_else(|| view_key(&pb::View::default()), view_key);
    if let Some(hash) = storage.clone_for_view(project.id, kind, &view_key).await? {
        return Ok(Snapshot::Stored(hash));
    }
    let key = (kind, view_key);
    let running = |builds: &HashMap<_, BuildState>| {
        let build = builds.get(&key)?;
        Some(Snapshot::Building(CloneBuild(build.subscribe())))
    };
    if let Some(build) = running(&project.clones.0.lock()) {
        return Ok(build);
    }
    let commits = clone_size(project, op);
    let most = project.limits().clone_cache_max;
    if storage
        .clone_exceeds(project.id, kind, most, commits)
        .await?
    {
        return Ok(Snapshot::Missing);
    }
    let mut builds = project.clones.0.lock();
    if let Some(build) = running(&builds) {
        return Ok(build);
    }
    let Ok(permit) = project.caches().work.clones.clone().try_acquire_owned() else {
        return Ok(Snapshot::Missing);
    };
    let (sender, done) = watch::channel(None);
    builds.insert(key.clone(), sender.clone());
    drop(builds);
    let entry = BuildEntry {
        project: project.clone(),
        key,
    };
    let build = async move {
        let _permit = permit;
        let (project, (kind, view_key)) = (&entry.project, &entry.key);
        let built = tokio::select! {
            built = build_snapshot(project, *kind, view_key, commits, produce) => built,
            () = abandoned(&sender, project.limits().clone_build_kept) => return,
        };
        let hash = built.unwrap_or_else(|err| {
            tracing::error!(project = %project.key, ?kind, "caching a full clone failed: {err}");
            None
        });
        sender.send_replace(Some(hash));
    };
    tokio::spawn(build.in_current_span());
    Ok(Snapshot::Building(CloneBuild(done)))
}

/// The entry of a build in [`CloneBuilds`], which goes with it, however it ends.
struct BuildEntry {
    project: Arc<Project>,
    key: (CloneKind, String),
}

impl Drop for BuildEntry {
    fn drop(&mut self) {
        self.project.clones.0.lock().remove(&self.key);
    }
}

/// Returns once nobody has waited for `build` for as long as `kept`.
async fn abandoned(build: &BuildState, kept: Duration) {
    loop {
        build.closed().await;
        tokio::time::sleep(kept).await;
        if build.receiver_count() == 0 {
            return;
        }
    }
}

/// How many commits the full clone of `op` has.
fn clone_size(project: &Project, op: &pb::StoredOperation) -> usize {
    project.with_graph(|graph| {
        let refs = op
            .view
            .iter()
            .flat_map(|view| view.bookmarks.iter().chain(&view.tags));
        let ids = refs
            .filter_map(|r| r.target.as_ref())
            .flat_map(|target| target.added_ids());
        let wants: Vec<_> = ids.filter_map(|id| graph.lookup(id)).collect();
        graph.missing(&wants, &[]).len()
    })
}

/// Builds and stores a snapshot, by way of a file; gives its hash. `None` if it outgrows the cache
/// limit.
async fn build_snapshot<E, F>(
    project: &Project,
    kind: CloneKind,
    view_key: &str,
    commits: usize,
    produce: impl FnOnce() -> F,
) -> ApiResult<Option<String>>
where
    F: Future<Output = ApiResult<mpsc::Receiver<Result<Bytes, E>>>>,
    ApiError: From<E>,
{
    let storage = &project.storage;
    // Another build may have ended since the caller looked.
    if let Some(hash) = storage.clone_for_view(project.id, kind, view_key).await? {
        return Ok(Some(hash));
    }
    let most = project.limits().clone_cache_max;
    let mut chunks = produce().await?;
    let file = tempfile::tempfile_in(storage.local_dir())?;
    let mut file = tokio::fs::File::from_std(file);
    let mut size = 0u64;
    while let Some(chunk) = chunks.recv().await {
        let chunk = chunk?;
        size += chunk.len() as u64;
        if size > most {
            (storage.set_clone_exceeds(project.id, kind, most, commits)).await?;
            tracing::info!(project = %project.key, ?kind, "the full clone is too large to cache");
            return Ok(None);
        }
        file.write_all(&chunk).await?;
    }
    // Only this reports a failure of the last write.
    file.flush().await?;
    file.rewind().await?;
    // Never in the place of the snapshot of a newer view.
    let current = self::view_key(&project.current_view()) == view_key;
    let view_key = current.then_some(view_key);
    let hash = storage.put_clone(project.id, kind, view_key, file).await?;
    tracing::info!(project = %project.key, clone = %hash, ?kind, "cached full clone");
    Ok(Some(hash))
}

fn redirect_to_clone(hash: &str) -> Response {
    // Relative to `.../fetch`, so it works behind path-prefixing proxies.
    (
        treat::axum::http::StatusCode::SEE_OTHER,
        [(header::LOCATION, format!("clones/{hash}"))],
    )
        .into_response()
}

/// `GET .../clones/{hash}`: a cached full-clone response.
/// Content-addressed, so it is cacheable forever.
pub async fn clone_body(
    project: Arc<Project>,
    hash: &str,
    headers: &HeaderMap,
) -> ApiResult<Response> {
    if hash.parse::<AssetId>().is_err() {
        return Err(ApiError::bad_request("bad_clone_id", "invalid clone id"));
    }
    let etag = format!("\"{hash}\"");
    let cache_headers = [
        (header::CACHE_CONTROL, IMMUTABLE_PRIVATE.to_owned()),
        (header::ETAG, etag.clone()),
    ];
    let Some(snapshot) = project.storage.read_clone(project.id, hash).await? else {
        return Err(clone_expired());
    };
    if if_none_match(headers, &etag) {
        return Ok((treat::axum::http::StatusCode::NOT_MODIFIED, cache_headers).into_response());
    }
    Ok((
        [(header::CONTENT_TYPE, CONTENT_TYPE_FETCH.to_owned())],
        cache_headers,
        stored_response(snapshot),
    )
        .into_response())
}

fn clone_expired() -> ApiError {
    ApiError::not_found(
        error_code::CLONE_EXPIRED,
        "this clone snapshot has been superseded; fetch again",
    )
}

/// A stable name for the bookmarks and tags of a view, the refs a full clone
/// sends (the op sequence number and the proposals are left out so that
/// operations that don't change them, like compaction or a proposal update,
/// keep the cache warm).
pub(crate) fn view_key(view: &pb::View) -> String {
    // The encoding of a `View` with only these refs, without copying them into one.
    let mut refs = Vec::new();
    for bookmark in &view.bookmarks {
        prost::encoding::message::encode(2, bookmark, &mut refs);
    }
    for tag in &view.tags {
        prost::encoding::message::encode(3, tag, &mut refs);
    }
    let hash = blake3::hash(&refs);
    hex::encode(&hash.as_bytes()[..16])
}
