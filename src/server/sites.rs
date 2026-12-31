//! The hosted sites of projects: which **environment** a host belongs to (production, or the preview of
//! one proposal), and which **deployment** it shows. A commit can have an app in place of a site, a server
//! program: see [`site_apps`].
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

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use shelter_effects::app::{App, is_secret_name};
use shelter_proto::runner::{SiteBuild, SiteExport};
use shelter_proto::toml_text;
use tokio::sync::{OnceCell, OwnedSemaphorePermit};
use toml::{Table, Value};
use treat::assets::sqlx;
use treat::axum::http::Uri;
use treat::extract::Extract;
use treat::sqlite::WriteTx;

use crate::AppState;
use crate::server::access;
use crate::server::app_access::{self, Asking, Version};
use crate::server::app_change::{self, Change, RollBackData};
use crate::server::app_data::{self, Disks};
use crate::server::app_hosts::{app_host, other_port};
use crate::server::auth::SignedIn;
use crate::server::ci_automation::{Job, JobKind, PACKAGES, impact_manifest, local_system};
use crate::server::ci_cache::blocking;
use crate::server::ci_effects::newer_push;
use crate::server::ci_evaluations::{CHECKS_RUN, start_trunk_checks};
use crate::server::ci_manifest::Manifest;
use crate::server::ci_runners::{self, builder_is_trusted};
use crate::server::ci_shelter_pins::{OutputAudience, SOURCE_FETCH, require_ci_output};
use crate::server::db::write_txn;
use crate::server::entities::{project, user};
use crate::server::enums::{AppEnvironment, ProjectVisibility};
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_cache::Bundle;
use crate::server::nix_store;
use crate::server::project::Project;
use crate::server::projects::{can_maintain, find_by_path, role_of};
use crate::server::query::{column, exists, scalar, statement};
use crate::server::repo::files::{EntryKind, PathRead, text};
use crate::server::repo::snapshot::Snapshot;
use crate::server::secrets::{self, DataChange};
use crate::server::site_apps::{self, AppPhase, Apps, Deployed, Stuck};
use crate::server::site_files::{self, Index};
use crate::server::site_previews::{self, ProposalSite, all_pushed, is_current, waits};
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
         app TEXT,                            -- JSON of `App`. NULL: a site
         private_inputs TEXT NOT NULL,        -- JSON: all pinned projects and `source_fetch`, for a preview without what a maintainer allowed
         state TEXT NOT NULL CHECK (state IN ('pending', 'waiting', 'ready', 'failed')),
         reason TEXT,                         -- why it waits or failed
         approved_by TEXT REFERENCES users (id) ON DELETE SET NULL,
         trusted_build INTEGER NOT NULL DEFAULT 0, -- this server built it, or a runner that might have secrets at that time
         open_inputs TEXT NOT NULL DEFAULT '[]', -- JSON: what a maintainer allowed for this commit of a preview
         allowed_access TEXT,                 -- JSON of `Allowed`: the data that this commit of a preview gets by a maintainer's word
         lacked_hosts TEXT NOT NULL DEFAULT '[]', -- JSON: the hosts of its app that production didn't have when it went online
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
    /// An app, which runs while someone uses it.
    App(Deployed),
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
        deployment: Option<i64>,
        store_path: Option<String>,
        app: Option<String>,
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
             d.commit_id, d.private_inputs, d.nar_id, d.spa, d.id AS deployment, d.store_path, d.app,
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
    let Some(row) = row.one(db).await? else {
        return Ok(None);
    };
    let content = match (row.nar_id, row.deployment, row.store_path) {
        _ if row.ended => Content::Ended,
        (Some(nar_id), Some(id), Some(package)) => match row.app {
            Some(app) => Content::App(Deployed {
                id,
                project: row.project_id.storage_id(),
                preview: row.preview,
                nar_id,
                package,
                app: serde_json::from_str(&app).map_err(|err| DbErr::Json(err.to_string()))?,
            }),
            None => Content::Files {
                nar_id,
                spa: row.spa.unwrap_or_default(),
            },
        },
        _ => Content::Nothing,
    };
    Ok(Some(Site {
        environment: row.id,
        project: row.project_id,
        preview: row.preview,
        everyone: row.everyone,
        was_open: row.was_open,
        shown: shown.cloned().unwrap_or(Shown {
            commit: row.commit_id,
            inputs: row.private_inputs,
        }),
        content,
    }))
}

/// Those of `deployments` that are online, as [`find`] finds them.
pub async fn online(db: &DatabaseConnection, deployments: &[i64]) -> Result<HashSet<i64>, DbErr> {
    let sql = "SELECT d.id FROM site_deployments d
                   JOIN site_environments e ON e.id = d.environment_id AND e.active_id = d.id
                   JOIN projects p ON p.id = e.project_id AND p.parent_id IS NULL
                   LEFT JOIN proposals q ON q.id = e.proposal_id
               WHERE d.id IN (SELECT value FROM json_each(?)) AND d.state = 'ready'
                   AND (e.proposal_id IS NULL OR (p.site_previews AND q.state IN ('draft', 'open')))";
    let of = [serde_json::json!(deployments).to_string().into()];
    let online: Vec<i64> = column(db, sql, of).await?;
    Ok(online.into_iter().collect())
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
/// Why a site can't go online that was stored after the backup was made which the server is from.
pub(super) const LOST: &str =
    "Its files were lost when the server was restored from a backup. Run the job again.";

/// The `store_path` of a pending deployment that says that the proposal doesn't change the site.
const AS_TRUNK: &str = "trunk";

/// The parts of an app's command, and their bytes together: 8 KiB.
const MAX_COMMAND_PARTS: usize = 64;
const MAX_COMMAND_BYTES: usize = 8 << 10;

/// The bytes of the path at which an app says that it is healthy: 1 KiB.
const MAX_HEALTH_BYTES: usize = 1 << 10;

/// The secrets that an app can name.
const MAX_SECRETS: usize = 16;

/// The hosts that an app can name.
const MAX_HOSTS: usize = 16;

/// The port in an app's VM on which it reaches its hosts.
const PROXY_PORT: u16 = 3128;

/// Where an app listens, if [`CONFIG`] doesn't say.
const APP_PORT: u16 = 8080;

/// The contents of [`CONFIG`].
#[derive(Debug, PartialEq, Eq)]
struct Config {
    /// The attribute below `packages.<system>`.
    package: String,
    spa: bool,
    /// The package is that of an app, not of a site.
    app: Option<App>,
}

fn unknown_key(key: &str) -> String {
    format!("`{CONFIG}`: unknown key `{key}`.")
}

fn wrong_value(key: &str, kind: &str) -> String {
    format!("`{CONFIG}`: `{key}` must be {kind}.")
}

impl Config {
    /// The error says to people what is wrong.
    fn parse(toml: &str) -> Result<Self, String> {
        let table = toml_text::parse(toml).map_err(|error| format!("`{CONFIG}` {error}."))?;
        if table.contains_key("site") && table.contains_key("app") {
            return Err(format!("`{CONFIG}`: use `site` or `app`, not both."));
        }
        let mut site = Table::new();
        let mut app = None;
        for (key, value) in table {
            match (key.as_str(), value) {
                ("site", Value::Table(table)) => site = table,
                ("app", Value::Table(table)) => app = Some(table),
                (key @ ("site" | "app"), _) => return Err(wrong_value(key, "a table")),
                (key, _) => return Err(unknown_key(key)),
            }
        }
        match app {
            Some(app) => Self::parse_app(app),
            None => Self::parse_site(site),
        }
    }

    fn parse_site(table: Table) -> Result<Self, String> {
        let mut config = Self {
            package: "site".to_owned(),
            spa: false,
            app: None,
        };
        for (key, value) in table {
            match (key.as_str(), value) {
                ("package", Value::String(package)) => config.package = package,
                ("package", _) => return Err(wrong_value("site.package", "a string")),
                ("spa", Value::Boolean(spa)) => config.spa = spa,
                ("spa", _) => return Err(wrong_value("site.spa", "true or false")),
                (key, _) => return Err(unknown_key(&format!("site.{key}"))),
            }
        }
        Ok(config)
    }

    fn parse_app(table: Table) -> Result<Self, String> {
        let mut package = "app".to_owned();
        let mut command = None;
        let mut port = APP_PORT;
        let mut health = None;
        let mut secrets = BTreeSet::new();
        let mut hosts = BTreeSet::new();
        let mut data = false;
        let mut try_network = false;
        for (key, value) in table {
            match (key.as_str(), value) {
                ("package", Value::String(name)) => package = name,
                ("package", _) => return Err(wrong_value("app.package", "a string")),
                ("command", value) => {
                    let parts = value.try_into::<Vec<String>>();
                    let strings = "a list of strings";
                    command = Some(parts.map_err(|_| wrong_value("app.command", strings))?);
                }
                ("port", value) => {
                    let number = value.as_integer().and_then(|port| u16::try_from(port).ok());
                    let number = number.filter(|port| *port >= 1024);
                    let range = "a number from 1024 to 65535";
                    port = number.ok_or_else(|| wrong_value("app.port", range))?;
                }
                ("health", value) => {
                    let path = value.as_str().filter(|path| {
                        // A part after `#` would get lost.
                        let is_whole = |uri: Uri| {
                            uri.path_and_query()
                                .is_some_and(|whole| whole.as_str() == *path)
                        };
                        path.starts_with('/')
                            && path.len() <= MAX_HEALTH_BYTES
                            && path.bytes().all(|byte| byte.is_ascii_graphic())
                            && path.parse().is_ok_and(is_whole)
                    });
                    let kind =
                        "the path of a URL such as `/healthz`, at most 1 KiB and without `#`";
                    let path = path.ok_or_else(|| wrong_value("app.health", kind))?;
                    health = Some(path.to_owned());
                }
                ("secrets", value) => {
                    let names = value.try_into::<Vec<String>>();
                    let names = names.ok().filter(|names| {
                        names.len() <= MAX_SECRETS && names.iter().all(|name| is_secret_name(name))
                    });
                    let kind =
                        "a list of at most 16 names like `API_KEY`, none that an app has anyway";
                    let names = names.ok_or_else(|| wrong_value("app.secrets", kind))?;
                    secrets = names.into_iter().collect();
                }
                ("hosts", value) => {
                    let list = "a list of at most 16 hosts";
                    let names = value.try_into::<Vec<String>>().ok();
                    let names = names.filter(|names| names.len() <= MAX_HOSTS);
                    for name in names.ok_or_else(|| wrong_value("app.hosts", list))? {
                        let host = app_host(&name).map_err(|bad| {
                            let what = format!("`{name}` in `app.hosts` must be {}.", bad.rule());
                            format!("`{CONFIG}`: {what}")
                        })?;
                        hosts.insert(host);
                    }
                }
                ("data", Value::Boolean(stores)) => data = stores,
                ("data", _) => return Err(wrong_value("app.data", "true or false")),
                ("try_network", Value::Boolean(on)) => try_network = on,
                ("try_network", _) => {
                    return Err(wrong_value("app.try_network", "true or false"));
                }
                (key, _) => return Err(unknown_key(&format!("app.{key}"))),
            }
        }
        // Without data, its try reaches the hosts anyway.
        if try_network && (!data || hosts.is_empty()) {
            let needs = "`app.try_network` needs `app.data` and `app.hosts`.";
            return Err(format!("`{CONFIG}`: {needs}"));
        }
        // An app has a listener of Shelter's on this address for each host with another port than the web's.
        let taken = |host: &String| other_port(host) == Some(port);
        if !hosts.is_empty() && (port == PROXY_PORT || hosts.iter().any(taken)) {
            let free =
                "neither 3128 nor the port of one of `app.hosts`, which the app reaches there";
            return Err(wrong_value("app.port", free));
        }
        let command = command.unwrap_or_else(|| vec![format!("bin/{package}")]);
        let bytes: usize = command.iter().map(String::len).sum();
        if command.len() > MAX_COMMAND_PARTS || bytes > MAX_COMMAND_BYTES {
            let limit = "at most 64 strings with 8 KiB together";
            return Err(wrong_value("app.command", limit));
        }
        if !(command.first()).is_some_and(|program| site_apps::is_program(program)) {
            let program = "a list that starts with a relative path without `..`";
            return Err(wrong_value("app.command", program));
        }
        if command.iter().any(|part| part.contains('\0')) {
            return Err(wrong_value("app.command", "a list of strings without NUL"));
        }
        Ok(Self {
            package,
            spa: false,
            app: Some(App {
                command,
                port,
                health,
                secrets,
                hosts,
                data,
                try_network,
            }),
        })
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

/// The site or app of a commit.
struct Wanted {
    package: String,
    spa: bool,
    app: Option<App>,
    build: SiteBuild,
    /// `None` if Nix doesn't know it before the build.
    store_path: Option<String>,
}

/// As `site_deployments.app` has it. Equal apps have equal texts.
fn app_json(app: Option<&App>) -> Option<String> {
    app.map(|app| serde_json::json!(app).to_string())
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
        let wanted = wanted(state, project, job, (&job.commit_id, manifest), whose).await?;
        if let Ok(Wanted { app: Some(app), .. }) = &wanted {
            let disks = state.apps.as_ref().and_then(Apps::disks);
            let preview = matches!(self, Self::Preview(_));
            let refusal = app_data::refusal(&state.db, disks, &job.project_id, app, preview);
            if let Some(refusal) = refusal.await? {
                return Ok(Err(refusal));
            }
        }
        // A preview starts without the secrets and hosts that it can't get.
        if let (Self::Production(_), Ok(Wanted { app: Some(app), .. })) = (self, &wanted) {
            let network = site_apps::has_network(state.apps.as_ref());
            let project = &job.project_id;
            let refusal = app_access::refusal(&state.db, project, app, Asking::Trunk, network);
            if let Some(refusal) = refusal.await? {
                return Ok(Err(refusal));
            }
        }
        Ok(wanted)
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
    if config.app.is_some() {
        let Some(apps) = &state.apps else {
            return Ok(Err(site_apps::REFUSAL.to_owned()));
        };
        if apps.system != job.target_system {
            return Ok(Err(format!(
                "This server runs apps for `{}`, not for `{}`.",
                apps.system, job.target_system
            )));
        }
    }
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
            closure: config.app.is_some(),
        },
        app: config.app,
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
            old.spa == new.spa && old.app == new.app && (same_path || old.build == new.build)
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

/// An SQL condition: `deployment`, one of the environment `e` of the project `p`, does as well as what the job
/// `j` would send, which is the same but for its private `inputs`, an expression. A preview that needs secrets
/// or hosts doesn't if it can't get them, for its builder or for its commit, and the other one can. Production
/// always gets them.
fn is_enough(deployment: &str, inputs: &str) -> String {
    let gets = |commit: &str, inputs: &str| {
        format!("({} AND NOT {})", all_pushed(commit), closed_input(inputs))
    };
    format!(
        "(e.proposal_id IS NULL
             OR coalesce({deployment}.app ->> '$.secrets', {deployment}.app ->> '$.hosts') IS NULL
             OR NOT {} OR ({deployment}.trusted_build AND ({} OR NOT {})))",
        builder_is_trusted("j"),
        gets(
            &format!("{deployment}.commit_id"),
            &format!("{deployment}.private_inputs")
        ),
        gets("j.commit_id", inputs)
    )
}

/// Whether the newest site of `target` is `wanted`, and enough for `job`. One that its inputs close is not, as
/// they may be gone.
async fn is_unchanged(
    state: &AppState,
    target: &Target,
    wanted: &Wanted,
    job: &Job,
) -> ApiResult<bool> {
    let (Some(environment), Some(store_path)) = (target.environment(), &wanted.store_path) else {
        return Ok(false);
    };
    let sql = format!(
        "SELECT 1 FROM site_environments e JOIN site_deployments d ON d.id = {NEWEST}
             JOIN projects p ON p.id = e.project_id JOIN sandbox_jobs j ON j.id = ?1
         WHERE e.id = ?2 AND NOT e.renew AND d.store_path = ?3 AND d.spa = ?4 AND d.app IS ?5 AND NOT {}
             AND {}",
        closes("d.private_inputs"),
        is_enough("d", "?6")
    );
    let inputs = match (target, &wanted.app) {
        (Target::Preview(_), Some(app)) if app.asks() => {
            let audience = OutputAudience::of(state, &job.project_id, &job.commit_id).await?;
            audience.private_inputs()
        }
        _ => Vec::new(),
    };
    let same = [
        job.id.into(),
        environment.into(),
        store_path.as_str().into(),
        wanted.spa.into(),
        app_json(wanted.app.as_ref()).into(),
        serde_json::json!(inputs).to_string().into(),
    ];
    Ok(exists(&state.db, sql, same).await?)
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
    let unchanged = is_unchanged(state, &target, &wanted, job).await?;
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
    app: Option<&'a App>,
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
            "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id, spa, app,
                 private_inputs, state, reason, created_at)
             SELECT id, ?2, ?3, ?4, ?5, ?6, ?11, ?7, 'pending', ?8, ?9 FROM site_environments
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
        .bind(app_json(self.app))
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
        app: None,
        private_inputs: &[],
        reason: Some(reason),
    };
    let mut tx = state.registry.storage().write_tx().await?;
    pending.add(state, &mut tx).await?;
    Ok(tx.commit().await?)
}

/// Stores the site of `job`, which has passed but not ended, for [`settle`]. `export` is what became of
/// [`plan_build`], and the file that came with it. A site or app that is none doesn't fail the job, nor does an
/// app for production that doesn't start: it runs here once, however often this is called with `tried`.
pub(super) async fn ingest(
    state: &AppState,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    export: Option<&(SiteExport, PathBuf)>,
    tried: &Tried,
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
        app: None,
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
    pending.app = wanted.app.as_ref();
    let (built, checked) = match export {
        // `settle` knows whether it is unchanged, or missing.
        None => (None, None),
        Some((SiteExport::TooLarge { bytes }, _)) => {
            let too_large = match wanted.app {
                Some(_) => site_apps::too_large(*bytes),
                None => site_files::too_large(*bytes),
            };
            (None, Some(Err(too_large)))
        }
        Some((SiteExport::Failed { error }, _)) => {
            (None, Some(Err(tail(error, MAX_REASON_BYTES).to_owned())))
        }
        Some((SiteExport::Sent { store_path }, file)) => {
            let read = read_sent(state, file, &wanted, store_path).await;
            let read = read.map_err(|error| format!("{error:#}"));
            (Some(store_path), Some(read.map(|sent| (sent, file))))
        }
    };
    let store_path = (wanted.store_path.as_ref().or(built)).cloned();
    let store_path = store_path.unwrap_or_default();
    pending.store_path = &store_path;
    let stored = match checked {
        Some(Ok((Sent::App(closure, turn), file))) => {
            let dir = file.parent().context("an upload has no folder");
            let compressed = site_apps::compress(closure, dir.map_err(ApiError::internal)?);
            let (closure, size) = compressed.await.map_err(ApiError::internal)?;
            drop(turn);
            // Nobody may have approved a preview yet.
            let healthy = match (&target, &wanted.app, &state.apps) {
                (Target::Production(environment), Some(app), Some(apps)) => {
                    let version = Version::Trunk {
                        project: job.project_id.clone(),
                        commit: job.commit_id.clone(),
                    };
                    let run = async {
                        tokio::select! {
                            tried = apps.try_out(project.id, &version, app, &store_path, file) => Some(tried),
                            () = switched_off(state, *environment) => None,
                        }
                    };
                    match tried.get_or_init(|| run).await {
                        Some(tried) => tried.clone(),
                        None => return Ok(()),
                    }
                }
                _ => Ok(()),
            };
            healthy.map(|()| Stored::App(closure, size)).map_err(Some)
        }
        Some(Ok((Sent::Site(size, index), file))) => Ok(Stored::Site(file, size, index)),
        Some(Err(reason)) => Err(Some(reason)),
        None => Err(None),
    };
    let audience = OutputAudience::of(state, &job.project_id, &job.commit_id).await?;
    let private = audience.private_inputs();
    pending.private_inputs = &private;
    let nar_id;
    let reason;
    let mut tx = match stored {
        Ok(stored) => {
            // Whatever is written until the commit has to go through `tx`.
            let (tx, id) = match stored {
                Stored::Site(file, size, index) => {
                    let file = tokio::fs::File::open(file).await?;
                    storage.put_site(project.id, file, size, &index).await?
                }
                Stored::App(closure, size) => {
                    let closure = tokio::fs::File::from_std(closure);
                    storage.put_app(project.id, closure, size).await?
                }
            };
            nar_id = id;
            pending.nar_id = Some(&nar_id);
            tx
        }
        Err(why) => {
            reason = why;
            pending.reason = reason.as_deref();
            storage.write_tx().await?
        }
    };
    pending.add(state, &mut tx).await?;
    Ok(tx.commit().await?)
}

/// What became of the try of a job's app ([`Apps::try_out`](site_apps::Apps::try_out)). `None` if production
/// was switched off meanwhile.
pub(super) type Tried = OnceCell<Option<Result<(), String>>>;

/// Ends once there is no `environment` any more.
async fn switched_off(state: &AppState, environment: i64) {
    let there = "SELECT 1 FROM site_environments WHERE id = ?";
    // An error says nothing about it.
    while exists(&state.db, there, [environment.into()])
        .await
        .unwrap_or(true)
    {
        tokio::time::sleep(site_apps::CHECK).await;
    }
}

/// What a job sent, all of it checked.
enum Sent {
    /// The size and the files of its NAR.
    Site(u64, Index),
    /// With its place among the bundles in memory.
    App(Bundle, OwnedSemaphorePermit),
}

/// What of it is to be stored.
enum Stored<'a> {
    /// The file of the NAR, with its size and files.
    Site(&'a Path, u64, Index),
    /// The compressed closure and its size.
    App(std::fs::File, u64),
}

/// Reads `file`, which a job sent as `store_path`. The error says to people why it is not what is `wanted`.
async fn read_sent(
    state: &AppState,
    file: &Path,
    wanted: &Wanted,
    store_path: &str,
) -> anyhow::Result<Sent> {
    let kind = if wanted.app.is_some() { "app" } else { "site" };
    anyhow::ensure!(
        nix_store::is_store_path(store_path),
        "The runner sent no {kind}."
    );
    let store_path = wanted.store_path.as_deref().unwrap_or(store_path);
    if let Some(app) = &wanted.app {
        let turn = state.runner_hub.uploads.check_bundle().await;
        let program = &app.command[0];
        let closure = site_apps::check(file, &wanted.package, store_path, program);
        return Ok(Sent::App(closure.await?, turn));
    }
    let (file, package) = (file.to_owned(), wanted.package.clone());
    let store_path = store_path.to_owned();
    blocking(move || {
        let file = std::fs::File::open(file).context("The runner sent no site.")?;
        let size = file.metadata()?.len();
        let index = Index::read(file, size, &store_path, &package)?;
        Ok(Sent::Site(size, index))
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

/// Puts `deployment`, one that is ready, online in `environment`. For production, it notes which hosts of the app
/// that doesn't have now: see [`Asking::Online`].
pub(super) async fn put_online(
    txn: &impl ConnectionTrait,
    environment: i64,
    deployment: i64,
) -> Result<(), DbErr> {
    let online = "UPDATE site_environments SET active_id = ?, renew = 0 WHERE id = ?";
    let of = [deployment.into(), environment.into()];
    txn.execute_raw(statement(online, of)).await?;
    let lacked = "UPDATE site_deployments AS d SET lacked_hosts = (
                      SELECT json_group_array(value) FROM json_each(d.app, '$.hosts')
                      WHERE value NOT IN (SELECT h.host FROM project_app_hosts h
                          WHERE h.project_id = e.project_id AND h.environment = 'production'))
                  FROM site_environments e
                  WHERE d.id = ? AND e.id = d.environment_id AND e.proposal_id IS NULL";
    txn.execute_raw(statement(lacked, [deployment.into()]))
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
    network: bool,
    disks: Option<&Disks>,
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

    // What a maintainer allowed for this commit of a preview counts for each site of it.
    let keep = "UPDATE site_deployments AS d SET open_inputs = a.open_inputs, private_inputs = (
                    SELECT json_group_array(value) FROM json_each(d.private_inputs)
                    WHERE value NOT IN (SELECT value FROM json_each(a.open_inputs)))
                FROM (SELECT commit_id, open_inputs, max(id) FROM site_deployments
                      WHERE environment_id = ?1 AND open_inputs <> '[]' GROUP BY commit_id) a
                WHERE d.environment_id = ?1 AND d.job_id = ?2 AND d.state = 'pending'
                    AND a.commit_id = d.commit_id";
    run(keep, own()).await?;

    #[derive(FromQueryResult)]
    struct Pending {
        id: i64,
        app: Option<String>,
        failed: bool,
        stored: bool,
        unchanged: bool,
        as_trunk: bool,
        waits: bool,
    }
    let pending = Pending::find_by_statement(statement(
        format!(
            "SELECT d.id, d.app, d.reason IS NOT NULL AS failed, d.nar_id IS NOT NULL AS stored,
                 NOT e.renew AND EXISTS (SELECT 1 FROM site_deployments n WHERE n.id = {NEWEST}
                     AND n.store_path = d.store_path AND n.spa = d.spa AND n.app IS d.app
                     AND NOT {} AND {}) AS unchanged,
                 d.store_path = '{AS_TRUNK}' AND d.reason IS NULL AS as_trunk, {} AS waits
             FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
                 JOIN projects p ON p.id = e.project_id JOIN sandbox_jobs j ON j.id = d.job_id
             WHERE e.id = ? AND d.job_id = ? AND d.state = 'pending'",
            closes("n.private_inputs"),
            is_enough("n", "d.private_inputs"),
            waits()
        ),
        own(),
    ));
    let pending = pending.one(txn).await?;
    let pending = pending.filter(|pending| {
        pending.failed || pending.stored || pending.unchanged || pending.as_trunk
    });
    let mut pending = match pending {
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
                app: None,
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
    // A secret may have gone since the try.
    let app = pending
        .app
        .as_deref()
        .filter(|_| !preview && !pending.failed);
    let mut refusal = refusal_of(txn, &job.project_id, app, Asking::Trunk, network).await?;
    if let (Some(app), None) = (app, &refusal) {
        // Another project may have gone online with data since the job looked.
        let app: App = serde_json::from_str(app).map_err(|err| DbErr::Json(err.to_string()))?;
        refusal = app_data::refusal(txn, disks, &job.project_id, &app, false).await?;
    }
    if let Some(refusal) = refusal {
        let fail = "UPDATE site_deployments SET reason = ?, nar_id = NULL WHERE id = ?";
        run(fail, vec![refusal.into(), pending.id.into()]).await?;
        pending.failed = true;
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
        let insert = format!(
            "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id,
                           spa, app, private_inputs, open_inputs, state, reason, approved_by, allowed_access,
                           trusted_build, created_at)
                       SELECT d.environment_id, d.job_id, d.commit_id, d.store_path, d.nar_id, d.spa, d.app,
                           d.private_inputs, d.open_inputs, ?, d.reason,
                           (SELECT a.approved_by FROM site_deployments a
                            WHERE a.environment_id = d.environment_id AND a.commit_id = d.commit_id
                                AND a.approved_by IS NOT NULL LIMIT 1),
                           (SELECT a.allowed_access FROM site_deployments a
                            WHERE a.environment_id = d.environment_id AND a.commit_id = d.commit_id
                                AND a.allowed_access IS NOT NULL LIMIT 1), {}, ?
                       FROM site_deployments d JOIN sandbox_jobs j ON j.id = d.job_id
                       WHERE d.id = ? RETURNING id",
            builder_is_trusted("j")
        );
        let values = [state.into(), now_millis().into(), pending.id.into()];
        settled = scalar(txn, insert, values).await?;
        if let Some(settled) = settled.filter(|_| state == "ready") {
            put_online(txn, environment.id, settled).await?;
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
    /// Whether its app stores data.
    pub stores_data: bool,
    /// When a newer version got the data after it, for maintainers. A rollback can take that of before, if its backup is
    /// still there.
    pub data_before: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// The app of a deployment that is online, as someone sees it.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteApp {
    pub state: AppPhase,
    /// Why it doesn't start, for those who may read its log.
    pub reason: Option<String>,
    /// `None` if nobody opened it since the server started.
    pub since: Option<DateTime<Utc>>,
    /// What it waits for, or what happens to its data.
    pub doing: Option<String>,
    /// Since when it, or the version before it, has been storing its data, if that takes very long. A maintainer may end
    /// it then ([`end_app`]).
    pub stores_since: Option<DateTime<Utc>>,
    /// Whether the viewer may read its log.
    pub log: bool,
    /// How full the disk with its data is, for those who may read its log. `None` if it stores none, or didn't run
    /// since the server started.
    pub data: Option<AppDataUse>,
}

/// How much an app stores, in bytes.
#[treat::schema]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppDataUse {
    pub used: u64,
    pub size: u64,
}

#[treat::schema]
pub struct ProductionSite {
    /// At the custom domain, if there is one.
    pub url: String,
    /// Why no job can build it.
    pub problem: Option<String>,
    /// If an app is online that this server runs.
    pub app: Option<SiteApp>,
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
        is_app: bool,
        stores_data: bool,
        reason: Option<String>,
        private_inputs: String,
        open_inputs: String,
        created_at: i64,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT d.id, d.commit_id, d.state, d.id IS e.active_id AS active,
             d.app IS NOT NULL AS is_app, coalesce(d.app ->> 'data', 0) AS stores_data, d.reason, d.private_inputs, e.open_inputs, d.created_at
         FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
         WHERE e.project_id = ? AND e.proposal_id IS NULL AND d.state <> 'pending' ORDER BY d.id DESC",
        [project.id.as_str().into()],
    ));
    let befores = match sites.can_maintain {
        true => app_change::befores(db, &project.id).await?,
        false => Default::default(),
    };
    let mut deployments = Vec::new();
    let mut app = None;
    for row in rows.all(db).await? {
        let viewer = Some(viewer);
        if row.active && row.is_app {
            app = site_app(state, viewer, &project.id, row.id, &row.commit_id, true).await?;
        }
        let (commit, is_app) = (&row.commit_id, row.is_app);
        let reason = reason_for(state, viewer, &project.id, commit, is_app, row.reason).await?;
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
            stores_data: row.stores_data,
            data_before: befores.get(&row.id).copied(),
            created_at: DateTime::from_timestamp_millis(row.created_at)
                .ok_or_else(|| ApiError::internal("a deployment has a bad time"))?,
        });
    }
    sites.production = Some(ProductionSite {
        url,
        problem: problem(state, &project.id).await?.map(str::to_owned),
        app,
        deployments,
    });
    Ok(sites)
}

/// The app of `deployment`, which is online and of `commit`. `None` if this server runs no apps.
pub(super) async fn site_app(
    state: &AppState,
    viewer: Option<&user::Model>,
    project: &ProjectId,
    deployment: i64,
    commit: &str,
    production: bool,
) -> ApiResult<Option<SiteApp>> {
    let Some(apps) = &state.apps else {
        return Ok(None);
    };
    let log = log_refusal(state, viewer, project, commit).await?.is_none();
    let status = apps.status(deployment);
    let changing = production
        .then(|| apps.disks()?.doing(project.storage_id()))
        .flatten();
    let usage = apps
        .usage(project.storage_id())
        .filter(|_| production && log);
    Ok(Some(SiteApp {
        state: status.state,
        reason: status.reason.filter(|_| log),
        since: status.since,
        doing: status.doing.or(changing).map(str::to_owned),
        stores_since: stuck(state, project, deployment, production)
            .await?
            .iter()
            .map(|stuck| stuck.since)
            .min(),
        log,
        data: usage.map(|usage| AppDataUse {
            used: usage.used,
            size: usage.size,
        }),
    }))
}

const NO_ROLE: &str = "Only people with a role in the project can read the log of its app.";

/// Why `viewer`, who may read `project`, may not read the log of its app of `commit`, if so. It can hold what
/// visitors sent, so it takes a role, and what the program was built from, so it is like the output of checks.
async fn log_refusal(
    state: &AppState,
    viewer: Option<&user::Model>,
    project: &ProjectId,
    commit: &str,
) -> ApiResult<Option<String>> {
    let role = match viewer {
        Some(viewer) => role_of(&state.db, project, viewer).await?,
        None => None,
    };
    if role.is_none() {
        return Ok(Some(NO_ROLE.to_owned()));
    }
    let audience = OutputAudience::of(state, project, commit).await?;
    audience
        .refusal(&state.db, viewer.map(|viewer| &viewer.id))
        .await
}

/// Which app of a project someone means.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Which {
    /// The one that is online in production.
    Production,
    /// The one that is online in the preview of the proposal with this number.
    Preview(i64),
    /// That of a deployment, also if it is no longer online.
    Deployment(i64),
}

impl Which {
    pub(crate) fn of(proposal: Option<i64>) -> Self {
        proposal.map_or(Self::Production, Self::Preview)
    }

    /// The ID and the commit of its deployment.
    async fn find(self, state: &AppState, project: &ProjectId) -> ApiResult<(i64, String)> {
        #[derive(FromQueryResult)]
        struct Row {
            id: i64,
            commit_id: String,
        }
        if state.apps.is_none() {
            return Err(ApiError::conflict("no_apps", site_apps::REFUSAL));
        }
        let (of, value) = match self {
            Self::Production => (
                "d.id = e.active_id AND e.proposal_id IS NULL AND ? IS NULL",
                None,
            ),
            Self::Preview(number) => (
                "d.id = e.active_id AND e.proposal_id = (SELECT q.id FROM proposals q
                     JOIN work_items w ON w.id = q.work_item_id
                     WHERE w.project_id = e.project_id AND w.scoped_id = ?)",
                Some(number),
            ),
            Self::Deployment(id) => ("d.id = ?", Some(id)),
        };
        let sql = format!(
            "SELECT d.id, d.commit_id FROM site_deployments d
                 JOIN site_environments e ON e.id = d.environment_id
             WHERE d.app IS NOT NULL AND e.project_id = ? AND {of}"
        );
        let row = Row::find_by_statement(statement(sql, [project.as_str().into(), value.into()]));
        let row = row.one(&state.db).await?;
        let row =
            row.ok_or_else(|| ApiError::not_found("app_not_found", "There is no such app."))?;
        Ok((row.id, row.commit_id))
    }
}

/// The newest output of an app of `project`, which `viewer` may read. Empty if it didn't run since the server
/// started.
pub(crate) async fn app_log_of(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
    which: Which,
) -> ApiResult<String> {
    // First, so that the refusal says nothing about what there is.
    if role_of(&state.db, &project.id, viewer).await?.is_none() {
        return Err(ApiError::forbidden(NO_ROLE));
    }
    let (deployment, commit) = which.find(state, &project.id).await?;
    if let Some(refusal) = log_refusal(state, Some(viewer), &project.id, &commit).await? {
        return Err(ApiError::forbidden(refusal));
    }
    let log = state.apps.as_ref().and_then(|apps| apps.log(deployment));
    Ok(log.unwrap_or_default())
}

/// Stops an app and ends its pause, so that its next visitor starts it.
pub(crate) async fn restart(
    state: &AppState,
    user: &user::Model,
    path: &str,
    which: Which,
) -> ApiResult<ProjectSites> {
    let project = maintained(state, user, path).await?;
    let (deployment, _) = which.find(state, &project.id).await?;
    if let Some(apps) = &state.apps {
        apps.restart(deployment);
    }
    tracing::info!(project = path, user = %user.id, deployment, "restarted an app");
    sites_of(state, user, &project).await
}

/// The apps that have been storing their data for very long and that keep `deployment`, which is online, from starting:
/// earlier runs of it, or other versions of the same environment.
async fn stuck(
    state: &AppState,
    project: &ProjectId,
    deployment: i64,
    production: bool,
) -> Result<Vec<Stuck>, DbErr> {
    let Some(apps) = &state.apps else {
        return Ok(Vec::new());
    };
    let mut stuck = apps.stuck(project.storage_id(), !production);
    if production || stuck.is_empty() {
        return Ok(stuck);
    }
    let same = "SELECT o.id FROM site_deployments d
                    JOIN site_deployments o ON o.environment_id = d.environment_id
                WHERE d.id = ?";
    let same: Vec<i64> = column(&state.db, same, [deployment.into()]).await?;
    stuck.retain(|stuck| same.contains(&stuck.deployment));
    Ok(stuck)
}

/// Ends an app that has been storing its data for very long, so that the next one can start. What isn't stored yet is
/// lost. The audit log says who did that.
pub(crate) async fn end_app(
    state: &AppState,
    user: &user::Model,
    path: &str,
    which: Which,
) -> ApiResult<ProjectSites> {
    let project = maintained(state, user, path).await?;
    let apps = state.apps.as_ref();
    let apps = apps.ok_or_else(|| ApiError::conflict("no_apps", site_apps::REFUSAL))?;
    let production = matches!(which, Which::Production);
    let stuck = match which {
        // Also if production is off by now.
        Which::Production => apps.stuck(project.id.storage_id(), false),
        _ => {
            let (deployment, _) = which.find(state, &project.id).await?;
            stuck(state, &project.id, deployment, false).await?
        }
    };
    if stuck.is_empty() {
        let why = "No app has been storing its data for longer than 10 minutes, so there is nothing to end.";
        return Err(ApiError::conflict("not_stuck", why));
    }
    let environment = match production {
        true => AppEnvironment::Production,
        false => AppEnvironment::Preview,
    };
    // Before the end, so that it is there whatever happens.
    let change = DataChange::GivenUp(environment);
    secrets::record_data(&state.db, &project.id, change, None, &user.id).await?;
    for stuck in stuck {
        tracing::warn!(project = path, user = %user.id, deployment = stuck.deployment, "someone ended an app that was \
             storing its data. What wasn't stored yet is lost");
        apps.give_up(stuck);
    }
    sites_of(state, user, &project).await
}

/// Why the deployment of `commit` failed, as `viewer` may see it. That can show what the build printed, so
/// visitors without an account don't learn it, as with the output of checks. After the first line, that of an
/// app has a part of its log, for those who may read that ([`log_refusal`]).
pub(super) async fn reason_for(
    state: &AppState,
    viewer: Option<&user::Model>,
    project: &ProjectId,
    commit: &str,
    is_app: bool,
    reason: Option<String>,
) -> ApiResult<Option<String>> {
    let (Some(viewer), Some(mut reason)) = (viewer, reason) else {
        return Ok(None);
    };
    let audience = OutputAudience::of(state, project, commit).await?;
    if let Some(refusal) = audience.refusal(&state.db, Some(&viewer.id)).await? {
        return Ok(Some(refusal));
    }
    if is_app
        && let Some(end) = reason.find('\n')
        && role_of(&state.db, project, viewer).await?.is_none()
    {
        reason.truncate(end);
    }
    Ok(Some(reason))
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

/// [`app_access::refusal`] of the `app` of a deployment, as `site_deployments` has it.
async fn refusal_of(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    app: Option<&str>,
    asking: Asking<'_>,
    network: bool,
) -> Result<Option<String>, DbErr> {
    let Some(app) = app else { return Ok(None) };
    let app: App = serde_json::from_str(app).map_err(|err| DbErr::Json(err.to_string()))?;
    app_access::refusal(db, project, &app, asking, network).await
}

/// Refuses to put the `app` of a deployment, as `site_deployments` has it, online in production of `project`
/// without the secrets that it needs, or without a place for its data.
pub(super) async fn check_app(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    app: Option<&str>,
    network: bool,
    disks: Option<&Disks>,
) -> ApiResult<()> {
    let refusal = refusal_of(db, project, app, Asking::Deployment, network).await?;
    refusal.map_or(Ok(()), |refusal| {
        Err(ApiError::conflict("missing_secrets", refusal))
    })?;
    let Some(app) = app else { return Ok(()) };
    let app: App = serde_json::from_str(app).map_err(ApiError::internal)?;
    let refusal = app_data::refusal(db, disks, project, &app, false).await?;
    refusal.map_or(Ok(()), |refusal| {
        Err(ApiError::conflict("no_app_data", refusal))
    })
}

/// Which older site of production to put online, and how.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct RollBack {
    pub deployment: i64,
    /// For an app with data.
    #[serde(default)]
    pub data: RollBackData,
    /// Whether an app with data goes online without a try on a copy of that.
    #[serde(default)]
    pub untried: bool,
}

impl From<i64> for RollBack {
    fn from(deployment: i64) -> Self {
        Self {
            deployment,
            data: RollBackData::Keep,
            untried: false,
        }
    }
}

/// An older site of production that can go online.
pub(super) struct Older {
    pub environment: i64,
    app: Option<App>,
}

/// Looks whether `deployment` can go online again. Not for everyone if it has private inputs that nobody allowed,
/// and no app if this server runs none, or if it can't get its secrets or data.
pub(super) async fn may_roll_back(
    state: &AppState,
    txn: &impl ConnectionTrait,
    user: &user::Model,
    project: &ProjectId,
    deployment: i64,
) -> ApiResult<Older> {
    // Its private inputs, if they are in the way.
    #[derive(FromQueryResult)]
    struct Found {
        environment: i64,
        app: Option<String>,
        closed: bool,
        private_inputs: String,
        open_inputs: String,
    }
    let sql = format!(
        "SELECT e.id AS environment, d.app, {} AS closed, d.private_inputs, e.open_inputs
         FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
             JOIN projects p ON p.id = e.project_id
         WHERE d.id = ? AND d.state = 'ready' AND p.id = ? AND e.proposal_id IS NULL",
        closes("d.private_inputs")
    );
    let of = [deployment.into(), project.as_str().into()];
    let found = Found::find_by_statement(statement(sql, of));
    let found = found.one(txn).await?.ok_or_else(|| {
        ApiError::not_found(
            "deployment_not_found",
            format!("The site has no deployment {deployment} to roll back to."),
        )
    })?;
    if found.app.is_some() && state.apps.is_none() {
        return Err(ApiError::conflict("no_apps", site_apps::REFUSAL));
    }
    let network = site_apps::has_network(state.apps.as_ref());
    let disks = state.apps.as_ref().and_then(Apps::disks);
    check_app(txn, project, found.app.as_deref(), network, disks).await?;
    if found.closed {
        let (inputs, open) = (&found.private_inputs, &found.open_inputs);
        let closing = ClosingInputs::of(txn, Some(user), project, inputs, open).await?;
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
    let app = found.app.as_deref().map(serde_json::from_str).transpose();
    Ok(Older {
        environment: found.environment,
        app: app.map_err(ApiError::internal)?,
    })
}

/// Puts an older site of production online ([`may_roll_back`]), until a push changes the site. An app with data is
/// tried on a copy of it before.
pub(crate) async fn roll_back(
    state: &AppState,
    user: &user::Model,
    path: &str,
    to: impl Into<RollBack>,
) -> ApiResult<ProjectSites> {
    let to = to.into();
    let deployment = to.deployment;
    let project = maintained(state, user, path).await?;
    if addresses(state, &project.id).await?.is_none() {
        return Err(no_site());
    }
    let txn = write_txn(&state.db).await?;
    let older = may_roll_back(state, &txn, user, &project.id, deployment).await?;
    if older.app.is_some_and(|app| app.data) {
        txn.rollback().await?;
        let version = production_app(&state.db, &project.id, Some(deployment)).await?;
        let backup = match to.data {
            RollBackData::Keep => None,
            RollBackData::Before => app_change::before(state, &project.id, deployment).await?,
        };
        let change = Change {
            project: project.clone(),
            version,
            puts_online: Some(user.clone()),
            own_data: to.data == RollBackData::Before && backup.is_none(),
            backup,
            untried: to.untried,
            by: user.id.clone(),
        };
        app_change::start(state, change).await?;
    } else {
        if to.data == RollBackData::Before {
            let why = "This version stores no data.";
            return Err(ApiError::bad_request("no_app_data", why));
        }
        // Also instead of what "Deploy trunk" started.
        put_online(&txn, older.environment, deployment).await?;
        txn.commit().await?;
    }
    tracing::info!(project = path, user = %user.id, deployment, "rolled a site back");
    sites_of(state, user, &project).await
}

/// The app of `deployment` in production of `project`, or that of the one that is online.
pub(super) async fn production_app(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    deployment: Option<i64>,
) -> Result<Option<Deployed>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        nar_id: String,
        store_path: String,
        app: String,
    }
    let sql = "SELECT d.id, d.nar_id, d.store_path, d.app
               FROM site_environments e JOIN site_deployments d ON d.environment_id = e.id
               WHERE e.project_id = ?1 AND e.proposal_id IS NULL AND d.id = coalesce(?2, e.active_id)
                   AND d.state = 'ready' AND d.nar_id IS NOT NULL AND d.app IS NOT NULL";
    let of = [project.as_str().into(), deployment.into()];
    let row = Row::find_by_statement(statement(sql, of)).one(db).await?;
    row.map(|row| {
        Ok(Deployed {
            id: row.id,
            project: project.storage_id(),
            preview: false,
            nar_id: row.nar_id,
            package: row.store_path,
            app: serde_json::from_str(&row.app).map_err(|err| DbErr::Json(err.to_string()))?,
        })
    })
    .transpose()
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
    /// Whether this server runs apps, which can have secrets.
    pub apps: bool,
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
        apps: state.apps.is_some(),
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
    data: RollBackData,
    untried: bool,
) -> ApiResult<ProjectSites> {
    let to = RollBack {
        deployment,
        data,
        untried,
    };
    let sites = roll_back(state, viewer.user(), &path, to).await?;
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

/// The log of the app that is online in production of the project at `path`, or in the preview of `proposal`.
#[treat::rpc(browser)]
pub async fn app_log(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    proposal: Option<i32>,
) -> ApiResult<String> {
    let project = access::readable_path(state, &viewer.user().id, &path).await?;
    let which = Which::of(proposal.map(i64::from));
    app_log_of(state, viewer.user(), &project, which).await
}

/// Restarts the app that is online in production of the project at `path`.
#[treat::rpc(browser)]
pub async fn restart_app(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectSites> {
    restart(state, viewer.user(), &path, Which::Production).await
}

/// Ends the app of production of the project at `path` that has been storing its data for very long. What isn't stored
/// yet is lost.
#[treat::rpc(browser)]
pub async fn end_stuck_app(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectSites> {
    end_app(state, viewer.user(), &path, Which::Production).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_try_needs_data_and_hosts_for_its_network() {
        for config in [
            "[app]\ntry_network = true\n",
            "[app]\ndata = true\ntry_network = true\n",
            "[app]\nhosts = ['api.example.org']\ntry_network = true\n",
            "[app]\ndata = true\nhosts = ['api.example.org']\ntry_network = 1\n",
        ] {
            let why = Config::parse(config).unwrap_err();
            assert!(why.contains("app.try_network"), "{why}");
        }
        let config = "[app]\ndata = true\nhosts = ['api.example.org']\ntry_network = true\n";
        assert!(Config::parse(config).is_ok());
    }

    #[test]
    fn a_config_has_only_known_keys() {
        let config = |package: &str, spa| {
            let package = package.to_owned();
            let app = None;
            Ok(Config { package, spa, app })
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
        let app = |package: &str, command: &[&str], port, health: Option<&str>| Config {
            package: package.to_owned(),
            spa: false,
            app: Some(App {
                command: command.iter().map(|part| (*part).to_owned()).collect(),
                port,
                health: health.map(str::to_owned),
                secrets: BTreeSet::new(),
                hosts: BTreeSet::new(),
                data: false,
                try_network: false,
            }),
        };
        let long = format!("/{}", "x".repeat(MAX_HEALTH_BYTES - 1));
        let parts = vec!["a"; MAX_COMMAND_PARTS];
        let bytes = "a".repeat(MAX_COMMAND_BYTES - 1);
        for (toml, parsed) in [
            ("[app]", app("app", &["bin/app"], 8080, None)),
            (
                "[app]\npackage = 'web'\nport = 1024\nhealth = '/healthz?a=%20'",
                app("web", &["bin/web"], 1024, Some("/healthz?a=%20")),
            ),
            (
                "[app]\ncommand = ['bin/web', '--public', '', '../x']\nport = 65535",
                app("app", &["bin/web", "--public", "", "../x"], 65535, None),
            ),
            (
                &*format!("[app]\ncommand = {parts:?}\nhealth = '{long}'"),
                app("app", &parts, 8080, Some(&long)),
            ),
            (
                &*format!("[app]\ncommand = ['a', '{bytes}']"),
                app("app", &["a", &bytes], 8080, None),
            ),
        ] {
            assert_eq!(Config::parse(toml), Ok(parsed), "{toml}");
        }
        // A set, so that another order is no other app.
        let names: Vec<String> = (0..MAX_SECRETS).map(|n| format!("KEY_{n}")).collect();
        let secrets = |names: &[String]| {
            let config = Config::parse(&format!("[app]\nsecrets = {names:?}"));
            config.map(|config| config.app.unwrap().secrets)
        };
        assert_eq!(secrets(&names), Ok(names.iter().cloned().collect()));
        assert_eq!(secrets(&[]), Ok(BTreeSet::new()));
        let hosts = |toml: &str| {
            let config = Config::parse(&format!("[app]\n{toml}"));
            config.map(|config| Vec::from_iter(config.app.unwrap().hosts))
        };
        let named = hosts("hosts = ['b.example', 'A.example.', 'a.example', 'a.example:5432']");
        let expected = ["a.example", "a.example:5432", "b.example"].map(str::to_owned);
        assert_eq!(named, Ok(expected.to_vec()));
        // Without hosts, the port is free.
        assert_eq!(hosts("port = 3128"), Ok(vec![]));
        assert_eq!(
            hosts("port = 5433\nhosts = ['a.example:5432']"),
            Ok(vec!["a.example:5432".to_owned()])
        );
        let port = "`app.port` must be a number from 1024 to 65535.";
        let health = "`app.health` must be the path of a URL such as `/healthz`, at most 1 KiB and without `#`.";
        let program = "`app.command` must be a list that starts with a relative path without `..`.";
        let limit = "`app.command` must be at most 64 strings with 8 KiB together.";
        let secrets = "`app.secrets` must be a list of at most 16 names like `API_KEY`, none that an app has anyway.";
        let hosts = "`app.hosts` must be a list of at most 16 hosts.";
        let taken = "`app.port` must be neither 3128 nor the port of one of `app.hosts`, which the app reaches there.";
        for (toml, refusal) in [
            ("[app]\nhosts = 'a.example'", hosts),
            ("[app]\nhosts = [1]", hosts),
            (
                &*format!("[app]\nhosts = {:?}", ["a.example"; MAX_HOSTS + 1]),
                hosts,
            ),
            (
                "[app]\nhosts = ['*.example.com']",
                "`*.example.com` in `app.hosts` must be an exact name or address with an optional port, such as \
                 `api.example.com` or `db.example.com:5432`.",
            ),
            (
                "[app]\nhosts = ['1.1.1.1:5432']",
                "`1.1.1.1:5432` in `app.hosts` must be a name, not an address, for a port other than 80 and 443.",
            ),
            ("[app]\nhosts = ['a.example']\nport = 3128", taken),
            ("[app]\nport = 5432\nhosts = ['a.example:5432']", taken),
            ("[app]\n[site]", "use `site` or `app`, not both."),
            ("app = 1", "`app` must be a table."),
            ("[app]\nmemory = 1", "unknown key `app.memory`."),
            ("[app]\npackage = 1", "`app.package` must be a string."),
            ("[app]\nsecrets = 'KEY'", secrets),
            ("[app]\nsecrets = [1]", secrets),
            ("[app]\nsecrets = ['A-B']", secrets),
            ("[app]\nsecrets = ['KEY', 'PORT']", secrets),
            (
                &*format!("[app]\nsecrets = {:?}", ["KEY"; MAX_SECRETS + 1]),
                secrets,
            ),
            ("[app]\nport = 1023", port),
            ("[app]\nport = 65536", port),
            ("[app]\nport = '8080'", port),
            ("[app]\nhealth = 'healthz'", health),
            ("[app]\nhealth = '/a b'", health),
            ("[app]\nhealth = '/a#b'", health),
            ("[app]\nhealth = '/<a>'", health),
            ("[app]\nhealth = '/é'", health),
            (&*format!("[app]\nhealth = '{long}x'"), health),
            (
                "[app]\ncommand = 'bin/web'",
                "`app.command` must be a list of strings.",
            ),
            ("[app]\ncommand = []", program),
            ("[app]\ncommand = ['']", program),
            ("[app]\ncommand = ['/bin/sh']", program),
            ("[app]\ncommand = ['bin/../../x']", program),
            ("[app]\npackage = '../x'", program),
            (
                "[app]\ncommand = ['a', \"b\\u0000\"]",
                "`app.command` must be a list of strings without NUL.",
            ),
            (&*format!("[app]\ncommand = ['{bytes}', 'aa']"), limit),
            (
                &*format!("[app]\ncommand = {:?}", [&parts[..], &["a"]].concat()),
                limit,
            ),
        ] {
            let refusal = format!("`shelter.toml`: {refusal}");
            assert_eq!(Config::parse(toml), Err(refusal), "{toml}");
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
