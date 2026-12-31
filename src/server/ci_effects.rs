//! Hercules CI effects: what queues them, what each may use, and running them on this server.
//!
//! A trunk job stages the closure of each effect it evaluated ([`stage_effect_closure`]) and then
//! queues the push effects ([`enqueue_effects_for_push`]) and registers the scheduled ones
//! (`ci_schedules.rs`). Effects run one at a time per project and bookmark, and never again by
//! themselves: a second deployment is a maintainer's decision.
//!
//! `shelter-effects` runs them, here and on remote runners, from the same [`EffectJobConfig`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context as _, anyhow, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbErr, EntityTrait as _, FromQueryResult, QueryFilter as _,
};
use shelter_effects::meta::{EffectMeta, Trigger};
use shelter_effects::{
    Certificate, DryRunReport, EffectHost, EffectReport, EffectSource, IMPORT_LIMIT_SECS,
    STATE_HOST, STATE_RULE, valid_state_name,
};
use shelter_proto::pb;
use shelter_proto::runner::{
    CredentialHit, EffectCredentialRuleRef, EffectHostEntryRef, EffectJobConfig,
    EffectResultSummary, EffectSshKeyRef, RunnerJobStatus, SshSignRef, derivation_file_name,
};
use treat::extract::Extract;

use super::ci::guest::{self, PreparedGuest};
use super::ci::{CacheAccess, Runner};
use super::ci_automation::{self, Holder, JOB_ROW, Job, JobKind, JobVm, Outcome, local_system};
use super::ci_manifest::FlakeOutput;
use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, not_banned};
use crate::server::built_closures::stored_manifest_json;
use crate::server::ci_cache;
use crate::server::ci_manifest;
use crate::server::db::write_txn;
use crate::server::entities::{project, project_secret, user};
use crate::server::enums::ProjectSecretKind;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project_data::ProjectFiles;
use crate::server::projects::{can_maintain, project_of_job};
use crate::server::query::{column, exists, scalar, statement};
use crate::server::secrets::{self, DecryptedSecret, SecretUse};
use crate::server::ssh_ca::{self, EffectiveDeploySettings, SignedEffectCert};
use crate::server::storage::now_millis;
use crate::server::typeid::{ProjectId, UserId};
use crate::server::{ci_runners, ci_schedules};

/// How many effects of different bookmarks this server runs at once.
pub(super) const LOCAL_EFFECTS: usize = 2;
const LOCAL_POLL: Duration = Duration::from_secs(2);
/// The newest commits of a project whose staged closures are kept. An effect without one builds it
/// again.
const KEPT_CLOSURES: usize = 8;
/// How much the closures of a project may take, apart from those that are still needed.
const MAX_CLOSURE_BYTES: u64 = 8 << 30;
/// On top of an effect's own time, its certificate must outlive the import of its closure.
const CERTIFICATE_MARGIN_SECS: u64 = 60;

/// The start of the name of every effect that a schedule runs.
const SCHEDULED: &str = "schedule.";

// ---------------------------------------------------------------------------
// What an effect may use
// ---------------------------------------------------------------------------

/// Whether the effect `job` only gets secrets for schedules. That holds for a retry of a scheduled effect
/// too.
fn is_scheduled(job: &Job) -> bool {
    job.effect_trigger.as_deref() == Some("schedule")
        || job
            .effect_name
            .as_deref()
            .is_some_and(|name| name.starts_with(SCHEDULED))
}

async fn project_and_settings(
    state: &AppState,
    project: &ProjectId,
) -> anyhow::Result<(project::Model, EffectiveDeploySettings)> {
    let project = project_of_job(&state.db, project).await?;
    let settings = ssh_ca::effective_deploy_settings(&state.db, &project)
        .await
        .context("The deploy settings cannot be read")?;
    Ok((project, settings))
}

/// What every effect of `commit` gets, without secrets.
fn base_config(
    state: &AppState,
    project: &project::Model,
    settings: &EffectiveDeploySettings,
    commit: &str,
    bookmark: &str,
) -> EffectJobConfig {
    let origin = state.auth_runtime.origin.trim_end_matches('/');
    let variables = [
        ("HERCULES_CI_PROJECT_ID", project.id.as_str()),
        ("HERCULES_CI_PROJECT_PATH", &project.path),
        ("SHELTER_URL", origin),
        ("SHELTER_PROJECT_PATH", &project.path),
        ("SHELTER_COMMIT_ID", commit),
        ("SHELTER_BOOKMARK", bookmark),
    ];
    EffectJobConfig {
        environment: variables
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        timeout_secs: settings.effect_timeout_secs.unsigned_abs().into(),
        allowed_deploy_hosts: settings
            .allowed_deploy_hosts
            .iter()
            .map(|entry| EffectHostEntryRef {
                host: entry.host.clone(),
                allow_private: entry.allow_private,
            })
            .collect(),
        known_hosts: settings.known_hosts.clone(),
        ..EffectJobConfig::default()
    }
}

/// The value an effect gets of `secret`: in a dry run its dry-run value, if it has one.
fn value(secret: &DecryptedSecret, dry_run: bool) -> Option<&str> {
    if dry_run {
        secret
            .dry_run_value
            .as_deref()
            .filter(|value| !value.is_empty())
    } else {
        Some(&secret.value)
    }
}

/// Adds `secrets` and the credential for the state API to `config`.
///
/// - The file at `HERCULES_CI_SECRETS_JSON` has a random placeholder for each HTTP secret. The egress
///   proxy puts the value in its place on requests to the secret's hosts.
/// - SSH keys go to the host's SSH agent, and are not in the file.
/// - Only the values of `file` secrets are in the file, and so in the VM.
///
/// A dry run uses the dry-run values. It has no SSH keys, and requests to the hosts of a secret without
/// a dry-run value are recorded instead of sent.
fn add_secrets(config: &mut EffectJobConfig, secrets: &[DecryptedSecret]) -> anyhow::Result<()> {
    let dry_run = config.dry_run;
    let mut file = serde_json::Map::new();
    let mut add = |name: &str, data: serde_json::Value| {
        file.insert(
            name.to_owned(),
            serde_json::json!({ "kind": "Secret", "data": data }),
        );
    };

    let placeholder = ci_runners::mint_token("shlsec_")?;
    add("hercules-ci", serde_json::json!({ "token": placeholder }));
    config.http_rules.push(EffectCredentialRuleRef {
        rule_id: STATE_RULE.to_owned(),
        secret_name: "hercules-ci".to_owned(),
        host: STATE_HOST.to_owned(),
        header: Some("authorization".to_owned()),
        placeholder,
        real_value: ci_runners::mint_token("shlst_")?,
        allow_plain_http: true,
    });

    for secret in secrets {
        match (secret.kind, value(secret, dry_run)) {
            (ProjectSecretKind::HttpHeader, value) => {
                // Without a value, the effect still finds the secret, so that it gets as far as its
                // requests.
                let placeholder = ci_runners::mint_token("shlsec_")?;
                add(
                    &secret.name,
                    serde_json::json!({ "token": placeholder, "value": placeholder }),
                );
                let Some(value) = value else {
                    let hosts = secret.allowed_hosts.iter().cloned();
                    config.recorded_hosts.extend(hosts);
                    continue;
                };
                for (index, host) in secret.allowed_hosts.iter().enumerate() {
                    config.http_rules.push(EffectCredentialRuleRef {
                        rule_id: format!("{}:{index}", secret.id.as_str()),
                        secret_name: secret.name.clone(),
                        host: host.clone(),
                        header: secret.header_name.clone(),
                        placeholder: placeholder.clone(),
                        real_value: value.to_owned(),
                        allow_plain_http: false,
                    });
                }
            }
            (ProjectSecretKind::SshKey, _) if !dry_run => config.ssh_keys.push(EffectSshKeyRef {
                secret_id: secret.id.as_str().to_owned(),
                name: secret.name.clone(),
                private_key: secret.value.clone(),
                allowed_hosts: secret.allowed_hosts.clone(),
            }),
            (ProjectSecretKind::File, Some(value)) => {
                let object = serde_json::from_str::<serde_json::Value>(value)
                    .ok()
                    .filter(|v| v.is_object());
                add(
                    &secret.name,
                    object.unwrap_or_else(|| serde_json::json!({ "value": value })),
                );
                config.enters_vm_secrets.push(secret.name.clone());
            }
            (ProjectSecretKind::SshKey | ProjectSecretKind::File, _) => {}
        }
    }
    config.secrets_json = serde_json::to_string_pretty(&file)?;
    Ok(())
}

/// Everything the effect of `job` needs. An error fails the job. Records in the audit log which secrets
/// enter its VM.
pub(super) async fn effect_config(state: &AppState, job: &Job) -> anyhow::Result<EffectJobConfig> {
    ensure!(job.kind == JobKind::Effect, "The job is no effect");
    let (project, settings) = project_and_settings(state, &job.project_id).await?;
    let name = job.effect_name.clone().context("The job names no effect")?;
    let secrets = secrets::decrypt_for_job(state, &project.id, is_scheduled(job))
        .await
        .context("The project's secrets cannot be read")?;
    let bookmark = job.bookmark.as_deref().unwrap_or(&project.default_bookmark);
    let mut config = base_config(state, &project, &settings, &job.commit_id, bookmark);
    if let Some(secs) = job.effect_timeout_secs {
        config.timeout_secs = secs.unsigned_abs().into();
    }
    config.ssh_enabled = !settings.ssh_principals.is_empty();
    config.closure_staged = closure_of(state, job).await?.is_some();
    config.derivation = job.effect_derivation.clone().unwrap_or_default();
    config.effect_name = name;
    add_secrets(&mut config, &secrets)?;
    // For the audit log, should nobody say what the effect used.
    let given: Vec<_> = secrets.iter().map(|s| (&s.id, &s.name)).collect();
    let given = serde_json::to_string(&given)?;
    let sql = "UPDATE sandbox_jobs SET effect_secrets = ? WHERE id = ?";
    let given = statement(sql, [given.into(), job.id.into()]);
    state.db.execute_raw(given).await?;
    let mounted: Vec<SecretUse> = secrets
        .iter()
        .filter(|secret| secret.kind == ProjectSecretKind::File)
        .map(|secret| SecretUse {
            secret_id: Some(secret.id.clone()),
            name: secret.name.clone(),
            host: "vm".to_owned(),
            port: 0,
            action: "file_mount".to_owned(),
            hits: 1,
        })
        .collect();
    secrets::record_uses(&state.db, Some(job.id), &project.id, &mounted).await?;
    Ok(config)
}

/// How dry runs of `commit` run for `requester`: the template for [`shelter_effects::dry_run`].
///
/// Whoever reads a project may start a scratch run with code of their own. So only for a maintainer
/// does a dry run use the dry-run values and open SSH connections. For others it records every request,
/// and tells neither the names of the secrets nor those of the hosts.
async fn dry_run_config(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    effect: Option<&str>,
    requester: &UserId,
) -> anyhow::Result<EffectJobConfig> {
    let (project, settings) = project_and_settings(state, project).await?;
    let maintainer = is_maintainer(state, &project.id, requester).await?;
    let mut secrets = secrets::decrypt_for_job(
        state,
        &project.id,
        effect.is_some_and(|name| name.starts_with(SCHEDULED)),
    )
    .await
    .context("The project's secrets cannot be read")?;
    if !maintainer {
        for secret in &mut secrets {
            secret.dry_run_value = None;
        }
    }
    let bookmark = &project.default_bookmark;
    let mut config = base_config(state, &project, &settings, commit, bookmark);
    config.dry_run = true;
    if !maintainer {
        config.known_hosts = String::new();
        config.only_mapped_secrets = true;
    }
    config.effect_name = effect.unwrap_or_default().to_owned();
    config.ssh_enabled = maintainer && !dry_run_principals(&settings).is_empty();
    add_secrets(&mut config, &secrets)?;
    Ok(config)
}

fn dry_run_principals(settings: &EffectiveDeploySettings) -> &[String] {
    if settings.dry_run_ssh_enabled {
        &settings.dry_run_ssh_principals
    } else {
        &[]
    }
}

/// Whether the requester `id` maintains the project now, and isn't banned.
async fn is_maintainer(state: &AppState, project: &ProjectId, id: &UserId) -> anyhow::Result<bool> {
    let user = user::Entity::find_by_id(id.clone()).filter(not_banned());
    let Some(user) = user.one(&state.db).await? else {
        return Ok(false);
    };
    Ok(can_maintain(&state.db, project, &user).await?)
}

/// Who started the scratch run of the job `job_id`, if it has dry runs.
pub(super) async fn scratch_requester(
    state: &AppState,
    job_id: i64,
) -> Result<Option<UserId>, DbErr> {
    let sql = "SELECT user_id FROM shelter_scratch_runs WHERE job_id = ? AND run_effects = 1";
    scalar(&state.db, sql, [job_id.into()]).await
}

/// Signs the certificate of an effect job's attempt for `public_key`, the only key that gets one, or a
/// certificate for a dry run, which has principals of its own.
pub(super) async fn issue_certificate(
    state: &AppState,
    job: &Job,
    public_key: &str,
) -> anyhow::Result<SignedEffectCert> {
    let job_id = job.id;
    let (project, settings) = project_and_settings(state, &job.project_id).await?;
    let principals = match job.kind {
        JobKind::Effect => settings.ssh_principals.as_slice(),
        JobKind::Scratch => {
            let requester = scratch_requester(state, job_id)
                .await?
                .context("The scratch run has no effects")?;
            ensure!(
                is_maintainer(state, &project.id, &requester).await?,
                "Only a maintainer's dry run may open SSH connections"
            );
            dry_run_principals(&settings)
        }
        _ => &[],
    };
    ensure!(
        !principals.is_empty(),
        "The project's deploy settings have no SSH principals for this job"
    );
    if job.kind == JobKind::Effect {
        let claimed = state
            .db
            .execute_raw(statement(
                // The same key gets it again: the answer to the runner may have got lost.
                "UPDATE sandbox_jobs SET effect_cert_issued_attempt = attempt, effect_cert_key = ?2
                 WHERE id = ?1 AND status = 'running'
                   AND (effect_cert_issued_attempt IS NULL OR effect_cert_issued_attempt < attempt
                        OR effect_cert_key = ?2)",
                [job_id.into(), public_key.into()],
            ))
            .await?;
        ensure!(
            claimed.rows_affected() > 0,
            "This run of the effect already has its SSH certificate"
        );
    }
    let timeout = job
        .effect_timeout_secs
        .unwrap_or(settings.effect_timeout_secs)
        .unsigned_abs();
    let valid_secs = u64::from(timeout) + IMPORT_LIMIT_SECS + CERTIFICATE_MARGIN_SECS;
    let signed = ssh_ca::sign_effect_user_cert(
        state,
        &project.id,
        &project.path,
        job_id,
        &job.commit_id,
        public_key,
        principals,
        valid_secs,
    )
    .await?;
    let issued = SecretUse {
        secret_id: None,
        name: signed.key_id.clone(),
        host: principals.join(","),
        port: 0,
        action: "ssh_certificate".to_owned(),
        hits: 1,
    };
    secrets::record_uses(&state.db, Some(job_id), &project.id, &[issued]).await?;
    Ok(signed)
}

/// What the dry runs of the scratch job `job` need, or `None` if it has none.
pub(super) async fn dry_run_template(
    state: &AppState,
    job: &Job,
) -> anyhow::Result<Option<EffectJobConfig>> {
    let Some(requester) = scratch_requester(state, job.id).await? else {
        return Ok(None);
    };
    let effect = job.effect_name.as_deref();
    let config = dry_run_config(state, &job.project_id, &job.commit_id, effect, &requester);
    config.await.map(Some)
}

/// What the failed effect of a job needs in a debug VM, which has no network.
#[cfg(target_os = "linux")]
pub(super) struct DebugEffect {
    pub name: String,
    pub derivation: Option<String>,
    /// Those of a dry run, for [`shelter_effects::FILES`].
    pub files: [(&'static str, String); 3],
}

/// The effect of `job_id` for the debug VM of `requester`.
#[cfg(target_os = "linux")]
pub(super) async fn debug_effect(
    state: &AppState,
    job_id: i64,
    requester: &UserId,
) -> anyhow::Result<DebugEffect> {
    let job = Job::find(&state.db, job_id).await?;
    let (project, commit) = (&job.project_id, job.commit_id.as_str());
    let name = job.effect_name.clone().context("The job names no effect")?;
    let config = dry_run_config(state, project, commit, Some(&name), requester).await?;
    let archive = closure_of(state, &job).await?;
    Ok(DebugEffect {
        derivation: job.effect_derivation.clone(),
        files: shelter_effects::debug_files(&config, archive.as_deref())?,
        name,
    })
}

/// What `herculesCI` is evaluated with for `commit` of `project`: as the head of `bookmark`, or without
/// one of the default bookmark. So a proposal evaluates to what lands with it.
pub(crate) async fn repository_info(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    bookmark: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    let project = project_of_job(&state.db, project).await?;
    let branch = bookmark.unwrap_or(&project.default_bookmark);
    let (owner, name) = project.path.split_once('/').unwrap_or(("", &project.path));
    let url = format!(
        "{}/{}",
        state.auth_runtime.origin.trim_end_matches('/'),
        project.path
    );
    Ok(serde_json::json!({
        "branch": branch,
        "ref": format!("refs/heads/{branch}"),
        "rev": commit,
        "owner": owner,
        "name": name,
        "webUrl": url,
        "remoteHttpUrl": format!("{url}.git"),
        "forgeType": "shelter",
    }))
}

// ---------------------------------------------------------------------------
// Closures and state files
// ---------------------------------------------------------------------------

/// Where the closure of the effect `derivation` of `commit` is staged. The derivation, not the name of
/// the effect, says which: one commit can evaluate to different effects for different bookmarks. It lies
/// apart from the project's binary cache, which everyone who can read the project may read: a closure
/// can hold a whole NixOS system.
pub(crate) fn effect_closure_file(
    data_dir: &Path,
    project: &ProjectId,
    commit: &str,
    derivation: &str,
) -> anyhow::Result<PathBuf> {
    let name = derivation_file_name(derivation).context("An effect has a bad derivation")?;
    let dir = ProjectFiles::EffectClosures.dir(data_dir, project);
    Ok(dir.join(commit).join(format!("{name}.tar")))
}

/// The staged closure of the effect of `job`, if it is there.
pub(super) async fn closure_of(state: &AppState, job: &Job) -> anyhow::Result<Option<PathBuf>> {
    let Some(derivation) = &job.effect_derivation else {
        return Ok(None);
    };
    let file = effect_closure_file(&state.data_dir, &job.project_id, &job.commit_id, derivation)?;
    Ok(tokio::fs::try_exists(&file).await?.then_some(file))
}

/// Keeps the closure that was exported to `tar`, which is moved, and drops those of old commits. Without
/// `tar`, the closure has to be there already: the server stopped before it could store the end of the job.
pub(crate) async fn stage_effect_closure(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    derivation: &str,
    tar: &Path,
) -> anyhow::Result<()> {
    let target = effect_closure_file(&state.data_dir, project, commit, derivation)?;
    let dir = target.parent().context("a closure lies in a directory")?;
    tokio::fs::create_dir_all(dir).await?;
    if let Err(error) = move_file(tar, &target).await
        && !(error.kind() == std::io::ErrorKind::NotFound && tokio::fs::try_exists(&target).await?)
    {
        return Err(error.into());
    }
    prune_closures(state, project, commit, MAX_CLOSURE_BYTES).await
}

/// Deletes the oldest closures of `project` beyond [`KEPT_CLOSURES`] commits or `max` bytes. Those that
/// a queued or running job needs stay, and those of `commit` and of trunk's newest builds: scheduled
/// effects run the last one that passed.
async fn prune_closures(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    max: u64,
) -> anyhow::Result<()> {
    let needed: Vec<String> = column(
        &state.db,
        "SELECT commit_id FROM sandbox_jobs WHERE project_id = ?1 AND (
             (kind IN ('effect', 'trunk', 'deploy') AND status IN ('queued', 'running'))
             OR id = (SELECT max(id) FROM sandbox_jobs WHERE project_id = ?1 AND kind = 'trunk')
             OR id = (SELECT max(id) FROM sandbox_jobs
                      WHERE project_id = ?1 AND kind = 'trunk' AND status = 'passed'))
         UNION SELECT ?2",
        [project.as_str().into(), commit.into()],
    )
    .await?;
    let root = ProjectFiles::EffectClosures.dir(&state.data_dir, project);
    tokio::task::spawn_blocking(move || {
        // Another job can delete the same ones at the same time.
        fn present<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
            match result {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                result => result.map(Some),
            }
        }
        let mut commits = Vec::new();
        for entry in std::fs::read_dir(&root)? {
            let entry = entry?;
            let (Some(files), Some(meta)) = (
                present(std::fs::read_dir(entry.path()))?,
                present(entry.metadata())?,
            ) else {
                continue;
            };
            let mut size = 0;
            for file in files {
                let Some(file) = present(file)? else { continue };
                size += present(file.metadata())?.map_or(0, |meta| meta.len());
            }
            let name = entry.file_name();
            let needed = needed.iter().any(|commit| name == commit.as_str());
            commits.push((needed, meta.modified()?, entry.path(), size));
        }
        // What must stay counts first, then the newest.
        commits.sort_unstable_by(|a, b| b.cmp(a));
        let mut total = 0;
        for (index, (needed, _, path, size)) in commits.into_iter().enumerate() {
            total += size;
            if !needed && (index >= KEPT_CLOSURES || total > max) {
                present(std::fs::remove_dir_all(path))?;
                total -= size;
            }
        }
        anyhow::Ok(())
    })
    .await?
    .context("delete old closures")
}

/// Moves `from` to `to`, also from another file system. Nobody sees half of `to`, also after a power cut if `from` was
/// synced.
pub(crate) async fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match tokio::fs::rename(from, to).await {
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            let near = to.with_extension("part");
            tokio::fs::copy(from, &near).await?;
            tokio::fs::File::open(&near).await?.sync_all().await?;
            tokio::fs::rename(&near, to).await?;
            tokio::fs::remove_file(from).await
        }
        moved => moved,
    }
}

/// The state file `name` of `project`, if there is one.
pub(crate) async fn read_effect_state(
    data_dir: &Path,
    project: &ProjectId,
    name: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    ensure!(valid_state_name(name), "Invalid state file name");
    match tokio::fs::read(ProjectFiles::EffectState.dir(data_dir, project).join(name)).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Replaces the state file `name` of `project` with `file`, which is moved.
pub(crate) async fn write_effect_state(
    data_dir: &Path,
    project: &ProjectId,
    name: &str,
    file: &Path,
) -> anyhow::Result<()> {
    ensure!(valid_state_name(name), "Invalid state file name");
    let dir = ProjectFiles::EffectState.dir(data_dir, project);
    tokio::fs::create_dir_all(&dir).await?;
    // Losing it to a crash can cost more than time: it may say what the effect deployed.
    tokio::fs::File::open(file).await?.sync_all().await?;
    move_file(file, &dir.join(name)).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Queueing
// ---------------------------------------------------------------------------

/// An effect to queue.
struct NewJob<'a> {
    project: &'a ProjectId,
    key: String,
    commit: &'a str,
    system: &'a str,
    bookmark: &'a str,
    name: &'a str,
    trigger: &'a str,
    no_supersede: bool,
    trunk_seq: Option<i64>,
    /// JSON list of the hosts it deploys.
    hosts: Option<String>,
    timeout_secs: Option<i32>,
    derivation: Option<String>,
}

/// Queues `job`, unless its key exists, or one of the same effect, commit and trigger stands for its push
/// already, or is waiting or running with no other commit's behind it, which would then be deployed last.
/// Gives its ID if it was queued.
async fn insert(db: &impl ConnectionTrait, job: NewJob<'_>) -> Result<Option<i64>, DbErr> {
    scalar(
        db,
        "INSERT INTO sandbox_jobs
             (project_id, kind, job_key, commit_id, target_system, bookmark, effect_name, effect_trigger,
              no_supersede, trunk_seq, effect_hosts, effect_timeout_secs, effect_derivation)
         SELECT ?1, 'effect', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
         WHERE NOT EXISTS (
             SELECT 1 FROM sandbox_jobs s
             WHERE project_id = ?1 AND kind = 'effect' AND commit_id = ?3 AND target_system = ?4
               AND bookmark = ?5 AND effect_name = ?6 AND effect_trigger = ?7
               AND (trunk_seq = ?9 OR (status IN ('queued', 'running') AND NOT EXISTS (
                   SELECT 1 FROM sandbox_jobs o
                   WHERE o.project_id = ?1 AND o.kind = 'effect' AND o.commit_id <> ?3
                     AND o.target_system = ?4 AND o.bookmark = ?5 AND o.effect_name = ?6
                     AND o.effect_trigger = 'push' AND o.status = 'queued' AND o.id > s.id
                     AND ?7 = 'push'))))
         ON CONFLICT (project_id, kind, job_key) DO NOTHING
         RETURNING id",
        [
            job.project.as_str().into(),
            job.key.into(),
            job.commit.into(),
            job.system.into(),
            job.bookmark.into(),
            job.name.into(),
            job.trigger.into(),
            i64::from(job.no_supersede).into(),
            job.trunk_seq.into(),
            job.hosts.into(),
            job.timeout_secs.into(),
            job.derivation.into(),
        ],
    )
    .await
}

pub(super) fn hosts_json(meta: &EffectMeta) -> Option<String> {
    (!meta.hosts.is_empty()).then(|| serde_json::json!(meta.hosts).to_string())
}

/// The effects among the outputs of a manifest, whatever their system.
pub(super) fn effects_of(
    outputs: &[FlakeOutput],
) -> anyhow::Result<Vec<(&FlakeOutput, EffectMeta)>> {
    outputs
        .iter()
        .filter(|output| output.kind == "effects" && output.derivation.is_some())
        .map(|output| {
            let meta = EffectMeta::parse(output.fingerprint.as_deref())
                .with_context(|| format!("read the effect {}", output.name))?;
            Ok((output, meta))
        })
        .collect()
}

/// Why an effect waits for a person that may have run after the backup was made which this server is from.
const RESTORED: &str = "Not run: this server was restored from a backup, and the effect may have run after that was made. Look at what \
     it changes, and run it again if it has to.";

/// Ends the effects in the database `txn`, which is from a backup, that waited or ran when that was made. They went on
/// since, and maybe those of newer pushes too, so another run could put something old in place of what is there.
pub(crate) async fn end_restored(txn: &impl ConnectionTrait) -> Result<u64, DbErr> {
    let running = "SELECT id FROM sandbox_jobs WHERE status = 'running' AND kind = 'effect'";
    for effect in column::<i64, Vec<_>>(txn, running, []).await? {
        secrets::record_end(txn, effect, None).await?;
    }
    let ended = txn.execute_raw(statement(
        "UPDATE sandbox_jobs
         SET log = CASE status WHEN 'running' THEN coalesce(log, '') || char(10) ELSE '' END || ?,
             status = 'error', finished_at = ?
         WHERE kind = 'effect' AND status IN ('queued', 'running')",
        [RESTORED.into(), now_millis().into()],
    ));
    Ok(ended.await?.rows_affected())
}

/// Does the same with those that the push `seq` just queued, if the backup had that push already, but not the end of
/// its build. Gives whether that is so.
async fn end_if_restored(
    txn: &impl ConnectionTrait,
    project: &ProjectId,
    seq: i64,
) -> Result<bool, DbErr> {
    let known = "SELECT 1 FROM shelter_restores r JOIN shelter_restored l ON l.restore = r.id
                 WHERE r.project_id = ? AND r.seq >= ?";
    let id = project.storage_id().as_bytes().to_vec();
    if !exists(txn, known, [id.into(), seq.into()]).await? {
        return Ok(false);
    }
    txn.execute_raw(statement(
        "UPDATE sandbox_jobs SET log = ?, status = 'error', finished_at = ?
         WHERE project_id = ? AND kind = 'effect' AND effect_trigger = 'push' AND status = 'queued'
           AND trunk_seq = ?",
        [
            RESTORED.into(),
            now_millis().into(),
            project.as_str().into(),
            seq.into(),
        ],
    ))
    .await?;
    Ok(true)
}

/// Called in the transaction that ends the job `build` as passed: a trunk job, or one of another deploy
/// bookmark. When the jobs of all systems for that push have passed, apart from systems whose last runner is
/// gone ([`release_waiting_pushes`] looks for those), queues its push effects if the bookmark is a deploy
/// bookmark, and for trunk registers the scheduled ones. `local` says whether this server runs jobs itself.
///
/// Waiting push effects of earlier pushes to the bookmark are superseded, unless they opted out. A build
/// that took longer than that of a later push has nothing to say any more. Gives the number of effects
/// queued.
pub(crate) async fn enqueue_effects_for_push(
    txn: &impl ConnectionTrait,
    build: i64,
    local: bool,
) -> ApiResult<usize> {
    #[derive(FromQueryResult)]
    struct Build {
        project_id: ProjectId,
        kind: String,
        job_key: String,
        commit_id: String,
        bookmark: Option<String>,
        manifest: String,
    }
    let ready = "UPDATE sandbox_jobs SET effects_ready = 1 WHERE id = ?
                 RETURNING project_id, kind, job_key, commit_id, bookmark, manifest";
    let id = build;
    let build = Build::find_by_statement(statement(ready, [id.into()]))
        .one(txn)
        .await?
        .ok_or_else(|| ApiError::internal("the build of the effects is gone"))?;
    let project_id = &build.project_id;
    let Some(project) = project::Entity::find_by_id(project_id.clone())
        .one(txn)
        .await?
    else {
        return Ok(0);
    };
    let outputs = ci_manifest::decode_stored_manifest(&build.manifest)
        .map_err(ApiError::internal)?
        .outputs;
    let effects = effects_of(&outputs).map_err(ApiError::from)?;
    let settings = ssh_ca::effective_deploy_settings(txn, &project).await?;
    // The push a job is for is the start of its key.
    let seq: i64 = build
        .job_key
        .split(':')
        .next()
        .and_then(|seq| seq.parse().ok())
        .ok_or_else(|| ApiError::internal(format!("a build has the key {:?}", build.job_key)))?;
    let waiting = format!(
        "SELECT 1 FROM sandbox_jobs j
         WHERE j.project_id = ?1 AND j.kind = ?2 AND (j.job_key = ?3 OR j.job_key LIKE ?3 || ':%')
           AND (?2 = 'trunk' OR j.bookmark IS ?4) AND j.effects_ready = 0 AND NOT {} LIMIT 1",
        ci_runners::abandoned(local)
    );
    let group = [
        project_id.as_str().into(),
        build.kind.as_str().into(),
        seq.into(),
        build.bookmark.as_deref().into(),
    ];
    if exists(txn, waiting, group).await? {
        return Ok(0);
    }

    let decides = "UPDATE sandbox_jobs SET trunk_seq = ? WHERE id = ?";
    txn.execute_raw(statement(decides, [seq.into(), id.into()]))
        .await?;
    let bookmark = build
        .bookmark
        .ok_or_else(|| ApiError::internal("a build has no bookmark"))?;
    let newer = format!(
        "SELECT 1 FROM (SELECT ? AS project_id, ? AS bookmark, ? AS trunk_seq) e WHERE {}",
        newer_push(false)
    );
    let push = [
        project_id.as_str().into(),
        bookmark.as_str().into(),
        seq.into(),
    ];
    let newer = exists(txn, newer, push).await?;
    // The default bookmark may be another one by now.
    if build.kind == "trunk" && bookmark == project.default_bookmark && !newer {
        ci_schedules::sync_effects(txn, project_id, &effects, now_millis()).await?;
    }
    if !settings.deploy_bookmarks.contains(&bookmark) {
        return Ok(0);
    }
    supersede_replaced(txn, project_id).await?;
    let mut queued = 0;
    for (output, meta) in &effects {
        if meta.trigger != Trigger::Push || (newer && !meta.no_supersede) {
            continue;
        }
        let system = output.system.as_deref().unwrap_or(local_system());
        let job = NewJob {
            project: project_id,
            key: format!("{seq}:{bookmark}:{system}:{}", output.name),
            commit: &build.commit_id,
            system,
            bookmark: &bookmark,
            name: &output.name,
            trigger: "push",
            no_supersede: meta.no_supersede,
            trunk_seq: Some(seq),
            hosts: hosts_json(meta),
            timeout_secs: meta.timeout(),
            derivation: output.derivation.clone(),
        };
        let (name, derivation) = (job.name, job.derivation.clone());
        if insert(txn, job).await?.is_some() {
            queued += 1;
            continue;
        }
        // One of an earlier push of this commit waits or runs. It stands for this push from now on, which
        // must not replace it.
        txn.execute_raw(statement(
            "UPDATE sandbox_jobs SET trunk_seq = ?1, effect_derivation = coalesce(?7, effect_derivation)
             WHERE project_id = ?2 AND kind = 'effect' AND commit_id = ?3 AND target_system = ?4
               AND bookmark = ?5 AND effect_name = ?6 AND effect_trigger = 'push'
               AND status IN ('queued', 'running') AND trunk_seq < ?1",
            [
                seq.into(),
                project_id.as_str().into(),
                build.commit_id.as_str().into(),
                system.into(),
                bookmark.as_str().into(),
                name.into(),
                derivation.into(),
            ],
        ))
        .await?;
    }
    if end_if_restored(txn, project_id, seq).await? {
        return Ok(0);
    }
    Ok(queued)
}

/// The condition that a push to the bookmark of `e` after the one of `e` has passed its builds: those for all
/// systems, or with `one_system` that for the system of `e`, which is then a build itself.
pub(super) fn newer_push(one_system: bool) -> String {
    let passed = if one_system {
        "b.kind = 'trunk' AND b.target_system = e.target_system AND b.effects_ready = 1
         AND CAST(b.job_key AS INTEGER) > CAST(e.job_key AS INTEGER)"
    } else {
        "b.trunk_seq > e.trunk_seq"
    };
    format!(
        "EXISTS (SELECT 1 FROM sandbox_jobs b
                 WHERE b.project_id = e.project_id AND b.bookmark = e.bookmark AND {passed})"
    )
}

/// Ends the waiting push effects of `project` that a newer push replaces.
pub(super) async fn supersede_replaced(
    txn: &impl ConnectionTrait,
    project: &ProjectId,
) -> Result<(), DbErr> {
    let sql = format!(
        "UPDATE sandbox_jobs AS e SET status = 'superseded', finished_at = ?
         WHERE e.project_id = ? AND e.kind = 'effect' AND e.effect_trigger = 'push'
           AND e.status = 'queued' AND e.no_supersede = 0 AND {}",
        newer_push(false)
    );
    let values = [now_millis().into(), project.as_str().into()];
    txn.execute_raw(statement(sql, values)).await?;
    Ok(())
}

/// Queues the effects of pushes that wait for a build which no runner will take, because the last one for
/// its system was removed, disabled, or lost its trust.
pub(super) async fn release_waiting_pushes(state: &AppState) -> ApiResult<()> {
    let abandoned = format!(
        "SELECT j.id, j.project_id, j.kind, j.job_key, j.bookmark FROM sandbox_jobs j
         WHERE j.kind IN ('trunk', 'deploy') AND j.effects_ready = 0 AND {} ORDER BY j.id",
        ci_runners::abandoned(state.ci.is_some())
    );
    let abandoned = Waiting::find_by_statement(statement(abandoned, [])).all(&state.db);
    for job in abandoned.await? {
        if let Err(error) = release_push(state, &job).await {
            // The other pushes must not wait for it, and the next round tries it again.
            tracing::warn!(
                project = job.project_id.as_str(),
                job = job.id,
                "could not queue the effects of a push whose build has no runner: {error}"
            );
        }
    }
    Ok(())
}

/// A build that no runner will take.
#[derive(FromQueryResult)]
struct Waiting {
    id: i64,
    project_id: ProjectId,
    kind: String,
    job_key: String,
    bookmark: Option<String>,
}

/// Queues the effects of the push of `job`, if a build of it for another system waited for `job` alone.
async fn release_push(state: &AppState, job: &Waiting) -> ApiResult<()> {
    let seq = job.job_key.split(':').next().unwrap_or_default();
    let txn = write_txn(&state.db).await?;
    // One build that waited for the others has what is to be queued.
    let built: Option<i64> = scalar(
        &txn,
        "SELECT id FROM sandbox_jobs
         WHERE project_id = ?1 AND kind = ?2 AND (job_key = ?3 OR job_key LIKE ?3 || ':%')
           AND bookmark IS ?4 AND effects_ready = 1 AND status IN ('running', 'passed')
           AND manifest IS NOT NULL LIMIT 1",
        [
            job.project_id.as_str().into(),
            job.kind.as_str().into(),
            seq.into(),
            job.bookmark.as_deref().into(),
        ],
    )
    .await?;
    // Without one, the first to pass finds that this job doesn't count, if that is still so.
    let Some(built) = built else {
        return Ok(());
    };
    enqueue_effects_for_push(&txn, built, state.ci.is_some()).await?;
    // From now on it holds nothing up, however it ends. It still builds if a runner comes back.
    txn.execute_raw(statement(
        "UPDATE sandbox_jobs SET effects_ready = 2 WHERE id = ? AND status = 'queued'",
        [job.id.into()],
    ))
    .await?;
    txn.commit().await?;
    state.runner_hub.notify_jobs();
    if job.kind == "trunk" {
        ci_cache::queue_cache_jobs(state, &job.project_id, built, true)
            .await
            .map_err(ApiError::internal)?;
    }
    Ok(())
}

/// The scheduled effect of a row of `ci_schedules`.
pub(super) struct ScheduledEffect<'a> {
    pub(super) project: &'a ProjectId,
    pub(super) name: &'a str,
    pub(super) system: &'a str,
    pub(super) hosts: Option<String>,
    pub(super) timeout_secs: Option<i32>,
    /// What trunk's build evaluated it to.
    pub(super) derivation: Option<String>,
}

/// Queues `effect` of `commit`, unless a scheduled run of it, of any commit, waits or runs already.
pub(super) async fn enqueue_scheduled_effect(
    db: &impl ConnectionTrait,
    effect: ScheduledEffect<'_>,
    bookmark: &str,
    commit: &str,
    now_ms: i64,
) -> Result<bool, DbErr> {
    let ScheduledEffect {
        project,
        name,
        system,
        hosts,
        timeout_secs,
        derivation,
    } = effect;
    let busy = "SELECT 1 FROM sandbox_jobs
                WHERE project_id = ? AND kind = 'effect' AND effect_name = ? AND target_system = ?
                  AND effect_trigger = 'schedule' AND status IN ('queued', 'running') LIMIT 1";
    let values = [project.as_str().into(), name.into(), system.into()];
    if exists(db, busy, values).await? {
        return Ok(false);
    }
    let job = NewJob {
        project,
        key: format!("sched:{now_ms}:{system}:{name}"),
        commit,
        system,
        bookmark,
        name,
        trigger: "schedule",
        no_supersede: true,
        trunk_seq: None,
        hosts,
        timeout_secs,
        derivation,
    };
    Ok(insert(db, job).await?.is_some())
}

/// Queues builds for the deploy bookmarks that `op` moved, other than the default one, which has its
/// trunk jobs. They stage and queue the bookmark's effects, and publish nothing.
pub(crate) async fn queue_deploy_builds(
    txn: &impl ConnectionTrait,
    project: &ProjectId,
    seq: u64,
    op: &pb::StoredOperation,
    local: bool,
) -> Result<bool, DbErr> {
    let mut bookmarks = ssh_ca::extra_deploy_bookmarks(txn, project, &op.default_bookmark).await?;
    // Never one that became a deploy bookmark since: then anyone may have pushed this.
    bookmarks.retain(|name| op.deploy_bookmarks.contains(name));
    let mut queued = false;
    for change in &op.changes {
        if change.kind() != pb::RefKind::Bookmark || !bookmarks.contains(&change.name) {
            continue;
        }
        let commit = |target: &Option<pb::RefTarget>| {
            target
                .as_ref()
                .and_then(pb::RefTarget::as_normal)
                .map(hex::encode)
        };
        let (before, after) = (commit(&change.old_target), commit(&change.new_target));
        let Some(after) = after.filter(|after| before.as_ref() != Some(after)) else {
            continue;
        };
        for system in super::ci_runners::push_systems(txn, project, local).await? {
            let bookmark = &change.name;
            txn.execute_raw(statement(
                "INSERT INTO sandbox_jobs
                     (project_id, kind, job_key, before_commit, commit_id, target_system, bookmark)
                 VALUES (?, 'deploy', ?, ?, ?, ?, ?)
                 ON CONFLICT (project_id, kind, job_key) DO NOTHING",
                [
                    project.as_str().into(),
                    format!("{seq}:{bookmark}:{system}").into(),
                    before.as_deref().into(),
                    after.as_str().into(),
                    system.into(),
                    bookmark.as_str().into(),
                ],
            ))
            .await?;
            queued = true;
        }
    }
    Ok(queued)
}

/// The effects of `commit`, as its last trunk build evaluated them. For another bookmark, the same commit
/// may have others.
pub(crate) async fn evaluated_effects(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    commit: &str,
) -> anyhow::Result<Vec<(FlakeOutput, EffectMeta)>> {
    let manifest = stored_manifest_json(db, project.as_str(), commit, "'trunk'").await?;
    let Some(manifest) = manifest else {
        return Ok(Vec::new());
    };
    let outputs = ci_manifest::decode_stored_manifest(&manifest)?.outputs;
    Ok(outputs
        .into_iter()
        .filter(|output| output.kind == "effects")
        .filter_map(|output| {
            let meta = EffectMeta::parse(output.fingerprint.as_deref()).ok()?;
            Some((output, meta))
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Running effects on this server
// ---------------------------------------------------------------------------

/// What an effect gets from the server when it runs here.
struct LocalHost {
    state: AppState,
    job: Job,
    /// Whether the job's log is that of the effect alone, and so shows it while it runs.
    streams: bool,
}

#[async_trait]
impl EffectHost for LocalHost {
    async fn certificate(&self, public_key: &str) -> anyhow::Result<Certificate> {
        let signed = issue_certificate(&self.state, &self.job, public_key).await?;
        Ok(Certificate {
            openssh: signed.certificate_openssh,
            key_id: signed.key_id,
        })
    }

    async fn read_state(&self, name: &str) -> anyhow::Result<Option<Bytes>> {
        let state = read_effect_state(&self.state.data_dir, &self.job.project_id, name).await?;
        Ok(state.map(Bytes::from))
    }

    async fn write_state(&self, name: &str, data: Bytes) -> anyhow::Result<()> {
        let dir = ProjectFiles::EffectState.dir(&self.state.data_dir, &self.job.project_id);
        tokio::fs::create_dir_all(&dir).await?;
        let file = tempfile::Builder::new()
            .prefix(".upload-")
            .tempfile_in(&dir)?
            .into_temp_path();
        tokio::fs::write(&file, &data).await?;
        write_effect_state(&self.state.data_dir, &self.job.project_id, name, &file).await
    }

    async fn log(&self, log: String) {
        if !self.streams {
            return;
        }
        let update = statement(
            "UPDATE sandbox_jobs SET log = ? WHERE id = ? AND status = 'running'",
            [log.into(), self.job.id.into()],
        );
        if let Err(error) = self.state.db.execute_raw(update).await {
            tracing::warn!(job = self.job.id, %error, "could not store an effect's log");
        }
    }
}

/// A session of the server's own runner.
struct LocalSource<'a>(&'a PreparedGuest);

#[async_trait]
impl EffectSource for LocalSource<'_> {
    async fn manifest(&self) -> anyhow::Result<Vec<u8>> {
        match guest::evaluate(self.0).await {
            Ok((manifest, ..)) => Ok(manifest),
            Err((_, log)) => Err(anyhow!(log)),
        }
    }

    async fn export(&self, derivation: &str, target: &Path) -> anyhow::Result<()> {
        guest::export_effect(self.0, derivation, target).await
    }
}

/// Runs the effects of the commit in `vm` as `template` says, which is that of the scratch run `job`:
/// without touching anything outside.
pub(super) async fn run_dry(
    state: &AppState,
    runner: &Runner,
    vm: &PreparedGuest,
    job: &Job,
    template: &EffectJobConfig,
) -> anyhow::Result<DryRunReport> {
    let host = Arc::new(LocalHost {
        state: state.clone(),
        job: job.clone(),
        streams: false,
    });
    let scratch = tempfile::Builder::new()
        .prefix("dry-run-")
        .tempdir_in(runner.machine.scratch())?;
    shelter_effects::dry_run(
        runner.machine.effects(),
        &LocalSource(vm),
        template,
        local_system(),
        host,
        scratch.path(),
        shelter_effects::DRY_RUN_LIMIT,
    )
    .await
}

/// Starts this server's effects pool, when it runs CI itself.
pub(crate) fn spawn_local_pool(state: AppState) {
    let Some(runner) = state.ci.clone() else {
        return;
    };
    let background = state.background.clone();
    background.clone().spawn_effects(async move {
        let slots = Arc::new(tokio::sync::Semaphore::new(LOCAL_EFFECTS));
        // A stopping server claims nothing: an effect that is cut off never runs again.
        while let Some(slot) = background.until_stop(slots.clone().acquire_owned()).await {
            let slot = slot.expect("the pool never closes");
            match claim(&state.db).await {
                Ok(Some(job)) => {
                    let (state, runner) = (state.clone(), runner.clone());
                    background.spawn_effects(async move {
                        let _slot = slot;
                        run_local(&state, runner, job).await;
                    });
                    continue;
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not look for effects to run"),
            }
            drop(slot);
            background.until_stop(tokio::time::sleep(LOCAL_POLL)).await;
        }
    });
}

/// Takes the oldest effect this server can run whose bookmark has none running. One statement, so two
/// effects of a bookmark cannot both start.
pub(super) async fn claim(db: &DatabaseConnection) -> Result<Option<Job>, DbErr> {
    let sql = format!(
        "UPDATE sandbox_jobs SET status = 'running', attempt = attempt + 1, unconfirmed = 0, log = NULL
         WHERE status = 'queued' AND id = (
             SELECT j.id FROM sandbox_jobs j
             WHERE j.kind = 'effect' AND j.status = 'queued' AND j.target_system = ?
               AND {} AND {NO_EFFECT_RUNS}
             ORDER BY j.id LIMIT 1)
         RETURNING {JOB_ROW}",
        ci_runners::local_serves("j.project_id")
    );
    Job::find_by_statement(statement(&sql, [local_system().into()]))
        .one(db)
        .await
}

/// The condition that no effect runs for the project and bookmark of the job `j`.
pub(super) const NO_EFFECT_RUNS: &str = "NOT EXISTS (
    SELECT 1 FROM sandbox_jobs r
    WHERE r.project_id = j.project_id AND r.kind = 'effect' AND r.status = 'running'
      AND r.bookmark IS j.bookmark)";

async fn run_local(state: &AppState, runner: Arc<Runner>, job: Job) {
    let run = {
        let (state, job) = (state.clone(), job.clone());
        async move { execute(&state, &runner, &job).await }
    };
    // With its project, an effect loses the right to deploy.
    let Some(ended) = ci_automation::run_while_wanted(&state.db, job.id, run).await else {
        return;
    };
    let report = match ended {
        Ok(Some(report)) => report,
        Ok(None) => return,
        Err(error) => EffectReport::error(format!("Shelter could not run the effect: {error:#}")),
    };
    finish(state, &job, report).await;
    // The next effect of the bookmark may have waited for this one, on another runner too.
    state.runner_hub.notify_jobs();
}

/// Gives `None` if the server stops before the effect's closure goes into its VM. Then the effect waits again.
async fn execute(
    state: &AppState,
    runner: &Runner,
    job: &Job,
) -> anyhow::Result<Option<EffectReport>> {
    let config = ci_automation::persist(|| effect_config(state, job)).await?;
    let closure = async {
        match closure_of(state, job).await? {
            Some(closure) => Ok(closure),
            None => build_closure(state, runner, job, &config.effect_name).await,
        }
    };
    let closure = match state.background.until_stop(closure).await {
        Some(closure) if !state.background.is_stopping() => closure?,
        _ => {
            ci_automation::persist(|| put_back(state, job)).await?;
            return Ok(None);
        }
    };
    let host = Arc::new(LocalHost {
        state: state.clone(),
        job: job.clone(),
        streams: true,
    });
    // Asked first once the VM is up, right before the import. From then on the server waits for the effect.
    let mut asked = false;
    let stop = std::future::poll_fn(|_| {
        if !std::mem::replace(&mut asked, true) && state.background.is_stopping() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    });
    let effects = runner.machine.effects();
    let report = effects.run_until(&config, &closure, host, stop).await;
    if report.status == RunnerJobStatus::Cancelled {
        ci_automation::persist(|| put_back(state, job)).await?;
        return Ok(None);
    }
    Ok(Some(report))
}

/// Queues the effect `job` of this server again, which did not start.
pub(super) async fn put_back(state: &AppState, job: &Job) -> anyhow::Result<()> {
    let txn = write_txn(&state.db).await?;
    txn.execute_raw(statement(
        "UPDATE sandbox_jobs
         SET status = 'queued', earlier_attempts = earlier_attempts + 1, effect_secrets = NULL
         WHERE id = ? AND status = 'running'",
        [job.id.into()],
    ))
    .await?;
    supersede_replaced(&txn, &job.project_id).await?;
    txn.commit().await?;
    Ok(())
}

/// Builds and stages the closure of an effect whose trunk job could not, because it ran on a runner that
/// is not trusted for effects, or whose closure is gone. Gives its file.
async fn build_closure(
    state: &AppState,
    runner: &Runner,
    job: &Job,
    name: &str,
) -> anyhow::Result<PathBuf> {
    let _slot = runner.urgent_slot().await?;
    let (commit, access) = (&job.commit_id, CacheAccess::Read);
    let vm = JobVm::start(state, runner, job, commit, access, None).await?;
    let vm = vm.context("The commit has no effects")?;
    let built = async {
        let file = tempfile::Builder::new()
            .prefix("closure-")
            .tempfile_in(runner.machine.scratch())?
            .into_temp_path();
        let source = LocalSource(&vm.guest);
        let derivation = shelter_effects::export(&source, &job.target_system, name, &file).await?;
        let project = &job.project_id;
        ci_automation::persist(|| stage_effect_closure(state, project, commit, &derivation, &file))
            .await?;
        effect_closure_file(&state.data_dir, project, commit, &derivation)
    }
    .await;
    vm.close().await;
    built.context("The effect's inputs could not be built")
}

/// Stores how the effect of `job` ended, and what it used in the audit log.
pub(super) async fn finish(state: &AppState, job: &Job, report: EffectReport) {
    let (hits, signs) = (&report.credential_hits, &report.ssh_signs);
    let uses = loop {
        match secret_uses(&state.db, job.id, hits, signs, false).await {
            Ok(uses) => break uses,
            // Without them, the job must not end.
            Err(error) => {
                tracing::error!(job = job.id, "could not read what an effect used: {error}")
            }
        }
        tokio::time::sleep(LOCAL_POLL).await;
    };
    let outcome = Outcome {
        result: serde_json::to_string(&report.summary).ok(),
        uses: Some(uses),
        ..Outcome::without_manifest(report.status.into(), report.log)
    };
    ci_automation::store_outcome(state, job, Holder::Server, outcome, None).await;
}

/// The most signatures of one effect in the audit log, as its agent reports no more.
const MAX_SIGNS: usize = 256;
/// The longest name of a key in the audit log, in characters.
const MAX_KEY_NAME: usize = 255;

/// The uses of secrets that a report of the effect `job` names, among the secrets that it was given: one of
/// each host of a secret, and a limited number of signatures. A rule's ID is that of its secret and the
/// number of its host, as [`add_secrets`] gave it. A `late` report may also name only the certificate that
/// the effect got.
pub(crate) async fn secret_uses(
    db: &impl ConnectionTrait,
    job: i64,
    hits: &[CredentialHit],
    signs: &[SshSignRef],
    late: bool,
) -> Result<Vec<SecretUse>, DbErr> {
    let given = secrets::given(db, job).await?;
    let mut used = BTreeMap::<(&str, Option<usize>), u64>::new();
    for CredentialHit { rule_id, hits } in hits.iter().filter(|hit| hit.hits > 0) {
        // Others are of no secret.
        let Some((secret, index)) = rule_id.rsplit_once(':') else {
            continue;
        };
        if let Some((id, _)) = given.iter().find(|(id, _)| id.as_str() == secret) {
            let index = index
                .parse()
                .ok()
                .filter(|index| *index < secrets::MAX_ALLOWED_HOSTS);
            let sum = used.entry((id.as_str(), index)).or_default();
            *sum = sum.saturating_add(*hits);
        }
    }
    let mut uses = BTreeMap::new();
    for ((secret, index), hits) in used {
        let (id, name) = given.iter().find(|(id, _)| id.as_str() == secret).unwrap();
        // Deleted since: its use is still worth a row.
        let row = project_secret::Entity::find_by_id(id.clone())
            .one(db)
            .await?;
        let hosts: Vec<String> = row
            .as_ref()
            .and_then(|row| serde_json::from_value(row.allowed_hosts.clone()).ok())
            .unwrap_or_default();
        let entry = index.and_then(|index| hosts.get(index));
        let (host, port) = secrets::audit_host(entry.map_or("", String::as_str));
        let header = row.and_then(|row| row.header_name);
        let new = || SecretUse {
            secret_id: Some(id.clone()),
            name: name.clone(),
            host: host.to_owned(),
            port,
            action: header.unwrap_or_else(|| "placeholder".to_owned()),
            hits: 0,
        };
        let sum: &mut SecretUse = uses
            .entry((secret, host.to_owned(), port))
            .or_insert_with(new);
        sum.hits = sum.hits.saturating_add(hits);
    }
    let mut uses: Vec<SecretUse> = uses.into_values().collect();
    let certificate = "SELECT secret_name FROM secret_audit_events
                       WHERE job_id = ? AND action = 'ssh_certificate'";
    let certificates: Vec<String> = if signs.is_empty() || !late {
        Vec::new()
    } else {
        column(db, certificate, [job.into()]).await?
    };
    let signs = signs.iter().filter_map(|sign| {
        let secret = match &sign.secret_id {
            Some(id) => Some(given.iter().find(|(given, _)| given.as_str() == id)?),
            None if late && !certificates.contains(&sign.key_id) => return None,
            None => None,
        };
        let short = |text: &str, max: usize| text.chars().take(max).collect::<String>();
        let (host, port) = known_host(sign.host.as_deref().unwrap_or("unknown host"));
        Some(SecretUse {
            secret_id: secret.map(|(id, _)| id.clone()),
            name: short(&sign.key_id, MAX_KEY_NAME),
            host: short(host, MAX_KEY_NAME),
            port,
            action: "ssh_sign".to_owned(),
            hits: 1,
        })
    });
    uses.extend(signs.take(MAX_SIGNS));
    Ok(uses)
}

/// The host and port of a name in `known_hosts`, which is `host` or `[host]:port`.
fn known_host(name: &str) -> (&str, u16) {
    name.strip_prefix('[')
        .and_then(|rest| rest.split_once("]:"))
        .and_then(|(host, port)| Some((host, port.parse().ok()?)))
        .unwrap_or((name, 22))
}

// ---------------------------------------------------------------------------
// Pages, and what maintainers start by hand
// ---------------------------------------------------------------------------

/// One HTTP request that a dry run recorded instead of sending it.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedSinkRequest {
    /// `CONNECT` for a connection that was refused, such as SSH.
    pub method: String,
    pub path: String,
    pub host: String,
    pub content_length: i64,
    pub timestamp: DateTime<Utc>,
}

/// What a run of an effect used. Only maintainers see the names of secrets and hosts.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectResultView {
    pub exit_code: Option<i32>,
    pub duration_ms: i64,
    #[form(sensitive)]
    pub secrets_used: Vec<String>,
    pub hosts_used: Vec<String>,
    /// Names of the `file` secrets whose values were in the VM.
    #[form(sensitive)]
    pub enters_vm_secrets: Vec<String>,
    pub ssh_sign_count: i64,
    pub ca_key_id: Option<String>,
}

/// One run of an effect.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectRunView {
    pub id: i64,
    pub effect_name: String,
    pub bookmark: Option<String>,
    pub commit_id: String,
    pub status: String,
    /// `push`, `schedule`, `retry`, `rollback` or `deploy`.
    pub trigger: Option<String>,
    pub no_supersede: bool,
    pub target_system: String,
    pub finished_at: Option<DateTime<Utc>>,
    /// Whether the viewer may retry the run or roll back to it.
    pub can_start: bool,
    /// `None` in lists, and for who may not see what CI prints for the commit.
    pub log: Option<String>,
    pub result: Option<EffectResultView>,
}

#[derive(FromQueryResult)]
struct RunRow {
    id: i64,
    effect_name: Option<String>,
    bookmark: Option<String>,
    commit_id: String,
    status: String,
    effect_trigger: Option<String>,
    no_supersede: i64,
    target_system: String,
    finished_at: Option<i64>,
    effect_hosts: Option<String>,
    effect_timeout_secs: Option<i32>,
    effect_derivation: Option<String>,
    log: Option<String>,
    result_json: Option<String>,
}

const RUN_ROW: &str =
    "id, effect_name, bookmark, commit_id, status, effect_trigger, no_supersede, target_system,
     finished_at, effect_hosts, effect_timeout_secs, effect_derivation, result_json";

impl RunRow {
    fn view(self, maintainer: bool) -> EffectRunView {
        let result = self
            .result_json
            .and_then(|json| serde_json::from_str::<EffectResultSummary>(&json).ok())
            .map(|result| {
                let mut view = EffectResultView {
                    exit_code: result.exit_code,
                    duration_ms: result.duration_ms,
                    ssh_sign_count: result.ssh_sign_count,
                    ..EffectResultView::default()
                };
                if maintainer {
                    view.secrets_used = result.secrets_used;
                    view.hosts_used = result.hosts_used;
                    view.enters_vm_secrets = result.enters_vm_secrets;
                    view.ca_key_id = result.ca_key_id;
                }
                view
            });
        EffectRunView {
            id: self.id,
            effect_name: self.effect_name.unwrap_or_else(|| "effect".to_owned()),
            bookmark: self.bookmark,
            commit_id: self.commit_id,
            status: self.status,
            trigger: self.effect_trigger,
            no_supersede: self.no_supersede != 0,
            target_system: self.target_system,
            finished_at: self.finished_at.and_then(DateTime::from_timestamp_millis),
            can_start: maintainer,
            log: self.log,
            result,
        }
    }
}

pub(crate) async fn list_effects_for_project(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    maintainer: bool,
    bookmark: Option<&str>,
    commit: Option<&str>,
    limit: u64,
) -> ApiResult<Vec<EffectRunView>> {
    let sql = format!(
        "SELECT {RUN_ROW}, NULL AS log FROM sandbox_jobs
         WHERE project_id = ?1 AND kind = 'effect' AND (?2 IS NULL OR bookmark = ?2)
           AND (?3 IS NULL OR commit_id = ?3)
         ORDER BY id DESC LIMIT ?4"
    );
    let limit = i64::try_from(limit.clamp(1, 100)).unwrap_or(100);
    let values = [
        project_id.as_str().into(),
        bookmark.into(),
        commit.into(),
        limit.into(),
    ];
    let rows = RunRow::find_by_statement(statement(&sql, values))
        .all(db)
        .await?;
    Ok(rows.into_iter().map(|row| row.view(maintainer)).collect())
}

async fn find_run(db: &impl ConnectionTrait, project: &ProjectId, id: i64) -> ApiResult<RunRow> {
    let sql = format!(
        "SELECT {RUN_ROW}, log FROM sandbox_jobs WHERE id = ? AND project_id = ? AND kind = 'effect'"
    );
    RunRow::find_by_statement(statement(&sql, [id.into(), project.as_str().into()]))
        .one(db)
        .await?
        .ok_or_else(|| {
            ApiError::not_found("effect_not_found", "This run of an effect does not exist")
        })
}

async fn maintained(state: &AppState, viewer: &SignedIn, path: &str) -> ApiResult<project::Model> {
    let refusal = "Only project maintainers can start effects";
    access::maintained(state, viewer.user(), path, refusal).await
}

/// The latest runs of a project's effects, without their logs.
#[treat::rpc(browser)]
pub async fn project_effects(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    bookmark: Option<String>,
    commit: Option<String>,
    limit: Option<u64>,
) -> ApiResult<Vec<EffectRunView>> {
    let project = access::readable_path(state, &viewer.user().id, &path).await?;
    let maintainer = can_maintain(&state.db, &project.id, viewer.user()).await?;
    let limit = limit.unwrap_or(30);
    list_effects_for_project(
        &state.db,
        &project.id,
        maintainer,
        bookmark.as_deref(),
        commit.as_deref(),
        limit,
    )
    .await
}

/// How the effects of a commit went, for a badge beside it.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitEffects {
    pub commit_id: String,
    /// Of the last run of each effect, the status that matters most: one that is not over, then one that
    /// went wrong, then `passed`, then `superseded`.
    pub status: String,
    /// The effects that ran or are to run, on all bookmarks and systems.
    pub effects: i64,
}

/// The commits that one page can ask about.
const MAX_STATUS_COMMITS: usize = 200;

/// The effects of each of `commits` that has some. Everyone who reads the project may know.
#[treat::rpc]
pub async fn commit_effects(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commits: Vec<String>,
) -> ApiResult<Vec<CommitEffects>> {
    let project = access::readable_path(state, &viewer.user().id, &path).await?;
    if commits.len() > MAX_STATUS_COMMITS {
        return Err(ApiError::bad_request(
            "too_many_commits",
            format!("Ask about at most {MAX_STATUS_COMMITS} commits at once"),
        ));
    }
    Ok(effects_of_commits(&state.db, &project.id, &commits).await?)
}

async fn effects_of_commits(
    db: &DatabaseConnection,
    project: &ProjectId,
    commits: &[String],
) -> Result<Vec<CommitEffects>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        commit_id: String,
        rank: i64,
        effects: i64,
    }
    // With `max()`, SQLite takes the status from the last run.
    let rows = Row::find_by_statement(statement(
        "WITH last AS (
             SELECT commit_id, status, max(id) FROM sandbox_jobs
             WHERE project_id = ?1 AND kind = 'effect' AND commit_id IN (SELECT value FROM json_each(?2))
             GROUP BY commit_id, bookmark, target_system, effect_name)
         SELECT commit_id, count(*) AS effects,
                min(CASE status WHEN 'running' THEN 0 WHEN 'queued' THEN 1 WHEN 'passed' THEN 3
                                WHEN 'superseded' THEN 4 ELSE 2 END) AS rank
         FROM last GROUP BY commit_id",
        [project.as_str().into(), serde_json::json!(commits).to_string().into()],
    ))
    .all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| CommitEffects {
            commit_id: row.commit_id,
            status: ["running", "queued", "failed", "passed", "superseded"][row.rank as usize]
                .to_owned(),
            effects: row.effects,
        })
        .collect())
}

/// One run of an effect with its log.
#[treat::rpc(browser)]
pub async fn project_effect_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
) -> ApiResult<EffectRunView> {
    let project = access::readable_path(state, &viewer.user().id, &path).await?;
    let mut row = find_run(&state.db, &project.id, job_id).await?;
    let viewer = viewer.user();
    if !super::ci_shelter_pins::may_see_ci_output(state, Some(&viewer.id), &project, &row.commit_id)
        .await?
    {
        row.log = None;
    }
    let maintainer = can_maintain(&state.db, &project.id, viewer).await?;
    Ok(row.view(maintainer))
}

/// Runs a failed effect again (maintainers only).
#[treat::rpc(browser)]
pub async fn retry_project_effect(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
) -> ApiResult<EffectRunView> {
    let project = maintained(state, &viewer, &path).await?;
    run_again(
        state,
        &project.id,
        job_id,
        "retry",
        &["failed", "timed_out", "error"],
    )
    .await
}

/// Runs the effect of an earlier, successful deployment again (maintainers only).
#[treat::rpc(browser)]
pub async fn rollback_project_effect(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
) -> ApiResult<EffectRunView> {
    let project = maintained(state, &viewer, &path).await?;
    run_again(state, &project.id, job_id, "rollback", &["passed"]).await
}

/// Queues the effect of the run `job_id` once more with the same commit.
async fn run_again(
    state: &AppState,
    project: &ProjectId,
    job_id: i64,
    trigger: &str,
    from: &[&str],
) -> ApiResult<EffectRunView> {
    let run = find_run(&state.db, project, job_id).await?;
    if !from.contains(&run.status.as_str()) {
        let status = run.status.replace('_', " ");
        return Err(ApiError::conflict(
            "effect_status",
            format!("This run is {status}, so there is no {trigger} of it"),
        ));
    }
    let project_row = project::Entity::find_by_id(project.clone())
        .one(&state.db)
        .await?;
    let default = project_row
        .map(|row| row.default_bookmark)
        .unwrap_or_default();
    start_by_hand(
        state,
        NewJob {
            project,
            key: format!("{trigger}:{job_id}:{}", now_millis()),
            commit: &run.commit_id,
            system: &run.target_system,
            bookmark: run.bookmark.as_deref().unwrap_or(&default),
            name: run.effect_name.as_deref().unwrap_or("effect"),
            trigger,
            no_supersede: true,
            trunk_seq: None,
            hosts: run.effect_hosts,
            timeout_secs: run.effect_timeout_secs,
            derivation: run.effect_derivation,
        },
    )
    .await
}

async fn start_by_hand(state: &AppState, job: NewJob<'_>) -> ApiResult<EffectRunView> {
    let project = job.project;
    let id = insert(&state.db, job).await?.ok_or_else(|| {
        ApiError::conflict(
            "effect_queued",
            "This effect is already waiting or running for this commit",
        )
    })?;
    state.runner_hub.notify_jobs();
    Ok(find_run(&state.db, project, id).await?.view(true))
}

/// Deploys the NixOS host `host` at trunk: queues the push effect whose `shelterHosts` names it
/// (maintainers only).
#[treat::rpc(browser)]
pub async fn deploy_project_host(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    host: String,
) -> ApiResult<EffectRunView> {
    let project = maintained(state, &viewer, &path).await?;
    let head = ci_schedules::trunk_head(state, &project.path).await?;
    if ci_schedules::latest_passed_trunk(state, &project.id, &project.path)
        .await?
        .as_deref()
        != Some(&*head)
    {
        return Err(ApiError::conflict(
            "trunk_not_passed",
            "The build of trunk's newest commit has not passed, so it cannot be deployed",
        ));
    }
    let effects = evaluated_effects(&state.db, &project.id, &head)
        .await
        .map_err(ApiError::from)?;
    let (output, meta) = effects
        .iter()
        .find(|(_, meta)| meta.trigger == Trigger::Push && meta.hosts.contains(&host))
        .ok_or_else(|| {
            ApiError::not_found(
                "no_host_effect",
                format!(
                    "No push effect of trunk names {host} in its shelterHosts, so none deploys it"
                ),
            )
        })?;
    start_by_hand(
        state,
        NewJob {
            project: &project.id,
            key: format!("deploy:{head}:{}:{}", output.name, now_millis()),
            commit: &head,
            system: output.system.as_deref().unwrap_or(local_system()),
            bookmark: &project.default_bookmark,
            name: &output.name,
            trigger: "deploy",
            no_supersede: true,
            trunk_seq: None,
            hosts: hosts_json(meta),
            timeout_secs: meta.timeout(),
            derivation: output.derivation.clone(),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use sea_orm::Set;

    use super::*;
    use crate::server::proposals::{indexer, rows};
    use crate::server::typeid::ProjectSecretId;
    use crate::server::{proposals, push};
    use crate::tests::execute;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{push_request, update};

    fn secret(
        name: &str,
        kind: ProjectSecretKind,
        value: &str,
        dry_run: Option<&str>,
    ) -> DecryptedSecret {
        DecryptedSecret {
            id: ProjectSecretId::new(),
            name: name.into(),
            kind,
            header_name: None,
            allowed_hosts: vec![format!("{}.example", name.to_ascii_lowercase())],
            value: value.into(),
            dry_run_value: dry_run.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn an_effect_does_not_end_without_its_audit_log() {
        let f = ProjectFixture::new("alice/audit").await;
        let project = rows::project_id(&*f.project().await);
        let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, effect_name, status)
                   VALUES (?, 'effect', 'one', '01', 'x86_64-linux', 'one', 'running') RETURNING id";
        let row = statement(sql, [project.as_str().into()]);
        let row = f.state.db.query_one_raw(row).await.unwrap().unwrap();
        let job = Job::find(&f.state.db, row.try_get_by_index(0).unwrap());
        let job = job.await.unwrap();
        crate::tests::refuse(&f.state.db, "INSERT ON secret_audit_events").await;
        // It was deleted meanwhile.
        let secret = ProjectSecretId::new();
        let given = serde_json::json!([[secret.as_str(), "API"]]).to_string();
        let given = statement("UPDATE sandbox_jobs SET effect_secrets = ?", [given.into()]);
        f.state.db.execute_raw(given).await.unwrap();
        let mut report = EffectReport::error("ended".into());
        report.credential_hits = vec![
            CredentialHit {
                rule_id: format!("{}:0", secret.as_str()),
                hits: 2,
            },
            // The rule of the state API, and nonsense.
            CredentialHit {
                rule_id: STATE_RULE.into(),
                hits: 1,
            },
        ];
        let accept = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let running = "SELECT 1 FROM sandbox_jobs WHERE status = 'running'";
            let running = f.state.db.query_one_raw(statement(running, []));
            assert!(running.await.unwrap().is_some());
            crate::tests::accept(&f.state.db).await;
        };
        tokio::join!(finish(&f.state, &job, report), accept);
        let sql = "SELECT j.log, e.hit_count FROM sandbox_jobs j JOIN secret_audit_events e ON e.job_id = j.id
                   WHERE j.status = 'error'";
        let rows = f.state.db.query_all_raw(statement(sql, [])).await.unwrap();
        assert_eq!(rows.len(), 1);
        let row: (String, i64) = rows[0].try_get_many_by_index().unwrap();
        assert_eq!(row, ("ended".to_owned(), 2));
    }

    #[tokio::test]
    async fn a_restart_leaves_the_secrets_of_an_effect_in_the_audit_log() {
        let f = ProjectFixture::new("alice/crash").await;
        let (db, project) = (&f.state.db, rows::project_id(&*f.project().await));
        let secret = secrets::UpsertProjectSecret {
            name: "API".into(),
            kind: ProjectSecretKind::HttpHeader,
            header_name: None,
            allowed_hosts: vec!["api.example".into()],
            availability: None,
            value: "a real value".into(),
            dry_run_value: None,
        };
        secrets::upsert(&f.state, &f.alice.user, f.path, secret)
            .await
            .unwrap();
        db.execute_raw(statement(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, effect_name, bookmark)
             VALUES (?, 'effect', 'one', '01', ?, 'one', 'main')",
            [project.as_str().into(), local_system().into()],
        ))
        .await
        .unwrap();
        let job = claim(db).await.unwrap().unwrap();
        effect_config(&f.state, &job).await.unwrap();
        for _ in 0..2 {
            ci_automation::recover(db).await.unwrap();
        }
        let sql = "SELECT e.secret_name || ' ' || e.action || ' ' || j.status
                   FROM secret_audit_events e JOIN sandbox_jobs j ON j.id = e.job_id";
        let rows: Vec<String> = column(db, sql, []).await.unwrap();
        assert_eq!(rows, ["API use_unknown error"]);
    }

    #[test]
    fn only_file_secrets_enter_the_vm_and_a_dry_run_has_no_real_value() {
        let secrets = [
            secret(
                "API",
                ProjectSecretKind::HttpHeader,
                "real-api",
                Some("dry-api"),
            ),
            secret("PROD", ProjectSecretKind::HttpHeader, "real-prod", None),
            secret("KEY", ProjectSecretKind::SshKey, "real-key", None),
            secret("AWS", ProjectSecretKind::File, r#"{"id":"real-aws"}"#, None),
        ];
        let mut config = EffectJobConfig::default();
        add_secrets(&mut config, &secrets).unwrap();
        for hidden in ["real-api", "real-prod", "real-key"] {
            assert!(
                !config.secrets_json.contains(hidden),
                "{}",
                config.secrets_json
            );
        }
        let file: serde_json::Value = serde_json::from_str(&config.secrets_json).unwrap();
        assert_eq!(file["AWS"]["data"]["id"], "real-aws");
        assert_eq!(config.enters_vm_secrets, ["AWS"]);
        assert_eq!(config.ssh_keys[0].private_key, "real-key");
        assert_eq!(config.ssh_keys[0].allowed_hosts, ["key.example"]);
        let api = config
            .http_rules
            .iter()
            .find(|rule| rule.host == "api.example")
            .unwrap();
        assert_eq!(
            (&*api.real_value, &file["API"]["data"]["token"]),
            ("real-api", &api.placeholder.clone().into())
        );

        let mut dry = EffectJobConfig {
            dry_run: true,
            ..EffectJobConfig::default()
        };
        add_secrets(&mut dry, &secrets).unwrap();
        assert!(!format!("{:?}", serde_json::to_value(&dry).unwrap()).contains("real-"));
        assert_eq!(dry.recorded_hosts, ["prod.example"]);
        assert!(
            dry.http_rules
                .iter()
                .any(|rule| rule.real_value == "dry-api")
        );
        assert!(dry.ssh_keys.is_empty() && dry.enters_vm_secrets.is_empty());
    }

    fn output(name: &str, fingerprint: serde_json::Value) -> FlakeOutput {
        FlakeOutput {
            kind: "effects".into(),
            system: Some("x86_64-linux".into()),
            name: name.into(),
            derivation: Some(format!("/nix/store/{}-{name}.drv", "0".repeat(32))),
            fingerprint: Some(fingerprint.to_string()),
            error: None,
            cached_store_path: None,
            cached_nar_size: None,
            closure_size: None,
            closure_paths: None,
            cache_error: None,
        }
    }

    struct Queue {
        f: ProjectFixture,
        project: ProjectId,
    }

    impl Queue {
        async fn new(path: &'static str) -> Self {
            let f = ProjectFixture::new(path).await;
            let project = rows::project_id(&*f.project().await);
            Self { f, project }
        }

        async fn build(&self, kind: &str, key: &str, bookmark: Option<&str>) -> i64 {
            let row = self
                .f
                .state
                .db
                .query_one_raw(statement(
                    "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, bookmark, status)
                     VALUES (?, ?, ?, ?, ?, 'running') RETURNING id",
                    [self.project.as_str().into(), kind.into(), key.into(), format!("c{key}").into(), bookmark.unwrap_or("main").into()],
                ))
                .await;
            row.unwrap().unwrap().try_get_by_index(0).unwrap()
        }

        /// Ends the build of `commit` as passed with `outputs`. Gives how many effects that queued.
        async fn enqueue(&self, build: i64, commit: &str, outputs: &[FlakeOutput]) -> usize {
            let db = &self.f.state.db;
            let manifest = serde_json::json!({ "outputs": outputs }).to_string();
            db.execute_raw(statement(
                "UPDATE sandbox_jobs SET status = 'passed', commit_id = ?, manifest = ? WHERE id = ?",
                [commit.into(), manifest.into(), build.into()],
            ))
            .await
            .unwrap();
            enqueue_effects_for_push(db, build, false).await.unwrap()
        }

        /// Every run as `name@commit trigger status`, oldest first.
        async fn runs(&self) -> Vec<String> {
            let runs =
                list_effects_for_project(&self.f.state.db, &self.project, true, None, None, 100);
            let mut runs: Vec<String> = runs
                .await
                .unwrap()
                .into_iter()
                .map(|run| {
                    let trigger = run.trigger.unwrap_or_default();
                    format!(
                        "{}@{} {trigger} {}",
                        run.effect_name, run.commit_id, run.status
                    )
                })
                .collect();
            runs.reverse();
            runs
        }
    }

    #[tokio::test]
    async fn a_push_supersedes_only_waiting_push_effects_of_older_pushes() {
        let q = Queue::new("alice/queue").await;
        let push = serde_json::json!({ "job": "default", "trigger": "push" });
        let mut publish = push.clone();
        publish["no_supersede"] = true.into();
        let outputs = [output("deploy", push), output("publish", publish)];

        let first = q.build("trunk", "1", None).await;
        assert_eq!(q.enqueue(first, "c1", &outputs).await, 2);
        let nightly = ScheduledEffect {
            project: &q.project,
            name: "schedule.nightly",
            system: "x86_64-linux",
            hosts: None,
            timeout_secs: None,
            derivation: None,
        };
        assert!(
            enqueue_scheduled_effect(&q.f.state.db, nightly, "main", "c1", 5)
                .await
                .unwrap()
        );
        // The same build once more, as after a restart, changes nothing.
        assert_eq!(q.enqueue(first, "c1", &outputs).await, 0);

        // The third push is built before the second.
        let (second, third) = (
            q.build("trunk", "2", None).await,
            q.build("trunk", "3", None).await,
        );
        assert_eq!(q.enqueue(third, "c3", &outputs).await, 2);
        assert_eq!(q.enqueue(second, "c2", &outputs).await, 1);
        assert_eq!(
            q.runs().await,
            [
                "deploy@c1 push superseded",
                "publish@c1 push queued",
                "schedule.nightly@c1 schedule queued",
                "deploy@c3 push queued",
                "publish@c3 push queued",
                "publish@c2 push queued",
            ]
        );
    }

    #[tokio::test]
    async fn effects_wait_for_the_builds_of_all_systems() {
        let q = Queue::new("alice/systems").await;
        let outputs = [output("deploy", serde_json::json!({ "trigger": "push" }))];
        let x86 = q.build("trunk", "7", None).await;
        let arm = q.build("trunk", "7:aarch64-linux", None).await;
        assert_eq!(q.enqueue(x86, "c7", &outputs).await, 0);
        assert_eq!(q.enqueue(arm, "c7", &outputs).await, 1);
        // Another bookmark deploys only when it is a deploy bookmark.
        let other = q
            .build("deploy", "8:staging:x86_64-linux", Some("staging"))
            .await;
        assert_eq!(q.enqueue(other, "c8", &outputs).await, 0);
    }

    #[tokio::test]
    async fn old_closures_go_first_and_those_still_needed_never() {
        let q = Queue::new("alice/closures").await;
        let state = &q.f.state;
        let db = &state.db;
        let root = ProjectFiles::EffectClosures.dir(&state.data_dir, &q.project);
        let stage = |commit: &str, age: u64| {
            let dir = root.join(commit);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("a.tar"), [0; 100]).unwrap();
            let time = std::time::SystemTime::now() - Duration::from_secs(age);
            std::fs::File::open(&dir)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        let status = async |id: i64, status: &str| {
            let sql = "UPDATE sandbox_jobs SET status = ? WHERE id = ?";
            execute(db, sql, [status.into(), id.into()]).await;
        };
        // An effect that waits, trunk's last passing build, its newest one, and nothing else.
        for (kind, key, ended) in [
            ("effect", "1", "queued"),
            ("effect", "2", "passed"),
            ("trunk", "3", "passed"),
            ("trunk", "4", "passed"),
            ("trunk", "5", "failed"),
        ] {
            let id = q.build(kind, key, Some("main")).await;
            status(id, ended).await;
            stage(&format!("c{key}"), 1000 - key.parse::<u64>().unwrap());
        }
        stage("new", 0);
        let left = || {
            let mut left: Vec<String> = std::fs::read_dir(&root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            left.sort_unstable();
            left
        };
        prune_closures(state, &q.project, "new", 500).await.unwrap();
        // The oldest that nothing needs is the finished effect's.
        assert_eq!(left(), ["c1", "c3", "c4", "c5", "new"]);
        prune_closures(state, &q.project, "new", 0).await.unwrap();
        assert_eq!(left(), ["c1", "c4", "c5", "new"]);
        // The builds of several systems end at the same time.
        for age in 0..300 {
            stage(&format!("old-{age}"), 2000 + age);
        }
        let prune = || prune_closures(state, &q.project, "new", 0);
        let pruned = tokio::join!(prune(), prune(), prune());
        pruned.0.and(pruned.1).and(pruned.2).unwrap();
        assert_eq!(left(), ["c1", "c4", "c5", "new"]);
    }

    /// Else it would deploy a second time, or something older than what is there.
    #[tokio::test]
    async fn a_restored_server_runs_no_effect_from_before() {
        let q = Queue::new("alice/restored").await;
        let db = &q.f.state.db;
        let trigger = |kind: &str| serde_json::json!({ "trigger": kind });
        let outputs = [output("deploy", trigger("push"))];
        let first = q.build("trunk", "1", None).await;
        assert_eq!(q.enqueue(first, "a", &outputs).await, 1);
        // One runs, one waits, and the build of a third one isn't over.
        let runs = claim(db).await.unwrap().unwrap();
        let given = "UPDATE sandbox_jobs SET effect_secrets = ?, log = 'before' WHERE id = ?";
        let secret = serde_json::json!([[ProjectSecretId::new().as_str(), "API"]]).to_string();
        execute(db, given, [secret.into(), runs.id.into()]).await;
        let second = q.build("trunk", "2", None).await;
        assert_eq!(q.enqueue(second, "b", &outputs).await, 1);
        let third = q.build("trunk", "3", None).await;
        let operations = "INSERT INTO shelter_operations (project_id, seq, operation)
                          SELECT project_id, value, operation FROM shelter_operations, json_each('[1, 2, 3]')";
        execute(db, operations, []).await;
        let nightly = "INSERT INTO ci_schedules
                           (project_id, kind, target_name, when_json, next_run_at, created_at, updated_at)
                       VALUES (?1, 'hercules_effect', 'nightly', '{}', 1000, 0, 0),
                              (?1, 'reproducibility', '', '{}', 1000, 0, 0)";
        execute(db, nightly, [q.project.as_str().into()]).await;

        let q = Queue {
            f: crate::tests::restore::restored(&q.f).await,
            project: q.project.clone(),
        };
        let db = &q.f.state.db;
        let ended = ["deploy@a push error", "deploy@b push error"];
        assert_eq!(q.runs().await, ended);
        let logs: Vec<String> = column(
            db,
            "SELECT log FROM sandbox_jobs WHERE kind = 'effect' ORDER BY id",
            [],
        )
        .await
        .unwrap();
        assert_eq!(logs, [format!("before\n{RESTORED}"), RESTORED.to_owned()]);
        let used = "SELECT count(*) FROM secret_audit_events";
        let used: Option<i64> = scalar(db, used, []).await.unwrap();
        assert_eq!(used, Some(1));
        let schedules: Vec<String> = column(
            db,
            "SELECT kind || coalesce(last_status, '') || (next_run_at > 1000) FROM ci_schedules ORDER BY id",
            [],
        )
        .await
        .unwrap();
        assert_eq!(schedules, ["hercules_effectrestored1", "reproducibility0"]);
        // The build runs again, and passes.
        let status = "SELECT status FROM sandbox_jobs WHERE id = ?";
        let status: Option<String> = scalar(db, status, [third.into()]).await.unwrap();
        assert_eq!(status.as_deref(), Some("queued"));
        assert_eq!(q.enqueue(third, "c", &outputs).await, 0);
        assert_eq!(q.runs().await.last().unwrap(), "deploy@c push error");
        assert!(claim(db).await.unwrap().is_none());

        // Whoever looked at it runs it by hand. New pushes deploy as always.
        let ended = "SELECT max(id) FROM sandbox_jobs WHERE kind = 'effect'";
        let ended: Option<i64> = scalar(db, ended, []).await.unwrap();
        run_again(&q.f.state, &q.project, ended.unwrap(), "retry", &["error"])
            .await
            .unwrap();
        let next = q.build("trunk", "4", None).await;
        assert_eq!(q.enqueue(next, "d", &outputs).await, 1);
        let runs = q.runs().await;
        assert_eq!(runs[3..], ["deploy@c retry queued", "deploy@d push queued"]);
    }

    #[tokio::test]
    async fn a_bookmark_has_one_running_effect() {
        let q = Queue::new("alice/claims").await;
        for (name, bookmark) in [("a", "main"), ("b", "main"), ("c", "staging")] {
            let job = NewJob {
                project: &q.project,
                key: name.into(),
                commit: "c",
                system: local_system(),
                bookmark,
                name,
                trigger: "push",
                no_supersede: false,
                trunk_seq: Some(1),
                hosts: None,
                timeout_secs: None,
                derivation: None,
            };
            insert(&q.f.state.db, job).await.unwrap().unwrap();
        }
        let mut claimed = Vec::new();
        while let Some(job) = claim(&q.f.state.db).await.unwrap() {
            claimed.push(job.effect_name.unwrap());
        }
        assert_eq!(claimed, ["a", "c"]);
    }

    #[tokio::test]
    async fn the_newest_push_is_deployed_last_without_supersede() {
        let q = Queue::new("alice/kept").await;
        let meta = serde_json::json!({ "trigger": "push", "no_supersede": true });
        let outputs = [output("deploy", meta)];
        // The first one waits behind nothing, and the last push finds its own waiting last.
        for (key, commit, queued) in [
            ("1", "x", 1),
            ("2", "x", 0),
            ("3", "y", 1),
            ("4", "x", 1),
            ("5", "x", 0),
        ] {
            let build = q.build("trunk", key, None).await;
            assert_eq!(
                q.enqueue(build, commit, &outputs).await,
                queued,
                "push {key}"
            );
        }
        assert_eq!(
            q.runs().await,
            [
                "deploy@x push queued",
                "deploy@y push queued",
                "deploy@x push queued"
            ]
        );
    }

    #[tokio::test]
    async fn builds_count_for_the_bookmark_that_they_were_pushed_to() {
        let q = Queue::new("alice/renamed").await;
        let db = &q.f.state.db;
        deploy_staging(&q.f.state, &q.project).await;
        let outputs = [output("deploy", serde_json::json!({ "trigger": "push" }))];
        let staging = q.build("deploy", "3:staging:x86_64-linux", Some("staging"));
        assert_eq!(q.enqueue(staging.await, "c3", &outputs).await, 1);
        // Two pushes to `main`, and then `staging` becomes the default bookmark.
        for seq in [5, 6] {
            ci_automation::queue_trunk(db, &q.project, seq, "main", None, "c5", true)
                .await
                .unwrap();
        }
        let builds = "SELECT id FROM sandbox_jobs WHERE kind = 'trunk' ORDER BY id";
        let builds: Vec<i64> = column(db, builds, []).await.unwrap();
        assert_eq!(q.enqueue(builds[0], "c5", &outputs).await, 1);
        let default = "UPDATE projects SET default_bookmark = 'staging'";
        db.execute_unprepared(default).await.unwrap();
        let staging =
            |runs: Vec<String>| runs.into_iter().filter(|run| run.contains("@c3")).collect();
        supersede_replaced(db, &q.project).await.unwrap();
        let runs: Vec<String> = staging(q.runs().await);
        assert_eq!(runs, ["deploy@c3 push queued"]);
        // The effect of the other build is that of `main`, too.
        let when = serde_json::json!({ "trigger": "schedule", "when": { "hour": [3] } });
        let [deploy] = outputs;
        q.enqueue(builds[1], "c6", &[deploy, output("nightly", when)])
            .await;
        let runs: Vec<String> = staging(q.runs().await);
        assert_eq!(runs, ["deploy@c3 push queued"]);
        let of = "SELECT bookmark FROM sandbox_jobs WHERE kind = 'effect' AND commit_id = 'c6'";
        let of: Vec<String> = column(db, of, []).await.unwrap();
        assert_eq!(of, ["main"]);
        // Only the default bookmark has schedules.
        let schedules: Vec<String> = column(db, "SELECT target_name FROM ci_schedules", [])
            .await
            .unwrap();
        assert!(schedules.is_empty());
    }

    #[tokio::test]
    async fn each_bookmark_of_a_commit_keeps_its_own_effect() {
        let q = Queue::new("alice/targets").await;
        let state = &q.f.state;
        deploy_staging(state, &q.project).await;
        let commit = "ab".repeat(20);
        let effect = |hash: &str| FlakeOutput {
            derivation: Some(format!("/nix/store/{}-deploy.drv", hash.repeat(32))),
            ..output("deploy", serde_json::json!({ "trigger": "push" }))
        };
        // `staging` first, then `main` moves to the same commit and evaluates to another target.
        for (kind, key, bookmark, hash) in [
            ("deploy", "1:staging:x86_64-linux", "staging", "1"),
            ("trunk", "2", "main", "2"),
        ] {
            let outputs = [effect(hash)];
            let tar = state.data_dir.join("effect.tar");
            std::fs::write(&tar, bookmark).unwrap();
            let derivation = outputs[0].derivation.as_deref().unwrap();
            stage_effect_closure(state, &q.project, &commit, derivation, &tar)
                .await
                .unwrap();
            let build = q
                .build(kind, key, (kind == "deploy").then_some(bookmark))
                .await;
            assert_eq!(q.enqueue(build, &commit, &outputs).await, 1);
        }
        let runs = list_effects_for_project(&state.db, &q.project, true, None, None, 100);
        let run = runs
            .await
            .unwrap()
            .into_iter()
            .find(|run| run.bookmark.as_deref() == Some("staging"));
        let run = run.unwrap().id;
        state
            .db
            .execute_unprepared("UPDATE sandbox_jobs SET status = 'failed' WHERE kind = 'effect'")
            .await
            .unwrap();
        let again = run_again(state, &q.project, run, "retry", &["failed"])
            .await
            .unwrap();
        for id in [run, again.id] {
            let job = Job::find(&state.db, id).await.unwrap();
            let file = closure_of(state, &job).await.unwrap().unwrap();
            assert_eq!(std::fs::read_to_string(file).unwrap(), "staging");
        }
    }

    #[tokio::test]
    async fn a_build_without_a_runner_holds_no_effects_up() {
        let q = Queue::new("alice/gone").await;
        let db = &q.f.state.db;
        let outputs = [output("deploy", serde_json::json!({ "trigger": "push" }))];
        let user = q.f.dave.user.id.as_str();
        let systems = ["aarch64-linux".to_owned()];
        let runner = ci_runners::create_runner(db, None, "arm", &systems, &[], 1, user)
            .await
            .unwrap();
        let (x86, arm) = (
            q.build("trunk", "7", None).await,
            q.build("trunk", "7:aarch64-linux", None).await,
        );
        let manifest = serde_json::json!({ "outputs": outputs }).to_string();
        for (id, status, system, manifest) in [
            (x86, "running", "x86_64-linux", Some(manifest)),
            (arm, "queued", "aarch64-linux", None),
        ] {
            execute(
                db,
                "UPDATE sandbox_jobs SET status = ?, target_system = ?, manifest = ? WHERE id = ?",
                [status.into(), system.into(), manifest.into(), id.into()],
            )
            .await;
        }
        assert_eq!(q.enqueue(x86, "c7", &outputs).await, 0);
        release_waiting_pushes(&q.f.state).await.unwrap();
        assert!(q.runs().await.is_empty(), "the runner may still take it");

        ci_runners::delete_runner(db, &runner.runner.id, None)
            .await
            .unwrap();
        for _ in 0..2 {
            release_waiting_pushes(&q.f.state).await.unwrap();
            assert_eq!(q.runs().await, ["deploy@c7 push queued"]);
        }
    }

    /// A runner that comes back brings its builds back into the group of their push.
    #[tokio::test]
    async fn a_failed_build_holds_a_push_back_also_after_a_gap_without_a_runner() {
        let q = Queue::new("alice/back").await;
        let db = &q.f.state.db;
        let outputs = [output("deploy", serde_json::json!({ "trigger": "push" }))];
        let (x86, arm) = (
            q.build("trunk", "7", None).await,
            q.build("trunk", "7:aarch64-linux", None).await,
        );
        let set = async |id: i64, status: &str, system: &str| {
            execute(
                db,
                "UPDATE sandbox_jobs SET status = ?, target_system = ? WHERE id = ?",
                [status.into(), system.into(), id.into()],
            )
            .await;
        };
        set(x86, "failed", "x86_64-linux").await;
        set(arm, "queued", "aarch64-linux").await;
        release_waiting_pushes(&q.f.state).await.unwrap();
        set(arm, "running", "aarch64-linux").await;
        assert_eq!(q.enqueue(arm, "c7", &outputs).await, 0);

        // The other way round: what waits for a paused runner is not left out.
        let (x86, arm) = (
            q.build("trunk", "8", None).await,
            q.build("trunk", "8:aarch64-linux", None).await,
        );
        set(x86, "running", "x86_64-linux").await;
        set(arm, "queued", "aarch64-linux").await;
        let user = q.f.dave.user.id.as_str();
        let systems = ["aarch64-linux".to_owned()];
        let runner = ci_runners::create_runner(db, None, "arm", &systems, &[], 1, user)
            .await
            .unwrap();
        ci_runners::set_runner_enabled(db, &runner.runner.id, None, false)
            .await
            .unwrap();
        assert_eq!(q.enqueue(x86, "c8", &outputs).await, 0);
        release_waiting_pushes(&q.f.state).await.unwrap();
        assert!(q.runs().await.is_empty());
    }

    /// Makes `staging` a deploy bookmark beside `main`.
    async fn deploy_staging(state: &AppState, project: &ProjectId) {
        execute(&state.db, "INSERT INTO project_deploy_settings
                         (project_id, deploy_bookmarks, ssh_principals, known_hosts, allowed_deploy_hosts,
                          effect_timeout_secs, dry_run_ssh_enabled, dry_run_ssh_principals, updated_at)
                     VALUES (?, '[\"main\",\"staging\"]', '[]', '', '[]', 600, 0, '[]', '2026-01-01 00:00:00+00:00')", [project.as_str().into()]).await;
    }

    #[tokio::test]
    async fn only_who_may_push_trunk_moves_a_deploy_bookmark_and_its_moves_deploy() {
        let f = ProjectFixture::new("alice/staging").await;
        let project = f.project().await;
        let id = rows::project_id(&project);
        let mut objects = Objects::new();
        let tree = objects.tree(&[("flake.nix", b"{ }")]);
        let first = objects.commit(1, &[], &tree, "first");
        let second = objects.commit(2, &[&first], &tree, "second");
        f.push_new(objects, &[("main", &first)]).await;
        // A reader may move `staging` as long as it deploys nothing. What was pushed then never does.
        let request =
            |old, new: &Bytes| push_request(Bytes::new(), vec![update("staging", old, Some(new))]);
        let before = f.push_as(&f.bob, request(None, &first)).await;
        assert!(before.accepted, "{before:?}");
        deploy_staging(&f.state, &id).await;
        let index = async || {
            f.configure(|row| row.proposals_op_seq = Set(0)).await;
            project.refresh().await.unwrap();
            indexer::index_project_with_automation(&f.state, &project, None, true)
                .await
                .unwrap();
            let queued = f.state.db.query_all_raw(statement(
                "SELECT commit_id, bookmark FROM sandbox_jobs WHERE kind = 'deploy'",
                [],
            ));
            let queued = queued.await.unwrap();
            let column = |row: &sea_orm::QueryResult, index| row.try_get_by_index(index).unwrap();
            let queued = queued.iter().map(|row| (column(row, 0), column(row, 1)));
            queued.collect::<Vec<(String, String)>>()
        };
        assert_eq!(index().await, []);

        let context = proposals::access::push_context(&f.state.db, &id, &f.bob.user)
            .await
            .unwrap();
        let refused = push::push(&project, request(Some(&first), &second), &context)
            .await
            .unwrap_err();
        assert_eq!(refused.code, "trunk_push_forbidden");
        assert!(refused.message.contains("staging"), "{}", refused.message);
        assert!(
            f.push_as(&f.alice, request(Some(&first), &second))
                .await
                .accepted
        );

        // The push was indexed as on a server without CI. Again, with it.
        assert_eq!(
            index().await,
            [(hex::encode(&second), "staging".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_commit_shows_the_last_run_of_each_of_its_effects() {
        let f = ProjectFixture::new("alice/badges").await;
        let project = rows::project_id(&*f.project().await);
        let runs = [
            ("a", "deploy", "failed"),
            ("a", "deploy", "passed"),
            ("a", "notify", "passed"),
            ("b", "deploy", "passed"),
            ("b", "notify", "timed_out"),
            ("c", "deploy", "failed"),
            ("c", "notify", "running"),
            ("d", "deploy", "superseded"),
            ("other", "deploy", "failed"),
        ];
        for (key, (commit, name, status)) in runs.into_iter().enumerate() {
            let insert = statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, bookmark, effect_name, status)
                 VALUES (?, 'effect', ?, ?, 'main', ?, ?)",
                [project.as_str().into(), key.to_string().into(), commit.into(), name.into(), status.into()],
            );
            f.state.db.execute_raw(insert).await.unwrap();
        }
        let commits = ["a", "b", "c", "d", "none"].map(str::to_owned);
        let mut shown = effects_of_commits(&f.state.db, &project, &commits)
            .await
            .unwrap();
        shown.sort_by(|a, b| a.commit_id.cmp(&b.commit_id));
        let shown: Vec<_> = shown
            .iter()
            .map(|e| (&*e.commit_id, &*e.status, e.effects))
            .collect();
        assert_eq!(
            shown,
            [
                ("a", "passed", 2),
                ("b", "failed", 2),
                ("c", "running", 2),
                ("d", "superseded", 1)
            ]
        );
    }
}
