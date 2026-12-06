//! Tests of the protocol endpoints against a temporary store: a SQLite database and an asset
//! directory in a temporary directory.
//!
//! The tests drive [`router`]: the routes of `src/routes/api/shelter/v1` and `src/routes/healthz`
//! on a plain Axum router with the API layer of `main.rs`, so they run without the Bun artifact
//! that the Treat application needs to start.

mod api;
mod auth;
mod conformance;
mod crud;
mod entities;
mod git_http;
mod projects;
mod proposals;
mod proposals_merge;
mod proposals_reviews;
mod proposals_stack;
mod proposals_threads;
mod prune;
mod reads;

use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use prost::Message as _;
use sha2::Digest as _;
use shelter_proto::pb;
use tempfile::TempDir;
use treat::RequestContext;
use treat::assets::sqlx;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::extract::Path;
use treat::axum::extract::Query;
use treat::axum::extract::Request;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::http::StatusCode;
use treat::axum::http::request::Parts;
use treat::axum::response::IntoResponse as _;
use treat::axum::response::Response;
use treat::axum::routing::get;
use treat::axum::routing::post;
use treat::extract::FromTreatRequest;

use crate::AppState;
use crate::server::api::QueryPairs;
use crate::server::api::info;
use crate::server::api::list_projects;
use crate::server::api::project_delete;
use crate::server::api::project_get;
use crate::server::api::project_patch;
use crate::server::api::project_post;
use crate::server::api::protobuf_errors;
use crate::server::auth::ApiCaller;
use crate::server::auth::MaybeApiCaller;
use crate::server::git_http::middleware as git_http_middleware;
use crate::server::project::Limits;
use crate::server::project::Registry;
use crate::server::project::STORAGE_VERSION;
use crate::server::rest;
use crate::server::storage::Blobs;
use crate::server::storage::ProjectId;
use crate::server::storage::ProjectPath;
use crate::server::storage::Storage;

/// A temporary store. Every app built on it shares it, like server processes sharing a database
/// and a bucket.
pub(crate) struct TestStore {
    dir: TempDir,
    pub storage: Arc<Storage>,
}

impl TestStore {
    pub async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(
            &dir.path().join("shelter.db"),
            Blobs::Directory(dir.path().join("assets")),
            false,
        )
        .await
        .unwrap();
        Self {
            dir,
            storage: Arc::new(storage),
        }
    }

    /// The state of a new server process on this store.
    pub async fn state(&self, limits: Limits) -> AppState {
        self.state_with_auth(
            limits,
            crate::server::auth::AuthConfig {
                origin: "http://localhost:7070".to_owned(),
                auth_key: vec![0x42; 32],
                github_client_id: None,
                github_client_secret: None,
                admin_github_logins: std::collections::BTreeSet::new(),
                github_endpoints: crate::server::auth::GitHubEndpoints::default(),
            },
        )
        .await
    }

    /// The state of a new server process on this store with custom [`AuthConfig`].
    pub async fn state_with_auth(
        &self,
        limits: Limits,
        auth_config: crate::server::auth::AuthConfig,
    ) -> AppState {
        let db = crate::server::db::connect_sqlite(self.storage.pool().clone());
        crate::server::db::sync_schema(&db).await.unwrap();
        treat_auth::Auth::<crate::server::auth::ShelterUsers>::migrate(self.storage.pool())
            .await
            .unwrap();
        let (auth, auth_runtime) =
            crate::server::auth::build_auth(db.clone(), self.storage.pool().clone(), auth_config)
                .unwrap();
        let state = AppState {
            registry: Arc::new(Registry::new(self.storage.clone(), limits)),
            db,
            auth,
            auth_runtime,
        };
        crate::server::projects::reconcile(&state).await.unwrap();
        state
    }

    /// The API of a new server process on this store.
    pub async fn app(&self, limits: Limits) -> Router {
        router(self.state(limits).await)
    }

    /// The packs a project can read (uploaded and not released), sorted.
    pub async fn pack_ids(&self, project: ProjectId) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT pack_id FROM shelter_packs WHERE project_id = ? ORDER BY pack_id",
        )
        .bind(project.as_bytes())
        .fetch_all(self.storage.pool())
        .await
        .unwrap()
    }

    /// The clone snapshots of a project that are not released yet.
    pub async fn clone_count(&self, project: ProjectId) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM shelter_clones WHERE project_id = ?")
            .bind(project.as_bytes())
            .fetch_one(self.storage.pool())
            .await
            .unwrap()
    }

    /// The file of the asset directory that holds the bytes with SHA-256 `id`.
    pub fn asset_file(&self, id: &str) -> PathBuf {
        let mut pending = vec![self.dir.path().join("assets")];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else if hex::encode(sha2::Sha256::digest(std::fs::read(&path).unwrap())) == id {
                    return path;
                }
            }
        }
        panic!("no asset file holds {id}");
    }
}

/// Creates an empty project directly in storage.
pub(crate) async fn temp_project(storage: &Storage, path: &str) -> ProjectId {
    let id = [7; 16];
    let config = pb::ProjectConfig {
        storage_version: STORAGE_VERSION,
        project_id: Bytes::copy_from_slice(&id),
        ..Default::default()
    };
    let op = pb::StoredOperation::default();
    let path = ProjectPath::parse(path).unwrap();
    assert!(storage.create_project(&path, &config, &op).await.unwrap());
    let stored = storage.project(&path).await.unwrap().unwrap();
    assert_eq!(stored.encode_to_vec(), config.encode_to_vec());
    ProjectId::new(id)
}

/// Runs the Treat extractor `T` on a request with the method, URI, and headers of `parts`, as a
/// native route behind the auth layer of `main.rs` does.
async fn extract<T: FromTreatRequest<AppState, Rejection = treat::Error>>(
    state: &AppState,
    parts: &Parts,
) -> Result<T, treat::Error> {
    let mut request = treat::axum::http::Request::builder()
        .method(parts.method.clone())
        .uri(parts.uri.clone())
        .body(())
        .unwrap();
    *request.headers_mut() = parts.headers.clone();
    request.extensions_mut().insert(state.auth.clone());
    T::from_treat_request(&RequestContext::for_test(request), state).await
}

/// The REST write `write` by the caller of `request`, as the routes of `src/routes/api/v1` run it.
async fn rest_write(state: AppState, rest: String, request: Request, write: RestWrite) -> Response {
    let (parts, body) = request.into_parts();
    let caller = match extract::<ApiCaller>(&state, &parts).await {
        Ok(caller) => caller.0.into_user(),
        Err(err) => return err.into_response(),
    };
    let segments: Vec<String> = rest.split('/').map(str::to_owned).collect();
    match write {
        RestWrite::Post => {
            let query = Query::<QueryPairs>::try_from_uri(&parts.uri)
                .map(|Query(query)| query)
                .unwrap_or_default();
            rest::project_post(&state, &caller, &segments, &query, body).await
        }
        RestWrite::Patch => rest::project_patch(&state, &caller, &segments, body).await,
        RestWrite::Delete => rest::project_delete(&state, &caller, &segments).await,
    }
}

#[derive(Clone, Copy)]
enum RestWrite {
    Post,
    Patch,
    Delete,
}

/// The API of `state`.
fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/api/shelter/v1/info",
            get(|State(state): State<AppState>| async move { info(&state.registry) }),
        )
        .route(
            "/api/shelter/v1/projects",
            get(
                |State(state): State<AppState>, Query(query): Query<QueryPairs>| async move {
                    list_projects(&state.registry, &query).await
                },
            ),
        )
        .route(
            "/api/shelter/v1/projects/{*rest}",
            get(
                |State(state): State<AppState>,
                 Path(rest): Path<String>,
                 Query(query): Query<QueryPairs>,
                 headers: HeaderMap| async move {
                    project_get(&state.registry, &rest, &query, &headers).await
                },
            )
            .post(
                |State(state): State<AppState>,
                 Path(rest): Path<String>,
                 Query(query): Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, body) = request.into_parts();
                    match extract::<MaybeApiCaller>(&state, &parts).await {
                        Ok(caller) => project_post(&state, &rest, query, body, caller.into_user())
                            .await
                            .into_response(),
                        Err(err) => err.into_response(),
                    }
                },
            )
            .patch(
                |State(state): State<AppState>, Path(rest): Path<String>, body: Body| async move {
                    project_patch(&state, &rest, body).await
                },
            )
            .delete(
                |State(state): State<AppState>,
                 Path(rest): Path<String>,
                 Query(query): Query<QueryPairs>| async move {
                    project_delete(&state, &rest, &query).await
                },
            ),
        )
        .route(
            "/api/v1/projects/{*rest}",
            post(
                |State(state): State<AppState>, Path(rest): Path<String>, request: Request| {
                    rest_write(state, rest, request, RestWrite::Post)
                },
            )
            .patch(
                |State(state): State<AppState>, Path(rest): Path<String>, request: Request| {
                    rest_write(state, rest, request, RestWrite::Patch)
                },
            )
            .delete(
                |State(state): State<AppState>, Path(rest): Path<String>, request: Request| {
                    rest_write(state, rest, request, RestWrite::Delete)
                },
            ),
        )
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(treat::axum::middleware::from_fn_with_state(
            state.registry.clone(),
            git_http_middleware,
        ))
        .layer(treat::axum::middleware::from_fn(protobuf_errors))
        .with_state(state)
}
