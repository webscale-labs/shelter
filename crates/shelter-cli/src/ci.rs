//! `shl ci`: run ephemeral scratch checks and dry-run effects from the working copy
//! (`agent-docs/nix-forge-plan.md` §7).

use std::io::Write as _;
use std::time::Duration;

use jj_cli::cli_util::{CommandHelper, RevisionArg};
use jj_cli::command_error::{CommandError, user_error, user_error_with_message};
use jj_cli::ui::Ui;
use jj_lib::object_id::ObjectId as _;
use serde::{Deserialize, Serialize};

use crate::RemoteArg;
use crate::push;
use crate::remotes;
use crate::runtime::net;

#[derive(clap::Subcommand, Clone, Debug)]
pub(crate) enum CiCommand {
    /// Run a scratch CI check (and optionally dry-run effects) on a working copy commit
    Run(RunArgs),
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

pub(crate) async fn cmd_ci(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: CiCommand,
) -> Result<(), CommandError> {
    match subcommand {
        CiCommand::Run(args) => cmd_run(ui, command, &args).await,
    }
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
