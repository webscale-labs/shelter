//! What the apps of a project get from it: its secrets, which are apart for production and for previews.
//!
//! `shelter.toml` names the secrets that an app needs. The settings have their values, for each
//! [`AppEnvironment`]. An app gets those of its own environment and nothing falls back to the other one.
//! [`take`] alone reads the values, and only once the audit log has it. The secrets of effects and input fetches
//! are in another table ([`secrets`]), so that no query can give an app one of theirs, or them one of an app.
//!
//! A program keeps what it got when it started. So each run of an app has a [`Stamp`], and ends once the app
//! would get something else.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

use anyhow::Context as _;
use chrono::{DateTime, NaiveTime, Utc};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbErr,
    EntityTrait as _, FromQueryResult, IntoActiveModel as _, QueryFilter as _, QueryOrder as _,
    Set,
};
use serde::{Deserialize, Serialize};
use shelter_effects::app::{
    App, Disk, Provided, Reachable, Token, TokenUse, file_variable, is_secret_name,
};
use shelter_proto::host_pattern::split_pattern;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::app_hosts;
use crate::server::auth::SignedIn;
use crate::server::ci_runners::mint_token;
use crate::server::db::write_txn;
use crate::server::entities::{project, project_app_secret, secret_audit_event, user};
use crate::server::enums::{AppEnvironment, ProjectSecretKind};
use crate::server::error::{ApiError, ApiResult};
use crate::server::num::saturating_i64;
use crate::server::proposals::dto::{PreviewData, PreviewHost};
use crate::server::query::{column, exists, scalar, statement};
use crate::server::secrets::{self, AccessChange, SecretVault, Subject};
use crate::server::site_apps;
use crate::server::site_previews::{self, all_pushed};
use crate::server::sites::{self, ClosingInputs, closed_input};
use crate::server::typeid::{ProjectAppHostId, ProjectAppSecretId, ProjectId, SecretAuditId};

/// The names of secrets that the apps of a project can have.
const MAX_NAMES: usize = 32;

/// The bytes of the secrets of an environment together: 16 KiB. While an app runs, this process looks for them in
/// its output, which takes up to 300 bytes of memory for each.
const MAX_VALUE_BYTES: usize = 16 << 10;

/// Whose app it is.
#[derive(Clone, Debug)]
pub enum Version {
    /// That of the deployment with this ID.
    Deployment { id: i64, preview: bool },
    /// That of a deployment of production, which is only tried on a copy of its data.
    Trial {
        id: i64,
        /// Whether it is online.
        online: bool,
    },
    /// That of a commit of trunk, for production, before it is stored.
    Trunk { project: ProjectId, commit: String },
}

/// A query that gives a row for each app, with the names of the secrets and hosts that it needs, and its values.
type Askers = (String, Vec<sea_orm::Value>);

/// The apps of the `deployments`, a JSON list of IDs.
///
/// A preview gets its secrets and hosts only if [`all_pushed`], whoever approved it, and only if everyone may read
/// what it was built from, as someone could else make it show an input that they can't read. Or it gets those that
/// a maintainer [`Allowed`] its commit. Either way only from a builder that may have secrets, as production.
fn deployed(deployments: String) -> Askers {
    let sql = format!(
        "SELECT d.id, e.project_id, d.commit_id,
             CASE WHEN e.proposal_id IS NULL THEN 'production' ELSE 'preview' END AS environment,
             coalesce(json_extract(d.app, '$.secrets'), '[]') AS names,
             coalesce(json_extract(d.app, '$.hosts'), '[]') AS hosts, d.lacked_hosts AS lacked,
             coalesce(json_extract(d.app, '$.data'), 0) AS data,
             e.proposal_id IS NULL OR {} AS pushed, e.proposal_id IS NULL OR NOT {} AS open,
             e.proposal_id IS NULL OR d.trusted_build AS built,
             CASE WHEN d.allowed_access IS NULL OR {} THEN '{{}}' ELSE d.allowed_access END AS allowed
         FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
             JOIN projects p ON p.id = e.project_id
         WHERE d.id IN (SELECT value FROM json_each(?))",
        all_pushed("d.commit_id"),
        closed_input("d.private_inputs"),
        closed_input(
            "(SELECT json_group_array(value) FROM json_each(d.private_inputs)
              WHERE value NOT IN (SELECT value FROM json_each(d.allowed_access, '$.inputs')))"
        )
    );
    (sql, vec![deployments.into()])
}

impl Version {
    fn is_preview(&self) -> bool {
        matches!(self, Self::Deployment { preview: true, .. })
    }

    /// The query for its app, with one row.
    fn asker(&self, app: &App) -> Askers {
        match self {
            Self::Deployment { id, .. } | Self::Trial { id, .. } => {
                deployed(serde_json::json!([id]).to_string())
            }
            Self::Trunk { project, commit } => {
                let sql =
                    "SELECT 0 AS id, ? AS project_id, ? AS commit_id, 'production' AS environment,
                               ? AS names, ? AS hosts, '[]' AS lacked, 0 AS data, 1 AS pushed, 1 AS open, 1 AS built,
                               '{}' AS allowed";
                let names = serde_json::json!(app.secrets).to_string();
                let hosts = serde_json::json!(app.hosts).to_string();
                let of = [project.as_str(), commit, &names, &hosts];
                (sql.to_owned(), of.map(Into::into).into())
            }
        }
    }
}

/// The query for `columns` of the secrets `s` that the apps `a` of the query `askers` get.
fn given(askers: &str, columns: &str) -> String {
    format!(
        "SELECT {columns} FROM ({askers}) a JOIN project_app_secrets s
             ON a.built AND ((a.pushed AND a.open)
                     OR s.id IN (SELECT value FROM json_each(a.allowed, '$.secrets')))
                 AND s.project_id = a.project_id AND s.environment = a.environment
                 AND s.name IN (SELECT value FROM json_each(a.names))
         ORDER BY s.name"
    )
}

/// The query for `columns` of the hosts `h` that the apps `a` of the query `askers` may reach. A word of a
/// maintainer counts for no private address that they weren't shown.
fn reachable(askers: &str, columns: &str) -> String {
    format!(
        "SELECT {columns} FROM ({askers}) a JOIN project_app_hosts h
             ON a.built AND ((a.pushed AND a.open)
                     OR EXISTS (SELECT 1 FROM json_each(a.allowed, '$.hosts') shown
                         WHERE shown.value ->> 'id' = h.id
                             AND (shown.value ->> 'allow_private' OR NOT h.allow_private)))
                 AND h.project_id = a.project_id AND h.environment = a.environment
                 AND h.host IN (SELECT value FROM json_each(a.hosts))
         ORDER BY h.host"
    )
}

/// A secret that an app names, in one environment.
#[derive(FromQueryResult)]
struct NamedSecret {
    id: ProjectAppSecretId,
    name: String,
    kind: ProjectSecretKind,
}

impl NamedSecret {
    /// Those of the secrets `names`, a JSON list, that `project` has in `environment`, by name.
    async fn all(
        db: &impl ConnectionTrait,
        project: &ProjectId,
        environment: AppEnvironment,
        names: &str,
    ) -> Result<Vec<Self>, DbErr> {
        let sql = "SELECT id, name, kind FROM project_app_secrets
                   WHERE project_id = ? AND environment = ? AND name IN (SELECT value FROM json_each(?))
                   ORDER BY name";
        let of = [project.as_str(), environment.into(), names].map(Into::into);
        Self::find_by_statement(statement(sql, of)).all(db).await
    }
}

/// A host that an app names, in one environment.
#[derive(FromQueryResult)]
struct NamedHost {
    id: ProjectAppHostId,
    host: String,
    allow_private: bool,
    environment: AppEnvironment,
}

impl NamedHost {
    /// Those of `hosts`, a JSON list, that `project` has in some environment, by name.
    async fn all(
        db: &impl ConnectionTrait,
        project: &ProjectId,
        hosts: &str,
    ) -> Result<Vec<Self>, DbErr> {
        let sql = "SELECT id, host, allow_private, environment FROM project_app_hosts
                   WHERE project_id = ? AND host IN (SELECT value FROM json_each(?)) ORDER BY host";
        let of = [project.as_str(), hosts].map(Into::into);
        Self::find_by_statement(statement(sql, of)).all(db).await
    }
}

/// What a maintainer allowed one commit of a preview, as `site_deployments.allowed_access` has it.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Allowed {
    /// The secrets that they were shown. One that is deleted and saved again is another one, whatever its name.
    pub secrets: Vec<ProjectAppSecretId>,
    /// The hosts, in the same way.
    pub hosts: Vec<AllowedHost>,
    /// The private inputs that they were shown, as `site_deployments.private_inputs` has them. With another one
    /// that not everyone may read, the commit gets nothing.
    pub inputs: Vec<String>,
}

/// A host that a maintainer allowed.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AllowedHost {
    pub id: ProjectAppHostId,
    /// Whether they were shown that it may lead to a private address.
    pub allow_private: bool,
}

/// What an app got.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    /// Each with its version.
    secrets: Vec<(ProjectAppSecretId, i32)>,
    /// Each with whether it may lead to a private address.
    hosts: Vec<(ProjectAppHostId, bool)>,
    /// The name and size of the disk with production's data.
    disk: Option<(String, i64)>,
}

impl Stamp {
    pub fn with_disk(self, disk: &Disk) -> Self {
        let name = disk.path.file_name().unwrap_or_default();
        let name = name.to_string_lossy().into_owned();
        Self {
            disk: Some((name, disk.size_mib.into())),
            ..self
        }
    }
}

/// The stamps of `askers` now, by the ID of the deployment. One that gets nothing has none.
async fn stamps(
    db: &impl ConnectionTrait,
    (askers, values): Askers,
) -> Result<HashMap<i64, Stamp>, DbErr> {
    #[derive(FromQueryResult)]
    struct Secret {
        deployment: i64,
        id: ProjectAppSecretId,
        version: i32,
    }
    #[derive(FromQueryResult)]
    struct Host {
        deployment: i64,
        id: ProjectAppHostId,
        allow_private: bool,
    }
    #[derive(FromQueryResult)]
    struct StoredData {
        deployment: i64,
        disk: String,
        size_mib: i64,
    }
    let sql = given(&askers, "a.id AS deployment, s.id, s.version");
    let secrets = Secret::find_by_statement(statement(sql, values.clone()));
    let sql = reachable(&askers, "a.id AS deployment, h.id, h.allow_private");
    let hosts = Host::find_by_statement(statement(sql, values.clone()));
    let sql = format!(
        "SELECT a.id AS deployment, s.disk, s.size_mib FROM ({askers}) a JOIN project_app_data s
             ON a.data AND a.environment = 'production' AND s.project_id = a.project_id"
    );
    let disks = StoredData::find_by_statement(statement(sql, values));
    let mut stamps: HashMap<i64, Stamp> = HashMap::new();
    for data in disks.all(db).await? {
        let stamp = stamps.entry(data.deployment).or_default();
        stamp.disk = Some((data.disk, data.size_mib));
    }
    for secret in secrets.all(db).await? {
        let stamp = stamps.entry(secret.deployment).or_default();
        stamp.secrets.push((secret.id, secret.version));
    }
    for host in hosts.all(db).await? {
        let stamp = stamps.entry(host.deployment).or_default();
        stamp.hosts.push((host.id, host.allow_private));
    }
    Ok(stamps)
}

/// Those of the deployments `running` that are online and whose app would get now what its stamp says. One
/// without a stamp got nothing yet.
pub async fn online(
    db: &DatabaseConnection,
    running: &[(i64, Option<Stamp>)],
) -> Result<HashSet<i64>, DbErr> {
    let ids: Vec<i64> = running.iter().map(|(id, _)| *id).collect();
    let mut online = sites::online(db, &ids).await?;
    let stamped: HashMap<i64, &Stamp> = (running.iter())
        .filter_map(|(id, stamp)| Some((*id, stamp.as_ref()?)))
        .collect();
    if stamped.is_empty() {
        return Ok(online);
    }
    let ids: Vec<&i64> = stamped.keys().collect();
    let now = stamps(db, deployed(serde_json::json!(ids).to_string())).await?;
    let nothing = Stamp::default();
    online.retain(|id| {
        let now = now.get(id).unwrap_or(&nothing);
        stamped.get(id).is_none_or(|stamp| *stamp == now)
    });
    Ok(online)
}

/// Whether the `app` of `version` would get now what `stamp` says.
pub async fn is_current(
    db: &DatabaseConnection,
    app: &App,
    version: &Version,
    stamp: &Stamp,
) -> Result<bool, DbErr> {
    let now = stamps(db, version.asker(app)).await?;
    let mut now = now.into_values().next().unwrap_or_default();
    if let Version::Trial { .. } = version {
        // It has only a copy.
        now.disk = None;
    }
    Ok(now == *stamp)
}

/// A row of [`Askers`].
#[derive(FromQueryResult)]
struct Asker {
    project_id: ProjectId,
    commit_id: String,
    environment: AppEnvironment,
    names: String,
    hosts: String,
    lacked: String,
    pushed: bool,
    open: bool,
    built: bool,
    allowed: String,
}

impl Asker {
    async fn find(
        db: &impl ConnectionTrait,
        askers: &str,
        values: Vec<sea_orm::Value>,
    ) -> anyhow::Result<Self> {
        let asker = Self::find_by_statement(statement(askers, values));
        (asker.one(db).await?).context("the deployment of the app is gone")
    }
}

/// What an app gets when it starts.
#[derive(Clone, Debug, Default)]
pub struct Access {
    pub provided: Provided,
    /// What the log of the app says of the secrets and hosts that it doesn't get.
    pub notes: Vec<String>,
    /// `None` if the app needs none.
    pub stamp: Option<Stamp>,
    /// Whose uses of HTTP secrets the audit log counts. `None` if the app needs none.
    pub consumer: Option<Consumer>,
}

/// The app of a commit, for the audit log.
#[derive(Clone, Debug)]
pub struct Consumer {
    project: ProjectId,
    commit: String,
    environment: AppEnvironment,
}

/// What the `app` of `version` gets now. The audit log has it then. The inner error says to people why it can't
/// start.
pub async fn take(
    db: &DatabaseConnection,
    vault: &SecretVault,
    app: &App,
    version: &Version,
    network: bool,
) -> anyhow::Result<Result<Access, String>> {
    #[derive(FromQueryResult)]
    struct Secret {
        id: ProjectAppSecretId,
        version: i32,
        name: String,
        kind: ProjectSecretKind,
        header_name: Option<String>,
        allowed_hosts: String,
        ciphertext: Vec<u8>,
    }
    #[derive(FromQueryResult)]
    struct Host {
        id: ProjectAppHostId,
        host: String,
        allow_private: bool,
    }
    let mut access = Access::default();
    access.provided.preview = version.is_preview();
    if !app.asks() {
        return Ok(Ok(access));
    }
    let txn = write_txn(db).await?;
    let (askers, values) = version.asker(app);
    let asker = Asker::find(&txn, &askers, values.clone()).await?;
    if asker.environment == AppEnvironment::Production {
        let lacked: Vec<String> = serde_json::from_str(&asker.lacked)?;
        let asking = match version {
            Version::Trunk { .. } => Asking::Trunk,
            // It is about to go online, by the rules for that.
            Version::Trial { online: false, .. } => Asking::Deployment,
            Version::Deployment { .. } | Version::Trial { .. } => {
                Asking::Online { lacked: &lacked }
            }
        };
        let refusal = refusal(&txn, &asker.project_id, app, asking, network);
        if let Some(refusal) = refusal.await? {
            return Ok(Err(refusal));
        }
    }
    let known = &asker.names;
    let known = NamedSecret::all(&txn, &asker.project_id, asker.environment, known).await?;
    let mut hosts = NamedHost::all(&txn, &asker.project_id, &asker.hosts).await?;
    hosts.retain(|host| host.environment == asker.environment);
    let consumer = Consumer {
        project: asker.project_id.clone(),
        commit: asker.commit_id.clone(),
        environment: asker.environment,
    };
    let columns = "s.id, s.version, s.name, s.kind, s.header_name, s.allowed_hosts, s.ciphertext";
    let secrets = statement(given(&askers, columns), values.clone());
    let secrets = Secret::find_by_statement(secrets);
    let mut stamp = Stamp::default();
    let mut got = BTreeSet::new();
    for secret in secrets.all(&txn).await? {
        stamp.secrets.push((secret.id, secret.version));
        if !is_usable(secret.kind, network) {
            continue;
        }
        let row = bound_to(&asker.project_id, asker.environment, &secret.name);
        let value = secrets::decrypt_text(vault, &row, &secret.ciphertext)?;
        count(&txn, &consumer, START, &secret.name, ("", 0), 1).await?;
        got.insert(secret.name.clone());
        if secret.kind == ProjectSecretKind::File {
            access.provided.files.insert(secret.name, value);
            continue;
        }
        access.provided.tokens.push(Token {
            name: secret.name,
            header: secret.header_name.context("it has no header")?,
            placeholder: mint_token("shlsec_")?,
            value,
            hosts: serde_json::from_str(&secret.allowed_hosts)?,
        });
    }
    let sql = reachable(&askers, "h.id, h.host, h.allow_private");
    let mut reached = Vec::new();
    for host in Host::find_by_statement(statement(sql, values))
        .all(&txn)
        .await?
    {
        stamp.hosts.push((host.id, host.allow_private));
        if network {
            access.provided.hosts.push(Reachable {
                host: host.host.clone(),
                allow_private: host.allow_private,
            });
        }
        reached.push(host.host);
    }
    if let Version::Deployment { id, preview: false } = version
        && !access.provided.hosts.is_empty()
    {
        // It has them now, so from now on it doesn't start without them.
        let had = "UPDATE site_deployments SET lacked_hosts = (
                       SELECT json_group_array(value) FROM json_each(lacked_hosts)
                       WHERE value NOT IN (SELECT value FROM json_each(?)))
                   WHERE id = ? AND lacked_hosts <> '[]'";
        let of = [serde_json::json!(reached).to_string().into(), (*id).into()];
        txn.execute_raw(statement(had, of)).await?;
    }
    txn.commit().await?;
    access.stamp = Some(stamp);
    access.consumer = Some(consumer);
    let some = asker.allowed != "{}";
    let refusals = [
        (
            asker.pushed || some,
            "not every push to its proposal is by someone with a role in the project",
        ),
        (
            asker.open || some,
            "not everyone may read all that it was built from",
        ),
        (asker.built, "a runner built it that may not have it"),
    ];
    let refusals = refusals.iter().filter(|(fine, _)| !fine);
    let refusals = refusals.map(|(_, why)| format!("This preview gets no preview data, as {why}."));
    access.notes.extend(refusals);
    if access.notes.is_empty() {
        let is_known = |name: &&String| known.iter().any(|secret| secret.name == **name);
        let unknown = app.secrets.iter().filter(|name| !is_known(name));
        let is_open = |name: &&String| hosts.iter().any(|host| host.host == **name);
        let blocked = app.hosts.iter().filter(|name| !is_open(name));
        let (usable, offline): (Vec<&NamedSecret>, _) =
            (known.iter()).partition(|secret| is_usable(secret.kind, network));
        let refused = usable.iter().map(|secret| &secret.name);
        let refused = refused.filter(|name| !got.contains(*name));
        let refused_hosts = hosts.iter().map(|host| &host.host);
        let refused_hosts = refused_hosts.filter(|host| !reached.contains(host));
        let offline = offline.iter().map(|secret| &secret.name);
        let offline = offline.chain(reached.iter().filter(|_| !network));
        let tokens = access.provided.tokens.iter();
        let idle = tokens.filter(|token| token.destinations(&access.provided.hosts).is_empty());
        let whose = match asker.environment {
            AppEnvironment::Production => "Production",
            AppEnvironment::Preview => "Previews",
        };
        let notes = [
            (format!("{whose} have no value for"), listed(unknown)),
            (format!("{whose} may not reach"), listed(blocked)),
            (
                "No maintainer allowed this preview".to_owned(),
                listed(refused.chain(refused_hosts)),
            ),
            (
                format!("{NO_NETWORK} The app starts without"),
                listed(offline),
            ),
            (
                "The app reaches no host that may get".to_owned(),
                listed(idle.map(|token| &token.name)),
            ),
        ];
        let notes = notes.iter().filter(|(_, names)| !names.is_empty());
        access.notes = notes
            .map(|(what, names)| format!("{what} {names}."))
            .collect();
    }
    Ok(Ok(access))
}

/// The preview data of `deployment`, one of a proposal, as the maintainer `viewer` sees it, and the word that allows
/// it. `None` if its app needs none that previews have and that an app can get, or gets it without a word of anyone.
pub(super) async fn preview_data(
    db: &impl ConnectionTrait,
    viewer: &user::Model,
    deployment: i64,
    network: bool,
) -> ApiResult<Option<(PreviewData, Allowed)>> {
    let (askers, values) = deployed(serde_json::json!([deployment]).to_string());
    let asker = Asker::find(db, &askers, values).await;
    let asker = asker.map_err(ApiError::internal)?;
    if asker.pushed && asker.open {
        return Ok(None);
    }
    let project = &asker.project_id;
    let mut secrets = NamedSecret::all(db, project, asker.environment, &asker.names).await?;
    secrets.retain(|secret| is_usable(secret.kind, network));
    let mut hosts = NamedHost::all(db, project, &asker.hosts).await?;
    hosts.retain(|host| host.environment == asker.environment);
    if secrets.is_empty() && hosts.is_empty() {
        return Ok(None);
    }
    let given: Allowed = serde_json::from_str(&asker.allowed).map_err(ApiError::internal)?;
    let names = secrets.iter().map(|secret| secret.name.clone()).collect();
    let allowed = (secrets.iter()).filter(|secret| given.secrets.contains(&secret.id));
    let allowed = allowed.map(|secret| secret.name.clone()).collect();
    let covers = |shown: &AllowedHost, host: &NamedHost| {
        shown.id == host.id && (shown.allow_private || !host.allow_private)
    };
    let allowed_hosts =
        (hosts.iter()).filter(|host| given.hosts.iter().any(|shown| covers(shown, host)));
    let allowed_hosts = allowed_hosts.map(|host| host.host.clone()).collect();
    let inputs = "SELECT private_inputs FROM site_deployments WHERE id = ?";
    let inputs: Option<String> = scalar(db, inputs, [deployment.into()]).await?;
    let inputs = inputs.unwrap_or_default();
    let inputs = ClosingInputs::of(db, Some(viewer), project, &inputs, "[]").await?;
    let word = Allowed {
        secrets: secrets.into_iter().map(|secret| secret.id).collect(),
        hosts: (hosts.iter())
            .map(|host| AllowedHost {
                id: host.id.clone(),
                allow_private: host.allow_private,
            })
            .collect(),
        inputs: inputs.ids,
    };
    let hosts = hosts.into_iter().map(|host| PreviewHost {
        host: host.host,
        allow_private: host.allow_private,
    });
    let mut data = PreviewData {
        names,
        hosts: hosts.collect(),
        allowed,
        allowed_hosts,
        outsiders: Vec::new(),
        unknown_changes: false,
        private_inputs: inputs.named,
        hidden_inputs: inputs.hidden,
        untrusted_build: !asker.built,
        network,
    };
    if !asker.pushed {
        (data.outsiders, data.unknown_changes) = site_previews::outsiders(db, deployment).await?;
    }
    Ok(Some((data, word)))
}

/// What the value of a secret of apps is encrypted for: its row, and no other one.
pub(crate) fn bound_to(project: &ProjectId, environment: AppEnvironment, name: &str) -> String {
    format!("{project}/{}/{name}", <&str>::from(environment))
}

/// Whether an app can use a secret of this `kind` on a server that gives apps a `network` or not.
fn is_usable(kind: ProjectSecretKind, network: bool) -> bool {
    network || kind == ProjectSecretKind::File
}

/// The `action` in the audit log of an app that got a secret.
const START: &str = "app_start";

/// That of an app whose HTTP secret went to a host.
const USE: &str = "app_use";

/// Counts more in the row of today.
pub(crate) const COUNT_MORE: &str = "UPDATE secret_audit_events SET hit_count = hit_count + ?
    WHERE project_id = ? AND action = ? AND commit_id = ? AND environment = ? AND secret_name = ?
        AND host = ? AND port = ? AND created_at >= ?";

/// Writes to the audit log that `action` happened `times` with the secret `name` of the app `consumer`, and with
/// this host and port. One row has the sum of a day.
async fn count(
    txn: &impl ConnectionTrait,
    consumer: &Consumer,
    action: &str,
    name: &str,
    (host, port): (&str, u16),
    times: u64,
) -> Result<(), DbErr> {
    let times = saturating_i64(times);
    let now = Utc::now();
    let day = now.date_naive().and_time(NaiveTime::MIN).and_utc();
    let of = [
        times.into(),
        consumer.project.as_str().into(),
        action.into(),
        consumer.commit.as_str().into(),
        <&str>::from(consumer.environment).into(),
        name.into(),
        host.into(),
        i32::from(port).into(),
        day.into(),
    ];
    let again = txn.execute_raw(statement(COUNT_MORE, of)).await?;
    if again.rows_affected() > 0 {
        return Ok(());
    }
    secret_audit_event::ActiveModel {
        id: Set(SecretAuditId::new()),
        project_id: Set(consumer.project.clone()),
        secret_name: Set(name.to_owned()),
        host: Set(host.to_owned()),
        port: Set(port.into()),
        action: Set(action.to_owned()),
        hit_count: Set(times),
        created_at: Set(now),
        commit_id: Set(Some(consumer.commit.clone())),
        environment: Set(Some(consumer.environment)),
        ..Default::default()
    }
    .insert(txn)
    .await?;
    Ok(())
}

/// Adds to the audit log how often the app `consumer` used its HTTP secrets.
pub async fn record_uses(
    db: &DatabaseConnection,
    consumer: &Consumer,
    uses: &[TokenUse],
) -> Result<(), DbErr> {
    let txn = write_txn(db).await?;
    for used in uses {
        let (host, port) = split_pattern(&used.host);
        let to = (host, port.unwrap_or_default());
        count(&txn, consumer, USE, &used.name, to, used.count).await?;
    }
    txn.commit().await
}

/// Why no app with an HTTP secret, or with a host that production may reach, starts there without
/// `--apps-network`.
const NO_NETWORK: &str = "This server gives apps no network.";

/// Which app of production asks for secrets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asking<'a> {
    /// That of the commit that trunk has now.
    Trunk,
    /// That of a deployment that is to go online.
    Deployment,
    /// That of the deployment that is online, and that production `lacked` these hosts for when it went there.
    Online { lacked: &'a [String] },
}

/// Why `app` can't start in production of `project`, for people: it needs secrets or hosts that it can't get. A
/// host that only previews may reach doesn't keep it from going online, as `shelter.toml` has one list for both.
/// Once it is there, only a host that production has lost since stops it, and not a change of what previews have.
pub async fn refusal(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    app: &App,
    asking: Asking<'_>,
    network: bool,
) -> Result<Option<String>, DbErr> {
    if !app.asks() {
        return Ok(None);
    }
    let names = serde_json::json!(app.secrets).to_string();
    let secrets = NamedSecret::all(db, project, AppEnvironment::Production, &names).await?;
    let hosts = NamedHost::all(db, project, &serde_json::json!(app.hosts).to_string()).await?;
    let quoted = |name: &String| format!("`{name}`");
    let no_secrets: Vec<String> = (app.secrets.iter())
        .filter(|name| !secrets.iter().any(|secret| secret.name == **name))
        .map(quoted)
        .collect();
    let is_live = |host: &NamedHost| host.environment == AppEnvironment::Production;
    let is_fine = |name: &String| match asking {
        Asking::Trunk | Asking::Deployment => hosts.iter().any(|host| host.host == *name),
        Asking::Online { lacked } => {
            lacked.contains(name) || hosts.iter().any(|host| is_live(host) && host.host == *name)
        }
    };
    let no_hosts: Vec<&String> = app.hosts.iter().filter(|name| !is_fine(name)).collect();
    let mut reasons = Vec::new();
    let missing = no_secrets.len() + no_hosts.len();
    if missing > 0 {
        let (whose, then) = match asking {
            Asking::Trunk => ("Trunk", " and then deploy trunk"),
            Asking::Deployment | Asking::Online { .. } => ("This version", ""),
        };
        let who = match no_hosts.iter().any(|host| app_hosts::needs_admin(host)) {
            true => "server admin",
            false => "maintainer",
        };
        let kinds = [
            ("secret", no_secrets),
            ("host", no_hosts.into_iter().map(quoted).collect()),
        ];
        let kinds = kinds.iter().filter(|(_, names)| !names.is_empty());
        let kinds = kinds.map(|(kind, names)| {
            let s = if names.len() == 1 { "" } else { "s" };
            format!("the {kind}{s} {}", listed(names))
        });
        let kinds: Vec<String> = kinds.collect();
        let them = if missing == 1 { "it" } else { "them" };
        reasons.push(format!(
            "{whose} asks for {}, which this project doesn't allow its app. A {who} can allow {them} in the \
             settings{then}.",
            kinds.join(" and ")
        ));
    }
    let is_offline = |secret: &NamedSecret| !is_usable(secret.kind, network);
    if secrets.iter().any(is_offline) || (!network && hosts.iter().any(is_live)) {
        reasons.push(NO_NETWORK.to_owned());
    }
    Ok((!reasons.is_empty()).then(|| reasons.join(" ")))
}

/// `A`, `A and B`, or `A, B and C`.
fn listed<'a>(names: impl IntoIterator<Item = &'a String>) -> String {
    let names: Vec<&str> = names.into_iter().map(String::as_str).collect();
    match &names[..] {
        [others @ .., last] if !others.is_empty() => format!("{} and {last}", others.join(", ")),
        _ => names.concat(),
    }
}

/// A secret of the apps of a project, without its value.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppSecretSummary {
    pub name: String,
    pub environment: AppEnvironment,
    pub kind: ProjectSecretKind,
    pub header_name: Option<String>,
    pub allowed_hosts: Vec<String>,
    pub version: i32,
    pub updated_at: DateTime<Utc>,
}

impl AppSecretSummary {
    fn of(row: project_app_secret::Model) -> ApiResult<Self> {
        Ok(Self {
            name: row.name,
            environment: row.environment,
            kind: row.kind,
            header_name: row.header_name,
            allowed_hosts: serde_json::from_value(row.allowed_hosts).map_err(ApiError::internal)?,
            version: row.version,
            updated_at: row.updated_at,
        })
    }
}

/// A new secret of the apps of a project, or a new value for one.
#[treat::schema]
#[derive(Clone)]
pub struct UpsertAppSecret {
    pub name: String,
    pub environment: AppEnvironment,
    /// `http_header` or `file`.
    pub kind: ProjectSecretKind,
    /// The header of an HTTP secret. Without one, it is `authorization`.
    pub header_name: Option<String>,
    /// Where an HTTP secret may go.
    pub allowed_hosts: Vec<String>,
    #[form(sensitive)]
    pub value: String,
}

impl fmt::Debug for UpsertAppSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpsertAppSecret")
            .field("name", &self.name)
            .field("environment", &self.environment)
            .field("kind", &self.kind)
            .field("header_name", &self.header_name)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// The project at `path`, whose secrets `caller` may change.
async fn maintained(
    state: &AppState,
    caller: &user::Model,
    path: &str,
) -> ApiResult<project::Model> {
    let refusal = "Only project maintainers may manage the secrets of its apps";
    access::maintained(state, caller, path, refusal).await
}

/// The secrets of the apps of the project at `path`, by name.
pub(crate) async fn list(
    state: &AppState,
    caller: &user::Model,
    path: &str,
) -> ApiResult<Vec<AppSecretSummary>> {
    let project = maintained(state, caller, path).await?;
    let rows = project_app_secret::Entity::find()
        .filter(project_app_secret::Column::ProjectId.eq(project.id))
        .order_by_asc(project_app_secret::Column::Name)
        .order_by_asc(project_app_secret::Column::Environment)
        .all(&state.db);
    rows.await?.into_iter().map(AppSecretSummary::of).collect()
}

pub(crate) async fn upsert(
    state: &AppState,
    caller: &user::Model,
    path: &str,
    input: UpsertAppSecret,
) -> ApiResult<AppSecretSummary> {
    let project = maintained(state, caller, path).await?;
    if state.apps.is_none() {
        return Err(ApiError::conflict("no_apps", site_apps::REFUSAL));
    }
    if project.parent_id.is_some() {
        return Err(sites::no_site());
    }
    let name = input.name.trim();
    if !is_secret_name(name) {
        return Err(ApiError::bad_request(
            "bad_secret_name",
            "The name must have at most 64 letters, digits and underscores, start with no digit, and be none \
             that an app has anyway, such as PORT.",
        ));
    }
    let (header_name, allowed_hosts) = match input.kind {
        ProjectSecretKind::HttpHeader => {
            let header = secrets::validate_header_name(input.header_name.as_deref())?;
            let hosts = secrets::validate_allowed_hosts(input.kind, &input.allowed_hosts)?;
            (Some(header.unwrap_or("authorization".to_owned())), hosts)
        }
        ProjectSecretKind::File if !input.allowed_hosts.is_empty() => {
            return Err(ApiError::bad_request(
                "hosts_not_enforced",
                "The app reads a file itself, so hosts can't limit where it goes.",
            ));
        }
        ProjectSecretKind::File => (None, Vec::new()),
        ProjectSecretKind::SshKey => {
            return Err(ApiError::bad_request(
                "bad_secret_kind",
                "Apps can't use SSH keys.",
            ));
        }
    };
    secrets::validate_value(input.kind, &input.value)?;
    let row = bound_to(&project.id, input.environment, name);
    let ciphertext = state.secrets.encrypt(&row, input.value.as_bytes())?;
    let now = Utc::now();

    let txn = write_txn(&state.db).await?;
    let environment: &str = input.environment.into();
    let others = format!(
        "SELECT coalesce(sum(length(ciphertext) - {}), 0) FROM project_app_secrets
         WHERE project_id = ? AND environment = ? AND name <> ?",
        secrets::ENVELOPE_OVERHEAD
    );
    let of = [project.id.as_str(), environment, name].map(Into::into);
    let others: i64 = scalar(&txn, others, of).await?.unwrap_or_default();
    if others.unsigned_abs() as usize + input.value.len() > MAX_VALUE_BYTES {
        let whose = match input.environment {
            AppEnvironment::Production => "production",
            AppEnvironment::Preview => "previews",
        };
        let limit = MAX_VALUE_BYTES >> 10;
        return Err(ApiError::bad_request(
            "secrets_too_large",
            format!("The secrets of {whose} can have at most {limit} KiB together."),
        ));
    }
    // An app gets both in variables, and a file `A` in `A_FILE`.
    let clash = match input.kind {
        ProjectSecretKind::File => ("http_header", file_variable(name)),
        _ => (
            "file",
            name.strip_suffix("_FILE").unwrap_or_default().to_owned(),
        ),
    };
    let taken = "SELECT 1 FROM project_app_secrets
                 WHERE project_id = ? AND environment = ? AND kind = ? AND name = ?";
    let of = [project.id.as_str(), environment, clash.0, &clash.1].map(Into::into);
    if exists(&txn, taken, of).await? {
        let (file, other) = match input.kind {
            ProjectSecretKind::File => (name, &*clash.1),
            _ => (&*clash.1, name),
        };
        return Err(ApiError::bad_request(
            "secret_name_taken",
            format!(
                "The path of the file {file} is in {other}, so no HTTP secret can have that name."
            ),
        ));
    }
    let existing = project_app_secret::Entity::find()
        .filter(project_app_secret::Column::ProjectId.eq(project.id.clone()))
        .filter(project_app_secret::Column::Environment.eq(input.environment))
        .filter(project_app_secret::Column::Name.eq(name));
    let (saved, change) = if let Some(row) = existing.one(&txn).await? {
        let version = row.version.saturating_add(1);
        let mut row = row.into_active_model();
        row.kind = Set(input.kind);
        row.header_name = Set(header_name);
        row.allowed_hosts = Set(serde_json::json!(allowed_hosts));
        row.ciphertext = Set(ciphertext);
        row.version = Set(version);
        row.updated_at = Set(now);
        (row.update(&txn).await?, AccessChange::Replaced)
    } else {
        let others =
            "SELECT DISTINCT name FROM project_app_secrets WHERE project_id = ? AND name <> ?";
        let of = [project.id.as_str(), name].map(Into::into);
        let others: Vec<String> = column(&txn, others, of).await?;
        if others.len() >= MAX_NAMES {
            return Err(ApiError::bad_request(
                "too_many_secrets",
                format!("The apps of a project can have at most {MAX_NAMES} secrets."),
            ));
        }
        let row = project_app_secret::ActiveModel {
            id: Set(ProjectAppSecretId::new()),
            project_id: Set(project.id.clone()),
            environment: Set(input.environment),
            name: Set(name.to_owned()),
            kind: Set(input.kind),
            header_name: Set(header_name),
            allowed_hosts: Set(serde_json::json!(allowed_hosts)),
            ciphertext: Set(ciphertext),
            version: Set(1),
            created_by_id: Set(Some(caller.id.clone())),
            created_at: Set(now),
            updated_at: Set(now),
        };
        (row.insert(&txn).await?, AccessChange::Set)
    };
    let of = Some(input.environment);
    let name = Subject::Secret(name);
    secrets::record_change(&txn, &project.id, of, name, change, &caller.id).await?;
    txn.commit().await?;
    // A proposal says what its preview can use.
    state.live.touch(&project.path).await;
    AppSecretSummary::of(saved)
}

/// Whether there was one.
pub(crate) async fn delete(
    state: &AppState,
    caller: &user::Model,
    path: &str,
    environment: AppEnvironment,
    name: &str,
) -> ApiResult<bool> {
    let project = maintained(state, caller, path).await?;
    let txn = write_txn(&state.db).await?;
    let deleted = project_app_secret::Entity::delete_many()
        .filter(project_app_secret::Column::ProjectId.eq(project.id.clone()))
        .filter(project_app_secret::Column::Environment.eq(environment))
        .filter(project_app_secret::Column::Name.eq(name))
        .exec(&txn)
        .await?;
    if deleted.rows_affected == 0 {
        return Ok(false);
    }
    let (of, change) = (Some(environment), AccessChange::Deleted);
    let name = Subject::Secret(name);
    secrets::record_change(&txn, &project.id, of, name, change, &caller.id).await?;
    txn.commit().await?;
    state.live.touch(&project.path).await;
    Ok(true)
}

#[treat::rpc(browser)]
pub async fn app_secrets(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<Vec<AppSecretSummary>> {
    list(state, viewer.user(), &path).await
}

#[treat::rpc(browser)]
pub async fn upsert_app_secret(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    input: UpsertAppSecret,
) -> ApiResult<AppSecretSummary> {
    upsert(state, viewer.user(), &path, input).await
}

#[treat::rpc(browser)]
pub async fn delete_app_secret(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    environment: AppEnvironment,
    name: String,
) -> ApiResult<bool> {
    delete(state, viewer.user(), &path, environment, &name).await
}
