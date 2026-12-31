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
use crate::server::app_data::Disks;
use crate::server::auth::{self, AuthConfig, AuthRuntime, GitHubEndpoints, ShelterUsers};
use crate::server::background::{Background, Signals};
use crate::server::ci_options::{self, CiOptions};
use crate::server::database_backups::DatabaseBackups;
use crate::server::db;
use crate::server::disconnects::Disconnects;
use crate::server::project::Limits;
use crate::server::projects;
use crate::server::registry::Registry;
use crate::server::site_apps::{AppArgs, Apps, MicroVms};
use crate::server::site_listener::{self, SiteArgs};
use crate::server::storage::Blobs;
use crate::server::storage::Storage;
use crate::server::vuln_feed::Feeds;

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
    /// The loops and jobs of this process, and the signal that ends them.
    pub(crate) background: Background,
    /// The advisories that CVE reports scan closures with.
    pub(crate) vuln_db: Arc<server::vuln_db::VulnStore>,
    pub auth: treat_auth::Auth<ShelterUsers>,
    pub auth_runtime: AuthRuntime,
    /// The live stamps of the projects' proposal and issue pages.
    pub live: server::live::Live,
    /// The domains of the hosted sites. `None` if this server hosts none.
    pub(crate) hosting: Option<site_listener::Domains>,
    /// `None` if this server runs no apps.
    pub(crate) apps: Option<Apps>,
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
    /// Lists and bans accounts, and says who is a server admin.
    User(server::accounts::UserArgs),
    /// Lists, replaces, and revokes the key this server signs commits with.
    SigningKey(server::server_signing::SigningKeyArgs),
    /// Clears what a project's trunk CI jobs built and saved for its later jobs, for example after
    /// a bad trunk commit. The server may keep running.
    ClearBuildCache(ci_options::ClearBuildCacheArgs),
    /// Ties the stored files to this database, after `serve` refused to start because they belong to
    /// another one. A day later, the server deletes every file that this database doesn't list.
    AdoptStore,
    /// Works on the stored data of apps while the server doesn't run.
    AppData(server::app_backups::AppDataArgs),
    /// Lists the backups of the database, and fails if there is no recent one that works.
    Backups(server::database_backups::BackupsArgs),
    /// Gets the server back from the newest backup of its database that works. It needs the options of the
    /// server for its store, and a data directory with `secrets.key`.
    Restore(server::restore::RestoreArgs),
    /// Makes a new `secrets.key` after the old one is lost for good.
    ResetSecrets(server::secrets::ResetSecretsArgs),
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
    fn database(&self) -> PathBuf {
        self.data.join("shelter.db")
    }

    fn blobs(&self) -> anyhow::Result<Blobs> {
        Ok(match (&self.s3.s3_bucket, &self.s3.s3_endpoint) {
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
        })
    }

    /// Opens the storage. With `collect`, the asset service removes unreferenced Assets.
    async fn storage(&self, collect: bool) -> anyhow::Result<Arc<Storage>> {
        let storage = Storage::open(&self.database(), self.blobs()?, collect).await?;
        Ok(Arc::new(storage))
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

    /// Most that one user may have uploaded and not published with a push, in GiB. The server
    /// drops it after 24 hours.
    #[arg(long, env = "SHELTER_UPLOAD_QUOTA_GIB", default_value_t = 128)]
    upload_quota_gib: u64,

    /// Most memory that the commits and the object list of one project may take, in MiB, by the
    /// server's estimate: about 1.5 KiB for a commit, twice its text, and 0.4 KiB for an object. The
    /// same for those of a push. All projects and pushes together take up to four times as much.
    /// The default is a fifth of the memory that the caches leave, at least 64.
    #[arg(long, env = "SHELTER_MAX_INDEX_MIB", value_parser = clap::value_parser!(u64).range(1..=1 << 20))]
    max_index_mib: Option<u64>,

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

    /// Minutes between two backups of the database, which go into the store. With 0, there are no
    /// new ones, and the old ones go after 7 days.
    #[arg(long, env = "SHELTER_DATABASE_BACKUP_MINUTES", default_value_t = 60,
          value_parser = clap::value_parser!(u32).range(0..=24 * 60))]
    database_backup_minutes: u32,

    /// Seconds that the server may take to stop after SIGINT or SIGTERM. It first waits for its
    /// effects, then up to 20 seconds for requests and builds. What takes longer is cut off: a build
    /// runs again after the start, an effect ends with an error.
    #[arg(long, env = "SHELTER_SHUTDOWN_SECS", default_value_t = 30)]
    shutdown_secs: u64,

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

    #[command(flatten)]
    sites: SiteArgs,

    #[command(flatten)]
    apps: AppArgs,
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

    /// Comma-separated GitHub usernames. The first account that signs in with each becomes a
    /// server admin.
    #[arg(long, env = "SHELTER_ADMIN_GITHUB_LOGINS", default_value = "")]
    admin_github_logins: String,

    /// Comma-separated addresses and networks of the reverse proxies in front of this server.
    /// Their `X-Forwarded-For` names the client whose failed sign-ins count.
    #[arg(
        long,
        env = "SHELTER_TRUSTED_PROXIES",
        value_delimiter = ',',
        default_value = "127.0.0.0/8,::1"
    )]
    trusted_proxies: Vec<String>,
}

/// Leaves out the master key and the OAuth client secret.
impl std::fmt::Debug for AuthArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthArgs")
            .field("origin", &self.origin)
            .field("github_client_id", &self.github_client_id)
            .field("admin_github_logins", &self.admin_github_logins)
            .field("trusted_proxies", &self.trusted_proxies)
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

/// How long the threads of a stopped process may take to end what they do, such as a write to disk.
const THREADS_END: Duration = Duration::from_secs(2);

fn main() -> anyhow::Result<()> {
    if server::parse_worker::run_if_worker()? {
        return Ok(());
    }
    let runtime = tokio::runtime::Runtime::new()?;
    let ended = runtime.block_on(run());
    // Dropping the runtime would wait for a thread that hangs.
    runtime.shutdown_timeout(THREADS_END);
    ended
}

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
    if let Some(Command::Restore(args)) = &cli.command {
        return server::restore::run(&cli.database(), &cli.blobs()?, args).await;
    }
    if cli.command.is_some() {
        // Opening the storage would create an empty one, which is not the server's.
        anyhow::ensure!(
            cli.database().is_file(),
            "{} is not the data directory of a server; name it with --data or SHELTER_DATA",
            std::path::absolute(&cli.data)?.display()
        );
    }
    if let Some(Command::AdoptStore) = cli.command {
        Storage::adopt(&cli.database(), cli.blobs()?).await?;
        println!(
            "The stored files belong to {} now. The server deletes those that it doesn't list, but not \
             within the first day. Another server that used them until now ends within a minute.",
            cli.database().display()
        );
        return Ok(());
    }
    // Held until the process ends, and taken before anything below changes the data.
    let _lock = match cli.command {
        None => server::data_lock::take(&cli.data)?,
        Some(_) => None,
    };
    // Only the serving process removes unreferenced Assets.
    let storage = cli.storage(cli.command.is_none()).await?;
    let (database, blobs) = (cli.database(), cli.blobs()?);
    match cli.command {
        None => serve(storage, &cli.data, cli.serve).await,
        Some(Command::Prune(args)) => server::prune::run(storage, args).await,
        Some(Command::Unpin(args)) => server::prune::run_unpin(storage, args).await,
        Some(Command::Token(args)) => server::tokens::run(storage, args).await,
        Some(Command::User(args)) => server::accounts::run(storage, args).await,
        Some(Command::SigningKey(args)) => {
            server::server_signing::run(storage, &cli.data, args).await
        }
        Some(Command::ClearBuildCache(args)) => {
            ci_options::run_clear_build_cache(storage, &cli.data, args).await
        }
        Some(Command::AppData(args)) => {
            server::app_backups::run(storage, &database, blobs, args).await
        }
        Some(Command::Backups(args)) => server::database_backups::run(storage, args).await,
        Some(Command::ResetSecrets(args)) => {
            server::secrets::run_reset(storage, &cli.data, args).await
        }
        Some(Command::Runner(args)) => server::ci_runners::run_cli(storage, args).await,
        Some(Command::AdoptStore | Command::Restore(_)) => {
            unreachable!("handled before the storage opens")
        }
    }
}

/// Files that the server may have open next to those of the hosted sites.
const OTHER_FILES: u64 = 1024;

/// Bytes of memory that this process may use: that of the machine, or less if its cgroup says so.
fn machine_memory() -> u64 {
    let read = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
    let machine = read(Path::new("/proc/meminfo"))
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|value| value.trim().strip_suffix(" kB")?.parse::<u64>().ok())
        .map_or(8 << 30, |kib| kib << 10);
    let groups = read(Path::new("/proc/self/cgroup"));
    let group = groups.lines().find_map(|line| line.strip_prefix("0::/"));
    let group = Path::new("/sys/fs/cgroup").join(group.unwrap_or_default());
    group
        .ancestors()
        .take_while(|dir| dir.starts_with("/sys/fs/cgroup"))
        .filter_map(|dir| read(&dir.join("memory.max")).trim().parse().ok())
        .fold(machine, u64::min)
}

async fn serve(storage: Arc<Storage>, data_dir: &Path, args: ServeArgs) -> anyhow::Result<()> {
    let files = shelter_effects::raise_file_limit();
    let vuln_feeds = args.vuln_feed.feeds()?;
    let app_places = args
        .apps
        .places(&args.ci.ci_cgroup, cfg!(debug_assertions))?;
    let shutdown = Duration::from_secs(args.shutdown_secs);
    // Before the repairs below: another server may have the port.
    let listener = treat::bind(args.listen)
        .await
        .with_context(|| format!("failed to listen on {}", args.listen))?;
    let mut trusted_proxies = args.auth.trusted_proxies;
    trusted_proxies.retain(|proxy| !proxy.trim().is_empty());
    let hosting = (args.sites.listen(&args.auth.origin, &trusted_proxies)).await?;
    let background = Background::default();
    let defaults = Limits::for_memory(machine_memory(), args.cache_mib << 20);
    let limits = Limits {
        max_pack_size: args.max_pack_mib << 20,
        max_inline_pack_size: args.max_inline_pack_mib << 20,
        upload_quota: args.upload_quota_gib << 30,
        max_index: match args.max_index_mib {
            Some(limit) => limit << 20,
            None => defaults.max_index,
        },
        clone_cache_max: args.clone_cache_mib << 20,
        compact_min_packs: args.compact_min_packs,
        ..defaults
    };
    let registry = Arc::new(Registry::new(storage.clone(), limits));
    let db = db::connect_sqlite(storage.pool().clone());
    db::sync_schema(&db).await?;
    let work_item_search = server::work_item_search::WorkItemSearch::open(storage.pool()).await?;
    let secrets = Arc::new(
        server::secrets::SecretVault::open(data_dir, &db)
            .await
            .context("failed to open the project secrets key")?,
    );
    let database_backups = DatabaseBackups::new(
        storage.clone(),
        secrets.clone(),
        args.database_backup_minutes,
    );
    // Before anything is deleted.
    database_backups.check_is_newest().await?;
    let ci = args
        .ci_vmm
        .as_deref()
        .zip(args.ci_image.as_deref())
        .map(|(vmm, image)| {
            server::ci::Runner::open(vmm, image, &ci_options::state_dir(data_dir), &args.ci)
        })
        .transpose()?;
    if ci.is_some() && args.ci.ci_cgroup == shelter_effects::Cgroups::Off {
        tracing::warn!(
            "CI virtual machines run without cgroup limits, so when memory runs out the kernel may \
             kill the server instead of a virtual machine; set --ci-cgroup (docs/operations.md)"
        );
    }
    let apps = match (app_places, &args.ci_vmm, &args.ci_image) {
        (Some(places), Some(vmm), Some(image)) => {
            let network = args.apps.apps_network;
            let memory = args.ci.memory_mib() + server::site_apps::memory_mib(places, network);
            let machine = machine_memory() >> 20;
            if memory > machine {
                tracing::warn!(
                    "the virtual machines of CI and apps, and the network of apps, may take {memory} MiB together, \
                     but there are only {machine} MiB; lower --ci-memory-mib, --ci-debug-sessions or \
                     --apps-memory-mib"
                );
            }
            let dir = ci_options::state_dir(data_dir);
            let cgroups = args.ci.ci_cgroup.clone();
            let disks = args.apps.apps_data_mib.map(|budget| {
                let (db, storage, vault) = (db.clone(), storage.clone(), secrets.clone());
                Disks::new(db, data_dir.to_owned(), storage, vault, budget)
            });
            let (storage, db, vault) = (storage.clone(), db.clone(), secrets.clone());
            let host = MicroVms::open(vmm, image, &dir, cgroups, storage, db, vault)?;
            let host = host.with_network(network);
            let system = server::ci_automation::local_system();
            let (places, host) = (places as usize, Arc::new(host));
            let apps = Apps::new(system, places, host, background.clone());
            let apps = apps.with_network(network);
            Some(match disks {
                Some(disks) => {
                    disks.warn_if_too_large().await;
                    apps.with_data(disks)
                }
                None => apps,
            })
        }
        _ => None,
    };
    if hosting.is_some() {
        let places = app_places.filter(|_| server::site_apps::has_network(apps.as_ref()));
        let outgoing = places.map_or(0, server::site_apps::network_files);
        let needed = site_listener::open_files(apps.is_some()) + outgoing + OTHER_FILES;
        if files < needed {
            tracing::warn!(
                "the server may have {files} files open, but its visitors can need {needed}; raise the \
                 limit, such as with LimitNOFILE= in a systemd unit (docs/operations.md)"
            );
        }
    }
    server::ci_automation::recover(&db).await?;
    server::sites::set_hosted(&db, hosting.is_some()).await?;
    server::ci_bisect::mark_interrupted(&db).await?;
    treat_auth::Auth::<ShelterUsers>::migrate(storage.pool()).await?;

    let AuthArgs {
        origin,
        auth_key,
        github_client_id,
        github_client_secret,
        admin_github_logins,
        ..
    } = args.auth;
    let auth_config = AuthConfig {
        origin,
        auth_key: load_or_create_auth_key(data_dir, auth_key.as_deref())?,
        github_client_id,
        github_client_secret,
        admin_github_logins: auth::parse_github_logins(&admin_github_logins),
        github_endpoints: GitHubEndpoints::from_env(),
        trusted_proxies,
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
        background: background.clone(),
        vuln_db: server::vuln_db::VulnStore::new(data_dir),
        auth: auth_service,
        auth_runtime,
        live: server::live::Live::new(),
        hosting: hosting.as_ref().map(|hosting| hosting.domains().clone()),
        apps,
    };
    projects::reconcile(&state).await?;
    server::proposals::indexer::reconcile(&state).await?;
    if let Err(error) = server::project_data::sweep(&state).await {
        tracing::warn!("could not look for the files of deleted projects: {error:#}");
    }

    if let Err(error) = server::app_data::remove_unfinished(&state.data_dir).await {
        tracing::warn!("could not delete unfinished disks of apps: {error:#}");
    }
    for removed in [
        server::database_backups::remove_unfinished(&state.data_dir).await,
        server::restore::remove_unfinished(&state.data_dir).await,
    ] {
        if let Err(error) = removed {
            tracing::warn!("could not delete unfinished copies of the database: {error:#}");
        }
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
    let page_state = state.clone();
    let origin = Arc::<str>::from(&*state.auth_runtime.origin);
    let tracker = treat::Tracker::new(server::accounts::Watched::new(&state));
    // A fresh key per start: one process, and a restart already drops every older grant.
    let mut reactive_key = [0u8; 32];
    getrandom::fill(&mut reactive_key)
        .map_err(|err| anyhow::anyhow!("random reactive key failed: {err}"))?;
    let reactive = treat::reactive::ReactiveService::builder()
        .tracker(&tracker)
        .key(reactive_key)
        .build()?;
    let (router, app) = App::builder(state.clone())
        .artifact(artifact)
        .tracker(&tracker)
        .reactive(&reactive)
        .workers(NonZeroUsize::MIN)
        .assets(storage.assets())
        .shutdown_wait(shutdown)
        .start()
        .await?;
    state.live.set_cache(app.cache());
    let router = router
        .layer(treat::axum::middleware::from_fn_with_state(
            page_state,
            server::page_cache::serve,
        ))
        .layer(auth.layer(&app))
        .layer(treat::axum::middleware::from_fn(
            server::page_cache::hint_account,
        ))
        .layer(treat::axum::middleware::from_fn_with_state(
            (storage.clone(), origin),
            server::tokens::refuse_paused,
        ))
        .layer(treat::axum::middleware::from_fn(api::protobuf_errors))
        .layer(treat::axum::middleware::from_fn(api::private_answers))
        .layer(treat::axum::middleware::from_fn(deny_framing))
        .layer(TraceLayer::new_for_http());
    let router = match &hosting {
        Some(hosting) => site_listener::refuse_sites(router, hosting.domains().clone()),
        None => router,
    };
    // Until here, a signal ends the process at once.
    let signals = Signals::new().context("failed to install the handlers of SIGINT and SIGTERM")?;
    server::store_guard::spawn(storage.clone(), &background);
    // Last, so that a start that fails has claimed no job.
    start_loops(
        state.clone(),
        Duration::from_secs(args.project_idle_secs),
        vuln_feeds,
        database_backups,
    );
    if let Some(assets) = storage.assets_dir().filter(|_| !server::data_lock::in_dev_session()) {
        tracing::warn!(
            "all files of this server are on its own disk, also the backups. If that disk dies, everything is lost: copy \
             {} to another machine every day (docs/operations.md, \"Backups\")",
            assets.display()
        );
    }
    tracing::info!(
        "shelter-server listening on http://{} (store: {})",
        listener.local_addr()?,
        storage.description()
    );
    let server = treat::serve(listener, router, app).with_graceful_shutdown(background.closed());
    let servers = async {
        let sites = async {
            match hosting {
                Some(hosting) => (hosting.serve(state, &background).await)
                    .context("the server of the hosted sites failed"),
                None => Ok(()),
            }
        };
        let server = async { server.await.map_err(anyhow::Error::from) };
        tokio::try_join!(server, sites)?;
        anyhow::Ok(())
    };
    background.serve(servers, signals, shutdown).await?;
    match background.failure() {
        Some(why) => anyhow::bail!("{why}"),
        None => Ok(()),
    }
}

/// Starts the loops of the serving process, which end with `state.background`.
fn start_loops(
    state: AppState,
    project_idle: Duration,
    vuln_feeds: Option<Feeds>,
    database_backups: DatabaseBackups,
) {
    let background = state.background.clone();
    database_backups.spawn(&background);
    state.registry.spawn_janitor(&background, project_idle);
    server::accounts::spawn_watcher(state.clone());
    server::ci_automation::spawn(&state);
    server::ci_effects::spawn_local_pool(state.clone());
    server::ci_schedules::spawn_scheduler(state.clone());
    server::ci_scratch::spawn_expiry_janitor(state.clone());
    server::ci_debug::spawn_janitor(state.clone());
    server::ci_runner_api::spawn_lease_reaper(state.clone());
    server::ci_repro::spawn_janitor(state.clone());
    server::site_previews::spawn_janitor(state.clone());
    if let Some(apps) = &state.apps {
        apps.spawn_checks();
        apps.log_cut_off(&state.db);
        apps.spawn_backups();
    }
    server::app_data::spawn_janitor(state.clone());
    server::settings_deletion::spawn_due_janitor(state.clone());
    server::lock_update::schedule::spawn_scheduler(state.clone());
    server::proposals::pins::spawn_updater(state.clone());
    server::nix_ecosystem::spawn_backfill(state.clone());
    if let Some(feeds) = vuln_feeds {
        server::vuln_feed::spawn_daily_refresh(&background, state.vuln_db, feeds);
    }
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
