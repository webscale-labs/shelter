//! The hosts that the apps of a project may reach, which are apart for production and for previews.
//!
//! `shelter.toml` names the hosts that an app needs. That gives it none: the settings say which of them each
//! [`AppEnvironment`] may have, and [`app_access`](crate::server::app_access) what a version gets of them. A
//! maintainer may allow the ports of the web and of databases. Any other port and private addresses take a
//! server admin, as the server's network is not the project's. Each save is judged by who makes it alone, so
//! nobody can make more of an entry that an admin made.
//!
//! **What this can't promise:** a name says nothing about its address. It isn't looked up here, as it may lead
//! elsewhere the next minute, or lead the server elsewhere than others. So what counts is the address at the
//! time when an app connects: whoever connects has to look at that one, and refuse a private one, or one of
//! this server's own, unless `allow_private` is set. With it, the name may lead to any private address, also to this server itself or to
//! the metadata of a cloud. Whoever controls its DNS decides that.
//!
//! Playpen's proxy does that at each connection, for private addresses, those that this server had when the app
//! started, and `168.63.129.16`. A public address that only the network in front of the server translates is
//! unknown to it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, IntoActiveModel as _,
    QueryFilter as _, QueryOrder as _, Set,
};
use shelter_effects::app::{DATABASE_PORTS, is_of_host};
use shelter_proto::host_pattern::{canonical_host_pattern, split_pattern};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::db::write_txn;
use crate::server::entities::{project, project_app_host, user};
use crate::server::enums::AppEnvironment;
use crate::server::error::{ApiError, ApiResult};
use crate::server::query::column;
use crate::server::secrets::{self, AccessChange, Subject};
use crate::server::site_apps;
use crate::server::sites;
use crate::server::typeid::ProjectAppHostId;

/// The hosts that the apps of a project may reach, those of both environments.
const MAX_HOSTS: usize = 32;

const WEB_PORTS: [u16; 2] = [80, 443];

/// What is wrong with a host that an app names, or that someone allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadHost {
    /// It is no exact host with an optional port.
    Form,
    /// It is an address with a port that isn't the web's. An app reaches those by a name.
    Address,
}

impl BadHost {
    /// What it has to be, for people.
    pub fn rule(self) -> &'static str {
        match self {
            Self::Form => {
                "an exact name or address with an optional port, such as `api.example.com` or \
                 `db.example.com:5432`"
            }
            Self::Address => "a name, not an address, for a port other than 80 and 443",
        }
    }
}

/// The canonical form of `text`, a host that an app can name: an exact name or address with an optional port.
/// Without one, it is for 80 and 443.
pub fn app_host(text: &str) -> Result<String, BadHost> {
    let host = canonical_host_pattern(text).filter(|host| !host.starts_with("*."));
    let host = host.ok_or(BadHost::Form)?;
    let (name, port) = split_pattern(&host);
    if !is_web(port) && name.parse::<IpAddr>().is_ok() {
        return Err(BadHost::Address);
    }
    Ok(host)
}

fn is_web(port: Option<u16>) -> bool {
    port.is_none_or(|port| WEB_PORTS.contains(&port))
}

/// The port of `host`, one of [`app_host`], unless it is one of the web.
pub fn other_port(host: &str) -> Option<u16> {
    let (_, port) = split_pattern(host);
    port.filter(|port| !WEB_PORTS.contains(port))
}

/// Whether only an admin may allow the port of `host`, one of [`app_host`].
fn has_admin_port(host: &str) -> bool {
    other_port(host).is_some_and(|port| !DATABASE_PORTS.contains(&port))
}

/// Whether `host`, one of [`app_host`], leads to a private address, or to one of this server, for sure. For any other name, only the
/// connection can tell.
fn is_private(host: &str) -> bool {
    let (name, _) = split_pattern(host);
    match name.parse() {
        Ok(address) => !is_public(address) || is_of_host(address),
        Err(_) => name == "localhost" || name.ends_with(".localhost"),
    }
}

/// Whether only an admin may allow `host`, one of [`app_host`].
pub fn needs_admin(host: &str) -> bool {
    has_admin_port(host) || is_private(host)
}

/// Whether `address` is one of the public internet. No for each that is for something special, also if it holds
/// a public one.
fn is_public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_documentation()
        || a == 0 // this network
        || (a == 100 && (64..128).contains(&b)) // carriers
        || (a, b, c) == (192, 0, 0) // protocols
        || (a, b, c) == (192, 88, 99) // relays of 6to4
        || (a == 198 && (18..20).contains(&b)) // benchmarks
        || a >= 224) // multicast and reserved
}

fn is_public_v6(address: Ipv6Addr) -> bool {
    let [a, b, ..] = address.segments();
    // All public ones are in 2000::/3.
    a & 0xe000 == 0x2000
        && !matches!(
            (a, b),
            (0x2001, ..0x200) // protocols, such as Teredo
                | (0x2001, 0xdb8) // documentation
                | (0x2002, _) // 6to4
                | (0x3fff, ..0x1000) // documentation
        )
}

/// A host that the apps of an environment may reach.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppHostSummary {
    pub host: String,
    pub environment: AppEnvironment,
    /// Whether it may lead to a private address.
    pub allow_private: bool,
    pub created_at: DateTime<Utc>,
}

impl From<project_app_host::Model> for AppHostSummary {
    fn from(row: project_app_host::Model) -> Self {
        Self {
            host: row.host,
            environment: row.environment,
            allow_private: row.allow_private,
            created_at: row.created_at,
        }
    }
}

/// A host to allow, or another word about private addresses for one.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct AllowAppHost {
    pub host: String,
    pub environment: AppEnvironment,
    pub allow_private: bool,
}

/// The project at `path`, whose hosts `caller` may change.
async fn maintained(
    state: &AppState,
    caller: &user::Model,
    path: &str,
) -> ApiResult<project::Model> {
    let refusal = "Only project maintainers may manage the hosts of its apps";
    access::maintained(state, caller, path, refusal).await
}

/// The hosts of the apps of the project at `path`, by name.
pub(crate) async fn list(
    state: &AppState,
    caller: &user::Model,
    path: &str,
) -> ApiResult<Vec<AppHostSummary>> {
    let project = maintained(state, caller, path).await?;
    let rows = project_app_host::Entity::find()
        .filter(project_app_host::Column::ProjectId.eq(project.id))
        .order_by_asc(project_app_host::Column::Host)
        .order_by_asc(project_app_host::Column::Environment)
        .all(&state.db);
    Ok(rows.await?.into_iter().map(Into::into).collect())
}

fn bad_host(bad: BadHost) -> ApiError {
    ApiError::bad_request("bad_app_host", format!("The host must be {}.", bad.rule()))
}

/// Refuses what `caller`, a maintainer, may not allow, whatever there is already.
fn judge(caller: &user::Model, host: &str, allow_private: bool) -> ApiResult<()> {
    if is_private(host) && !allow_private {
        return Err(ApiError::bad_request(
            "private_host",
            format!(
                "{host} leads to a private address. Only a server admin can allow those, and has to say so."
            ),
        ));
    }
    if caller.is_admin {
        return Ok(());
    }
    if allow_private {
        return Err(ApiError::forbidden(
            "Only a server admin can allow private addresses.",
        ));
    }
    if has_admin_port(host) {
        return Err(ApiError::forbidden(
            "Only a server admin can allow this port. Maintainers can allow 80, 443 and the ports of common \
             databases.",
        ));
    }
    Ok(())
}

pub(crate) async fn allow(
    state: &AppState,
    caller: &user::Model,
    path: &str,
    input: AllowAppHost,
) -> ApiResult<AppHostSummary> {
    let project = maintained(state, caller, path).await?;
    if state.apps.is_none() {
        return Err(ApiError::conflict("no_apps", site_apps::REFUSAL));
    }
    if project.parent_id.is_some() {
        return Err(sites::no_site());
    }
    let host = app_host(input.host.trim()).map_err(bad_host)?;
    let (environment, allow_private) = (input.environment, input.allow_private);
    judge(caller, &host, allow_private)?;

    let txn = write_txn(&state.db).await?;
    let existing = project_app_host::Entity::find()
        .filter(project_app_host::Column::ProjectId.eq(project.id.clone()))
        .filter(project_app_host::Column::Environment.eq(environment))
        .filter(project_app_host::Column::Host.eq(&host));
    let saved = match existing.one(&txn).await? {
        Some(row) if row.allow_private == allow_private => return Ok(row.into()),
        Some(row) => {
            let mut row = row.into_active_model();
            row.allow_private = Set(allow_private);
            row.update(&txn).await?
        }
        None => {
            let others =
                "SELECT DISTINCT host FROM project_app_hosts WHERE project_id = ? AND host <> ?";
            let of = [project.id.as_str(), &host].map(Into::into);
            let others: Vec<String> = column(&txn, others, of).await?;
            if others.len() >= MAX_HOSTS {
                return Err(ApiError::bad_request(
                    "too_many_hosts",
                    format!("The apps of a project can have at most {MAX_HOSTS} hosts."),
                ));
            }
            let row = project_app_host::ActiveModel {
                id: Set(ProjectAppHostId::new()),
                project_id: Set(project.id.clone()),
                environment: Set(environment),
                host: Set(host.clone()),
                allow_private: Set(allow_private),
                created_by_id: Set(Some(caller.id.clone())),
                created_at: Set(Utc::now()),
            };
            row.insert(&txn).await?
        }
    };
    let (host, change) = (
        Subject::Host(&host),
        AccessChange::HostAllowed { allow_private },
    );
    secrets::record_change(
        &txn,
        &project.id,
        Some(environment),
        host,
        change,
        &caller.id,
    )
    .await?;
    txn.commit().await?;
    // A proposal says what its preview can use.
    state.live.touch(&project.path).await;
    Ok(saved.into())
}

/// Whether there was one.
pub(crate) async fn remove(
    state: &AppState,
    caller: &user::Model,
    path: &str,
    environment: AppEnvironment,
    host: &str,
) -> ApiResult<bool> {
    let project = maintained(state, caller, path).await?;
    let host = app_host(host).map_err(bad_host)?;
    let txn = write_txn(&state.db).await?;
    let removed = project_app_host::Entity::delete_many()
        .filter(project_app_host::Column::ProjectId.eq(project.id.clone()))
        .filter(project_app_host::Column::Environment.eq(environment))
        .filter(project_app_host::Column::Host.eq(&host))
        .exec(&txn)
        .await?;
    if removed.rows_affected == 0 {
        return Ok(false);
    }
    let (of, host) = (Some(environment), Subject::Host(&host));
    secrets::record_change(
        &txn,
        &project.id,
        of,
        host,
        AccessChange::HostRemoved,
        &caller.id,
    )
    .await?;
    txn.commit().await?;
    state.live.touch(&project.path).await;
    Ok(true)
}

/// The hosts of a project's apps, for its settings.
#[treat::schema]
pub struct AppHosts {
    pub hosts: Vec<AppHostSummary>,
    /// The viewer is a server admin, who may allow each port and private addresses.
    pub can_allow_all: bool,
    /// Whether this server gives apps a network.
    pub network: bool,
}

#[treat::rpc(browser)]
pub async fn app_hosts(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<AppHosts> {
    let viewer = viewer.user();
    Ok(AppHosts {
        hosts: list(state, viewer, &path).await?,
        can_allow_all: viewer.is_admin,
        network: site_apps::has_network(state.apps.as_ref()),
    })
}

#[treat::rpc(browser)]
pub async fn allow_app_host(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    input: AllowAppHost,
) -> ApiResult<AppHostSummary> {
    allow(state, viewer.user(), &path, input).await
}

#[treat::rpc(browser)]
pub async fn remove_app_host(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    environment: AppEnvironment,
    host: String,
) -> ApiResult<bool> {
    remove(state, viewer.user(), &path, environment, &host).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_names_exact_hosts() {
        for (text, host) in [
            ("API.Example.com.", "api.example.com"),
            ("api.example.com:443", "api.example.com:443"),
            ("db.example.com:5432", "db.example.com:5432"),
            ("db", "db"),
            ("93.184.216.34", "93.184.216.34"),
            ("93.184.216.34:80", "93.184.216.34:80"),
            ("[2606:4700::0]", "[2606:4700::]"),
            ("[2606:4700::]:443", "[2606:4700::]:443"),
        ] {
            assert_eq!(app_host(text).as_deref(), Ok(host), "{text}");
        }
        for text in [
            "",
            "*",
            "*.example.com",
            "*.example.com:5432",
            "https://example.com",
            "example.com/a",
            "example.com:0",
            "example.com:65536",
            "a b",
            "10.0.1",
            "0x7f.1",
        ] {
            assert_eq!(app_host(text), Err(BadHost::Form), "{text}");
        }
        for text in ["93.184.216.34:5432", "[2606:4700::]:22", "127.0.0.1:81"] {
            assert_eq!(app_host(text), Err(BadHost::Address), "{text}");
        }
    }

    #[test]
    fn what_takes_an_admin_is_no_choice_of_the_form() {
        for host in [
            "a.example",
            "a.example:80",
            "a.example:443",
            "1.1.1.1",
            "db.internal",
        ] {
            assert!(!needs_admin(host), "{host}");
        }
        for port in DATABASE_PORTS {
            assert!(!needs_admin(&format!("db.example.com:{port}")), "{port}");
        }
        for port in [1, 22, 25, 465, 587, 5433, 6381, 6543, 8080, 25060] {
            assert!(needs_admin(&format!("db.example.com:{port}")), "{port}");
        }
        for host in [
            "localhost",
            "localhost:5432",
            "a.localhost",
            "10.0.0.1:80",
            "[::1]",
        ] {
            assert!(is_private(host) && needs_admin(host), "{host}");
        }
    }

    #[test]
    fn special_addresses_are_not_public() {
        for address in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "192.0.1.0",
            "198.17.255.255",
            "198.20.0.0",
            "223.255.255.255",
            "2606:4700::1111",
            "2001:200::1",
            "2001:4860:4860::8888",
            "::ffff:1.1.1.1",
        ] {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }
        for address in [
            "0.0.0.0",
            "0.1.2.3",
            "10.1.2.3",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "127.1.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::7f00:1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "100::1",
            "2001::1",
            "2001:1ff::1",
            "2001:db8::1",
            "2002:7f00:1::",
            "3fff::1",
            "4000::1",
            "fc00::1",
            "fd00::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
    }
}
