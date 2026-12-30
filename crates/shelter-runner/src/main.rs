//! `shelter-runner`: remote sandboxed Nix CI agent for Shelter.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use clap::Parser;
use shelter_effects::{Cgroups, SandboxConfig};
use shelter_proto::runner::{DEFAULT_POLL_TIMEOUT_SECS, RUNNER_TOKEN_PREFIX, normalize_labels};
use shelter_runner::backend::{PlaypenBackend, SandboxBackend as _};
use shelter_runner::client::RunnerClient;
use shelter_runner::worker::{WorkerConfig, WorkerPool};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "shelter-runner",
    version,
    about = "Remote sandboxed Nix CI runner for Shelter"
)]
struct Cli {
    /// Base HTTPS URL of the Shelter server (e.g. `https://shelter.example`).
    #[arg(long, env = "SHELTER_RUNNER_SERVER")]
    server: String,

    /// File containing the enrollment bearer token (`shlr_...`). Preferred over `--token`.
    #[arg(long, env = "SHELTER_RUNNER_TOKEN_FILE", conflicts_with = "token")]
    token_file: Option<PathBuf>,

    /// Enrollment bearer token (`shlr_...`). Prefer `--token-file` in production.
    #[arg(long, env = "SHELTER_RUNNER_TOKEN", hide_env_values = true)]
    token: Option<String>,

    /// Path to the trusted `playpen-vmm` executable.
    #[arg(long, env = "SHELTER_RUNNER_VMM")]
    vmm: PathBuf,

    /// Path to the Playpen Nix guest image directory (`ci-guest.image`).
    #[arg(long, env = "SHELTER_RUNNER_IMAGE")]
    image: PathBuf,

    /// Persistent working directory for Playpen caches and temporary NAR exports.
    #[arg(
        long,
        env = "SHELTER_RUNNER_STATE_DIR",
        default_value = "/var/lib/shelter-runner"
    )]
    state_dir: PathBuf,

    /// Cgroup mode for Playpen VMs: `off`, `self`, or an absolute cgroup path.
    #[arg(long, env = "SHELTER_RUNNER_CGROUP", default_value = "self")]
    cgroup: String,

    /// Custom capability label advertised by this runner (repeatable, e.g. `--label big-ram`).
    #[arg(long = "label", env = "SHELTER_RUNNER_LABELS", value_delimiter = ',')]
    labels: Vec<String>,

    /// Maximum parallel sandboxed jobs to execute concurrently.
    #[arg(long, env = "SHELTER_RUNNER_CONCURRENCY", default_value_t = 1)]
    concurrency: u32,

    /// vCPUs allocated to each Playpen microVM.
    #[arg(long, env = "SHELTER_RUNNER_CPUS", default_value_t = 2)]
    cpus: u8,

    /// Memory in MiB allocated to each Playpen microVM.
    #[arg(long, env = "SHELTER_RUNNER_MEMORY_MIB", default_value_t = 4096)]
    memory_mib: u32,

    /// Check/build timeout in seconds per job.
    #[arg(long, env = "SHELTER_RUNNER_CHECK_TIMEOUT_SECS", default_value_t = 300)]
    check_timeout_secs: u64,

    /// Maximum size of per-project persistent build caches on disk, in MiB.
    #[arg(long, env = "SHELTER_RUNNER_BUILD_CACHE_MIB", default_value_t = 20_480)]
    build_cache_mib: u64,

    /// Maximum size of shared public dependency caches on disk, in MiB.
    #[arg(
        long,
        env = "SHELTER_RUNNER_PUBLIC_CACHE_MIB",
        default_value_t = 20_480
    )]
    public_cache_mib: u64,
}

fn load_token(cli: &Cli) -> anyhow::Result<String> {
    let raw = match (&cli.token_file, &cli.token) {
        (Some(path), _) => std::fs::read_to_string(path)
            .with_context(|| format!("read token file {}", path.display()))?,
        (None, Some(tok)) => tok.clone(),
        (None, None) => anyhow::bail!("set --token-file (or SHELTER_RUNNER_TOKEN_FILE) or --token"),
    };
    let token = raw.trim().to_owned();
    ensure!(
        token.starts_with(RUNNER_TOKEN_PREFIX),
        "runner token must start with {RUNNER_TOKEN_PREFIX:?}"
    );
    Ok(token)
}

fn parse_cgroup(raw: &str) -> Cgroups {
    match raw.trim() {
        "" | "off" => Cgroups::Off,
        "self" => Cgroups::SelfGroup,
        path => Cgroups::Path(PathBuf::from(path)),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    // Deleting a deep checkout takes one for each level.
    shelter_effects::raise_file_limit();
    let token = load_token(&cli)?;
    let labels = normalize_labels(&cli.labels).map_err(anyhow::Error::msg)?;

    let backend = Arc::new(PlaypenBackend::open(SandboxConfig {
        vmm: cli.vmm,
        image: cli.image,
        state_dir: cli.state_dir,
        cgroups: parse_cgroup(&cli.cgroup),
        cpus: cli.cpus,
        memory_mib: cli.memory_mib,
        check_timeout_secs: cli.check_timeout_secs,
        build_cache_mib: cli.build_cache_mib,
        public_cache_mib: cli.public_cache_mib,
    })?);

    let client = RunnerClient::new(&cli.server, token)?;
    tracing::info!(
        server = %cli.server,
        system = backend.system(),
        image_id = backend.image_id(),
        labels = ?labels,
        concurrency = cli.concurrency,
        "starting shelter-runner"
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    // systemd stops a service with SIGTERM.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        tracing::info!("asked to stop; draining runner");
        let _ = shutdown_tx.send(true);
    });

    let pool = WorkerPool::new(
        client,
        backend,
        WorkerConfig {
            labels,
            concurrency: cli.concurrency,
            poll_wait_secs: DEFAULT_POLL_TIMEOUT_SECS,
        },
    );
    pool.run(shutdown_rx).await;
    Ok(())
}
