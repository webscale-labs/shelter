//! The hosted sites of projects: which **environment** a host belongs to (production, or the preview of
//! one proposal), and which **deployment** it shows.
//!
//! `site_environments.active_id` alone says what is online. [`site_listener`] serves it.
//!
//! Production shows what trunk's jobs built, and a preview what the check of the head of its proposal
//! built. Such a job [plans](plan_build) the site as an output of its own, uploads that, and [`ingest`]
//! stores it as a `pending` deployment. [`settle`] puts it online in the transaction that ends the job, so a
//! site changes only with a job that passed. The numbers of the pushes say which of two production sites is
//! newer, whenever their jobs end, and only the head of a proposal gets a preview. [`site_previews`] says
//! which previews wait for a maintainer.
//!
//! [`site_listener`]: crate::server::site_listener

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use shelter_proto::runner::{SiteBuild, SiteExport};
use shelter_proto::toml_text;
use toml::{Table, Value};
use treat::assets::sqlx;
use treat::extract::Extract;
use treat::sqlite::WriteTx;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_automation::{Job, JobKind, PACKAGES, impact_manifest, local_system};
use crate::server::ci_cache::blocking;
use crate::server::ci_effects::newer_push;
use crate::server::ci_evaluations::{CHECKS_RUN, start_trunk_checks};
use crate::server::ci_manifest::Manifest;
use crate::server::ci_runners;
use crate::server::ci_shelter_pins::{OutputAudience, SOURCE_FETCH, require_ci_output};
use crate::server::db::write_txn;
use crate::server::entities::{project, user};
use crate::server::enums::ProjectVisibility;
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_store;
use crate::server::project::Project;
use crate::server::projects::{can_maintain, find_by_path, role_of};
use crate::server::query::{exists, scalar, statement};
use crate::server::repo::files::{EntryKind, PathRead, text};
use crate::server::repo::snapshot::Snapshot;
use crate::server::site_files::{Index, too_large};
use crate::server::site_previews::{self, ProposalSite, is_current, waits};
use crate::server::storage::now_millis;
use crate::server::text::{tail, truncated};
use crate::server::typeid::{self, ProjectId};

pub(crate) const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS site_environments (
         id INTEGER PRIMARY KEY AUTOINCREMENT,
         project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
         proposal_id TEXT UNIQUE REFERENCES proposals (id) ON DELETE CASCADE, -- NULL: production
         label TEXT NOT NULL UNIQUE,          -- first part of the host; the domain is configuration
         domain TEXT UNIQUE,                  -- custom, production only
         system TEXT NOT NULL,                -- whose job builds the site
         everyone INTEGER NOT NULL DEFAULT 0,
         open_inputs TEXT NOT NULL DEFAULT '[]', -- private inputs that a maintainer allowed for production
         active_id INTEGER REFERENCES site_deployments (id) ON DELETE SET NULL,
         hosted INTEGER NOT NULL DEFAULT 1,   -- whether this server hosts sites, set when it starts
         renew INTEGER NOT NULL DEFAULT 0,    -- the next site goes online even if it is unchanged
         rerun_job_id INTEGER,                -- the job that ran again as it passed without the site
         was_open INTEGER NOT NULL DEFAULT 0, -- everyone could open it once, so browsers may have a worker
         created_at INTEGER NOT NULL
     )",
    "CREATE UNIQUE INDEX IF NOT EXISTS site_production
         ON site_environments (project_id) WHERE proposal_id IS NULL",
    "CREATE INDEX IF NOT EXISTS site_environments_project ON site_environments (project_id)",
    "CREATE INDEX IF NOT EXISTS site_environments_active ON site_environments (active_id)",
    "CREATE TABLE IF NOT EXISTS site_deployments (
         id INTEGER PRIMARY KEY AUTOINCREMENT,
         environment_id INTEGER NOT NULL REFERENCES site_environments (id) ON DELETE CASCADE,
         job_id INTEGER NOT NULL,
         commit_id TEXT NOT NULL,
         store_path TEXT NOT NULL,
         nar_id TEXT,                         -- NULL if it failed
         spa INTEGER NOT NULL,
         private_inputs TEXT NOT NULL,        -- JSON: all pinned projects and `source_fetch`, for a preview without what a maintainer allowed
         state TEXT NOT NULL CHECK (state IN ('pending', 'waiting', 'ready', 'failed')),
         reason TEXT,                         -- why it waits or failed
         approved_by TEXT REFERENCES users (id) ON DELETE SET NULL,
         created_at INTEGER NOT NULL
     )",
    "CREATE INDEX IF NOT EXISTS site_deployments_environment ON site_deployments (environment_id)",
    "CREATE INDEX IF NOT EXISTS site_deployments_approved_by ON site_deployments (approved_by)",
    // Who pushed a commit to a bookmark or a proposal, by hand: see `site_previews::note_pushes`.
    "CREATE TABLE IF NOT EXISTS site_pushes (
         project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
         commit_id TEXT NOT NULL,
         user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
         PRIMARY KEY (project_id, commit_id, user_id)
     ) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS site_pushes_user ON site_pushes (user_id)",
];

/// Characters of the project's name in a [`label`].
const LABEL_NAME: usize = 40;

/// Random characters at the end of a [`label`], each of 5 bits.
const LABEL_ID: usize = 10;

/// A new label for the environment of the project `name`, or of its proposal `number`:
/// `<name>-<number>-<id>` or `<name>-<id>`. It has at most 62 characters, one less than DNS allows,
/// and no double hyphen, which names such as `xn--` give a meaning.
pub fn label(name: &str, number: Option<i32>) -> Result<String, getrandom::Error> {
    let mut label = String::with_capacity(63);
    for char in name.chars() {
        let char = char.to_ascii_lowercase();
        if char.is_ascii_alphanumeric() {
            label.push(char);
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
        if label.len() == LABEL_NAME {
            break;
        }
    }
    label.truncate(label.trim_end_matches('-').len());
    if label.is_empty() {
        label.push_str("site");
    }
    label.push('-');
    if let Some(number) = number {
        label.push_str(&format!("{number}-"));
    }
    let mut id = [0; LABEL_ID];
    getrandom::fill(&mut id)?;
    label.extend(id.map(|byte| char::from(typeid::ALPHABET[usize::from(byte & 31)])));
    Ok(label)
}

/// What a host names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Address<'a> {
    /// The label of a preview.
    Preview(&'a str),
    /// The label of a production site.
    Production(&'a str),
    /// Any other host, which may be the custom domain of a production site.
    Custom(&'a str),
}

/// An environment, as a request to its host sees it.
#[derive(Debug)]
pub struct Site {
    pub environment: i64,
    pub project: ProjectId,
    pub preview: bool,
    /// Whether everyone may open it, also without an account.
    pub everyone: bool,
    /// Whether everyone could open the production site at some time ([`opened`]).
    pub was_open: bool,
    pub shown: Shown,
    pub content: Content,
}

/// What decides who may see the files of a deployment.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    pub commit: Option<String>,
    /// `site_deployments.private_inputs`.
    inputs: Option<String>,
}

/// An SQL condition: everyone could open the environment `e` of the project `p`, if there were no private
/// inputs.
pub(super) const OPEN: &str = "(p.visibility = 'public' OR (e.proposal_id IS NULL AND e.everyone))";

/// An SQL condition: `inputs`, an expression like `site_deployments.private_inputs`, has one that not
/// everyone may read now, and that no maintainer allowed for the environment `e`.
pub(crate) fn closed_input(inputs: &str) -> String {
    let public = access::readable_sql("input_p", "NULL");
    format!(
        "EXISTS (SELECT 1 FROM json_each({inputs}) i
             WHERE NOT EXISTS (SELECT 1 FROM projects input_p WHERE input_p.id = i.value AND {public})
             AND NOT EXISTS (SELECT 1 FROM json_each(e.open_inputs) o WHERE o.value = i.value))"
    )
}

/// An SQL condition: everyone may open the environment `e` of the project `p`, but for one of `inputs`.
pub(super) fn closes(inputs: &str) -> String {
    format!("({OPEN} AND {})", closed_input(inputs))
}

/// Notes that everyone may open the production site `environment`, before it answers.
pub async fn opened(db: &DatabaseConnection, environment: i64) -> Result<(), DbErr> {
    let note = "UPDATE site_environments SET was_open = 1 WHERE id = ?";
    db.execute_raw(statement(note, [environment.into()]))
        .await?;
    Ok(())
}

#[derive(Debug)]
pub enum Content {
    /// No deployment is online yet.
    Nothing,
    /// The proposal of the preview is closed or merged.
    Ended,
    /// The files in the NAR with this asset ID.
    Files { nar_id: String, spa: bool },
}

/// The site at `address`.
///
/// Everyone may open production if the project is public or its switch "Everyone" is on, and a preview
/// if the project is public. A private input closes both, unless a maintainer allowed it. A subproject
/// has no site, and a project without previews has no preview.
pub async fn find(db: &DatabaseConnection, address: Address<'_>) -> Result<Option<Site>, DbErr> {
    find_for(db, address, None).await
}

/// [`find`] for someone who gets the files of `shown`, which may be online no longer, or even gone.
pub async fn find_for(
    db: &DatabaseConnection,
    address: Address<'_>,
    shown: Option<&Shown>,
) -> Result<Option<Site>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        project_id: ProjectId,
        preview: bool,
        everyone: bool,
        ended: bool,
        was_open: bool,
        commit_id: Option<String>,
        private_inputs: Option<String>,
        nar_id: Option<String>,
        spa: Option<bool>,
    }
    let (at, value) = match address {
        Address::Preview(label) => ("e.label = ?1 AND e.proposal_id IS NOT NULL", label),
        Address::Production(label) => ("e.label = ?1 AND e.proposal_id IS NULL", label),
        Address::Custom(domain) => ("e.domain = ?1 AND e.proposal_id IS NULL", domain),
    };
    let inputs = shown.and_then(|shown| shown.inputs.as_deref());
    let closed = closed_input("coalesce(?2, d.private_inputs)");
    let sql = format!(
        "SELECT e.id, e.project_id, e.proposal_id IS NOT NULL AS preview, e.was_open,
             d.commit_id, d.private_inputs, d.nar_id, d.spa,
             coalesce(q.state NOT IN ('draft', 'open'), 0) AS ended,
             {OPEN} AND NOT {closed} AS everyone
         FROM site_environments e
         JOIN projects p ON p.id = e.project_id AND p.parent_id IS NULL
         LEFT JOIN proposals q ON q.id = e.proposal_id
         LEFT JOIN site_deployments d
             ON d.id = e.active_id AND d.environment_id = e.id AND d.state = 'ready'
         WHERE {at} AND (e.proposal_id IS NULL OR p.site_previews)"
    );
    let row = Row::find_by_statement(statement(sql, [value.into(), inputs.into()]));
    Ok(row.one(db).await?.map(|row| Site {
        environment: row.id,
        project: row.project_id,
        preview: row.preview,
        everyone: row.everyone,
        was_open: row.was_open,
        shown: shown.cloned().unwrap_or(Shown {
            commit: row.commit_id,
            inputs: row.private_inputs,
        }),
        content: match (row.ended, row.nar_id, row.spa) {
            (true, ..) => Content::Ended,
            (false, Some(nar_id), Some(spa)) => Content::Files { nar_id, spa },
            _ => Content::Nothing,
        },
    }))
}

/// What the repository says about its site.
const CONFIG: &str = "shelter.toml";

/// The bytes of [`CONFIG`]: 64 KiB.
const MAX_CONFIG_BYTES: usize = 64 << 10;

/// The bytes of why a deployment failed.
const MAX_REASON_BYTES: usize = 2 << 10;

/// The deployments that production keeps, with the one that is online.
const MAX_PRODUCTION_DEPLOYMENTS: i64 = 10;

/// Why the site of a job failed that [`Storage::trim_sites`] had to remove.
///
/// [`Storage::trim_sites`]: crate::server::storage::Storage::trim_sites
pub(super) const NO_ROOM: &str = "The project's sites have no room for this one.";

/// The `store_path` of a pending deployment that says that the proposal doesn't change the site.
const AS_TRUNK: &str = "trunk";

/// The contents of [`CONFIG`].
#[derive(Debug, PartialEq, Eq)]
struct Config {
    /// The attribute below `packages.<system>`.
    package: String,
    spa: bool,
}

impl Config {
    /// The error says to people what is wrong.
    fn parse(toml: &str) -> Result<Self, String> {
        let table = toml_text::parse(toml).map_err(|error| format!("`{CONFIG}` {error}."))?;
        let unknown = |key: &str| format!("`{CONFIG}`: unknown key `{key}`.");
        let wrong = |key: &str, kind: &str| format!("`{CONFIG}`: `{key}` must be {kind}.");
        let mut config = Self {
            package: "site".to_owned(),
            spa: false,
        };
        let mut site = Table::new();
        for (key, value) in table {
            match (key.as_str(), value) {
                ("site", Value::Table(table)) => site = table,
                ("site", _) => return Err(wrong("site", "a table")),
                (key, _) => return Err(unknown(key)),
            }
        }
        for (key, value) in site {
            match (key.as_str(), value) {
                ("package", Value::String(package)) => config.package = package,
                ("package", _) => return Err(wrong("site.package", "a string")),
                ("spa", Value::Boolean(spa)) => config.spa = spa,
                ("spa", _) => return Err(wrong("site.spa", "true or false")),
                (key, _) => return Err(unknown(&format!("site.{key}"))),
            }
        }
        Ok(config)
    }

    /// That of `commit`. The outer error is one of this server.
    async fn of_commit(snapshot: &Snapshot, commit: &str) -> ApiResult<Result<Self, String>> {
        let id = CommitId::try_from_hex(commit)
            .ok_or_else(|| ApiError::internal(format!("bad commit ID {commit}")))?;
        let path = RepoPathBuf::from_internal_string(CONFIG).map_err(ApiError::internal)?;
        let read = snapshot.read_path(&id, &path, Some(MAX_CONFIG_BYTES));
        Ok(match read.await? {
            PathRead::Missing => Self::parse(""),
            PathRead::File(file) if file.kind == EntryKind::File && !file.truncated => {
                match text(&file.bytes) {
                    Some(toml) => Self::parse(toml),
                    None => Err(format!("`{CONFIG}` is not a text file.")),
                }
            }
            _ => Err(format!(
                "`{CONFIG}` is not a regular file of at most {} KiB.",
                MAX_CONFIG_BYTES >> 10
            )),
        })
    }
}

/// The site of a commit.
struct Wanted {
    package: String,
    spa: bool,
    build: SiteBuild,
    /// `None` if Nix doesn't know it before the build.
    store_path: Option<String>,
}

/// Stores whether this server hosts sites. Without that, no job builds one, and any runner may take those of
/// trunk.
pub async fn set_hosted(db: &DatabaseConnection, hosted: bool) -> Result<(), DbErr> {
    let sql = "UPDATE site_environments SET hosted = ?";
    db.execute_raw(statement(sql, [hosted.into()])).await?;
    Ok(())
}

/// Where a job deploys.
enum Target {
    /// Production, with the ID of its environment.
    Production(i64),
    /// The preview of its proposal, with the ID of its environment if there is one already.
    Preview(Option<i64>),
}

impl Target {
    /// That of `job`, if it builds a site.
    async fn of(state: &AppState, job: &Job) -> Result<Option<Self>, DbErr> {
        if state.hosting.is_none() {
            return Ok(None);
        }
        match job.kind {
            JobKind::Trunk => {
                let sql = "SELECT id FROM site_environments
                           WHERE project_id = ? AND proposal_id IS NULL AND system = ?";
                let of = [
                    job.project_id.as_str().into(),
                    job.target_system.as_str().into(),
                ];
                Ok(scalar(&state.db, sql, of).await?.map(Self::Production))
            }
            JobKind::Proposal => {
                let sql = format!(
                    "SELECT (SELECT id FROM site_environments WHERE proposal_id = ?2) WHERE {}",
                    is_current("?1", "1")
                );
                let of = [job.id.into(), job.proposal_id.as_deref().into()];
                Ok(scalar(&state.db, sql, of).await?.map(Self::Preview))
            }
            _ => Ok(None),
        }
    }

    fn environment(&self) -> Option<i64> {
        match self {
            Self::Production(id) => Some(*id),
            Self::Preview(id) => *id,
        }
    }

    /// What `job`, whose commit evaluated to `manifest`, is to deploy here.
    async fn wanted(
        &self,
        state: &AppState,
        project: &Project,
        job: &Job,
        manifest: &Manifest,
    ) -> ApiResult<Result<Wanted, String>> {
        let whose = match self {
            Self::Production(_) => "Trunk",
            Self::Preview(_) => THE_PROPOSAL,
        };
        wanted(state, project, job, (&job.commit_id, manifest), whose).await
    }
}

const THE_PROPOSAL: &str = "The proposal";

/// The site of a commit that evaluated to the manifest, on the system of `job`. The inner error says to people
/// why there is none. `whose` commit it is, that begins with.
async fn wanted(
    state: &AppState,
    project: &Project,
    job: &Job,
    (commit, manifest): (&str, &Manifest),
    whose: &str,
) -> ApiResult<Result<Wanted, String>> {
    let snapshot = state.registry.snapshot_by_id(project.id).await?;
    let config = match Config::of_commit(&snapshot, commit).await? {
        Ok(config) => config,
        Err(reason) => return Ok(Err(reason)),
    };
    let package = manifest.outputs.iter().find(|output| {
        output.kind == PACKAGES
            && output.name == config.package
            && output.system.as_deref() == Some(&*job.target_system)
    });
    let Some(derivation) = package.and_then(|package| package.derivation.as_deref()) else {
        let missing = format!("{whose} has no package `{}`.", config.package);
        return Ok(Err(missing));
    };
    let (output, store_path) = (manifest.main_output_name(derivation)).unwrap_or(("out", None));
    Ok(Ok(Wanted {
        package: config.package,
        spa: config.spa,
        build: SiteBuild {
            derivation: derivation.to_owned(),
            output: output.to_owned(),
        },
        store_path: store_path.map(str::to_owned),
    }))
}

/// Whether the proposal of `job` leaves the site as `base` has it, the commit of trunk that it branched off
/// with its evaluation. `new` is the site of the proposal.
async fn is_as_trunk(
    state: &AppState,
    project: &Project,
    job: &Job,
    base: Option<&(String, Manifest)>,
    new: &Result<Wanted, String>,
) -> ApiResult<bool> {
    let Some((commit, manifest)) = base else {
        return Ok(false);
    };
    let old = wanted(state, project, job, (commit, manifest), THE_PROPOSAL).await?;
    Ok(match (&old, new) {
        (Ok(old), Ok(new)) => {
            let same_path = old.store_path.is_some() && old.store_path == new.store_path;
            old.spa == new.spa && (same_path || old.build == new.build)
        }
        (Err(old), Err(new)) => old == new,
        _ => false,
    })
}

/// The SQL expression of the ID of the last deployment of the environment `e` that was ready to go online.
/// [`settle`] gives each a new ID, so that is the one it came to last.
const NEWEST: &str = "(SELECT max(r.id) FROM site_deployments r
    WHERE r.environment_id = e.id AND r.state = 'ready')";

/// The condition that the trunk job whose ID is the SQL expression `job` is for the default bookmark, and no
/// newer push has passed. `also` is another one, about its row `e`.
fn is_newest(job: &str, also: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM sandbox_jobs e
                 JOIN projects p ON p.id = e.project_id AND p.default_bookmark = e.bookmark
                 WHERE e.id = {job} AND NOT {} AND {also})",
        newer_push(true)
    )
}

/// Whether the newest site of `target` is `wanted`, and enough. One that its inputs close is not, as they may
/// be gone.
async fn is_unchanged(
    db: &DatabaseConnection,
    target: &Target,
    wanted: &Wanted,
) -> Result<bool, DbErr> {
    let (Some(environment), Some(store_path)) = (target.environment(), &wanted.store_path) else {
        return Ok(false);
    };
    let sql = format!(
        "SELECT 1 FROM site_environments e JOIN site_deployments d ON d.id = {NEWEST}
             JOIN projects p ON p.id = e.project_id
         WHERE e.id = ? AND NOT e.renew AND d.store_path = ? AND d.spa = ? AND NOT {}",
        closes("d.private_inputs")
    );
    let same = [
        environment.into(),
        store_path.as_str().into(),
        wanted.spa.into(),
    ];
    exists(db, sql, same).await
}

/// The site that `job` uploads, if it is one that isn't deployed yet. `base` is what [`impact_manifest`] gives
/// for the check of a proposal.
pub(super) async fn plan_build(
    state: &AppState,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    base: Option<&(String, Manifest)>,
) -> ApiResult<Option<SiteBuild>> {
    let Some(target) = Target::of(state, job).await? else {
        return Ok(None);
    };
    let wanted = target.wanted(state, project, job, manifest).await?;
    if let Target::Preview(_) = target {
        let as_trunk = is_as_trunk(state, project, job, base, &wanted).await?;
        // For `ingest`: until then, trunk may move, or its evaluation may be gone. Without trunk's
        // evaluation, nothing is decided yet.
        let keep = "UPDATE sandbox_jobs SET site_as_trunk = ? WHERE id = ?";
        let of = [base.map(|_| as_trunk).into(), job.id.into()];
        state.db.execute_raw(statement(keep, of)).await?;
        if as_trunk {
            return Ok(None);
        }
    }
    // Without a site, `ingest` says why.
    let Ok(wanted) = wanted else {
        return Ok(None);
    };
    let unchanged = is_unchanged(&state.db, &target, &wanted).await?;
    Ok((!unchanged).then_some(wanted.build))
}

/// A row of `site_deployments` to add for a job that hasn't ended.
struct Pending<'a> {
    target: &'a Target,
    job: &'a Job,
    /// Or [`AS_TRUNK`].
    store_path: &'a str,
    /// `None` if it failed, or if the job says that the site is unchanged.
    nar_id: Option<&'a str>,
    spa: bool,
    private_inputs: &'a [String],
    /// Why it failed.
    reason: Option<&'a str>,
}

impl Pending<'_> {
    /// The ID of its environment. A preview gets one with its first deployment.
    async fn environment(&self, tx: &mut WriteTx) -> ApiResult<Option<i64>> {
        if let Target::Production(id) = self.target {
            return Ok(Some(*id));
        }
        let job = self.job;
        let name: Option<String> = sqlx::query_scalar("SELECT name FROM projects WHERE id = ?")
            .bind(job.project_id.as_str())
            .fetch_optional(&mut **tx)
            .await?;
        let label = label(&name.unwrap_or_default(), job.proposal_number);
        let sql = format!(
            "INSERT INTO site_environments (project_id, proposal_id, label, system, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5 WHERE {}
             ON CONFLICT (proposal_id) DO UPDATE SET system = excluded.system RETURNING id",
            is_current("?6", "1")
        );
        let id = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(job.project_id.as_str())
            .bind(&job.proposal_id)
            .bind(label.map_err(ApiError::internal)?)
            .bind(&job.target_system)
            .bind(now_millis())
            .bind(job.id);
        Ok(id.fetch_optional(&mut **tx).await?)
    }

    /// Adds it in place of what an earlier attempt of the job left. If there is no room for its NAR, it
    /// becomes one that failed. Adds nothing if a newer push has passed, if a proposal has another head, or
    /// if the job isn't this attempt's any more.
    async fn add(self, state: &AppState, tx: &mut WriteTx) -> ApiResult<()> {
        let Some(environment) = self.environment(tx).await? else {
            // The NAR that came with it.
            return trim(state, tx, &self.job.project_id).await;
        };
        let old = "DELETE FROM site_deployments
                   WHERE environment_id = ? AND job_id = ? AND state = 'pending'";
        sqlx::query(old)
            .bind(environment)
            .bind(self.job.id)
            .execute(&mut **tx)
            .await?;
        // Hosting may have been switched off.
        let holds = match self.target {
            Target::Production(_) => is_newest("?2", "e.status = 'running' AND e.attempt = ?10"),
            Target::Preview(_) => is_current("?2", "j.status = 'running' AND j.attempt = ?10"),
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id, spa,
                 private_inputs, state, reason, created_at)
             SELECT id, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9 FROM site_environments
             WHERE id = ?1 AND {holds}"
        )))
        .bind(environment)
        .bind(self.job.id)
        .bind(&self.job.commit_id)
        .bind(self.store_path)
        .bind(self.nar_id)
        .bind(self.spa)
        .bind(serde_json::json!(self.private_inputs).to_string())
        .bind(self.reason.map(|reason| truncated(reason.to_owned(), MAX_REASON_BYTES)))
        .bind(now_millis())
        .bind(self.job.attempt)
        .execute(&mut **tx)
        .await?;
        trim(state, tx, &self.job.project_id).await
    }
}

/// Notes for [`settle`] that the site of `job`, which has passed but not ended, failed for `reason`.
pub(super) async fn store_failure(state: &AppState, job: &Job, reason: &str) -> ApiResult<()> {
    let Some(target) = Target::of(state, job).await? else {
        return Ok(());
    };
    let pending = Pending {
        target: &target,
        job,
        store_path: "",
        nar_id: None,
        spa: false,
        private_inputs: &[],
        reason: Some(reason),
    };
    let mut tx = state.registry.storage().write_tx().await?;
    pending.add(state, &mut tx).await?;
    Ok(tx.commit().await?)
}

/// Stores the site of `job`, which has passed but not ended, for [`settle`]. `export` is what became of
/// [`plan_build`], and the file with the NAR. A site that is none doesn't fail the job.
pub(super) async fn ingest(
    state: &AppState,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    export: Option<&(SiteExport, PathBuf)>,
) -> ApiResult<()> {
    let Some(target) = Target::of(state, job).await? else {
        return Ok(());
    };
    let mut pending = Pending {
        target: &target,
        job,
        store_path: "",
        nar_id: None,
        spa: false,
        private_inputs: &[],
        reason: None,
    };
    let storage = state.registry.storage();
    let wanted = target.wanted(state, project, job, manifest).await?;
    if let Target::Preview(environment) = target {
        let planned = "SELECT site_as_trunk FROM sandbox_jobs WHERE id = ?";
        let planned: Option<Option<bool>> = scalar(&state.db, planned, [job.id.into()]).await?;
        let as_trunk = match planned.flatten() {
            Some(as_trunk) => as_trunk,
            // A commit without a flake has no plan, and previews may have been off at that time.
            None => {
                let base = impact_manifest(state, project, job).await;
                is_as_trunk(state, project, job, base.as_ref(), &wanted).await?
            }
        };
        if as_trunk {
            if environment.is_some() {
                pending.store_path = AS_TRUNK;
                let mut tx = storage.write_tx().await?;
                pending.add(state, &mut tx).await?;
                tx.commit().await?;
            }
            return Ok(());
        }
    }
    let wanted = match wanted {
        Ok(wanted) => wanted,
        Err(reason) => {
            pending.reason = Some(&reason);
            let mut tx = storage.write_tx().await?;
            pending.add(state, &mut tx).await?;
            return Ok(tx.commit().await?);
        }
    };
    pending.spa = wanted.spa;
    let (built, checked) = match export {
        // `settle` knows whether it is unchanged, or missing.
        None => (None, None),
        Some((SiteExport::TooLarge { bytes }, _)) => (None, Some(Err(too_large(*bytes)))),
        Some((SiteExport::Failed { error }, _)) => {
            (None, Some(Err(tail(error, MAX_REASON_BYTES).to_owned())))
        }
        Some((SiteExport::Sent { store_path }, file)) => {
            let read = read_site(file, &wanted, store_path).await;
            let read = read.map_err(|error| format!("{error:#}"));
            (Some(store_path), Some(read.map(|site| (site, file))))
        }
    };
    let store_path = wanted.store_path.or(built.cloned()).unwrap_or_default();
    pending.store_path = &store_path;
    match checked {
        Some(Ok(((size, index), file))) => {
            let audience = OutputAudience::of(state, &job.project_id, &job.commit_id).await?;
            let private = audience.private_inputs();
            let file = tokio::fs::File::open(file).await?;
            // Whatever is written until the commit has to go through `tx`.
            let (mut tx, nar_id) = storage.put_site(project.id, file, size, &index).await?;
            pending.nar_id = Some(&nar_id);
            pending.private_inputs = &private;
            pending.add(state, &mut tx).await?;
            tx.commit().await?;
        }
        failed => {
            let reason = failed.and_then(Result::err);
            pending.reason = reason.as_deref();
            let mut tx = storage.write_tx().await?;
            pending.add(state, &mut tx).await?;
            tx.commit().await?;
        }
    }
    Ok(())
}

/// The size and the files of the NAR in `file`, which a job sent as `store_path`. The error says to people why
/// it is no site.
async fn read_site(file: &Path, wanted: &Wanted, store_path: &str) -> anyhow::Result<(u64, Index)> {
    anyhow::ensure!(
        nix_store::is_store_path(store_path),
        "The runner sent no site."
    );
    let store_path = wanted.store_path.as_deref().unwrap_or(store_path);
    let (file, package) = (file.to_owned(), wanted.package.clone());
    let store_path = store_path.to_owned();
    blocking(move || {
        let file = std::fs::File::open(file).context("The runner sent no site.")?;
        let size = file.metadata()?.len();
        Ok((size, Index::read(file, size, &store_path, &package)?))
    })
    .await
}

/// Removes what no longer fits into the project's space, the least important first: sites that wait, or will
/// once their job ends, then the previews of proposals that are over, then old production sites, then the
/// previews built longest ago. And NARs that no deployment has.
pub(super) async fn trim(state: &AppState, tx: &mut WriteTx, project: &ProjectId) -> ApiResult<()> {
    let wanted = format!(
        "SELECT d.nar_id FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
             JOIN projects p ON p.id = e.project_id LEFT JOIN proposals q ON q.id = e.proposal_id
         WHERE e.project_id = ? AND d.nar_id IS NOT NULL
         ORDER BY CASE
             WHEN d.state = 'waiting' THEN 5
             WHEN e.proposal_id IS NULL THEN CASE
                 WHEN d.id IS e.active_id THEN 0 WHEN d.state = 'pending' THEN 1 ELSE 3 END
             WHEN q.state NOT IN ('draft', 'open') THEN 4
             WHEN d.state = 'pending' AND {} THEN 5
             ELSE 2 END, d.id DESC",
        waits()
    );
    let wanted: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(wanted))
        .bind(project.as_str())
        .fetch_all(&mut **tx)
        .await?;
    let wanted: Vec<&str> = wanted.iter().map(String::as_str).collect();
    let storage = state.registry.storage();
    let removed = storage
        .trim_sites(tx, project.storage_id(), &wanted)
        .await?;
    let removed: Vec<&String> = (removed.iter())
        .filter(|id| wanted.contains(&id.as_str()))
        .collect();
    if removed.is_empty() {
        return Ok(());
    }
    let removed = serde_json::json!(removed).to_string();
    sqlx::query(
        "UPDATE site_deployments SET nar_id = NULL, reason = ?3
         WHERE state = 'pending' AND nar_id IN (SELECT value FROM json_each(?2))
             AND environment_id IN (SELECT id FROM site_environments WHERE project_id = ?1)",
    )
    .bind(project.as_str())
    .bind(&removed)
    .bind(NO_ROOM)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "DELETE FROM site_deployments WHERE nar_id IN (SELECT value FROM json_each(?2))
             AND environment_id IN (SELECT id FROM site_environments WHERE project_id = ?1)",
    )
    .bind(project.as_str())
    .bind(&removed)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Deploys what [`ingest`] stored for `job`, a job of trunk or the check of a proposal, in the transaction that
/// ends it. `passed` says how.
///
/// Changes nothing if a newer push has passed, or for a bookmark that is no longer the default one, and for a
/// proposal if the commit is no longer its head. If a job passed without what its site needs, because hosting
/// was switched on or a site came online or went while it ran, it goes back to the queue once, with new tries.
pub(super) async fn settle(
    txn: &impl ConnectionTrait,
    job: &Job,
    passed: bool,
) -> Result<(), DbErr> {
    #[derive(FromQueryResult)]
    struct Environment {
        id: i64,
        newest: bool,
        /// The job ran again already. For a preview also another check of the same head: two would send each
        /// other back forever.
        reran: bool,
    }
    let preview = job.kind == JobKind::Proposal;
    let (newest, reran, of, key) = if preview {
        let (reran, key) = ("e.rerun_job_id IS NOT NULL", job.proposal_id.as_deref());
        (is_current("?3", "1"), reran, "e.proposal_id = ?2", key)
    } else {
        let (reran, key) = ("e.rerun_job_id IS ?3", Some(&*job.target_system));
        let of = "e.proposal_id IS NULL AND e.system = ?2";
        (is_newest("?3", "1"), reran, of, key)
    };
    let environment = Environment::find_by_statement(statement(
        format!(
            "SELECT e.id, {newest} AS newest, {reran} AS reran FROM site_environments e
             WHERE e.project_id = ?1 AND {of}"
        ),
        [job.project_id.as_str().into(), key.into(), job.id.into()],
    ));
    let Some(environment) = environment.one(txn).await? else {
        return Ok(());
    };
    let run = async |sql: &str, values: Vec<sea_orm::Value>| {
        txn.execute_raw(statement(sql, values)).await.map(drop)
    };
    let drop_own = "DELETE FROM site_deployments
                    WHERE environment_id = ? AND job_id = ? AND state = 'pending'";
    let own = || vec![environment.id.into(), job.id.into()];
    if !passed || !environment.newest {
        let unmark =
            "UPDATE site_environments SET rerun_job_id = NULL WHERE id = ? AND rerun_job_id = ?";
        run(unmark, own()).await?;
        return run(drop_own, own()).await;
    }

    #[derive(FromQueryResult)]
    struct Pending {
        id: i64,
        failed: bool,
        stored: bool,
        unchanged: bool,
        as_trunk: bool,
        waits: bool,
    }
    let pending = Pending::find_by_statement(statement(
        format!(
            "SELECT d.id, d.reason IS NOT NULL AS failed, d.nar_id IS NOT NULL AS stored,
                 NOT e.renew AND EXISTS (SELECT 1 FROM site_deployments n WHERE n.id = {NEWEST}
                     AND n.store_path = d.store_path AND n.spa = d.spa AND NOT {}) AS unchanged,
                 d.store_path = '{AS_TRUNK}' AND d.reason IS NULL AS as_trunk, {} AS waits
             FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
                 JOIN projects p ON p.id = e.project_id
             WHERE e.id = ? AND d.job_id = ? AND d.state = 'pending'",
            closes("n.private_inputs"),
            waits()
        ),
        own(),
    ));
    let pending = pending.one(txn).await?;
    let pending = pending.filter(|pending| {
        pending.failed || pending.stored || pending.unchanged || pending.as_trunk
    });
    let pending = match pending {
        Some(pending) => pending,
        None if environment.reran => {
            run(drop_own, own()).await?;
            let missing =
                "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, spa,
                               private_inputs, state, reason, created_at)
                           VALUES (?, ?, ?, '', 0, '[]', 'pending', ?, ?) RETURNING id";
            let values = [
                environment.id.into(),
                job.id.into(),
                job.commit_id.as_str().into(),
                "The checks passed without the site.".into(),
                now_millis().into(),
            ];
            let Some(id) = scalar(txn, missing, values).await? else {
                return Ok(());
            };
            Pending {
                id,
                failed: true,
                stored: false,
                unchanged: false,
                as_trunk: false,
                waits: false,
            }
        }
        None => {
            run(drop_own, own()).await?;
            let mark = "UPDATE site_environments SET rerun_job_id = ? WHERE id = ?";
            run(mark, vec![job.id.into(), environment.id.into()]).await?;
            let again = "UPDATE sandbox_jobs
                         SET status = 'queued', runner_id = NULL, lease_token_hash = NULL,
                             finished_at = NULL, earlier_attempts = attempt
                         WHERE id = ?";
            return run(again, vec![job.id.into()]).await;
        }
    };
    let ran = "UPDATE site_environments SET rerun_job_id = NULL WHERE id = ?";
    run(ran, vec![environment.id.into()]).await?;
    if pending.as_trunk {
        // Also what is online: the proposal had a site of its own before.
        let all = "DELETE FROM site_deployments
                   WHERE environment_id = ? AND (state <> 'pending' OR job_id = ?)";
        return run(all, own()).await;
    }
    let state = if pending.failed {
        "failed"
    } else if pending.waits {
        "waiting"
    } else {
        "ready"
    };
    let mut settled: Option<i64> = None;
    if pending.failed || !pending.unchanged {
        // Under a new ID, as jobs may end in another order than they stored their sites in.
        let insert = "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id,
                           spa, private_inputs, state, reason, approved_by, created_at)
                       SELECT d.environment_id, d.job_id, d.commit_id, d.store_path, d.nar_id, d.spa,
                           d.private_inputs, ?, d.reason,
                           (SELECT a.approved_by FROM site_deployments a
                            WHERE a.environment_id = d.environment_id AND a.commit_id = d.commit_id
                                AND a.approved_by IS NOT NULL LIMIT 1), ?
                       FROM site_deployments d WHERE d.id = ? RETURNING id";
        let values = [state.into(), now_millis().into(), pending.id.into()];
        settled = scalar(txn, insert, values).await?;
        if state == "ready" {
            let online = "UPDATE site_environments SET active_id = ?, renew = 0 WHERE id = ?";
            run(online, vec![settled.into(), environment.id.into()]).await?;
        }
    }
    // Those of other jobs that still run stay.
    run(
        "DELETE FROM site_deployments WHERE environment_id = ?1 AND id IS NOT ?2
           AND (state IN ('waiting', 'failed') OR (state = 'pending' AND job_id = ?3))",
        vec![environment.id.into(), settled.into(), job.id.into()],
    )
    .await?;
    run(
        "DELETE FROM site_deployments WHERE environment_id = ?1 AND state = 'ready' AND id NOT IN (
             SELECT id FROM site_deployments WHERE environment_id = ?1 AND state = 'ready'
             ORDER BY id DESC LIMIT ?2)
           AND id IS NOT (SELECT active_id FROM site_environments WHERE id = ?1)",
        vec![
            environment.id.into(),
            if preview {
                1
            } else {
                MAX_PRODUCTION_DEPLOYMENTS
            }
            .into(),
        ],
    )
    .await?;
    if preview {
        site_previews::limit(txn, &job.project_id, settled).await?;
    }
    Ok(())
}

/// After the end of `job`, one of trunk or the check of a proposal: removes the NARs of deployments that
/// [`settle`] removed, and lets open pages show the others.
pub(super) async fn finished(state: &AppState, job: &Job) -> ApiResult<()> {
    let sql = "SELECT 1 FROM site_environments WHERE project_id = ? AND proposal_id IS ?";
    let of = [
        job.project_id.as_str().into(),
        job.proposal_id.as_deref().into(),
    ];
    if exists(&state.db, sql, of).await? {
        changed(state, &job.project_id).await?;
    }
    Ok(())
}

/// After a change of the deployments of `project`: removes the NARs that none has any more, and lets open
/// pages show the others.
pub(super) async fn changed(state: &AppState, project: &ProjectId) -> ApiResult<()> {
    let tx = state.registry.storage().write_tx().await?;
    commit_change(state, tx, project).await
}

/// Like [`changed`], in the transaction of the change, which it commits.
pub(super) async fn commit_change(
    state: &AppState,
    mut tx: WriteTx,
    project: &ProjectId,
) -> ApiResult<()> {
    trim(state, &mut tx, project).await?;
    tx.commit().await?;
    let path = "SELECT path FROM projects WHERE id = ?";
    let path: Option<String> = scalar(&state.db, path, [project.as_str().into()]).await?;
    if let Some(path) = path {
        state.live.touch(&path).await;
    }
    Ok(())
}

#[treat::schema(rename_all = "snake_case")]
#[shelter_macros::stored_enum]
pub enum SiteDeploymentState {
    /// Needs a maintainer.
    Waiting,
    Ready,
    Failed,
}

#[treat::schema]
pub struct SiteDeployment {
    pub id: i64,
    pub commit_id: String,
    pub state: SiteDeploymentState,
    /// Whether it is online.
    pub active: bool,
    /// Why it failed, or why the viewer can't see that.
    pub reason: Option<String>,
    /// If it waits: the private inputs that keep it from everyone and that the viewer can read. See
    /// [`ClosingInputs`].
    pub private_inputs: Vec<String>,
    /// If it waits: whether there are others.
    pub hidden_inputs: bool,
    pub created_at: DateTime<Utc>,
}

#[treat::schema]
pub struct ProductionSite {
    /// At the custom domain, if there is one.
    pub url: String,
    /// Why no job can build it.
    pub problem: Option<String>,
    /// Newest first.
    pub deployments: Vec<SiteDeployment>,
}

#[treat::schema]
pub struct ProjectSites {
    /// `None` while production is off.
    pub production: Option<ProductionSite>,
    /// Of draft and open proposals, the newest first.
    pub previews: Vec<ProposalSite>,
    pub can_maintain: bool,
}

/// Where production of a project is.
struct Addresses {
    /// The URL below the hosting domain.
    own: String,
    custom_domain: Option<String>,
}

/// The addresses of production of `project`, if this server hosts it.
async fn addresses(state: &AppState, project: &ProjectId) -> Result<Option<Addresses>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        label: String,
        domain: Option<String>,
    }
    let Some(domains) = &state.hosting else {
        return Ok(None);
    };
    let sql =
        "SELECT label, domain FROM site_environments WHERE project_id = ? AND proposal_id IS NULL";
    let row = Row::find_by_statement(statement(sql, [project.as_str().into()]));
    Ok(row.one(&state.db).await?.map(|row| Addresses {
        own: domains.url(Address::Production(&row.label)),
        custom_domain: row.domain,
    }))
}

const NO_RUNNER: &str = "No runner of this project may deploy. Allow one to run effects, or add one for the \
                         project.";

/// Why no runner can build production of `project`, if it is on.
async fn problem(state: &AppState, project: &ProjectId) -> ApiResult<Option<&'static str>> {
    let systems = ci_runners::trusted_systems(&state.db, project, state.ci.is_some()).await?;
    let sql = "SELECT 1 FROM site_environments WHERE project_id = ? AND proposal_id IS NULL
                   AND system NOT IN (SELECT value FROM json_each(?))";
    let systems = serde_json::json!(systems).to_string();
    let lacks = exists(&state.db, sql, [project.as_str().into(), systems.into()]).await?;
    Ok(lacks.then_some(NO_RUNNER))
}

fn no_runner() -> ApiError {
    ApiError::bad_request("no_trusted_runner", NO_RUNNER)
}

/// The sites of `project`, which `viewer` may read.
pub(crate) async fn sites_of(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
) -> ApiResult<ProjectSites> {
    let db = &state.db;
    let mut sites = ProjectSites {
        production: None,
        previews: site_previews::all(state, viewer, project).await?,
        can_maintain: can_maintain(db, &project.id, viewer).await?,
    };
    let Some((domains, addresses)) =
        (state.hosting.as_ref()).zip(addresses(state, &project.id).await?)
    else {
        return Ok(sites);
    };
    let url = match &addresses.custom_domain {
        Some(domain) => domains.url(Address::Custom(domain)),
        None => addresses.own,
    };
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        commit_id: String,
        state: SiteDeploymentState,
        active: bool,
        reason: Option<String>,
        private_inputs: String,
        open_inputs: String,
        created_at: i64,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT d.id, d.commit_id, d.state, d.id IS e.active_id AS active, d.reason, d.private_inputs,
             e.open_inputs, d.created_at
         FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
         WHERE e.project_id = ? AND e.proposal_id IS NULL AND d.state <> 'pending' ORDER BY d.id DESC",
        [project.id.as_str().into()],
    ));
    let mut deployments = Vec::new();
    for row in rows.all(db).await? {
        let viewer = Some(viewer);
        let reason = reason_for(state, viewer, &project.id, &row.commit_id, row.reason).await?;
        let inputs = match row.state {
            SiteDeploymentState::Waiting => {
                let (inputs, open) = (&row.private_inputs, &row.open_inputs);
                ClosingInputs::of(db, viewer, &project.id, inputs, open).await?
            }
            _ => ClosingInputs::default(),
        };
        deployments.push(SiteDeployment {
            id: row.id,
            commit_id: row.commit_id,
            state: row.state,
            active: row.active,
            reason,
            private_inputs: inputs.named,
            hidden_inputs: inputs.hidden,
            created_at: DateTime::from_timestamp_millis(row.created_at)
                .ok_or_else(|| ApiError::internal("a deployment has a bad time"))?,
        });
    }
    sites.production = Some(ProductionSite {
        url,
        problem: problem(state, &project.id).await?.map(str::to_owned),
        deployments,
    });
    Ok(sites)
}

/// Why the deployment of `commit` failed, as `viewer` may see it. That can show what the build printed, so
/// visitors without an account don't learn it, as with the output of checks.
pub(super) async fn reason_for(
    state: &AppState,
    viewer: Option<&user::Model>,
    project: &ProjectId,
    commit: &str,
    reason: Option<String>,
) -> ApiResult<Option<String>> {
    let (Some(viewer), Some(reason)) = (viewer, reason) else {
        return Ok(None);
    };
    let audience = OutputAudience::of(state, project, commit).await?;
    let refusal = audience.refusal(&state.db, Some(&viewer.id));
    Ok(Some(refusal.await?.unwrap_or(reason)))
}

/// The inputs that keep a deployment from everyone, as [`closed_input`] finds them.
#[derive(Default)]
pub(super) struct ClosingInputs {
    /// As `site_deployments.private_inputs` has those that the viewer can read.
    pub(super) ids: Vec<String>,
    /// What people call `ids`: the paths of the projects in their order, and last `source_fetch` for what the
    /// project's credentials fetched.
    pub(super) named: Vec<String>,
    /// Whether there are others.
    pub(super) hidden: bool,
}

impl ClosingInputs {
    /// Those of a deployment of `project` with `inputs`, in an environment with `open`. Both are JSON lists.
    pub(super) async fn of(
        db: &impl ConnectionTrait,
        viewer: Option<&user::Model>,
        project: &ProjectId,
        inputs: &str,
        open: &str,
    ) -> ApiResult<Self> {
        let list = |json: &str| serde_json::from_str::<Vec<String>>(json);
        let mut inputs = list(inputs).map_err(ApiError::internal)?;
        let open = list(open).map_err(ApiError::internal)?;
        inputs.retain(|input| !open.contains(input));
        let ids = || inputs.iter().filter_map(|id| ProjectId::parse(id).ok());
        let public = access::readable_ids(db, None, ids()).await?;
        inputs.retain(|input| !public.iter().any(|id| id.as_str() == input));

        #[derive(FromQueryResult)]
        struct Named {
            id: String,
            path: String,
        }
        let sql = format!(
            "SELECT p.id, p.path FROM projects p WHERE p.id IN (SELECT value FROM json_each(?1))
                 AND {} ORDER BY p.path",
            access::readable_sql("p", "?2")
        );
        let of = [
            serde_json::json!(inputs).to_string().into(),
            viewer.map(|viewer| viewer.id.as_str()).into(),
        ];
        let rows = Named::find_by_statement(statement(sql, of)).all(db).await?;
        let mut found = Self::default();
        for Named { id, path } in rows {
            found.ids.push(id);
            found.named.push(path);
        }
        if inputs.iter().any(|input| input == SOURCE_FETCH)
            && let Some(viewer) = viewer
            && role_of(db, project, viewer).await?.is_some()
        {
            found.ids.push(SOURCE_FETCH.to_owned());
            found.named.push(SOURCE_FETCH.to_owned());
        }
        found.hidden = found.ids.len() < inputs.len();
        Ok(found)
    }
}

/// The project at `path`, whose sites `user` may change.
pub(super) async fn maintained(
    state: &AppState,
    user: &user::Model,
    path: &str,
) -> ApiResult<project::Model> {
    let refusal = "Only project maintainers can change its sites";
    access::maintained(state, user, path, refusal).await
}

pub(super) fn no_site() -> ApiError {
    ApiError::not_found("site_not_found", "This project has no site.")
}

/// Puts an older site of production online, until a push changes the site. Not for everyone if it has private
/// inputs that nobody allowed.
pub(crate) async fn roll_back(
    state: &AppState,
    user: &user::Model,
    path: &str,
    deployment: i64,
) -> ApiResult<ProjectSites> {
    let project = maintained(state, user, path).await?;
    if addresses(state, &project.id).await?.is_none() {
        return Err(no_site());
    }
    let txn = write_txn(&state.db).await?;
    // Its private inputs, if they are in the way.
    #[derive(FromQueryResult)]
    struct Found {
        closed: bool,
        private_inputs: String,
        open_inputs: String,
    }
    let sql = format!(
        "SELECT {} AS closed, d.private_inputs, e.open_inputs
         FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
             JOIN projects p ON p.id = e.project_id
         WHERE d.id = ? AND d.state = 'ready' AND p.id = ? AND e.proposal_id IS NULL",
        closes("d.private_inputs")
    );
    let of = [deployment.into(), project.id.as_str().into()];
    let found = Found::find_by_statement(statement(sql, of));
    let found = found.one(&txn).await?.ok_or_else(|| {
        ApiError::not_found(
            "deployment_not_found",
            format!("The site has no deployment {deployment} to roll back to."),
        )
    })?;
    if found.closed {
        let (inputs, open) = (&found.private_inputs, &found.open_inputs);
        let closing = ClosingInputs::of(&txn, Some(user), &project.id, inputs, open).await?;
        let mut refusal = "Contains private inputs".to_owned();
        let named = closing.named;
        if !named.is_empty() {
            let named = named.iter().map(|input| match input.as_str() {
                "source_fetch" => "sources fetched with the project's credentials",
                path => path,
            });
            let named: Vec<&str> = named.collect();
            refusal.push_str(&format!(": {}", named.join(", ")));
        }
        return Err(ApiError::conflict("private_inputs", refusal));
    }
    // Also instead of what "Deploy trunk" started.
    let online = "UPDATE site_environments SET active_id = ?, renew = 0
                  WHERE project_id = ? AND proposal_id IS NULL";
    let of = [deployment.into(), project.id.as_str().into()];
    txn.execute_raw(statement(online, of)).await?;
    txn.commit().await?;
    tracing::info!(project = path, user = %user.id, deployment, "rolled a site back");
    sites_of(state, user, &project).await
}

/// The tip of trunk of `project`, whose checks `user` may start. `None` if it has no commit.
async fn trunk_to_build(
    state: &AppState,
    user: &user::Model,
    project: &project::Model,
) -> ApiResult<Option<String>> {
    let id = project.id.storage_id();
    let snapshot = state.registry.snapshot_by_id(id).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    if trunk.as_bytes().iter().all(|byte| *byte == 0) {
        return Ok(None);
    }
    let trunk = trunk.hex();
    require_ci_output(state, Some(&user.id), &project.id, &trunk).await?;
    Ok(Some(trunk))
}

/// Starts the checks of trunk, which put its site online: from a new upload also if it is unchanged, as the
/// runner that sent the last one may not be trusted any more.
pub(crate) async fn deploy_trunk(
    state: &AppState,
    user: &user::Model,
    path: &str,
) -> ApiResult<ProjectSites> {
    let project = maintained(state, user, path).await?;
    if addresses(state, &project.id).await?.is_none() {
        return Err(no_site());
    }
    if problem(state, &project.id).await?.is_some() {
        return Err(no_runner());
    }
    let trunk = trunk_to_build(state, user, &project).await?;
    let trunk = trunk.ok_or_else(|| ApiError::conflict("no_trunk", "Trunk has no commit."))?;
    let stored = state.registry.snapshot_by_id(project.id.storage_id());
    start_trunk_checks(state, stored.await?.project(), &trunk, true).await?;
    tracing::info!(project = path, user = %user.id, commit = trunk, "deployed the site of trunk");
    sites_of(state, user, &project).await
}

/// The Hosting section of a project's settings.
#[treat::schema]
pub struct HostingSettings {
    /// The address of production below the hosting domain, if it is on.
    pub production: Option<String>,
    /// Whether everyone may open production while not everyone may read the project.
    pub everyone: bool,
    /// Everyone may read the project, so everyone may open its site.
    pub is_public: bool,
    /// Whether its proposals have previews.
    pub previews: bool,
    /// The custom domain of production, as Punycode.
    pub custom_domain: Option<String>,
    pub can_set_domain: bool,
}

pub(super) async fn settings_of(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
) -> ApiResult<HostingSettings> {
    let (production, custom_domain) = addresses(state, &project.id)
        .await?
        .map(|addresses| (addresses.own, addresses.custom_domain))
        .unzip();
    let previews = "SELECT 1 FROM projects WHERE id = ? AND site_previews";
    Ok(HostingSettings {
        production,
        everyone: is_open(&state.db, &project.id).await?,
        is_public: project.visibility == ProjectVisibility::Public,
        previews: exists(&state.db, previews, [project.id.as_str().into()]).await?,
        custom_domain: custom_domain.flatten(),
        can_set_domain: viewer.is_admin,
    })
}

/// Whether the site of `project` is open to everyone, also while the project isn't.
pub(crate) async fn is_open(db: &DatabaseConnection, project: &ProjectId) -> Result<bool, DbErr> {
    let sql = "SELECT 1 FROM site_environments
               WHERE project_id = ? AND proposal_id IS NULL AND everyone";
    exists(db, sql, [project.as_str().into()]).await
}

/// `None` if this server hosts no sites, for a subproject, or if the viewer doesn't maintain the project.
#[treat::rpc]
pub async fn hosting_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<HostingSettings>> {
    if state.hosting.is_none() {
        return Ok(None);
    }
    let Some(project) = find_by_path(&state.db, &path).await? else {
        return Ok(None);
    };
    if project.parent_id.is_some() || !can_maintain(&state.db, &project.id, viewer.user()).await? {
        return Ok(None);
    }
    Ok(Some(settings_of(state, viewer.user(), &project).await?))
}

/// Switches production of the project at `path` on or off. Off gives its address up. On starts the checks of
/// trunk, which build the site.
#[treat::rpc(browser)]
pub async fn set_production(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    on: bool,
) -> ApiResult<HostingSettings> {
    let user = viewer.user();
    let project = maintained(state, user, &path).await?;
    if state.hosting.is_none() || project.parent_id.is_some() {
        return Err(no_site());
    }
    if on {
        switch_on(state, user, &project).await?;
    } else {
        switch_off(state, &project.id).await?;
    }
    tracing::info!(project = path, user = %user.id, on, "switched a production site");
    state.live.touch(&project.path).await;
    settings_of(state, user, &project).await
}

async fn switch_on(
    state: &AppState,
    user: &user::Model,
    project: &project::Model,
) -> ApiResult<()> {
    let local = state.ci.is_some();
    let systems = ci_runners::trusted_systems(&state.db, &project.id, local).await?;
    let system = (systems.iter())
        .find(|system| *system == local_system())
        .or(systems.first());
    let system = system.ok_or_else(no_runner)?;
    let trunk = trunk_to_build(state, user, project).await?;
    let label = label(&project.name, None).map_err(ApiError::internal)?;
    state.db.execute_raw(statement(
        "INSERT INTO site_environments (project_id, label, system, created_at) VALUES (?, ?, ?, ?)
         ON CONFLICT (project_id) WHERE proposal_id IS NULL DO NOTHING",
        [
            project.id.as_str().into(),
            label.into(),
            system.as_str().into(),
            now_millis().into(),
        ],
    ))
    .await?;
    // Also if it was on, but its checks did not start.
    let built =
        "SELECT 1 FROM site_environments e JOIN site_deployments d ON d.environment_id = e.id
                 WHERE e.project_id = ? AND e.proposal_id IS NULL AND d.state <> 'pending'";
    let built = exists(&state.db, built, [project.id.as_str().into()]).await?;
    let Some(trunk) = trunk.filter(|_| !built) else {
        return Ok(());
    };
    let stored = state.registry.snapshot_by_id(project.id.storage_id());
    match start_trunk_checks(state, stored.await?.project(), &trunk, false).await {
        // They deploy the site when they end.
        Err(error) if error.code == CHECKS_RUN => Ok(()),
        started => started,
    }
}

async fn switch_off(state: &AppState, project: &ProjectId) -> ApiResult<()> {
    let mut tx = state.registry.storage().write_tx().await?;
    sqlx::query("DELETE FROM site_environments WHERE project_id = ? AND proposal_id IS NULL")
        .bind(project.as_str())
        .execute(&mut *tx)
        .await?;
    trim(state, &mut tx, project).await?;
    tx.commit().await?;
    // Other runners may take the jobs of trunk again.
    state.runner_hub.notify_jobs();
    Ok(())
}

/// Says whether everyone may open production, also while not everyone may read the project.
#[treat::rpc(browser)]
pub async fn open_production(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    everyone: bool,
) -> ApiResult<HostingSettings> {
    let user = viewer.user();
    let project = maintained(state, user, &path).await?;
    let sql =
        "UPDATE site_environments SET everyone = ? WHERE project_id = ? AND proposal_id IS NULL";
    let of = [everyone.into(), project.id.as_str().into()];
    let changed = state.db.execute_raw(statement(sql, of)).await?;
    if changed.rows_affected() == 0 {
        return Err(no_site());
    }
    tracing::info!(project = path, user = %user.id, everyone, "changed who can open a site");
    state.live.touch(&project.path).await;
    settings_of(state, user, &project).await
}

/// The sites of the project at `path`, for its Flake page.
#[treat::rpc(browser)]
pub async fn project_sites(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectSites> {
    let project = access::readable_path(state, &viewer.user().id, &path).await?;
    sites_of(state, viewer.user(), &project).await
}

#[treat::rpc(browser)]
pub async fn roll_back_site(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    deployment: i64,
) -> ApiResult<ProjectSites> {
    let sites = roll_back(state, viewer.user(), &path, deployment).await?;
    state.live.touch(&path).await;
    Ok(sites)
}

#[treat::rpc(browser)]
pub async fn deploy_site(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectSites> {
    let sites = deploy_trunk(state, viewer.user(), &path).await?;
    state.live.touch(&path).await;
    Ok(sites)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_has_only_known_keys() {
        let config = |package: &str, spa| {
            let package = package.to_owned();
            Ok(Config { package, spa })
        };
        for (toml, parsed) in [
            ("", config("site", false)),
            ("[site]", config("site", false)),
            ("[site]\npackage = 'docs'\nspa = true", config("docs", true)),
            ("[sites]", Err("`shelter.toml`: unknown key `sites`.")),
            (
                "[site]\nroot = 'x'",
                Err("`shelter.toml`: unknown key `site.root`."),
            ),
            ("site = 1", Err("`shelter.toml`: `site` must be a table.")),
            (
                "[site]\nspa = 1",
                Err("`shelter.toml`: `site.spa` must be true or false."),
            ),
            (
                "[site]\npackage = 1",
                Err("`shelter.toml`: `site.package` must be a string."),
            ),
        ] {
            assert_eq!(Config::parse(toml), parsed.map_err(str::to_owned), "{toml}");
        }
        let broken = Config::parse("[site").unwrap_err();
        assert!(
            broken.starts_with("`shelter.toml` is not valid TOML: "),
            "{broken}"
        );
    }

    #[test]
    fn labels_are_valid_in_dns() {
        for (name, number, start) in [
            ("web", None, "web-"),
            ("web", Some(7), "web-7-"),
            ("My__Site--2.0", None, "my-site-2-0-"),
            ("--x--", None, "x-"),
            ("___", Some(1), "site-1-"),
            ("wéb", None, "w-b-"),
        ] {
            let label = label(name, number).unwrap();
            let id = label.strip_prefix(start);
            assert_eq!(id.map(str::len), Some(LABEL_ID), "{name}: {label}");
        }
        let longest = label(&"a".repeat(LABEL_NAME + 1), Some(i32::MAX)).unwrap();
        assert_eq!(longest.len(), 62);
        // The cut leaves no hyphen before the next one.
        let cut = format!("{}-b", "a".repeat(LABEL_NAME - 1));
        let cut = label(&cut, None).unwrap();
        assert!(!cut.contains("--"), "{cut}");
        assert_ne!(label("web", None), label("web", None));
    }
}
