//! `shl proposal` (`shl pr`): Shelter proposals from the command line.
//!
//! An anonymous proposal `#N` lives on the server as the proposal ref
//! `pr-N`, which the server only sends to fetches that name it. A repository opts in per
//! proposal: `shl proposal fetch N` tracks it in
//! `.jj/repo/shelter/proposals.toml` ([`crate::proposals_file`]), and every
//! later `shl fetch` updates it. A tracked proposal shows up in `jj log` as
//! the untracked remote bookmark `pr-N@<remote>`; when the server rebases it,
//! local descendants follow, and once it is merged or closed (the server
//! deletes `pr-N`) the next fetch untracks it.
//!
//! Updating a proposal is a compare-and-swap push of `pr-N` from its last
//! seen commit ([`update_proposal`]); creating one uploads its packs
//! ([`crate::push::upload_head`]) for the REST create.

use std::collections::BTreeMap;
use std::io::Write as _;

use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
use jj_cli::git_util::print_git_import_stats;
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RefNameBuf;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::Repo as _;
use shelter_proto::pb;
use shelter_proto::refs::proposal_ref_name;

use crate::fetch;
use crate::fetch::BookmarkScope;
use crate::fetch::FetchScope;
use crate::load_remote;
use crate::proposals_file::ProposalsFile;
use crate::push;
use crate::push::PushOptions;
use crate::push::RefUpdate;
use crate::remotes;
use crate::remotes::RemoteEntry;
use crate::user_err;

/// Work with proposals (Shelter's pull requests)
#[derive(clap::Args, Clone, Debug)]
pub struct ProposalArgs {
    #[command(subcommand)]
    command: ProposalCommand,
}

#[derive(clap::Subcommand, Clone, Debug)]
enum ProposalCommand {
    /// Track a proposal and fetch its ref `pr-N`
    ///
    /// The proposal appears as `pr-N@<remote>`, an untracked remote bookmark,
    /// and every `shl fetch` updates it until it is merged or closed. Only
    /// anonymous proposals have a `pr-N` ref; a proposal from a bookmark comes
    /// with `shl fetch`.
    Fetch(TrackArgs),
    /// Stop tracking a proposal and remove `pr-N@<remote>`
    Untrack(TrackArgs),
}

#[derive(clap::Args, Clone, Debug)]
struct TrackArgs {
    /// The proposal's number (`#N`)
    #[arg(value_parser = clap::value_parser!(u64).range(1..))]
    number: u64,
    /// The Shelter remote (default: the only remote, or `origin`)
    #[arg(long)]
    remote: Option<String>,
}

pub async fn cmd_proposal(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ProposalArgs,
) -> Result<(), CommandError> {
    match &args.command {
        ProposalCommand::Fetch(args) => cmd_fetch(ui, command, args).await,
        ProposalCommand::Untrack(args) => cmd_untrack(ui, command, args).await,
    }
}

async fn cmd_fetch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &TrackArgs,
) -> Result<(), CommandError> {
    let number = args.number;
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, entry) = load_remote(&workspace_command, args.remote.as_deref())?;
    let options = fetch::import_options(ui, &workspace_command)?;
    let repo_path = workspace_command.repo_path().to_owned();
    let was_tracked = ProposalsFile::load(&repo_path)
        .map_err(user_err)?
        .get(&remote_name, number)
        .is_some();
    let name = proposal_ref_name(number);
    let scope = FetchScope {
        bookmarks: BookmarkScope::None,
        skip_tags: true,
        proposals: vec![name.clone()],
    };
    let mut tx = workspace_command.start_transaction();
    let remote = RemoteName::new(&remote_name);
    let fetched =
        fetch::fetch_into(tx.repo_mut(), &repo_path, remote, &entry, &scope, &options).await?;
    let target = fetched.proposals.get(&name).cloned().flatten();
    let missing = || {
        user_error(format!(
            "Shelter remote {remote_name} has no proposal ref {name}"
        ))
        .hinted(
            "Only open anonymous proposals have a `pr-N` ref; the branch of a proposal from a \
             bookmark comes with `shl fetch`.",
        )
    };
    if target.is_none() && !was_tracked {
        return Err(missing());
    }
    fetch::print_transfer(ui, &fetched.outcome)?;
    print_git_import_stats(ui, &tx, &fetched.stats)?;
    tx.finish(
        ui,
        format!("fetch proposal #{number} from shelter remote {remote_name}"),
    )
    .await?;
    fetch::record_tracked_proposals(ui, &repo_path, &remote_name, &fetched.proposals)?;
    drop(fetched.lock);
    if target.is_none() {
        return Err(missing());
    }
    writeln!(
        ui.status(),
        "Tracking proposal #{number} as {}.",
        RefName::new(&name).to_remote_symbol(remote)
    )?;
    Ok(())
}

async fn cmd_untrack(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &TrackArgs,
) -> Result<(), CommandError> {
    let number = args.number;
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, _) = load_remote(&workspace_command, args.remote.as_deref())?;
    let options = fetch::import_options(ui, &workspace_command)?;
    let repo_path = workspace_command.repo_path().to_owned();
    let mut file = ProposalsFile::load(&repo_path).map_err(user_err)?;
    let name = proposal_ref_name(number);
    let remote = RemoteName::new(&remote_name);
    let symbol = RefName::new(&name).to_remote_symbol(remote);
    let present = workspace_command
        .repo()
        .view()
        .get_remote_bookmark(symbol)
        .is_present();
    if !present && file.get(&remote_name, number).is_none() {
        return Err(user_error(format!(
            "Proposal #{number} is not tracked on Shelter remote {remote_name}"
        )));
    }
    if present {
        let lock = remotes::lock_refs(&repo_path)?;
        let mut tx = workspace_command.start_transaction();
        let heads = tx.repo().view().heads().iter().cloned().collect();
        let stats = fetch::import_proposals(
            tx.repo_mut(),
            remote,
            &BTreeMap::from([(name.clone(), None)]),
            &options,
            heads,
            &[],
        )
        .await?;
        print_git_import_stats(ui, &tx, &stats)?;
        tx.finish(
            ui,
            format!("untrack proposal #{number} of shelter remote {remote_name}"),
        )
        .await?;
        file.untrack(&remote_name, number);
        file.save(&repo_path).map_err(user_err)?;
        drop(lock);
    } else {
        file.untrack(&remote_name, number);
        file.save(&repo_path).map_err(user_err)?;
    }
    writeln!(ui.status(), "Stopped tracking proposal #{number}.")?;
    Ok(())
}

/// Moves the tracked proposal `#number` on `remote_name` from its last seen
/// commit to `head`: a compare-and-swap push of `pr-N` after the push safety
/// checks (`options`). On acceptance `pr-N@<remote>` and the tracking file
/// point at the pushed head (re-signed per `git.sign-on-push`), which is
/// returned; `None` after a dry run or when `head` already is the
/// proposal's head.
#[expect(dead_code, reason = "called by `shl pr` update")]
pub async fn update_proposal(
    ui: &Ui,
    workspace_command: &mut WorkspaceCommandHelper,
    remote_name: &str,
    entry: &mut RemoteEntry,
    number: u64,
    head: CommitId,
    options: &PushOptions,
) -> Result<Option<CommitId>, CommandError> {
    let repo_path = workspace_command.repo_path().to_owned();
    let before = ProposalsFile::load(&repo_path)
        .map_err(user_err)?
        .get(remote_name, number)
        .ok_or_else(|| {
            user_error(format!(
                "Proposal #{number} is not tracked on Shelter remote {remote_name}"
            ))
            .hinted(format!("Run `shl proposal fetch {number}` first."))
        })?
        .last_seen_commit_id()
        .map_err(user_err)?;
    if before == head {
        writeln!(ui.status(), "Nothing changed.")?;
        return Ok(None);
    }
    let remote = RemoteName::new(remote_name);
    let tx = workspace_command.start_transaction();
    push::validate_heads(ui, &tx, remote, std::slice::from_ref(&head), options).await?;
    let update = RefUpdate {
        kind: pb::RefKind::Proposal,
        name: RefNameBuf::from(proposal_ref_name(number)),
        before: Some(before),
        after: Some(head),
    };
    let description = format!("push proposal #{number} to shelter remote {remote_name}");
    let Some(accepted) =
        push::push_refs(ui, tx, remote_name, entry, vec![update], description, options).await?
    else {
        return Ok(None);
    };
    let Some(head) = accepted.into_iter().find_map(|update| update.after) else {
        return Ok(None);
    };
    let mut file = ProposalsFile::load(&repo_path).map_err(user_err)?;
    file.track(remote_name, number, &head);
    file.save(&repo_path).map_err(user_err)?;
    Ok(Some(head))
}
