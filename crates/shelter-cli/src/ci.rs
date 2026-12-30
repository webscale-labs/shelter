//! `shl ci`: run ephemeral scratch checks, inspect failed CI jobs, and drive isolated failed-build
//! debug VMs.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::{IsTerminal as _, Read as _, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use futures::{SinkExt as _, StreamExt as _};
use itertools::Itertools as _;
use jj_cli::cli_util::{CommandHelper, RevisionArg};
use jj_cli::command_error::{CommandError, user_error, user_error_with_message};
use jj_cli::ui::Ui;
use jj_lib::lock::FileLock;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::Repo as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shelter_proto::rest::one_line;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::RemoteArg;
use crate::apply::{self, Edit, Entry};
use crate::client::{Client, ServerError, is_server_error};
use crate::credentials::config_path;
use crate::display::{for_stderr, for_stdout, plain, print_json, warn_truncated};
use crate::fsutil;
use crate::load_remote;
use crate::project::project_client;
use crate::push::{self, PushOptions};
use crate::runtime::{net, set_exit_code, sleep};

/// The exit code of a command that ran out of time, as `timeout(1)` gives it.
const TIMED_OUT: u8 = 124;
/// How many polls in a row may fail to reach the server before a wait gives up.
const MAX_LOST_POLLS: u32 = 5;

#[derive(clap::Subcommand, Clone, Debug)]
pub(crate) enum CiCommand {
    /// Run a scratch CI check (and optionally dry-run effects) on a working copy commit
    Run(RunArgs),
    /// Delete a scratch run with its log and its hidden commit, stopping it if it is running
    Delete(DeleteArgs),
    /// 1-shot inspection of a failed CI job without booting a debug VM
    Inspect(InspectArgs),
    /// Open and operate an isolated failed-build debug VM
    #[command(subcommand)]
    Debug(DebugCommand),
    /// Automatically bisect commits between a known-good and known-bad revision
    Bisect(BisectArgs),
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct BisectArgs {
    /// Known-good revision (commit ID, bookmark, or revset)
    #[arg(long)]
    good: String,
    /// Known-bad revision (commit ID, bookmark, or revset; defaults to `trunk()`)
    #[arg(long, default_value = "trunk()")]
    bad: String,
    /// Bisect on a CI check failure (optional check/output name)
    #[arg(long)]
    check: Option<String>,
    /// Bisect on runtime closure growth exceeding this many MiB vs. `--good`
    #[arg(long = "max-closure-delta")]
    max_closure_delta: Option<f64>,
    /// Bisect on presence of a CVE ID (e.g. CVE-2025-1234)
    #[arg(long = "no-cve")]
    no_cve: Option<String>,
    /// Maximum binary search probe steps (1..=12)
    #[arg(long = "max-steps", default_value_t = 12)]
    max_steps: i32,
    /// Return immediately after queueing instead of waiting for completion
    #[arg(long)]
    detach: bool,
    /// Emit raw JSON output
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    target: DebugTargetArgs,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct RunArgs {
    /// Revision to test (defaults to `@`)
    #[arg(short = 'r', long = "revision", default_value = "@")]
    revision: RevisionArg,
    /// Also run dry-run effects using configured dry-run secrets or the recording sink
    #[arg(long)]
    effects: bool,
    /// The only effect to run; without it, `--effects` runs every push effect
    #[arg(long, value_name = "NAME", requires = "effects")]
    effect: Option<String>,
    /// Return immediately after queueing instead of streaming status and log output
    #[arg(long)]
    detach: bool,
    /// Allow uploading commits that are private
    ///
    /// The set of private commits can be configured by the setting `git.private-commits`.
    #[arg(long)]
    allow_private: bool,
    #[command(flatten)]
    remote: RemoteArg,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct DeleteArgs {
    /// Scratch run ID
    run_id: i64,
    #[command(flatten)]
    remote: RemoteArg,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct DebugTargetArgs {
    /// Project reference (URL, `ALIAS:owner/name`, or `owner/name`; defaults to `$SHELTER_PROJECT`,
    /// else the current repo's remote)
    #[arg(long = "project", conflicts_with = "remote")]
    project: Option<String>,
    /// Optional job-scoped `shld_` debug token
    #[arg(long = "token", env = "SHELTER_DEBUG_TOKEN", hide_env_values = true)]
    token: Option<String>,
    #[command(flatten)]
    remote: RemoteArg,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct DebugSessionArgs {
    /// Active debug session ID returned by `shl ci debug start`
    session_id: String,
    /// Override CI job ID (normally remembered from `start`)
    #[arg(long = "job")]
    job_id: Option<i64>,
    #[command(flatten)]
    target: DebugTargetArgs,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct InspectArgs {
    /// CI job ID
    job_id: i64,
    /// Emit raw JSON output
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    target: DebugTargetArgs,
}

#[derive(clap::Subcommand, Clone, Debug)]
pub(crate) enum DebugCommand {
    /// Restore a failure snapshot (or cold-boot fallback) into a live debug VM
    Start {
        /// CI job ID
        job_id: i64,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: DebugTargetArgs,
    },
    /// List your live debug sessions of a CI job
    List {
        /// CI job ID
        job_id: i64,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: DebugTargetArgs,
    },
    /// Execute a command inside the debug VM with structured stdout/stderr and faithful exit code
    Exec {
        #[command(flatten)]
        session: DebugSessionArgs,
        /// Run inside a preserved `/tmp/nix-build-*` derivation environment
        #[arg(long = "drv")]
        drv: Option<String>,
        /// Working directory inside the VM (defaults to `/workspace`)
        #[arg(long = "cwd")]
        cwd: Option<String>,
        /// Timeout in seconds (default 60, max 600)
        #[arg(long = "timeout")]
        timeout: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
        /// Command and arguments to execute (after `--`)
        #[arg(required = true, last = true)]
        cmd: Vec<String>,
    },
    /// Read a file inside the debug VM (`/workspace`, `/source`, `/tmp/nix-build-*`, `/nix/store/*`)
    Read {
        #[command(flatten)]
        session: DebugSessionArgs,
        /// Path inside the VM
        path: String,
        #[arg(long)]
        json: bool,
    },
    /// Write a file strictly inside `/workspace` in the debug VM
    Write {
        #[command(flatten)]
        session: DebugSessionArgs,
        /// Target path inside `/workspace`
        path: String,
        /// Read content from a local file instead of stdin / `--content`
        #[arg(long = "from-file", value_hint = clap::ValueHint::FilePath)]
        from_file: Option<PathBuf>,
        /// Inline UTF-8 content to write
        #[arg(long = "content", conflicts_with = "from_file")]
        content: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List entries in a directory inside the debug VM (defaults to `/workspace`)
    Ls {
        #[command(flatten)]
        session: DebugSessionArgs,
        #[arg(default_value = "/workspace")]
        path: String,
        #[arg(long)]
        json: bool,
    },
    /// Run an offline Nix flake check or build of specific attrs/drvs against `/workspace`
    Rebuild {
        #[command(flatten)]
        session: DebugSessionArgs,
        /// Optional flake attrs (`.#foo`) or `.drv` paths to build (empty runs `nix flake check`)
        targets: Vec<String>,
        #[arg(long = "timeout")]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Save a fast rewind checkpoint inside the debug session
    Checkpoint {
        #[command(flatten)]
        session: DebugSessionArgs,
        #[arg(long)]
        json: bool,
    },
    /// Rewind the debug VM and `/workspace` to the initial failure state or a saved checkpoint
    Reset {
        #[command(flatten)]
        session: DebugSessionArgs,
        /// Checkpoint ID to restore (omitting rewinds to the initial failure state)
        checkpoint_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show the unified diff between `/source` and `/workspace`
    Diff {
        #[command(flatten)]
        session: DebugSessionArgs,
        #[arg(long)]
        json: bool,
    },
    /// Apply `/workspace` edits directly to the local working copy
    ///
    /// Changes nothing if a file here differs from what the debug VM started from. The jj operation
    /// log records command lines, so pass a debug token in `SHELTER_DEBUG_TOKEN`.
    Apply {
        #[command(flatten)]
        session: DebugSessionArgs,
    },
    /// Commit `/workspace` edits as a new Shelter Scratch Run
    Promote {
        #[command(flatten)]
        session: DebugSessionArgs,
        /// Optional commit description for the scratch commit
        #[arg(short = 'm', long = "description")]
        description: Option<String>,
        /// Also run dry-run effects on the promoted scratch run
        #[arg(long)]
        effects: bool,
        #[arg(long)]
        json: bool,
    },
    /// Attach an interactive terminal shell over WebSocket to the debug VM
    Shell {
        #[command(flatten)]
        session: DebugSessionArgs,
        /// Drop straight into a preserved `/tmp/nix-build-*` derivation environment
        #[arg(long = "drv")]
        drv: Option<String>,
    },
    /// Terminate the debug VM and free its slot
    Stop {
        #[command(flatten)]
        session: DebugSessionArgs,
    },
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CreateScratchPayload {
    pub commit_id: String,
    pub change_id: String,
    pub run_effects: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    pub packs: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScratchRunResponse {
    pub id: i64,
    pub status: String,
    pub log: Option<String>,
    pub url: String,
    /// `None` if no dry run came to an end.
    pub recorded_requests: Option<Vec<RecordedRequest>>,
}

/// A request that a dry run of the effects recorded instead of sending it.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct RecordedRequest {
    pub method: String,
    pub host: String,
    pub path: String,
}

/// Local cache mapping active debug `session_id -> (server, project_path, job_id)` so follow-up
/// commands only need `<sid>` without repeating `--job` and `--project`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct DebugSessionCache {
    sessions: BTreeMap<String, CachedDebugSession>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedDebugSession {
    server: String,
    project_path: String,
    job_id: i64,
    /// Seconds since the Unix epoch.
    remembered_at: i64,
}

impl DebugSessionCache {
    fn path() -> anyhow::Result<PathBuf> {
        config_path("SHELTER_DEBUG_CACHE", "debug-sessions.json")
    }

    fn load() -> Self {
        let Ok(path) = Self::path() else {
            return Self::default();
        };
        let Ok(Some(text)) = fsutil::read_if_exists(&path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// Applies `change` to what the file has now. The cache only saves typing, so a file that can't
    /// be written is no error.
    fn update(change: impl FnOnce(&mut Self)) {
        let update = || -> anyhow::Result<()> {
            let path = Self::path()?;
            let dir = path.parent().context("path has no parent directory")?;
            std::fs::create_dir_all(dir)?;
            let _lock = FileLock::lock(path.with_extension("lock"))?;
            let mut cache = Self::load();
            change(&mut cache);
            fsutil::write_atomic(&path, &serde_json::to_vec_pretty(&cache)?)
        };
        let _ = update();
    }

    /// Keeps the 64 entries remembered last.
    fn evict(&mut self) {
        while self.sessions.len() > 64 {
            let entries = self.sessions.iter();
            let oldest = entries.min_by_key(|(_, entry)| entry.remembered_at);
            let oldest = oldest.map(|(id, _)| id.clone()).unwrap_or_default();
            self.sessions.remove(&oldest);
        }
    }

    fn remember(session_id: &str, server: &str, project_path: &str, job_id: i64) {
        let session = CachedDebugSession {
            server: server.to_owned(),
            project_path: project_path.to_owned(),
            job_id,
            remembered_at: chrono::Utc::now().timestamp(),
        };
        Self::update(|cache| {
            cache.sessions.insert(session_id.to_owned(), session);
            cache.evict();
        });
    }

    fn forget(session_id: &str) {
        Self::update(|cache| {
            cache.sessions.remove(session_id);
        });
    }
}

impl DebugTargetArgs {
    async fn client(&self, ui: &Ui, command: &CommandHelper) -> Result<Client, CommandError> {
        let client = project_client(ui, command, self.project.as_deref(), &self.remote).await?;
        Ok(client.with_token_option(self.token.as_deref()))
    }
}

/// The answer to `request`, or an error that says what `failed`.
async fn answer<T>(
    request: impl Future<Output = anyhow::Result<T>>,
    failed: impl Into<String>,
) -> Result<T, CommandError> {
    net(request)
        .await
        .map_err(|err| user_error_with_message(failed, err))
}

/// A debug session of a CI job.
struct Session {
    client: Client,
    job_id: i64,
    id: String,
}

impl Session {
    async fn resolve(
        ui: &Ui,
        command: &CommandHelper,
        args: DebugSessionArgs,
    ) -> Result<Self, CommandError> {
        let id = args.session_id;
        // A session belongs to one job, so `--project` and `$SHELTER_PROJECT` only matter without it.
        if let Some(entry) = DebugSessionCache::load().sessions.remove(&id) {
            let client = Client::new(&entry.server, &entry.project_path).map_err(user_error)?;
            return Ok(Self {
                client: client.with_token_option(args.target.token.as_deref()),
                job_id: args.job_id.unwrap_or(entry.job_id),
                id,
            });
        }
        let job_id = args.job_id.ok_or_else(|| {
            user_error(format!(
                "Session {id:?} was not started here; pass `--job <job-id>` (and `--project <owner/name>` if outside the repo)"
            ))
        })?;
        let client = args.target.client(ui, command).await?;
        Ok(Self { client, job_id, id })
    }

    /// [`Client::ci_debug_run`].
    async fn run(
        &self,
        action: &str,
        body: &Value,
        failed: impl Into<String>,
    ) -> Result<Value, CommandError> {
        let request = (self.client).ci_debug_run(self.job_id, &self.id, action, body);
        answer(request, failed).await
    }

    /// [`Client::ci_debug_change`].
    async fn change(
        &self,
        action: &str,
        body: &Value,
        failed: &str,
    ) -> Result<Value, CommandError> {
        let request = (self.client).ci_debug_change(self.job_id, &self.id, action, body);
        answer(request, failed).await
    }

    async fn read(&self, path: &str, failed: impl Into<String>) -> Result<Value, CommandError> {
        let request = (self.client).ci_debug_read(self.job_id, &self.id, path);
        answer(request, failed).await
    }

    async fn list(&self, path: &str, failed: impl Into<String>) -> Result<Value, CommandError> {
        let request = (self.client).ci_debug_list(self.job_id, &self.id, path);
        answer(request, failed).await
    }

    async fn diff(&self, failed: &str) -> Result<Value, CommandError> {
        answer(self.client.ci_debug_diff(self.job_id, &self.id), failed).await
    }
}

/// The string `field` of `value` on one line, or `default`.
fn text(value: &Value, field: &str, default: &str) -> String {
    one_line(value[field].as_str().unwrap_or(default))
}

/// Writes the texts of the list `values` below `header`, unless it is empty.
fn write_list(out: &mut dyn Write, header: &str, values: &Value) -> std::io::Result<()> {
    let values = values.as_array().map_or(&[][..], Vec::as_slice);
    if values.is_empty() {
        return Ok(());
    }
    writeln!(out, "{header}")?;
    for value in values.iter().filter_map(Value::as_str) {
        writeln!(out, "  {}", one_line(value))?;
    }
    Ok(())
}

/// Polls until `poll` answers, over a few failures to reach the server.
async fn poll<T>(poll: impl AsyncFn() -> anyhow::Result<T>) -> anyhow::Result<T> {
    let mut lost = 0;
    loop {
        match net(poll()).await {
            Err(err) if err.downcast_ref::<ServerError>().is_none() && lost < MAX_LOST_POLLS => {
                lost += 1;
                sleep(Duration::from_secs(2)).await;
            }
            result => return result,
        }
    }
}

pub(crate) async fn cmd_ci(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: CiCommand,
) -> Result<(), CommandError> {
    match subcommand {
        CiCommand::Run(args) => cmd_run(ui, command, &args).await,
        CiCommand::Delete(args) => {
            let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
            let (_, entry) = load_remote(&workspace_command, args.remote.name())?;
            let client = entry.client().map_err(user_error)?;
            let deletion = client.delete_scratch_run(args.run_id);
            answer(deletion, "Failed to delete the scratch run").await?;
            writeln!(ui.status(), "Deleted scratch run #{}.", args.run_id)?;
            Ok(())
        }
        CiCommand::Inspect(args) => cmd_inspect(ui, command, &args).await,
        CiCommand::Debug(debug) => cmd_debug(ui, command, debug).await,
        CiCommand::Bisect(args) => cmd_bisect(ui, command, &args).await,
    }
}

async fn cmd_bisect(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &BisectArgs,
) -> Result<(), CommandError> {
    let client = args.target.client(ui, command).await?;
    let (predicate_kind, predicate_value) = if let Some(max_mib) = args.max_closure_delta {
        ("closure_delta", max_mib.to_string())
    } else if let Some(cve) = &args.no_cve {
        ("no_cve", cve.clone())
    } else {
        ("check", args.check.clone().unwrap_or_default())
    };

    let body = json!({
        "goodRev": args.good,
        "badRev": args.bad,
        "predicateKind": predicate_kind,
        "predicateValue": predicate_value,
        "maxSteps": args.max_steps,
    });
    let mut run = answer(client.start_bisect(&body), "Failed to start bisect run").await?;

    let run_id = run["id"].as_i64().unwrap_or(0);
    if !args.detach {
        let mut printed_steps = 0;
        loop {
            if !args.json
                && let Some(steps) = run["steps"].as_array()
            {
                for step in steps.iter().skip(printed_steps) {
                    let cached = step["reusedCache"].as_bool().unwrap_or(false);
                    writeln!(
                        ui.status(),
                        "  step #{}: {:.12} -> {}{} ({})",
                        step["step"].as_i64().unwrap_or(0),
                        text(step, "commitId", ""),
                        text(step, "outcome", "?"),
                        if cached { " [cached]" } else { "" },
                        text(step, "detail", "")
                    )?;
                }
                printed_steps = steps.len();
            }
            if !matches!(run["status"].as_str(), Some("queued" | "running")) {
                break;
            }
            sleep(Duration::from_millis(750)).await;
            run = poll(async || client.bisect(run_id).await)
                .await
                .map_err(|err| user_error_with_message("Failed to poll bisect run", err))?;
        }
    }

    let status = text(&run, "status", "unknown");
    if !args.detach && status != "found" {
        set_exit_code(1);
    }
    if args.json {
        return print_json(ui, &run);
    }
    writeln!(ui.stdout(), "Bisect #{run_id}: {status}")?;
    for (label, field) in [
        ("", "summary"),
        ("culprit: ", "culpritCommit"),
        ("parent:  ", "culpritParent"),
    ] {
        if run[field].is_string() {
            writeln!(ui.stdout(), "  {label}{}", text(&run, field, ""))?;
        }
    }
    Ok(())
}

/// The part of `log` that was not printed yet, where `printed` is the log as it was then. A log
/// loses its start once it is long, and a status line before the first output is replaced.
fn new_output<'a>(printed: &str, log: &'a str) -> &'a str {
    if let Some(rest) = log.strip_prefix(printed) {
        return rest;
    }
    // Long enough not to stand for another line of the log.
    let tail = &printed[printed.ceil_char_boundary(printed.len().saturating_sub(1024))..];
    match log.rfind(tail) {
        Some(at) if tail.len() >= 64 => &log[at + tail.len()..],
        _ => log,
    }
}

async fn cmd_run(ui: &mut Ui, command: &CommandHelper, args: &RunArgs) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let commit = workspace_command
        .resolve_single_rev(ui, &args.revision)
        .await?;
    let (remote_name, mut entry) = load_remote(&workspace_command, args.remote.name())?;
    let options = PushOptions {
        // A work in progress needs no description.
        allow_empty_description: true,
        allow_private: args.allow_private,
        ..PushOptions::default()
    };
    let heads = std::slice::from_ref(commit.id());
    let remote = RemoteName::new(&remote_name);
    push::validate_heads(ui, &workspace_command, remote, heads, &options).await?;

    // Upload the commit's pack objects without creating any bookmark or proposal ref.
    let packs = push::upload_head(
        ui,
        &workspace_command,
        &remote_name,
        &mut entry,
        commit.id(),
        false,
    )
    .await?;
    let client = entry.client().map_err(user_error)?;
    let create = async |packs| {
        let payload = CreateScratchPayload {
            commit_id: commit.id().hex(),
            change_id: commit.change_id().hex(),
            run_effects: args.effects,
            effect: args.effect.clone(),
            packs,
        };
        client.create_scratch_run(&payload).await
    };
    let (created, _) = push::send_packs(
        ui,
        &workspace_command,
        &remote_name,
        &mut entry,
        commit.id(),
        packs.unwrap_or_default(),
        create,
    )
    .await?;
    let created =
        created.map_err(|err| user_error_with_message("Failed to start scratch run", err))?;

    writeln!(
        ui.status(),
        "Started scratch run #{} ({}): {}",
        created.id,
        one_line(&created.status),
        one_line(&created.url)
    )?;
    if args.detach {
        return Ok(());
    }

    let mut printed = String::new();
    let ended = loop {
        let mut current = poll(async || client.get_scratch_run(created.id).await)
            .await
            .map_err(|err| user_error_with_message("Failed to poll scratch run", err))?;
        if let Some(log) = current.log.take() {
            write!(ui.stdout(), "{}", for_stdout(new_output(&printed, &log)))?;
            ui.stdout().flush()?;
            printed = log;
        }
        if !matches!(current.status.as_str(), "queued" | "running") {
            break current;
        }
        sleep(Duration::from_secs(2)).await;
    };
    if !printed.is_empty() && !printed.ends_with('\n') {
        writeln!(ui.stdout())?;
    }
    if args.effects {
        match &ended.recorded_requests {
            Some(requests) => writeln!(
                ui.status(),
                "The dry run recorded {} requests.",
                requests.len()
            )?,
            None => writeln!(
                ui.status(),
                "There was no dry run: the effects run only after the checks passed."
            )?,
        }
        for request in ended.recorded_requests.iter().flatten() {
            let line = format!("{} {}{}", request.method, request.host, request.path);
            writeln!(ui.status(), "  {}", one_line(&line))?;
        }
    }
    if ended.status == "passed" {
        writeln!(ui.status(), "Scratch run #{} passed.", ended.id)?;
        return Ok(());
    }
    Err(user_error(format!(
        "Scratch run #{} ended with status '{}': {}",
        ended.id,
        one_line(&ended.status),
        one_line(&ended.url)
    )))
}

async fn cmd_inspect(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &InspectArgs,
) -> Result<(), CommandError> {
    let client = args.target.client(ui, command).await?;
    let context = client.ci_failure_context(args.job_id);
    let ctx = answer(context, "Failed to inspect CI job").await?;
    if args.json {
        return print_json(ui, &ctx);
    }
    let mut out = ui.stdout();
    writeln!(
        out,
        "Job #{} ({}) — {} @ {}",
        ctx["job_id"],
        text(&ctx, "kind", "?"),
        text(&ctx, "status", "?"),
        text(&ctx, "commit_id", "?"),
    )?;
    writeln!(
        out,
        "Snapshot available: {}",
        if ctx["snapshot_available"].as_bool().unwrap_or(false) {
            "yes (instant restore)"
        } else {
            "no (cold-boot fallback)"
        }
    )?;
    write_list(&mut out, "Preserved build dirs:", &ctx["build_dirs"])?;
    if let Some(drvs) = ctx["failed_drvs"].as_array()
        && !drvs.is_empty()
    {
        writeln!(out, "Failed derivations:")?;
        for drv in drvs {
            writeln!(
                out,
                "  - {} (phase: {}) {}",
                text(drv, "label", "?"),
                text(drv, "phase", "-"),
                text(drv, "drv_path", ""),
            )?;
            for line in drv["log_tail"].as_array().into_iter().flatten() {
                writeln!(out, "      {}", plain(line.as_str().unwrap_or("")))?;
            }
        }
    }
    if let Some(wrong) = ctx["wrong_hashes"].as_array()
        && !wrong.is_empty()
    {
        writeln!(out, "Wrong hashes:")?;
        for hash in wrong {
            writeln!(
                out,
                "  - {} ({})\n      wanted {}\n      found  {}",
                text(hash, "name", "?"),
                text(hash, "url", "?"),
                text(hash, "wanted", "?"),
                text(hash, "found", "?"),
            )?;
        }
    }
    write_list(&mut out, "\nDiagnostics:", &ctx["diagnostics"])?;
    let log = ctx["log_tail"].as_str().unwrap_or("").trim_end();
    if !log.is_empty() {
        writeln!(out, "\nEnd of the log:")?;
        for line in plain(log).lines() {
            writeln!(out, "  {line}")?;
        }
    }
    if ctx["hint"].is_string() {
        writeln!(out, "\nHint: {}", text(&ctx, "hint", ""))?;
    }
    Ok(())
}

async fn cmd_debug(
    ui: &mut Ui,
    command: &CommandHelper,
    sub: DebugCommand,
) -> Result<(), CommandError> {
    match sub {
        DebugCommand::Start {
            job_id,
            json,
            target,
        } => debug_start(ui, &target.client(ui, command).await?, job_id, json).await,
        DebugCommand::List {
            job_id,
            json,
            target,
        } => debug_list(ui, &target.client(ui, command).await?, job_id, json).await,
        DebugCommand::Exec {
            session,
            drv,
            cwd,
            timeout,
            json,
            cmd,
        } => {
            let session = Session::resolve(ui, command, session).await?;
            let body = json!({
                "argv": cmd,
                "cwd": cwd,
                "drv_env": drv,
                "timeout_secs": timeout,
            });
            debug_exec(ui, &session, &body, json).await
        }
        DebugCommand::Read {
            session,
            path,
            json,
        } => {
            let session = Session::resolve(ui, command, session).await?;
            let file = session.read(&path, "Failed to read file").await?;
            if json {
                return print_json(ui, &file);
            }
            let bytes = file_bytes(&file, &path)?;
            match std::str::from_utf8(&bytes) {
                Ok(content) => write!(ui.stdout(), "{}", for_stdout(content))?,
                Err(_) if std::io::stdout().is_terminal() => {
                    return Err(user_error(format!(
                        "{path} is not a text file; redirect the output to a file"
                    )));
                }
                Err(_) => ui.stdout().write_all(&bytes)?,
            }
            Ok(())
        }
        DebugCommand::Write {
            session,
            path,
            from_file,
            content,
            json,
        } => {
            let session = Session::resolve(ui, command, session).await?;
            let body = file_body(match (from_file, content) {
                (Some(local), _) => std::fs::read(&local).map_err(|err| {
                    user_error_with_message(format!("Failed to read {}", local.display()), err)
                })?,
                (None, Some(text)) => text.into_bytes(),
                (None, None) => {
                    let mut input = Vec::new();
                    std::io::stdin()
                        .read_to_end(&mut input)
                        .map_err(|err| user_error_with_message("Failed to read stdin", err))?;
                    input
                }
            });
            let client = &session.client;
            let written = client.ci_debug_write(session.job_id, &session.id, &path, &body);
            let res = answer(written, "Failed to write file").await?;
            if json {
                return print_json(ui, &res);
            }
            writeln!(
                ui.status(),
                "Wrote {} bytes to {}",
                res["bytes_written"],
                text(&res, "path", &path)
            )?;
            Ok(())
        }
        DebugCommand::Ls {
            session,
            path,
            json,
        } => {
            let session = Session::resolve(ui, command, session).await?;
            let res = session.list(&path, "Failed to list directory").await?;
            if json {
                return print_json(ui, &res);
            }
            for entry in res["entries"].as_array().into_iter().flatten() {
                let kind = text(entry, "kind", "?");
                let name = text(entry, "name", "?");
                let suffix = if kind == "dir" { "/" } else { "" };
                writeln!(ui.stdout(), "{kind:7} {name}{suffix}")?;
            }
            warn_truncated(ui, &res, "the list")?;
            Ok(())
        }
        DebugCommand::Rebuild {
            session,
            targets,
            timeout,
            json,
        } => {
            let session = Session::resolve(ui, command, session).await?;
            let body = json!({ "targets": targets, "timeout_secs": timeout });
            debug_rebuild(ui, &session, &body, json).await
        }
        DebugCommand::Checkpoint { session, json } => {
            let session = Session::resolve(ui, command, session).await?;
            let failed = "Failed to create checkpoint";
            let res = session.change("checkpoint", &json!({}), failed).await?;
            if json {
                return print_json(ui, &res);
            }
            let id = text(&res, "checkpoint_id", "?");
            writeln!(ui.stdout(), "Saved checkpoint {id}")?;
            Ok(())
        }
        DebugCommand::Reset {
            session,
            checkpoint_id,
            json,
        } => {
            let session = Session::resolve(ui, command, session).await?;
            let body = json!({ "checkpoint_id": checkpoint_id });
            let failed = "Failed to reset debug session";
            let res = session.change("reset", &body, failed).await?;
            if json {
                return print_json(ui, &res);
            }
            let state = text(&res, "reset_to", "initial");
            writeln!(ui.status(), "Reset debug VM to {state}")?;
            Ok(())
        }
        DebugCommand::Diff { session, json } => {
            let session = Session::resolve(ui, command, session).await?;
            let res = session.diff("Failed to get diff").await?;
            if json {
                return print_json(ui, &res);
            }
            if let Some(diff) = res["diff"].as_str() {
                write!(ui.stdout(), "{}", for_stdout(diff))?;
            }
            warn_truncated(ui, &res, "the diff")?;
            Ok(())
        }
        DebugCommand::Apply { session } => {
            let args = command.string_args();
            if args
                .iter()
                .any(|arg| arg == "--token" || arg.starts_with("--token="))
            {
                return Err(user_error(
                    "`apply` changes the repo, whose operation log would record the token",
                )
                .hinted("Pass it in `SHELTER_DEBUG_TOKEN`."));
            }
            debug_apply(ui, command, session).await
        }
        DebugCommand::Promote {
            session,
            description,
            effects,
            json,
        } => {
            let session = Session::resolve(ui, command, session).await?;
            let body = json!({ "description": description, "run_effects": effects });
            let failed = "Failed to promote debug session";
            let res = session.change("promote", &body, failed).await?;
            if json {
                return print_json(ui, &res);
            }
            writeln!(
                ui.status(),
                "Promoted to scratch run #{}: {}",
                res["scratch_run_id"],
                text(&res, "url", "")
            )?;
            if res["jj_bring_back_command"].is_string() {
                let command = text(&res, "jj_bring_back_command", "");
                writeln!(ui.hint_default(), "Bring back locally: {command}")?;
            }
            Ok(())
        }
        DebugCommand::Shell { session, drv } => {
            let session = Session::resolve(ui, command, session).await?;
            net(debug_shell(&session, drv.as_deref())).await
        }
        DebugCommand::Stop { session } => {
            let session = Session::resolve(ui, command, session).await?;
            let stopped = session.client.ci_debug_stop(session.job_id, &session.id);
            answer(stopped, "Failed to stop debug session").await?;
            DebugSessionCache::forget(&session.id);
            writeln!(ui.status(), "Stopped debug session {}.", session.id)?;
            Ok(())
        }
    }
}

async fn debug_start(
    ui: &Ui,
    client: &Client,
    job_id: i64,
    json: bool,
) -> Result<(), CommandError> {
    let started = net(client.ci_debug_start(job_id)).await.map_err(|err| {
        let full = is_server_error(&err, "debug_quota_user");
        let error = user_error_with_message("Failed to start debug VM", err);
        if full {
            error.hinted(format!(
                "`shl ci debug list {job_id}` shows your sessions, and `shl ci debug stop` ends \
                 one."
            ))
        } else {
            error
        }
    })?;
    if let Some(sid) = started["session_id"].as_str() {
        DebugSessionCache::remember(sid, client.server(), client.project_path(), job_id);
    }
    if json {
        return print_json(ui, &started);
    }
    if let Some(notice) = started["notice"].as_str() {
        writeln!(ui.warning_default(), "{notice}")?;
    }
    let sid = text(&started, "session_id", "?");
    writeln!(
        ui.stdout(),
        "Started debug session {sid} (mode: {}, workspace: {})",
        text(&started, "mode", "?"),
        text(&started, "workspace", "/workspace"),
    )?;
    write_list(
        &mut ui.stdout(),
        "Preserved build dirs:",
        &started["build_dirs"],
    )?;
    writeln!(
        ui.hint_default(),
        "Run commands with `shl ci debug exec {sid} -- <cmd...>` or attach with `shl ci debug shell {sid}`."
    )?;
    Ok(())
}

async fn debug_list(ui: &Ui, client: &Client, job_id: i64, json: bool) -> Result<(), CommandError> {
    let sessions = client.ci_debug_sessions(job_id);
    let sessions = answer(sessions, "Failed to list debug sessions").await?;
    for session in sessions.as_array().into_iter().flatten() {
        if let (Some(sid), Some(path), Some(job)) = (
            session["session_id"].as_str(),
            session["project_path"].as_str(),
            session["job_id"].as_i64(),
        ) {
            DebugSessionCache::remember(sid, client.server(), path, job);
        }
    }
    if json {
        return print_json(ui, &sessions);
    }
    for session in sessions.as_array().into_iter().flatten() {
        writeln!(
            ui.stdout(),
            "{}  job {} of {}  {}, until {}",
            text(session, "session_id", "?"),
            session["job_id"],
            text(session, "project_path", "?"),
            text(session, "status", "?"),
            text(session, "expires_at", "?"),
        )?;
    }
    Ok(())
}

/// Runs the command of `body`, and ends `shl` with its exit code.
async fn debug_exec(
    ui: &Ui,
    session: &Session,
    body: &Value,
    json: bool,
) -> Result<(), CommandError> {
    let res = session.run("exec", body, "Debug exec failed").await?;
    let exit_code = res["exit_code"].as_i64();
    let timed_out = res["timed_out"].as_bool().unwrap_or(false);
    set_exit_code(match exit_code {
        Some(code) => u8::try_from(code).unwrap_or(1),
        None if timed_out => TIMED_OUT,
        None => 1,
    });
    if json {
        return print_json(ui, &res);
    }
    let stdout = res["stdout"].as_str().unwrap_or("");
    write!(ui.stdout(), "{}", for_stdout(stdout))?;
    let stderr = res["stderr"].as_str().unwrap_or("");
    write!(ui.stderr(), "{}", for_stderr(stderr))?;
    warn_truncated(ui, &res, "the output")?;
    if timed_out {
        writeln!(ui.warning_default(), "The command ran out of time.")?;
    } else if exit_code.is_none() {
        writeln!(ui.warning_default(), "A signal ended the command.")?;
    }
    Ok(())
}

async fn debug_rebuild(
    ui: &Ui,
    session: &Session,
    body: &Value,
    json: bool,
) -> Result<(), CommandError> {
    let res = session
        .run("rebuild", body, "Offline rebuild failed")
        .await?;
    let passed = res["passed"].as_bool().unwrap_or(false);
    if json {
        set_exit_code(u8::from(!passed));
        return print_json(ui, &res);
    }
    let log = res["log"].as_str().unwrap_or("");
    if !log.is_empty() {
        writeln!(ui.stdout(), "{}", for_stdout(log))?;
    }
    if !passed {
        return Err(user_error(format!(
            "Offline rebuild ended with status '{}'",
            text(&res, "status", "failed")
        )));
    }
    writeln!(ui.status(), "Offline rebuild passed.")?;
    Ok(())
}

/// The body of `ci_debug_write` that writes `bytes`.
fn file_body(bytes: Vec<u8>) -> Value {
    match String::from_utf8(bytes) {
        Ok(text) => json!({ "content": text, "encoding": "utf8" }),
        Err(err) => {
            json!({ "content": BASE64_STD.encode(err.as_bytes()), "encoding": "base64" })
        }
    }
}

/// The content of a file that `ci_debug_read` answered.
fn file_bytes(file: &Value, path: &str) -> Result<Vec<u8>, CommandError> {
    let content = file["content"]
        .as_str()
        .ok_or_else(|| user_error(format!("The server sent no content for {path}")))?;
    if file["encoding"].as_str() == Some("base64") {
        return BASE64_STD
            .decode(content)
            .map_err(|err| user_error(format!("Invalid base64 for {path}: {err}")));
    }
    Ok(content.as_bytes().to_vec())
}

/// A changed path of the workspace of a debug VM, compared with its source.
#[derive(Debug, Deserialize)]
struct Change {
    path: String,
    /// `added`, `modified` or `removed`.
    kind: String,
    /// `file` or `symlink`: what the workspace has, or the source for a removed path.
    #[serde(rename = "type")]
    file_type: String,
    #[serde(default)]
    executable: bool,
    /// Of a symlink.
    target: Option<String>,
}

/// Reads the changed files of a debug session.
struct ChangedFiles<'a> {
    session: &'a Session,
    /// The entries of the folders of `/source` that were listed.
    source: BTreeMap<String, Value>,
}

impl ChangedFiles<'_> {
    async fn file(&self, path: &str) -> Result<Vec<u8>, CommandError> {
        let shown = one_line(path);
        let failed = format!("Failed to fetch {shown}");
        file_bytes(&self.session.read(path, failed).await?, &shown)
    }

    /// What the workspace has at a changed path.
    async fn new_entry(&self, change: &Change) -> Result<Option<Entry>, CommandError> {
        if change.kind == "removed" {
            return Ok(None);
        }
        if change.file_type == "symlink" {
            let target = change.target.clone();
            return Ok(Some(Entry::Symlink(target.ok_or_else(|| {
                user_error(format!("{} has no target", one_line(&change.path)))
            })?)));
        }
        Ok(Some(Entry::File {
            contents: self.file(&format!("/workspace/{}", change.path)).await?,
            executable: change.executable,
        }))
    }

    /// The type and mode of `path` as `lstat` gives them, or `None` without such a file.
    async fn mode(&self, path: &str) -> Result<Option<u64>, CommandError> {
        let body = json!({ "argv": ["stat", "-c", "%f", "--", path] });
        let failed = format!("Failed to look at {}", one_line(path));
        let read = self.session.run("exec", &body, failed).await?;
        let mode = read["stdout"].as_str().unwrap_or_default().trim();
        Ok(u64::from_str_radix(mode, 16)
            .ok()
            .filter(|_| read["exit_code"].as_i64() == Some(0)))
    }

    /// What the source has at a changed path.
    async fn base_entry(&mut self, change: &Change) -> Result<Option<Entry>, CommandError> {
        if change.kind == "added" {
            return Ok(None);
        }
        let (dir, name) = match change.path.rsplit_once('/') {
            Some((dir, name)) => (format!("/source/{dir}"), name),
            None => ("/source".to_owned(), change.path.as_str()),
        };
        if !self.source.contains_key(&dir) {
            let failed = format!("Failed to list {}", one_line(&dir));
            let listed = self.session.list(&dir, failed).await?;
            self.source.insert(dir.clone(), listed);
        }
        let entries = self.source[&dir]["entries"].as_array();
        let entry = entries
            .into_iter()
            .flatten()
            .find(|entry| entry["name"].as_str() == Some(name));
        let path = format!("/source/{}", change.path);
        let (mode, symlink) = match entry {
            Some(entry) => (entry["mode"].as_u64(), entry["kind"] == "symlink"),
            // The server cuts the list of a large folder.
            None if self.source[&dir]["truncated"] == true => {
                let mode = self.mode(&path).await?;
                (mode, mode.is_some_and(|mode| mode & 0o170_000 == 0o120_000))
            }
            None => (None, false),
        };
        let Some(mode) = mode else {
            return Err(user_error(format!("{} is missing", one_line(&path))));
        };
        if !symlink {
            return Ok(Some(Entry::File {
                executable: mode & 0o111 != 0,
                contents: self.file(&path).await?,
            }));
        }
        let body = json!({ "argv": ["readlink", "-n", "--", path] });
        let failed = "Failed to read a symlink";
        let read = self.session.run("exec", &body, failed).await?;
        match (read["exit_code"].as_i64(), read["stdout"].as_str()) {
            (Some(0), Some(target)) => Ok(Some(Entry::Symlink(target.to_owned()))),
            _ => Err(user_error(format!(
                "Failed to read the symlink {}",
                one_line(&path)
            ))),
        }
    }
}

/// Writes the edits of a debug VM to the working copy, all of them or none ([`apply::apply`]).
async fn debug_apply(
    ui: &Ui,
    command: &CommandHelper,
    session: DebugSessionArgs,
) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let session = Session::resolve(ui, command, session).await?;
    let diff = session.diff("Failed to inspect workspace diff").await?;
    if diff["changes_truncated"].as_bool().unwrap_or(false) {
        return Err(user_error("The debug VM has too many changes to apply"));
    }
    let changes: Vec<Change> = serde_json::from_value(diff["changes"].clone())
        .map_err(|err| user_error_with_message("The server sent a malformed diff", err))?;
    if changes.is_empty() {
        writeln!(ui.status(), "No changes in debug VM /workspace.")?;
        return Ok(());
    }
    if changes.iter().all(|change| change.kind == "removed") {
        let removed: BTreeSet<&str> = changes.iter().map(|change| &*change.path).collect();
        let wc = workspace_command
            .get_wc_commit_id()
            .ok_or_else(|| user_error("This workspace has no working copy"))?;
        let store = workspace_command.repo().store();
        let tree = store.get_commit_async(wc).await?.tree();
        let kept = tree
            .entries()
            .any(|(path, _)| !removed.contains(path.as_internal_file_string()));
        if !kept {
            return Err(user_error(
                "The workspace of the debug VM is empty; refusing to delete every file",
            ));
        }
    }

    // Everything is here before the first file changes.
    let mut files = ChangedFiles {
        session: &session,
        source: BTreeMap::new(),
    };
    let mut edits = Vec::with_capacity(changes.len());
    for change in &changes {
        edits.push(Edit {
            path: change.path.clone(),
            base: files.base_entry(change).await?,
            new: files.new_entry(change).await?,
        });
    }
    let applied = apply::apply(workspace_command.workspace_root(), &edits).map_err(|failure| {
        let message = plain(&format!("{:#}", failure.error));
        if failure.changed.is_empty() {
            return user_error(format!("Nothing was applied: {message}"))
                .hinted("`shl ci debug diff` shows the edits.");
        }
        let changed = failure
            .changed
            .iter()
            .map(|path| one_line(path))
            .join("\n  ");
        user_error(format!(
            "The edits were applied in part: {message}\nThese files changed, and could not be \
             changed back:\n  {changed}"
        ))
        .hinted("`jj diff` shows what changed, and `jj undo` brings the files back.")
    })?;
    for change in &changes {
        writeln!(
            ui.status(),
            "{:8} {}",
            one_line(&change.kind),
            one_line(&change.path)
        )?;
    }
    writeln!(
        ui.status(),
        "Applied {applied} file(s) from debug session {} to working copy.",
        session.id
    )?;
    Ok(())
}

/// Attaches the terminal to a shell in a debug VM until either side ends it. Runs inside [`net`].
async fn debug_shell(session: &Session, drv_env: Option<&str>) -> Result<(), CommandError> {
    let mut size = crossterm::terminal::size().unwrap_or((100, 30));
    let socket = session
        .client
        .ci_debug_tty(session.job_id, &session.id, size.0, size.1, drv_env)
        .await
        .map_err(|err| user_error_with_message("Failed to connect to debug TTY", err))?;

    struct RawModeGuard;
    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
    let interactive = std::io::stdin().is_terminal();
    let _raw =
        (interactive && crossterm::terminal::enable_raw_mode().is_ok()).then_some(RawModeGuard);

    let (mut ws_tx, mut ws_rx) = socket.split();
    let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    // A read of stdin blocks, and can't be cancelled.
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 1024];
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            if in_tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut stdin_open = true;
    let mut resize = tokio::time::interval(Duration::from_millis(250));
    let mut stdout = std::io::stdout();
    let lost = || user_error("The connection to the debug TTY was lost");
    loop {
        tokio::select! {
            chunk = in_rx.recv(), if stdin_open => {
                // The end of piped input is that of the shell's, whose output is still to come.
                stdin_open = chunk.is_some();
                let bytes = chunk.unwrap_or_else(|| vec![0x04]);
                ws_tx.send(WsMessage::Binary(bytes.into())).await.map_err(|_| lost())?;
            }
            _ = resize.tick(), if interactive => {
                if let Ok(now) = crossterm::terminal::size() && now != size {
                    size = now;
                    let frame = json!({ "type": "resize", "cols": size.0, "rows": size.1 });
                    let frame = WsMessage::Text(frame.to_string().into());
                    ws_tx.send(frame).await.map_err(|_| lost())?;
                }
            }
            msg = ws_rx.next() => {
                let txt = match msg {
                    Some(Ok(WsMessage::Text(txt))) => txt,
                    Some(Ok(WsMessage::Close(_))) => return Ok(()),
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => return Err(lost()),
                };
                let Ok(frame) = serde_json::from_str::<Value>(&txt) else {
                    continue;
                };
                match frame["type"].as_str() {
                    Some("stdout") => {
                        // The shell draws the terminal, as over SSH.
                        stdout.write_all(frame["data"].as_str().unwrap_or("").as_bytes())?;
                        stdout.flush()?;
                    }
                    Some("exit") => {
                        let code = frame["code"].as_u64().and_then(|code| u8::try_from(code).ok());
                        set_exit_code(code.unwrap_or(1));
                        return Ok(());
                    }
                    Some("error") => {
                        let message = text(&frame, "message", "unknown error");
                        return Err(user_error(format!("Debug TTY error: {message}")));
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prints_only_what_is_new_of_a_log() {
        assert_eq!(new_output("", "a\n"), "a\n");
        assert_eq!(new_output("a\n", "a\nb\n"), "b\n");
        assert_eq!(new_output("a\n", "a\n"), "");
        assert_eq!(new_output("Preparing…", "building\n"), "building\n");
        let line = |n| format!("line {n} of a long build log\n");
        let printed: String = (0..100).map(line).collect();
        let log: String = (50..101).map(line).collect();
        let log = format!("[Earlier output truncated]\n{log}");
        assert_eq!(new_output(&printed, &log), line(100));
    }

    #[test]
    fn forgets_the_oldest_session_first() {
        let mut cache = DebugSessionCache::default();
        for n in 0..65 {
            cache.sessions.insert(
                format!("{:03}", 999 - n),
                CachedDebugSession {
                    server: String::new(),
                    project_path: String::new(),
                    job_id: 1,
                    remembered_at: n,
                },
            );
        }
        cache.evict();
        assert_eq!(cache.sessions.len(), 64);
        assert!(!cache.sessions.contains_key("999"));
        assert!(cache.sessions.contains_key("935"));
    }
}
