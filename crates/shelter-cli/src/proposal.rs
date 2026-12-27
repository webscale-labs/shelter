//! `shl proposal` (`shl pr`): Shelter proposals from the command line.
//!
//! An anonymous proposal `#N` lives on the server as the proposal ref
//! `pr-N`, which the server only sends to fetches that name it. A repository opts in per
//! proposal: `shl proposal fetch N` tracks it, and every later `shl fetch`
//! updates it. A tracked proposal is the untracked remote bookmark
//! `pr-N@<remote>` in jj's view, which nothing else records, so `jj undo` and
//! the like can't leave a second record behind. When the server rebases it,
//! local descendants follow, and once it is merged or closed (the server
//! deletes `pr-N`) the next fetch untracks it. `shl` leaves tracked proposal
//! refs out of `builtin_immutable_heads()` (see `main.rs`), so their commits
//! stay amendable.
//!
//! `shl pr` without a subcommand creates or updates a proposal
//! ([`cmd_propose`]). Updating one is a compare-and-swap push of `pr-N` from
//! `pr-N@<remote>`; creating one uploads its packs
//! ([`crate::push::upload_head`]) and opens it over the REST API
//! (`POST /api/v1/projects/{owner}/{name}/proposals`), which publishes `pr-N`; the
//! new proposal is tracked right away. A bookmark proposal (`-b`) pushes its
//! bookmark like `shl push -b` and opens the proposal for it.
//!
//! Every command but `untrack` (which only changes this repository) needs a
//! server that advertises the `proposals` capability.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fmt;
use std::future;
use std::io::Write as _;
use std::path::Path;
use std::str::FromStr;

use futures::TryStreamExt as _;
use itertools::Itertools as _;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::RevisionArg;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::cli_util::short_commit_hash;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::cli_error;
use jj_cli::command_error::user_error;
use jj_cli::git_util::print_git_import_stats;
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RefNameBuf;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::Repo;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetStreamExt as _;
use jj_lib::view::View;
use shelter_proto::http::is_valid_project_path;
use shelter_proto::http::split_subproject_path;
use shelter_proto::pb;
use shelter_proto::refs::proposal_ref_name;
use shelter_proto::rest::AUTHOR_CALLER;
use shelter_proto::rest::AddProposalLink;
use shelter_proto::rest::CheckStatus;
use shelter_proto::rest::CreateProposal;
use shelter_proto::rest::HiddenLinks;
use shelter_proto::rest::ProposalDetail;
use shelter_proto::rest::ProposalGroup;
use shelter_proto::rest::ProposalGroupState;
use shelter_proto::rest::ProposalLink;
use shelter_proto::rest::ProposalLinkKind;
use shelter_proto::rest::ProposalLinks;
use shelter_proto::rest::ProposalPatch;
use shelter_proto::rest::ProposalSource;
use shelter_proto::rest::ProposalSourceKind;
use shelter_proto::rest::ProposalState;
use shelter_proto::rest::ProposalSummary;
use shelter_proto::rest::breaks_line;

use crate::RemoteArg;
use crate::client::Client;
use crate::client::ProposalQuery;
use crate::client::ServerError;
use crate::client::is_lost_pack_error;
use crate::client::is_server_error;
use crate::fetch;
use crate::fetch::BookmarkScope;
use crate::fetch::FetchScope;
use crate::fetch::OldCommits;
use crate::load_remote;
use crate::pending::PendingPacks;
use crate::push;
use crate::push::PushOptions;
use crate::push::RefUpdate;
use crate::push::Selection;
use crate::refuse_unintegrated;
use crate::remotes;
use crate::remotes::RemoteEntry;
use crate::runtime::net;

/// The parser of a proposal or merge group number: 1 or more.
fn positive() -> clap::builder::RangedU64ValueParser<u64> {
    clap::value_parser!(u64).range(1..)
}

fn proposal_state() -> impl clap::builder::TypedValueParser<Value = ProposalState> {
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(ProposalState::ALL.iter().map(|state| state.as_str()))
        .try_map(|state| state.parse::<ProposalState>())
}

/// A proposal as `--depends-on` and `--related` name it: `owner/name#N`, or
/// `#N` in the proposal's own project, its parent, or its subprojects, which
/// share their numbers.
#[derive(Clone, Debug)]
struct ProposalRef {
    path: Option<String>,
    number: u64,
}

impl FromStr for ProposalRef {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const EXPECTED: &str = "write owner/name#N, or '#N' for a proposal of this project";
        let (path, number) = text.rsplit_once('#').ok_or(EXPECTED)?;
        if !path.is_empty() && !is_valid_project_path(path) {
            return Err(EXPECTED);
        }
        let number = Some(number)
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|digits| digits.parse().ok())
            .filter(|number| *number > 0)
            .ok_or(EXPECTED)?;
        Ok(Self {
            path: (!path.is_empty()).then(|| path.to_owned()),
            number,
        })
    }
}

impl fmt::Display for ProposalRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.path.as_deref().unwrap_or(""), self.number)
    }
}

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
/// 3. Otherwise a tracked `pr-N@<remote>` that shares another change with the
///    stack is updated to the target if its own change is gone, e.g. after
///    squashing it into the one below. This goes before rule 2 if the shared
///    change is above the one that rule 2 finds.
/// 4. With no tracked proposal found, a new anonymous proposal is opened
///    and tracked as `pr-N@<remote>`.
/// 5. When a rule finds several proposals, or the change of rule 3 still
///    exists beside the stack, `shl pr` refuses: pass the number
///    (`shl pr NUMBER`) or `--new`, which skips rules 1 to 3.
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
    #[arg(value_parser = positive(), conflicts_with_all = ["bookmark", "new"])]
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
    /// Block merging until this proposal has merged (can be repeated)
    ///
    /// REF is `owner/name#N`, or `#N` in the same project. Quote `'#N'`: a
    /// shell reads a word that starts with `#` as a comment.
    #[arg(long, value_name = "REF")]
    depends_on: Vec<ProposalRef>,
    /// Link to this proposal for context only (can be repeated)
    ///
    /// REF is written as for `--depends-on`.
    #[arg(long, value_name = "REF")]
    related: Vec<ProposalRef>,
    /// Open a new proposal even if the stack contains a tracked one
    #[arg(long)]
    new: bool,
    /// Only show what would happen; push and change nothing
    #[arg(long)]
    dry_run: bool,
    /// Print the proposal's web page URL
    #[arg(long)]
    web: bool,
    #[command(flatten)]
    remote: RemoteArg,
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
    /// Commits of others that only `pr-N@<remote>` kept visible are abandoned.
    /// Your own commits stay, and so does everything below other work.
    Untrack(TrackArgs),
}

#[derive(clap::Args, Clone, Debug)]
struct TrackArgs {
    /// The proposal's number (`#N`)
    #[arg(value_parser = positive())]
    number: u64,
    #[command(flatten)]
    remote: RemoteArg,
}

#[derive(clap::Args, Clone, Debug)]
struct ListArgs {
    /// Only proposals you authored
    #[arg(long)]
    mine: bool,
    /// Only proposals in this state
    #[arg(long, value_parser = proposal_state())]
    state: Option<ProposalState>,
    #[command(flatten)]
    remote: RemoteArg,
}

#[derive(clap::Args, Clone, Debug)]
struct ViewArgs {
    /// The proposal's number (default: the tracked proposal of `@`'s stack)
    #[arg(value_parser = positive())]
    number: Option<u64>,
    /// Print the proposal's web page URL instead
    #[arg(long)]
    web: bool,
    #[command(flatten)]
    remote: RemoteArg,
}

#[derive(clap::Args, Clone, Debug)]
struct CheckoutArgs {
    /// The proposal's number (`#N`)
    #[arg(value_parser = positive())]
    number: u64,
    /// Check out the tip of this unmerged merge group (1 = the next to
    /// merge) instead of the proposal's head
    #[arg(long, value_parser = positive())]
    group: Option<u64>,
    #[command(flatten)]
    remote: RemoteArg,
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
    if net(client.supports_proposals()).await.map_err(user_error)? {
        return Ok(());
    }
    Err(user_error(format!(
        "The server of Shelter remote {remote_name} doesn't support proposals"
    ))
    .hinted("Proposals need a Shelter server that advertises the `proposals` capability."))
}

async fn cmd_fetch_proposal(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &TrackArgs,
) -> Result<(), CommandError> {
    refuse_unintegrated(command)?;
    let workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, entry) = load_remote(&workspace_command, args.remote.name())?;
    require_proposals(&entry.client().map_err(user_error)?, &remote_name).await?;
    track_proposal(
        ui,
        command,
        &workspace_command,
        &remote_name,
        &entry,
        args.number,
    )
    .await?;
    Ok(())
}

/// Tracks anonymous proposal `#number` and fetches `pr-N`. Returns the
/// workspace that has it.
async fn track_proposal(
    ui: &Ui,
    command: &CommandHelper,
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
    entry: &RemoteEntry,
    number: u64,
) -> Result<WorkspaceCommandHelper, CommandError> {
    let options = fetch::import_options(ui, workspace_command)?;
    let repo_path = workspace_command.repo_path().to_owned();
    let name = proposal_ref_name(number);
    let scope = FetchScope {
        bookmarks: BookmarkScope::None,
        skip_tags: true,
        proposals: vec![number],
        track_proposals: true,
    };
    let remote = RemoteName::new(remote_name);
    let repo = workspace_command.repo().as_ref();
    let (download, mut workspace_command, lock) =
        fetch::fetch(ui, command, repo, &repo_path, remote_name, entry, &scope).await?;
    if !download.has_proposal(number) {
        drop(lock);
        let view = workspace_command.repo().view();
        let hint = if remotes::tracked_proposals(view, remote).contains_key(&number) {
            "It was merged or closed; `shl fetch` untracks it.".to_owned()
        } else {
            not_here(entry, number).await.unwrap_or_else(|| {
                "Only open anonymous proposals have a `pr-N` ref; the branch of a proposal from a \
                 bookmark comes with `shl fetch`."
                    .to_owned()
            })
        };
        return Err(user_error(format!(
            "Shelter remote {remote_name} has no proposal ref {name}"
        ))
        .hinted(hint));
    }
    let mut tx = workspace_command.start_transaction();
    let applied = fetch::apply(ui, tx.repo_mut(), remote, &download, &scope, options).await?;
    fetch::print_transfer(ui, &download.outcome)?;
    print_git_import_stats(ui, &tx, &applied.stats)?;
    tx.finish(
        ui,
        format!("fetch proposal #{number} from shelter remote {remote_name}"),
    )
    .await?;
    remotes::record_op_seq(&repo_path, remote_name, download.op_seq())?;
    drop(lock);
    writeln!(
        ui.status(),
        "Tracking proposal #{number} as {}.",
        RefName::new(&name).to_remote_symbol(remote)
    )?;
    Ok(workspace_command)
}

/// What the server says when the project of `entry` has no proposal `#number`.
/// It names the project that has it: numbers are shared with the parent
/// project and its subprojects, but each proposal is in one repository.
async fn not_here(entry: &RemoteEntry, number: u64) -> Option<String> {
    let err = net(entry.client().ok()?.proposal(number)).await.err()?;
    is_server_error(&err, "proposal_not_found").then(|| format!("The server says: {err}"))
}

async fn cmd_untrack(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &TrackArgs,
) -> Result<(), CommandError> {
    refuse_unintegrated(command)?;
    let number = args.number;
    let workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, _) = load_remote(&workspace_command, args.remote.name())?;
    let options = fetch::import_options(ui, &workspace_command)?;
    let repo_path = workspace_command.repo_path().to_owned();
    let (mut workspace_command, lock) = remotes::lock_workspace(ui, command, &repo_path).await?;
    let remote = RemoteName::new(&remote_name);
    let view = workspace_command.repo().view();
    let Some(target) = remotes::tracked_proposals(view, remote).remove(&number) else {
        return Err(user_error(format!(
            "Proposal #{number} is not tracked on Shelter remote {remote_name}"
        )));
    };
    let own = own_commits(&workspace_command, remote, number, &target).await?;
    let mut tx = workspace_command.start_transaction();
    let view = tx.repo().view();
    let heads = fetch::visible_heads(view);
    // Your own commits, and those below other work.
    let kept: Vec<CommitId> = itertools::chain!(
        &own,
        view.wc_commit_ids().values(),
        heads.iter().filter(|id| !target.added_ids().contains(id)),
    )
    .cloned()
    .collect();
    let (stats, _) = fetch::import_proposals(
        tx.repo_mut(),
        remote,
        &BTreeMap::from([(proposal_ref_name(number), None)]),
        &options,
        heads,
        &[],
        OldCommits {
            kept_heads: &kept,
            ..OldCommits::default()
        },
    )
    .await?;
    print_git_import_stats(ui, &tx, &stats)?;
    tx.finish(
        ui,
        format!("untrack proposal #{number} of shelter remote {remote_name}"),
    )
    .await?;
    drop(lock);
    let stay = if own.is_empty() {
        ""
    } else {
        " Your commits in it stay here."
    };
    writeln!(ui.status(), "Stopped tracking proposal #{number}.{stay}")?;
    Ok(())
}

/// The commits of proposal `#number`, at `target`, that the user wrote and no
/// other remote-tracking bookmark has.
async fn own_commits(
    workspace_command: &WorkspaceCommandHelper,
    remote: &RemoteName,
    number: u64,
    target: &RefTarget,
) -> Result<Vec<CommitId>, CommandError> {
    let repo = workspace_command.repo();
    let name = proposal_ref_name(number);
    let symbol = RefName::new(&name).to_remote_symbol(remote);
    let others: Vec<CommitId> = (repo.view().all_remote_bookmarks())
        .filter(|(other, _)| *other != symbol)
        .flat_map(|(_, remote_ref)| remote_ref.target.added_ids().cloned())
        .collect();
    let heads: Vec<CommitId> = target.added_ids().cloned().collect();
    let email = workspace_command.settings().user_email();
    Ok(RevsetExpression::commits(others)
        .range(&RevsetExpression::commits(heads))
        .evaluate(repo.as_ref())?
        .stream()
        .commits(repo.store())
        .try_filter(|commit| future::ready(commit.author().email == email))
        .map_ok(|commit| commit.id().clone())
        .try_collect()
        .await?)
}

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
    let (remote_name, mut entry) = load_remote(&workspace_command, args.remote.name())?;
    let client = entry.client().map_err(user_error)?;
    require_proposals(&client, &remote_name).await?;
    let repo_path = workspace_command.repo_path().to_owned();
    remotes::refresh_entry(ui, command, &repo_path, &remote_name, &mut entry).await?;
    let options = PushOptions {
        dry_run: args.dry_run,
        ..PushOptions::default()
    };
    let cuts = cut_change_ids(ui, &workspace_command, &args.cut).await?;
    let mut proposer = Proposer {
        ui,
        command,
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
            resolve_tracked(&workspace_command, &remote_name, &target, &base, &stack).await?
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

struct Proposer<'a> {
    ui: &'a Ui,
    command: &'a CommandHelper,
    remote_name: &'a str,
    entry: &'a mut RemoteEntry,
    client: &'a Client,
    args: &'a ProposeArgs,
    /// Change IDs (reverse hex) of `--cut`.
    cuts: Vec<String>,
    options: PushOptions,
}

impl Proposer<'_> {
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
                .map(|line| line.trim().replace(breaks_line, " "))
                .filter(|title| !title.is_empty())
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
        push::validate_heads(
            self.ui,
            workspace_command,
            remote,
            std::slice::from_ref(target.id()),
            &self.options,
        )
        .await?;
        // The create allocates the number; `pr-new` names the update in the
        // push summary.
        let mut selection = Selection {
            updates: vec![RefUpdate {
                kind: pb::RefKind::Proposal,
                name: RefNameBuf::from("pr-new"),
                before: None,
                after: Some(target.id().clone()),
            }],
            created: vec![],
            description: String::new(),
        };
        push::prepare(
            self.ui,
            workspace_command,
            self.remote_name,
            self.entry,
            &mut selection,
            &self.options,
        )
        .await?;
        let head = selection
            .updates
            .into_iter()
            .find_map(|update| update.after)
            .expect("the proposal update has a head");
        let repo = workspace_command.repo().clone();
        if !self.options.dry_run
            && !self.args.new
            && let Some(number) = self.find_created(repo.view(), &head).await?
        {
            writeln!(
                self.ui.status(),
                "Proposal #{number} already has head {} (opened by an earlier `shl pr`).",
                short_commit_hash(&head)
            )?;
            return self.track_created(&repo_path, number, &head, &[]).await;
        }
        let Some(packs) = push::upload_head(
            self.ui,
            repo.as_ref(),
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
            return self.print_planned_links();
        };
        let request = CreateProposal {
            title,
            body,
            to_bookmark: Some(self.to_bookmark().to_owned()),
            draft: self.args.draft,
            cuts: self.cuts.clone(),
            source: ProposalSource::Anonymous {
                head_commit_id: head.hex(),
                packs,
            },
        };
        let (created, packs) = self
            .create_with_resend(repo.as_ref(), &repo_path, &head, request)
            .await?;
        let err = match created {
            Ok(detail) => {
                let number = detail.proposal.number;
                writeln!(
                    self.ui.status(),
                    "Created proposal #{number}: {}.",
                    detail.proposal.title
                )?;
                return self.track_created(&repo_path, number, &head, &packs).await;
            }
            Err(err) => err,
        };
        if err.downcast_ref::<ServerError>().is_some() {
            return Err(user_error(err));
        }
        // No answer (a timeout, a dropped connection, a garbled response): the
        // server may have opened the proposal anyway.
        if let Ok(Some(number)) = self.find_created(repo.view(), &head).await {
            writeln!(
                self.ui.warning_default(),
                "The server's answer was lost, but it opened proposal #{number}."
            )?;
            return self.track_created(&repo_path, number, &head, &packs).await;
        }
        Err(user_error(err).hinted(
            "The server may still open the proposal. Run `shl pr` again: it tracks a proposal of \
             yours that has this head instead of opening another one.",
        ))
    }

    /// Sends `request`. Like `shl push`, when the server lost (or never had)
    /// packs an earlier upload left pending, uploads them again and resends
    /// it, once. Returns the server's answer, and the packs last named.
    async fn create_with_resend(
        &mut self,
        repo: &dyn Repo,
        repo_path: &Path,
        head: &CommitId,
        mut request: CreateProposal,
    ) -> Result<(anyhow::Result<ProposalDetail>, Vec<String>), CommandError> {
        let mut created = net(self.client.create_proposal(&request)).await;
        if let Err(err) = &created
            && is_lost_pack_error(err)
            && let ProposalSource::Anonymous { packs, .. } = &mut request.source
            && !packs.is_empty()
        {
            *packs = push::reupload_head(
                self.ui,
                repo,
                repo_path,
                self.remote_name,
                self.entry,
                head,
                packs,
            )
            .await?;
            created = net(self.client.create_proposal(&request)).await;
        }
        let packs = match request.source {
            ProposalSource::Anonymous { packs, .. } => packs,
            ProposalSource::Bookmark(_) => vec![],
        };
        Ok((created, packs))
    }

    /// The number of an open or draft anonymous proposal of the caller into
    /// the target bookmark whose head is `head`, unless it is tracked here.
    async fn find_created(
        &self,
        view: &View,
        head: &CommitId,
    ) -> Result<Option<u64>, CommandError> {
        let tracked = remotes::tracked_proposals(view, RemoteName::new(self.remote_name));
        let head = head.hex();
        for state in [ProposalState::Open, ProposalState::Draft] {
            let query = ProposalQuery {
                state: Some(state),
                author: Some(AUTHOR_CALLER.to_owned()),
                ..ProposalQuery::default()
            };
            let proposals = net(self.client.proposals(&query))
                .await
                .map_err(user_error)?;
            let found = proposals.iter().find(|proposal| {
                proposal.source_kind == ProposalSourceKind::Anonymous
                    && proposal.head_commit_id.as_deref() == Some(head.as_str())
                    && *proposal.to_bookmark == *self.to_bookmark()
                    && !tracked.contains_key(&proposal.number)
            });
            if let Some(proposal) = found {
                return Ok(Some(proposal.number));
            }
        }
        Ok(None)
    }

    /// Tracks proposal `#number`, which the server opened at `head`, as
    /// `pr-N@<remote>`, forgets the pending packs `packs` that it published,
    /// and adds the links. When tracking fails, the links are still added, and
    /// the error says that the proposal exists and how to track it.
    async fn track_created(
        &self,
        repo_path: &Path,
        number: u64,
        head: &CommitId,
        packs: &[String],
    ) -> Result<(), CommandError> {
        if let Err(err) = self.record_created(repo_path, number, head).await {
            self.add_links(number).await?;
            return Err(err.hinted(format!(
                "Proposal #{number} exists on the server, but isn't tracked here. Run `shl pr \
                 fetch {number}` to track it."
            )));
        }
        PendingPacks::load(repo_path, self.remote_name)
            .and_then(|mut pending| pending.forget(packs))
            .map_err(user_error)?;
        writeln!(
            self.ui.status(),
            "Tracking proposal #{number} as {}.",
            RefName::new(&proposal_ref_name(number))
                .to_remote_symbol(RemoteName::new(self.remote_name))
        )?;
        self.finish(number).await
    }

    /// Records `pr-N@<remote>` and its Git ref in the repository as it is by
    /// now.
    async fn record_created(
        &self,
        repo_path: &Path,
        number: u64,
        head: &CommitId,
    ) -> Result<(), CommandError> {
        let name = proposal_ref_name(number);
        let remote = RemoteName::new(self.remote_name);
        let (mut workspace_command, _lock) =
            remotes::lock_workspace(self.ui, self.command, repo_path).await?;
        remotes::current_entry(repo_path, self.remote_name, self.entry)?;
        let mut tx = workspace_command.start_transaction();
        let update = RefUpdate {
            kind: pb::RefKind::Proposal,
            name: RefNameBuf::from(name.as_str()),
            before: None,
            after: Some(head.clone()),
        };
        // `shl pr fetch` may have seen a later state already.
        push::record_remote_refs(tx.repo_mut(), remote, &[update], true).await?;
        remotes::export_remote_bookmarks(tx.repo_mut(), remote, |ref_name| {
            ref_name.as_str() == name
        })?;
        if !tx.repo().has_changes() {
            return Ok(());
        }
        tx.finish(
            self.ui,
            format!(
                "track proposal #{number} of shelter remote {}",
                self.remote_name
            ),
        )
        .await
    }

    /// Moves the tracked proposal `#number` from `pr-N@<remote>`, where it was
    /// last seen, to `head`: a compare-and-swap push of `pr-N` after the push
    /// safety checks. On acceptance `pr-N@<remote>` is at the pushed head
    /// (re-signed per `git.sign-on-push`). Returns whether it moved: not on a
    /// dry run, nor when `head` already is the proposal's head.
    async fn push_head(
        &mut self,
        workspace_command: &mut WorkspaceCommandHelper,
        number: u64,
        head: CommitId,
    ) -> Result<bool, CommandError> {
        let remote = RemoteName::new(self.remote_name);
        let view = workspace_command.repo().view();
        let Some(target) = remotes::tracked_proposals(view, remote).remove(&number) else {
            let hint = not_here(self.entry, number)
                .await
                .unwrap_or_else(|| format!("Run `shl proposal fetch {number}` first."));
            return Err(user_error(format!(
                "Proposal #{number} is not tracked on Shelter remote {}",
                self.remote_name
            ))
            .hinted(hint));
        };
        let Some(before) = target.as_normal().cloned() else {
            return Err(user_error(format!(
                "Two commands at once moved proposal #{number} here"
            ))
            .hinted(format!("Run `shl proposal fetch {number}` first.")));
        };
        if before == head {
            writeln!(self.ui.status(), "Nothing changed.")?;
            return Ok(false);
        }
        let heads = std::slice::from_ref(&head);
        push::validate_heads(self.ui, workspace_command, remote, heads, &self.options).await?;
        let selection = Selection {
            updates: vec![RefUpdate {
                kind: pb::RefKind::Proposal,
                name: RefNameBuf::from(proposal_ref_name(number)),
                before: Some(before),
                after: Some(head),
            }],
            created: vec![],
            description: format!(
                "push proposal #{number} to shelter remote {}",
                self.remote_name
            ),
        };
        let accepted = push::push_refs(
            self.ui,
            self.command,
            workspace_command,
            self.remote_name,
            self.entry,
            selection,
            &self.options,
        )
        .await?;
        Ok(accepted.is_some())
    }

    /// Moves tracked proposal `#number` to `head`, then applies `-t`, `-m`,
    /// `--draft`, `--cut`, `--depends-on`, and `--related`.
    async fn update(
        &mut self,
        workspace_command: &mut WorkspaceCommandHelper,
        number: u64,
        head: CommitId,
    ) -> Result<(), CommandError> {
        if let Some(to) = &self.args.to {
            let detail = net(self.client.proposal(number))
                .await
                .map_err(user_error)?;
            if *detail.proposal.to_bookmark != **to {
                return Err(user_error(format!(
                    "The target bookmark of proposal #{number}, {}, can't be changed",
                    detail.proposal.to_bookmark
                ))
                .hinted("Pass `--new` to open another proposal."));
            }
        }
        writeln!(self.ui.status(), "Updating proposal #{number}.")?;
        let pushed = self.push_head(workspace_command, number, head).await?;
        self.finish_update(number, pushed).await
    }

    /// After the push of an existing proposal `#number`: applies the edits
    /// and reports the new revision.
    async fn finish_update(&self, number: u64, pushed: bool) -> Result<(), CommandError> {
        let patch = ProposalPatch {
            title: self.args.title.clone(),
            body: self.args.body.clone(),
            state: self.args.draft.then_some(ProposalState::Draft),
        };
        if self.options.dry_run {
            if !patch.is_empty() {
                writeln!(self.ui.status(), "Would edit proposal #{number}.")?;
            }
            for cut in &self.cuts {
                writeln!(self.ui.status(), "Would add a cut point at {cut}.")?;
            }
            return self.print_planned_links();
        }
        let edited = !patch.is_empty() || !self.cuts.is_empty();
        if !patch.is_empty() {
            net(self.client.patch_proposal(number, &patch))
                .await
                .map_err(user_error)?;
        }
        for cut in &self.cuts {
            net(self.client.set_proposal_cut(number, cut))
                .await
                .map_err(user_error)?;
        }
        if pushed || edited {
            let detail = net(self.client.proposal(number))
                .await
                .map_err(user_error)?;
            writeln!(
                self.ui.status(),
                "Updated proposal #{number}: {} ({}).",
                detail.proposal.title,
                revision_label(&detail.proposal)
            )?;
        }
        self.finish(number).await
    }

    /// The links of `--depends-on` and `--related`.
    fn links(&self) -> impl Iterator<Item = (ProposalLinkKind, &ProposalRef)> {
        let depends_on = self.args.depends_on.iter();
        let related = self.args.related.iter();
        depends_on
            .map(|to| (ProposalLinkKind::DependsOn, to))
            .chain(related.map(|to| (ProposalLinkKind::Related, to)))
    }

    fn print_planned_links(&self) -> Result<(), CommandError> {
        for (kind, to) in self.links() {
            writeln!(
                self.ui.status(),
                "Would add a link: {} {to}.",
                link_verb(kind)
            )?;
        }
        Ok(())
    }

    /// Links proposal `#number` as `--depends-on` and `--related` ask. A
    /// failure is printed and the next link still tried; returns the
    /// references that failed.
    async fn add_links(&self, number: u64) -> Result<Vec<String>, CommandError> {
        let mut failed = vec![];
        for (kind, to) in self.links() {
            let verb = link_verb(kind);
            match self.add_link(number, kind, to).await {
                Ok(added) => writeln!(
                    self.ui.status(),
                    "Proposal #{number} {} {verb} {to}.",
                    if added { "now" } else { "already" }
                )?,
                Err(err) => {
                    writeln!(
                        self.ui.warning_default(),
                        "Proposal #{number} was not linked ({verb} {to}): {err:#}"
                    )?;
                    failed.push(to.to_string());
                }
            }
        }
        Ok(failed)
    }

    /// Adds one link to proposal `#number`; `false` if it has it already.
    async fn add_link(
        &self,
        number: u64,
        kind: ProposalLinkKind,
        to: &ProposalRef,
    ) -> anyhow::Result<bool> {
        let request = AddProposalLink {
            to: to.to_string(),
            kind,
        };
        let err = match net(self.client.add_proposal_link(number, &request)).await {
            Ok(_) => return Ok(true),
            Err(err) => err,
        };
        if is_server_error(&err, "link_exists") {
            // The server lists the project of the family that has the proposal,
            // which can be another one than the reference names.
            let root = root_path(to.path.as_deref().unwrap_or(&self.entry.path));
            let links = net(self.client.proposal_links(number)).await?;
            if (links.outgoing.iter()).any(|link| {
                link.kind == kind && root_path(&link.path) == root && link.number == to.number
            }) {
                return Ok(false);
            }
        }
        Err(err)
    }

    /// The last steps for proposal `#number`, now on the server: its links
    /// and `--web`. Fails if a link did.
    async fn finish(&self, number: u64) -> Result<(), CommandError> {
        let failed = self.add_links(number).await?;
        if self.args.web {
            writeln!(self.ui.stdout(), "{}", web_url(self.entry, number))?;
        }
        if failed.is_empty() {
            return Ok(());
        }
        Err(user_error(format!(
            "Proposal #{number} is on the server, but could not be linked to {}",
            failed.join(", ")
        ))
        .hinted(format!(
            "Add the missing links on its page: {}",
            web_url(self.entry, number)
        )))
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
            .map_err(user_error)?
            .into_iter()
            .find(|proposal| {
                proposal.source_kind == ProposalSourceKind::Bookmark && proposal.state.is_active()
            });
        if let (Some(existing), Some(to)) = (&existing, &self.args.to)
            && *existing.to_bookmark != **to
        {
            return Err(user_error(format!(
                "Bookmark {} already has the open proposal #{} into {}; its target can't change \
                 to {to}",
                name.as_symbol(),
                existing.number,
                existing.to_bookmark
            )));
        }
        let new_proposal = match &existing {
            Some(existing) => Err(existing.number),
            None => {
                let stack = self.stack(workspace_command, &local).await?;
                Ok((self.title_and_body(&stack)?, stack.len()))
            }
        };

        let mut pushed = false;
        if let Some(update) = update {
            push::validate_heads(
                self.ui,
                workspace_command,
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
            let selection = Selection {
                updates: vec![update],
                created: vec![],
                description: format!(
                    "push bookmark {} to shelter remote {}",
                    name.as_symbol(),
                    self.remote_name
                ),
            };
            pushed = push::push_refs(
                self.ui,
                self.command,
                workspace_command,
                self.remote_name,
                self.entry,
                selection,
                &self.options,
            )
            .await?
            .is_some();
        }

        let ((title, body), changes) = match new_proposal {
            Ok(new_proposal) => new_proposal,
            Err(number) => {
                writeln!(
                    self.ui.status(),
                    "Bookmark {} is proposal #{number}.",
                    name.as_symbol()
                )?;
                return self.finish_update(number, pushed).await;
            }
        };
        if self.options.dry_run {
            writeln!(
                self.ui.status(),
                "Would create proposal \"{title}\" ({changes} changes of bookmark {} into {}).",
                name.as_symbol(),
                self.to_bookmark()
            )?;
            return self.print_planned_links();
        }
        let request = CreateProposal {
            title,
            body,
            to_bookmark: Some(self.to_bookmark().to_owned()),
            draft: self.args.draft,
            cuts: self.cuts.clone(),
            source: ProposalSource::Bookmark(bookmark.to_owned()),
        };
        let detail = net(self.client.create_proposal(&request))
            .await
            .map_err(user_error)?;
        let number = detail.proposal.number;
        writeln!(
            self.ui.status(),
            "Created proposal #{number}: {} (bookmark {}).",
            detail.proposal.title,
            name.as_symbol()
        )?;
        self.finish(number).await
    }
}

/// What a proposal's own link of `kind` says about the other proposal.
fn link_verb(kind: ProposalLinkKind) -> &'static str {
    match kind {
        ProposalLinkKind::DependsOn => "depends on",
        ProposalLinkKind::Related => "relates to",
    }
}

/// The path of the project that shares its proposal numbers with the project
/// at `path`: the parent of a subproject, else `path` itself.
fn root_path(path: &str) -> &str {
    split_subproject_path(path).map_or(path, |(parent, _)| parent)
}

/// The page of proposal `#number`. That of a subproject is under its parent.
fn web_url(entry: &RemoteEntry, number: u64) -> String {
    let path = root_path(&entry.path);
    format!("{}/{path}/proposals/{number}", entry.server)
}

fn revision_label(proposal: &ProposalSummary) -> String {
    match proposal.revision {
        Some(revision) => format!("revision {revision}"),
        None => "no revision yet".to_owned(),
    }
}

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

async fn cut_change_ids(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    revsets: &[RevisionArg],
) -> Result<Vec<String>, CommandError> {
    // `resolve_some_revsets` refuses an empty set.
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

/// The heads of the proposals tracked on `remote_name`, `pr-N@<remote>`.
async fn tracked_heads(
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
) -> Result<Vec<(u64, Commit)>, CommandError> {
    let repo = workspace_command.repo();
    let mut heads = vec![];
    for (number, target) in remotes::tracked_proposals(repo.view(), RemoteName::new(remote_name)) {
        if let Some(id) = target.as_normal() {
            heads.push((number, repo.store().get_commit_async(id).await?));
        }
    }
    Ok(heads)
}

/// Finds the tracked proposal of `target` and the commit to propose
/// (rules 1, 2, 3 and 5 of `shl pr`), checked in this order:
///
/// - rule 1: the one whose head's change is `target`'s, at `target`; else
///   the one whose head's change has a visible commit among `target`'s
///   descendants (`target` is inside it), at that commit;
/// - rule 2: the one whose head's change is in `stack` (`base..target`), at
///   `target`;
/// - rule 3: the one that has another change of `stack` between `base` and its
///   head, at `target`, if the change of its head is gone. It goes before rule
///   2 if it has a change above the ones that rule 2 finds, which are then
///   lower proposals of the same stack.
///
/// `None` if there is none (or `stack` is empty); an error if a step finds
/// several, or rule 3 one whose head still exists (rule 5).
async fn resolve_tracked(
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
    target: &Commit,
    base: &[CommitId],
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
    let mut existing = HashSet::new();
    for (number, head) in &heads {
        let Some(targets) = repo.resolve_change_id(head.change_id())? else {
            continue;
        };
        for (_, id) in targets.visible_with_offsets() {
            existing.insert(*number);
            if id == target.id() {
                exact.push((*number, id.clone()));
            } else if repo.index().is_ancestor(target.id(), id).await? {
                inside.push((*number, id.clone()));
            }
        }
    }
    let in_stack: HashSet<_> = stack.iter().map(Commit::change_id).collect();
    let extending: Vec<_> = heads
        .iter()
        .filter(|(_, head)| in_stack.contains(head.change_id()))
        .map(|(number, _)| (*number, target.id().clone()))
        .collect();
    // The changes of the stack that aren't below a head in it.
    let mut above = HashSet::new();
    'stack: for commit in stack {
        for (_, head) in &heads {
            for version in stack.iter().filter(|c| c.change_id() == head.change_id()) {
                if repo.index().is_ancestor(commit.id(), version.id()).await? {
                    continue 'stack;
                }
            }
        }
        above.insert(commit.change_id());
    }
    let mut sharing = vec![];
    for (number, head) in &heads {
        let proposed = stack_commits(workspace_command, base, head.id()).await?;
        if proposed
            .iter()
            .any(|commit| above.contains(commit.change_id()))
        {
            sharing.push((*number, target.id().clone()));
        }
    }
    let squashed = if extending.is_empty() {
        vec![]
    } else {
        let gone = sharing
            .iter()
            .filter(|(number, _)| !existing.contains(number));
        gone.cloned().collect()
    };
    let refuse = |message: String| {
        user_error(message).hinted(
            "Pass the proposal to update (`shl pr <NUMBER> -r <REVSET>`), or `shl pr --new` to \
             open another one.",
        )
    };
    let list = |found: &[(u64, CommitId)]| {
        found
            .iter()
            .map(|(number, _)| format!("#{number}"))
            .join(", ")
    };
    let several = |found: &[(u64, CommitId)]| {
        refuse(format!(
            "Several tracked proposals are in the stack of {}: {}",
            short_commit_hash(target.id()),
            list(found)
        ))
    };
    for found in [exact, inside, squashed, extending] {
        match found.as_slice() {
            [] => {}
            [single] => return Ok(Some(single.clone())),
            _ => return Err(several(&found)),
        }
    }
    match sharing.as_slice() {
        [] => Ok(None),
        [(number, _)] if existing.contains(number) => Err(refuse(format!(
            "The stack of {} has changes of proposal #{number}, but not its last one",
            short_commit_hash(target.id())
        ))),
        [single] => Ok(Some(single.clone())),
        _ => Err(several(&sharing)),
    }
}

async fn cmd_list(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ListArgs,
) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, mut entry) = load_remote(&workspace_command, args.remote.name())?;
    let client = entry.client().map_err(user_error)?;
    require_proposals(&client, &remote_name).await?;
    let repo_path = workspace_command.repo_path();
    remotes::refresh_entry(ui, command, repo_path, &remote_name, &mut entry).await?;
    let query = ProposalQuery {
        state: args.state,
        author: args.mine.then(|| AUTHOR_CALLER.to_owned()),
        ..ProposalQuery::default()
    };
    let proposals = net(client.proposals(&query)).await.map_err(user_error)?;
    let mut out = ui.stdout();
    for proposal in &proposals {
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
    drop(out);
    if proposals.is_empty() {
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
    let (remote_name, mut entry) = load_remote(&workspace_command, args.remote.name())?;
    let client = entry.client().map_err(user_error)?;
    require_proposals(&client, &remote_name).await?;
    let repo_path = workspace_command.repo_path();
    remotes::refresh_entry(ui, command, repo_path, &remote_name, &mut entry).await?;
    let number = match args.number {
        Some(number) => number,
        None => {
            let target = target_commit(ui, &workspace_command, None).await?;
            let base = stack_base(&workspace_command, &remote_name, &entry.default_bookmark)?;
            let stack = stack_commits(&workspace_command, &base, target.id()).await?;
            resolve_tracked(&workspace_command, &remote_name, &target, &base, &stack)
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
    let (detail, links, pins) = net(futures::future::join3(
        client.proposal(number),
        client.proposal_links(number),
        client.proposal_pins(number),
    ))
    .await;
    let detail = detail.map_err(user_error)?;
    let mut out = ui.stdout();
    write_detail(&mut out, &detail, &url)?;
    // The rest of the proposal doesn't need the links and pins, and older servers don't have them.
    match links {
        Ok(links) => write_links(&mut out, links, &entry.path)?,
        Err(error) => writeln!(
            ui.warning_default(),
            "Could not load the linked proposals: {error}"
        )?,
    }
    match pins {
        Ok(pins) => write_pins(&mut out, &pins)?,
        Err(error) => writeln!(
            ui.warning_default(),
            "Could not load the pinned inputs: {error}"
        )?,
    }
    Ok(())
}

/// The merge groups that aren't merged yet, in merge order: `--group N` and
/// `view` number them from 1, the next to merge.
fn unmerged_groups(detail: &ProposalDetail) -> impl Iterator<Item = &ProposalGroup> {
    detail
        .groups
        .iter()
        .filter(|group| group.state != ProposalGroupState::Merged)
}

/// Renders `shl pr view`. Every text from the server but the body is on one
/// line (see [`shelter_proto::rest::Text`]), and none has control characters.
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
            let label = if group.state == ProposalGroupState::Merged {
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
                write!(out, ", approved by {}", group.approved_by.iter().join(", "))?;
            }
            writeln!(out)?;
        }
        if proposal.next_group_mergeable {
            writeln!(out, "The next group can be merged.")?;
        }
    }
    Ok(())
}

/// Renders Shelter flake.lock pins and any warnings in `shl pr view`.
fn write_pins(
    out: &mut dyn std::io::Write,
    pins: &shelter_proto::rest::ProposalPinsView,
) -> std::io::Result<()> {
    if pins.pins.is_empty() && pins.warnings.is_empty() {
        return Ok(());
    }
    writeln!(out)?;
    writeln!(out, "Pinned inputs:")?;
    for warning in &pins.warnings {
        writeln!(out, "  warning: {warning}")?;
    }
    for pin in &pins.pins {
        let action = if pin.can_update {
            " [update available]"
        } else {
            ""
        };
        writeln!(out, "  {}  {}{action}", pin.input, pin.summary)?;
        if let Some(warning) = &pin.warning {
            writeln!(out, "    warning: {warning}")?;
        }
        if let Some(command) = &pin.update_command {
            writeln!(out, "    to update it: {command}")?;
        }
    }
    Ok(())
}

/// Renders the links in `shl pr view` of a proposal of the project at `path`:
/// its dependencies, its dependents, then the related proposals, each once.
fn write_links(
    out: &mut dyn std::io::Write,
    links: ProposalLinks,
    path: &str,
) -> std::io::Result<()> {
    let split = |links: Vec<ProposalLink>| -> (Vec<_>, Vec<_>) {
        (links.into_iter()).partition(|link| link.kind == ProposalLinkKind::DependsOn)
    };
    let (dependencies, mut related) = split(links.outgoing);
    let (dependents, theirs) = split(links.incoming);
    let own = related.len();
    for link in theirs {
        let linked = (related[..own].iter())
            .any(|other| other.path == link.path && other.number == link.number);
        if !linked {
            related.push(link);
        }
    }
    let hidden = links.hidden;
    if dependencies.is_empty()
        && dependents.is_empty()
        && related.is_empty()
        && hidden == HiddenLinks::default()
    {
        return Ok(());
    }
    let lines = (dependencies.iter().map(|link| ("depends on", link)))
        .chain(dependents.iter().map(|link| ("needed by", link)))
        .chain(related.iter().map(|link| ("related to", link)));
    writeln!(out)?;
    writeln!(out, "Linked proposals:")?;
    for (label, link) in lines {
        let project = if *link.path == *path { "" } else { &*link.path };
        write!(
            out,
            "  {label} {project}#{} {} ({}",
            link.number, link.title, link.state
        )?;
        if let Some(checks) = link.checks {
            write!(out, ", {}", checks_label(checks))?;
        }
        writeln!(out, ")")?;
    }
    for (label, count) in [
        ("depends on", hidden.depends_on),
        ("related to", hidden.related),
    ] {
        match count {
            0 => {}
            1 => writeln!(out, "  {label} a proposal in a private project")?,
            _ => writeln!(out, "  {label} {count} proposals in private projects")?,
        }
    }
    Ok(())
}

fn checks_label(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Queued => "checks queued",
        CheckStatus::Running => "checks running",
        CheckStatus::Passed => "checks passed",
        CheckStatus::Failed => "checks failed",
        CheckStatus::TimedOut => "checks timed out",
        CheckStatus::Error => "checks could not run",
    }
}

async fn cmd_checkout(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &CheckoutArgs,
) -> Result<(), CommandError> {
    refuse_unintegrated(command)?;
    let number = args.number;
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, mut entry) = load_remote(&workspace_command, args.remote.name())?;
    let client = entry.client().map_err(user_error)?;
    require_proposals(&client, &remote_name).await?;
    let repo_path = workspace_command.repo_path();
    remotes::refresh_entry(ui, command, repo_path, &remote_name, &mut entry).await?;
    let detail = net(client.proposal(number)).await.map_err(user_error)?;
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
    let anonymous_open = detail.proposal.source_kind == ProposalSourceKind::Anonymous
        && detail.proposal.state.is_active();
    let view = workspace_command.repo().view();
    let tracked = remotes::tracked_proposals(view, RemoteName::new(&remote_name));
    let tracked = tracked.contains_key(&number);
    let present = workspace_command.repo().index().has_id(&id)?;
    if anonymous_open && (!tracked || !present) {
        workspace_command = track_proposal(
            ui,
            command,
            &workspace_command,
            &remote_name,
            &entry,
            number,
        )
        .await?;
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
