//! Passes requests to an app, and its answers to the client, for [`site_listener`]. That has checked who asks,
//! and decides which app it is.
//!
//! Each request has a connection to the app of its own, so the bytes of one visitor can never become the
//! answer of another. Both heads are written anew: what they say about the way that the bytes take is about
//! one connection only, and the program must not see or set the cookies of Shelter.
//!
//! [`site_listener`]: crate::server::site_listener

use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use hyper::body::{Body as HttpBody, Frame, Incoming, SizeHint};
use hyper::client::conn::http1;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::time::{Instant, Sleep, sleep, sleep_until, timeout};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tokio_util::task::AbortOnDropHandle;
use treat::axum::body::Body;
use treat::axum::http::request::Parts;
use treat::axum::http::uri::PathAndQuery;
use treat::axum::http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, Version, header,
};
use treat::axum::response::{IntoResponse as _, Response};

use crate::AppState;
use crate::server::background::Background;
use crate::server::site_access;
use crate::server::visitors;

/// The bytes of a request's body: 64 MiB.
pub(super) const MAX_BODY: u64 = 64 << 20;

/// How long a client may send nothing of its body.
const BODY_IDLE: Duration = Duration::from_secs(60);

/// How long the app may take for the head of its answer, after the last byte that it got of the request.
const ANSWER: Duration = Duration::from_secs(60);

/// The bytes of the head of an answer: 64 KiB.
const MAX_HEAD: usize = 64 << 10;

/// The headers of an answer.
const MAX_HEADERS: usize = 100;

/// The bytes of a WebSocket that are passed on at once.
const PIECE: usize = 16 << 10;

/// How long one side of a WebSocket has to end after the other.
const LAST_WORDS: Duration = Duration::from_secs(10);

pub(super) const STOPPED: &str = "The app stopped.";
pub(super) const INVALID: &str = "The app gave no valid answer.";
const LATE: &str = "The app took too long.";
const TOO_LARGE: &str = "The request is too large. The limit is 64 MiB.";
const STALLED: &str = "The request took too long.";
const MALFORMED: &str = "The body of the request is not valid.";
const CODING: &str = "Transfer-Encoding can only be chunked.";

/// Where a request came in, and who may do so.
pub(super) struct Front {
    /// The URL of the site without a path, as links have it.
    pub(super) origin: String,
    /// The address that the limits count for.
    pub(super) client: Option<IpAddr>,
    /// Whether everyone may open the site.
    pub(super) everyone: bool,
    pub(super) preview: bool,
}

impl Front {
    /// The scheme, and the host with its port.
    fn split(&self) -> (&str, &str) {
        self.origin.split_once("://").unwrap_or_default()
    }

    fn is_https(&self) -> bool {
        self.split().0 == "https"
    }

    /// Whether a page of another site makes the request, as far as `Origin` tells: Chromium sends no
    /// `Sec-Fetch` headers with a WebSocket.
    pub(super) fn is_foreign(&self, headers: &HeaderMap) -> bool {
        let same = |from: &HeaderValue| from == "same-origin";
        let from_here = headers.get("sec-fetch-site").is_some_and(same);
        (headers.get_all(header::ORIGIN).iter())
            .any(|origin| *origin != *self.origin && !(origin == "null" && from_here))
    }
}

/// An answer of Shelter in place of the app's.
pub(super) fn page(status: StatusCode, text: &'static str) -> Response {
    let no_store = [(header::CACHE_CONTROL, "no-store")];
    (status, no_store, text).into_response()
}

pub(super) fn too_large() -> Response {
    page(StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE)
}

/// The answer to a request whose body has a framing that would get lost on the way.
pub(super) fn wrong_coding(headers: &HeaderMap) -> Option<Response> {
    is_coded(headers).then(|| page(StatusCode::NOT_IMPLEMENTED, CODING))
}

/// Whether the body of a message with `headers` is more than `chunked`: `hyper` takes only that away, and
/// nobody could tell what is left.
fn is_coded(headers: &HeaderMap) -> bool {
    let codings = listed(headers, header::TRANSFER_ENCODING);
    !codings.is_empty() && codings != ["chunked"]
}

/// The names in the `Connection` headers, in lower case.
fn named_by_connection(headers: &HeaderMap) -> Vec<String> {
    listed(headers, header::CONNECTION)
}

/// The parts of the list in all headers `name`, in lower case.
fn listed(headers: &HeaderMap, name: HeaderName) -> Vec<String> {
    let values = headers.get_all(name).iter();
    let names = values.flat_map(|value| value.as_bytes().split(|byte| *byte == b','));
    names
        .map(|name| String::from_utf8_lossy(name.trim_ascii()).to_ascii_lowercase())
        .collect()
}

/// `name` as many programs see it: what they get from CGI and its heirs has `_` for each `-`.
fn plain(name: &HeaderName) -> String {
    name.as_str().replace('_', "-")
}

/// Removes what is about one connection only, and what `also` says of a [`plain`] name.
fn strip(headers: &mut HeaderMap, also: impl Fn(&str) -> bool) {
    let named = named_by_connection(headers);
    let gone: Vec<HeaderName> = (headers.keys())
        .filter(|name| {
            let plain = plain(name);
            let hop = matches!(
                &*plain,
                "connection"
                    | "keep-alive"
                    | "te"
                    | "trailer"
                    | "transfer-encoding"
                    | "upgrade"
                    | "http2-settings"
            );
            hop || plain.starts_with("proxy-")
                || named.iter().any(|named| named == name.as_str())
                || also(&plain)
        })
        .cloned()
        .collect();
    for name in gone {
        headers.remove(name);
    }
}

/// Whether the client asks for a WebSocket, the only upgrade that is passed on.
fn asks_for_websocket(parts: &Parts) -> bool {
    parts.method == Method::GET
        && parts.version == Version::HTTP_11
        && named_by_connection(&parts.headers).contains(&"upgrade".to_owned())
        && is_websocket(&parts.headers)
}

/// Whether `Upgrade` names a WebSocket and nothing else.
fn is_websocket(headers: &HeaderMap) -> bool {
    let mut upgrades = headers.get_all(header::UPGRADE).iter();
    let websocket = |value: &HeaderValue| value.as_bytes().eq_ignore_ascii_case(b"websocket");
    upgrades.next().is_some_and(websocket) && upgrades.next().is_none()
}

fn set_websocket(headers: &mut HeaderMap) {
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
}

/// The headers that the app gets for a request with `parts`, but for those of its body.
fn request_headers(parts: &Parts, front: &Front, websocket: bool) -> HeaderMap {
    let mut headers = parts.headers.clone();
    strip(&mut headers, |name| {
        matches!(
            name,
            "host" | "content-length" | "expect" | "forwarded" | "x-real-ip" | "proxy"
        ) || name.starts_with("x-forwarded-")
    });
    let cookies = site_access::foreign_cookies(&headers, front.is_https());
    headers.remove(header::COOKIE);
    if let Some(cookies) = cookies {
        headers.insert(header::COOKIE, cookies);
    }
    let (scheme, host) = front.split();
    let client = front.client.map(|client| client.to_string());
    for (name, value) in [
        ("host", Some(host)),
        ("x-forwarded-host", Some(host)),
        ("x-forwarded-proto", Some(scheme)),
        ("x-forwarded-for", client.as_deref()),
    ] {
        if let Some(Ok(value)) = value.map(HeaderValue::from_str) {
            headers.insert(HeaderName::from_static(name), value);
        }
    }
    if websocket {
        set_websocket(&mut headers);
    }
    headers
}

/// The request for the app, on a connection of its own.
fn request(parts: &Parts, body: Upload, front: &Front, websocket: bool) -> Request<Upload> {
    let mut headers = request_headers(parts, front, websocket);
    let method = &parts.method;
    if body.is_end_stream() {
        // Some programs want to be told that there is none.
        if [Method::POST, Method::PUT, Method::PATCH].contains(method) {
            headers.insert(header::CONTENT_LENGTH, 0.into());
        }
    } else if body.size_hint().exact().is_none() {
        // hyper would send no body with a `GET`.
        let chunked = HeaderValue::from_static("chunked");
        headers.insert(header::TRANSFER_ENCODING, chunked);
    }
    let mut request = Request::new(body);
    *request.method_mut() = method.clone();
    // Its bytes stay as they are. The scheme and the authority would make another form of it.
    let target = parts.uri.path_and_query().cloned();
    *request.uri_mut() = Uri::from(target.unwrap_or(PathAndQuery::from_static("/")));
    *request.headers_mut() = headers;
    request
}

/// Whether a `Cache-Control` of `headers` says `no-store`.
fn says_no_store(headers: &HeaderMap) -> bool {
    let values = headers.get_all(header::CACHE_CONTROL).iter();
    values
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .any(|directive| directive.trim_ascii().eq_ignore_ascii_case(b"no-store"))
}

/// The headers that the client gets for an answer of the app, but for those of its body.
fn answer_headers(mut headers: HeaderMap, front: &Front) -> HeaderMap {
    strip(&mut headers, |name| {
        matches!(
            name,
            "content-length" | "clear-site-data" | "x-sendfile" | "x-reproxy-url"
        ) || name.starts_with("x-accel-")
    });
    site_access::keep_foreign_cookies(&mut headers, front.is_https());
    let mut set = |name: HeaderName, value| {
        headers.insert(name, HeaderValue::from_static(value));
    };
    if !front.everyone || front.preview {
        set(HeaderName::from_static("x-robots-tag"), "noindex");
    }
    if !front.everyone {
        let corp = HeaderName::from_static("cross-origin-resource-policy");
        set(corp, "same-origin");
        set(header::X_FRAME_OPTIONS, "SAMEORIGIN");
        set(header::REFERRER_POLICY, "same-origin");
        let caching = match says_no_store(&headers) {
            true => "private, no-store",
            false => "private, no-cache",
        };
        let caching = HeaderValue::from_static(caching);
        headers.insert(header::CACHE_CONTROL, caching);
    }
    let private = HeaderValue::from_static("private, no-cache");
    headers.entry(header::CACHE_CONTROL).or_insert(private);
    let nosniff = HeaderValue::from_static("nosniff");
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(nosniff);
    headers
}

/// The body of a request, as the client sends it. If nobody wants the rest, it is still read after the answer:
/// many clients and proxies only look for one once they have sent everything, and a connection that closes
/// before loses it.
pub(super) struct Sent {
    body: Body,
    background: Background,
}

impl Sent {
    pub(super) fn new(body: Body, background: &Background) -> Self {
        Self {
            body,
            background: background.clone(),
        }
    }

    /// The bytes that it has at least.
    pub(super) fn least(&self) -> u64 {
        self.body.size_hint().lower()
    }

    /// `response`, which nobody read this for. A client that waits for `100 Continue` must not get that any
    /// more, so this isn't read before `hyper` has the whole answer.
    pub(super) fn read_after(self, response: Response) -> Response {
        if self.body.is_end_stream() {
            return response;
        }
        response.map(|body| Body::new(Refusal { body, _sent: self }))
    }
}

impl Drop for Sent {
    fn drop(&mut self) {
        if self.body.is_end_stream() {
            return;
        }
        let mut rest = std::mem::take(&mut self.body).into_data_stream();
        let background = self.background.clone();
        tokio::spawn(async move {
            let read = async {
                let mut left = MAX_BODY;
                while let Ok(Some(Ok(piece))) = timeout(BODY_IDLE, rest.next()).await {
                    let Some(rest) = left.checked_sub(piece.len() as u64) else {
                        return;
                    };
                    left = rest;
                }
            };
            background.until_close(read).await;
        });
    }
}

/// The body of an answer that keeps that of the request.
struct Refusal {
    body: Body,
    _sent: Sent,
}

impl HttpBody for Refusal {
    type Data = Bytes;
    type Error = treat::axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Why an upload broke off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    TooLarge,
    Stalled,
    Malformed,
}

/// How far an upload is.
struct Progress {
    /// When it began, or its last piece went to the app.
    moved: Instant,
    /// It is the client that has to send the next piece.
    waits: bool,
    fault: Option<Fault>,
}

/// The body of a request, within its limits and without its trailers.
struct Upload {
    sent: Sent,
    left: u64,
    idle: Pin<Box<Sleep>>,
    progress: Arc<Mutex<Progress>>,
}

impl Upload {
    fn new(sent: Sent) -> Self {
        let progress = Progress {
            moved: Instant::now(),
            waits: false,
            fault: None,
        };
        Self {
            sent,
            left: MAX_BODY,
            idle: Box::pin(sleep(BODY_IDLE)),
            progress: Arc::new(Mutex::new(progress)),
        }
    }

    fn fail<T>(&self, fault: Fault, text: &'static str) -> Poll<Option<std::io::Result<T>>> {
        self.progress.lock().fault = Some(fault);
        Poll::Ready(Some(Err(std::io::Error::other(text))))
    }
}

impl HttpBody for Upload {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::io::Result<Frame<Bytes>>>> {
        let polled = Pin::new(&mut self.sent.body).poll_frame(cx);
        let Poll::Ready(frame) = polled else {
            let waited = std::mem::replace(&mut self.progress.lock().waits, true);
            if !waited {
                self.idle.as_mut().reset(Instant::now() + BODY_IDLE);
            }
            ready!(self.idle.as_mut().poll(cx));
            self.sent.body = Body::empty();
            return self.fail(Fault::Stalled, STALLED);
        };
        {
            let mut progress = self.progress.lock();
            progress.waits = false;
            progress.moved = Instant::now();
        }
        let data = match frame {
            Some(Ok(frame)) => frame.into_data().ok(),
            Some(Err(err)) => {
                tracing::debug!("the body of a request broke off: {err}");
                self.sent.body = Body::empty();
                return self.fail(Fault::Malformed, MALFORMED);
            }
            None => None,
        };
        let Some(data) = data else {
            self.sent.body = Body::empty();
            return Poll::Ready(None);
        };
        let Some(left) = self.left.checked_sub(data.len() as u64) else {
            return self.fail(Fault::TooLarge, TOO_LARGE);
        };
        self.left = left;
        Poll::Ready(Some(Ok(Frame::data(data))))
    }

    fn is_end_stream(&self) -> bool {
        self.sent.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.sent.body.size_hint()
    }
}

/// A connection to an app that may stop reading and still answer: what it doesn't take any more is dropped.
struct Patient<C> {
    io: C,
    deaf: bool,
}

impl<C: AsyncRead + Unpin> AsyncRead for Patient<C> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<C: AsyncWrite + Unpin> AsyncWrite for Patient<C> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if !self.deaf {
            match ready!(Pin::new(&mut self.io).poll_write(cx, buf)) {
                Ok(size) => return Poll::Ready(Ok(size)),
                Err(_) => self.deaf = true,
            }
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Completes when the app has had its time for an answer to the request of `progress`.
async fn late(progress: &Mutex<Progress>) {
    loop {
        let (until, waits) = {
            let progress = progress.lock();
            (progress.moved + ANSWER, progress.waits)
        };
        if waits {
            // The time of the client has a limit of its own.
            sleep(Duration::from_secs(1)).await;
        } else if until <= Instant::now() {
            return;
        } else {
            sleep_until(until).await;
        }
    }
}

/// Fires when a request has to end, because the reader may no longer open the site or the server stops.
/// Whatever goes on for long has one.
pub(super) struct Leave {
    ended: CancellationToken,
    _watch: AbortOnDropHandle<()>,
}

impl Leave {
    /// `watch` completes when the request has to end.
    pub(super) fn after(watch: impl Future<Output = ()> + Send + 'static) -> Self {
        let ended = CancellationToken::new();
        let fired = ended.clone();
        let watch = async move {
            watch.await;
            fired.cancel();
        };
        Self {
            ended,
            _watch: AbortOnDropHandle::new(tokio::spawn(watch)),
        }
    }

    /// `work`, or `None` if the request has to end before.
    pub(super) async fn until<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        self.ended.run_until_cancelled(work).await
    }
}

/// The connection to an app, which a task of its own drives. It goes with this.
struct Link {
    /// The connection broke. Until this goes, it stays open: a body whose connection is gone looks as if it
    /// was complete.
    broken: Pin<Box<WaitForCancellationFutureOwned>>,
    _task: AbortOnDropHandle<()>,
}

impl Link {
    fn new<C>(connection: http1::Connection<TokioIo<C>, Upload>, leave: &Leave) -> Self
    where
        C: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (broken, ended) = (CancellationToken::new(), leave.ended.clone());
        let task = {
            let broken = broken.clone();
            async move {
                let mut connection = connection.with_upgrades();
                let ran = ended.run_until_cancelled(&mut connection).await;
                if !matches!(ran, Some(Ok(()))) {
                    broken.cancel();
                    std::future::pending::<()>().await;
                }
            }
        };
        Self {
            broken: Box::pin(broken.cancelled_owned()),
            _task: AbortOnDropHandle::new(tokio::spawn(task)),
        }
    }
}

/// The body of an answer, without its trailers. It keeps what the request has until it ends.
struct Download<P> {
    body: Incoming,
    link: Link,
    _leave: Leave,
    _place: P,
}

impl<P: Send + Unpin> HttpBody for Download<P> {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::io::Result<Frame<Bytes>>>> {
        match Pin::new(&mut self.body).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                let data = frame.into_data().ok();
                Poll::Ready(data.map(|data| Ok(Frame::data(data))))
            }
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(std::io::Error::other(err)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                ready!(self.link.broken.as_mut().poll(cx));
                Poll::Ready(Some(Err(std::io::Error::other(STOPPED))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Why there is no answer after `err`.
fn broken(err: &hyper::Error) -> &'static str {
    let source = std::error::Error::source(err);
    // The request was not sent any more, because of that.
    if let Some(cause) = source.and_then(|source| source.downcast_ref()) {
        return broken(cause);
    }
    let gone = err.is_incomplete_message()
        || err.is_canceled()
        || err.is_closed()
        || source.is_some_and(|source| source.is::<std::io::Error>());
    if gone { STOPPED } else { INVALID }
}

/// The answer of the app behind `connection` to a request that came with `parts`, a body, and the connection to
/// the client. The request has `place` until its end, also if that is the one of a WebSocket.
pub(super) async fn pass<C, P>(
    state: &AppState,
    front: &Front,
    parts: &Parts,
    (sent, upgrade): (Sent, Option<OnUpgrade>),
    connection: C,
    leave: Leave,
    place: P,
) -> Response
where
    C: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    P: Send + Unpin + 'static,
{
    let upgrade = upgrade.filter(|_| asks_for_websocket(parts));
    let sent = match upgrade {
        Some(_) => Sent::new(Body::empty(), &state.background),
        None => sent,
    };
    let body = Upload::new(sent);
    let progress = body.progress.clone();
    let request = request(parts, body, front, upgrade.is_some());
    let opened = http1::Builder::new()
        .max_buf_size(MAX_HEAD)
        .max_header_size(MAX_HEAD)
        .max_headers(MAX_HEADERS)
        .handshake(TokioIo::new(Patient {
            io: connection,
            deaf: false,
        }))
        .await;
    let (mut sender, connection) = match opened {
        Ok(opened) => opened,
        Err(err) => return page(StatusCode::BAD_GATEWAY, broken(&err)),
    };
    // First, so that the error of a program that speaks before it is asked gets here.
    let answer = sender.send_request(request);
    let link = Link::new(connection, &leave);
    let answer = tokio::select! {
        answer = leave.until(answer) => answer,
        () = late(&progress) => return page(StatusCode::GATEWAY_TIMEOUT, LATE),
    };
    let fault = progress.lock().fault;
    let mut answer = match answer {
        Some(Ok(answer)) => answer,
        Some(Err(err)) => {
            tracing::debug!("an app gave no answer: {err}");
            return match fault {
                Some(Fault::TooLarge) => too_large(),
                Some(Fault::Stalled) => page(StatusCode::REQUEST_TIMEOUT, STALLED),
                Some(Fault::Malformed) => page(StatusCode::BAD_REQUEST, MALFORMED),
                None => page(StatusCode::BAD_GATEWAY, broken(&err)),
            };
        }
        None => return page(StatusCode::BAD_GATEWAY, STOPPED),
    };
    let status = answer.status();
    if status == StatusCode::SWITCHING_PROTOCOLS {
        let Some(client) = upgrade.filter(|_| is_websocket(answer.headers())) else {
            return page(StatusCode::BAD_GATEWAY, INVALID);
        };
        let app = hyper::upgrade::on(&mut answer);
        let idle = state.registry.limits().visitor_idle;
        state.background.spawn(async move {
            let _held = (link, place);
            let passed = async {
                let (client, app) = tokio::try_join!(client, app)?;
                join(TokioIo::new(client), TokioIo::new(app), idle).await?;
                anyhow::Ok(())
            };
            if let Some(Err(err)) = leave.until(passed).await {
                tracing::debug!("a WebSocket of an app broke off: {err}");
            }
        });
        let mut response = Response::new(Body::empty());
        *response.status_mut() = status;
        *response.headers_mut() = answer_headers(std::mem::take(answer.headers_mut()), front);
        set_websocket(response.headers_mut());
        return response;
    }
    if is_coded(answer.headers()) {
        return page(StatusCode::BAD_GATEWAY, INVALID);
    }
    let (head, body) = answer.into_parts();
    // What a `GET` would have had. A length next to another framing never counts.
    let is_head = parts.method == Method::HEAD;
    let framed = head.headers.contains_key(header::TRANSFER_ENCODING);
    let length = head.headers.get(header::CONTENT_LENGTH).cloned();
    let mut headers = answer_headers(head.headers, front);
    if let Some(length) = length.filter(|_| is_head && !framed) {
        headers.insert(header::CONTENT_LENGTH, length);
    }
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    if is_head || status == StatusCode::NOT_MODIFIED {
        // Of unknown length, or it would say that a `GET` gets 0 bytes.
        let nothing = futures::stream::empty::<std::io::Result<Bytes>>();
        *response.body_mut() = Body::from_stream(nothing);
        return response;
    }
    if body.is_end_stream() {
        return response;
    }
    *response.body_mut() = Body::new(Download {
        body,
        link,
        _leave: leave,
        _place: place,
    });
    visitors::hold_answer(state, response)
}

/// Passes the bytes between a client and an app, unread, until both have ended, or [`LAST_WORDS`] after the first
/// one: many programs never notice that a client left. A client that takes nothing for `idle` ends it.
async fn join(
    client: impl AsyncRead + AsyncWrite,
    app: impl AsyncRead + AsyncWrite,
    idle: Duration,
) -> std::io::Result<()> {
    let (from_client, to_client) = tokio::io::split(client);
    let (from_app, to_app) = tokio::io::split(app);
    let mut up = std::pin::pin!(copy(from_client, to_app, Duration::MAX));
    let mut down = std::pin::pin!(copy(from_app, to_client, idle));
    tokio::select! {
        ended = &mut up => {
            ended?;
            timeout(LAST_WORDS, down).await?
        }
        ended = &mut down => {
            ended?;
            timeout(LAST_WORDS, up).await?
        }
    }
}

async fn copy(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    idle: Duration,
) -> std::io::Result<()> {
    let mut piece = vec![0; PIECE];
    loop {
        let size = from.read(&mut piece).await?;
        if size == 0 {
            return to.shutdown().await;
        }
        let sent = async {
            to.write_all(&piece[..size]).await?;
            to.flush().await
        };
        timeout(idle, sent).await??;
    }
}

#[cfg(test)]
mod tests {
    use treat::axum::body::to_bytes;

    use super::*;
    use crate::tests::server;

    #[tokio::test]
    async fn a_program_that_speaks_before_it_is_asked_gives_no_valid_answer() {
        let (_store, state, _) = server().await;
        let front = Front {
            origin: "https://web.sites.test".to_owned(),
            client: None,
            everyone: true,
            preview: false,
        };
        let (parts, ()) = Request::get("/").body(()).unwrap().into_parts();
        for (greeting, text) in [("SSH-2.0-OpenSSH_9\r\n", INVALID), ("", STOPPED)] {
            let (ours, mut program) = tokio::net::UnixStream::pair().unwrap();
            program.write_all(greeting.as_bytes()).await.unwrap();
            let _open = Some(program).filter(|_| !greeting.is_empty());
            let sent = Sent::new(Body::empty(), &state.background);
            let leave = Leave::after(std::future::pending());
            let answer = pass(&state, &front, &parts, (sent, None), ours, leave, ()).await;
            assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
            let given = to_bytes(answer.into_body(), 100).await.unwrap();
            assert_eq!(given, text);
        }
    }
}
