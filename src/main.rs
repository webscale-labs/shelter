use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use clap::Args;
use clap::Parser;
use clap::Subcommand;
use sea_orm::DatabaseConnection;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::server::api;
use crate::server::auth::{self, AuthConfig, AuthRuntime, GitHubEndpoints, ShelterUsers};
use crate::server::ci_options::{self, CgroupChoice, CiOptions};
use crate::server::db;
use crate::server::disconnects::Disconnects;
use crate::server::project::Limits;
use crate::server::project::Registry;
use crate::server::projects;
use crate::server::storage::Blobs;
use crate::server::storage::Storage;

treat::modules!();

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct AppState {
    pub registry: Arc<Registry>,
    pub db: DatabaseConnection,
    pub(crate) work_item_search: server::work_item_search::WorkItemSearch,
    pub(crate) ci: Option<Arc<server::ci::Runner>>,
    pub(crate) runner_hub: server::ci_runner_api::CiRunnerHub,
    pub(crate) debug_hub: server::ci_debug::DebugHub,
    /// The project binary caches' signing key and metadata.
    pub(crate) nix_cache: Arc<server::nix_cache::Cache>,
    /// Signs the commits the server writes for users.
    pub(crate) signer: Arc<server::server_signing::ServerSigner>,
    /// Master encryption key (`secrets.key`) for per-project secrets and SSH CA keys.
    pub(crate) secrets: Arc<server::secrets::SecretVault>,
    /// Server data directory (`--data` / `SHELTER_DATA`), used for files beside the database.
    pub(crate) data_dir: PathBuf,
    /// The advisories that CVE reports scan closures with.
    pub(crate) vuln_db: Arc<server::vuln_db::VulnStore>,
    pub auth: treat_auth::Auth<ShelterUsers>,
    pub auth_runtime: AuthRuntime,
    /// The live stamps of the projects' proposal and issue pages.
    pub live: server::live::Live,
}

#[treat::treat(AppState)]
pub struct App;

/// Hosts jj projects over the Shelter protocol. Without a subcommand,
/// serves the projects in the store.
#[derive(Parser, Debug)]
#[command(
    name = "shelter-server",
    version,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Directory of the server's SQLite database (`shelter.db`) and, without
    /// `--s3-bucket`, of the pack files and clone snapshots (`assets/`).
    #[arg(
        long,
        global = true,
        env = "SHELTER_DATA",
        default_value = "./shelter-data"
    )]
    data: PathBuf,

    #[command(flatten)]
    s3: S3Args,

    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    serve: ServeArgs,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Rewrites a project so it only contains objects reachable from its
    /// bookmarks, tags, proposal refs and pinned commits.
    Prune(server::prune::PruneArgs),
    /// Releases commits pinned for proposal history, so the next prune can
    /// remove them (e.g. a secret pushed by mistake).
    Unpin(server::prune::UnpinArgs),
    /// Creates, lists, and revokes a user's API tokens (bearer tokens for `shl`).
    Token(server::tokens::TokenArgs),
    /// Lists, replaces, and revokes the key this server signs commits with.
    SigningKey(server::server_signing::SigningKeyArgs),
    /// Clears what a project's trunk CI jobs built and saved for its later jobs, for example after
    /// a bad trunk commit. The server may keep running.
    ClearBuildCache(ci_options::ClearBuildCacheArgs),
    /// Registers, lists, pauses, and revokes remote CI runners (`shelter-runner`).
    Runner(server::ci_runners::RunnerArgs),
}

/// Keeps pack files and clone snapshots in an S3 bucket instead of the data
/// directory. The database stays in the data directory.
#[derive(Args, Debug)]
struct S3Args {
    /// Bucket of an S3-compatible server; it belongs to this server alone.
    #[arg(
        long,
        global = true,
        env = "SHELTER_S3_BUCKET",
        requires = "s3_endpoint"
    )]
    s3_bucket: Option<String>,

    /// `http(s)://` URL of the S3 server. Requests use path-style URLs.
    #[arg(long, global = true, env = "SHELTER_S3_ENDPOINT")]
    s3_endpoint: Option<String>,

    #[arg(
        long,
        global = true,
        env = "SHELTER_S3_REGION",
        default_value = "us-east-1"
    )]
    s3_region: String,

    #[arg(long, global = true, env = "AWS_ACCESS_KEY_ID", hide_env_values = true)]
    s3_access_key: Option<String>,

    #[arg(
        long,
        global = true,
        env = "AWS_SECRET_ACCESS_KEY",
        hide_env_values = true
    )]
    s3_secret_key: Option<String>,
}

impl Cli {
    /// Opens the storage. With `collect`, the asset service removes unreferenced Assets.
    async fn storage(&self, collect: bool) -> anyhow::Result<Arc<Storage>> {
        let blobs = match (&self.s3.s3_bucket, &self.s3.s3_endpoint) {
            (Some(bucket), Some(endpoint)) => Blobs::S3 {
                endpoint: endpoint.clone(),
                bucket: bucket.clone(),
                region: self.s3.s3_region.clone(),
                access_key: self
                    .s3
                    .s3_access_key
                    .clone()
                    .context("--s3-bucket needs AWS_ACCESS_KEY_ID")?,
                secret_key: self
                    .s3
                    .s3_secret_key
                    .clone()
                    .context("--s3-bucket needs AWS_SECRET_ACCESS_KEY")?,
            },
            _ => Blobs::Directory(self.data.join("assets")),
        };
        Ok(Arc::new(
            Storage::open(&self.data.join("shelter.db"), blobs, collect).await?,
        ))
    }
}

#[derive(Args, Debug)]
struct ServeArgs {
    /// Address to listen on. `treat dev` replaces it with the address of its session.
    #[arg(long, env = "SHELTER_LISTEN", default_value = "127.0.0.1:7070")]
    listen: SocketAddr,

    /// Largest accepted pack upload, in MiB.
    #[arg(long, env = "SHELTER_MAX_PACK_MIB", default_value_t = 1024)]
    max_pack_mib: u64,

    /// Largest pack accepted inline in a push request, in MiB.
    #[arg(long, env = "SHELTER_MAX_INLINE_PACK_MIB", default_value_t = 8)]
    max_inline_pack_mib: u64,

    /// Cache full-clone responses up to this size, in MiB (0 disables).
    /// Repeated clones of an unchanged project then cost one sequential
    /// read, however many clients (CI, mirrors, crawlers) ask.
    #[arg(long, env = "SHELTER_CLONE_CACHE_MIB", default_value_t = 256)]
    clone_cache_mib: u64,

    /// Unload projects from memory after this many seconds without use.
    #[arg(long, env = "SHELTER_PROJECT_IDLE_SECS", default_value_t = 600)]
    project_idle_secs: u64,

    /// Merge small packs once a project has more than this many.
    #[arg(long, env = "SHELTER_COMPACT_MIN_PACKS", default_value_t = 32)]
    compact_min_packs: usize,

    /// Memory budget for object caches, shared by all projects, in MiB.
    /// Total memory use is roughly this plus the per-project indexes.
    #[arg(long, env = "SHELTER_CACHE_MIB", default_value_t = 512)]
    cache_mib: usize,

    /// Absolute path to the trusted playpen-vmm executable.
    #[arg(long, env = "SHELTER_CI_VMM", requires = "ci_image")]
    ci_vmm: Option<PathBuf>,

    /// Playpen image directory containing Nix and ROM.
    #[arg(long, env = "SHELTER_CI_IMAGE", requires = "ci_vmm")]
    ci_image: Option<PathBuf>,

    #[command(flatten)]
    ci: CiOptions,

    #[command(flatten)]
    vuln_feed: server::vuln_feed::VulnFeedOptions,

    #[command(flatten)]
    auth: AuthArgs,
}

/// Authentication configuration for `treat-auth` and GitHub OAuth2.
#[derive(Args)]
struct AuthArgs {
    /// Public origin of the Shelter web server (used to build OAuth redirect URIs).
    #[arg(long, env = "SHELTER_ORIGIN", default_value = "http://127.0.0.1:7070")]
    origin: String,

    /// 64-character hex-encoded 32-byte master key for `treat-auth`.
    /// When omitted, a persistent key is created in `<data>/auth.key`.
    #[arg(long, env = "SHELTER_AUTH_KEY", hide_env_values = true)]
    auth_key: Option<String>,

    /// GitHub OAuth App client ID.
    #[arg(long, env = "GITHUB_CLIENT_ID")]
    github_client_id: Option<String>,

    /// GitHub OAuth App client secret.
    #[arg(long, env = "GITHUB_CLIENT_SECRET", hide_env_values = true)]
    github_client_secret: Option<String>,

    /// Comma-separated GitHub usernames granted initial server admin access.
    #[arg(long, env = "SHELTER_ADMIN_GITHUB_LOGINS", default_value = "")]
    admin_github_logins: String,
}

/// Leaves out the master key and the OAuth client secret.
impl std::fmt::Debug for AuthArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthArgs")
            .field("origin", &self.origin)
            .field("github_client_id", &self.github_client_id)
            .field("admin_github_logins", &self.admin_github_logins)
            .finish_non_exhaustive()
    }
}

fn load_or_create_auth_key(data_dir: &Path, explicit: Option<&str>) -> anyhow::Result<Vec<u8>> {
    if let Some(hex_key) = auth::non_blank(explicit) {
        let bytes = hex::decode(hex_key)
            .context("SHELTER_AUTH_KEY must be valid hexadecimal (64 hex chars / 32 bytes)")?;
        anyhow::ensure!(
            bytes.len() == 32,
            "SHELTER_AUTH_KEY must be exactly 32 bytes (64 hex chars), got {} bytes",
            bytes.len()
        );
        return Ok(bytes);
    }

    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("failed to create {}", data_dir.display()))?;
    let key_path = data_dir.join("auth.key");
    let file = server::key_file::load_or_create(&key_path)?;
    if file.created {
        tracing::warn!(
            path = %key_path.display(),
            "SHELTER_AUTH_KEY not set; generated persistent auth key on disk"
        );
    }
    Ok(file.key.to_vec())
}

fn main() -> anyhow::Result<()> {
    if server::parse_worker::run_if_worker()? {
        return Ok(());
    }
    run()
}

#[tokio::main]
async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,tower_http=info,jj_lib=warn")),
        )
        .finish()
        .with(Disconnects)
        .init();
    let cli = Cli::parse();
    if let Some(Command::SigningKey(_) | Command::ClearBuildCache(_)) = &cli.command {
        // Opening the storage would create an empty one, and the keys and caches of that say
        // nothing about the server's.
        anyhow::ensure!(
            cli.data.join("shelter.db").is_file(),
            "{} is not the data directory of a server; name it with --data or SHELTER_DATA",
            std::path::absolute(&cli.data)?.display()
        );
    }
    // Only the serving process removes unreferenced Assets.
    let storage = cli.storage(cli.command.is_none()).await?;
    match cli.command {
        None => serve(storage, &cli.data, cli.serve).await,
        Some(Command::Prune(args)) => server::prune::run(storage, args).await,
        Some(Command::Unpin(args)) => server::prune::run_unpin(storage, args).await,
        Some(Command::Token(args)) => server::tokens::run(storage, args).await,
        Some(Command::SigningKey(args)) => {
            server::server_signing::run(storage, &cli.data, args).await
        }
        Some(Command::ClearBuildCache(args)) => {
            ci_options::run_clear_build_cache(storage, &cli.data, args).await
        }
        Some(Command::Runner(args)) => server::ci_runners::run_cli(storage, args).await,
    }
}

async fn serve(storage: Arc<Storage>, data_dir: &Path, args: ServeArgs) -> anyhow::Result<()> {
    let vuln_feeds = args.vuln_feed.feeds()?;
    let limits = Limits {
        max_pack_size: args.max_pack_mib << 20,
        max_inline_pack_size: args.max_inline_pack_mib << 20,
        clone_cache_max: args.clone_cache_mib << 20,
        cache_bytes: args.cache_mib << 20,
        compact_min_packs: args.compact_min_packs,
        ..Limits::default()
    };
    let registry = Arc::new(Registry::new(storage.clone(), limits));
    registry.spawn_janitor(Duration::from_secs(args.project_idle_secs));
    let db = db::connect_sqlite(storage.pool().clone());
    db::sync_schema(&db).await?;
    let work_item_search = server::work_item_search::WorkItemSearch::open(storage.pool()).await?;
    let ci = args
        .ci_vmm
        .as_deref()
        .zip(args.ci_image.as_deref())
        .map(|(vmm, image)| {
            server::ci::Runner::open(vmm, image, &ci_options::state_dir(data_dir), &args.ci)
        })
        .transpose()?;
    if ci.is_some() && args.ci.ci_cgroup == CgroupChoice::Off {
        tracing::warn!(
            "CI virtual machines run without cgroup limits, so when memory runs out the kernel may \
             kill the server instead of a virtual machine; set --ci-cgroup (docs/operations.md)"
        );
    }
    server::ci::mark_interrupted(&db).await?;
    server::ci_bisect::mark_interrupted(&db).await?;
    treat_auth::Auth::<ShelterUsers>::migrate(storage.pool()).await?;

    let AuthArgs {
        origin,
        auth_key,
        github_client_id,
        github_client_secret,
        admin_github_logins,
    } = args.auth;
    let auth_config = AuthConfig {
        origin,
        auth_key: load_or_create_auth_key(data_dir, auth_key.as_deref())?,
        github_client_id,
        github_client_secret,
        admin_github_logins: auth::parse_github_logins(&admin_github_logins),
        github_endpoints: GitHubEndpoints::from_env(),
    };
    let (auth_service, auth_runtime) =
        auth::build_auth(db.clone(), storage.pool().clone(), auth_config)
            .context("failed to build treat-auth service")?;
    if !auth_runtime.github_enabled {
        tracing::warn!("GITHUB_CLIENT_ID is not set; GitHub OAuth sign-in is disabled");
    }

    let nix_cache = Arc::new(server::nix_cache::Cache::new(data_dir));
    let signer = Arc::new(
        server::server_signing::ServerSigner::open(data_dir, &db)
            .await
            .context("failed to open the commit signing key")?,
    );
    let secrets = Arc::new(
        server::secrets::SecretVault::open(data_dir, &db)
            .await
            .context("failed to open the project secrets key")?,
    );
    let state = AppState {
        registry,
        db,
        work_item_search,
        ci,
        runner_hub: server::ci_runner_api::CiRunnerHub::new(),
        debug_hub: server::ci_debug::DebugHub::new(args.ci.debug.clone()),
        nix_cache,
        signer,
        secrets,
        data_dir: data_dir.to_path_buf(),
        vuln_db: server::vuln_db::VulnStore::new(data_dir),
        auth: auth_service,
        auth_runtime,
        live: server::live::Live::new(),
    };
    projects::reconcile(&state).await?;
    server::releases::correct_pins(&state)
        .await
        .context("failed to correct the packages of older releases")?;
    server::proposals::indexer::reconcile(&state).await?;
    if let Err(error) = server::project_data::sweep(&state).await {
        tracing::warn!("could not look for the files of deleted projects: {error:#}");
    }
    server::ci_automation::spawn(&state);
    server::ci_effects::spawn_local_pool(state.clone());
    server::ci_schedules::spawn_scheduler(state.clone());
    server::ci_scratch::spawn_expiry_janitor(state.clone());
    server::ci_debug::spawn_janitor(state.clone());
    server::ci_runner_api::spawn_lease_reaper(state.clone());
    server::ci_repro::spawn_janitor(state.clone());
    server::settings_deletion::spawn_due_janitor(state.clone());
    server::lock_update::spawn_scheduler(state.clone());
    server::proposals::pins::spawn_updater(state.clone());
    server::nix_ecosystem::spawn_backfill(state.clone());
    if let Some(feeds) = vuln_feeds {
        server::vuln_feed::spawn_daily_refresh(state.vuln_db.clone(), feeds);
    }

    // `npm run` builds the artifact and exports its path and fingerprint.
    let path = std::env::var("TREAT_TEST_BUN_ARTIFACT")
        .context("TREAT_TEST_BUN_ARTIFACT is not set; start the server through `npm run`")?;
    let fingerprint = std::env::var("TREAT_TEST_BUN_BUILD_FINGERPRINT")
        .context("TREAT_TEST_BUN_BUILD_FINGERPRINT is not set")?
        .parse()?;
    // SAFETY: setup copies the trusted checkout's published artifact and its fingerprint.
    let artifact = unsafe { treat::Artifact::load(Path::new(&path), fingerprint) }?;
    let auth = state.auth.clone();
    let live = state.live.clone();
    let page_state = state.clone();
    let tracker = treat::Tracker::new(auth.clone());
    // A fresh key per start: one process, and a restart already drops every older grant.
    let mut reactive_key = [0u8; 32];
    getrandom::fill(&mut reactive_key)
        .map_err(|err| anyhow::anyhow!("random reactive key failed: {err}"))?;
    let reactive = treat::reactive::ReactiveService::builder()
        .tracker(&tracker)
        .key(reactive_key)
        .build()?;
    let (router, app) = App::builder(state)
        .artifact(artifact)
        .tracker(&tracker)
        .reactive(&reactive)
        .workers(NonZeroUsize::MIN)
        .assets(storage.assets())
        .start()
        .await?;
    live.set_cache(app.cache());
    let router = router
        .layer(treat::axum::middleware::from_fn_with_state(
            page_state,
            server::page_cache::serve,
        ))
        .layer(auth.layer(&app))
        .layer(treat::axum::middleware::from_fn(
            server::page_cache::hint_account,
        ))
        .layer(treat::axum::middleware::from_fn(api::protobuf_errors))
        .layer(treat::axum::middleware::from_fn(api::private_answers))
        .layer(treat::axum::middleware::from_fn(deny_framing))
        .layer(TraceLayer::new_for_http());
    let listener = treat::bind(args.listen)
        .await
        .with_context(|| format!("failed to listen on {}", args.listen))?;
    tracing::info!(
        "shelter-server listening on http://{} (store: {})",
        listener.local_addr()?,
        storage.description()
    );
    treat::serve(listener, router, app).await?;
    Ok(())
}

/// Keeps other sites from framing Shelter's pages (`X-Frame-Options: SAMEORIGIN`), so no page can
/// trick a signed-in user into a click such as approving a CLI sign-in on `/device`. A response
/// that sets its own value keeps it.
async fn deny_framing(
    request: treat::axum::extract::Request,
    next: treat::axum::middleware::Next,
) -> treat::axum::response::Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .entry(treat::axum::http::header::X_FRAME_OPTIONS)
        .or_insert(treat::axum::http::HeaderValue::from_static("SAMEORIGIN"));
    response
}
