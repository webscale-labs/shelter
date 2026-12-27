//! Shelter remotes of a jj repository and the `shl remote` commands.
//!
//! Remotes are stored in `.jj/repo/shelter/remotes.toml`, separate from Git
//! remotes (Shelter never touches the backing Git repository's config):
//!
//! ```toml
//! [remotes.origin]
//! url = "https://host/prefix/alice/project"
//! server = "https://host/prefix"
//! path = "alice/project"
//! project-id = "…"
//! default-bookmark = "main"
//! max-pack-size = 1073741824
//! max-inline-pack-size = 8388608
//! op-seq = 42
//!
//! [remotes.origin.object-format]
//! name = "git"
//! object-id-length = 20
//! change-id-length = 16
//! root-commit-id = "…"
//! root-change-id = "…"
//! empty-tree-id = "…"
//! ```
//!
//! Remote-tracking bookmarks live in jj's view as usual (`main@origin`), so
//! `jj log`, `jj bookmark track`, revsets like `remote_bookmarks()`, etc. all
//! work with Shelter remotes. They are mirrored as Git refs
//! `refs/remotes/<remote>/<name>` in the backing Git repository, kept in step
//! by every Shelter command that changes them. jj and Git remotes share both
//! namespaces, so a Shelter remote can't have the name of a Git remote.
//!
//! Commands talk to the server first, which can take long. To record the
//! outcome, they take `refs.lock` and load the repository again
//! ([`lock_workspace`]), so that they build on what other commands did
//! meanwhile. `remotes.toml` only changes under that lock too.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::bail;
use bytes::Bytes;
use itertools::Itertools as _;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::internal_error;
use jj_cli::command_error::user_error;
use jj_cli::command_error::user_error_with_message;
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::git;
use jj_lib::git::GitRefKind;
use jj_lib::lock::FileLock;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::GitRefNameBuf;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::Repo as _;
use jj_lib::store::Store;
use jj_lib::view::View;
use serde::Deserialize;
use serde::Serialize;
use shelter_proto::http::is_valid_ref_name;
use shelter_proto::pb;
use shelter_proto::refs::proposal_number;

use crate::client::Client;
use crate::convert::id_bytes;
use crate::fsutil;
use crate::refuse_unintegrated;
use crate::runtime::net;
use crate::servers;
use crate::trunk;

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RemotesFile {
    #[serde(default)]
    pub remotes: BTreeMap<String, RemoteEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct RemoteEntry {
    /// User-facing project URL (never contains credentials).
    pub url: String,
    /// Discovered server root; the API lives at `{server}/api/shelter/v1`.
    pub server: String,
    /// Project path on the server.
    pub path: String,
    /// Hex-encoded `ProjectInfo.project_id`.
    pub project_id: String,
    pub default_bookmark: String,
    pub max_pack_size: u64,
    pub max_inline_pack_size: u64,
    /// The newest operation of the server whose outcome is in this
    /// repository. An answer from before it is out of date.
    #[serde(default)]
    pub op_seq: u64,
    pub object_format: ObjectFormatEntry,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ObjectFormatEntry {
    pub name: String,
    pub object_id_length: u32,
    pub change_id_length: u32,
    pub root_commit_id: String,
    pub root_change_id: String,
    pub empty_tree_id: String,
}

impl ObjectFormatEntry {
    pub fn from_pb(format: &pb::ObjectFormat) -> Self {
        Self {
            name: format.name.clone(),
            object_id_length: format.object_id_length,
            change_id_length: format.change_id_length,
            root_commit_id: hex::encode(&format.root_commit_id),
            root_change_id: hex::encode(&format.root_change_id),
            empty_tree_id: hex::encode(&format.empty_tree_id),
        }
    }

    pub fn to_pb(&self) -> anyhow::Result<pb::ObjectFormat> {
        let decode = |field: &str, value: &str| {
            hex::decode(value)
                .map(Bytes::from)
                .with_context(|| format!("invalid {field} {value:?} in remotes.toml"))
        };
        Ok(pb::ObjectFormat {
            name: self.name.clone(),
            object_id_length: self.object_id_length,
            change_id_length: self.change_id_length,
            root_commit_id: decode("root-commit-id", &self.root_commit_id)?,
            root_change_id: decode("root-change-id", &self.root_change_id)?,
            empty_tree_id: decode("empty-tree-id", &self.empty_tree_id)?,
        })
    }
}

impl RemoteEntry {
    pub fn new(
        client: &Client,
        server: &pb::ServerInfo,
        project: &pb::ProjectInfo,
    ) -> anyhow::Result<Self> {
        let format = project
            .object_format
            .as_ref()
            .context("the server sent no object format for the project")?;
        check_default_bookmark(&project.default_bookmark)?;
        Ok(Self {
            url: client.url(),
            server: client.server().to_owned(),
            path: client.project_path().to_owned(),
            project_id: hex::encode(&project.project_id),
            default_bookmark: project.default_bookmark.clone(),
            max_pack_size: server.max_pack_size,
            max_inline_pack_size: server.max_inline_pack_size,
            op_seq: 0,
            object_format: ObjectFormatEntry::from_pb(format),
        })
    }

    /// A client for the project that the remote was set up with, and no
    /// other one that took over its path.
    pub fn client(&self) -> anyhow::Result<Client> {
        Ok(Client::new(&self.server, &self.path)?.for_project_id(&self.project_id))
    }

    pub fn set_limits(&mut self, server: &pb::ServerInfo) {
        self.max_pack_size = server.max_pack_size;
        self.max_inline_pack_size = server.max_inline_pack_size;
    }
}

/// Checks a default bookmark from the server, which is printed, and written to
/// jj's config.
fn check_default_bookmark(name: &str) -> anyhow::Result<()> {
    if !is_valid_ref_name(name) {
        bail!("the server sent an invalid default bookmark {name:?}");
    }
    Ok(())
}

fn remotes_path(repo_path: &Path) -> PathBuf {
    repo_path.join("shelter").join("remotes.toml")
}

/// Locks `.jj/repo/shelter/refs.lock`. Shelter commands hold it while they
/// change `remotes.toml`, and from changing a remote's Git refs or
/// remote-tracking bookmarks until the transaction is committed, so
/// concurrent commands can't interleave their updates.
pub fn lock_refs(repo_path: &Path) -> Result<FileLock, CommandError> {
    let dir = repo_path.join("shelter");
    std::fs::create_dir_all(&dir).map_err(|err| {
        user_error_with_message(format!("Failed to create {}", dir.display()), err)
    })?;
    FileLock::lock(dir.join("refs.lock")).map_err(internal_error)
}

/// Takes [`lock_refs`], then loads the repository as it is by now and
/// snapshots the working copy. Whoever has the lock can rely on the
/// remote-tracking refs of the result.
pub async fn lock_workspace(
    ui: &Ui,
    command: &CommandHelper,
    repo_path: &Path,
) -> Result<(WorkspaceCommandHelper, FileLock), CommandError> {
    let lock = lock_refs(repo_path)?;
    // The first load has printed the statistics of the snapshot.
    let (workspace_command, _, _) = command.workspace_helper_with_stats(ui).await?;
    Ok((workspace_command, lock))
}

/// The entry of remote `name` by now, which must still be for the project of
/// `entry`. The caller holds [`lock_refs`].
pub fn current_entry(
    repo_path: &Path,
    name: &str,
    entry: &RemoteEntry,
) -> Result<RemoteEntry, CommandError> {
    let mut remotes = RemotesFile::load(repo_path).map_err(user_error)?;
    remotes
        .remotes
        .remove(name)
        .filter(|current| current.project_id == entry.project_id && current.url == entry.url)
        .ok_or_else(|| {
            user_error(format!(
                "Another command changed Shelter remote {name} meanwhile"
            ))
        })
}

/// Records that the outcome of the server's operation `op_seq` is in this
/// repository. The caller holds [`lock_refs`].
pub fn record_op_seq(repo_path: &Path, name: &str, op_seq: u64) -> Result<(), CommandError> {
    let mut remotes = RemotesFile::load(repo_path).map_err(user_error)?;
    match remotes.remotes.get_mut(name) {
        Some(entry) if entry.op_seq != op_seq => entry.op_seq = op_seq,
        _ => return Ok(()),
    }
    remotes.save(repo_path).map_err(user_error)
}

/// Asks the server for the project of remote `name`, which must still be the
/// one it was set up with, and records its default bookmark.
pub async fn refresh_entry(
    ui: &Ui,
    command: &CommandHelper,
    repo_path: &Path,
    name: &str,
    entry: &mut RemoteEntry,
) -> Result<(), CommandError> {
    let client = entry.client().map_err(user_error)?;
    let project = net(client.project_info())
        .await
        .map_err(user_error)?
        .ok_or_else(|| {
            user_error(format!("Project {} does not exist", entry.url)).hinted(format!(
                "If it was moved, run `shl remote set-url {name} <project>`."
            ))
        })?;
    if project.default_bookmark == entry.default_bookmark {
        return Ok(());
    }
    check_default_bookmark(&project.default_bookmark).map_err(user_error)?;
    let old = std::mem::replace(&mut entry.default_bookmark, project.default_bookmark);
    RemotesFile::update(repo_path, |remotes| {
        if let Some(stored) = remotes.remotes.get_mut(name)
            && stored.project_id == entry.project_id
        {
            stored.default_bookmark = entry.default_bookmark.clone();
        }
    })?;
    writeln!(
        ui.status(),
        "The default bookmark of {name} is now {}.",
        entry.default_bookmark
    )?;
    trunk::replace(
        ui,
        command.config_env(),
        name,
        &old,
        Some(&entry.default_bookmark),
    )
}

/// The proposals tracked on `remote`, with the targets last seen on the
/// server: its remote-tracking refs `pr-N@<remote>`.
pub fn tracked_proposals(view: &View, remote: &RemoteName) -> BTreeMap<u64, RefTarget> {
    view.remote_bookmarks(remote)
        .filter(|(_, remote_ref)| remote_ref.is_present())
        .filter_map(|(name, remote_ref)| {
            Some((proposal_number(name.as_str())?, remote_ref.target.clone()))
        })
        .collect()
}

/// Writes `remote`'s remote-tracking bookmarks (proposal refs `pr-N@remote`
/// included, which jj's view holds as remote bookmarks) to the Git refs
/// `refs/remotes/<remote>/*`, like jj does after each transaction in a
/// colocated workspace.
pub fn export_bookmarks(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
) -> Result<(), CommandError> {
    export_remote_bookmarks(mut_repo, remote, |_| true)
}

/// Makes jj's record of the Git refs `refs/remotes/<remote>/*` that `filter`
/// accepts match the refs. A command that was killed between writing a ref
/// and committing its transaction leaves them different, and jj doesn't
/// export over a ref that it takes for changed by Git.
fn read_git_refs(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    filter: impl Fn(&RefName) -> bool,
) -> anyhow::Result<()> {
    let prefix = format!("refs/remotes/{}/", remote.as_str());
    let git_repo = git::get_git_repo(mut_repo.store())?;
    let mut actual = BTreeMap::new();
    for reference in git_repo.references()?.prefixed(prefix.as_str())? {
        let reference = reference.map_err(|err| anyhow::anyhow!(err))?;
        let Ok(name) = std::str::from_utf8(reference.name().as_bstr()) else {
            continue;
        };
        if let Some(id) = reference.target().try_id() {
            let target = RefTarget::normal(CommitId::from_bytes(id.as_bytes()));
            actual.insert(GitRefNameBuf::from(name), target);
        }
    }
    let recorded = mut_repo.view().git_refs().keys();
    let names: BTreeSet<GitRefNameBuf> = recorded.chain(actual.keys()).cloned().collect();
    for name in names {
        let Some(bookmark) = name.as_str().strip_prefix(&prefix) else {
            continue;
        };
        if bookmark == "HEAD" || !filter(RefName::new(bookmark)) {
            continue;
        }
        let target = actual.remove(&name).unwrap_or_else(RefTarget::absent);
        if mut_repo.view().get_git_ref(&name) != &target {
            mut_repo.set_git_ref_target(&name, target);
        }
    }
    Ok(())
}

/// [`export_bookmarks`] restricted to the names `filter` accepts.
pub fn export_remote_bookmarks(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    filter: impl Fn(&RefName) -> bool,
) -> Result<(), CommandError> {
    read_git_refs(mut_repo, remote, &filter)
        .map_err(|err| user_error_with_message("Failed to read the Git refs", err))?;
    let stats = git::export_some_refs(mut_repo, |kind, symbol| {
        kind == GitRefKind::Bookmark && symbol.remote == remote && filter(symbol.name)
    })?;
    if stats.failed_bookmarks.is_empty() {
        return Ok(());
    }
    let failed = stats
        .failed_bookmarks
        .iter()
        .map(|(symbol, reason)| format!("{symbol} ({reason})"))
        .join(", ");
    Err(user_error(format!(
        "Failed to update the Git refs of {failed}"
    )))
}

impl RemotesFile {
    pub fn load(repo_path: &Path) -> anyhow::Result<Self> {
        fsutil::read_toml_or_default(&remotes_path(repo_path))
    }

    pub fn for_workspace(workspace_command: &WorkspaceCommandHelper) -> Result<Self, CommandError> {
        Self::load(workspace_command.repo_path()).map_err(user_error)
    }

    pub fn save(&self, repo_path: &Path) -> anyhow::Result<()> {
        let text = toml::to_string_pretty(self)?;
        fsutil::write_atomic(&remotes_path(repo_path), text.as_bytes())
    }

    /// Applies `change` to what the file has now, under [`lock_refs`], which
    /// the caller must not hold.
    pub fn update<T>(
        repo_path: &Path,
        change: impl FnOnce(&mut Self) -> T,
    ) -> Result<T, CommandError> {
        let _lock = lock_refs(repo_path)?;
        let mut remotes = Self::load(repo_path).map_err(user_error)?;
        let result = change(&mut remotes);
        remotes.save(repo_path).map_err(user_error)?;
        Ok(result)
    }

    /// Resolves `--remote`, defaulting to the only remote or to `origin`.
    pub fn resolve(&self, name: Option<&str>) -> anyhow::Result<(String, RemoteEntry)> {
        let name = match (name, self.remotes.keys().exactly_one()) {
            (Some(name), _) => name.to_owned(),
            (None, Ok(only)) => only.clone(),
            (None, Err(_)) if self.remotes.contains_key("origin") => "origin".to_owned(),
            (None, Err(_)) if self.remotes.is_empty() => {
                bail!(
                    "no Shelter remotes configured; add one with `shl remote add origin \
                     <project>`, or publish this repository with `shl project create <project>`"
                )
            }
            (None, Err(_)) => {
                bail!("several Shelter remotes are configured; pick one with --remote")
            }
        };
        let entry = self
            .remotes
            .get(&name)
            .with_context(|| format!("no Shelter remote named {name:?}"))?;
        Ok((name, entry.clone()))
    }
}

/// Whether `name` works as a remote: also in the Git refs
/// `refs/remotes/<name>/…`, and as a file name.
pub fn is_valid_remote_name(name: &str) -> bool {
    name != "git"
        && is_valid_ref_name(name)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn check_remote_name(name: &str) -> anyhow::Result<()> {
    if !is_valid_remote_name(name) {
        bail!("invalid remote name {name:?}");
    }
    Ok(())
}

/// Refuses `name` for a new Shelter remote: invalid, taken by another
/// Shelter remote, or the name of a Git remote ([`ensure_no_git_remote`]).
pub fn check_new_remote_name(
    store: &Store,
    remotes: &RemotesFile,
    name: &str,
) -> anyhow::Result<()> {
    check_remote_name(name)?;
    if remotes.remotes.contains_key(name) {
        bail!("Shelter remote {name} already exists");
    }
    ensure_no_git_remote(store, name)
}

/// Refuses `name` if the backing Git repository has a remote of that name.
/// Both would share the `name@remote` remote-tracking bookmarks and the Git
/// refs `refs/remotes/<name>/*`.
pub fn ensure_no_git_remote(store: &Store, name: &str) -> anyhow::Result<()> {
    let git_remotes = jj_lib::git::get_all_remote_names(store)?;
    if git_remotes.iter().any(|remote| remote.as_str() == name) {
        bail!(
            "the backing Git repository has a Git remote named {name:?}; Shelter and Git remotes \
             share remote-tracking bookmarks and refs/remotes/{name}/, so use a different name \
             (or rename the Git remote with `jj git remote rename`)"
        );
    }
    Ok(())
}

pub fn local_format(store: &Store) -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: store.backend().name().to_owned(),
        object_id_length: store.commit_id_length() as u32,
        change_id_length: store.change_id_length() as u32,
        root_commit_id: id_bytes(store.root_commit_id()),
        root_change_id: id_bytes(store.root_change_id()),
        empty_tree_id: id_bytes(store.empty_tree_id()),
    }
}

/// The object format of a new jj repository with a SHA-1 Git backend.
pub fn default_git_format() -> pb::ObjectFormat {
    const EMPTY_TREE_ID: [u8; 20] = [
        0x4b, 0x82, 0x5d, 0xc6, 0x42, 0xcb, 0x6e, 0xb9, 0xa0, 0x60, 0xe5, 0x4b, 0xf8, 0xd6, 0x92,
        0x88, 0xfb, 0xee, 0x49, 0x04,
    ];
    pb::ObjectFormat {
        name: "git".into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: Bytes::from_static(&[0; 20]),
        root_change_id: Bytes::from_static(&[0; 16]),
        empty_tree_id: Bytes::from_static(&EMPTY_TREE_ID),
    }
}

/// Checks that two object formats agree on all six fields.
pub fn check_format_matches(
    local: &pb::ObjectFormat,
    remote: &pb::ObjectFormat,
) -> anyhow::Result<()> {
    let mut differences = Vec::new();
    if local.name != remote.name {
        differences.push(format!("name {:?} vs {:?}", local.name, remote.name));
    }
    if local.object_id_length != remote.object_id_length {
        differences.push(format!(
            "object id length {} vs {}",
            local.object_id_length, remote.object_id_length
        ));
    }
    if local.change_id_length != remote.change_id_length {
        differences.push(format!(
            "change id length {} vs {}",
            local.change_id_length, remote.change_id_length
        ));
    }
    for (field, a, b) in [
        (
            "root commit id",
            &local.root_commit_id,
            &remote.root_commit_id,
        ),
        (
            "root change id",
            &local.root_change_id,
            &remote.root_change_id,
        ),
        ("empty tree id", &local.empty_tree_id, &remote.empty_tree_id),
    ] {
        if a != b {
            differences.push(format!("{field} {} vs {}", hex::encode(a), hex::encode(b)));
        }
    }
    if !differences.is_empty() {
        bail!(
            "the local repository's object format doesn't match the remote's (local vs remote: {})",
            differences.join(", ")
        );
    }
    Ok(())
}

pub fn check_object_format(store: &Store, entry: &RemoteEntry) -> anyhow::Result<()> {
    check_format_matches(&local_format(store), &entry.object_format.to_pb()?)
}

/// Resolves the project reference `reference`, discovers the project and
/// returns a client for it plus a remote entry describing it. Fails if the
/// project doesn't exist.
pub async fn discover_project(reference: &str) -> anyhow::Result<(Client, RemoteEntry)> {
    let (client, entry, _) = discover_project_info(reference).await?;
    Ok((client, entry))
}

/// [`discover_project`], with what the server said of the project.
pub async fn discover_project_info(
    reference: &str,
) -> anyhow::Result<(Client, RemoteEntry, pb::ProjectInfo)> {
    let url = servers::project_url(reference)?;
    let (client, server) = net(Client::discover(&url)).await?;
    let project = net(client.project_info()).await?.with_context(|| {
        format!(
            "project {} does not exist; create it with `shl project create {}`",
            client.url(),
            client.url()
        )
    })?;
    let entry = RemoteEntry::new(&client, &server, &project)?;
    Ok((client, entry, project))
}

#[derive(clap::Subcommand, Clone, Debug)]
pub enum RemoteCommand {
    /// Add a Shelter remote
    Add {
        /// Remote name (must not be the name of a Git remote)
        name: String,
        /// Project: a URL, `SERVER:owner/name` (a server alias) or
        /// `owner/name` (on the default server)
        project: String,
    },
    /// Remove a Shelter remote and its remote-tracking bookmarks
    Remove { name: String },
    /// Point a Shelter remote at another project or URL
    ///
    /// Remote-tracking bookmarks are kept if the new URL names the same
    /// project (same project ID), and removed otherwise.
    SetUrl {
        name: String,
        /// Project: a URL, `SERVER:owner/name` or `owner/name`
        project: String,
    },
    /// List Shelter remotes
    List,
}

pub async fn cmd_remote(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: RemoteCommand,
) -> Result<(), CommandError> {
    if !matches!(subcommand, RemoteCommand::List) {
        refuse_unintegrated(command)?;
    }
    match subcommand {
        RemoteCommand::Add { name, project } => {
            let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
            let remotes = RemotesFile::for_workspace(&workspace_command)?;
            check_new_remote_name(workspace_command.repo().store(), &remotes, &name)
                .map_err(user_error)?;
            let (_, entry) = discover_project(&project).await.map_err(user_error)?;
            let repo_path = workspace_command.repo_path().to_owned();
            add_remote(ui, command, &repo_path, &name, entry).await?;
        }
        RemoteCommand::SetUrl { name, project } => {
            let workspace_command = command.workspace_helper(ui).await?;
            let repo_path = workspace_command.repo_path().to_owned();
            let no_remote = || user_error(format!("No Shelter remote named {name:?}"));
            if !(RemotesFile::for_workspace(&workspace_command)?.remotes).contains_key(&name) {
                return Err(no_remote());
            }
            let (_, mut entry) = discover_project(&project).await.map_err(user_error)?;
            let (mut workspace_command, lock) = lock_workspace(ui, command, &repo_path).await?;
            let mut remotes = RemotesFile::for_workspace(&workspace_command)?;
            let old = remotes.remotes.get(&name).ok_or_else(no_remote)?.clone();
            if entry.project_id == old.project_id {
                entry.op_seq = old.op_seq;
            } else if forget_remote(ui, &mut workspace_command, &name, true).await? {
                writeln!(
                    ui.status(),
                    "{} is a different project; removed the remote-tracking bookmarks of {name}.",
                    entry.url
                )?;
            }
            writeln!(
                ui.status(),
                "Shelter remote {name} now points to {}",
                entry.url
            )?;
            let new_default = entry.default_bookmark.clone();
            remotes.remotes.insert(name.clone(), entry);
            remotes.save(&repo_path).map_err(user_error)?;
            drop(lock);
            let config_env = command.config_env();
            trunk::replace(
                ui,
                config_env,
                &name,
                &old.default_bookmark,
                Some(&new_default),
            )?;
        }
        RemoteCommand::Remove { name } => {
            let workspace_command = command.workspace_helper(ui).await?;
            let repo_path = workspace_command.repo_path().to_owned();
            let (mut workspace_command, lock) = lock_workspace(ui, command, &repo_path).await?;
            let mut remotes = RemotesFile::for_workspace(&workspace_command)?;
            let Some(old) = remotes.remotes.remove(&name) else {
                return Err(user_error(format!("No Shelter remote named {name:?}")));
            };
            forget_remote(ui, &mut workspace_command, &name, false).await?;
            remotes.save(&repo_path).map_err(user_error)?;
            drop(lock);
            writeln!(ui.status(), "Removed Shelter remote {name}")?;
            let config_env = command.config_env();
            trunk::replace(ui, config_env, &name, &old.default_bookmark, None)?;
        }
        RemoteCommand::List => {
            let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
            let remotes = RemotesFile::for_workspace(&workspace_command)?;
            let mut stdout = ui.stdout();
            for (name, entry) in &remotes.remotes {
                writeln!(stdout, "{name} {}", entry.url)?;
            }
        }
    }
    Ok(())
}

fn has_remote_view(workspace_command: &WorkspaceCommandHelper, remote: &RemoteName) -> bool {
    workspace_command
        .repo()
        .view()
        .get_remote_view(remote)
        .is_some()
}

/// Removes remote `name`'s remote-tracking bookmarks and tracked proposals,
/// with their Git refs. With `keep_registered`, the remote stays known to
/// jj's view. Returns whether the view had the remote. The caller holds
/// [`lock_refs`].
async fn forget_remote(
    ui: &mut Ui,
    workspace_command: &mut WorkspaceCommandHelper,
    name: &str,
    keep_registered: bool,
) -> Result<bool, CommandError> {
    let remote = RemoteName::new(name);
    if !has_remote_view(workspace_command, remote) {
        return Ok(false);
    }
    let mut tx = workspace_command.start_transaction();
    tx.repo_mut().remove_remote(remote);
    let description = if keep_registered {
        tx.repo_mut().ensure_remote(remote);
        format!("forget remote-tracking bookmarks of shelter remote {name}")
    } else {
        format!("remove shelter remote {name}")
    };
    export_bookmarks(tx.repo_mut(), remote)?;
    tx.finish(ui, description).await?;
    Ok(true)
}

/// Adds the Shelter remote `name`, unless another command has added one of
/// that name since the caller checked. jj's view gets to know it, so that
/// `jj bookmark track NAME@REMOTE` works before the first fetch or push.
pub async fn add_remote(
    ui: &mut Ui,
    command: &CommandHelper,
    repo_path: &Path,
    name: &str,
    entry: RemoteEntry,
) -> Result<(), CommandError> {
    let lock = lock_refs(repo_path)?;
    let mut workspace_command = command.workspace_helper_no_snapshot(ui).await?;
    let mut remotes = RemotesFile::load(repo_path).map_err(user_error)?;
    check_new_remote_name(workspace_command.repo().store(), &remotes, name).map_err(user_error)?;
    let remote = RemoteName::new(name);
    if !has_remote_view(&workspace_command, remote) {
        let mut tx = workspace_command.start_transaction();
        tx.repo_mut().ensure_remote(remote);
        tx.finish(ui, format!("add shelter remote {name}")).await?;
    }
    writeln!(ui.status(), "Added Shelter remote {name} -> {}", entry.url)?;
    let default_bookmark = entry.default_bookmark.clone();
    remotes.remotes.insert(name.to_owned(), entry);
    remotes.save(repo_path).map_err(user_error)?;
    drop(lock);
    trunk::set_if_missing(ui, command, &workspace_command, name, &default_bookmark).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> RemoteEntry {
        RemoteEntry {
            url: "https://host/prefix/alice/project".into(),
            server: "https://host/prefix".into(),
            path: "alice/project".into(),
            project_id: "00112233445566778899aabbccddeeff".into(),
            default_bookmark: "main".into(),
            max_pack_size: 1 << 30,
            max_inline_pack_size: 8 << 20,
            op_seq: 0,
            object_format: ObjectFormatEntry::from_pb(&default_git_format()),
        }
    }

    #[test]
    fn remotes_file_round_trip() {
        let dir = std::env::temp_dir().join(format!("shelter-remotes-test-{}", std::process::id()));
        let mut file = RemotesFile::default();
        file.remotes.insert("origin".into(), entry());
        file.save(&dir).unwrap();
        let text = std::fs::read_to_string(remotes_path(&dir)).unwrap();
        assert!(text.contains("[remotes.origin.object-format]"), "{text}");
        assert!(text.contains("default-bookmark = \"main\""), "{text}");
        assert_eq!(RemotesFile::load(&dir).unwrap(), file);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(RemotesFile::load(&dir).unwrap(), RemotesFile::default());
    }

    #[test]
    fn object_format_round_trip() {
        let format = default_git_format();
        assert_eq!(ObjectFormatEntry::from_pb(&format).to_pb().unwrap(), format);
    }

    #[test]
    fn format_check_covers_every_field() {
        let local = default_git_format();
        assert!(check_format_matches(&local, &local).is_ok());
        let variants: [fn(&mut pb::ObjectFormat); 6] = [
            |f| f.name = "other".into(),
            |f| f.object_id_length = 32,
            |f| f.change_id_length = 32,
            |f| f.root_commit_id = Bytes::from(vec![1u8; 20]),
            |f| f.root_change_id = Bytes::from(vec![1u8; 16]),
            |f| f.empty_tree_id = Bytes::from(vec![1u8; 20]),
        ];
        for change in variants {
            let mut remote = local.clone();
            change(&mut remote);
            assert!(check_format_matches(&local, &remote).is_err());
        }
    }

    #[test]
    fn resolve_defaults() {
        let mut file = RemotesFile::default();
        assert!(file.resolve(None).is_err());
        file.remotes.insert("upstream".into(), entry());
        assert_eq!(file.resolve(None).unwrap().0, "upstream");
        file.remotes.insert("origin".into(), entry());
        assert_eq!(file.resolve(None).unwrap().0, "origin");
        assert!(file.resolve(Some("missing")).is_err());
    }

    #[test]
    fn remote_names() {
        assert!(is_valid_remote_name("origin"));
        assert!(!is_valid_remote_name("git"));
        assert!(!is_valid_remote_name("-x"));
        assert!(!is_valid_remote_name("a/b"));
        assert!(!is_valid_remote_name(""));
        // Fetches couldn't write their Git refs.
        for name in ["..", "a..b", "x.lock", ".x", "x.", "HEAD"] {
            assert!(!is_valid_remote_name(name), "{name}");
        }
    }
}
