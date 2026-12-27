//! What visitors without an account may make the server do: which revisions they may name
//! ([`check_rev`]) and read ([`check_reads`]), and how much at once. Their limits are apart from
//! those of everyone else, so a crawler slows down only other visitors:
//!
//! | Limit | Holds | For |
//! | --- | --- | --- |
//! | [`Limits::visitor_renders`] | a page | its render ([`page_cache`](crate::server::page_cache)) |
//! | [`Limits::visitor_sign_ins`] | a page to sign in | its render |
//! | [`Limits::visitor_reads`] | a read of a page or of REST | the read ([`admit_read`]) |
//! | [`Limits::visitor_project_reads`] | the same, of one project | the read |
//! | [`Limits::visitor_transfers`] | a protocol, Git, or REST request | its response ([`hold`]) |
//! | [`Limits::visitor_page_bytes`] | the bytes of a large page or answer of a call | its response ([`hold_page`]) |
//! | [`Limits::visitor_body_bytes`] | the bytes of the bodies that arrive | the request ([`read_query`], [`read_form`]) |
//!
//! No permit but those of a response wait for the client: a body arrives before its request takes
//! one, and a page renders to its end whether or not the client reads it.
//!
//! The limit of a project's reads is below that of its jj jobs, so users always find room there.
//! What else visitors share with users makes a difference between them by [`reading`]: the memory
//! for large merges and diffs, and the reads that run once for all who ask.
//!
//! None of this holds for a page that renders for a user, also when it shows what a visitor gets
//! ([`Visitor::is_limited`]).
//!
//! [`Limits::visitor_renders`]: crate::server::project::Limits::visitor_renders
//! [`Limits::visitor_sign_ins`]: crate::server::project::Limits::visitor_sign_ins
//! [`Limits::visitor_reads`]: crate::server::project::Limits::visitor_reads
//! [`Limits::visitor_project_reads`]: crate::server::project::Limits::visitor_project_reads
//! [`Limits::visitor_transfers`]: crate::server::project::Limits::visitor_transfers
//! [`Limits::visitor_page_bytes`]: crate::server::project::Limits::visitor_page_bytes
//! [`Limits::visitor_body_bytes`]: crate::server::project::Limits::visitor_body_bytes

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use futures::StreamExt as _;
use parking_lot::Mutex;
use sea_orm::FromQueryResult;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::timeout;
use treat::axum::body::{Body, HttpBody as _};
use treat::axum::http::{HeaderValue, StatusCode, header};
use treat::axum::response::Response;

use crate::AppState;
use crate::server::access;
use crate::server::api::{self, IMMUTABLE_PRIVATE, IMMUTABLE_SHARED, MAX_QUERY_BODY};
use crate::server::auth::Visitor;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::proposals::rows::project_id;
use crate::server::query::statement;
use crate::server::reads;
use crate::server::repo::snapshot::ResolveError;
use crate::server::storage::ProjectPath;
use crate::server::typeid::UserId;
use crate::server::work::Work;

/// How long a visitor's request waits for others to end.
const WAIT: Duration = Duration::from_secs(2);

/// How long a visitor's read waits for others of the same project, which may take as long as a
/// diff may ([`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout)).
const PROJECT_WAIT: Duration = Duration::from_secs(15);

/// Responses are sent in pieces of that many bytes. One that is no larger has no limit.
pub const PIECE: usize = 64 << 10;

/// Bytes in a second that a client must take on average.
const SLOWEST: u64 = 8 << 10;

/// Most pieces of a response that wait in its connection. HTTP/2 has many responses in one.
const PIECES: usize = 4;

/// The code of a refusal by the limit, which answers with [`RETRY_AFTER`].
pub const BUSY: &str = "visitors_busy";

/// The `Retry-After` of [`BUSY`], in seconds.
pub const RETRY_AFTER: HeaderValue = HeaderValue::from_static("10");

pub fn busy() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        BUSY,
        "too many visitors are reading at once; sign in, or try again soon",
    )
}

async fn take(limit: Arc<Semaphore>, wait: Duration) -> ApiResult<OwnedSemaphorePermit> {
    match timeout(wait, limit.acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) | Err(_) => Err(busy()),
    }
}

/// Takes a permit of `limit` for a visitor; `503 visitors_busy` when none is free soon. A `user`
/// needs none.
pub async fn admit(
    limit: &Arc<Semaphore>,
    user: Option<&UserId>,
) -> ApiResult<Option<OwnedSemaphorePermit>> {
    match user {
        Some(_) => Ok(None),
        None => take(limit.clone(), WAIT).await.map(Some),
    }
}

/// [`admit`] without a wait, for a request that already has a [`ReadPermit`]: other reads must not
/// wait for the clients that hold `limit`.
pub fn admit_now(
    limit: &Arc<Semaphore>,
    user: Option<&UserId>,
) -> ApiResult<Option<OwnedSemaphorePermit>> {
    match user {
        Some(_) => Ok(None),
        None => (limit.clone().try_acquire_owned().map(Some)).map_err(|_| busy()),
    }
}

/// The visitors' reads of each project that run or wait now.
pub struct ProjectReads {
    most: usize,
    running: Mutex<HashMap<ProjectPath, Weak<Semaphore>>>,
}

impl ProjectReads {
    pub fn new(most: usize) -> Self {
        Self {
            most: most.max(1),
            running: Mutex::default(),
        }
    }

    /// The limit of the project at `path`, which its subprojects share: a page reads both.
    fn of(&self, path: &ProjectPath) -> Arc<Semaphore> {
        let path = path.root();
        let mut running = self.running.lock();
        if let Some(limit) = running.get(&path).and_then(Weak::upgrade) {
            return limit;
        }
        running.retain(|_, limit| limit.strong_count() > 0);
        let limit = Arc::new(Semaphore::new(self.most));
        running.insert(path, Arc::downgrade(&limit));
        limit
    }

    /// How many more reads of the project at `path` may run now.
    #[cfg(test)]
    pub(crate) fn free(&self, path: &ProjectPath) -> usize {
        self.of(path).available_permits()
    }
}

/// Room for one read of a visitor.
pub struct ReadPermit {
    _project: OwnedSemaphorePermit,
    _process: OwnedSemaphorePermit,
}

#[cfg(test)]
impl ReadPermit {
    pub(crate) fn for_test() -> Self {
        let permit = || Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        Self {
            _project: permit(),
            _process: permit(),
        }
    }
}

tokio::task_local! {
    /// Set in a read of a visitor.
    static READING: ();
}

/// Runs `read` with its `permit`. With one it is of a visitor, which [`reading`] then says.
pub async fn within<T>(permit: &Option<ReadPermit>, read: impl Future<Output = T>) -> T {
    // The future of a read is large, and this holds it twice.
    let read = Box::pin(read);
    match permit {
        Some(_) => READING.scope((), read).await,
        None => read.await,
    }
}

/// Whether the current task runs a read of a visitor ([`within`]), so that it gives way to users.
pub fn reading() -> bool {
    READING.try_with(|()| ()).is_ok()
}

/// Takes the room of a read of the project at `path` for a visitor. A `user` needs none.
pub async fn admit_read(
    state: &AppState,
    user: Option<&UserId>,
    path: &ProjectPath,
) -> ApiResult<Option<ReadPermit>> {
    if user.is_some() {
        return Ok(None);
    }
    let caches = state.registry.caches();
    // In this order, the reads that wait for others of their project take no room of the rest.
    Ok(Some(ReadPermit {
        _project: take(caches.visitor_projects.of(path), PROJECT_WAIT).await?,
        _process: take(caches.visitor_reads.clone(), WAIT).await?,
    }))
}

/// `path` as the path of a project that `visitor` may read ([`access::project_path`]), with the
/// permit of a page's read, which runs [`within`] it.
pub async fn page_read(
    state: &AppState,
    visitor: &Visitor,
    path: &str,
) -> ApiResult<(ProjectPath, Option<ReadPermit>)> {
    let path = access::project_path(state, visitor.id(), path).await?;
    if !visitor.is_limited() {
        return Ok((path, None));
    }
    let permit = admit_read(state, None, &path)
        .await
        .inspect_err(|_| visitor.fail_page())?;
    Ok((path, permit))
}

/// [`page_read`] of the revision `rev`, which `visitor` must be able to read ([`check_reads`]). A
/// user may read the `rev` that a visitor may not, so a refusal keeps the page from both.
pub async fn page_read_at(
    state: &AppState,
    visitor: &Visitor,
    path: &str,
    rev: Option<&str>,
) -> ApiResult<(ProjectPath, Option<ReadPermit>)> {
    check_rev(visitor.id(), rev).inspect_err(|_| visitor.fail_page())?;
    let (path, permit) = page_read(state, visitor, path).await?;
    within(&permit, check_reads(state, visitor.id(), &path, rev))
        .await
        .inspect_err(|_| visitor.fail_page())?;
    Ok((path, permit))
}

/// Refuses a visitor any `rev` but the trunk, a bookmark, a tag, a change, or a commit. Other
/// revsets can search the whole history, and have no end of spellings. What `rev` then names is
/// for [`check_reads`].
pub fn check_rev(user: Option<&UserId>, rev: Option<&str>) -> ApiResult<()> {
    let Some(rev) = rev.filter(|_| user.is_none()) else {
        return Ok(());
    };
    let commit = rev
        .strip_prefix("commit_id(")
        .and_then(|rest| rest.strip_suffix(')'));
    let name = commit.unwrap_or(rev);
    let plain = !name.is_empty()
        && !name.contains("..")
        // At the end, jj reads these as the parents and the children, again for each one.
        && !name.ends_with(['-', '+'])
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '@' | '+'));
    if plain || rev == reads::DEFAULT_FILES_REV {
        Ok(())
    } else {
        Err(access::sign_in_required())
    }
}

/// Refuses a visitor the revision `rev` unless it is public ([`is_public`]).
///
/// jj also resolves what no ref reaches any more: `<change>/1`, and any prefix of a commit ID. So
/// the check is on the commit, not on the spelling, and every refusal is the answer of a revision
/// that doesn't exist: `ambiguous_revision` would count the hidden commits.
pub async fn check_reads(
    state: &AppState,
    user: Option<&UserId>,
    path: &ProjectPath,
    rev: Option<&str>,
) -> ApiResult<()> {
    // The default bookmark is public.
    let Some(rev) = rev.filter(|rev| user.is_none() && *rev != reads::DEFAULT_FILES_REV) else {
        return Ok(());
    };
    let not_found = || ApiError::from(ResolveError::NotFound(rev.to_owned()));
    let commit = match reads::resolve(state, path, rev).await {
        Ok(view) => view.commit.commit_id,
        Err(err) if ["revision_not_found", "ambiguous_revision"].contains(&err.code) => {
            return Err(not_found());
        }
        Err(err) => return Err(err),
    };
    let project = state.registry.get(path).await?;
    let id = hex::decode(commit).map_err(ApiError::internal)?;
    if is_public(state, &project, &id).await? {
        Ok(())
    } else {
        Err(not_found())
    }
}

/// Refuses a visitor the commit with the full ID `commit` unless it is public, as if it didn't
/// exist.
pub async fn check_commit(
    state: &AppState,
    user: Option<&UserId>,
    path: &ProjectPath,
    commit: &str,
) -> ApiResult<()> {
    if user.is_some() {
        return Ok(());
    }
    let project = state.registry.get(path).await?;
    let id = reads::full_commit_id(commit, project.id_len())?;
    if is_public(state, &project, jj_lib::object_id::ObjectId::as_bytes(&id)).await? {
        Ok(())
    } else {
        Err(reads::commit_not_found(&id))
    }
}

/// Whether the public history of `project` has `commit` ([`first_hidden`]).
pub async fn is_public(state: &AppState, project: &Project, commit: &[u8]) -> ApiResult<bool> {
    Ok(first_hidden(state, project, [commit]).await?.is_none())
}

/// The first of `commits` that the public history of `project` lacks: that of its bookmarks, its
/// tags, and its proposal refs now, of its published releases, and of its proposals as they are
/// now. The rest is what was moved away from, such as a secret that was pushed by mistake, until a
/// prune drops it.
pub async fn first_hidden<'a>(
    state: &AppState,
    project: &Project,
    commits: impl IntoIterator<Item = &'a [u8]>,
) -> ApiResult<Option<&'a [u8]>> {
    project.refresh().await?;
    let mut others = commits
        .into_iter()
        .filter(|commit| !project.refs_reach(commit))
        .collect::<Vec<_>>();
    let missing = project.with_graph(|graph| others.iter().position(|id| !graph.contains(id)));
    if let Some(at) = missing {
        others.truncate(at + 1);
    }
    if others.len() <= 1 && (others.is_empty() || missing.is_some()) {
        return Ok(others.pop());
    }
    #[derive(FromQueryResult)]
    struct Head {
        commit_id: String,
    }
    // What pages show without a ref: a release whose tag moved, the wiki version of a release, a
    // closed proposal, and what a proposal landed.
    let id = project_id(project);
    let heads = Head::find_by_statement(statement(
        "SELECT commit_id FROM releases
           WHERE project_id = ?1 AND state = 'published' AND commit_id IS NOT NULL
         UNION SELECT commit_id FROM release_subproject_pins
           WHERE subproject_id = ?1 AND commit_id IS NOT NULL
         UNION SELECT r.head_commit_id FROM proposal_revisions r
           JOIN proposals p ON p.id = r.proposal_id JOIN work_items w ON w.id = p.work_item_id
           WHERE w.project_id = ?1 AND r.version =
             (SELECT max(version) FROM proposal_revisions WHERE proposal_id = r.proposal_id)
         UNION SELECT g.merged_head_commit_id FROM proposal_merge_groups g
           JOIN proposals p ON p.id = g.proposal_id JOIN work_items w ON w.id = p.work_item_id
           WHERE w.project_id = ?1 AND g.merged_head_commit_id IS NOT NULL",
        [id.as_str().into()],
    ))
    .all(&state.db)
    .await?;
    Ok(project.with_graph(|graph| {
        let heads = heads
            .iter()
            .filter_map(|head| hex::decode(&head.commit_id).ok())
            .filter_map(|id| graph.lookup(&id));
        let public = graph.ancestors(heads);
        others
            .into_iter()
            .find(|id| graph.lookup(id).is_none_or(|node| !public[node as usize]))
    }))
}

/// A body, whose room is taken until it is dropped.
pub struct Query {
    pub bytes: Bytes,
    _room: Option<OwnedSemaphorePermit>,
}

impl Query {
    /// Takes a place for what a user's small body unpacked to, if that is more than
    /// [`SMALL_QUERY`] and there is none yet, before it waits for something else.
    pub async fn hold(&mut self, work: &Work, user: Option<&UserId>, size: u64) -> ApiResult<()> {
        if let Some(user) = user
            && size > SMALL_QUERY
            && self._room.is_none()
        {
            self._room = Some(work.admit_query(user).await?);
        }
        Ok(())
    }
}

/// Most bytes of a form that take no room of the bodies of all visitors, so that signing in works
/// also when others use it up.
const SMALL_FORM: usize = 64 << 10;

/// Reads the body of a request that only asks for objects: at most [`MAX_QUERY_BODY`] bytes, else
/// `413 too_large`. That of a visitor must arrive in time (`408 request_timeout`), and those of all
/// visitors together have so much room. Read it before [`admit`], so that a visitor who sends
/// nothing keeps nobody waiting.
pub async fn read_query(state: &AppState, user: Option<&UserId>, body: Body) -> ApiResult<Query> {
    if user.is_some() {
        let bytes = api::read_body(body, MAX_QUERY_BODY).await?;
        return Ok(Query { bytes, _room: None });
    }
    read_body(state, body, 0).await
}

/// Most bytes of a user's fetch that take no place. A clone has fewer, also with thousands of refs.
const SMALL_QUERY: u64 = 256 << 10;

/// [`read_query`] of a fetch, with the permit of a visitor. A user who sends more than
/// [`SMALL_QUERY`] takes a place first ([`Work::admit_query`]),
/// which the query then has. What the fetch costs has a limit of its own
/// ([`Limits::user_fetches`](crate::server::project::Limits::user_fetches)).
pub async fn read_fetch(
    state: &AppState,
    user: Option<&UserId>,
    body: Body,
) -> ApiResult<(Query, Option<OwnedSemaphorePermit>)> {
    let caches = state.registry.caches();
    if let Some(id) = user {
        let small = (body.size_hint().upper()).is_some_and(|size| size <= SMALL_QUERY);
        let room = match small {
            true => None,
            false => Some(caches.work.admit_query(id).await?),
        };
        let query = read_query(state, user, body).await?;
        return Ok((
            Query {
                _room: room,
                ..query
            },
            None,
        ));
    }
    let query = read_query(state, None, body).await?;
    Ok((query, admit(&caches.visitor_transfers, None).await?))
}

/// Reads the body of a visitor's request for a page, or of a call, like [`read_query`], and as
/// early.
pub async fn read_form(state: &AppState, body: Body) -> ApiResult<Query> {
    read_body(state, body, SMALL_FORM).await
}

/// Reads a visitor's body, whose first `free` bytes take no room.
async fn read_body(state: &AppState, body: Body, free: usize) -> ApiResult<Query> {
    api::check_length(&body, MAX_QUERY_BODY)?;
    let all = &state.registry.caches().visitor_body_bytes;
    let read = async {
        let mut chunks = body.into_data_stream();
        let mut bytes = BytesMut::new();
        let mut room: Option<OwnedSemaphorePermit> = None;
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|err| api::unreadable_body(&err.into_inner()))?;
            if (bytes.len() + chunk.len()) as u64 > MAX_QUERY_BODY {
                return Err(api::body_too_large(MAX_QUERY_BODY));
            }
            bytes.extend_from_slice(&chunk);
            let taken = room.as_ref().map_or(0, OwnedSemaphorePermit::num_permits);
            let more = u32::try_from(bytes.len().saturating_sub(free + taken))
                .ok()
                .and_then(|len| all.clone().try_acquire_many_owned(len).ok())
                .ok_or_else(busy)?;
            match &mut room {
                Some(room) => room.merge(more),
                None => room = Some(more),
            }
        }
        Ok(Query {
            bytes: bytes.freeze(),
            _room: room,
        })
    };
    timeout(state.registry.limits().visitor_body_time, read)
        .await
        .unwrap_or_else(|_| Err(api::body_timeout()))
}

/// What [`send`] gives to a response.
enum Sent {
    Data(Bytes),
    Failed(treat::axum::Error),
    /// The body is complete. Without it the client must not take what it has for all of it.
    End,
}

/// The room of the pages, and other rendered answers, that wait for visitors to read them. A held
/// response has it in its extensions, for a layer that replaces its body.
#[derive(Clone)]
pub struct Room {
    all: Arc<Semaphore>,
    idle: Duration,
}

impl Room {
    fn of(state: &AppState) -> Self {
        Self {
            all: state.registry.caches().visitor_page_bytes.clone(),
            idle: state.registry.limits().visitor_idle,
        }
    }

    /// `response`, which has rendered, within the room; `None` if it is full. It doesn't wait, as
    /// the response would take memory meanwhile.
    pub fn hold(&self, response: Response) -> Option<Response> {
        // What still renders waits for the client by itself.
        let Some(size) = response.body().size_hint().exact() else {
            return Some(response);
        };
        if size <= PIECE as u64 {
            return Some(response);
        }
        let size = u32::try_from(size).ok()?;
        let taken = self.all.clone().try_acquire_many_owned(size).ok()?;
        Some(keep(response, Some(taken), self.idle))
    }
}

/// `response`, which is a page or the answer of a call, within the [`Room`] of those.
pub fn hold_page(state: &AppState, response: Response) -> Option<Response> {
    Room::of(state).hold(response)
}

/// `response`, which keeps `permit` until its body is sent or dropped, or until the client has
/// taken nothing for [`Limits::visitor_idle`](crate::server::project::Limits::visitor_idle), or much
/// less than [`SLOWEST`] on average: then the body breaks off. This holds for a `user` too, as a
/// response also keeps the project that it is of in memory. What a visitor gets and never changes is
/// of a public project, so shared caches may keep it.
pub fn hold(
    state: &AppState,
    response: Response,
    user: Option<&UserId>,
    permit: Option<OwnedSemaphorePermit>,
) -> Response {
    if user.is_some() {
        return keep(response, permit, state.registry.limits().visitor_idle);
    }
    let mut response = response;
    if let Some(value) = response.headers_mut().get_mut(header::CACHE_CONTROL)
        && value == IMMUTABLE_PRIVATE
    {
        *value = HeaderValue::from_static(IMMUTABLE_SHARED);
    }
    let room = Room::of(state);
    let idle = room.idle;
    response.extensions_mut().insert(room);
    keep(response, permit, idle)
}

/// [`hold`] for a client that may take nothing for `idle`.
fn keep(response: Response, permit: Option<OwnedSemaphorePermit>, idle: Duration) -> Response {
    let (mut parts, body) = response.into_parts();
    let size = body.size_hint().exact();
    // The connection takes that much at once.
    if size.is_some_and(|size| size <= PIECE as u64) {
        return Response::from_parts(parts, body);
    }
    // A stream has no length of its own.
    if let Some(length) = size {
        parts
            .headers
            .entry(header::CONTENT_LENGTH)
            .or_insert(length.into());
    }
    // A stalled connection doesn't ask for more, so a task of its own has to notice. Nobody may
    // collect the pieces (`api::read_all`): the next ones wait until the first are dropped.
    let (to, from) = mpsc::channel(1);
    tokio::spawn(send(body, to, permit, idle));
    let body = futures::stream::unfold(Some(from), async |from| {
        let mut from = from?;
        match from.recv().await {
            Some(Sent::Data(piece)) => Some((Ok(piece), Some(from))),
            Some(Sent::Failed(err)) => Some((Err(err), None)),
            Some(Sent::End) => None,
            None => {
                let stalled = std::io::Error::other("the client took too long to read");
                Some((Err(treat::axum::Error::new(stalled)), None))
            }
        }
    });
    Response::from_parts(parts, Body::from_stream(body))
}

/// Bytes that a connection has yet to send.
struct Unsent {
    bytes: Bytes,
    _slot: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Unsent {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Sends `body` in pieces to a response, and gives up when its client takes none for `idle`, or makes
/// it wait longer than that in all, and the time that [`SLOWEST`] takes for what it got.
async fn send(
    body: Body,
    to: mpsc::Sender<Sent>,
    permit: Option<OwnedSemaphorePermit>,
    idle: Duration,
) {
    let mut body = body.into_data_stream();
    let (mut waited, mut sent) = (Duration::ZERO, 0);
    let slots = Arc::new(Semaphore::new(PIECES));
    loop {
        let chunk = tokio::select! {
            chunk = body.next() => chunk,
            () = to.closed() => return,
        };
        let mut chunk = match chunk {
            Some(Ok(chunk)) => chunk,
            Some(Err(err)) => {
                drop(permit);
                let _ = timeout(idle, to.send(Sent::Failed(err))).await;
                return;
            }
            None => break,
        };
        // A piece of a large chunk would keep all of it in memory while the connection stalls.
        let copy = chunk.len() > PIECE;
        while !chunk.is_empty() {
            let mut piece = chunk.split_to(chunk.len().min(PIECE));
            if copy {
                piece = Bytes::copy_from_slice(&piece);
            }
            sent += piece.len() as u64;
            let start = Instant::now();
            let Ok(Ok(slot)) = timeout(idle, slots.clone().acquire_owned()).await else {
                return;
            };
            let piece = Bytes::from_owner(Unsent {
                bytes: piece,
                _slot: slot,
            });
            if !matches!(timeout(idle, to.send(Sent::Data(piece))).await, Ok(Ok(()))) {
                return;
            }
            waited += start.elapsed();
            if waited > idle + Duration::from_secs(sent / SLOWEST) {
                return;
            }
        }
    }
    if timeout(idle, slots.acquire_many(PIECES as u32))
        .await
        .is_err()
    {
        return;
    }
    drop(permit);
    let _ = timeout(idle, to.send(Sent::End)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visitors_name_one_commit_and_search_for_none() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        let commit = format!("commit_id({id})");
        for rev in [
            "trunk()",
            "main",
            "feature/x",
            "v1.0.0",
            "release-1.2",
            id,
            &commit,
        ] {
            assert!(check_rev(None, Some(rev)).is_ok(), "{rev}");
        }
        for rev in [
            "",
            "all()",
            "::main",
            "a..b",
            "a|b",
            "latest(all())",
            "description(x)",
            "commit_id(all())",
            "x & y",
            "~x",
            "main-",
            "main+",
            "main-+-",
            "commit_id(main-)",
        ] {
            assert!(check_rev(None, Some(rev)).is_err(), "{rev}");
            assert!(check_rev(Some(&UserId::new()), Some(rev)).is_ok(), "{rev}");
        }
        assert!(check_rev(None, None).is_ok());
    }
}
