//! `shl`: jj, plus commands for hosting projects on Shelter.
//!
//! The binary is a complete jj CLI (jj-cli's `CliRunner`) with extra
//! top-level commands: `init`, `clone`, `fetch`, `push`, `proposal` (`pr`),
//! `ci`, `dev`, `nix`, `mcp`, `remote`, `project`, `server`, `auth` and `key`. Repositories use jj's Git
//! backend, colocated or not. Shelter remotes' remote-tracking bookmarks and
//! tracked proposal refs (`pr-N@<remote>`) are mirrored as Git refs
//! `refs/remotes/<remote>/*`; nothing is ever sent over the Git protocol.

mod apply;
mod auth;
mod ci;
mod client;
mod clone;
mod collaborators;
mod convert;
mod credentials;
mod dev;
mod display;
mod fetch;
mod fsutil;
mod keys;
mod mcp;
mod objects;
mod pending;
mod project;
mod proposal;
mod push;
mod remotes;
mod runtime;
mod servers;
mod site;
mod trunk;

use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use jj_cli::cli_util::CliRunner;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::cli_util::start_repo_transaction;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::cli_error;
use jj_cli::command_error::user_error;
use jj_cli::command_error::user_error_with_message;
use jj_cli::git_util::is_colocated_git_workspace;
use jj_cli::git_util::load_git_import_options;
use jj_cli::git_util::print_git_export_stats;
use jj_cli::git_util::print_git_import_stats_summary;
use jj_cli::ui::Ui;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::git;
use jj_lib::git::GitImportOptions;
use jj_lib::git::GitSettings;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::workspace::Workspace;

use crate::remotes::RemoteEntry;
use crate::remotes::RemotesFile;

/// jj-cli version this binary is built on; a test checks it against
/// `Cargo.lock`.
const JJ_VERSION: &str = "0.44.0";

/// Value of the `client` field of pushes (informational, unauthenticated).
fn client_id() -> String {
    format!("shelter-cli/{} jj/{JJ_VERSION}", env!("CARGO_PKG_VERSION"))
}

#[derive(clap::Subcommand, Clone, Debug)]
enum ShelterCommand {
    /// Create a new jj repository for use with Shelter
    ///
    /// Uses jj's Git backend (SHA-1) and honors jj's `git.colocate` setting
    /// (plus `--colocate` / `--no-colocate`).
    Init(InitArgs),
    /// Clone a project from a Shelter server
    Clone(clone::CloneArgs),
    /// Fetch bookmarks, tags and commits from a Shelter remote
    Fetch(fetch::FetchArgs),
    /// Push bookmarks to a Shelter remote
    Push(push::PushArgs),
    /// Work with proposals (Shelter's pull requests)
    #[command(visible_alias = "pr")]
    Proposal(proposal::ProposalArgs),
    /// Run ephemeral scratch CI checks, inspect failures, and debug in isolated VMs
    #[command(subcommand)]
    Ci(ci::CiCommand),
    /// Show and change what a project's hosted site shows
    #[command(subcommand)]
    Site(site::SiteCommand),
    /// Enter a project's Nix devShell with Shelter's binary cache and scoped netrc wired in
    Dev(dev::DevArgs),
    /// Run Nix commands (`develop`, `run`, `eval`) with Shelter's binary cache and scoped netrc wired in
    #[command(subcommand, visible_alias = "flake")]
    Nix(dev::NixCommand),
    /// Run a local stdio MCP server connected to Shelter (for coding agents)
    Mcp(mcp::McpArgs),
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
    /// Manage the SSH signing keys of your Shelter account
    #[command(subcommand)]
    Key(keys::KeyCommand),
}

#[derive(clap::Args, Clone, Debug)]
struct InitArgs {
    /// The destination directory
    #[arg(default_value = ".", value_hint = clap::ValueHint::DirPath)]
    destination: PathBuf,
    #[command(flatten)]
    colocate: ColocateArgs,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct ColocateArgs {
    /// Colocate the Jujutsu repo with the Git repo
    ///
    /// Places `.git` in the workspace root so Git-aware tools (editors, Nix,
    /// Cargo) can inspect the repository. Shelter remotes stay in
    /// `.jj/repo/shelter/remotes.toml` and are not written to `.git/config`.
    ///
    /// Follows jj's `git.colocate` setting when neither flag is passed.
    #[arg(long)]
    colocate: bool,
    /// Disable colocation of the Jujutsu repo with the Git repo
    ///
    /// Keeps the backing Git repository inside `.jj/repo/store/git`.
    #[arg(long, conflicts_with = "colocate")]
    no_colocate: bool,
}

impl ColocateArgs {
    /// Whether a new repository should be colocated with Git, honoring jj's
    /// `git.colocate` setting.
    pub(crate) fn resolve(&self, command: &CommandHelper) -> Result<bool, CommandError> {
        if command.settings().get_bool("git.colocate")? {
            Ok(!self.no_colocate)
        } else {
            Ok(self.colocate)
        }
    }
}

/// `--remote`, the Shelter remote a command acts on.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct RemoteArg {
    /// The Shelter remote (default: the only remote, or `origin`)
    #[arg(long = "remote", value_name = "REMOTE")]
    remote: Option<String>,
}

impl RemoteArg {
    pub(crate) fn name(&self) -> Option<&str> {
        self.remote.as_deref()
    }

    /// The project of `--project`, or of `$SHELTER_PROJECT` unless `--remote`
    /// names another one.
    pub(crate) fn or_project(&self, project: Option<&str>) -> Option<String> {
        if project.is_some() || self.remote.is_some() {
            return project.map(str::to_owned);
        }
        std::env::var("SHELTER_PROJECT")
            .ok()
            .filter(|project| !project.is_empty())
    }
}

/// Writes `.jj/.gitignore` in a colocated workspace so Git (and editors, Nix,
/// and Cargo) ignores `.jj/`.
pub(crate) fn maybe_add_gitignore(
    workspace_command: &WorkspaceCommandHelper,
) -> Result<(), CommandError> {
    if workspace_command.working_copy_shared_with_git() {
        std::fs::write(
            workspace_command
                .workspace_root()
                .join(".jj")
                .join(".gitignore"),
            "/*\n",
        )
        .map_err(|err| user_error_with_message("Failed to write .jj/.gitignore file", err))
    } else {
        Ok(())
    }
}

fn is_linked_git_worktree(workspace_root: &Path) -> bool {
    let Ok(repo) = gix::open(workspace_root) else {
        return false;
    };
    repo.git_dir() != repo.common_dir()
}

async fn init_git_refs(
    ui: &mut Ui,
    repo: Arc<ReadonlyRepo>,
    string_args: &[String],
    workspace: &Workspace,
    colocated: bool,
) -> Result<Arc<ReadonlyRepo>, CommandError> {
    let git_settings = GitSettings::from_settings(repo.settings())?;
    let remote_settings = repo.settings().remote_settings()?;
    let import_options = GitImportOptions {
        abandon_unreachable_commits: false,
        record_synthetic_predecessors: false,
        ..load_git_import_options(ui, &git_settings, &remote_settings)?
    };
    let mut tx = start_repo_transaction(&repo, workspace.workspace_name(), string_args);
    let stats = git::import_refs(tx.repo_mut(), &import_options).await?;
    print_git_import_stats_summary(ui, &stats)?;
    if !tx.repo().has_changes() {
        return Ok(repo);
    }
    if colocated {
        let stats = git::export_refs(tx.repo_mut())?;
        print_git_export_stats(ui, &stats)?;
    }
    let repo = tx.commit("import git refs").await?;
    writeln!(
        ui.status(),
        "Done importing changes from the underlying Git repo."
    )?;
    Ok(repo)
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
        ShelterCommand::Proposal(args) => proposal::cmd_proposal(ui, command, &args).await,
        ShelterCommand::Ci(subcommand) => ci::cmd_ci(ui, command, subcommand).await,
        ShelterCommand::Site(subcommand) => site::cmd_site(ui, command, subcommand).await,
        ShelterCommand::Dev(args) => dev::cmd_dev(ui, command, &args).await,
        ShelterCommand::Nix(subcommand) => dev::cmd_nix(ui, command, subcommand).await,
        ShelterCommand::Mcp(args) => mcp::cmd_mcp(ui, command, &args).await,
        ShelterCommand::Remote(subcommand) => remotes::cmd_remote(ui, command, subcommand).await,
        ShelterCommand::Project(subcommand) => project::cmd_project(ui, command, subcommand).await,
        ShelterCommand::Server(subcommand) => servers::cmd_server(ui, subcommand),
        ShelterCommand::Auth(subcommand) => auth::cmd_auth(ui, subcommand).await,
        ShelterCommand::Key(subcommand) => keys::cmd_key(ui, command, subcommand).await,
    }
}

async fn cmd_init(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &InitArgs,
) -> Result<(), CommandError> {
    refuse_unintegrated(command)?;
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
    let colocate = args.colocate.resolve(command)?;
    let colocated_git_repo_path = wc_path.join(".git");
    let (settings, _) = command.settings_for_new_workspace(ui, &wc_path)?;
    if colocate {
        if colocated_git_repo_path.exists() {
            if is_linked_git_worktree(&wc_path) {
                return Err(
                    user_error("Cannot create a colocated jj repo inside a Git worktree.").hinted(
                        "Run `shl init` in the main Git repository instead, or use `jj \
                         workspace add` to create additional jj workspaces.",
                    ),
                );
            }
            let (workspace, repo) =
                Workspace::init_external_git(&settings, &wc_path, &colocated_git_repo_path).await?;
            let colocated = is_colocated_git_workspace(&workspace);
            let repo =
                init_git_refs(ui, repo, command.string_args(), &workspace, colocated).await?;
            let mut workspace_command = command.for_workable_repo(ui, workspace, repo)?;
            maybe_add_gitignore(&workspace_command)?;
            workspace_command.maybe_snapshot(ui).await?;
        } else {
            let (workspace, repo) =
                Workspace::init_colocated_git(&settings, &wc_path, gix::hash::Kind::Sha1).await?;
            let workspace_command = command.for_workable_repo(ui, workspace, repo)?;
            maybe_add_gitignore(&workspace_command)?;
        }
    } else {
        if colocated_git_repo_path.exists() {
            return Err(user_error(
                "Did not create a jj repo because there is an existing Git repo in this directory.",
            )
            .hinted(
                "To create a repo backed by the existing Git repo, run `shl init --colocate` \
                 instead.",
            ));
        }
        Workspace::init_internal_git(&settings, &wc_path, gix::hash::Kind::Sha1).await?;
    }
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

/// Refuses `--no-integrate-operation` for a command that also changes what no
/// jj operation holds: Git refs, `remotes.toml`, or the server.
pub(crate) fn refuse_unintegrated(command: &CommandHelper) -> Result<(), CommandError> {
    if command.global_args().no_integrate_operation {
        return Err(cli_error("--no-integrate-operation is not respected"));
    }
    Ok(())
}

/// A Shelter remote of the current workspace, checked for use by fetch/push:
/// no Git remote of the same name, and a matching object format.
fn load_remote(
    workspace_command: &WorkspaceCommandHelper,
    name: Option<&str>,
) -> Result<(String, RemoteEntry), CommandError> {
    let remotes = RemotesFile::for_workspace(workspace_command)?;
    let (name, entry) = remotes.resolve(name).map_err(user_error)?;
    let store = workspace_command.repo().store();
    remotes::ensure_no_git_remote(store, &name).map_err(user_error)?;
    remotes::check_object_format(store, &entry).map_err(user_error)?;
    let entry = entry.at(workspace_command.repo().view(), &name);
    Ok((name, entry))
}

/// Defaults `shl` adds to jj's: tracked proposal refs (`pr-N@<remote>`) are
/// untracked remote bookmarks, which jj's `builtin_immutable_heads()` makes
/// immutable, so authors couldn't amend their own proposals. They are left
/// out; every other default is jj's own. User, repo, and workspace config
/// still override it (including `immutable_heads()` itself).
const DEFAULT_CONFIG: &str = r#"
[revset-aliases]
'builtin_immutable_heads()' = 'trunk() | tags() | untracked_remote_bookmarks(~regex:"^pr-[1-9][0-9]*$")'
"#;

/// jj's default aliases without `ci`, which jj has for `commit`: jj warns on every command about an
/// alias with the name of a command. A layer can't remove a key of a lower one, so the first layer
/// hides jj's aliases, and the second one has the others again.
fn default_aliases() -> [ConfigLayer; 2] {
    let mut hidden = ConfigLayer::empty(ConfigSource::Default);
    hidden
        .set_value("aliases", false)
        .expect("the layer is empty");
    let mut aliases = ConfigLayer::empty(ConfigSource::Default);
    for layer in jj_cli::config::default_config_layers() {
        let Ok(Some(table)) = layer.look_up_table("aliases") else {
            continue;
        };
        for (name, value) in table.iter().filter(|(name, _)| *name != "ci") {
            if let Some(value) = value.as_value() {
                aliases
                    .set_value(["aliases", name], value.clone())
                    .expect("the layer only has aliases");
            }
        }
    }
    [hidden, aliases]
}

fn main() -> std::process::ExitCode {
    let defaults = ConfigLayer::parse(ConfigSource::Default, DEFAULT_CONFIG)
        .expect("the built-in default config is valid");
    let [no_aliases, aliases] = default_aliases();
    let code = CliRunner::init()
        .name("shl")
        .about("jj with commands for hosting projects on Shelter")
        .version(&format!("{} (jj {JJ_VERSION})", env!("CARGO_PKG_VERSION")))
        .add_extra_config(defaults)
        .add_extra_config(no_aliases)
        .add_extra_config(aliases)
        .add_subcommand(run_shelter_command)
        .run();
    match code {
        0 => runtime::exit_code().into(),
        code => code.into(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn jj_version_matches_the_locked_jj_cli() {
        let lock = include_str!("../../../Cargo.lock");
        let locked = lock
            .split("[[package]]")
            .find(|package| package.contains("\nname = \"jj-cli\"\n"))
            .and_then(|package| package.split("\nversion = \"").nth(1))
            .and_then(|rest| rest.split('"').next());
        assert_eq!(locked, Some(super::JJ_VERSION));
    }
}
