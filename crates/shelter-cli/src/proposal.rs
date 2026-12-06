//! `shl proposal` (`shl pr`): Shelter proposals from the command line.
//!
//! An anonymous proposal `#N` lives on the server as the proposal ref
//! `pr-N`, which the server only sends to fetches that name it. A repository opts in per
//! proposal: `shl proposal fetch N` tracks it in
//! `.jj/repo/shelter/proposals.toml` ([`crate::proposals_file`]), and every
//! later `shl fetch` updates it. A tracked proposal shows up in `jj log` as
//! the untracked remote bookmark `pr-N@<remote>`; when the server rebases it,
//! local descendants follow, and once it is merged or closed (the server
//! deletes `pr-N`) the next fetch untracks it. `shl` leaves tracked proposal
//! refs out of `builtin_immutable_heads()` (see `main.rs`), so their commits
//! stay amendable.
//!
//! `shl pr` without a subcommand creates or updates a proposal
//! ([`cmd_propose`]). Updating one is a compare-and-swap push of `pr-N` from
//! its last seen commit ([`update_proposal`]); creating one uploads its packs
//! ([`crate::push::upload_head`]) and opens it over the REST API
//! (`POST /api/v1/projects/{owner}/{name}/proposals`), which publishes `pr-N`; the
//! new proposal is tracked right away. A bookmark proposal (`-b`) pushes its
//! bookmark like `shl push -b` and opens the proposal for it.
//!
//! Every command but `untrack` (which only changes this repository) needs a
//! server that advertises the `proposals` capability.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;

use futures::TryStreamExt as _;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::RevisionArg;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::cli_util::WorkspaceCommandTransaction;
use jj_cli::cli_util::short_commit_hash;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::cli_error;
use jj_cli::command_error::user_error;
use jj_cli::git_util::print_git_import_stats;
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RefNameBuf;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::Repo as _;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetStreamExt as _;
use shelter_proto::pb;
use shelter_proto::refs::proposal_ref_name;

use crate::client::Client;
use crate::client::CreateProposal;
use crate::client::ProposalDetail;
use crate::client::ProposalGroup;
use crate::client::ProposalPatch;
use crate::client::ProposalQuery;
use crate::client::ProposalSource;
use crate::client::ProposalSummary;
use crate::client::ServerError;
use crate::client::is_server_error;
use crate::fetch;
use crate::fetch::BookmarkScope;
use crate::fetch::FetchScope;
use crate::load_remote;
use crate::pending::PendingPacks;
use crate::proposals_file::ProposalsFile;
use crate::push;
use crate::push::PushOptions;
use crate::push::RefUpdate;
use crate::remotes;
use crate::remotes::RemoteEntry;
use crate::runtime::net;
use crate::user_err;

/// Work with proposals (Shelter's pull requests)
///
/// Without a subcommand, proposes a stack of changes: the target revision
/// (`-r`, default `@` if it has changes, else `@-`) and its ancestors that
/// aren't in the target bookmark (`--to`, default the project's default
/// bookmark, as last fetched: `BOOKMARK@<remote>`). `shl pr` updates the
/// tracked anonymous proposal the stack belongs to, or opens a new one:
///
/// 1. A tracked `pr-N@<remote>` whose change is the target revision (also
///    after rewriting it) is updated to the target; otherwise one whose
///    change has a commit among the target's descendants (the target is
///    inside the proposal, e.g. after amending a change below its head) is
///    updated to that commit, its new head.
/// 2. Otherwise a tracked `pr-N@<remote>` whose change is in the stack is
///    updated, extending it to the target.
/// 3. With no tracked proposal found, a new anonymous proposal is opened
///    and tracked as `pr-N@<remote>`.
/// 4. When a rule finds several proposals, `shl pr` refuses: pass the
///    number (`shl pr NUMBER`) or `--new`, which skips rules 1 and 2.
///
/// The title defaults to the first line of the oldest change's description,
/// the body to the rest of it when the stack is a single change.
#[derive(clap::Args, Clone, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ProposalArgs {
    #[command(subcommand)]
    command: Option<ProposalCommand>,
    #[command(flatten)]
    propose: ProposeArgs,
}

#[derive(clap::Args, Clone, Debug)]
struct ProposeArgs {
    /// Update proposal `#NUMBER` (tracked) instead of finding it
    #[arg(
        value_parser = clap::value_parser!(u64).range(1..),
        conflicts_with_all = ["bookmark", "new"]
    )]
    number: Option<u64>,
    /// The head of the stack (default: `@` if it has changes, else `@-`)
    #[arg(long, short, value_name = "REVSET", conflicts_with = "bookmark")]
    revision: Option<RevisionArg>,
    /// Propose a bookmark, pushing it first if it moved
    #[arg(long, short, value_name = "BOOKMARK", conflicts_with = "new")]
    bookmark: Option<String>,
    /// The bookmark to merge into (default: the project's default bookmark)
    #[arg(long, value_name = "BOOKMARK")]
    to: Option<String>,
    /// The title (default: the first line of the oldest change's description)
    #[arg(long, short)]
    title: Option<String>,
    /// The description (default: the rest of the description of a
    /// single-change stack)
    #[arg(long = "body", short = 'm', value_name = "BODY")]
    body: Option<String>,
    /// Open the proposal as a draft, or turn it into one
    #[arg(long)]
    draft: bool,
    /// Add a cut point after these changes, splitting the stack into merge
    /// groups (can be repeated)
    #[arg(long, value_name = "REVSET")]
    cut: Vec<RevisionArg>,
    /// Open a new proposal even if the stack contains a tracked one
    #[arg(long)]
    new: bool,
    /// Only show what would happen; push and change nothing
    #[arg(long)]
    dry_run: bool,
    /// Print the proposal's web page URL
    #[arg(long)]
    web: bool,
    /// The Shelter remote (default: the only remote, or `origin`)
    #[arg(long)]
    remote: Option<String>,
}

#[derive(clap::Subcommand, Clone, Debug)]
enum ProposalCommand {
    /// List the project's proposals, most recently updated first
    List(ListArgs),
    /// Show a proposal: its stack, merge groups, and state
    View(ViewArgs),
    /// Track a proposal and fetch its ref `pr-N`
    ///
    /// The proposal appears as `pr-N@<remote>`, an untracked remote bookmark,
    /// and every `shl fetch` updates it until it is merged or closed. Only
    /// anonymous proposals have a `pr-N` ref; a proposal from a bookmark comes
    /// with `shl fetch`.
    Fetch(TrackArgs),
    /// Start a new change on top of a proposal (or one of its merge groups)
    ///
    /// An anonymous proposal that isn't tracked yet is fetched and tracked
    /// first.
    Checkout(CheckoutArgs),
    /// Stop tracking a proposal and remove `pr-N@<remote>`
    ///
    /// Commits only `pr-N@<remote>` kept visible are abandoned; commits
    /// other visible heads reach (e.g. your work on top of the proposal)
    /// stay.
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

#[derive(clap::Args, Clone, Debug)]
struct ListArgs {
    /// Only proposals you authored
    #[arg(long)]
    mine: bool,
    /// Only proposals in this state
    #[arg(long, value_parser = ["open", "draft", "merged", "closed"])]
    state: Option<String>,
    /// The Shelter remote (default: the only remote, or `origin`)
    #[arg(long)]
    remote: Option<String>,
}

#[derive(clap::Args, Clone, Debug)]
struct ViewArgs {
    /// The proposal's number (default: the tracked proposal of `@`'s stack)
    #[arg(value_parser = clap::value_parser!(u64).range(1..))]
    number: Option<u64>,
    /// Print the proposal's web page URL instead
    #[arg(long)]
    web: bool,
    /// The Shelter remote (default: the only remote, or `origin`)
    #[arg(long)]
    remote: Option<String>,
}

#[derive(clap::Args, Clone, Debug)]
struct CheckoutArgs {
    /// The proposal's number (`#N`)
    #[arg(value_parser = clap::value_parser!(u64).range(1..))]
    number: u64,
    /// Check out the tip of this unmerged merge group (1 = the next to
    /// merge) instead of the proposal's head
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    group: Option<u64>,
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
        None => cmd_propose(ui, command, &args.propose).await,
        Some(ProposalCommand::List(args)) => cmd_list(ui, command, args).await,
        Some(ProposalCommand::View(args)) => cmd_view(ui, command, args).await,
        Some(ProposalCommand::Fetch(args)) => cmd_fetch_proposal(ui, command, args).await,
        Some(ProposalCommand::Checkout(args)) => cmd_checkout(ui, command, args).await,
        Some(ProposalCommand::Untrack(args)) => cmd_untrack(ui, command, args).await,
    }
}

/// Refuses to work with proposals on a server that doesn't host them (no
/// `proposals` capability): it would ignore proposal refs and has no
/// proposals API.
async fn require_proposals(client: &Client, remote_name: &str) -> Result<(), CommandError> {
    if net(client.supports_proposals()).await.map_err(user_err)? {
        return Ok(());
    }
    Err(user_error(format!(
        "The server of Shelter remote {remote_name} doesn't support proposals"
    ))
    .hinted("Proposals need a Shelter server that advertises the `proposals` capability."))
}

/// `shl proposal fetch`.
async fn cmd_fetch_proposal(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &TrackArgs,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, entry) = load_remote(&workspace_command, args.remote.as_deref())?;
    require_proposals(&entry.client().map_err(user_err)?, &remote_name).await?;
    track_proposal(
        ui,
        &mut workspace_command,
        &remote_name,
        &entry,
        args.number,
    )
    .await
}

/// Tracks anonymous proposal `#number` and fetches `pr-N`.
async fn track_proposal(
    ui: &Ui,
    workspace_command: &mut WorkspaceCommandHelper,
    remote_name: &str,
    entry: &RemoteEntry,
    number: u64,
) -> Result<(), CommandError> {
    let options = fetch::import_options(ui, workspace_command)?;
    let repo_path = workspace_command.repo_path().to_owned();
    let was_tracked = ProposalsFile::load(&repo_path)
        .map_err(user_err)?
        .get(remote_name, number)
        .is_some();
    let name = proposal_ref_name(number);
    let scope = FetchScope {
        bookmarks: BookmarkScope::None,
        skip_tags: true,
        proposals: vec![name.clone()],
    };
    let mut tx = workspace_command.start_transaction();
    let remote = RemoteName::new(remote_name);
    let fetched = fetch::fetch_into(
        ui,
        tx.repo_mut(),
        &repo_path,
        remote,
        entry,
        &scope,
        &options,
    )
    .await?;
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
    fetch::record_tracked_proposals(ui, &repo_path, remote_name, &fetched.proposals)?;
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
    let name = proposal_ref_name(number);
    let remote = RemoteName::new(&remote_name);
    let symbol = RefName::new(&name).to_remote_symbol(remote);
    let lock = remotes::lock_refs(&repo_path)?;
    let mut file = ProposalsFile::load(&repo_path).map_err(user_err)?;
    let old_target = workspace_command
        .repo()
        .view()
        .get_remote_bookmark(symbol)
        .target
        .clone();
    if old_target.is_absent() && file.get(&remote_name, number).is_none() {
        return Err(user_error(format!(
            "Proposal #{number} is not tracked on Shelter remote {remote_name}"
        )));
    }
    if old_target.is_present() {
        let mut tx = workspace_command.start_transaction();
        let heads: Vec<CommitId> = tx.repo().view().heads().iter().cloned().collect();
        // Unlike a deletion on the server, untracking is a local choice:
        // whatever other visible heads (e.g. your work on top of the
        // proposal) reach stays.
        let kept_heads: Vec<CommitId> = heads
            .iter()
            .filter(|head| !old_target.added_ids().any(|id| id == *head))
            .cloned()
            .collect();
        let stats = fetch::import_proposals(
            tx.repo_mut(),
            remote,
            &BTreeMap::from([(name.clone(), None)]),
            &options,
            heads,
            &[],
            &kept_heads,
        )
        .await?;
        print_git_import_stats(ui, &tx, &stats)?;
        tx.finish(
            ui,
            format!("untrack proposal #{number} of shelter remote {remote_name}"),
        )
        .await?;
    }
    file.untrack(&remote_name, number);
    file.save(&repo_path).map_err(user_err)?;
    drop(lock);
    writeln!(ui.status(), "Stopped tracking proposal #{number}.")?;
    Ok(())
}

/// Moves the tracked proposal `#number` on `remote_name` from its last seen
/// commit to `head`: a compare-and-swap push of `pr-N` after the push safety
/// checks (`options`). On acceptance `pr-N@<remote>` and the tracking file
/// point at the pushed head (re-signed per `git.sign-on-push`), which is
/// returned; `None` after a dry run or when `head` already is the
/// proposal's head.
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
    let Some(accepted) = push::push_refs(
        ui,
        tx,
        remote_name,
        entry,
        vec![update],
        description,
        options,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some(head) = accepted.into_iter().find_map(|update| update.after) else {
        return Ok(None);
    };
    let lock = remotes::lock_refs(&repo_path)?;
    let mut file = ProposalsFile::load(&repo_path).map_err(user_err)?;
    file.track(remote_name, number, &head);
    file.save(&repo_path).map_err(user_err)?;
    drop(lock);
    Ok(Some(head))
}

/// Creates or updates a proposal: `shl pr` without a subcommand.
async fn cmd_propose(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ProposeArgs,
) -> Result<(), CommandError> {
    if command.global_args().no_integrate_operation {
        return Err(cli_error(
            "--no-integrate-operation is not respected; use --dry-run",
        ));
    }
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, mut entry) = load_remote(&workspace_command, args.remote.as_deref())?;
    let client = entry.client().map_err(user_err)?;
    require_proposals(&client, &remote_name).await?;
    let options = PushOptions {
        dry_run: args.dry_run,
        ..PushOptions::default()
    };
    let cuts = cut_change_ids(ui, &workspace_command, &args.cut).await?;
    let mut proposer = Proposer {
        ui,
        remote_name: &remote_name,
        entry: &mut entry,
        client: &client,
        args,
        cuts,
        options,
    };
    if let Some(bookmark) = &args.bookmark {
        return proposer
            .propose_bookmark(&mut workspace_command, bookmark)
            .await;
    }
    let target = target_commit(proposer.ui, &workspace_command, args.revision.as_ref()).await?;
    let found = match args.number {
        Some(number) => Some((number, target.id().clone())),
        None if args.new => None,
        None => {
            let base = stack_base(&workspace_command, &remote_name, proposer.to_bookmark())?;
            let stack = stack_commits(&workspace_command, &base, target.id()).await?;
            resolve_tracked(&workspace_command, &remote_name, &target, &stack).await?
        }
    };
    match found {
        Some((number, head)) => {
            if head != *target.id() {
                writeln!(
                    proposer.ui.status(),
                    "{} is inside proposal #{number}; proposing its head {}.",
                    short_commit_hash(target.id()),
                    short_commit_hash(&head)
                )?;
            }
            proposer.update(&mut workspace_command, number, head).await
        }
        None => {
            proposer
                .create_anonymous(&mut workspace_command, &target)
                .await
        }
    }
}

/// The shared state of one `shl pr` create or update.
struct Proposer<'a> {
    ui: &'a Ui,
    remote_name: &'a str,
    entry: &'a mut RemoteEntry,
    client: &'a Client,
    args: &'a ProposeArgs,
    /// Change IDs (reverse hex) of `--cut`.
    cuts: Vec<String>,
    options: PushOptions,
}

impl Proposer<'_> {
    /// The target bookmark: `--to`, else the project's default bookmark.
    fn to_bookmark(&self) -> &str {
        self.args
            .to
            .as_deref()
            .unwrap_or(&self.entry.default_bookmark)
    }

    /// The stack `base..head` the proposal would hold, newest first, where
    /// `base` is the target bookmark on the remote ([`stack_base`]).
    async fn stack(
        &self,
        workspace_command: &WorkspaceCommandHelper,
        head: &CommitId,
    ) -> Result<Vec<Commit>, CommandError> {
        let base = stack_base(workspace_command, self.remote_name, self.to_bookmark())?;
        let stack = stack_commits(workspace_command, &base, head).await?;
        if stack.is_empty() {
            return Err(user_error(format!(
                "Nothing to propose: {} is already in {}",
                short_commit_hash(head),
                self.to_bookmark()
            )));
        }
        Ok(stack)
    }

    /// The title and body of a new proposal for `stack` (newest first):
    /// `-t`/`-m`, else the oldest change's first description line and, for a
    /// single change, the rest of its description.
    fn title_and_body(&self, stack: &[Commit]) -> Result<(String, String), CommandError> {
        let title = match &self.args.title {
            Some(title) => title.clone(),
            None => stack
                .last()
                .and_then(|oldest| oldest.description().lines().next())
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    user_error("The oldest change has no description to use as the title")
                        .hinted("Pass a title with `-t TITLE`.")
                })?,
        };
        let body = match (&self.args.body, stack) {
            (Some(body), _) => body.clone(),
            (None, [single]) => single
                .description()
                .split_once('\n')
                .map_or("", |(_, rest)| rest)
                .trim()
                .to_owned(),
            (None, _) => String::new(),
        };
        Ok((title, body))
    }

    /// Opens an anonymous proposal for `target` and tracks it. An open or
    /// draft anonymous proposal of the caller that already has the head
    /// (opened by an earlier `shl pr` whose response or local steps were
    /// lost) is tracked instead of opening another one.
    async fn create_anonymous(
        &mut self,
        workspace_command: &mut WorkspaceCommandHelper,
        target: &Commit,
    ) -> Result<(), CommandError> {
        let stack = self.stack(workspace_command, target.id()).await?;
        let (title, body) = self.title_and_body(&stack)?;
        let repo_path = workspace_command.repo_path().to_owned();
        let remote = RemoteName::new(self.remote_name);
        let mut tx = workspace_command.start_transaction();
        push::validate_heads(
            self.ui,
            &tx,
            remote,
            std::slice::from_ref(target.id()),
            &self.options,
        )
        .await?;
        // The create allocates the number; `pr-new` names the update in the
        // push summary.
        let update = RefUpdate {
            kind: pb::RefKind::Proposal,
            name: RefNameBuf::from("pr-new"),
            before: None,
            after: Some(target.id().clone()),
        };
        let updates = push::prepare_updates(
            self.ui,
            &mut tx,
            remote,
            self.entry,
            vec![update],
            &self.options,
        )
        .await?;
        let head = updates
            .into_iter()
            .find_map(|update| update.after)
            .expect("the proposal update has a head");
        if !self.options.dry_run
            && !self.args.new
            && let Some(number) = self.find_created(&repo_path, &head).await?
        {
            writeln!(
                self.ui.status(),
                "Proposal #{number} already has head {} (opened by an earlier `shl pr`).",
                short_commit_hash(&head)
            )?;
            return self.track_created(tx, &repo_path, number, &head).await;
        }
        let Some(packs) = push::upload_head(
            self.ui,
            tx.repo(),
            &repo_path,
            self.remote_name,
            self.entry,
            &head,
            self.options.dry_run,
        )
        .await?
        else {
            writeln!(
                self.ui.status(),
                "Would create proposal \"{title}\" ({} changes into {}).",
                stack.len(),
                self.to_bookmark()
            )?;
            return Ok(());
        };
        let mut request = CreateProposal {
            title,
            body,
            to_bookmark: self.args.to.clone(),
            draft: self.args.draft,
            cuts: self.cuts.clone(),
            source: ProposalSource::Anonymous {
                head_commit_id: head.hex(),
                packs,
            },
        };
        let mut resent = false;
        let detail = loop {
            let err = match net(self.client.create_proposal(&request)).await {
                Ok(detail) => break detail,
                Err(err) => err,
            };
            let ProposalSource::Anonymous { packs, .. } = &mut request.source else {
                unreachable!("an anonymous create");
            };
            if !resent
                && !packs.is_empty()
                && (is_server_error(&err, "unknown_pack")
                    || is_server_error(&err, "missing_object"))
            {
                // Like `shl push`: the server lost (or never had) packs an
                // earlier upload left pending; send them again, once.
                resent = true;
                PendingPacks::load(&repo_path, self.remote_name)
                    .and_then(|mut pending| pending.forget_packs(packs))
                    .map_err(user_err)?;
                writeln!(
                    self.ui.warning_default(),
                    "The server no longer has packs uploaded earlier; sending them again."
                )?;
                *packs = push::upload_head(
                    self.ui,
                    tx.repo(),
                    &repo_path,
                    self.remote_name,
                    self.entry,
                    &head,
                    false,
                )
                .await?
                .expect("not a dry run");
                continue;
            }
            if err.downcast_ref::<ServerError>().is_some() {
                return Err(user_err(err));
            }
            // No answer (a timeout, a dropped connection, a garbled
            // response): the server may have opened the proposal anyway.
            if let Ok(Some(number)) = self.find_created(&repo_path, &head).await {
                writeln!(
                    self.ui.warning_default(),
                    "The server's answer was lost, but it opened proposal #{number}."
                )?;
                return self.track_created(tx, &repo_path, number, &head).await;
            }
            return Err(user_err(err).hinted(
                "The server may still open the proposal. Run `shl pr` again: it tracks a \
                 proposal of yours that has this head instead of opening another one.",
            ));
        };
        let number = detail.proposal.number;
        writeln!(
            self.ui.status(),
            "Created proposal #{number}: {}.",
            detail.proposal.title
        )?;
        self.track_created(tx, &repo_path, number, &head).await
    }

    /// The number of an open or draft anonymous proposal of the caller into
    /// the target bookmark whose head is `head`, unless it is tracked here.
    async fn find_created(
        &self,
        repo_path: &Path,
        head: &CommitId,
    ) -> Result<Option<u64>, CommandError> {
        let tracked = ProposalsFile::load(repo_path).map_err(user_err)?;
        let head = head.hex();
        for state in ["open", "draft"] {
            let mut query = ProposalQuery {
                state: Some(state.to_owned()),
                author: Some("@me".to_owned()),
                ..ProposalQuery::default()
            };
            loop {
                let page = net(self.client.proposals(&query)).await.map_err(user_err)?;
                let found = page.proposals.iter().find(|proposal| {
                    proposal.source_kind == "anonymous"
                        && proposal.head_commit_id.as_deref() == Some(head.as_str())
                        && proposal.to_bookmark == self.to_bookmark()
                        && tracked.get(self.remote_name, proposal.number).is_none()
                });
                if let Some(proposal) = found {
                    return Ok(Some(proposal.number));
                }
                if !page.more || page.proposals.is_empty() {
                    break;
                }
                query.offset += page.proposals.len() as u64;
            }
        }
        Ok(None)
    }

    /// Tracks proposal `#number`, which the server opened at `head`, as
    /// `pr-N@<remote>` (committing `tx`, which holds the signed commits),
    /// and forgets the published pending packs. A failure says that the
    /// proposal exists and how to track it.
    async fn track_created(
        &self,
        mut tx: WorkspaceCommandTransaction<'_>,
        repo_path: &Path,
        number: u64,
        head: &CommitId,
    ) -> Result<(), CommandError> {
        let name = proposal_ref_name(number);
        let remote = RemoteName::new(self.remote_name);
        let tracked: Result<(), CommandError> = async {
            let lock = remotes::lock_refs(repo_path)?;
            push::record_remote_refs(
                tx.repo_mut(),
                remote,
                &[RefUpdate {
                    kind: pb::RefKind::Proposal,
                    name: RefNameBuf::from(name.as_str()),
                    before: None,
                    after: Some(head.clone()),
                }],
            );
            remotes::export_remote_bookmarks(tx.repo_mut(), remote, |ref_name| {
                ref_name.as_str() == name
            })?;
            tx.finish(
                self.ui,
                format!(
                    "track proposal #{number} of shelter remote {}",
                    self.remote_name
                ),
            )
            .await?;
            let mut file = ProposalsFile::load(repo_path).map_err(user_err)?;
            file.track(self.remote_name, number, head);
            file.save(repo_path).map_err(user_err)?;
            drop(lock);
            // The server published the uploaded packs with `pr-N`.
            PendingPacks::load(repo_path, self.remote_name)
                .and_then(|mut pending| pending.clear())
                .map_err(user_err)
        }
        .await;
        tracked.map_err(|err| {
            err.hinted(format!(
                "Proposal #{number} exists on the server, but isn't tracked here. Run `shl pr \
                 fetch {number}` to track it."
            ))
        })?;
        writeln!(
            self.ui.status(),
            "Tracking proposal #{number} as {}.",
            RefName::new(&name).to_remote_symbol(remote)
        )?;
        self.print_link(number)
    }

    /// Moves tracked proposal `#number` to `head`, then applies `-t`, `-m`,
    /// `--draft`, and `--cut`.
    async fn update(
        &mut self,
        workspace_command: &mut WorkspaceCommandHelper,
        number: u64,
        head: CommitId,
    ) -> Result<(), CommandError> {
        if self.args.to.is_some() {
            return Err(
                user_error("The target bookmark of an existing proposal can't be changed")
                    .hinted("Pass `--new` to open another proposal."),
            );
        }
        writeln!(self.ui.status(), "Updating proposal #{number}.")?;
        let pushed = update_proposal(
            self.ui,
            workspace_command,
            self.remote_name,
            self.entry,
            number,
            head,
            &self.options,
        )
        .await?;
        self.finish_update(number, pushed.is_some()).await
    }

    /// After the push of an existing proposal `#number`: applies the edits
    /// and reports the new revision.
    async fn finish_update(&self, number: u64, pushed: bool) -> Result<(), CommandError> {
        let patch = ProposalPatch {
            title: self.args.title.clone(),
            body: self.args.body.clone(),
            state: self.args.draft.then(|| "draft".to_owned()),
        };
        if self.options.dry_run {
            if !patch.is_empty() {
                writeln!(self.ui.status(), "Would edit proposal #{number}.")?;
            }
            for cut in &self.cuts {
                writeln!(self.ui.status(), "Would add a cut point at {cut}.")?;
            }
            return Ok(());
        }
        let edited = !patch.is_empty() || !self.cuts.is_empty();
        if !patch.is_empty() {
            net(self.client.patch_proposal(number, &patch))
                .await
                .map_err(user_err)?;
        }
        for cut in &self.cuts {
            net(self.client.set_proposal_cut(number, cut))
                .await
                .map_err(user_err)?;
        }
        if pushed || edited {
            let detail = net(self.client.proposal(number)).await.map_err(user_err)?;
            writeln!(
                self.ui.status(),
                "Updated proposal #{number}: {} ({}).",
                detail.proposal.title,
                revision_label(&detail.proposal)
            )?;
        }
        self.print_link(number)
    }

    /// Proposes bookmark `bookmark`: pushes it if it moved (with the checks
    /// of `shl push -b`), then opens a proposal for it unless one is open
    /// already.
    async fn propose_bookmark(
        &mut self,
        workspace_command: &mut WorkspaceCommandHelper,
        bookmark: &str,
    ) -> Result<(), CommandError> {
        let name = RefNameBuf::from(bookmark);
        let remote = RemoteName::new(self.remote_name);
        if bookmark == self.to_bookmark() {
            return Err(user_error(format!(
                "Bookmark {} can't be proposed into itself",
                name.as_symbol()
            ))
            .hinted("Pass the bookmark to merge into with `--to`."));
        }
        let local = workspace_command
            .repo()
            .view()
            .get_local_bookmark(&name)
            .as_normal()
            .cloned()
            .ok_or_else(|| {
                user_error(format!(
                    "Bookmark {} doesn't exist or is conflicted",
                    name.as_symbol()
                ))
            })?;
        let update = push::named_bookmark_update(workspace_command.repo().as_ref(), remote, &name)?;
        let query = ProposalQuery {
            source_ref: Some(bookmark.to_owned()),
            ..ProposalQuery::default()
        };
        let existing = net(self.client.proposals(&query))
            .await
            .map_err(user_err)?
            .proposals
            .into_iter()
            .find(|proposal| {
                proposal.source_kind == "bookmark"
                    && matches!(proposal.state.as_str(), "open" | "draft")
            });
        if let (Some(_), Some(to)) = (&existing, &self.args.to) {
            return Err(user_error(format!(
                "Bookmark {} already has an open proposal; its target can't change to {to}",
                name.as_symbol()
            )));
        }
        let new_proposal = match &existing {
            Some(_) => None,
            None => {
                let stack = self.stack(workspace_command, &local).await?;
                Some((self.title_and_body(&stack)?, stack.len()))
            }
        };

        let mut pushed = false;
        if let Some(update) = update {
            let tx = workspace_command.start_transaction();
            push::validate_heads(
                self.ui,
                &tx,
                remote,
                std::slice::from_ref(&local),
                &self.options,
            )
            .await?;
            let update = RefUpdate {
                kind: pb::RefKind::Bookmark,
                name: name.clone(),
                before: update.before,
                after: update.after,
            };
            let description = format!(
                "push bookmark {} to shelter remote {}",
                name.as_symbol(),
                self.remote_name
            );
            pushed = push::push_refs(
                self.ui,
                tx,
                self.remote_name,
                self.entry,
                vec![update],
                description,
                &self.options,
            )
            .await?
            .is_some();
        }

        let Some(((title, body), changes)) = new_proposal else {
            let number = existing.expect("an open proposal of the bookmark").number;
            writeln!(
                self.ui.status(),
                "Bookmark {} is proposal #{number}.",
                name.as_symbol()
            )?;
            return self.finish_update(number, pushed).await;
        };
        if self.options.dry_run {
            writeln!(
                self.ui.status(),
                "Would create proposal \"{title}\" ({changes} changes of bookmark {} into {}).",
                name.as_symbol(),
                self.to_bookmark()
            )?;
            return Ok(());
        }
        let request = CreateProposal {
            title,
            body,
            to_bookmark: self.args.to.clone(),
            draft: self.args.draft,
            cuts: self.cuts.clone(),
            source: ProposalSource::Bookmark(bookmark.to_owned()),
        };
        let detail = net(self.client.create_proposal(&request))
            .await
            .map_err(user_err)?;
        let number = detail.proposal.number;
        writeln!(
            self.ui.status(),
            "Created proposal #{number}: {} (bookmark {}).",
            detail.proposal.title,
            name.as_symbol()
        )?;
        self.print_link(number)
    }

    /// Prints the proposal's web page URL with `--web`.
    fn print_link(&self, number: u64) -> Result<(), CommandError> {
        if self.args.web {
            writeln!(self.ui.stdout(), "{}", web_url(self.entry, number))?;
        }
        Ok(())
    }
}

/// The web page of proposal `#number`.
fn web_url(entry: &RemoteEntry, number: u64) -> String {
    format!("{}/{}/proposals/{number}", entry.server, entry.path)
}

/// `revision N`, or `no revision yet`.
fn revision_label(proposal: &ProposalSummary) -> String {
    match proposal.revision {
        Some(revision) => format!("revision {revision}"),
        None => "no revision yet".to_owned(),
    }
}

/// The revision `-r` names, else `@` if it has changes, else `@-`.
async fn target_commit(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    revision: Option<&RevisionArg>,
) -> Result<Commit, CommandError> {
    if let Some(revision) = revision {
        return workspace_command.resolve_single_rev(ui, revision).await;
    }
    let working_copy = workspace_command
        .resolve_single_rev(ui, &RevisionArg::AT)
        .await?;
    if !working_copy
        .is_empty(workspace_command.repo().as_ref())
        .await?
    {
        return Ok(working_copy);
    }
    workspace_command
        .resolve_single_rev(ui, &RevisionArg::from("@-".to_owned()))
        .await
}

/// The base of a stack proposed into bookmark `to`: the commits of
/// `to@<remote_name>` as last fetched (what the server's stack starts
/// from), not jj's `trunk()`.
fn stack_base(
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
    to: &str,
) -> Result<Vec<CommitId>, CommandError> {
    let symbol = RefName::new(to).to_remote_symbol(RemoteName::new(remote_name));
    let base: Vec<CommitId> = workspace_command
        .repo()
        .view()
        .get_remote_bookmark(symbol)
        .target
        .added_ids()
        .cloned()
        .collect();
    if base.is_empty() {
        return Err(
            user_error(format!("The target bookmark {symbol} doesn't exist here")).hinted(format!(
                "Run `shl fetch --remote {remote_name}`, or pick the target bookmark with `--to`."
            )),
        );
    }
    Ok(base)
}

/// The commits of `base..head`, newest first.
async fn stack_commits(
    workspace_command: &WorkspaceCommandHelper,
    base: &[CommitId],
    head: &CommitId,
) -> Result<Vec<Commit>, CommandError> {
    let repo = workspace_command.repo();
    let expression =
        RevsetExpression::commits(base.to_vec()).range(&RevsetExpression::commit(head.clone()));
    Ok(expression
        .evaluate(repo.as_ref())?
        .stream()
        .commits(repo.store())
        .try_collect()
        .await?)
}

/// The change IDs (reverse hex) of the commits `revsets` name.
async fn cut_change_ids(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    revsets: &[RevisionArg],
) -> Result<Vec<String>, CommandError> {
    if revsets.is_empty() {
        return Ok(vec![]);
    }
    let store = workspace_command.repo().store();
    let mut change_ids = vec![];
    for id in workspace_command.resolve_some_revsets(ui, revsets).await? {
        let commit = store.get_commit_async(&id).await?;
        change_ids.push(commit.change_id().reverse_hex());
    }
    Ok(change_ids)
}

/// The heads of the proposals tracked on `remote_name` (`pr-N@<remote>`).
async fn tracked_heads(
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
) -> Result<Vec<(u64, Commit)>, CommandError> {
    let repo = workspace_command.repo();
    let remote = RemoteName::new(remote_name);
    let file = ProposalsFile::load(workspace_command.repo_path()).map_err(user_err)?;
    let mut heads = vec![];
    for tracked in file.tracked(remote_name) {
        let name = tracked.ref_name();
        let symbol = RefName::new(&name).to_remote_symbol(remote);
        let Some(id) = repo.view().get_remote_bookmark(symbol).target.as_normal() else {
            continue;
        };
        heads.push((tracked.number, repo.store().get_commit_async(id).await?));
    }
    Ok(heads)
}

/// Finds the tracked proposal of `target` and the commit to propose
/// (rules 1, 2 and 4 of `shl pr`), checked in this order:
///
/// - rule 1: the one whose head's change is `target`'s, at `target`; else
///   the one whose head's change has a visible commit among `target`'s
///   descendants (`target` is inside it), at that commit;
/// - rule 2: the one whose head's change is in `stack` (`base..target`), at
///   `target`.
///
/// `None` if there is none (or `stack` is empty); an error if a step finds
/// several (rule 4).
async fn resolve_tracked(
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
    target: &Commit,
    stack: &[Commit],
) -> Result<Option<(u64, CommitId)>, CommandError> {
    let repo = workspace_command.repo();
    // An empty stack (the target is in the target bookmark) proposes
    // nothing, whatever is tracked.
    if stack.is_empty() {
        return Ok(None);
    }
    let heads = tracked_heads(workspace_command, remote_name).await?;
    // Every visible commit of a head's change at or after `target`.
    let mut exact = vec![];
    let mut inside = vec![];
    for (number, head) in &heads {
        let Some(targets) = repo.resolve_change_id(head.change_id())? else {
            continue;
        };
        for (_, id) in targets.visible_with_offsets() {
            if id == target.id() {
                exact.push((*number, id.clone()));
            } else if repo.index().is_ancestor(target.id(), id).await? {
                inside.push((*number, id.clone()));
            }
        }
    }
    let in_stack: HashSet<_> = stack.iter().map(Commit::change_id).collect();
    let extending = heads
        .iter()
        .filter(|(_, head)| in_stack.contains(head.change_id()))
        .map(|(number, _)| (*number, target.id().clone()))
        .collect();
    for found in [exact, inside, extending] {
        match found.as_slice() {
            [] => {}
            [single] => return Ok(Some(single.clone())),
            ref several => {
                let list = several
                    .iter()
                    .map(|(number, _)| format!("#{number}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(user_error(format!(
                    "Several tracked proposals are in the stack of {}: {list}",
                    short_commit_hash(target.id())
                ))
                .hinted(
                    "Pass the proposal to update (`shl pr <NUMBER> -r <REVSET>`), or `shl pr \
                     --new` to open another one.",
                ));
            }
        }
    }
    Ok(None)
}

async fn cmd_list(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ListArgs,
) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, entry) = load_remote(&workspace_command, args.remote.as_deref())?;
    let client = entry.client().map_err(user_err)?;
    require_proposals(&client, &remote_name).await?;
    let mut query = ProposalQuery {
        state: args.state.clone(),
        author: args.mine.then(|| "@me".to_owned()),
        ..ProposalQuery::default()
    };
    let mut any = false;
    loop {
        let page = net(client.proposals(&query)).await.map_err(user_err)?;
        let mut out = ui.stdout();
        for proposal in &page.proposals {
            any = true;
            writeln!(
                out,
                "#{:<5} {:<7} {}  ({} → {}, by {})",
                proposal.number,
                proposal.state,
                proposal.title,
                proposal.source_ref,
                proposal.to_bookmark,
                proposal.author
            )?;
        }
        if !page.more || page.proposals.is_empty() {
            break;
        }
        query.offset += page.proposals.len() as u64;
    }
    if !any {
        writeln!(ui.status(), "No proposals.")?;
    }
    Ok(())
}

async fn cmd_view(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ViewArgs,
) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, entry) = load_remote(&workspace_command, args.remote.as_deref())?;
    let client = entry.client().map_err(user_err)?;
    require_proposals(&client, &remote_name).await?;
    let number = match args.number {
        Some(number) => number,
        None => {
            let target = target_commit(ui, &workspace_command, None).await?;
            let base = stack_base(&workspace_command, &remote_name, &entry.default_bookmark)?;
            let stack = stack_commits(&workspace_command, &base, target.id()).await?;
            resolve_tracked(&workspace_command, &remote_name, &target, &stack)
                .await?
                .ok_or_else(|| {
                    user_error("No tracked proposal contains the working copy")
                        .hinted("Pass the proposal's number: `shl pr view <NUMBER>`.")
                })?
                .0
        }
    };
    let url = web_url(&entry, number);
    if args.web {
        writeln!(ui.stdout(), "{url}")?;
        return Ok(());
    }
    let detail = net(client.proposal(number)).await.map_err(user_err)?;
    write_detail(&mut ui.stdout(), &detail, &url)?;
    Ok(())
}

/// The merge groups that aren't merged yet, in merge order: `--group N` and
/// `view` number them from 1, the next to merge.
fn unmerged_groups(detail: &ProposalDetail) -> impl Iterator<Item = &ProposalGroup> {
    detail.groups.iter().filter(|group| group.state != "merged")
}

/// Renders `shl pr view`. Every string from the server has been stripped of
/// control characters (see `client::strip_controls`).
fn write_detail(
    out: &mut dyn std::io::Write,
    detail: &ProposalDetail,
    url: &str,
) -> std::io::Result<()> {
    let proposal = &detail.proposal;
    writeln!(out, "#{} {}", proposal.number, proposal.title)?;
    writeln!(
        out,
        "{} · {} wants to merge {} into {} · {}",
        proposal.state,
        proposal.author,
        proposal.source_ref,
        proposal.to_bookmark,
        revision_label(proposal)
    )?;
    writeln!(out, "{url}")?;
    if !detail.body.is_empty() {
        writeln!(out)?;
        for line in detail.body.lines() {
            writeln!(out, "    {line}")?;
        }
    }
    if let Some(gate_error) = &proposal.gate_error {
        writeln!(out)?;
        writeln!(out, "Merge gates can't be evaluated: {gate_error}")?;
    }
    if !detail.commits.is_empty() {
        writeln!(out)?;
        writeln!(out, "Changes (oldest first):")?;
        for commit in &detail.commits {
            writeln!(
                out,
                "  {:.12} {:.12} {}{}",
                commit.change_id,
                commit.commit_id,
                commit.description,
                if commit.conflicted { " (conflict)" } else { "" }
            )?;
        }
    }
    if !detail.groups.is_empty() {
        writeln!(out)?;
        writeln!(
            out,
            "Merge groups ({} of {} merged):",
            proposal.merged_groups, proposal.group_count
        )?;
        let mut unmerged = 0;
        for group in &detail.groups {
            // Merged groups get no number: `checkout --group N` counts the
            // unmerged ones.
            let label = if group.state == "merged" {
                "-".to_owned()
            } else {
                unmerged += 1;
                unmerged.to_string()
            };
            write!(
                out,
                "  {label}. {:<6} {} changes",
                group.state,
                group.change_ids.len()
            )?;
            if let Some(title) = &group.title {
                write!(out, " \"{title}\"")?;
            }
            let tip = group
                .tip_commit_id
                .as_ref()
                .or(group.merged_head_commit_id.as_ref());
            if let Some(tip) = tip {
                write!(out, ", tip {tip:.12}")?;
            }
            if !group.approved_by.is_empty() {
                write!(out, ", approved by {}", group.approved_by.join(", "))?;
            }
            writeln!(out)?;
        }
        if proposal.next_group_mergeable {
            writeln!(out, "The next group can be merged.")?;
        }
    }
    Ok(())
}

async fn cmd_checkout(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &CheckoutArgs,
) -> Result<(), CommandError> {
    let number = args.number;
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, entry) = load_remote(&workspace_command, args.remote.as_deref())?;
    let client = entry.client().map_err(user_err)?;
    require_proposals(&client, &remote_name).await?;
    let detail = net(client.proposal(number)).await.map_err(user_err)?;
    let (head, label) = match args.group {
        Some(group_number) => {
            let group = usize::try_from(group_number - 1)
                .ok()
                .and_then(|index| unmerged_groups(&detail).nth(index))
                .ok_or_else(|| {
                    user_error(format!(
                        "Proposal #{number} has {} unmerged merge groups",
                        unmerged_groups(&detail).count()
                    ))
                })?;
            (
                group.tip_commit_id.clone(),
                format!("group {group_number} of proposal #{number}"),
            )
        }
        None => (
            detail.proposal.head_commit_id.clone(),
            format!("proposal #{number}"),
        ),
    };
    let head = head.ok_or_else(|| user_error(format!("The server has no commit for {label}")))?;
    let id = CommitId::try_from_hex(&head)
        .ok_or_else(|| user_error(format!("The server sent a malformed commit ID {head:?}")))?;
    let anonymous_open = detail.proposal.source_kind == "anonymous"
        && matches!(detail.proposal.state.as_str(), "open" | "draft");
    let tracked = ProposalsFile::load(workspace_command.repo_path())
        .map_err(user_err)?
        .get(&remote_name, number)
        .is_some();
    let present = workspace_command.repo().index().has_id(&id)?;
    if anonymous_open && (!tracked || !present) {
        track_proposal(ui, &mut workspace_command, &remote_name, &entry, number).await?;
    }
    if !workspace_command.repo().index().has_id(&id)? {
        return Err(user_error(format!(
            "Commit {} of {label} is not in this repository",
            short_commit_hash(&id)
        ))
        .hinted(format!("Run `shl fetch --remote {remote_name}` first.")));
    }
    let commit = workspace_command
        .repo()
        .store()
        .get_commit_async(&id)
        .await?;
    let mut tx = workspace_command.start_transaction();
    tx.check_out(&commit)?;
    tx.finish(ui, format!("check out {label}")).await?;
    Ok(())
}
