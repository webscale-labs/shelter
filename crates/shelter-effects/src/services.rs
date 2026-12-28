//! What an effect finds behind the egress proxy without leaving the host: the Hercules CI state API at
//! `http://shelter.internal`, and in a dry run a recorder in place of the hosts it would reach.

use std::collections::HashMap;
use std::convert::Infallible;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::{Body as _, Incoming};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::net::UnixListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::AbortHandle;

use crate::EffectHost;

pub const STATE_HOST: &str = "shelter.internal";
/// The largest state file.
pub const MAX_STATE_BYTES: usize = 16 << 20;
/// What the state files of a dry run may take in memory together, uploads and downloads included.
const MAX_DRY_STATE_BYTES: usize = 64 << 20;
/// What a file takes there besides its content.
const STATE_FILE_COST: usize = 1 << 10;
/// How much of a recorded request's body is read. The rest ends the connection.
const MAX_RECORDED_BODY: usize = 64 << 20;
pub(crate) const MAX_RECORDED: usize = 200;
const MAX_RECORDED_METHOD: usize = 32;
const MAX_RECORDED_HOST: usize = 255;
const MAX_RECORDED_PATH: usize = 2048;

/// One request a dry run would have sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedRequest {
    /// `CONNECT` for a connection that was refused, such as SSH.
    pub method: String,
    pub path: String,
    pub host: String,
    pub content_length: i64,
    pub timestamp: DateTime<Utc>,
}

/// Whether `name` may name a state file, which it does on disk too.
pub fn valid_state_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// A Unix socket that only this user can open. Gone when dropped.
pub(crate) struct PrivateSocket {
    pub(crate) path: PathBuf,
    _dir: tempfile::TempDir,
}

impl PrivateSocket {
    pub(crate) fn bind() -> anyhow::Result<(UnixListener, Self)> {
        let dir = tempfile::Builder::new()
            .prefix("shelter-effect-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let path = dir.path().join("socket");
        let listener = UnixListener::bind(&path).context("bind a socket for the effect")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok((listener, Self { path, _dir: dir }))
    }
}

/// An HTTP server on a socket of its own. Stops when dropped.
pub(crate) struct Service {
    socket: PrivateSocket,
    task: AbortHandle,
}

impl Drop for Service {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Answer = Response<Full<Bytes>>;

fn answer(status: StatusCode, body: impl Into<Bytes>) -> Answer {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    response
}

impl Service {
    pub(crate) fn socket(&self) -> &Path {
        &self.socket.path
    }

    fn start<F>(
        handle: impl Fn(Request<Incoming>) -> F + Clone + Send + 'static,
    ) -> anyhow::Result<Self>
    where
        F: Future<Output = Answer> + Send + 'static,
    {
        let (listener, socket) = PrivateSocket::bind()?;
        let task = tokio::spawn(async move {
            // Ends the connections with the service.
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                while connections.try_join_next().is_some() {}
                let handle = handle.clone();
                connections.spawn(async move {
                    let service = service_fn(move |request| {
                        let answer = handle(request);
                        async move { Ok::<_, Infallible>(answer.await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        })
        .abort_handle();
        Ok(Self { socket, task })
    }

    /// The state API for requests that carry `token`.
    pub(crate) fn state(token: &str, store: Store) -> anyhow::Result<Self> {
        let expected: Arc<str> = format!("Bearer {token}").into();
        let store = Arc::new(store);
        Self::start(move |request| {
            let (expected, store) = (expected.clone(), store.clone());
            async move { state_request(request, &expected, &store).await }
        })
    }

    /// Answers every request with 200 and writes it down.
    pub(crate) fn recorder(recorder: Recorder) -> anyhow::Result<Self> {
        Self::start(move |request| {
            let recorder = recorder.clone();
            async move {
                let host = request
                    .headers()
                    .get(header::HOST)
                    .and_then(|host| host.to_str().ok());
                let host = host.unwrap_or_default().to_owned();
                let (method, path) = (request.method().to_string(), request.uri().to_string());
                let mut size = 0;
                let mut body = Limited::new(request.into_body(), MAX_RECORDED_BODY);
                while let Some(Ok(frame)) = body.frame().await {
                    size += frame.data_ref().map_or(0, Bytes::len);
                }
                recorder.add(method, path, host, size);
                let mut response = answer(StatusCode::OK, r#"{"dry_run":true}"#);
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static("application/json"),
                );
                response
            }
        })
    }
}

/// Where an effect's state files are.
pub(crate) enum Store {
    Host(Arc<dyn EffectHost>),
    /// A dry run starts without state, so it shows none, and what it writes is gone with it.
    Memory(MemoryStore),
}

pub(crate) struct MemoryStore {
    files: Mutex<HashMap<String, Bytes>>,
    /// The bytes that are left of [`MAX_DRY_STATE_BYTES`].
    left: Arc<Semaphore>,
    recorder: Recorder,
}

/// Contents with their share of the memory, which they give back when the last reader is done.
struct Held {
    data: Vec<u8>,
    share: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Held {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl MemoryStore {
    pub(crate) fn new(recorder: Recorder) -> Self {
        Self {
            files: Mutex::default(),
            left: Arc::new(Semaphore::new(MAX_DRY_STATE_BYTES)),
            recorder,
        }
    }

    fn share(&self, bytes: usize) -> Option<OwnedSemaphorePermit> {
        self.left
            .clone()
            .try_acquire_many_owned(u32::try_from(bytes).ok()?)
            .ok()
    }

    async fn put(&self, name: String, mut body: Incoming) -> Answer {
        let full = || {
            answer(
                StatusCode::PAYLOAD_TOO_LARGE,
                "state too large for a dry run",
            )
        };
        let Some(share) = self.share(STATE_FILE_COST) else {
            return full();
        };
        let mut held = Held {
            data: Vec::new(),
            share,
        };
        while let Some(frame) = body.frame().await {
            let Ok(frame) = frame else {
                return answer(StatusCode::BAD_REQUEST, "the upload was cut off");
            };
            let Some(data) = frame.data_ref() else {
                continue;
            };
            if held.data.len() + data.len() > MAX_STATE_BYTES {
                return answer(StatusCode::PAYLOAD_TOO_LARGE, "state too large");
            }
            let Some(share) = self.share(data.len()) else {
                return full();
            };
            held.share.merge(share);
            held.data.extend_from_slice(data);
        }
        held.data.shrink_to_fit();
        self.recorder.add(
            "PUT".into(),
            format!("state/{name}"),
            STATE_HOST.into(),
            held.data.len(),
        );
        self.files.lock().insert(name, Bytes::from_owner(held));
        answer(StatusCode::OK, "{}")
    }
}

async fn state_request(request: Request<Incoming>, expected: &str, store: &Store) -> Answer {
    let authorization = request.headers().get(header::AUTHORIZATION);
    if !authorization.is_some_and(|got| same(got.as_bytes(), expected.as_bytes())) {
        return answer(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let path = request.uri().path();
    let name = path
        .strip_prefix("/api/v1/current-task/state/")
        .and_then(|rest| rest.strip_suffix("/data"));
    let Some(name) = name
        .filter(|name| valid_state_name(name))
        .map(str::to_owned)
    else {
        return answer(StatusCode::BAD_REQUEST, "invalid state name");
    };
    match *request.method() {
        Method::GET => {
            let read = match store {
                Store::Host(host) => host.read_state(&name).await,
                Store::Memory(store) => Ok(store.files.lock().get(&name).cloned()),
            };
            match read {
                Ok(Some(data)) => answer(StatusCode::OK, data),
                Ok(None) => answer(StatusCode::NOT_FOUND, "not found"),
                Err(error) => failed(&name, &error),
            }
        }
        Method::PUT => {
            if request.body().size_hint().lower() > MAX_STATE_BYTES as u64 {
                return answer(StatusCode::PAYLOAD_TOO_LARGE, "state too large");
            }
            let host = match store {
                Store::Host(host) => host,
                Store::Memory(store) => return store.put(name, request.into_body()).await,
            };
            // The length may only show while reading (`curl --upload-file -` does not send it).
            let data = match Limited::new(request.into_body(), MAX_STATE_BYTES)
                .collect()
                .await
            {
                Ok(body) => body.to_bytes(),
                Err(error) if error.is::<http_body_util::LengthLimitError>() => {
                    return answer(StatusCode::PAYLOAD_TOO_LARGE, "state too large");
                }
                Err(_) => return answer(StatusCode::BAD_REQUEST, "the upload was cut off"),
            };
            match host.write_state(&name, data).await {
                Ok(()) => answer(StatusCode::OK, "{}"),
                Err(error) => failed(&name, &error),
            }
        }
        _ => answer(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
    }
}

fn failed(name: &str, error: &anyhow::Error) -> Answer {
    tracing::warn!(
        state = name,
        error = format_args!("{error:#}"),
        "an effect's state file failed"
    );
    // Not a 5xx: hercules-ci-effects would try those again for as long as the effect may run.
    answer(
        StatusCode::FAILED_DEPENDENCY,
        "the state file could not be stored or read",
    )
}

/// Compares without telling where the difference is.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |all, (x, y)| all | (x ^ y)) == 0
}

/// The requests of a dry run.
#[derive(Clone, Default)]
pub(crate) struct Recorder(Arc<Mutex<Vec<RecordedRequest>>>);

impl Recorder {
    pub(crate) fn add(&self, method: String, path: String, host: String, size: usize) {
        let cut = |text: String, limit| text.chars().take(limit).collect();
        let mut requests = self.0.lock();
        if requests.len() < MAX_RECORDED {
            requests.push(RecordedRequest {
                method: cut(method, MAX_RECORDED_METHOD),
                path: cut(path, MAX_RECORDED_PATH),
                host: cut(host, MAX_RECORDED_HOST),
                content_length: i64::try_from(size).unwrap_or(i64::MAX),
                timestamp: Utc::now(),
            });
        }
    }

    pub(crate) fn take(&self) -> Vec<RecordedRequest> {
        std::mem::take(&mut self.0.lock())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::UnixStream;

    async fn send(service: &Service, request: &str) -> String {
        let mut stream = UnixStream::connect(service.socket()).await.unwrap();
        let (line, rest) = request.split_once("\r\n").unwrap();
        let request =
            format!("{line} HTTP/1.1\r\nHost: api.example\r\nConnection: close\r\n{rest}");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn state_needs_the_token_and_takes_an_upload_without_a_length() {
        let recorder = Recorder::default();
        let service =
            Service::state("tok", Store::Memory(MemoryStore::new(recorder.clone()))).unwrap();
        let state = "/api/v1/current-task/state";
        let auth = "Authorization: Bearer tok\r\n";
        let put = format!(
            "PUT {state}/tf.state/data\r\n{auth}Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n-state\r\n0\r\n\r\n"
        );
        assert!(send(&service, &put).await.starts_with("HTTP/1.1 200"));
        let read = send(
            &service,
            &format!("GET {state}/tf.state/data\r\n{auth}\r\n"),
        )
        .await;
        assert!(
            read.starts_with("HTTP/1.1 200") && read.ends_with("\r\nhello-state"),
            "{read}"
        );
        for (request, status) in [
            (
                format!("GET {state}/tf.state/data\r\nAuthorization: Bearer no\r\n\r\n"),
                "401",
            ),
            (format!("GET {state}/../data\r\n{auth}\r\n"), "400"),
            (format!("GET {state}/none/data\r\n{auth}\r\n"), "404"),
            (
                format!(
                    "PUT {state}/big/data\r\n{auth}Content-Length: {}\r\n\r\n",
                    MAX_STATE_BYTES + 1
                ),
                "413",
            ),
        ] {
            let answer = send(&service, &request).await;
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status}")),
                "{request}: {answer}"
            );
        }
        assert_eq!(recorder.take().len(), 1);
    }

    #[tokio::test]
    async fn the_state_of_a_dry_run_has_a_total_limit() {
        let store = Arc::new(MemoryStore::new(Recorder::default()));
        let service = Service::start({
            let store = store.clone();
            move |request| {
                let store = store.clone();
                async move {
                    let name = request.uri().path().trim_start_matches('/').to_owned();
                    store.put(name, request.into_body()).await
                }
            }
        })
        .unwrap();
        let big = "x".repeat(MAX_STATE_BYTES - STATE_FILE_COST);
        let put = async |name: &str, body: &str| {
            let request = format!(
                "PUT /{name}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            send(&service, &request).await[9..12].to_owned()
        };
        for name in ["a", "b", "c", "d"] {
            assert_eq!(put(name, &big).await, "200");
        }
        // Neither content nor an empty file fits any more.
        assert_eq!(put("e", "").await, "413");
        // A file that is replaced gives its share back, but only once nobody reads it.
        let read = store.files.lock().remove("a").unwrap();
        assert_eq!(put("e", "").await, "413");
        drop(read);
        assert_eq!(put("e", "").await, "200");
    }

    #[tokio::test]
    async fn a_recorder_answers_and_keeps_a_bounded_list() {
        let recorder = Recorder::default();
        let service = Service::recorder(recorder.clone()).unwrap();
        let answer = send(
            &service,
            "POST /v1/deploys\r\nContent-Length: 4\r\n\r\ntest",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        for _ in 0..MAX_RECORDED {
            recorder.add("GET".into(), "/".into(), "x".into(), 0);
        }
        let requests = recorder.take();
        assert_eq!(requests.len(), MAX_RECORDED);
        let RecordedRequest {
            method,
            path,
            host,
            content_length,
            ..
        } = &requests[0];
        assert_eq!(
            (&**method, &**path, &**host, *content_length),
            ("POST", "/v1/deploys", "api.example", 4)
        );
    }
}
