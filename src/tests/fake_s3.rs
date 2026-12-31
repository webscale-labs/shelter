//! An S3 server in memory, with the requests of the asset service and of
//! [`StoredFiles`](crate::server::stored_files::StoredFiles).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use chrono::{DateTime, SecondsFormat, Utc};
use parking_lot::Mutex;
use treat::axum;
use treat::axum::extract::{Query, State};
use treat::axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use treat::axum::response::{IntoResponse as _, Response};

use crate::server::storage::Blobs;

/// Names in one page of a list. Real servers give a thousand.
const PAGE: usize = 3;

/// Which requests fail, by their method and the name of the object.
type Refused = Box<dyn Fn(&Method, &str) -> bool + Send + Sync>;

#[derive(Default)]
struct Bucket {
    objects: BTreeMap<String, (Bytes, DateTime<Utc>)>,
    /// The parts of each upload in parts.
    uploads: HashMap<String, BTreeMap<u16, Bytes>>,
    refused: Option<Refused>,
    /// Lists lack the names that start like this.
    hidden: Option<String>,
}

#[derive(Clone)]
pub(crate) struct FakeS3 {
    bucket: Arc<Mutex<Bucket>>,
    endpoint: String,
}

impl FakeS3 {
    pub async fn start() -> Self {
        let bucket = Arc::<Mutex<Bucket>>::default();
        let router = axum::Router::new()
            .fallback(answer)
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(bucket.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        Self { bucket, endpoint }
    }

    pub fn blobs(&self) -> Blobs {
        Blobs::S3 {
            endpoint: self.endpoint.clone(),
            bucket: "shelter".into(),
            region: "us-east-1".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.bucket.lock().objects.keys().cloned().collect()
    }

    pub fn get(&self, name: &str) -> Bytes {
        self.bucket.lock().objects[name].0.clone()
    }

    pub fn put(&self, name: &str, bytes: impl Into<Bytes>) {
        let object = (bytes.into(), Utc::now());
        self.bucket.lock().objects.insert(name.to_owned(), object);
    }

    pub fn remove(&self, name: &str) {
        self.bucket.lock().objects.remove(name).unwrap();
    }

    pub fn clear(&self) {
        self.bucket.lock().objects.clear();
    }

    /// All objects get a day older.
    pub fn age(&self) {
        for (_, modified) in self.bucket.lock().objects.values_mut() {
            *modified -= chrono::TimeDelta::days(1);
        }
    }

    /// Leaves the names that start with `prefix` out of all lists from now on.
    pub fn hide(&self, prefix: Option<&str>) {
        self.bucket.lock().hidden = prefix.map(str::to_owned);
    }

    /// Fails each request for which `refused` is true from now on.
    pub fn refuse(&self, refused: impl Fn(&Method, &str) -> bool + Send + Sync + 'static) {
        self.bucket.lock().refused = Some(Box::new(refused));
    }

    pub fn accept(&self) {
        self.bucket.lock().refused = None;
    }
}

async fn answer(
    State(bucket): State<Arc<Mutex<Bucket>>>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    assert!(query.contains_key("X-Amz-Signature"), "{uri}");
    let path = percent_encoding::percent_decode_str(uri.path());
    let path = path.decode_utf8().unwrap();
    let name = path
        .strip_prefix("/shelter")
        .unwrap()
        .trim_start_matches('/');
    let mut bucket = bucket.lock();
    if (bucket.refused.as_ref()).is_some_and(|refused| refused(&method, name)) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if query.contains_key("list-type") {
        return list(&bucket, &query).into_response();
    }
    if name.is_empty() {
        assert!(query.contains_key("uploads"), "{uri}");
        return xml(
            "ListMultipartUploadsResult",
            "<IsTruncated>false</IsTruncated>",
        )
        .into_response();
    }
    let upload = query.get("uploadId");
    let etag = [(header::ETAG, "\"etag\"")];
    match method {
        Method::POST if query.contains_key("uploads") => {
            let id = hex::encode(uuid::Uuid::now_v7().as_bytes());
            bucket.uploads.insert(id.clone(), BTreeMap::new());
            let created =
                format!("<Bucket>shelter</Bucket><Key>{name}</Key><UploadId>{id}</UploadId>");
            xml("InitiateMultipartUploadResult", &created).into_response()
        }
        Method::POST => {
            let parts = bucket.uploads.remove(upload.unwrap()).unwrap();
            let mut all = BytesMut::new();
            parts.values().for_each(|part| all.extend_from_slice(part));
            let object = (all.freeze(), Utc::now());
            bucket.objects.insert(name.to_owned(), object);
            let done = format!(
                "<Location>x</Location><Bucket>shelter</Bucket><Key>{name}</Key><ETag>etag</ETag>"
            );
            xml("CompleteMultipartUploadResult", &done).into_response()
        }
        Method::PUT => {
            if let Some(upload) = upload {
                let number = query["partNumber"].parse().unwrap();
                let parts = bucket.uploads.get_mut(upload).unwrap();
                parts.insert(number, body);
            } else {
                bucket.objects.insert(name.to_owned(), (body, Utc::now()));
            }
            etag.into_response()
        }
        Method::DELETE => {
            match upload {
                Some(upload) => drop(bucket.uploads.remove(upload)),
                None => drop(bucket.objects.remove(name)),
            }
            StatusCode::NO_CONTENT.into_response()
        }
        // The answer to a `HEAD` has the length of the object, and loses its body.
        _ => match bucket.objects.get(name) {
            None => StatusCode::NOT_FOUND.into_response(),
            Some((bytes, _)) => match headers.get(header::RANGE) {
                None => (etag, bytes.clone()).into_response(),
                Some(range) => part(bytes, range.to_str().unwrap()),
            },
        },
    }
}

/// The bytes that `range` selects.
fn part(bytes: &Bytes, range: &str) -> Response {
    let (first, last) = range
        .strip_prefix("bytes=")
        .and_then(|range| range.split_once('-'))
        .unwrap();
    let first: usize = first.parse().unwrap();
    if first >= bytes.len() {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    let last = last.parse().unwrap_or(usize::MAX).min(bytes.len() - 1);
    let place = format!("bytes {first}-{last}/{}", bytes.len());
    let place = [(header::CONTENT_RANGE, place)];
    (
        StatusCode::PARTIAL_CONTENT,
        place,
        bytes.slice(first..=last),
    )
        .into_response()
}

fn list(bucket: &Bucket, query: &HashMap<String, String>) -> String {
    let prefix = query.get("prefix").map_or("", String::as_str);
    let after = query.get("continuation-token");
    let most = query
        .get("max-keys")
        .map_or(PAGE, |most| most.parse().unwrap());
    let mut found = (bucket.objects.iter())
        .filter(|(name, _)| name.starts_with(prefix) && after.is_none_or(|after| *name > after))
        .filter(|(name, _)| {
            !(bucket.hidden.as_ref()).is_some_and(|hidden| name.starts_with(hidden))
        });
    let mut listed = String::new();
    let mut last = None;
    for (name, (bytes, modified)) in found.by_ref().take(most) {
        let modified = modified.to_rfc3339_opts(SecondsFormat::Millis, true);
        listed += &format!(
            "<Contents><Key>{name}</Key><LastModified>{modified}</LastModified><ETag>etag</ETag>\
             <Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
            bytes.len()
        );
        last = Some(name);
    }
    let next = last.filter(|_| found.next().is_some());
    listed += &format!("<IsTruncated>{}</IsTruncated>", next.is_some());
    if let Some(next) = next {
        listed += &format!("<NextContinuationToken>{next}</NextContinuationToken>");
    }
    xml("ListBucketResult", &listed)
}

fn xml(kind: &str, content: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <{kind} xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{content}</{kind}>"
    )
}
