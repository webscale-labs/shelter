//! `shl ci`: run ephemeral scratch checks, inspect failed CI jobs, and drive isolated failed-build
//! debug VMs (`agent-docs/nix-forge-plan.md` §7 & `agent-docs/nix-forge-ux-plan.md` §6.4).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use futures::{SinkExt as _, StreamExt as _};
use jj_cli::cli_util::{CommandHelper, RevisionArg};
use jj_cli::command_error::{CommandError, user_error, user_error_with_message};
use jj_cli::ui::Ui;
use jj_lib::object_id::ObjectId as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use crate::RemoteArg;
use crate::client::Client;
use crate::credentials::config_path;
use crate::fsutil;
use crate::push;
use crate::remotes;
use crate::runtime::net;
use crate::servers;

#[derive(clap::Subcommand, Clone, Debug)]
pub(crate) enum CiCommand {
    /// Run a scratch CI check (and optionally dry-run effects) on a working copy commit
    Run(RunArgs),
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
    /// Return immediately after queueing instead of streaming status and log output
    #[arg(long)]
    detach: bool,
    #[command(flatten)]
    remote: RemoteArg,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct DebugTargetArgs {
    /// Project reference (URL, `ALIAS:owner/name`, or `owner/name`; defaults to current repo remote)
    #[arg(long = "project", env = "SHELTER_PROJECT")]
    project: Option<String>,
    /// Optional job-scoped `shld_` debug token
    #[arg(long = "token", env = "SHELTER_DEBUG_TOKEN")]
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
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ScratchRunResponse {
    pub id: i64,
    pub status: String,
    pub log: Option<String>,
    pub url: String,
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

    fn save(&self) {
        if let Ok(path) = Self::path()
            && let Ok(bytes) = serde_json::to_vec_pretty(self)
        {
            let _ = fsutil::write_atomic(&path, &bytes);
        }
    }

    fn remember(session_id: &str, server: &str, project_path: &str, job_id: i64) {
        let mut cache = Self::load();
        cache.sessions.insert(
            session_id.to_owned(),
            CachedDebugSession {
                server: server.to_owned(),
                project_path: project_path.to_owned(),
                job_id,
            },
        );
        // Keep cache bounded to the most recent 64 entries.
        while cache.sessions.len() > 64 {
            if let Some(first_key) = cache.sessions.keys().next().cloned() {
                cache.sessions.remove(&first_key);
            } else {
                break;
            }
        }
        cache.save();
    }

    fn forget(session_id: &str) {
        let mut cache = Self::load();
        if cache.sessions.remove(session_id).is_some() {
            cache.save();
        }
    }
}

async fn resolve_client_for_target(
    ui: &mut Ui,
    command: &CommandHelper,
    target: &DebugTargetArgs,
) -> Result<Client, CommandError> {
    let mut client = if let Some(ref project_ref) = target.project {
        let url = servers::project_url(project_ref).map_err(user_error)?;
        let (server, path) = crate::client::split_project_url(&url).map_err(user_error)?;
        Client::new(&server, &path).map_err(user_error)?
    } else {
        let ws = command.workspace_helper_no_snapshot(ui).await?;
        let (_, entry) = remotes::RemotesFile::for_workspace(&ws)?
            .resolve(target.remote.name())
            .map_err(user_error)?;
        entry.client().map_err(user_error)?
    };
    if let Some(tok) = target
        .token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        client = client.with_bearer_token(tok.to_owned());
    }
    Ok(client)
}

async fn resolve_session_client(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &DebugSessionArgs,
) -> Result<(Client, i64), CommandError> {
    let cached = DebugSessionCache::load()
        .sessions
        .remove(&args.session_id);
    if args.target.project.is_none()
        && let Some(entry) = cached
    {
        let mut client = Client::new(&entry.server, &entry.project_path).map_err(user_error)?;
        if let Some(tok) = args
            .target
            .token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            client = client.with_bearer_token(tok.to_owned());
        }
        return Ok((client, args.job_id.unwrap_or(entry.job_id)));
    }
    let job_id = args.job_id.ok_or_else(|| {
        user_error(format!(
            "Session {:?} was not found in local cache; pass `--job <job-id>` (and `--project <owner/name>` if outside the repo)",
            args.session_id
        ))
    })?;
    let client = resolve_client_for_target(ui, command, &args.target).await?;
    Ok((client, job_id))
}

fn print_json(ui: &mut Ui, value: &Value) -> Result<(), CommandError> {
    let pretty = serde_json::to_string_pretty(value)
        .map_err(|err| user_error(format!("JSON encode failed: {err}")))?;
    writeln!(ui.stdout(), "{pretty}")?;
    Ok(())
}

pub(crate) async fn cmd_ci(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: CiCommand,
) -> Result<(), CommandError> {
    match subcommand {
        CiCommand::Run(args) => cmd_run(ui, command, &args).await,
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
    let client = resolve_client_for_target(ui, command, &args.target).await?;
    let (predicate_kind, predicate_value) = if let Some(max_mib) = args.max_closure_delta {
        ("closure_delta", format!("{max_mib}"))
    } else if let Some(ref cve) = args.no_cve {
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
    let mut run: Value = net(client.post_project_json("ci/bisect", &body))
        .await
        .map_err(|err| user_error_with_message("Failed to start bisect run", err))?;

    let run_id = run.get("id").and_then(Value::as_i64).unwrap_or(0);
    if !args.detach {
        let mut printed_steps = 0usize;
        loop {
            if !args.json
                && let Some(steps) = run.get("steps").and_then(Value::as_array)
            {
                for step in steps.iter().skip(printed_steps) {
                    let num = step.get("step").and_then(Value::as_i64).unwrap_or(0);
                    let commit = step.get("commitId").and_then(Value::as_str).unwrap_or("");
                    let short = &commit[..commit.len().min(12)];
                    let outcome = step.get("outcome").and_then(Value::as_str).unwrap_or("?");
                    let cached = step
                        .get("reusedCache")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let detail = step.get("detail").and_then(Value::as_str).unwrap_or("");
                    writeln!(
                        ui.status(),
                        "  step #{num}: {short} -> {outcome}{} ({detail})",
                        if cached { " [cached]" } else { "" }
                    )?;
                }
                printed_steps = steps.len();
            }
            let status = run.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "found" | "not_found" | "failed" | "cancelled") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
            run = net(client.get_project_json(&format!("ci/bisect/{run_id}")))
                .await
                .map_err(|err| user_error_with_message("Failed to poll bisect run", err))?;
        }
    }

    if args.json {
        writeln!(
            ui.stdout(),
            "{}",
            serde_json::to_string_pretty(&run).unwrap_or_else(|_| "{}".to_owned())
        )?;
        return Ok(());
    }

    let status = run.get("status").and_then(Value::as_str).unwrap_or("unknown");
    writeln!(ui.stdout(), "Bisect #{run_id}: {status}")?;
    if let Some(summary) = run.get("summary").and_then(Value::as_str) {
        writeln!(ui.stdout(), "  {summary}")?;
    }
    if let Some(culprit) = run.get("culpritCommit").and_then(Value::as_str) {
        writeln!(ui.stdout(), "  culprit: {culprit}")?;
    }
    if let Some(parent) = run.get("culpritParent").and_then(Value::as_str) {
        writeln!(ui.stdout(), "  parent:  {parent}")?;
    }
    Ok(())
}

async fn cmd_run(ui: &mut Ui, command: &CommandHelper, args: &RunArgs) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let commit = workspace_command
        .resolve_single_rev(ui, &args.revision)
        .await?;
    let commit_id = commit.id().clone();
    let change_hex = hex::encode(commit.change_id().as_bytes());
    let commit_hex = hex::encode(commit_id.as_bytes());

    let repo_path = workspace_command.repo_path().to_path_buf();
    let (remote_name, mut entry) = remotes::RemotesFile::for_workspace(&workspace_command)?
        .resolve(args.remote.name())
        .map_err(user_error)?;

    // Upload the commit's pack objects without creating any bookmark or proposal ref.
    let _packs = push::upload_head(
        ui,
        workspace_command.repo().as_ref(),
        &repo_path,
        &remote_name,
        &mut entry,
        &commit_id,
        false,
    )
    .await?;

    let client = entry.client().map_err(user_error)?;
    let payload = CreateScratchPayload {
        commit_id: commit_hex,
        change_id: change_hex,
        run_effects: args.effects,
    };
    let created = net(client.create_scratch_run(&payload))
        .await
        .map_err(|err| user_error_with_message("Failed to start scratch run", err))?;

    writeln!(
        ui.status(),
        "Started scratch run #{} ({}): {}",
        created.id,
        created.status,
        created.url
    )?;

    if args.detach {
        return Ok(());
    }

    let mut printed_len = 0usize;
    loop {
        let current = net(client.get_scratch_run(created.id))
            .await
            .map_err(|err| user_error_with_message("Failed to poll scratch run", err))?;
        if let Some(log) = &current.log
            && log.len() > printed_len
        {
            write!(ui.stdout(), "{}", &log[printed_len..])?;
            let _ = ui.stdout().flush();
            printed_len = log.len();
        }
        match current.status.as_str() {
            "passed" => {
                writeln!(ui.status(), "Scratch run #{} passed.", current.id)?;
                return Ok(());
            }
            "failed" | "timed_out" | "error" | "superseded" => {
                return Err(user_error(format!(
                    "Scratch run #{} ended with status '{}': {}",
                    current.id, current.status, current.url
                )));
            }
            _ => {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

async fn cmd_inspect(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &InspectArgs,
) -> Result<(), CommandError> {
    let client = resolve_client_for_target(ui, command, &args.target).await?;
    let ctx = net(client.ci_failure_context(args.job_id))
        .await
        .map_err(|err| user_error_with_message("Failed to inspect CI job", err))?;
    if args.json {
        return print_json(ui, &ctx);
    }
    let mut out = ui.stdout();
    writeln!(
        out,
        "Job #{} ({}) — {} @ {}",
        ctx["job_id"],
        ctx["kind"].as_str().unwrap_or("?"),
        ctx["status"].as_str().unwrap_or("?"),
        ctx["commit_id"].as_str().unwrap_or("?"),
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
    if let Some(dirs) = ctx["build_dirs"].as_array()
        && !dirs.is_empty()
    {
        writeln!(out, "Preserved build dirs:")?;
        for d in dirs {
            if let Some(s) = d.as_str() {
                writeln!(out, "  {s}")?;
            }
        }
    }
    if let Some(drvs) = ctx["failed_drvs"].as_array()
        && !drvs.is_empty()
    {
        writeln!(out, "Failed derivations:")?;
        for drv in drvs {
            writeln!(
                out,
                "  - {} (phase: {}) {}",
                drv["label"].as_str().unwrap_or("?"),
                drv["phase"].as_str().unwrap_or("-"),
                drv["drv_path"].as_str().unwrap_or(""),
            )?;
        }
    }
    if let Some(diags) = ctx["diagnostics"].as_array()
        && !diags.is_empty()
    {
        writeln!(out, "\nDiagnostics:")?;
        for d in diags {
            if let Some(s) = d.as_str() {
                writeln!(out, "  {s}")?;
            }
        }
    }
    if let Some(hint) = ctx["hint"].as_str() {
        writeln!(out, "\nHint: {hint}")?;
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
            json: as_json,
            target,
        } => {
            let client = resolve_client_for_target(ui, command, &target).await?;
            let started = net(client.ci_debug_start(job_id))
                .await
                .map_err(|err| user_error_with_message("Failed to start debug VM", err))?;
            if let Some(sid) = started["session_id"].as_str() {
                DebugSessionCache::remember(sid, client.server(), client.project_path(), job_id);
            }
            if as_json {
                return print_json(ui, &started);
            }
            let sid = started["session_id"].as_str().unwrap_or("?");
            writeln!(
                ui.stdout(),
                "Started debug session {sid} (mode: {}, workspace: {})",
                started["mode"].as_str().unwrap_or("?"),
                started["workspace"].as_str().unwrap_or("/workspace"),
            )?;
            if let Some(dirs) = started["build_dirs"].as_array()
                && !dirs.is_empty()
            {
                writeln!(ui.stdout(), "Preserved build dirs:")?;
                for d in dirs {
                    if let Some(s) = d.as_str() {
                        writeln!(ui.stdout(), "  {s}")?;
                    }
                }
            }
            writeln!(
                ui.hint_default(),
                "Run commands with `shl ci debug exec {sid} -- <cmd...>` or attach with `shl ci debug shell {sid}`."
            )?;
            Ok(())
        }
        DebugCommand::Exec {
            session,
            drv,
            cwd,
            timeout,
            json: as_json,
            cmd,
        } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let body = json!({
                "argv": cmd,
                "cwd": cwd,
                "drv_env": drv,
                "timeout_secs": timeout,
            });
            let res = net(client.ci_debug_exec(job_id, &session.session_id, &body))
                .await
                .map_err(|err| user_error_with_message("Debug exec failed", err))?;
            if as_json {
                return print_json(ui, &res);
            }
            if let Some(stdout) = res["stdout"].as_str()
                && !stdout.is_empty()
            {
                write!(ui.stdout(), "{stdout}")?;
            }
            if let Some(stderr) = res["stderr"].as_str()
                && !stderr.is_empty()
            {
                write!(ui.stderr(), "{stderr}")?;
            }
            let exit_code = res["exit_code"].as_i64();
            if exit_code != Some(0) {
                return Err(user_error(format!(
                    "Remote command exited with status {}",
                    exit_code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
                )));
            }
            Ok(())
        }
        DebugCommand::Read {
            session,
            path,
            json: as_json,
        } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let res = net(client.ci_debug_read(job_id, &session.session_id, &path))
                .await
                .map_err(|err| user_error_with_message("Failed to read file", err))?;
            if as_json {
                return print_json(ui, &res);
            }
            let encoding = res["encoding"].as_str().unwrap_or("utf8");
            let content = res["content"].as_str().unwrap_or("");
            if encoding == "base64" {
                let bytes = BASE64_STD
                    .decode(content)
                    .map_err(|err| user_error(format!("Invalid base64 payload: {err}")))?;
                ui.stdout().write_all(&bytes)?;
            } else {
                write!(ui.stdout(), "{content}")?;
            }
            Ok(())
        }
        DebugCommand::Write {
            session,
            path,
            from_file,
            content,
            json: as_json,
        } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let (encoding, payload) = if let Some(local) = from_file {
                let bytes = std::fs::read(&local).map_err(|err| {
                    user_error_with_message(format!("Failed to read {}", local.display()), err)
                })?;
                match String::from_utf8(bytes) {
                    Ok(text) => ("utf8", text),
                    Err(err) => ("base64", BASE64_STD.encode(err.into_bytes())),
                }
            } else if let Some(text) = content {
                ("utf8", text)
            } else {
                use std::io::Read as _;
                let mut buf = Vec::new();
                std::io::stdin()
                    .read_to_end(&mut buf)
                    .map_err(|err| user_error_with_message("Failed to read stdin", err))?;
                match String::from_utf8(buf) {
                    Ok(text) => ("utf8", text),
                    Err(err) => ("base64", BASE64_STD.encode(err.into_bytes())),
                }
            };
            let body = json!({ "content": payload, "encoding": encoding });
            let res = net(client.ci_debug_write(job_id, &session.session_id, &path, &body))
                .await
                .map_err(|err| user_error_with_message("Failed to write file", err))?;
            if as_json {
                return print_json(ui, &res);
            }
            writeln!(
                ui.status(),
                "Wrote {} bytes to {}",
                res["bytes_written"],
                res["path"].as_str().unwrap_or(&path)
            )?;
            Ok(())
        }
        DebugCommand::Ls {
            session,
            path,
            json: as_json,
        } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let res = net(client.ci_debug_list(job_id, &session.session_id, &path))
                .await
                .map_err(|err| user_error_with_message("Failed to list directory", err))?;
            if as_json {
                return print_json(ui, &res);
            }
            if let Some(entries) = res["entries"].as_array() {
                for entry in entries {
                    let kind = entry["kind"].as_str().unwrap_or("?");
                    let name = entry["name"].as_str().unwrap_or("?");
                    let suffix = if kind == "dir" { "/" } else { "" };
                    writeln!(ui.stdout(), "{kind:7} {name}{suffix}")?;
                }
            }
            Ok(())
        }
        DebugCommand::Rebuild {
            session,
            targets,
            timeout,
            json: as_json,
        } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let body = json!({ "targets": targets, "timeout_secs": timeout });
            let res = net(client.ci_debug_rebuild(job_id, &session.session_id, &body))
                .await
                .map_err(|err| user_error_with_message("Offline rebuild failed", err))?;
            if as_json {
                return print_json(ui, &res);
            }
            if let Some(log) = res["log"].as_str()
                && !log.is_empty()
            {
                writeln!(ui.stdout(), "{log}")?;
            }
            let passed = res["passed"].as_bool().unwrap_or(false);
            if passed {
                writeln!(ui.status(), "Offline rebuild passed.")?;
                Ok(())
            } else {
                Err(user_error(format!(
                    "Offline rebuild ended with status '{}'",
                    res["status"].as_str().unwrap_or("failed")
                )))
            }
        }
        DebugCommand::Checkpoint {
            session,
            json: as_json,
        } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let res = net(client.ci_debug_checkpoint(job_id, &session.session_id))
                .await
                .map_err(|err| user_error_with_message("Failed to create checkpoint", err))?;
            if as_json {
                return print_json(ui, &res);
            }
            writeln!(
                ui.stdout(),
                "Saved checkpoint {}",
                res["checkpoint_id"].as_str().unwrap_or("?")
            )?;
            Ok(())
        }
        DebugCommand::Reset {
            session,
            checkpoint_id,
            json: as_json,
        } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let res = net(client.ci_debug_reset(
                job_id,
                &session.session_id,
                checkpoint_id.as_deref(),
            ))
            .await
            .map_err(|err| user_error_with_message("Failed to reset debug session", err))?;
            if as_json {
                return print_json(ui, &res);
            }
            writeln!(
                ui.status(),
                "Reset debug VM to {}",
                res["reset_to"].as_str().unwrap_or("initial")
            )?;
            Ok(())
        }
        DebugCommand::Diff {
            session,
            json: as_json,
        } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let res = net(client.ci_debug_diff(job_id, &session.session_id))
                .await
                .map_err(|err| user_error_with_message("Failed to get diff", err))?;
            if as_json {
                return print_json(ui, &res);
            }
            if let Some(diff) = res["diff"].as_str() {
                write!(ui.stdout(), "{diff}")?;
            }
            Ok(())
        }
        DebugCommand::Apply { session } => {
            let workspace_command = command.workspace_helper(ui).await?;
            let root = workspace_command.workspace_root().to_path_buf();
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let diff = net(client.ci_debug_diff(job_id, &session.session_id))
                .await
                .map_err(|err| user_error_with_message("Failed to inspect workspace diff", err))?;
            let changes = diff["changes"].as_array().cloned().unwrap_or_default();
            if changes.is_empty() {
                writeln!(ui.status(), "No changes in debug VM /workspace.")?;
                return Ok(());
            }
            let mut applied = 0usize;
            for change in changes {
                let Some(rel) = change["path"].as_str() else {
                    continue;
                };
                if rel.starts_with('/') || rel.split('/').any(|s| s == "..") {
                    return Err(user_error(format!("Refusing unsafe relative path {rel:?}")));
                }
                let kind = change["kind"].as_str().unwrap_or("modified");
                let dest = root.join(rel);
                if kind == "removed" {
                    if dest.exists() {
                        std::fs::remove_file(&dest).map_err(|err| {
                            user_error_with_message(format!("Failed to remove {rel}"), err)
                        })?;
                    }
                } else {
                    let remote_path = format!("/workspace/{rel}");
                    let file = net(client.ci_debug_read(job_id, &session.session_id, &remote_path))
                        .await
                        .map_err(|err| {
                            user_error_with_message(format!("Failed to fetch {rel}"), err)
                        })?;
                    let bytes = if file["encoding"].as_str() == Some("base64") {
                        BASE64_STD
                            .decode(file["content"].as_str().unwrap_or(""))
                            .map_err(|err| user_error(format!("Invalid base64 for {rel}: {err}")))?
                    } else {
                        file["content"].as_str().unwrap_or("").as_bytes().to_vec()
                    };
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent).map_err(|err| {
                            user_error_with_message(
                                format!("Failed to create parent directory for {rel}"),
                                err,
                            )
                        })?;
                    }
                    std::fs::write(&dest, bytes).map_err(|err| {
                        user_error_with_message(format!("Failed to write {rel}"), err)
                    })?;
                }
                writeln!(ui.status(), "{kind:8} {rel}")?;
                applied += 1;
            }
            writeln!(
                ui.status(),
                "Applied {applied} file(s) from debug session {} to working copy.",
                session.session_id
            )?;
            Ok(())
        }
        DebugCommand::Promote {
            session,
            description,
            effects,
            json: as_json,
        } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            let body = json!({
                "description": description,
                "run_effects": effects,
            });
            let res = net(client.ci_debug_promote(job_id, &session.session_id, &body))
                .await
                .map_err(|err| user_error_with_message("Failed to promote debug session", err))?;
            if as_json {
                return print_json(ui, &res);
            }
            writeln!(
                ui.status(),
                "Promoted to scratch run #{}: {}",
                res["scratch_run_id"],
                res["url"].as_str().unwrap_or("")
            )?;
            if let Some(cmd) = res["jj_bring_back_command"].as_str() {
                writeln!(ui.hint_default(), "Bring back locally: {cmd}")?;
            }
            Ok(())
        }
        DebugCommand::Shell { session, drv } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            run_debug_shell(&client, job_id, &session.session_id, drv.as_deref()).await
        }
        DebugCommand::Stop { session } => {
            let (client, job_id) = resolve_session_client(ui, command, &session).await?;
            net(client.ci_debug_stop(job_id, &session.session_id))
                .await
                .map_err(|err| user_error_with_message("Failed to stop debug session", err))?;
            DebugSessionCache::forget(&session.session_id);
            writeln!(ui.status(), "Stopped debug session {}.", session.session_id)?;
            Ok(())
        }
    }
}

async fn run_debug_shell(
    client: &Client,
    job_id: i64,
    sid: &str,
    drv_env: Option<&str>,
) -> Result<(), CommandError> {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((100, 30));
    let ws_url = client
        .ci_debug_tty_ws_url(job_id, sid, cols, rows, drv_env)
        .map_err(user_error)?;
    let mut req = ws_url
        .into_client_request()
        .map_err(|err| user_error(format!("Invalid WebSocket URL: {err}")))?;
    if let Some(tok) = client.bearer_token() {
        let header_val = format!("Bearer {tok}")
            .parse()
            .map_err(|err| user_error(format!("Invalid auth header: {err}")))?;
        req.headers_mut().insert("Authorization", header_val);
    }

    let (ws_stream, _) = net(tokio_tungstenite::connect_async(req))
        .await
        .map_err(|err| user_error_with_message("Failed to connect to debug TTY", err))?;

    struct RawModeGuard;
    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
    let _raw = if crossterm::terminal::enable_raw_mode().is_ok() {
        Some(RawModeGuard)
    } else {
        None
    };

    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);

    // Blocking stdin reader thread so raw terminal keystrokes flow without blocking Tokio.
    std::thread::spawn(move || {
        use std::io::Read as _;
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if in_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut stdout = std::io::stdout();
    loop {
        tokio::select! {
            chunk = in_rx.recv() => {
                match chunk {
                    Some(bytes) => {
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        let frame = json!({ "type": "stdin", "data": text }).to_string();
                        if ws_tx.send(WsMessage::Text(frame.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            msg = ws_rx.next() => {
                match msg {
                    Some(Ok(WsMessage::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            match v["type"].as_str() {
                                Some("stdout") => {
                                    if let Some(data) = v["data"].as_str() {
                                        let _ = stdout.write_all(data.as_bytes());
                                        let _ = stdout.flush();
                                    }
                                }
                                Some("exit") => break,
                                Some("error") => {
                                    if let Some(msg) = v["message"].as_str() {
                                        let _ = writeln!(std::io::stderr(), "\r\nDebug TTY error: {msg}");
                                    }
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
    Ok(())
}
