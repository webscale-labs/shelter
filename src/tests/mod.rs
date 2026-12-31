//! Tests of the server against a temporary store: a SQLite database and an asset directory in a
//! temporary directory.
//!
//! The tests drive [`router`], which serves the native routes of `src/routes` without the Bun
//! artifact that the Treat application needs to start.

mod api;
mod app_access;
mod after_restore;
mod app_backups;
mod app_change;
mod app_data;
mod app_data_random;
mod app_hosts;
mod app_network;
mod app_rollbacks;
mod app_starts;
mod auth;
mod backup_status;
mod badges;
mod ci_debug;
mod ci_history;
mod ci_options;
mod ci_output;
mod ci_queue;
mod ci_rules;
mod collaborators;
mod conformance;
mod crud;
mod database_backup_faults;
mod database_backups;
mod database_backups_random;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod effects_vm;
mod entities;
pub(crate) mod fake_apps;
pub(crate) mod fake_s3;
pub(crate) mod fixture;
mod git_http;
mod index_memory;
mod markdown;
mod merge_limits;
mod nix_cache;
mod nix_client;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod nix_origins;
pub(crate) mod objects;
mod page_cache;
mod parent_limits;
mod paused_tokens;
mod projects;
mod proposals;
mod proposals_links;
mod proposals_merge;
mod proposals_merge_set;
mod proposals_pins;
mod proposals_ranges;
mod proposals_reviews;
mod proposals_stack;
mod proposals_threads;
mod prune;
mod reads;
mod release_pins;
mod releases;
mod rest_wire;
pub(crate) mod restore;
mod runner;
mod runner_rights;
pub(crate) mod scip;
mod server_signing;
mod signing;
mod site_access;
mod site_apps;
mod site_deployments;
mod site_domains;
mod site_previews;
mod site_proxy;
pub(crate) mod sites;
mod subproject_proposals;
mod subproject_roles;
mod subprojects;
mod tree_limits;
mod upload_limits;
mod visibility;
mod visitors;
mod wiki;
mod wiki_edit;
mod wiki_search;
mod wrong_hash;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use percent_encoding::NON_ALPHANUMERIC;
use percent_encoding::percent_decode_str;
use percent_encoding::utf8_percent_encode;
use prost::Message as _;
use sea_orm::ActiveModelTrait as _;
use sea_orm::ActiveValue::Set;
use sea_orm::ColumnTrait as _;
use sea_orm::ConnectionTrait as _;
use sea_orm::DatabaseConnection;
use sea_orm::EntityTrait as _;
use sea_orm::IntoActiveModel as _;
use sea_orm::QueryFilter as _;
use serde_json::Value;
use sha2::Digest as _;
use shelter_proto::ObjectKind;
use shelter_proto::pack::PackReader;
use shelter_proto::pb;
use tempfile::TempDir;
use tokio::sync::OnceCell;
use tower::ServiceExt as _;
use treat::RequestContext;
use treat::assets::sqlx;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::extract::Query;
use treat::axum::extract::Request;
use treat::axum::extract::State;
use treat::axum::extract::ws::WebSocketUpgrade;
use treat::axum::extract::ws::rejection::WebSocketUpgradeRejection;
use treat::axum::http::HeaderMap;
use treat::axum::http::HeaderValue;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::http::request::Parts;
use treat::axum::middleware::Next;
use treat::axum::middleware::from_fn;
use treat::axum::middleware::from_fn_with_state;
use treat::axum::response::IntoResponse;
use treat::axum::response::Response;
use treat::axum::routing;
use treat::extract::Context;
use treat::extract::Extract;
use treat::extract::FromTreatRequest;
use treat::form::FormType;
use treat::form::ValidatedForm;
use treat_auth::AuthStore as _;

use self::objects::git_format;
use crate::AppState;
use crate::server::api::QueryPairs;
use crate::server::api::protobuf_errors;
use crate::server::auth::ApiCaller;
use crate::server::auth::AuthConfig;
use crate::server::auth::GitHubEndpoints;
use crate::server::auth::ReadCaller;
use crate::server::auth::RestOrDebugCaller;
use crate::server::auth::ShelterUsers;
use crate::server::auth::Visitor;
use crate::server::auth::build_auth;
use crate::server::db;
use crate::server::entities::project;
use crate::server::entities::project_collaborator;
use crate::server::entities::user;
use crate::server::enums::ProjectRole;
use crate::server::error::ApiError;
use crate::server::nix_cache::Cache;
use crate::server::project::Limits;
use crate::server::project::STORAGE_VERSION;
use crate::server::projects::find_by_path;
use crate::server::push::Authority;
use crate::server::push::Publish;
use crate::server::push::PushContext;
use crate::server::query::statement;
use crate::server::registry::Registry;
use crate::server::server_signing::ServerSigner;
use crate::server::site_access::SignIn;
use crate::server::storage::Blobs;
use crate::server::storage::ProjectId;
use crate::server::storage::ProjectPath;
use crate::server::storage::Storage;
use crate::server::storage::now_millis;
use crate::server::tokens;
use crate::server::typeid;
use crate::server::typeid::ProjectCollaboratorId;
use crate::server::typeid::UserId;
use crate::server::work_item_search::WorkItemSearch;

// Treat names the module of a route after the hash of its route path.
use crate::routes::middleware_24c4b8ddbcb25a03 as project_pages;
use crate::routes::route_0b521e4c124e7ff6 as protocol_project;
use crate::routes::route_3dc8cb06b4760635 as protocol_info;
use crate::routes::route_5c9c9d4901ff4309 as server_signing_keys;
use crate::routes::route_9ae973036ae869cc as rest_project;
use crate::routes::route_68c094e6538192c1 as site_sign_in;
use crate::routes::route_02809f5bc2684887 as protocol_projects;
use crate::routes::route_df4d138fe04a3c50 as site_custom_domain;
use crate::routes::route_f0511d686b7de4b2 as healthz;

const DATABASE: &str = "shelter.db";

/// A temporary store. Every app built on it shares it, like server processes sharing a database
/// and a bucket.
pub(crate) struct TestStore {
    dir: PathBuf,
    pub storage: Arc<Storage>,
}

impl TestStore {
    /// An empty store. Its database is a copy, as creating all tables takes most of a short test.
    pub async fn new() -> Self {
        static EMPTY: OnceCell<Vec<u8>> = OnceCell::const_new();
        let empty = EMPTY.get_or_init(Self::shared_database);
        let dir = shelter_testing::temp_dir();
        std::fs::write(dir.path().join(DATABASE), empty.await).unwrap();
        Self::open(dir).await
    }

    /// The empty database that the first tests of this nextest run left beside the test program, as
    /// each test is a process. The run's ID stands before it: other runs may have other tables.
    async fn shared_database() -> Vec<u8> {
        let Ok(run) = std::env::var("NEXTEST_RUN_ID") else {
            return Self::empty_database().await;
        };
        let file = std::env::current_exe().unwrap().with_extension("empty-db");
        if let Ok(shared) = std::fs::read(&file)
            && let Some(database) = shared.strip_prefix(run.as_bytes())
        {
            return database.to_vec();
        }
        let database = Self::empty_database().await;
        // Renamed, so that nobody reads half of it.
        let own = file.with_extension(std::process::id().to_string());
        std::fs::write(&own, [run.as_bytes(), &database].concat()).unwrap();
        std::fs::rename(own, file).unwrap();
        database
    }

    async fn empty_database() -> Vec<u8> {
        let store = Self::open(shelter_testing::temp_dir()).await;
        let pool = store.storage.pool();
        db::sync_schema(&db::connect_sqlite(pool.clone()))
            .await
            .unwrap();
        treat_auth::Auth::<ShelterUsers>::migrate(pool)
            .await
            .unwrap();
        WorkItemSearch::open(pool).await.unwrap();
        let copy = store.dir.join("copy.db");
        let into = sqlx::query("VACUUM INTO ?").bind(copy.to_str());
        into.execute(pool).await.unwrap();
        std::fs::read(copy).unwrap()
    }

    async fn open(temp: TempDir) -> Self {
        thread_local! {
            /// The directories of the stores that a test made. They go with its thread, which is after
            /// its runtime: that waits for jobs whose caller is gone, and these still write.
            static DIRS: RefCell<Vec<TempDir>> = const { RefCell::new(Vec::new()) };
        }
        let dir = temp.path().to_path_buf();
        DIRS.with_borrow_mut(|dirs| dirs.push(temp));
        let blobs = Blobs::Directory(dir.join("assets"));
        let storage = Storage::open(&dir.join(DATABASE), blobs, false).await;
        Self {
            storage: Arc::new(storage.unwrap()),
            dir,
        }
    }

    /// The state of a new server process on this store.
    pub async fn state(&self, limits: Limits) -> AppState {
        self.state_with_auth(limits, auth_config()).await
    }

    pub async fn state_with_auth(&self, limits: Limits, auth_config: AuthConfig) -> AppState {
        let db = db::connect_sqlite(self.storage.pool().clone());
        let work_item_search = WorkItemSearch::open(self.storage.pool()).await.unwrap();
        // The tables are there, but its store wants this once in each process.
        treat_auth::Auth::<ShelterUsers>::migrate(self.storage.pool())
            .await
            .unwrap();
        let (auth, auth_runtime) =
            build_auth(db.clone(), self.storage.pool().clone(), auth_config).unwrap();
        let signer = ServerSigner::from_seed([8u8; 32]);
        signer.make_current(&db, false).await.unwrap();
        let state = AppState {
            registry: Arc::new(Registry::new(self.storage.clone(), limits)),
            db,
            work_item_search,
            ci: None,
            runner_hub: crate::server::ci_runner_api::CiRunnerHub::new(),
            debug_hub: crate::server::ci_debug::DebugHub::new(Default::default()),
            nix_cache: Arc::new(Cache::new(&self.dir)),
            signer: Arc::new(signer),
            secrets: Arc::new(crate::server::secrets::SecretVault::from_seed([7u8; 32])),
            data_dir: self.dir.clone(),
            background: crate::server::background::Background::default(),
            vuln_db: crate::server::vuln_db::VulnStore::new(&self.dir),
            auth,
            auth_runtime,
            live: crate::server::live::Live::new(),
            hosting: None,
            apps: None,
        };
        crate::server::projects::reconcile(&state).await.unwrap();
        state
    }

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
        let mut pending = vec![self.dir.join("assets")];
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

/// A server on a new store, with its [`router`].
pub(crate) async fn server() -> (TestStore, AppState, Router) {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = router(state.clone());
    (store, state, app)
}

/// The auth configuration of a server without GitHub sign-in.
pub(crate) fn auth_config() -> AuthConfig {
    AuthConfig {
        origin: "http://localhost:7070".to_owned(),
        auth_key: vec![0x42; 32],
        github_client_id: None,
        github_client_secret: None,
        admin_github_logins: BTreeSet::new(),
        github_endpoints: GitHubEndpoints::default(),
        trusted_proxies: Vec::new(),
    }
}

/// Creates an empty project directly in storage, bypassing the API.
pub(crate) async fn temp_project(storage: &Storage, path: &str) -> ProjectId {
    create_stored(storage, path, [7; 16]).await
}

/// Creates the project `id` at `path`, with nothing in it.
async fn create_stored(storage: &Storage, path: &str, id: [u8; 16]) -> ProjectId {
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
    RequestContext::for_test(request_head(state, parts))
}

fn request_head(state: &AppState, parts: &Parts) -> treat::axum::http::Request<()> {
    let mut request = treat::axum::http::Request::builder()
        .method(parts.method.clone())
        .uri(parts.uri.clone())
        .body(())
        .unwrap();
    *request.headers_mut() = parts.headers.clone();
    request.extensions_mut().insert(state.auth.clone());
    request
}

/// Runs the Treat extractor `T` on a request with the method, URI, and headers of `parts`, as a
/// native route behind the auth layer of `main.rs` does.
async fn extract<T: FromTreatRequest<AppState, Rejection = treat::Error>>(
    state: &AppState,
    parts: &Parts,
) -> Result<T, treat::Error> {
    T::from_treat_request(&request_context(state, parts), state).await
}

/// The `Extract<T>` that the route tree gives a native handler of the request of `parts`, or the
/// response of its rejection.
async fn caller<T: FromTreatRequest<AppState, Rejection = treat::Error>>(
    state: &AppState,
    parts: &Parts,
) -> Result<Extract<T>, Response> {
    extract::<T>(state, parts)
        .await
        .map(Extract::for_test)
        .map_err(IntoResponse::into_response)
}

/// Splits a request to `{prefix}/...` into its parts, its body, its caller, and the segments after
/// the prefix.
async fn open<T: FromTreatRequest<AppState, Rejection = treat::Error>>(
    state: &AppState,
    request: Request,
    prefix: &str,
) -> Result<(Parts, Body, Extract<T>, Vec<String>), Response> {
    let (parts, body) = request.into_parts();
    let caller = caller(state, &parts).await?;
    let rest = catch_all(&parts, prefix);
    Ok((parts, body, caller, rest))
}

/// The guard `T` of a request with `context`, which the called function's parameter picks: a signed-in
/// user passes for a visitor too.
pub(crate) async fn guard<T>(context: &treat::RequestContext, state: &AppState) -> Extract<T>
where
    T: FromTreatRequest<AppState, Rejection = treat::Error>,
{
    Extract::for_test(T::from_treat_request(context, state).await.unwrap())
}

/// The segments of the catch-all param of a request to `{prefix}/...`, each percent-decoded on
/// its own, as the route tree gives them.
fn catch_all(parts: &Parts, prefix: &str) -> Vec<String> {
    let rest = parts.uri.path().strip_prefix(prefix).unwrap_or_default();
    rest.split('/')
        .map(|segment| percent_decode_str(segment).decode_utf8_lossy().into_owned())
        .collect()
}

/// The route middleware of the project pages, with the request context of the route tree.
async fn project_pages_middleware(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let context = Context::for_test(request_head(&state, &parts));
    project_pages::git_smart_http(
        State(state),
        context,
        Request::from_parts(parts, body),
        next,
    )
    .await
}

/// The redirects of the pages of subprojects.
async fn subproject_pages_middleware(request: Request, next: Next) -> treat::Result<Response> {
    project_pages::subproject_pages(request, next).await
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

/// Lets a test user stand for a reader, who may also be a visitor without an account.
impl<'a> From<&'a TestUser> for Option<&'a user::Model> {
    fn from(user: &'a TestUser) -> Self {
        Some(&user.user)
    }
}

impl TestUser {
    pub fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// The `Authorization` header value of HTTP Basic with the token as password, as `git`
    /// sends it.
    pub fn basic(&self) -> String {
        format!("Basic {}", BASE64.encode(format!("git:{}", self.token)))
    }
}

impl Deref for TestUser {
    type Target = user::Model;

    fn deref(&self) -> &user::Model {
        &self.user
    }
}

/// Inserts the user `username` (`is_admin`: a server admin) with a verified `treat-auth`
/// account.
pub(crate) async fn insert_user(state: &AppState, username: &str, is_admin: bool) -> user::Model {
    let user = user::ActiveModel {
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
    .unwrap();
    let email = treat_auth::NormalEmail::new(&user.email);
    let added = state
        .auth_runtime
        .tokens
        .add_account(treat_auth::NewAccount {
            user: user.id.as_ref(),
            email: &email,
            verified: true,
            password_hash: None,
            password_signup: None,
            session_version: treat_auth::SessionVersion::from_bytes([7; 16]),
        })
        .await
        .unwrap();
    assert_eq!(added, treat_auth::AddAccount::Added);
    user
}

/// The user `username`, inserted unless it exists, with a new API token.
pub(crate) async fn user_with_token(state: &AppState, username: &str, is_admin: bool) -> TestUser {
    let existing = user::Entity::find()
        .filter(user::Column::Username.eq(username))
        .one(&state.db)
        .await
        .unwrap();
    let user = match existing {
        Some(user) => user,
        None => insert_user(state, username, is_admin).await,
    };
    let now = chrono::Utc::now().timestamp().try_into().unwrap();
    let issued = tokens::issue(&state.auth_runtime.tokens, &user, "test", now)
        .await
        .unwrap();
    TestUser {
        user,
        token: issued.token,
    }
}

/// The cookie of a new session of `user` that ends at the Unix time `expires`.
pub(crate) async fn session_cookie(state: &AppState, user: &UserId, expires: i64) -> String {
    let mut id = [0; 32];
    getrandom::fill(&mut id).unwrap();
    let id = hex::encode(id);
    let store = &state.auth_runtime.tokens;
    let version = store.session_version(user.as_str()).await.unwrap();
    let now = chrono::Utc::now().timestamp().try_into().unwrap();
    let session = treat_auth::AuthSession {
        key: treat_auth::SessionKey::from_bytes(sha2::Sha256::digest(&id).into()),
        user: user.to_string(),
        session_version: version.unwrap(),
        signed_in: now,
        last_use: now,
        expires: expires.try_into().unwrap(),
        methods: Vec::new(),
        user_agent: None,
        client_address: None,
    };
    store.add_session(&session).await.unwrap();
    format!("{}={id}", treat_auth::SESSION_COOKIE)
}

/// A row that gives `user` a `role` in `project`, or with `pending` only an invite to it.
pub(crate) fn collaborator(
    project: &typeid::ProjectId,
    user: &UserId,
    role: ProjectRole,
    pending: bool,
) -> project_collaborator::ActiveModel {
    project_collaborator::ActiveModel {
        id: Set(ProjectCollaboratorId::new()),
        project_id: Set(project.clone()),
        user_id: Set(user.clone()),
        role: Set(role),
        pending_invite: Set(pending),
        created_at: Set(chrono::Utc::now()),
    }
}

/// A form as its RPC gets it, after its checks.
async fn valid<T: FormType<()>>(
    form: T,
    state: &AppState,
    context: &RequestContext,
) -> ValidatedForm<T> {
    let valid = ValidatedForm::validate::<_, (), _>(form, state, context).await;
    valid.unwrap()
}

async fn project_id(state: &AppState, path: &str) -> typeid::ProjectId {
    row(state, path).await.id
}

/// The row of the project at `path`.
async fn row(state: &AppState, path: &str) -> project::Model {
    let row = find_by_path(&state.db, path).await.unwrap();
    row.expect("the project has its row")
}

/// [`row`], to change it.
async fn project_row(state: &AppState, path: &str) -> project::ActiveModel {
    row(state, path).await.into_active_model()
}

/// The Trunk rules of a project that bind direct pushes to its default bookmark.
#[derive(Clone, Copy)]
pub(crate) struct TrunkRules {
    pub admin_push: bool,
    pub signed: bool,
    pub no_conflicts: bool,
}

pub(crate) async fn set_trunk_rules(state: &AppState, path: &str, rules: TrunkRules) {
    let mut row = project_row(state, path).await;
    row.trunk_moved_by_admin_push = Set(rules.admin_push);
    row.trunk_merge_changes_signed = Set(rules.signed);
    row.trunk_merge_no_conflicts = Set(rules.no_conflicts);
    row.update(&state.db).await.unwrap();
}

pub(crate) async fn set_owner(state: &AppState, path: &str, owner: &user::Model) {
    let mut row = project_row(state, path).await;
    row.owner_id = Set(Some(owner.id.clone()));
    row.update(&state.db).await.unwrap();
}

/// Gives every protocol and Git Smart HTTP request without an `Authorization` header the API
/// token of the default caller (created on first use), unless it has the [`ANONYMOUS`] header,
/// which is removed. REST requests (`/api/` outside `/api/shelter/`) pass unchanged.
async fn default_caller(
    State((state, token)): State<(Arc<AppState>, Arc<OnceCell<String>>)>,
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

/// Runs `sql` with `values`, which must work.
pub(crate) async fn execute(
    db: &DatabaseConnection,
    sql: &str,
    values: impl IntoIterator<Item = sea_orm::Value>,
) {
    db.execute_raw(statement(sql, values)).await.unwrap();
}

/// Makes the database refuse each `write`, such as `INSERT ON projects`, until [`accept`]. It can
/// refuse one at a time. A connection that still knows an earlier trigger of the name would refuse to
/// make it again without `IF NOT EXISTS`.
pub(crate) async fn refuse(db: &DatabaseConnection, write: &str) {
    let refused = "SELECT 1 FROM sqlite_schema WHERE name = 'refuse'";
    let refused = db.query_one_raw(statement(refused, [])).await.unwrap();
    assert!(refused.is_none(), "the last `refuse` has no `accept`");
    let trigger = format!(
        "CREATE TRIGGER IF NOT EXISTS refuse BEFORE {write}
         BEGIN SELECT RAISE(ABORT, 'refused by the test'); END"
    );
    db.execute_unprepared(&trigger).await.unwrap();
}

pub(crate) async fn accept(db: &DatabaseConnection) {
    db.execute_unprepared("DROP TRIGGER refuse").await.unwrap();
}

const PROTOCOL_PROJECTS: &str = "/api/shelter/v1/projects/";
const REST_PROJECTS: &str = "/api/v1/projects/";

/// The protocol and REST routes of `src/routes` and the route middleware of the project pages
/// on `state`, behind the API layer of `main.rs`. Protocol and Git Smart HTTP requests are made
/// by the server admin [`DEFAULT_CALLER`] unless they send their own `Authorization` header or
/// [`ANONYMOUS`].
fn router(state: AppState) -> Router {
    let state = Arc::new(state);
    let default_token = Arc::new(OnceCell::new());
    Router::new()
        .route("/healthz", routing::get(healthz::get::handler))
        .route(
            "/api/shelter/v1/info",
            routing::get(|State(state): State<Arc<AppState>>, request: Request| async move {
                let (parts, _) = request.into_parts();
                let caller = caller(&state, &parts).await?;
                Ok::<_, Response>(protocol_info::get::handler(State(state), caller).await)
            }),
        )
        .route(
            "/api/shelter/v1/projects",
            routing::get(
                |State(state): State<Arc<AppState>>,
                 query: Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, _) = request.into_parts();
                    let caller = caller(&state, &parts).await?;
                    Ok::<_, Response>(
                        protocol_projects::get::handler(State(state), caller, query).await,
                    )
                },
            ),
        )
        .route(
            "/api/shelter/v1/projects/{*rest}",
            routing::get(
                |State(state): State<Arc<AppState>>,
                 query: Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, _, caller, rest) = open(&state, request, PROTOCOL_PROJECTS).await?;
                    let params = protocol_project::Params { rest };
                    let headers = parts.headers;
                    Ok::<_, Response>(
                        protocol_project::get::handler(State(state), caller, params, query, headers)
                            .await,
                    )
                },
            )
            .post(
                |State(state): State<Arc<AppState>>,
                 query: Query<QueryPairs>,
                 request: Request| async move {
                    let (_, body, caller, rest) = open(&state, request, PROTOCOL_PROJECTS).await?;
                    let params = protocol_project::Params { rest };
                    Ok::<_, Response>(
                        protocol_project::post::handler(State(state), caller, params, query, body)
                            .await,
                    )
                },
            )
            .patch(
                |State(state): State<Arc<AppState>>, request: Request| async move {
                    let (_, body, caller, rest) = open(&state, request, PROTOCOL_PROJECTS).await?;
                    let params = protocol_project::Params { rest };
                    Ok::<_, Response>(
                        protocol_project::patch::handler(State(state), caller, params, body).await,
                    )
                },
            )
            .delete(
                |State(state): State<Arc<AppState>>,
                 query: Query<QueryPairs>,
                 request: Request| async move {
                    let (_, _, caller, rest) = open(&state, request, PROTOCOL_PROJECTS).await?;
                    let params = protocol_project::Params { rest };
                    Ok::<_, Response>(
                        protocol_project::delete::handler(State(state), caller, params, query)
                            .await,
                    )
                },
            ),
        )
        .route(
            "/api/v1/projects/{*rest}",
            routing::get(
                |State(state): State<Arc<AppState>>,
                 query: Query<QueryPairs>,
                 ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
                 request: Request| async move {
                    let (parts, _, caller, rest) = open(&state, request, REST_PROJECTS).await?;
                    let params = rest_project::Params { rest };
                    Ok::<_, Response>(
                        rest_project::get::handler(
                            State(state),
                            caller,
                            params,
                            query,
                            parts.headers,
                            ws,
                        )
                        .await,
                    )
                },
            )
            .post(
                |State(state): State<Arc<AppState>>,
                 query: Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, body, caller, rest) =
                        open::<RestOrDebugCaller>(&state, request, REST_PROJECTS).await?;
                    let params = rest_project::Params { rest };
                    Ok::<_, Response>(
                        rest_project::post::handler(
                            State(state),
                            caller,
                            params,
                            query,
                            parts.headers,
                            body,
                        )
                        .await,
                    )
                },
            )
            .put(
                |State(state): State<Arc<AppState>>,
                 query: Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, body, caller, rest) =
                        open::<RestOrDebugCaller>(&state, request, REST_PROJECTS).await?;
                    let params = rest_project::Params { rest };
                    Ok::<_, Response>(
                        rest_project::put::handler(
                            State(state),
                            caller,
                            params,
                            query,
                            parts.headers,
                            body,
                        )
                        .await,
                    )
                },
            )
            .patch(
                |State(state): State<Arc<AppState>>,
                 query: Query<QueryPairs>,
                 request: Request| async move {
                    let (_, body, caller, rest) =
                        open::<ApiCaller>(&state, request, REST_PROJECTS).await?;
                    let params = rest_project::Params { rest };
                    Ok::<_, Response>(
                        rest_project::patch::handler(State(state), caller, params, query, body)
                            .await,
                    )
                },
            )
            .delete(
                |State(state): State<Arc<AppState>>,
                 query: Query<QueryPairs>,
                 request: Request| async move {
                    let (parts, _, caller, rest) =
                        open::<RestOrDebugCaller>(&state, request, REST_PROJECTS).await?;
                    let params = rest_project::Params { rest };
                    Ok::<_, Response>(
                        rest_project::delete::handler(
                            State(state),
                            caller,
                            params,
                            query,
                            parts.headers,
                        )
                        .await,
                    )
                },
            ),
        )
        .route(
            "/api/v1/server-signing-keys",
            routing::get(|State(state): State<Arc<AppState>>, request: Request| async move {
                let (parts, _) = request.into_parts();
                let caller = caller::<ReadCaller>(&state, &parts).await?;
                Ok::<_, Response>(server_signing_keys::get::handler(State(state), caller).await)
            }),
        )
        .route(
            "/api/v1/sites/custom-domain",
            routing::get(site_custom_domain::get::handler),
        )
        .route(
            "/api/v1/sites/sign-in",
            routing::get(
                |State(state): State<Arc<AppState>>,
                 query: Query<SignIn>,
                 request: Request| async move {
                    let (parts, _) = request.into_parts();
                    let visitor = caller::<Visitor>(&state, &parts).await?;
                    let headers = parts.headers;
                    Ok::<_, Response>(
                        site_sign_in::get::handler(State(state), visitor, headers, query).await,
                    )
                },
            ),
        )
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(from_fn(subproject_pages_middleware))
        .layer(from_fn_with_state(state.clone(), project_pages_middleware))
        .layer(from_fn_with_state(
            (
                state.registry.shared_storage(),
                Arc::<str>::from(&*state.auth_runtime.origin),
            ),
            tokens::refuse_paused,
        ))
        .layer(from_fn(protobuf_errors))
        .layer(from_fn(crate::server::api::private_answers))
        .layer(from_fn_with_state(
            (state.clone(), default_token),
            default_caller,
        ))
        .with_state(state)
}

/// Lets `time` pass at once for all that waits by tokio's clock, such as most limits of the server.
/// Needs a runtime of one thread.
pub(crate) async fn pass(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

/// Does `work`, which waits for a limit of the server: a second passes ([`pass`]) in a twentieth of
/// one.
pub(crate) async fn hurried<T>(work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    loop {
        match tokio::time::timeout(Duration::from_millis(50), &mut work).await {
            Ok(done) => return done,
            Err(_) => pass(Duration::from_secs(1)).await,
        }
    }
}

/// A response of the test API.
pub(crate) struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Reply {
    /// The JSON body, or `null` for an empty one.
    pub fn json(&self) -> Value {
        if self.body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&self.body).unwrap()
        }
    }

    /// The body, once the status is checked to be `status`.
    #[track_caller]
    pub fn expect(self, status: StatusCode) -> Bytes {
        assert_eq!(self.status, status, "{:?}", self.body);
        self.body
    }

    /// Checks the status and the code of a protocol error.
    #[track_caller]
    pub fn refused(self, status: StatusCode, code: &str) {
        let refused = (self.status, error_code(&self.headers));
        assert_eq!(refused, (status, code), "{:?}", self.body);
    }
}

/// The status and the body of a reply.
pub(crate) trait Answer<T>: Sized {
    /// The body, once the status is checked to be `status`.
    fn expect(self, status: StatusCode) -> T;

    /// The body of an error, once its status and code are checked.
    fn refused(self, status: StatusCode, code: &str) -> T
    where
        T: ErrorBody;

    #[track_caller]
    fn ok(self) -> T {
        self.expect(StatusCode::OK)
    }
}

impl<T: Debug> Answer<T> for (StatusCode, T) {
    #[track_caller]
    fn expect(self, status: StatusCode) -> T {
        assert_eq!(self.0, status, "{:?}", self.1);
        self.1
    }

    #[track_caller]
    fn refused(self, status: StatusCode, code: &str) -> T
    where
        T: ErrorBody,
    {
        assert_eq!((self.0, self.1.code()), (status, code), "{:?}", self.1);
        self.1
    }
}

/// The outcome of a call of the server's own functions that must fail.
pub(crate) trait Refusal {
    /// The error, once its status and code are checked.
    fn refused(self, status: StatusCode, code: &str) -> ApiError;
}

impl<T> Refusal for Result<T, ApiError> {
    #[track_caller]
    fn refused(self, status: StatusCode, code: &str) -> ApiError {
        let Err(error) = self else {
            panic!("it worked, instead of {code}");
        };
        assert_eq!((error.status, error.code), (status, code), "{error:?}");
        error
    }
}

pub(crate) trait ErrorBody {
    fn code(&self) -> &str;
}

impl ErrorBody for Value {
    fn code(&self) -> &str {
        self["code"].as_str().unwrap_or_default()
    }
}

impl ErrorBody for pb::Error {
    fn code(&self) -> &str {
        &self.code
    }
}

pub(crate) async fn body_bytes(response: Response) -> Bytes {
    let mut chunks = response.into_body().into_data_stream();
    let mut read = Vec::new();
    // Not collected, as the body of a visitor goes on only when the first pieces are dropped.
    while let Some(chunk) = futures::StreamExt::next(&mut chunks).await {
        read.extend_from_slice(&chunk.unwrap());
    }
    read.into()
}

/// Sends a request with `headers` (name, value) to `app`.
pub(crate) async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> Reply {
    let mut request = treat::axum::http::Request::builder()
        .method(method)
        .uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(body.into()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    Reply {
        status,
        headers,
        body: body_bytes(response).await,
    }
}

/// Sends a request with the `Authorization` header `authorization`, or without credentials
/// (`None`).
pub(crate) async fn send_as(
    app: &Router,
    method: &str,
    uri: &str,
    authorization: Option<&str>,
    body: impl Into<Body>,
) -> Reply {
    let header = match authorization {
        Some(value) => (header::AUTHORIZATION.as_str(), value),
        None => (ANONYMOUS, "1"),
    };
    send(app, method, uri, &[header], body).await
}

/// The `shelter-error-code` header of a protocol error response, or `""`.
pub(crate) fn error_code(headers: &HeaderMap) -> &str {
    headers
        .get("shelter-error-code")
        .map_or("", |code| code.to_str().unwrap())
}

/// Sends a request as the default caller, and follows a (relative) redirect with a `GET`, like
/// HTTP clients do.
pub(crate) async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: impl Into<Body>,
) -> (StatusCode, Bytes) {
    let reply = send(app, method, uri, &[], body).await;
    if reply.status == StatusCode::SEE_OTHER {
        let location = reply.headers[header::LOCATION].to_str().unwrap();
        let base = &uri[..uri.rfind('/').unwrap() + 1];
        return Box::pin(call(
            app,
            "GET",
            &format!("{base}{location}"),
            Body::empty(),
        ))
        .await;
    }
    (reply.status, reply.body)
}

/// Sends a request and decodes the protobuf error it must fail with.
pub(crate) async fn call_err(
    app: &Router,
    method: &str,
    uri: &str,
    body: impl Into<Body>,
) -> (StatusCode, pb::Error) {
    let reply = send(app, method, uri, &[], body).await;
    assert!(!reply.status.is_success(), "{uri} unexpectedly succeeded");
    assert_eq!(
        reply.headers[header::CONTENT_TYPE],
        "application/x-protobuf",
        "{uri}"
    );
    let error = pb::Error::decode(reply.body.clone()).unwrap();
    assert_eq!(error.code, error_code(&reply.headers));
    (reply.status, error)
}

/// The `code` of a JSON error body.
pub(crate) fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap()
}

/// The protocol URI of the project at `path`.
pub(crate) fn project_uri(path: &str) -> String {
    format!("{PROTOCOL_PROJECTS}{path}")
}

pub(crate) async fn create_project(app: &Router, path: &str) -> pb::ProjectInfo {
    create_project_with(app, path, pb::CreateProjectRequest::default()).await
}

/// Creates the project at `path` with `request` in the Git object format.
pub(crate) async fn create_project_with(
    app: &Router,
    path: &str,
    request: pb::CreateProjectRequest,
) -> pb::ProjectInfo {
    let request = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        ..request
    };
    let (status, body) = call(app, "POST", &project_uri(path), request.encode_to_vec()).await;
    assert_eq!(status, StatusCode::CREATED, "{body:?}");
    pb::ProjectInfo::decode(body).unwrap()
}

/// Deletes the project at `path` with its subprojects now, as the janitor of
/// [`crate::server::settings_deletion`] does once their deletion is due.
pub(crate) async fn delete_project(state: &AppState, path: &str) {
    let path = ProjectPath::parse(path).unwrap();
    let storage = state.registry.storage();
    let config = storage.project(&path).await.unwrap().unwrap();
    let id = ProjectId::from_bytes(&config.project_id).unwrap();
    let now = now_millis();
    storage.cancel_deletion(id).await.unwrap();
    storage.schedule_deletion(id, now, None).await.unwrap();
    let deleted = crate::server::projects::delete_due(state, id, now)
        .await
        .unwrap();
    assert_eq!(deleted[0], (id, path));
}

/// The storage ID of a created project.
pub(crate) fn storage_id(info: &pb::ProjectInfo) -> ProjectId {
    ProjectId::from_bytes(&info.project_id).unwrap()
}

/// A successful protocol `GET` of `endpoint` of the project at `path`.
pub(crate) async fn get(app: &Router, path: &str, endpoint: &str) -> Bytes {
    let uri = format!("{}/{endpoint}", project_uri(path));
    let (status, body) = call(app, "GET", &uri, Body::empty()).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    body
}

pub(crate) async fn view(app: &Router, path: &str) -> pb::View {
    pb::View::decode(get(app, path, "view").await).unwrap()
}

/// The update of the bookmark or tag `name` from `expected` to `new` (`None`: absent).
pub(crate) fn update(name: &str, expected: Option<&Bytes>, new: Option<&Bytes>) -> pb::RefUpdate {
    pb::RefUpdate {
        name: name.into(),
        expected: expected.map(|id| pb::RefTarget::normal(id.clone())),
        new_target: new.map(|id| pb::RefTarget::normal(id.clone())),
        force: false,
    }
}

/// The forced move of the bookmark or tag `name` to `new`, wherever it was.
pub(crate) fn force(name: &str, new: &Bytes) -> pb::RefUpdate {
    pb::RefUpdate {
        force: true,
        ..update(name, None, Some(new))
    }
}

/// A push by the default caller to the project at `path`; it must get a response.
pub(crate) async fn push(app: &Router, path: &str, request: pb::PushRequest) -> pb::PushResponse {
    let uri = format!("{}/push", project_uri(path));
    let (status, body) = call(app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    pb::PushResponse::decode(body).unwrap()
}

/// Pushes `pack` inline with the bookmark updates `bookmarks`; the push must be accepted.
pub(crate) async fn push_pack(
    app: &Router,
    path: &str,
    pack: Bytes,
    bookmarks: Vec<pb::RefUpdate>,
) -> pb::PushResponse {
    let response = push(app, path, push_request(pack, bookmarks)).await;
    assert!(response.accepted, "{response:?}");
    response
}

/// Creates the bookmark `main` on `commit`, with the `pack` that it needs.
async fn push_main(app: &Router, path: &str, pack: Bytes, commit: &Bytes) -> pb::PushResponse {
    push_pack(app, path, pack, vec![update("main", None, Some(commit))]).await
}

pub(crate) fn push_request(pack: Bytes, bookmarks: Vec<pb::RefUpdate>) -> pb::PushRequest {
    pb::PushRequest {
        pack,
        bookmarks,
        client: "test".into(),
        ..Default::default()
    }
}

/// A publish of the update of one ref by the server, with nothing else in it.
pub(crate) fn server_publish(kind: pb::RefKind, change: pb::RefUpdate) -> Publish<'static> {
    static CONTEXT: LazyLock<PushContext> = LazyLock::new(PushContext::default);
    Publish {
        packs: Vec::new(),
        pack: Bytes::new(),
        updates: vec![(kind, change)],
        pins: Vec::new(),
        description: String::new(),
        client: "test".into(),
        context: &CONTEXT,
        authority: Authority::Server,
    }
}

/// A REST request by `caller` for `resource` (percent-encoded segments) of the project at
/// `path`, with the query `query`.
pub(crate) async fn rest(
    app: &Router,
    caller: &TestUser,
    method: &str,
    path: &str,
    resource: &str,
    query: &[(&str, &str)],
    body: Option<Value>,
) -> Reply {
    let mut uri = format!("{REST_PROJECTS}{path}/{resource}");
    for (index, (key, value)) in query.iter().enumerate() {
        let separator = if index == 0 { '?' } else { '&' };
        let value = utf8_percent_encode(value, NON_ALPHANUMERIC);
        uri.push_str(&format!("{separator}{key}={value}"));
    }
    let body = body.map(|body| body.to_string()).unwrap_or_default();
    send_as(app, method, &uri, Some(&caller.bearer()), body).await
}

/// Decodes a fetch response into its header and the frames' (kind, id).
pub(crate) fn parse_fetch(body: &[u8]) -> (pb::FetchResponseHeader, Vec<(ObjectKind, Bytes)>) {
    let mut buf = body;
    let header = pb::FetchResponseHeader::decode_length_delimited(&mut buf).unwrap();
    let mut reader = PackReader::new(buf).unwrap();
    let mut objects = Vec::new();
    while let Some(located) = reader.next_frame().unwrap() {
        objects.push((located.frame.kind, Bytes::copy_from_slice(located.frame.id)));
    }
    (header, objects)
}

pub(crate) fn commit_count(objects: &[(ObjectKind, Bytes)]) -> usize {
    objects
        .iter()
        .filter(|(kind, _)| *kind == ObjectKind::Commit)
        .count()
}

/// `len` pseudo-random bytes from `seed` (xorshift), which do not compress.
pub(crate) fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}
