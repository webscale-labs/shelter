//! The settings of sandbox CI, and `shelter-server clear-build-cache`.
//!
//! They parse the same on every platform, so a configuration is checked where CI can't run too.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use sea_orm::{ConnectionTrait, DatabaseConnection, FromQueryResult, TransactionTrait as _};

use super::ci::guest;
use crate::server::auth::ShelterUsers;
use crate::server::ci_automation::local_system;
use crate::server::ci_effects::immediate;
use crate::server::ci_runners::{self, CiRunnerSummary, ONLINE_WINDOW_MS};
use crate::server::db;
use crate::server::query::statement;
use crate::server::storage::{ProjectId, ProjectPath, Storage, now_millis};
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
    // The queries about runners ask for bans.
    treat_auth::Auth::<ShelterUsers>::migrate(storage.pool()).await?;
    let cleared = clear_build_cache(&storage, &db, data, &path).await?;
    print!("{}", cleared.report(&path));
    Ok(())
}

/// What clearing the build caches of a project did, and what is left.
#[derive(Debug)]
pub(crate) struct Cleared {
    /// This server had some.
    pub(crate) local: bool,
    /// The remote runners that still have files of the old ones, which nothing uses any more.
    pub(crate) runners: Vec<CiRunnerSummary>,
    /// Trunk jobs that wait for a runner that is not there. They save builds once they run.
    pub(crate) waiting: i64,
}

impl Cleared {
    pub(crate) fn report(&self, path: &ProjectPath) -> String {
        let mut report = if self.local {
            format!("{path}: deleted the build cache on this server.\n")
        } else {
            format!("{path}: this server has no build cache to delete.\n")
        };
        report.push_str(
            "Every remote runner starts with an empty cache in its next job, whether it is connected \
             now or not.\n",
        );
        if !self.runners.is_empty() {
            report.push_str(
                "Pending: these runners delete the old files, which nothing uses any more, when they \
                 next ask for work. `shelter-server runner list` shows who still has to.\n",
            );
            for runner in &self.runners {
                report.push_str(&format!("  {} [{}]\n", runner.name, runner.state()));
            }
        }
        if self.waiting > 0 {
            report.push_str(&format!(
                "Pending: {} queued trunk job(s) wait for a runner that is not connected, and save \
                 builds when they run. If one of them builds a bad commit, clear the cache once more \
                 when it has finished.\n",
                self.waiting
            ));
        }
        report.push_str(
            "If trunk moved while this command ran, its job may have saved builds again: clear the \
             cache once more when that job has finished.\n",
        );
        report
    }
}

/// Clears the build caches of the project at `path`: on this server once the CI jobs that read them are
/// over, and on remote runners by giving them another name. Fails while a trunk job is about to save
/// builds. Jobs that add to the binary cache end, also if it fails: at most the package that one of them
/// builds now is left.
pub(crate) async fn clear_build_cache(
    storage: &Storage,
    db: &DatabaseConnection,
    data: &Path,
    path: &ProjectPath,
) -> anyhow::Result<Cleared> {
    let config = storage
        .project(path)
        .await?
        .with_context(|| format!("there is no project {path}"))?;
    let project = ProjectId::from_bytes(&config.project_id)
        .with_context(|| format!("project {path} has a malformed ID"))?;
    let (state_dir, project) = (state_dir(data), cache_project(project));
    // No runner starts a trunk job with the old names in between.
    let txn = db.begin_with_options(immediate()).await?;
    ci_runners::hold_cache_jobs(&txn, &project).await?;
    let jobs = unfinished_jobs(&txn, &project).await?;
    if jobs.running + jobs.queued + jobs.caching > 0 {
        txn.commit().await?;
        ensure!(
            jobs.caching == 0,
            "{path} has {} running and {} queued trunk jobs, and {} running job(s) that add packages to \
             its binary cache. They would save builds again after the build cache is cleared. The jobs \
             for the binary cache were told to stop after the package that they build now, within about \
             10 minutes if the server runs. One that is stopped ends them once started. Run this again \
             then, and when the trunk jobs have finished.",
            jobs.running,
            jobs.queued,
            jobs.caching
        );
        anyhow::bail!(
            "{path} has {} running and {} queued trunk jobs, which would save builds again after the \
         build cache is cleared. Run this again when they have finished. Jobs run only while a \
         server or a remote runner for them does; a server that crashed runs its own again once \
         started.",
            jobs.running,
            jobs.queued
        );
    }
    ci_runners::clear_remote_caches(&txn, &project).await?;
    let runners = ci_runners::runners_to_clear(&txn, &project).await?;
    txn.commit().await?;
    // Elsewhere this server runs no jobs itself.
    let local = cfg!(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )) && tokio::task::spawn_blocking(move || {
        guest::clear_build_cache(&state_dir, &project)
    })
    .await?
    .context(
        "Remote runners no longer use their old caches, but that of this server is still there",
    )?;
    Ok(Cleared {
        local,
        runners,
        waiting: jobs.waiting,
    })
}

#[derive(FromQueryResult)]
struct UnfinishedJobs {
    running: i64,
    /// Those that this server or a connected runner is about to start.
    queued: i64,
    /// The other queued ones. They may wait for long.
    waiting: i64,
    /// Running jobs that add to the binary cache.
    caching: i64,
}

/// The jobs that may still write to a build cache of `project`: its trunk jobs, and those that add to its
/// binary cache, of which none is queued ([`ci_runners::hold_cache_jobs`]).
async fn unfinished_jobs(
    db: &impl ConnectionTrait,
    project: &str,
) -> anyhow::Result<UnfinishedJobs> {
    let takes = ci_runners::may_take_job();
    // This command can't tell whether the server runs jobs itself, so it assumes so unless there is or
    // was a remote runner for them.
    let sql = format!(
        "SELECT count(*) FILTER (WHERE kind = 'trunk' AND status = 'running') AS running,
                count(*) FILTER (WHERE kind = 'trunk' AND status = 'queued' AND soon) AS queued,
                count(*) FILTER (WHERE kind = 'trunk' AND status = 'queued' AND NOT soon) AS waiting,
                count(*) FILTER (WHERE kind = 'cache' AND status = 'running') AS caching
         FROM (SELECT j.kind, j.status,
                   EXISTS (SELECT 1 FROM ci_runners r
                           WHERE {takes} AND {active} AND coalesce(r.last_seen_at, 0) >= ?2)
                   OR (j.target_system = ?3 AND NOT EXISTS (SELECT 1 FROM ci_runners r WHERE {takes})
                       AND NOT EXISTS (SELECT 1 FROM ci_projects p
                                       WHERE p.project_id = j.project_id AND p.lost_runner = 1)) AS soon
               FROM sandbox_jobs j WHERE j.project_id = ?1 AND j.kind IN ('trunk', 'cache'))",
        active = ci_runners::active()
    );
    UnfinishedJobs::find_by_statement(statement(
        sql,
        [
            project.into(),
            (now_millis() - ONLINE_WINDOW_MS).into(),
            local_system().into(),
        ],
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
