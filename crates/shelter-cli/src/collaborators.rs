//! `shl project collaborators` and `shl project invites`: who works on a
//! project, over the REST API (`…/projects/{owner}/{name}/collaborators` and
//! `/api/v1/user/project-invites`).

use std::io::Write as _;

use jj_cli::cli_util::CommandHelper;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
use jj_cli::ui::Ui;
use shelter_proto::rest::Collaborators;
use shelter_proto::rest::ProjectInvite;
use shelter_proto::rest::ProjectRole;

use crate::display::date;
use crate::display::print_table;
use crate::keys::ServerArgs;
use crate::keys::server_client;
use crate::project::Target;
use crate::project::change_error;
use crate::project::resolve_target;
use crate::runtime::net;

#[derive(clap::Subcommand, Clone, Debug)]
pub enum CollaboratorsCommand {
    /// List the owner, the collaborators and the open invites
    ///
    /// Project maintainers only.
    List {
        /// Shelter remote name, or a project (URL, `SERVER:owner/name` or
        /// `owner/name`) (default: the workspace's default remote)
        target: Option<String>,
    },
    /// Invite a user of the server
    ///
    /// The invite gives no access before they accept it, with `shl project
    /// invites accept` or on their home page. Project admins only.
    Invite {
        /// Username
        username: String,
        /// Shelter remote name, or a project (URL, `SERVER:owner/name` or
        /// `owner/name`) (default: the workspace's default remote)
        target: Option<String>,
        /// `admin`, `maintainer` or `contributor`
        #[arg(long, default_value_t = ProjectRole::Contributor)]
        role: ProjectRole,
    },
    /// Change the role of a collaborator or of an open invite
    ///
    /// Project admins only.
    Role {
        /// Username
        username: String,
        /// `admin`, `maintainer` or `contributor`
        role: ProjectRole,
        /// Shelter remote name, or a project (URL, `SERVER:owner/name` or
        /// `owner/name`) (default: the workspace's default remote)
        target: Option<String>,
    },
    /// Remove a collaborator, or cancel an open invite
    ///
    /// They are unassigned from the project's open issues. Project admins
    /// only; use `leave` to go yourself.
    Remove {
        /// Username
        username: String,
        /// Shelter remote name, or a project (URL, `SERVER:owner/name` or
        /// `owner/name`) (default: the workspace's default remote)
        target: Option<String>,
    },
    /// Leave a project that you are a collaborator of
    ///
    /// You lose your role, and can't read the project while it is private.
    /// You are unassigned from its open issues. The owner can't leave. Asks
    /// for confirmation, unless --yes is given.
    Leave {
        /// Shelter remote name, or a project (URL, `SERVER:owner/name` or
        /// `owner/name`) (default: the workspace's default remote)
        target: Option<String>,
        /// Leave without asking for confirmation
        #[arg(long)]
        yes: bool,
    },
}

#[derive(clap::Subcommand, Clone, Debug)]
pub enum InvitesCommand {
    /// List the projects you are invited to
    List {
        #[command(flatten)]
        server: ServerArgs,
    },
    /// Accept the invite to a project
    Accept {
        /// Project: a URL, `SERVER:owner/name` or `owner/name`
        project: String,
    },
    /// Decline the invite to a project
    Decline {
        /// Project: a URL, `SERVER:owner/name` or `owner/name`
        project: String,
    },
}

/// `username` as typed, without a leading `@`.
fn plain(username: &str) -> &str {
    username.trim_start_matches('@')
}

fn print_people(ui: &Ui, people: &Collaborators) -> std::io::Result<()> {
    let owner = people.owner.iter().map(|owner| {
        [
            owner.username.to_string(),
            "owner".to_owned(),
            owner.display_name.to_string(),
        ]
    });
    let others = people.people.iter().map(|person| {
        let invited = if person.pending_invite {
            " (invited)"
        } else {
            ""
        };
        [
            person.username.to_string(),
            format!("{}{invited}", person.role),
            person.display_name.to_string(),
        ]
    });
    print_table(ui, ["USER", "ROLE", "NAME"], owner.chain(others))
}

pub async fn cmd_collaborators(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: CollaboratorsCommand,
) -> Result<(), CommandError> {
    // A remote names the project it was set up with, not another one that took over the path.
    let resolve = async |ui: &Ui, target: Option<String>| {
        let target = resolve_target(ui, command, target.as_deref()).await?;
        let project_id = target.recorded_id()?;
        Ok::<_, CommandError>((target, project_id))
    };
    let failed = |target: &Target, err| change_error(err, target, None);
    match subcommand {
        CollaboratorsCommand::List { target } => {
            let (target, id) = resolve(ui, target).await?;
            let people = net(target.client.collaborators(id.as_deref()))
                .await
                .map_err(|err| failed(&target, err))?;
            print_people(ui, &people)?;
        }
        CollaboratorsCommand::Invite {
            username,
            target,
            role,
        } => {
            let (target, id) = resolve(ui, target).await?;
            let client = &target.client;
            let invited = client.invite_collaborator(id.as_deref(), plain(&username), role);
            let invited = net(invited).await.map_err(|err| failed(&target, err))?;
            writeln!(
                ui.status(),
                "Invited @{} to {} as {}",
                invited.username,
                target.client.project_path(),
                invited.role
            )?;
            writeln!(
                ui.hint_default(),
                "They accept with `shl project invites accept {}`, or on their home page.",
                target.client.url()
            )?;
        }
        CollaboratorsCommand::Role {
            username,
            role,
            target,
        } => {
            let (target, id) = resolve(ui, target).await?;
            let client = &target.client;
            let changed = client.change_collaborator(id.as_deref(), plain(&username), role);
            let person = net(changed).await.map_err(|err| failed(&target, err))?;
            let whose = if person.pending_invite {
                "The invite of "
            } else {
                ""
            };
            writeln!(
                ui.status(),
                "{whose}@{} is now {} on {}",
                person.username,
                person.role,
                target.client.project_path()
            )?;
        }
        CollaboratorsCommand::Remove { username, target } => {
            let (target, id) = resolve(ui, target).await?;
            let client = &target.client;
            let removed = client.remove_collaborator(id.as_deref(), plain(&username));
            let person = net(removed).await.map_err(|err| failed(&target, err))?;
            let path = target.client.project_path();
            if person.pending_invite {
                writeln!(
                    ui.status(),
                    "Cancelled the invite of @{} to {path}",
                    person.username
                )?;
            } else {
                writeln!(ui.status(), "Removed @{} from {path}", person.username)?;
            }
        }
        CollaboratorsCommand::Leave { target, yes } => {
            let (target, id) = resolve(ui, target).await?;
            let path = target.client.project_path();
            if !yes {
                if !ui.can_prompt() {
                    return Err(user_error(format!(
                        "Refusing to leave {path} without confirmation; pass --yes"
                    )));
                }
                writeln!(
                    ui.warning_default(),
                    "You lose your role on {path}, and can't read it while it is private."
                )?;
                if !ui.prompt_yes_no(&format!("Leave {path}?"), Some(false))? {
                    return Err(user_error(format!("You did not leave {path}")));
                }
            }
            net(target.client.leave_project(id.as_deref()))
                .await
                .map_err(|err| failed(&target, err))?;
            writeln!(ui.status(), "Left {path}")?;
        }
    }
    Ok(())
}

/// Accepts or declines the invite to `project`.
async fn answer(
    ui: &Ui,
    command: &CommandHelper,
    project: &str,
    accept: bool,
) -> Result<(String, ProjectInvite), CommandError> {
    let client = resolve_target(ui, command, Some(project)).await?.client;
    let invites = net(client.project_invites()).await.map_err(user_error)?;
    let path = client.project_path();
    let invite = invites
        .into_iter()
        .find(|invite| *invite.path == *path)
        .ok_or_else(|| {
            user_error(format!("You have no open invite to {}", client.url()))
                .hinted("List your invites with `shl project invites list`.")
        })?;
    net(client.answer_project_invite(&invite.id, accept))
        .await
        .map_err(user_error)?;
    Ok((path.to_owned(), invite))
}

pub async fn cmd_invites(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: InvitesCommand,
) -> Result<(), CommandError> {
    match subcommand {
        InvitesCommand::List { server } => {
            let client = server_client(ui, command, &server).await?;
            let invites = net(client.project_invites()).await.map_err(user_error)?;
            if invites.is_empty() {
                writeln!(ui.status(), "No open invites on {}", client.server())?;
            } else {
                let rows = invites.iter().map(|invite| {
                    [
                        invite.path.to_string(),
                        invite.role.to_string(),
                        date(&invite.created_at),
                    ]
                });
                print_table(ui, ["PROJECT", "ROLE", "INVITED"], rows)?;
            }
        }
        InvitesCommand::Accept { project } => {
            let (path, invite) = answer(ui, command, &project, true).await?;
            writeln!(ui.status(), "Joined {path} as {}", invite.role)?;
        }
        InvitesCommand::Decline { project } => {
            let (path, _) = answer(ui, command, &project, false).await?;
            writeln!(ui.status(), "Declined the invite to {path}")?;
        }
    }
    Ok(())
}
