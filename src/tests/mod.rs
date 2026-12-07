//! Tests of the protocol endpoints against a temporary store: a SQLite database and an asset
//! directory in a temporary directory.
//!
//! The tests drive [`router`]: the routes of `src/routes/api/shelter/v1` and `src/routes/healthz`
//! on a plain Axum router with the API layer of `main.rs`, so they run without the Bun artifact
//! that the Treat application needs to start.
//!
//! Every protocol and Git Smart HTTP request needs an API token. [`router`] sends the token of
//! the server admin [`DEFAULT_CALLER`] on requests without an `Authorization` header; a test
//! acts as someone else with [`user_with_token`] (`TestUser::bearer`, `TestUser::basic`), or
//! anonymously with the [`ANONYMOUS`] header.

mod api;
mod auth;
mod conformance;
mod crud;
mod entities;
mod git_http;
mod nix_cache;
mod projects;
mod proposals;
mod proposals_merge;
mod proposals_reviews;
mod proposals_stack;
mod proposals_threads;
mod prune;
mod reads;
mod releases;
mod rest_wire;
mod signing;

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
use treat::axum::extract::Path;
use treat::axum::extract::Query;
use treat::axum::extract::Request;
use treat::axum::extract::State;
use treat::axum::http::HeaderValue;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::http::request::Parts;
use treat::axum::middleware::Next;
use treat::axum::response::IntoResponse;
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
use crate::server::auth::ProtocolCaller;
use crate::server::entities::user;
use crate::server::project::Limits;
use crate::server::project::Registry;
use crate::server::project::STORAGE_VERSION;
use crate::server::rest;
use crate::server::storage::Blobs;
use crate::server::storage::ProjectId;
use crate::server::storage::ProjectPath;
use crate::server::storage::Storage;
use crate::server::typeid::UserId;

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
        let work_item_search =
            crate::server::work_item_search::WorkItemSearch::open(self.storage.pool())
                .await
                .unwrap();
        treat_auth::Auth::<crate::server::auth::ShelterUsers>::migrate(self.storage.pool())
            .await
            .unwrap();
        let (auth, auth_runtime) =
            crate::server::auth::build_auth(db.clone(), self.storage.pool().clone(), auth_config)
                .unwrap();
        let state = AppState {
            registry: Arc::new(Registry::new(self.storage.clone(), limits)),
            db,
            work_item_search,
            ci: None,
            nix_cache: Arc::new(crate::server::nix_cache::Cache::from_seed([9u8; 32])),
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

/// The request context of a request with the method, URI, and headers of `parts`, as a route
/// behind the auth layer of `main.rs` gets it.
fn request_context(state: &AppState, parts: &Parts) -> Arc<RequestContext> {
    let mut request = treat::axum::http::Request::builder()
        .method(parts.method.clone())
        .uri(parts.uri.clone())
        .body(())
        .unwrap();
    *request.headers_mut() = parts.headers.clone();
    request.extensions_mut().insert(state.auth.clone());
    RequestContext::for_test(request)
}

/// Runs the Treat extractor `T` on a request with the method, URI, and headers of `parts`, as a
/// native route behind the auth layer of `main.rs` does.
async fn extract<T: FromTreatRequest<AppState, Rejection = treat::Error>>(
    state: &AppState,
    parts: &Parts,
) -> Result<T, treat::Error> {
    T::from_treat_request(&request_context(state, parts), state).await
}

/// The Git Smart HTTP adapter, as the route middleware of the project pages runs it.
async fn git_http_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let context = request_context(&state, &parts);
    crate::server::git_http::serve(&state, &context, Request::from_parts(parts, body), next).await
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

/// The header that sends a test request to the protocol or Git Smart HTTP without credentials:
/// [`router`] then neither adds the default caller's token nor forwards the header.
pub(crate) const ANONYMOUS: &str = "x-test-anonymous";

/// The username of the default caller of [`router`]: a server admin.
pub(crate) const DEFAULT_CALLER: &str = "tester";

/// A user with a live API token.
pub(crate) struct TestUser {
    pub user: user::Model,
    /// The API token, for `Authorization: Bearer <token>` or as the HTTP Basic password.
    pub token: String,
}

impl TestUser {
    /// The `Authorization` header value `Bearer <token>`.
    pub fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// The `Authorization` header value of HTTP Basic with the token as password, as `git`
    /// sends it.
    pub fn basic(&self) -> String {
        format!("Basic {}", base64(&format!("git:{}", self.token)))
    }
}

/// Standard base64 with padding, for HTTP Basic credentials.
pub(crate) fn base64(text: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let bytes = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The user `username` (`is_admin`: a server admin), created with a `treat-auth` account unless
/// it exists, with a new API token.
pub(crate) async fn user_with_token(state: &AppState, username: &str, is_admin: bool) -> TestUser {
    use sea_orm::QueryFilter as _;
    use sea_orm::{ActiveModelTrait as _, ActiveValue::Set, ColumnTrait as _, EntityTrait as _};
    use treat_auth::AuthStore as _;

    let store = &state.auth_runtime.tokens;
    let existing = user::Entity::find()
        .filter(user::Column::Username.eq(username))
        .one(&state.db)
        .await
        .unwrap();
    let user = match existing {
        Some(user) => user,
        None => user::ActiveModel {
            id: Set(UserId::new()),
            display_name: Set(username.to_owned()),
            username: Set(username.to_owned()),
            email: Set(format!("{username}@example.test")),
            bio: Set(String::new()),
            avatar_url: Set(None),
            is_admin: Set(is_admin),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(&state.db)
        .await
        .unwrap(),
    };
    if store
        .session_version(user.id.as_ref())
        .await
        .unwrap()
        .is_none()
    {
        let email = treat_auth::NormalEmail::new(&user.email);
        let added = store
            .add_account(treat_auth::NewAccount {
                user: user.id.as_ref(),
                email: &email,
                verified: true,
                password_hash: None,
                password_signup: None,
                session_version: treat_auth::SessionVersion([7; 16]),
            })
            .await
            .unwrap();
        assert_eq!(added, treat_auth::AddAccount::Added);
    }
    let now = chrono::Utc::now().timestamp().try_into().unwrap();
    let issued = crate::server::tokens::issue(store, &user, "test", now)
        .await
        .unwrap();
    TestUser {
        user,
        token: issued.token,
    }
}

/// The Trunk rules of a project that bind direct pushes to its default bookmark.
#[derive(Clone, Copy)]
pub(crate) struct TrunkRules {
    pub admin_push: bool,
    pub signed: bool,
    pub no_conflicts: bool,
}

/// Sets the Trunk rules of the project at `path` (`trunk_moved_by_admin_push`,
/// `trunk_merge_changes_signed`, `trunk_merge_no_conflicts`).
pub(crate) async fn set_trunk_rules(state: &AppState, path: &str, rules: TrunkRules) {
    use crate::server::entities::project;
    use sea_orm::{
        ActiveModelTrait as _, ActiveValue::Set, ColumnTrait as _, EntityTrait as _,
        IntoActiveModel as _, QueryFilter as _,
    };

    let mut row = project::Entity::find()
        .filter(project::Column::Path.eq(path))
        .one(&state.db)
        .await
        .unwrap()
        .expect("the project has its row")
        .into_active_model();
    row.trunk_moved_by_admin_push = Set(rules.admin_push);
    row.trunk_merge_changes_signed = Set(rules.signed);
    row.trunk_merge_no_conflicts = Set(rules.no_conflicts);
    row.update(&state.db).await.unwrap();
}

/// Makes `owner` the owner of the project at `path` (its `owner_id`).
pub(crate) async fn set_owner(state: &AppState, path: &str, owner: &user::Model) {
    use sea_orm::{ActiveModelTrait as _, ActiveValue::Set, IntoActiveModel as _};

    let project = state
        .registry
        .get(&ProjectPath::parse(path).unwrap())
        .await
        .unwrap();
    let id = crate::server::proposals::rows::project_id(&project);
    let mut row =
        <crate::server::entities::project::Entity as sea_orm::EntityTrait>::find_by_id(id)
            .one(&state.db)
            .await
            .unwrap()
            .expect("the project has its row")
            .into_active_model();
    row.owner_id = Set(Some(owner.id.clone()));
    row.update(&state.db).await.unwrap();
}

/// The caller of a protocol request, or the response of its authentication failure.
async fn protocol_caller(state: &AppState, parts: &Parts) -> Result<user::Model, Response> {
    extract::<ProtocolCaller>(state, parts)
        .await
        .map(|caller| caller.0)
        .map_err(IntoResponse::into_response)
}

/// Gives every protocol and Git Smart HTTP request without an `Authorization` header the API
/// token of the default caller [`DEFAULT_CALLER`] (created on first use), unless it has the
/// [`ANONYMOUS`] header, which is removed. REST requests (`/api/` outside `/api/shelter/`) pass
/// unchanged.
async fn default_caller(
    State((state, token)): State<(AppState, Arc<tokio::sync::OnceCell<String>>)>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let protocol_or_git = path.starts_with("/api/shelter/") || !path.starts_with("/api/");
    let anonymous = request.headers_mut().remove(ANONYMOUS).is_some();
    if protocol_or_git && !anonymous && !request.headers().contains_key(header::AUTHORIZATION) {
        let token = token
            .get_or_init(|| async { user_with_token(&state, DEFAULT_CALLER, true).await.token })
            .await;
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
    }
    next.run(request).await
}

/// The API of `state`. Protocol and Git Smart HTTP requests are made by the server admin
/// [`DEFAULT_CALLER`] unless they send their own `Authorization` header or [`ANONYMOUS`].
fn router(state: AppState) -> Router {
    let default_token = Arc::new(tokio::sync::OnceCell::new());
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/api/shelter/v1/info",
            get(
                |State(state): State<AppState>, request: Request| async move {
                    let (parts, _) = request.into_parts();
                    match protocol_caller(&state, &parts).await {
                        Ok(_) => info(&state.registry).into_response(),
                        Err(response) => response,
                    }
                },
            ),
        )
        .route(
            "/api/shelter/v1/projects",
            get(
                |State(state): State<AppState>,
                 Query(query): Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, _) = request.into_parts();
                    match protocol_caller(&state, &parts).await {
                        Ok(_) => list_projects(&state.registry, &query).await.into_response(),
                        Err(response) => response,
                    }
                },
            ),
        )
        .route(
            "/api/shelter/v1/projects/{*rest}",
            get(
                |State(state): State<AppState>,
                 Path(rest): Path<String>,
                 Query(query): Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, _) = request.into_parts();
                    match protocol_caller(&state, &parts).await {
                        Ok(_) => project_get(&state.registry, &rest, &query, &parts.headers)
                            .await
                            .into_response(),
                        Err(response) => response,
                    }
                },
            )
            .post(
                |State(state): State<AppState>,
                 Path(rest): Path<String>,
                 Query(query): Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, body) = request.into_parts();
                    match protocol_caller(&state, &parts).await {
                        Ok(caller) => project_post(&state, &rest, query, body, &caller)
                            .await
                            .into_response(),
                        Err(response) => response,
                    }
                },
            )
            .patch(
                |State(state): State<AppState>, Path(rest): Path<String>, request: Request| async move {
                    let (parts, body) = request.into_parts();
                    match protocol_caller(&state, &parts).await {
                        Ok(caller) => project_patch(&state, &rest, body, &caller)
                            .await
                            .into_response(),
                        Err(response) => response,
                    }
                },
            )
            .delete(
                |State(state): State<AppState>,
                 Path(rest): Path<String>,
                 Query(query): Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, _) = request.into_parts();
                    match protocol_caller(&state, &parts).await {
                        Ok(caller) => project_delete(&state, &rest, &query, &caller)
                            .await
                            .into_response(),
                        Err(response) => response,
                    }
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
            state.clone(),
            git_http_middleware,
        ))
        .layer(treat::axum::middleware::from_fn(protobuf_errors))
        .layer(treat::axum::middleware::from_fn_with_state(
            (state.clone(), default_token),
            default_caller,
        ))
        .with_state(state)
}
