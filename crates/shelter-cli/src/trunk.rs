//! The revset alias `trunk()` in the repository's jj config.
//!
//! jj makes the commits of `trunk()` immutable and shows the others in its
//! log. Its default only knows the usual bookmarks of the remotes `origin` and
//! `upstream`, so `shl` sets the alias to the default bookmark of the Shelter
//! remote, like `jj git clone` does. An alias that the user has set stays.

use std::io::Write as _;

use futures::TryStreamExt as _;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::RevisionArg;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
use jj_cli::config::ConfigEnv;
use jj_cli::ui::Ui;
use jj_lib::config::ConfigFile;
use jj_lib::config::ConfigSource;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::Repo as _;

const ALIAS: [&str; 2] = ["revset-aliases", "trunk()"];

/// The alias for `bookmark` of `remote`. Like jj's default, it is the root
/// commit while the bookmark doesn't exist.
fn alias(remote: &str, bookmark: &str) -> String {
    let symbol = RefName::new(bookmark).to_remote_symbol(RemoteName::new(remote));
    format!("latest(present({symbol}) | root())")
}

/// The repository's config file, or `None` without a home directory.
fn config_file(ui: &Ui, config_env: &ConfigEnv) -> Result<Option<ConfigFile>, CommandError> {
    let Some(path) = config_env.repo_config_path(ui)? else {
        return Ok(None);
    };
    Ok(Some(ConfigFile::load_or_empty(ConfigSource::Repo, path)?))
}

/// Nothing depends on the alias, so a config that can't be written, as in a
/// container without a home directory, only gives a warning.
fn warn_on_error(ui: &Ui, result: Result<(), CommandError>) -> Result<(), CommandError> {
    if let Err(err) = result {
        writeln!(
            ui.warning_default(),
            "Couldn't set the revset alias `trunk()`: {}",
            err.error
        )?;
    }
    Ok(())
}

/// Sets the alias to `bookmark` of `remote`.
pub fn set(
    ui: &Ui,
    config_env: &ConfigEnv,
    remote: &str,
    bookmark: &str,
) -> Result<(), CommandError> {
    warn_on_error(ui, try_set(ui, config_env, remote, bookmark))
}

fn try_set(
    ui: &Ui,
    config_env: &ConfigEnv,
    remote: &str,
    bookmark: &str,
) -> Result<(), CommandError> {
    let Some(mut file) = config_file(ui, config_env)? else {
        return Ok(());
    };
    file.set_value(ALIAS, alias(remote, bookmark))
        .map_err(user_error)?;
    file.save()?;
    let symbol = RefName::new(bookmark).to_remote_symbol(RemoteName::new(remote));
    writeln!(
        ui.status(),
        "Setting the revset alias `trunk()` to {symbol}."
    )?;
    Ok(())
}

/// Sets the alias to `bookmark` of `remote`, unless `trunk()` already names
/// a commit, or the user has set it.
pub async fn set_if_missing(
    ui: &Ui,
    command: &CommandHelper,
    workspace_command: &WorkspaceCommandHelper,
    remote: &str,
    bookmark: &str,
) -> Result<(), CommandError> {
    let is_set = command.settings().config().layers().iter().any(|layer| {
        layer.source != ConfigSource::Default && matches!(layer.look_up_item(ALIAS), Ok(Some(_)))
    });
    if is_set {
        return Ok(());
    }
    let trunk = workspace_command.parse_revset(ui, &RevisionArg::from("trunk()".to_owned()))?;
    let ids: Vec<_> = trunk.evaluate_to_commit_ids()?.try_collect().await?;
    let root = workspace_command.repo().store().root_commit_id();
    if ids.iter().any(|id| id != root) {
        return Ok(());
    }
    set(ui, command.config_env(), remote, bookmark)
}

/// Follows a change of the default bookmark of `remote` from `old` to `new`,
/// or its removal, if the alias is still the one for `old`.
pub fn replace(
    ui: &Ui,
    config_env: &ConfigEnv,
    remote: &str,
    old: &str,
    new: Option<&str>,
) -> Result<(), CommandError> {
    warn_on_error(ui, try_replace(ui, config_env, remote, old, new))
}

fn try_replace(
    ui: &Ui,
    config_env: &ConfigEnv,
    remote: &str,
    old: &str,
    new: Option<&str>,
) -> Result<(), CommandError> {
    if new == Some(old) {
        return Ok(());
    }
    let Some(mut file) = config_file(ui, config_env)? else {
        return Ok(());
    };
    let current = file.layer().look_up_item(ALIAS).ok().flatten();
    if current.and_then(|item| item.as_str()) != Some(&alias(remote, old)) {
        return Ok(());
    }
    if let Some(new) = new {
        return try_set(ui, config_env, remote, new);
    }
    file.delete_value(ALIAS).map_err(user_error)?;
    file.save()?;
    writeln!(
        ui.status(),
        "Resetting the revset alias `trunk()` to its default."
    )?;
    Ok(())
}
