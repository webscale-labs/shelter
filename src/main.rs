use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context as _;
use clap::Args;
use clap::Parser;
use clap::Subcommand;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;
use treat::identity::System;
use treat::live::LiveService;

use crate::server::api;
use crate::server::git_http;
use crate::server::project::Limits;
use crate::server::project::Registry;
use crate::server::projects;
use crate::server::storage::Blobs;
use crate::server::storage::Storage;

treat::modules!();

#[cfg(test)]
mod tests;

/// The state of the server: the projects of its store and the live table that mirrors them.
#[derive(Clone)]
pub struct AppState {
    pub registry: Arc<Registry>,
    pub live: LiveService,
    /// The system actor that writes the live table, kept by the setup of the live service.
    pub system: Arc<OnceLock<System>>,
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
    /// bookmarks and tags.
    Prune(server::prune::PruneArgs),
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
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,tower_http=info")),
        )
        .init();
    let cli = Cli::parse();
    // Only the serving process removes unreferenced Assets.
    let storage = cli.storage(cli.command.is_none()).await?;
    match cli.command {
        None => serve(storage, cli.serve).await,
        Some(Command::Prune(args)) => server::prune::run(storage, args).await,
    }
}

async fn serve(storage: Arc<Storage>, args: ServeArgs) -> anyhow::Result<()> {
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
    let live = projects::live_service(&storage)?;
    let state = AppState {
        registry,
        live: live.clone(),
        system: Arc::default(),
    };
    live.migrate(&state).await?;

    // Before Treat's release packaging, the local launcher supplies the verified artifact.
    let path = std::env::var("TREAT_TEST_BUN_ARTIFACT")
        .context("TREAT_TEST_BUN_ARTIFACT is not set; start the server through `npm run`")?;
    let fingerprint = std::env::var("TREAT_TEST_BUN_BUILD_FINGERPRINT")
        .context("TREAT_TEST_BUN_BUILD_FINGERPRINT is not set")?
        .parse()?;
    // SAFETY: setup copies the trusted checkout's published artifact and its fingerprint.
    let artifact = unsafe { treat::Artifact::load(Path::new(&path), fingerprint) }?;
    let registry = state.registry.clone();
    let (router, app) = App::builder(state)
        .artifact(artifact)
        .workers(NonZeroUsize::MIN)
        .assets(storage.assets())
        .live(&live)
        .start()
        .await?;
    let router = router
        .layer(treat::axum::middleware::from_fn_with_state(
            registry,
            git_http::middleware,
        ))
        .layer(treat::axum::middleware::from_fn(api::protobuf_errors))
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
