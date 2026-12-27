//! The settings of sandbox CI, and `shelter-server clear-build-cache`.
//!
//! They parse the same on every platform, so a configuration is checked where CI can't run too.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use sea_orm::{DatabaseConnection, FromQueryResult};

use super::ci::guest;
use crate::server::db;
use crate::server::query::statement;
use crate::server::storage::{ProjectId, ProjectPath, Storage};
use crate::server::typeid;

/// The limits of the CI virtual machines and of their dependency caches.
#[derive(clap::Args, Clone, Debug)]
pub struct CiOptions {
    /// Virtual CPUs of each CI virtual machine.
    #[arg(
        long,
        env = "SHELTER_CI_CPUS",
        default_value_t = 2,
        value_parser = clap::value_parser!(u8).range(1..=16)
    )]
    pub ci_cpus: u8,

    /// Memory of each CI virtual machine, in MiB.
    #[arg(
        long,
        env = "SHELTER_CI_MEMORY_MIB",
        default_value_t = 4096,
        value_parser = clap::value_parser!(u32).range(512..)
    )]
    pub ci_memory_mib: u32,

    /// Stop the builds and checks of a CI job after this many seconds.
    #[arg(
        long,
        env = "SHELTER_CI_CHECK_TIMEOUT_SECS",
        default_value_t = 300,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub ci_check_timeout_secs: u64,

    /// Limits each CI virtual machine with a cgroup of its own: `off`, `self` (in the server's
    /// cgroup, which must be delegated to it), or the absolute path of a delegated cgroup.
    #[arg(
        long,
        env = "SHELTER_CI_CGROUP",
        default_value = "off",
        value_name = "off|self|PATH"
    )]
    pub ci_cgroup: CgroupChoice,

    /// Disk space for what trunk jobs built, shared by all projects, in MiB. The least recently
    /// used builds go first. 0 turns this cache off.
    #[arg(long, env = "SHELTER_CI_BUILD_CACHE_MIB", default_value_t = 20480)]
    pub ci_build_cache_mib: u64,

    /// Disk space for the public dependencies that CI downloaded, in MiB. 0 turns this cache off.
    #[arg(long, env = "SHELTER_CI_PUBLIC_CACHE_MIB", default_value_t = 20480)]
    pub ci_public_cache_mib: u64,

    #[command(flatten)]
    pub debug: DebugOptions,
}

/// The limits of debug VMs, and of the snapshots of failed builds that they start from.
#[derive(clap::Args, Clone, Debug)]
pub struct DebugOptions {
    /// Debug virtual machines that may run at the same time, each of the size of a CI virtual
    /// machine. 0 turns them off.
    #[arg(long, env = "SHELTER_CI_DEBUG_SESSIONS", default_value_t = 4)]
    pub ci_debug_sessions: usize,

    /// Debug virtual machines that one user may run at the same time.
    #[arg(long, env = "SHELTER_CI_DEBUG_SESSIONS_PER_USER", default_value_t = 2)]
    pub ci_debug_sessions_per_user: usize,

    /// Stop a debug virtual machine that nobody used for this many seconds.
    #[arg(
        long,
        env = "SHELTER_CI_DEBUG_IDLE_SECS",
        default_value_t = 900,
        value_parser = clap::value_parser!(u64).range(1..=86_400)
    )]
    pub ci_debug_idle_secs: u64,

    /// Stop every debug virtual machine after this many seconds.
    #[arg(
        long,
        env = "SHELTER_CI_DEBUG_SESSION_SECS",
        default_value_t = 7200,
        value_parser = clap::value_parser!(u64).range(1..=86_400)
    )]
    pub ci_debug_session_secs: u64,

    /// Disk space for the memory and disks of failed builds, from which debug virtual machines start
    /// at once, and for the checkpoints of debug sessions, in MiB. The least recently used go first.
    /// 0 keeps none, so that every debug virtual machine boots from the commit.
    #[arg(long, env = "SHELTER_CI_DEBUG_SNAPSHOT_MIB", default_value_t = 16384)]
    pub ci_debug_snapshot_mib: u64,

    /// Keep a failed build for this many seconds.
    #[arg(
        long,
        env = "SHELTER_CI_DEBUG_SNAPSHOT_SECS",
        default_value_t = 7200,
        value_parser = clap::value_parser!(u64).range(1..=2_592_000)
    )]
    pub ci_debug_snapshot_secs: u64,
}

#[cfg(test)]
impl Default for DebugOptions {
    /// What the command line gives without arguments.
    fn default() -> Self {
        use clap::{Args as _, FromArgMatches as _};
        let command = Self::augment_args(clap::Command::new("defaults").no_binary_name(true))
            .mut_args(|arg| arg.env(None::<&str>));
        let matches = command.get_matches_from(std::iter::empty::<&str>());
        Self::from_arg_matches(&matches).expect("every option has a default")
    }
}

/// Where the cgroups of the CI virtual machines go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CgroupChoice {
    Off,
    /// In the cgroup of the server, whose own processes move into a child of it.
    SelfGroup,
    /// In this directory of the cgroup file system.
    Path(PathBuf),
}

impl FromStr for CgroupChoice {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "off" => Ok(Self::Off),
            "self" => Ok(Self::SelfGroup),
            path if path.starts_with('/') => Ok(Self::Path(path.into())),
            _ => Err("expected `off`, `self`, or the absolute path of a cgroup"),
        }
    }
}

/// The directory of the CI runner's caches and virtual machines in the data directory `data`.
pub fn state_dir(data: &Path) -> PathBuf {
    data.join("playpen")
}

/// The build cache of `project` for jobs without private inputs: its ID in the `projects` table, which
/// stays the same when the project moves to another path.
pub fn cache_project(project: ProjectId) -> String {
    typeid::ProjectId::from_uuid(project.uuid()).into_string()
}

/// Clears a project's build cache.
#[derive(clap::Args, Debug)]
pub struct ClearBuildCacheArgs {
    /// Project path, e.g. `alice/project`.
    pub project: String,
}

/// Runs the `clear-build-cache` subcommand on the data directory `data`.
pub async fn run_clear_build_cache(
    storage: Arc<Storage>,
    data: &Path,
    args: ClearBuildCacheArgs,
) -> anyhow::Result<()> {
    let path = ProjectPath::parse(&args.project)
        .with_context(|| format!("invalid project path {:?}", args.project))?;
    let db = db::connect_sqlite(storage.pool().clone());
    db::sync_schema(&db).await?;
    if clear_build_cache(&storage, &db, data, &path).await? {
        println!(
            "{path}: cleared the build cache. If trunk moved while this command ran, its job may \
             have saved builds again: clear the cache once more when that job has finished."
        );
    } else {
        println!("{path}: the build cache is empty, so there is nothing to clear");
    }
    Ok(())
}

/// Clears the build caches of the project at `path`, once the CI jobs that read them are over. Gives
/// `false` when it had none, and fails while a trunk job is still to save builds.
pub(crate) async fn clear_build_cache(
    storage: &Storage,
    db: &DatabaseConnection,
    data: &Path,
    path: &ProjectPath,
) -> anyhow::Result<bool> {
    let config = storage
        .project(path)
        .await?
        .with_context(|| format!("there is no project {path}"))?;
    let project = ProjectId::from_bytes(&config.project_id)
        .with_context(|| format!("project {path} has a malformed ID"))?;
    let (state_dir, project) = (state_dir(data), cache_project(project));
    // Elsewhere the call below says that CI can't run.
    if cfg!(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )) {
        let jobs = unfinished_trunk_jobs(db, &project).await?;
        ensure!(
            jobs.running + jobs.queued == 0,
            "{path} has {} running and {} queued trunk jobs, which would save builds again after \
             the build cache is cleared. Run this again when they have finished. Jobs run only \
             while a server with sandbox CI does; if it crashed, it runs them again once started.",
            jobs.running,
            jobs.queued
        );
    }
    tokio::task::spawn_blocking(move || guest::clear_build_cache(&state_dir, &project)).await?
}

#[derive(FromQueryResult)]
struct UnfinishedJobs {
    running: i64,
    queued: i64,
}

/// The jobs that may still write to the build cache of `project`; only trunk jobs do.
async fn unfinished_trunk_jobs(
    db: &DatabaseConnection,
    project: &str,
) -> anyhow::Result<UnfinishedJobs> {
    UnfinishedJobs::find_by_statement(statement(
        "SELECT count(*) FILTER (WHERE status = 'running') AS running,
                count(*) FILTER (WHERE status = 'queued') AS queued
         FROM sandbox_jobs WHERE project_id = ? AND kind = 'trunk'",
        [project.into()],
    ))
    .one(db)
    .await?
    .context("count the trunk jobs")
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        ci: CiOptions,
    }

    fn parse(args: &[&str]) -> Result<CiOptions, clap::Error> {
        Cli::try_parse_from(std::iter::once(&"server").chain(args)).map(|cli| cli.ci)
    }

    #[test]
    fn accepts_the_limits_and_every_form_of_cgroup() {
        let ci = parse(&[
            "--ci-cpus=16",
            "--ci-memory-mib=512",
            "--ci-check-timeout-secs=1",
            "--ci-cgroup=self",
        ])
        .unwrap();
        assert_eq!(
            (ci.ci_cpus, ci.ci_memory_mib, ci.ci_check_timeout_secs),
            (16, 512, 1)
        );
        assert_eq!(ci.ci_cgroup, CgroupChoice::SelfGroup);
        let cgroup = |value| parse(&["--ci-cgroup", value]).unwrap().ci_cgroup;
        assert_eq!(cgroup("off"), CgroupChoice::Off);
        assert_eq!(
            cgroup("/sys/fs/cgroup/ci"),
            CgroupChoice::Path("/sys/fs/cgroup/ci".into())
        );
    }

    #[test]
    fn debug_sessions_have_defaults() {
        let debug = DebugOptions::default();
        assert_eq!(
            (debug.ci_debug_sessions, debug.ci_debug_sessions_per_user),
            (4, 2)
        );
        assert_eq!(
            (debug.ci_debug_idle_secs, debug.ci_debug_session_secs),
            (900, 7200)
        );
        assert_eq!(
            (debug.ci_debug_snapshot_mib, debug.ci_debug_snapshot_secs),
            (16384, 7200)
        );
    }

    #[test]
    fn refuses_values_that_no_virtual_machine_can_run_with() {
        for arg in [
            "--ci-cpus=0",
            "--ci-cpus=17",
            "--ci-memory-mib=511",
            "--ci-check-timeout-secs=0",
            "--ci-cgroup=",
            "--ci-cgroup=on",
            "--ci-cgroup=sys/fs/cgroup/ci",
        ] {
            let error = parse(&[arg])
                .err()
                .unwrap_or_else(|| panic!("{arg} parsed"));
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{arg}"
            );
        }
    }
}
