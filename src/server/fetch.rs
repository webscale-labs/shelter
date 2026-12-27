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
//! byte-for-byte concatenation of stored frames. Full clones (no haves, no
//! filters) are additionally cached in storage per view, so repeated clones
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

use bytes::Bytes;
use futures::StreamExt as _;
use futures::stream::BoxStream;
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
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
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
use crate::server::storage::CloneKind;

/// Change ID -> commits the client has with that change ID.
type PredecessorHints = HashMap<Bytes, Vec<Bytes>>;

type Chunk = Result<Bytes, std::io::Error>;
type Chunks = mpsc::Sender<Chunk>;

/// Flush the pack writer to the response once this much is buffered.
const CHUNK_SIZE: usize = 256 * 1024;

/// Adjacent stored frames are copied with reads of at most this size.
const MAX_READ: u64 = 8 << 20;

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
    hidden: Overlay,
}

/// Answers a fetch. `hidden` has the packs of the hidden refs whose commits the caller may fetch.
pub async fn fetch(
    project: Arc<Project>,
    request: pb::FetchRequest,
    hidden: Overlay,
) -> ApiResult<Response> {
    project.refresh().await?;
    let full_clone = request.haves.is_empty()
        && request.wants.is_empty()
        && request.bookmarks.is_empty()
        && request.proposals.is_empty()
        && !request.skip_tags;
    if full_clone && project.limits().clone_cache_max > 0 {
        return cached_clone(project, request).await;
    }
    let selection = select(&project, project.current_view(), &request, hidden)?;
    let abort_record = request
        .capabilities
        .iter()
        .any(|capability| capability == CAPABILITY_ABORT_RECORD);
    Ok(stream_response(project, selection, abort_record))
}

/// Selects what a fetch of `view` (the project's current view) sends.
fn select(
    project: &Project,
    view: pb::View,
    request: &pb::FetchRequest,
    hidden: Overlay,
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

/// Copies frames into the pack writer. Adjacent frames of the same pack are
/// fetched with a single read.
async fn copy_frames(
    project: &Project,
    frames: &[FrameRef],
    writer: &mut PackWriter,
) -> ApiResult<()> {
    let mut i = 0;
    while i < frames.len() {
        let first = &frames[i];
        let mut end = first.offset + u64::from(first.len);
        let mut j = i + 1;
        while j < frames.len()
            && Arc::ptr_eq(&frames[j].pack, &first.pack)
            && frames[j].offset == end
            && end - first.offset < MAX_READ
        {
            end += u64::from(frames[j].len);
            j += 1;
        }
        let run = project
            .read_pack_range(&first.pack, first.offset, (end - first.offset) as u32)
            .await?;
        let mut at = 0usize;
        for frame in &frames[i..j] {
            writer.push_encoded_frame(&run[at..at + frame.len as usize]);
            at += frame.len as usize;
        }
        i = j;
    }
    Ok(())
}

/// Plans and writes the pack commit by commit, sending it in chunks.
async fn write_pack(project: &Project, selection: &Selection, tx: &Chunks) -> ApiResult<()> {
    let source = ProjectSource {
        project,
        overlay: Some(&selection.hidden),
    };
    let mut planner = Planner::new(&source, project.root_commit_id(), project.empty_tree_id());
    let mut writer = PackWriter::new();
    // Send the pack header at once, so an abort record always follows it.
    if tx
        .send(Ok(Bytes::from(writer.take_buffered())))
        .await
        .is_err()
    {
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
        copy_frames(project, &frames, &mut writer).await?;
        if writer.buffered_len() >= CHUNK_SIZE
            && tx
                .send(Ok(Bytes::from(writer.take_buffered())))
                .await
                .is_err()
        {
            return Ok(()); // client went away
        }
    }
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

fn stream_response(project: Arc<Project>, selection: Selection, abort_record: bool) -> Response {
    fetch_response(Body::from_stream(ReceiverStream::new(spawn_producer(
        project,
        selection,
        abort_record,
    ))))
}

/// Answers a full clone with `303 See Other` to its content-addressed,
/// immutable cache entry (`clones/{hash}`, relative to `.../fetch`),
/// building the entry if needed. The redirect target is a plain `GET` that
/// the client may cache forever ([`IMMUTABLE_PRIVATE`]), and repeated clones of one view cost the
/// server one tiny lookup. Only one task builds an entry at a time; concurrent
/// cloners wait for it. Responses larger than the cache limit are streamed
/// instead. Storing an entry retires the entries of earlier views; they stay
/// downloadable for the superseded grace period.
async fn cached_clone(project: Arc<Project>, request: pb::FetchRequest) -> ApiResult<Response> {
    // One read of the view: the snapshot must hold exactly the view it is stored under.
    let view = project.current_view();
    let view_key = view_key(&view);
    let snapshot = clone_snapshot(&project, CloneKind::Shelter, &view_key, async || {
        let selection = select(&project, view, &request, Overlay::default())?;
        // Snapshots are shared by every cloner, so they never carry an abort record.
        Ok(spawn_producer(project.clone(), selection, false))
    })
    .await?;
    Ok(match snapshot {
        CloneSnapshot::Stored(hash) | CloneSnapshot::Built { hash, .. } => redirect_to_clone(&hash),
        CloneSnapshot::Streamed(body) => fetch_response(Body::from_stream(body)),
    })
}

/// The full clone of one view, as [`clone_snapshot`] gives it.
pub(crate) enum CloneSnapshot<E> {
    /// The stored snapshot `hash`.
    Stored(String),
    /// A snapshot this call built and stored as `hash`.
    Built { hash: String, body: Bytes },
    /// A response larger than the cache limit, streamed instead of stored.
    Streamed(BoxStream<'static, Result<Bytes, E>>),
}

/// The full clone of `kind` of the view `view_key`: its stored snapshot, or the chunks of
/// `produce`, stored unless they outgrow the cache limit. Only one task of a project builds a
/// snapshot at a time; concurrent cloners wait for it, then find it stored.
pub(crate) async fn clone_snapshot<E: Send + 'static>(
    project: &Project,
    kind: CloneKind,
    view_key: &str,
    produce: impl AsyncFnOnce() -> ApiResult<mpsc::Receiver<Result<Bytes, E>>>,
) -> ApiResult<CloneSnapshot<E>>
where
    ApiError: From<E>,
{
    let storage = &project.storage;
    if let Some(hash) = storage.clone_for_view(project.id, kind, view_key).await? {
        return Ok(CloneSnapshot::Stored(hash));
    }
    let _guard = project.clone_lock.lock().await;
    if let Some(hash) = storage.clone_for_view(project.id, kind, view_key).await? {
        return Ok(CloneSnapshot::Stored(hash));
    }
    let mut rx = produce().await?;
    let limit = project.limits().clone_cache_max;
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut size = 0u64;
    while let Some(chunk) = rx.recv().await {
        let chunk = chunk?;
        size += chunk.len() as u64;
        chunks.push(chunk);
        if size > limit {
            let head = futures::stream::iter(chunks.into_iter().map(Ok));
            return Ok(CloneSnapshot::Streamed(
                head.chain(ReceiverStream::new(rx)).boxed(),
            ));
        }
    }
    let body = Bytes::from(chunks.concat());
    let hash = storage
        .put_clone(project.id, kind, view_key, body.clone())
        .await?;
    tracing::info!(project = %project.key, clone = %hash, ?kind, "cached full clone");
    Ok(CloneSnapshot::Built { hash, body })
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
        snapshot.into_body(),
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
