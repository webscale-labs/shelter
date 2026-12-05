//! `shl clone`.

use std::io::Write as _;

use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::cli_error;
use jj_cli::command_error::user_error;
use jj_cli::command_error::user_error_with_message;
use jj_cli::git_util::print_git_import_stats;
use jj_cli::ui::Ui;
use jj_lib::git::GitImportOptions;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::Repo as _;
use jj_lib::workspace::Workspace;

use crate::fetch;
use crate::fetch::FetchScope;
use crate::remotes;
use crate::remotes::RemoteEntry;
use crate::remotes::RemotesFile;
use crate::user_err;

#[derive(clap::Args, Clone, Debug)]
pub struct CloneArgs {
    /// Project: a URL (e.g. https://shelter.example.com/alice/project),
    /// `SERVER:owner/name` (a server alias) or `owner/name` (on the default
    /// server)
    project: String,
    /// The destination directory (default: the project's name)
    #[arg(value_hint = clap::ValueHint::DirPath)]
    destination: Option<String>,
    /// Name of the Shelter remote
    #[arg(long = "remote", default_value = "origin")]
    remote_name: String,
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

pub async fn cmd_clone(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &CloneArgs,
) -> Result<(), CommandError> {
    if command.global_args().at_operation.is_some() {
        return Err(cli_error("--at-op is not respected"));
    }
    if !remotes::is_valid_remote_name(&args.remote_name) {
        return Err(user_error(format!(
            "Invalid remote name {:?}",
            args.remote_name
        )));
    }
    let colocate = crate::resolve_colocate(command, args.colocate, args.no_colocate)?;
    let (_, entry) = remotes::discover_project(&args.project)
        .await
        .map_err(user_err)?;
    // New repositories use the default format; refuse before touching disk.
    remotes::check_format_matches(
        &remotes::default_git_format(),
        &entry.object_format.to_pb().map_err(user_err)?,
    )
    .map_err(user_err)?;

    let destination = match &args.destination {
        Some(destination) => destination.as_str(),
        None => entry.path.rsplit('/').next().unwrap_or(&entry.path),
    };
    let wc_path = command.cwd().join(destination);
    let wc_path_existed = wc_path.exists();
    if wc_path_existed && !jj_lib::file_util::is_empty_dir(&wc_path)? {
        return Err(user_error(
            "Destination path exists and is not an empty directory",
        ));
    }
    std::fs::create_dir_all(&wc_path)
        .map_err(|err| user_error_with_message(format!("Failed to create {destination}"), err))?;
    let canonical_wc_path = dunce::canonicalize(&wc_path)
        .map_err(|err| user_error_with_message(format!("Failed to create {destination}"), err))?;

    let result = clone_into(
        ui,
        command,
        &canonical_wc_path,
        &entry,
        &args.remote_name,
        colocate,
    )
    .await;
    let mut workspace_command = match result {
        Ok(workspace_command) => workspace_command,
        Err(err) => {
            let clean_up = || -> std::io::Result<()> {
                let sub_dirs = [Some(".jj"), colocate.then_some(".git")];
                for &name in sub_dirs.iter().flatten() {
                    match std::fs::remove_dir_all(canonical_wc_path.join(name)) {
                        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
                        _ => {}
                    }
                }
                if !wc_path_existed {
                    std::fs::remove_dir(&canonical_wc_path)?;
                }
                Ok(())
            };
            if let Err(clean_up_err) = clean_up() {
                writeln!(
                    ui.warning_default(),
                    "Failed to clean up {}: {clean_up_err}",
                    canonical_wc_path.display()
                )
                .ok();
            }
            return Err(err);
        }
    };

    let name = RefName::new(&entry.default_bookmark);
    let symbol = name.to_remote_symbol(RemoteName::new(&args.remote_name));
    let target = workspace_command
        .repo()
        .view()
        .get_remote_bookmark(symbol)
        .target
        .clone();
    if let Some(commit_id) = target.as_normal() {
        let commit = workspace_command
            .repo()
            .store()
            .get_commit_async(commit_id)
            .await?;
        let mut tx = workspace_command.start_transaction();
        tx.check_out(&commit)?;
        tx.finish(
            ui,
            format!("check out shelter remote's bookmark: {}", name.as_symbol()),
        )
        .await?;
    }
    writeln!(
        ui.status(),
        r#"Cloned {} into "{}""#,
        entry.url,
        jj_lib::file_util::relative_path(command.cwd(), &canonical_wc_path).display()
    )?;
    Ok(())
}

async fn clone_into(
    ui: &mut Ui,
    command: &CommandHelper,
    wc_path: &std::path::Path,
    entry: &RemoteEntry,
    remote_name: &str,
    colocate: bool,
) -> Result<WorkspaceCommandHelper, CommandError> {
    let (settings, _) = command.settings_for_new_workspace(ui, wc_path)?;
    let (workspace, repo) = if colocate {
        Workspace::init_colocated_git(&settings, wc_path, gix::hash::Kind::Sha1).await?
    } else {
        Workspace::init_internal_git(&settings, wc_path, gix::hash::Kind::Sha1).await?
    };
    let mut workspace_command = command.for_workable_repo(ui, workspace, repo)?;
    crate::maybe_add_gitignore(&workspace_command)?;
    remotes::check_object_format(workspace_command.repo().store(), entry).map_err(user_err)?;
    let mut remotes_file = RemotesFile::default();
    remotes_file
        .remotes
        .insert(remote_name.to_owned(), entry.clone());
    remotes_file
        .save(workspace_command.repo_path())
        .map_err(user_err)?;

    writeln!(
        ui.status(),
        r#"Fetching into new repo in "{}""#,
        workspace_command.workspace_root().display()
    )?;
    let options = GitImportOptions {
        // There may be a large number of new commits. Don't record synthetic
        // predecessors.
        record_synthetic_predecessors: false,
        ..fetch::import_options(ui, &workspace_command)?
    };
    let track_default = workspace_command
        .settings()
        .get_bool("git.track-default-bookmark-on-clone")?;
    let remote = RemoteName::new(remote_name);
    let repo_path = workspace_command.repo_path().to_owned();
    let mut tx = workspace_command.start_transaction();
    let fetched = fetch::fetch_into(
        ui,
        tx.repo_mut(),
        &repo_path,
        remote,
        entry,
        &FetchScope::default(),
        &options,
    )
    .await?;
    let default_symbol = RefName::new(&entry.default_bookmark).to_remote_symbol(remote);
    if track_default
        && tx
            .repo()
            .view()
            .get_remote_bookmark(default_symbol)
            .is_present()
    {
        tx.repo_mut().track_remote_bookmark(default_symbol).await?;
    }
    fetch::print_transfer(ui, &fetched.outcome)?;
    print_git_import_stats(ui, &tx, &fetched.stats)?;
    tx.finish(ui, "fetch from shelter remote into empty repo")
        .await?;
    drop(fetched.lock);
    Ok(workspace_command)
}
