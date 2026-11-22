//! `shl`: jj, plus commands for hosting projects on Shelter.
//!
//! The binary is a complete jj CLI (jj-cli's `CliRunner`) with extra
//! top-level commands: `init`, `clone`, `fetch`, `push`, `remote`, `project`,
//! `server` and `auth`. Repositories use jj's Git backend, colocated or not.
//! Shelter remotes' remote-tracking bookmarks are mirrored as Git refs
//! `refs/remotes/<remote>/*`; nothing is ever sent over the Git protocol.

mod auth;
mod client;
mod clone;
mod convert;
mod credentials;
mod fetch;
mod objects;
mod pending;
mod push;
mod project;
mod remotes;
mod runtime;
mod servers;

use std::io::Write as _;
use std::path::PathBuf;

use jj_cli::cli_util::CliRunner;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::cli_error;
use jj_cli::command_error::user_error;
use jj_cli::command_error::user_error_with_message;
use jj_cli::ui::Ui;
use jj_lib::repo::Repo as _;
use jj_lib::workspace::Workspace;

use crate::remotes::RemoteEntry;
use crate::remotes::RemotesFile;

/// jj-cli version this binary is built on.
const JJ_VERSION: &str = "0.44.0";

/// Value of the `client` field of pushes (informational, unauthenticated).
fn client_id() -> String {
    format!("shelter-cli/{} jj/{JJ_VERSION}", env!("CARGO_PKG_VERSION"))
}

/// Converts an error from Shelter's own code into a user-facing jj error.
fn user_err(err: anyhow::Error) -> CommandError {
    user_error(err)
}

#[derive(clap::Subcommand, Clone, Debug)]
enum ShelterCommand {
    /// Create a new jj repository for use with Shelter
    ///
    /// The repository uses jj's Git backend (SHA-1, not colocated).
    Init(InitArgs),
    /// Clone a project from a Shelter server
    Clone(clone::CloneArgs),
    /// Fetch bookmarks, tags and commits from a Shelter remote
    Fetch(fetch::FetchArgs),
    /// Push bookmarks to a Shelter remote
    Push(push::PushArgs),
    /// Manage Shelter remotes
    #[command(subcommand)]
    Remote(remotes::RemoteCommand),
    /// Manage projects on Shelter servers
    #[command(subcommand)]
    Project(project::ProjectCommand),
    /// Manage Shelter server aliases
    #[command(subcommand)]
    Server(servers::ServerCommand),
    /// Manage credentials for Shelter servers
    #[command(subcommand)]
    Auth(auth::AuthCommand),
}

#[derive(clap::Args, Clone, Debug)]
struct InitArgs {
    /// The destination directory
    #[arg(default_value = ".", value_hint = clap::ValueHint::DirPath)]
    destination: PathBuf,
}

async fn run_shelter_command(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: ShelterCommand,
) -> Result<(), CommandError> {
    match subcommand {
        ShelterCommand::Init(args) => cmd_init(ui, command, &args).await,
        ShelterCommand::Clone(args) => clone::cmd_clone(ui, command, &args).await,
        ShelterCommand::Fetch(args) => fetch::cmd_fetch(ui, command, &args).await,
        ShelterCommand::Push(args) => push::cmd_push(ui, command, &args).await,
        ShelterCommand::Remote(subcommand) => remotes::cmd_remote(ui, command, subcommand).await,
        ShelterCommand::Project(subcommand) => project::cmd_project(ui, command, subcommand).await,
        ShelterCommand::Server(subcommand) => servers::cmd_server(ui, subcommand),
        ShelterCommand::Auth(subcommand) => auth::cmd_auth(ui, subcommand),
    }
}

async fn cmd_init(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &InitArgs,
) -> Result<(), CommandError> {
    if command.global_args().ignore_working_copy {
        return Err(cli_error("--ignore-working-copy is not respected"));
    }
    if command.global_args().at_operation.is_some() {
        return Err(cli_error("--at-op is not respected"));
    }
    let cwd = command.cwd();
    let wc_path = cwd.join(&args.destination);
    let wc_path = jj_lib::file_util::create_or_reuse_dir(&wc_path)
        .and_then(|()| dunce::canonicalize(&wc_path))
        .map_err(|err| user_error_with_message("Failed to create workspace", err))?;
    let (settings, _) = command.settings_for_new_workspace(ui, &wc_path)?;
    Workspace::init_internal_git(&settings, &wc_path, gix::hash::Kind::Sha1).await?;
    writeln!(
        ui.status(),
        r#"Initialized repo in "{}""#,
        jj_lib::file_util::relative_path(cwd, &wc_path).display()
    )?;
    writeln!(
        ui.hint_default(),
        "Publish it with `shl project create <project>`, or connect an existing project with \
         `shl remote add origin <project>`."
    )?;
    Ok(())
}

/// A Shelter remote of the current workspace, checked for use by fetch/push:
/// no Git remote of the same name, and a matching object format.
fn load_remote(
    workspace_command: &WorkspaceCommandHelper,
    name: Option<&str>,
) -> Result<(String, RemoteEntry), CommandError> {
    let remotes = RemotesFile::load(workspace_command.repo_path()).map_err(user_err)?;
    let (name, entry) = remotes.resolve(name).map_err(user_err)?;
    let store = workspace_command.repo().store();
    remotes::ensure_no_git_remote(store, &name).map_err(user_err)?;
    remotes::check_object_format(store, &entry).map_err(user_err)?;
    Ok((name, entry))
}

fn main() -> std::process::ExitCode {
    CliRunner::init()
        .name("shl")
        .about("jj with commands for hosting projects on Shelter")
        .version(&format!("{} (jj {JJ_VERSION})", env!("CARGO_PKG_VERSION")))
        .add_subcommand(run_shelter_command)
        .run()
        .into()
}
