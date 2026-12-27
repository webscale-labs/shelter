use std::io::Write as _;
use std::path::PathBuf;

use anyhow::bail;
use bytes::Bytes;
use itertools::Itertools as _;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::find_workspace_dir;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
use jj_cli::command_error::user_error_with_message;
use jj_cli::ui::Ui;
use jj_lib::repo::Repo as _;
use shelter_proto::http::error_code;
use shelter_proto::http::is_valid_project_path;
use shelter_proto::http::is_valid_ref_name;
use shelter_proto::http::split_subproject_path;
use shelter_proto::ids::short_hex;
use shelter_proto::pb;
use shelter_proto::rest::one_line;

use crate::client::Client;
use crate::client::is_server_error;
use crate::client::normalize_server_url;
use crate::collaborators;
use crate::collaborators::CollaboratorsCommand;
use crate::collaborators::InvitesCommand;
use crate::remotes;
use crate::remotes::RemoteEntry;
use crate::remotes::RemotesFile;
use crate::runtime::net;
use crate::servers;
use crate::servers::ListScope;
use crate::servers::ServersFile;

/// Number of projects requested per page by `project list`.
const LIST_PAGE_SIZE: u32 = 100;

#[derive(clap::Subcommand, Clone, Debug)]
pub enum ProjectCommand {
    /// Create a project on a server
    ///
    /// Inside a jj workspace, the project gets the workspace's object format
    /// and is added as a Shelter remote. Elsewhere it gets the default format
    /// (Git, SHA-1) and no remote is added.
    Create {
        /// Project: a URL, `SERVER:owner/name` (a server alias) or
        /// `owner/name` (on the default server)
        project: String,
        /// Name of the Shelter remote to add (default: origin)
        #[arg(long)]
        remote: Option<String>,
        /// Bookmark that clones check out
        #[arg(long, default_value = "main")]
        default_bookmark: String,
        /// Description of the project
        #[arg(long, default_value = "")]
        description: String,
    },
    /// Show information about a project
    Info {
        /// Shelter remote name, or a project (URL, `SERVER:owner/name` or
        /// `owner/name`) (default: the workspace's default remote)
        target: Option<String>,
    },
    /// List the projects on a server
    ///
    /// Without SCOPE, lists the default server, or else the server of the
    /// workspace's default remote.
    List {
        /// Server alias, owner (on the default server), `SERVER:owner`, or a
        /// URL of a server or of an owner on it
        scope: Option<String>,
    },
    /// Show the server's operation log for a project
    Log {
        /// Shelter remote name, or a project (URL, `SERVER:owner/name` or
        /// `owner/name`) (default: the workspace's default remote)
        target: Option<String>,
        /// Number of operations to show
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u64,
    },
    /// Change a project's description or default bookmark, or move it
    ///
    /// Inside a jj workspace, the Shelter remotes of the project are updated
    /// to match (new URL after a move, new default bookmark).
    Edit {
        /// Shelter remote name, or a project (URL, `SERVER:owner/name` or
        /// `owner/name`) (default: the workspace's default remote)
        target: Option<String>,
        /// New description (an empty one clears it)
        #[arg(long)]
        description: Option<String>,
        /// New bookmark that clones check out
        #[arg(long)]
        default_bookmark: Option<String>,
        /// Move the project to this path on the same server (`owner/name`);
        /// its ID, bookmarks and history are kept. Only its owner or a
        /// server admin can do this
        #[arg(long, value_name = "NEW_PATH")]
        path: Option<String>,
    },
    /// Manage who works on a project
    #[command(subcommand)]
    Collaborators(CollaboratorsCommand),
    /// Answer invites to work on projects
    #[command(subcommand)]
    Invites(InvitesCommand),
    /// Delete a project and all its history from the server in 7 days
    ///
    /// Until then the project keeps working, and --cancel keeps it.
    /// Deleting it again doesn't change the date. Needs a project
    /// maintainer. Asks to type the project path to confirm, unless --yes
    /// is given. Shelter remotes pointing at the project are kept; remove
    /// them with `shl remote remove`.
    Delete {
        /// Shelter remote name, or a project (URL, `SERVER:owner/name` or
        /// `owner/name`) (default: the workspace's default remote)
        target: Option<String>,
        /// Delete without asking for confirmation
        #[arg(long)]
        yes: bool,
        /// Cancel the deletion, so that the project stays
        #[arg(long, conflicts_with = "yes")]
        cancel: bool,
    },
}

/// Whether the command runs in a jj workspace. A workspace that exists but
/// fails to load is reported when it is loaded.
pub(crate) fn has_workspace(command: &CommandHelper) -> bool {
    command.global_args().repository.is_some()
        || find_workspace_dir(command.cwd()).join(".jj").is_dir()
}

pub(crate) struct Target {
    pub(crate) client: Client,
    /// The Shelter remote TARGET named: its name and entry.
    remote: Option<(String, RemoteEntry)>,
    /// The workspace's repository path, if it was loaded to resolve TARGET.
    repo_path: Option<PathBuf>,
}

impl Target {
    /// The ID of the project that the remote was set up with, if TARGET named one.
    pub(crate) fn recorded_id(&self) -> Result<Option<Bytes>, CommandError> {
        let remote = self.remote.as_ref();
        remote
            .map(|(name, entry)| remote_project_id(name, entry))
            .transpose()
    }
}

/// Resolves TARGET: a bare word names a Shelter remote, anything else is a
/// project reference; no TARGET means the workspace's default remote.
pub(crate) async fn resolve_target(
    ui: &Ui,
    command: &CommandHelper,
    target: Option<&str>,
) -> Result<Target, CommandError> {
    match target {
        Some(reference) if reference.contains(['/', ':']) => {
            let url = servers::project_url(reference).map_err(user_error)?;
            let (client, _) = net(Client::discover(&url)).await.map_err(user_error)?;
            Ok(Target {
                client,
                remote: None,
                repo_path: None,
            })
        }
        remote => {
            let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
            let repo_path = workspace_command.repo_path().to_owned();
            let remotes = RemotesFile::for_workspace(&workspace_command)?;
            let (name, entry) = remotes.resolve(remote).map_err(user_error)?;
            Ok(Target {
                client: entry.client().map_err(user_error)?,
                remote: Some((name, entry)),
                repo_path: Some(repo_path),
            })
        }
    }
}

/// The workspace's repository path (`known` if already loaded), or `None`
/// outside a workspace.
async fn workspace_repo_path(
    ui: &Ui,
    command: &CommandHelper,
    known: Option<PathBuf>,
) -> Result<Option<PathBuf>, CommandError> {
    if known.is_some() || !has_workspace(command) {
        return Ok(known);
    }
    let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
    Ok(Some(workspace_command.repo_path().to_owned()))
}

async fn fetch_info(client: &Client) -> Result<pb::ProjectInfo, CommandError> {
    net(client.project_info())
        .await
        .map_err(user_error)?
        .ok_or_else(|| user_error(format!("Project {} does not exist", client.url())))
}

/// What deleting the project of `info` deletes: its subprojects go with it.
fn deletion_scope(info: &pb::ProjectInfo) -> String {
    let path = one_line(&info.path);
    let subprojects = info
        .subprojects
        .iter()
        .map(|path| one_line(path))
        .join(", ");
    match info.subprojects.len() {
        0 => format!("project {path} and all its history"),
        1 => format!("project {path}, its subproject {subprojects}, and all their history"),
        _ => format!("project {path}, its subprojects {subprojects}, and all their history"),
    }
}

fn remote_project_id(name: &str, entry: &RemoteEntry) -> Result<Bytes, CommandError> {
    hex::decode(&entry.project_id)
        .map(Bytes::from)
        .map_err(|_| {
            user_error(format!(
                "Invalid project-id {:?} for Shelter remote {name} in remotes.toml",
                entry.project_id
            ))
        })
}

fn mismatch_error(target: &Target) -> CommandError {
    let url = target.client.url();
    match &target.remote {
        Some((name, _)) => user_error(format!(
            "Shelter remote {name} points to {url}, which is now a different project than the \
             one the remote was set up with; nothing was changed"
        ))
        .hinted(format!(
            "Inspect it with `shl project info {name}`; point the remote at the right project \
             with `shl remote set-url {name} <project>`"
        )),
        None => user_error(format!(
            "The project at {url} was replaced by another one while this command ran; nothing \
             was changed"
        )),
    }
}

/// Explains the server errors of a guarded change to TARGET.
pub(crate) fn change_error(
    err: anyhow::Error,
    target: &Target,
    new_path: Option<&str>,
) -> CommandError {
    let client = &target.client;
    if is_server_error(&err, error_code::PROJECT_ID_MISMATCH) {
        mismatch_error(target)
    } else if is_server_error(&err, error_code::PROJECT_EXISTS) {
        user_error_with_message(
            format!(
                "Project path {} is already taken on {}",
                new_path.unwrap_or(client.project_path()),
                client.server()
            ),
            err,
        )
    } else if is_server_error(&err, error_code::PROJECT_NOT_FOUND) {
        user_error(format!("Project {} does not exist", client.url()))
    } else {
        user_error(err)
    }
}

/// Validates `project edit --path`: a plain project path on the project's
/// own server.
fn parse_new_path(path: &str) -> anyhow::Result<String> {
    const EXPECTED: &str = "--path takes a project path on the same server (`owner/name`)";
    if path.contains("://") {
        bail!("{EXPECTED}, not a URL: {path}");
    }
    if path.contains(':') {
        bail!("{EXPECTED}; a project can't be moved to another server: {path}");
    }
    if !is_valid_project_path(path) {
        bail!("{EXPECTED}; {path:?} is not a valid project path");
    }
    Ok(path.to_owned())
}

/// Updates the remotes of the project `info` describes (matched by project
/// ID) to its current path and default bookmark. Returns the names of the
/// changed remotes, with whether each one moved.
fn repoint_remotes(remotes: &mut RemotesFile, info: &pb::ProjectInfo) -> Vec<(String, bool)> {
    let project_id = hex::encode(&info.project_id);
    let mut changed = Vec::new();
    for (name, entry) in &mut remotes.remotes {
        if entry.project_id != project_id {
            continue;
        }
        let moved = entry.path != info.path;
        if moved {
            entry.path = info.path.clone();
            entry.url = format!("{}/{}", entry.server, info.path);
        }
        let rebookmarked = entry.default_bookmark != info.default_bookmark;
        if rebookmarked {
            entry.default_bookmark = info.default_bookmark.clone();
        }
        if moved || rebookmarked {
            changed.push((name.clone(), moved));
        }
    }
    changed
}

fn remotes_of(remotes: &RemotesFile, project_id: &[u8]) -> Vec<String> {
    let project_id = hex::encode(project_id);
    remotes
        .remotes
        .iter()
        .filter(|(_, entry)| entry.project_id == project_id)
        .map(|(name, _)| name.clone())
        .collect()
}

/// A server client and owner (empty: everyone) for `project list`.
async fn resolve_list_scope(
    ui: &Ui,
    command: &CommandHelper,
    scope: Option<&str>,
) -> Result<(Client, String), CommandError> {
    let servers = ServersFile::load().map_err(user_error)?;
    let (server, owner) = match scope {
        Some(scope) => match servers.list_scope(scope).map_err(user_error)? {
            ListScope::Server { server, owner } => (server, owner),
            ListScope::Url(url) => {
                let (client, _) = net(Client::discover_server(&url))
                    .await
                    .map_err(user_error)?;
                let url = normalize_server_url(&url).map_err(user_error)?;
                let owner = url
                    .strip_prefix(client.server())
                    .unwrap_or_default()
                    .trim_start_matches('/')
                    .to_owned();
                if owner.contains('/') {
                    return Err(user_error(format!(
                        "{url} is not a server or an owner on {}",
                        client.server()
                    )));
                }
                return Ok((client, owner));
            }
        },
        None => match servers.default_url().map_err(user_error)? {
            Some(server) => (server.to_owned(), String::new()),
            None if has_workspace(command) => {
                let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
                let remotes = RemotesFile::for_workspace(&workspace_command)?;
                let (_, entry) = remotes.resolve(None).map_err(user_error)?;
                (entry.server, String::new())
            }
            None => {
                return Err(user_error(
                    "No default server is set; name a server, or add one with `shl server add \
                     <name> <url>`",
                ));
            }
        },
    };
    Ok((Client::for_server(&server).map_err(user_error)?, owner))
}

fn format_time(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

fn show_target(target: Option<&pb::RefTarget>) -> String {
    match target {
        None => "(absent)".to_owned(),
        Some(target) => match target.as_normal() {
            Some(id) => hex::encode(id),
            None => format!(
                "(conflicted: {})",
                target.added_ids().map(hex::encode).join(", ")
            ),
        },
    }
}

fn short_target(target: Option<&pb::RefTarget>) -> String {
    match target {
        None => "-".to_owned(),
        Some(target) => match target.as_normal() {
            Some(id) => short_hex(id),
            None => "(conflicted)".to_owned(),
        },
    }
}

pub async fn cmd_project(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: ProjectCommand,
) -> Result<(), CommandError> {
    match subcommand {
        ProjectCommand::Create {
            project,
            remote,
            default_bookmark,
            description,
        } => {
            let url = servers::project_url(&project).map_err(user_error)?;
            let mut workspace_command = if has_workspace(command) {
                Some(command.workspace_helper_no_snapshot(ui).await?)
            } else if remote.is_some() {
                return Err(user_error(
                    "--remote needs a jj workspace; outside one, `shl project create` adds no \
                     remote",
                ));
            } else {
                None
            };
            let remote = remote.unwrap_or_else(|| "origin".to_owned());
            let format = match &workspace_command {
                Some(workspace_command) => {
                    let remotes_file = RemotesFile::for_workspace(workspace_command)?;
                    let store = workspace_command.repo().store();
                    // Refuse a remote name that can't be added before
                    // creating anything.
                    remotes::check_new_remote_name(store, &remotes_file, &remote).map_err(
                        |err| user_error(err).hinted("Pick another name with --remote."),
                    )?;
                    remotes::local_format(store)
                }
                None => remotes::default_git_format(),
            };
            let (client, server_info) = net(Client::discover(&url)).await.map_err(user_error)?;
            let info = net(client.create_project(&pb::CreateProjectRequest {
                object_format: Some(format),
                default_bookmark,
                description,
            }))
            .await
            .map_err(user_error)?;
            writeln!(
                ui.status(),
                "Created project {} at {}",
                one_line(&info.path),
                client.url()
            )?;
            if let Some(workspace_command) = &mut workspace_command {
                let repo_path = workspace_command.repo_path().to_owned();
                let mut remotes_file = RemotesFile::load(&repo_path).map_err(user_error)?;
                let entry = RemoteEntry::new(&client, &server_info, &info).map_err(user_error)?;
                remotes::register_in_view(ui, workspace_command, &remote).await?;
                remotes_file.remotes.insert(remote.clone(), entry);
                remotes_file.save(&repo_path).map_err(user_error)?;
                writeln!(
                    ui.status(),
                    "Added Shelter remote {remote} -> {}",
                    client.url()
                )?;
            }
        }
        ProjectCommand::Info { target } => {
            let client = &resolve_target(ui, command, target.as_deref()).await?.client;
            let info = fetch_info(client).await?;
            let view = net(client.view()).await.map_err(user_error)?;
            let format = info
                .object_format
                .ok_or_else(|| user_error("The server sent no object format for the project"))?;
            let mut out = ui.stdout();
            writeln!(out, "Project:          {}", one_line(&info.path))?;
            writeln!(out, "URL:              {}", client.url())?;
            writeln!(out, "Project ID:       {}", hex::encode(&info.project_id))?;
            if !info.description.is_empty() {
                writeln!(out, "Description:      {}", one_line(&info.description))?;
            }
            writeln!(
                out,
                "Object format:    {} ({}-byte ids)",
                one_line(&format.name),
                format.object_id_length
            )?;
            writeln!(
                out,
                "Default bookmark: {}",
                one_line(&info.default_bookmark)
            )?;
            writeln!(
                out,
                "Created:          {}",
                format_time(info.created_at_millis)
            )?;
            writeln!(out, "Operation:        {}", info.op_seq)?;
            writeln!(out, "Bookmarks:")?;
            let show =
                |r: &pb::Ref| format!("  {} {}", one_line(&r.name), show_target(r.target.as_ref()));
            for r in &view.bookmarks {
                writeln!(out, "{}", show(r))?;
            }
            if !view.tags.is_empty() {
                writeln!(out, "Tags:")?;
                for r in &view.tags {
                    writeln!(out, "{}", show(r))?;
                }
            }
        }
        ProjectCommand::List { scope } => {
            let (client, owner) = resolve_list_scope(ui, command, scope.as_deref()).await?;
            let prefix = if owner.is_empty() {
                String::new()
            } else {
                format!("{owner}/")
            };
            let mut after = String::new();
            loop {
                let page = net(client.list_projects(&prefix, &after, LIST_PAGE_SIZE))
                    .await
                    .map_err(user_error)?;
                let mut out = ui.stdout();
                for project in &page.projects {
                    let path = one_line(&project.path);
                    if project.description.is_empty() {
                        writeln!(out, "{path}")?;
                    } else {
                        writeln!(out, "{path}  {}", one_line(&project.description))?;
                    }
                }
                if page.next_after.is_empty() {
                    break;
                }
                after = page.next_after;
            }
        }
        ProjectCommand::Log { target, limit } => {
            let client = resolve_target(ui, command, target.as_deref()).await?.client;
            let log = net(client.ops(limit, None)).await.map_err(user_error)?;
            let mut out = ui.stdout();
            for op in log.operations {
                writeln!(
                    out,
                    "#{:<5} {}  {}",
                    op.seq,
                    format_time(op.timestamp_millis),
                    one_line(&op.description)
                )?;
                if !op.client.is_empty() {
                    writeln!(
                        out,
                        "       client (unauthenticated): {}",
                        one_line(&op.client)
                    )?;
                }
                for change in &op.changes {
                    let kind = change.kind().noun();
                    writeln!(
                        out,
                        "       {kind} {}: {} -> {}",
                        one_line(&change.name),
                        short_target(change.old_target.as_ref()),
                        short_target(change.new_target.as_ref())
                    )?;
                }
            }
        }
        ProjectCommand::Edit {
            target,
            description,
            default_bookmark,
            path,
        } => {
            if description.is_none() && default_bookmark.is_none() && path.is_none() {
                return Err(user_error(
                    "Nothing to change; pass --description, --default-bookmark or --path",
                ));
            }
            let new_path = path
                .as_deref()
                .map(parse_new_path)
                .transpose()
                .map_err(user_error)?;
            if let Some(bookmark) = &default_bookmark
                && !is_valid_ref_name(bookmark)
            {
                return Err(user_error(format!("Invalid bookmark name {bookmark:?}")));
            }
            let target = resolve_target(ui, command, target.as_deref()).await?;
            let client = &target.client;
            let project_id = match target.recorded_id()? {
                Some(id) => id,
                None => fetch_info(client).await?.project_id,
            };
            let (description_changed, default_bookmark_changed) =
                (description.is_some(), default_bookmark.is_some());
            let info = net(client.update_project(&pb::UpdateProjectRequest {
                project_id,
                path: new_path.clone(),
                default_bookmark,
                description,
            }))
            .await
            .map_err(|err| change_error(err, &target, new_path.as_deref()))?;
            {
                let mut out = ui.status();
                let path = one_line(&info.path);
                writeln!(out, "Updated project {path}")?;
                if info.path != client.project_path() {
                    writeln!(
                        out,
                        "  Path:             {path} (was {})",
                        client.project_path()
                    )?;
                    writeln!(out, "  URL:              {}/{path}", client.server())?;
                }
                if description_changed {
                    writeln!(out, "  Description:      {}", one_line(&info.description))?;
                }
                if default_bookmark_changed {
                    writeln!(
                        out,
                        "  Default bookmark: {}",
                        one_line(&info.default_bookmark)
                    )?;
                }
            }
            if let Some(repo_path) = workspace_repo_path(ui, command, target.repo_path).await? {
                let mut remotes_file = RemotesFile::load(&repo_path).map_err(user_error)?;
                let changed = repoint_remotes(&mut remotes_file, &info);
                if !changed.is_empty() {
                    remotes_file.save(&repo_path).map_err(user_error)?;
                }
                for (name, moved) in changed {
                    if moved {
                        writeln!(
                            ui.status(),
                            "Shelter remote {name} now points to {}",
                            remotes_file.remotes[&name].url
                        )?;
                    }
                }
            }
        }
        ProjectCommand::Collaborators(subcommand) => {
            collaborators::cmd_collaborators(ui, command, subcommand).await?;
        }
        ProjectCommand::Invites(subcommand) => {
            collaborators::cmd_invites(ui, command, subcommand).await?;
        }
        ProjectCommand::Delete {
            target,
            yes,
            cancel,
        } => {
            let target = resolve_target(ui, command, target.as_deref()).await?;
            let client = &target.client;
            if !net(client.schedules_deletion()).await.map_err(user_error)? {
                return Err(user_error(format!(
                    "The Shelter server at {} would delete the project at once, for good, so \
                     nothing was changed",
                    client.server()
                ))
                .hinted(
                    "Delete it in the project's settings on the web, or update the server: it \
                     must advertise the `scheduled-deletion` capability.",
                ));
            }
            let info = fetch_info(client).await?;
            if target
                .recorded_id()?
                .is_some_and(|id| id != info.project_id)
            {
                return Err(mismatch_error(&target));
            }
            let path = one_line(&info.path);
            if cancel {
                net(client.cancel_deletion(&info.project_id))
                    .await
                    .map_err(|err| change_error(err, &target, None))?;
                match split_subproject_path(&info.path) {
                    // The server doesn't say whether the parent's own deletion is scheduled.
                    Some((parent, _)) => writeln!(
                        ui.status(),
                        "{path} is not deleted by itself any more. If {parent} is scheduled for \
                         deletion, {path} still goes with it.",
                        parent = one_line(parent)
                    )?,
                    None => writeln!(
                        ui.status(),
                        "Project {path} stays; no deletion is scheduled any more"
                    )?,
                }
                return Ok(());
            }
            if !yes {
                let scope = deletion_scope(&info);
                if !ui.can_prompt() {
                    return Err(user_error(format!(
                        "Refusing to delete {scope} without confirmation; pass --yes"
                    )));
                }
                let view = net(client.view()).await.map_err(user_error)?;
                writeln!(
                    ui.warning_default(),
                    "This permanently deletes {scope} in 7 days, unless you cancel it:"
                )?;
                {
                    let mut err = ui.stderr();
                    writeln!(err, "  URL:       {}", client.url())?;
                    writeln!(err, "  Bookmarks: {}", view.bookmarks.len())?;
                }
                let answer = ui.prompt("Type the project path to confirm")?;
                if answer.trim() != info.path {
                    return Err(user_error(
                        "The typed path does not match; the project will not be deleted",
                    ));
                }
            }
            let deletion = net(client.delete_project(&info.project_id))
                .await
                .map_err(|err| change_error(err, &target, None))?;
            writeln!(
                ui.status(),
                "Project {path} will be permanently deleted on {}",
                format_time(deletion.delete_at_millis)
            )?;
            let named = match &target.remote {
                Some((name, _)) => name.clone(),
                None => client.url(),
            };
            writeln!(
                ui.hint_default(),
                "Keep it with `shl project delete {named} --cancel` before then."
            )?;
            if let Some(repo_path) = workspace_repo_path(ui, command, target.repo_path).await? {
                let remotes_file = RemotesFile::load(&repo_path).map_err(user_error)?;
                for name in remotes_of(&remotes_file, &info.project_id) {
                    writeln!(
                        ui.hint_default(),
                        "Shelter remote {name} stops working then; remove it with `shl remote \
                         remove {name}`"
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remotes::ObjectFormatEntry;

    const ID: &str = "00112233445566778899aabbccddeeff";
    const OTHER_ID: &str = "ffeeddccbbaa99887766554433221100";

    fn entry(server: &str, path: &str, project_id: &str) -> RemoteEntry {
        RemoteEntry {
            url: format!("{server}/{path}"),
            server: server.into(),
            path: path.into(),
            project_id: project_id.into(),
            default_bookmark: "main".into(),
            max_pack_size: 1 << 30,
            max_inline_pack_size: 8 << 20,
            object_format: ObjectFormatEntry::from_pb(&remotes::default_git_format()),
        }
    }

    fn info(path: &str, default_bookmark: &str) -> pb::ProjectInfo {
        pb::ProjectInfo {
            project_id: hex::decode(ID).unwrap().into(),
            path: path.into(),
            default_bookmark: default_bookmark.into(),
            ..Default::default()
        }
    }

    fn remotes_file() -> RemotesFile {
        let mut remotes = RemotesFile::default();
        remotes.remotes.insert(
            "origin".into(),
            entry("https://host/prefix", "alice/project", ID),
        );
        // Same project through another spelling of the server URL.
        remotes.remotes.insert(
            "mirror".into(),
            entry("http://127.0.0.1:8080", "alice/project", ID),
        );
        remotes.remotes.insert(
            "other".into(),
            entry("https://host/prefix", "alice/other", OTHER_ID),
        );
        remotes
    }

    #[test]
    fn new_path_must_be_a_plain_project_path() {
        assert_eq!(parse_new_path("alice/renamed").unwrap(), "alice/renamed");
        let err = parse_new_path("https://host/alice/renamed").unwrap_err();
        assert!(err.to_string().contains("not a URL"), "{err}");
        let err = parse_new_path("other:alice/renamed").unwrap_err();
        assert!(err.to_string().contains("another server"), "{err}");
        for invalid in [
            "renamed",
            "alice/",
            "/alice/renamed",
            "alice//renamed",
            "acme/tools/demo",
            "alice/x.git",
            "",
        ] {
            let err = parse_new_path(invalid).unwrap_err();
            assert!(
                err.to_string().contains("not a valid project path"),
                "{invalid}: {err}"
            );
        }
    }

    #[test]
    fn repoints_every_remote_of_a_moved_project() {
        let mut remotes = remotes_file();
        let changed = repoint_remotes(&mut remotes, &info("alice/renamed", "main"));
        assert_eq!(
            changed,
            [("mirror".to_owned(), true), ("origin".to_owned(), true)]
        );
        let origin = &remotes.remotes["origin"];
        assert_eq!(origin.url, "https://host/prefix/alice/renamed");
        assert_eq!(origin.server, "https://host/prefix");
        assert_eq!(origin.path, "alice/renamed");
        let mirror = &remotes.remotes["mirror"];
        assert_eq!(mirror.url, "http://127.0.0.1:8080/alice/renamed");
        assert_eq!(mirror.path, "alice/renamed");
        assert_eq!(
            remotes.remotes["other"],
            entry("https://host/prefix", "alice/other", OTHER_ID)
        );
    }

    #[test]
    fn updates_the_default_bookmark_without_moving() {
        let mut remotes = remotes_file();
        let changed = repoint_remotes(&mut remotes, &info("alice/project", "trunk"));
        assert_eq!(
            changed,
            [("mirror".to_owned(), false), ("origin".to_owned(), false)]
        );
        assert_eq!(remotes.remotes["origin"].default_bookmark, "trunk");
        assert_eq!(
            remotes.remotes["origin"].url,
            "https://host/prefix/alice/project"
        );
        assert_eq!(remotes.remotes["other"].default_bookmark, "main");
    }

    #[test]
    fn unchanged_project_changes_no_remote() {
        let mut remotes = remotes_file();
        assert!(repoint_remotes(&mut remotes, &info("alice/project", "main")).is_empty());
        assert_eq!(remotes, remotes_file());
    }

    #[test]
    fn finds_the_remotes_of_a_project() {
        let remotes = remotes_file();
        assert_eq!(
            remotes_of(&remotes, &hex::decode(ID).unwrap()),
            ["mirror", "origin"]
        );
        assert!(remotes_of(&remotes, &[0; 16]).is_empty());
    }
}
