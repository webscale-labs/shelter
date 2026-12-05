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

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::bail;
use bytes::Bytes;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::internal_error;
use jj_cli::command_error::user_error;
use jj_cli::command_error::user_error_with_message;
use jj_cli::ui::Ui;
use jj_lib::git;
use jj_lib::git::GitRefKind;
use jj_lib::lock::FileLock;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::Repo as _;
use jj_lib::store::Store;
use serde::Deserialize;
use serde::Serialize;
use shelter_proto::pb;

use crate::client::Client;
use crate::proposals_file::ProposalsFile;
use crate::runtime::net;
use crate::servers;
use crate::user_err;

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
    /// Builds an entry for the project `client` points at.
    pub fn new(client: &Client, server: &pb::ServerInfo, project: &pb::ProjectInfo) -> Self {
        Self {
            url: client.url(),
            server: client.server().to_owned(),
            path: client.project_path().to_owned(),
            project_id: hex::encode(&project.project_id),
            default_bookmark: project.default_bookmark.clone(),
            max_pack_size: server.max_pack_size,
            max_inline_pack_size: server.max_inline_pack_size,
            object_format: ObjectFormatEntry::from_pb(
                &project.object_format.clone().unwrap_or_default(),
            ),
        }
    }

    pub fn client(&self) -> anyhow::Result<Client> {
        Client::new(&self.server, &self.path)
    }

    /// Records the server's current limits.
    pub fn set_limits(&mut self, server: &pb::ServerInfo) {
        self.max_pack_size = server.max_pack_size;
        self.max_inline_pack_size = server.max_inline_pack_size;
    }
}

fn remotes_path(repo_path: &Path) -> PathBuf {
    repo_path.join("shelter").join("remotes.toml")
}

/// Locks `.jj/repo/shelter/refs.lock`. Shelter commands hold it from changing
/// a remote's Git refs or remote-tracking bookmarks until the transaction is
/// committed, so concurrent commands can't interleave their ref updates.
pub fn lock_refs(repo_path: &Path) -> Result<FileLock, CommandError> {
    let dir = repo_path.join("shelter");
    std::fs::create_dir_all(&dir).map_err(|err| {
        user_error_with_message(format!("Failed to create {}", dir.display()), err)
    })?;
    FileLock::lock(dir.join("refs.lock")).map_err(internal_error)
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

/// [`export_bookmarks`] restricted to the names `filter` accepts.
pub fn export_remote_bookmarks(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    filter: impl Fn(&RefName) -> bool,
) -> Result<(), CommandError> {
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
        .collect::<Vec<_>>()
        .join(", ");
    Err(user_error(format!(
        "Failed to update the Git refs of {failed}"
    )))
}

/// Writes `contents` to `path` atomically (temporary file + rename).
pub fn write_atomic(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().context("path has no parent directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.tmp{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        std::fs::remove_file(&tmp).ok();
    }
    result.with_context(|| format!("failed to write {}", path.display()))
}

impl RemotesFile {
    pub fn load(repo_path: &Path) -> anyhow::Result<Self> {
        let path = remotes_path(repo_path);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    pub fn save(&self, repo_path: &Path) -> anyhow::Result<()> {
        let text = toml::to_string_pretty(self)?;
        write_atomic(&remotes_path(repo_path), text.as_bytes())
    }

    /// Resolves `--remote`, defaulting to the only remote or to `origin`.
    pub fn resolve(&self, name: Option<&str>) -> anyhow::Result<(String, RemoteEntry)> {
        let name = match name {
            Some(name) => name.to_owned(),
            None if self.remotes.len() == 1 => self.remotes.keys().next().unwrap().clone(),
            None if self.remotes.contains_key("origin") => "origin".to_owned(),
            None if self.remotes.is_empty() => {
                bail!(
                    "no Shelter remotes configured; add one with `shl remote add origin \
                     <project>`, or publish this repository with `shl project create <project>`"
                )
            }
            None => bail!("several Shelter remotes are configured; pick one with --remote"),
        };
        let entry = self
            .remotes
            .get(&name)
            .with_context(|| format!("no Shelter remote named {name:?}"))?;
        Ok((name, entry.clone()))
    }
}

pub fn is_valid_remote_name(name: &str) -> bool {
    !name.is_empty()
        && name != "git"
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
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

/// The object format of the local repository.
pub fn local_format(store: &Store) -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: store.backend().name().to_owned(),
        object_id_length: store.commit_id_length() as u32,
        change_id_length: store.change_id_length() as u32,
        root_commit_id: Bytes::from(store.root_commit_id().to_bytes()),
        root_change_id: Bytes::from(store.root_change_id().to_bytes()),
        empty_tree_id: Bytes::from(store.empty_tree_id().to_bytes()),
    }
}

/// The object format of a new jj repository with a SHA-1 Git backend.
pub fn default_git_format() -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: "git".into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: Bytes::from(vec![0u8; 20]),
        root_change_id: Bytes::from(vec![0u8; 16]),
        empty_tree_id: Bytes::from(
            hex::decode("4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap(),
        ),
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

/// Checks the local object format against the one stored for a remote.
pub fn check_object_format(store: &Store, entry: &RemoteEntry) -> anyhow::Result<()> {
    check_format_matches(&local_format(store), &entry.object_format.to_pb()?)
}

/// Resolves the project reference `reference`, discovers the project and
/// returns a client for it plus a remote entry describing it. Fails if the
/// project doesn't exist.
pub async fn discover_project(reference: &str) -> anyhow::Result<(Client, RemoteEntry)> {
    let url = servers::project_url(reference)?;
    let (client, server) = net(Client::discover(&url)).await?;
    let project = net(client.project_info()).await?.with_context(|| {
        format!(
            "project {} does not exist; create it with `shl project create {}`",
            client.url(),
            client.url()
        )
    })?;
    let entry = RemoteEntry::new(&client, &server, &project);
    Ok((client, entry))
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
    match subcommand {
        RemoteCommand::Add { name, project } => {
            let mut workspace_command = command.workspace_helper_no_snapshot(ui).await?;
            let repo_path = workspace_command.repo_path().to_owned();
            if !is_valid_remote_name(&name) {
                return Err(user_error(format!("Invalid remote name {name:?}")));
            }
            let mut remotes = RemotesFile::load(&repo_path).map_err(user_err)?;
            if remotes.remotes.contains_key(&name) {
                return Err(user_error(format!("Shelter remote {name} already exists")));
            }
            ensure_no_git_remote(workspace_command.repo().store(), &name).map_err(user_err)?;
            let (_, entry) = discover_project(&project).await.map_err(user_err)?;
            register_in_view(ui, &mut workspace_command, &name).await?;
            writeln!(ui.status(), "Added Shelter remote {name} -> {}", entry.url)?;
            remotes.remotes.insert(name, entry);
            remotes.save(&repo_path).map_err(user_err)?;
        }
        RemoteCommand::SetUrl { name, project } => {
            let mut workspace_command = command.workspace_helper(ui).await?;
            let repo_path = workspace_command.repo_path().to_owned();
            let mut remotes = RemotesFile::load(&repo_path).map_err(user_err)?;
            let old = remotes
                .remotes
                .get(&name)
                .cloned()
                .ok_or_else(|| user_error(format!("No Shelter remote named {name:?}")))?;
            let (_, entry) = discover_project(&project).await.map_err(user_err)?;
            if entry.project_id != old.project_id {
                let remote = RemoteName::new(&name);
                let lock = lock_refs(&repo_path)?;
                if workspace_command
                    .repo()
                    .view()
                    .get_remote_view(remote)
                    .is_some()
                {
                    let mut tx = workspace_command.start_transaction();
                    tx.repo_mut().remove_remote(remote);
                    tx.repo_mut().ensure_remote(remote);
                    export_bookmarks(tx.repo_mut(), remote)?;
                    tx.finish(
                        ui,
                        format!("forget remote-tracking bookmarks of shelter remote {name}"),
                    )
                    .await?;
                    writeln!(
                        ui.status(),
                        "{} is a different project; removed the remote-tracking bookmarks of {name}.",
                        entry.url
                    )?;
                }
                forget_tracked_proposals(&repo_path, &name)?;
                drop(lock);
            }
            writeln!(
                ui.status(),
                "Shelter remote {name} now points to {}",
                entry.url
            )?;
            remotes.remotes.insert(name, entry);
            remotes.save(&repo_path).map_err(user_err)?;
        }
        RemoteCommand::Remove { name } => {
            let mut workspace_command = command.workspace_helper(ui).await?;
            let repo_path = workspace_command.repo_path().to_owned();
            let mut remotes = RemotesFile::load(&repo_path).map_err(user_err)?;
            if !remotes.remotes.contains_key(&name) {
                return Err(user_error(format!("No Shelter remote named {name:?}")));
            }
            let remote = RemoteName::new(&name);
            let lock = lock_refs(&repo_path)?;
            if workspace_command
                .repo()
                .view()
                .get_remote_view(remote)
                .is_some()
            {
                let mut tx = workspace_command.start_transaction();
                tx.repo_mut().remove_remote(remote);
                export_bookmarks(tx.repo_mut(), remote)?;
                tx.finish(ui, format!("remove shelter remote {name}"))
                    .await?;
            }
            forget_tracked_proposals(&repo_path, &name)?;
            drop(lock);
            remotes.remotes.remove(&name);
            remotes.save(&repo_path).map_err(user_err)?;
            writeln!(ui.status(), "Removed Shelter remote {name}")?;
        }
        RemoteCommand::List => {
            let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
            let remotes = RemotesFile::load(workspace_command.repo_path()).map_err(user_err)?;
            let mut stdout = ui.stdout();
            for (name, entry) in &remotes.remotes {
                writeln!(stdout, "{name} {}", entry.url)?;
            }
        }
    }
    Ok(())
}

/// Forgets the proposals tracked on remote `name`, whose `pr-N@name` refs
/// are gone with the remote's other remote-tracking refs. The caller holds
/// `lock_refs`.
fn forget_tracked_proposals(repo_path: &Path, name: &str) -> Result<(), CommandError> {
    let mut proposals = ProposalsFile::load(repo_path).map_err(user_err)?;
    if proposals.tracked(name).is_empty() {
        return Ok(());
    }
    proposals.remove_remote(name);
    proposals.save(repo_path).map_err(user_err)
}

/// Makes a new Shelter remote known to jj's view, so that
/// `jj bookmark track NAME@REMOTE` works before the first fetch or push.
pub async fn register_in_view(
    ui: &mut Ui,
    workspace_command: &mut WorkspaceCommandHelper,
    name: &str,
) -> Result<(), CommandError> {
    let remote = RemoteName::new(name);
    if workspace_command
        .repo()
        .view()
        .get_remote_view(remote)
        .is_some()
    {
        return Ok(());
    }
    let mut tx = workspace_command.start_transaction();
    tx.repo_mut().ensure_remote(remote);
    tx.finish(ui, format!("add shelter remote {name}")).await?;
    Ok(())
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
    }
}
