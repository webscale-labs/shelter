//! Bans and server admins: `shelter-server user …` for the operator, and [`change_account`] of the
//! People list for server admins.
//!
//! A ban ends everything a user can do. `treat-auth` refuses their sign-ins, ends their sessions and
//! API tokens, and refuses pending CLI sign-ins. Debug tokens, registered runners, commit
//! signatures, approvals, and scheduled work ask for the ban each time. What is open ends too: live
//! pages through [`Streams`], debug terminals through
//! [`DebugHub::recheck_access`](crate::server::ci_debug::DebugHub::recheck_access), and the user's
//! scratch runs and bisects ([`stop_work`]). The invites that a banned admin sent and nobody took go
//! too. An unban gives back the runners, signatures, and approvals, but no session, token, run, or
//! invite.
//!
//! So whatever stores a user to act for them later asks for the ban when it acts:
//! [`auth::active_user`], [`auth::not_banned`], or [`stop_work`] for work under way.
//!
//! The subcommand runs in a process of its own, so the server looks for new bans itself
//! ([`spawn_watcher`]).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use clap::{Args, Subcommand};
use sea_orm::sea_query::ExprTrait as _;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, DatabaseConnection, DbErr, EntityTrait as _,
    QueryFilter as _, QueryOrder as _, QuerySelect as _, Set,
};
use treat::RequestContext;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::identity::{Connections, EndReason, Ends, Identify, Identity};
use treat_auth::{Auth, AuthStore as _, SessionVersion, SqlStore};

use crate::AppState;
use crate::server::auth::{self, Admin, SESSION_LIFETIME, ShelterUsers, normalize_github_login};
use crate::server::db;
use crate::server::entities::{listed_admin, project, server_invite, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::storage::Storage;
use crate::server::tokens::find_user;
use crate::server::typeid::UserId;
use crate::server::{ci_bisect, ci_scratch};

/// How often a running server looks for the bans of the subcommand.
const WATCH_INTERVAL: Duration = Duration::from_secs(5);

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountChange {
    Ban,
    Unban,
    MakeAdmin,
    RemoveAdmin,
}

/// One change at a time, so that two admins can't remove each other as the last ones.
static CHANGES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Changes the account of `user`. At least one server admin without a ban stays (`409 last_admin`).
async fn change(
    db: &DatabaseConnection,
    store: &SqlStore,
    user: &user::Model,
    change: AccountChange,
) -> ApiResult<()> {
    let _one = CHANGES.lock().await;
    let set_admin = async |is_admin| {
        let row = user::ActiveModel {
            id: Set(user.id.clone()),
            is_admin: Set(is_admin),
            ..Default::default()
        };
        row.update(db).await
    };
    match change {
        AccountChange::Ban => {
            keep_an_admin(db, user).await?;
            ban(store, &user.id).await?;
            if !banned_users(db).await?.contains(&user.id) {
                return Err(ApiError::conflict(
                    "no_account",
                    format!("{} has never signed in", user.username),
                ));
            }
            server_invite::Entity::delete_many()
                .filter(server_invite::Column::InvitedByUserId.eq(user.id.clone()))
                .filter(server_invite::Column::AcceptedAt.is_null())
                .exec(db)
                .await?;
        }
        AccountChange::Unban => {
            let unbanned = store.unban(user.id.as_ref()).await;
            unbanned.map_err(ApiError::internal)?;
        }
        AccountChange::MakeAdmin => {
            set_admin(true).await?;
        }
        AccountChange::RemoveAdmin => {
            keep_an_admin(db, user).await?;
            set_admin(false).await?;
        }
    }
    tracing::info!(user = %user.id, username = %user.username, ?change, "changed an account");
    Ok(())
}

/// Bans `user` as [`Auth::ban`] does, which needs the whole service.
async fn ban(store: &SqlStore, user: &UserId) -> ApiResult<()> {
    let mut version = [0; 16];
    getrandom::fill(&mut version).map_err(ApiError::internal)?;
    let version = SessionVersion::from_bytes(version);
    let banned = store.ban(user.as_ref(), version).await;
    banned.map_err(ApiError::internal)?;
    let lifetime = SESSION_LIFETIME.as_secs();
    let ended = store.remove_sessions(user.as_ref(), None, lifetime).await;
    ended.map_err(ApiError::internal)
}

/// Fails if `user` is the only server admin without a ban.
async fn keep_an_admin(db: &DatabaseConnection, user: &user::Model) -> ApiResult<()> {
    let admins: Vec<UserId> = user::Entity::find()
        .select_only()
        .column(user::Column::Id)
        .filter(user::Column::IsAdmin.eq(true))
        .filter(auth::not_banned())
        .into_tuple()
        .all(db)
        .await?;
    if admins != [user.id.clone()] {
        return Ok(());
    }
    Err(ApiError::conflict(
        "last_admin",
        format!(
            "{} is the only server admin; make someone else one first",
            user.username
        ),
    ))
}

async fn banned_users(db: &DatabaseConnection) -> Result<HashSet<UserId>, DbErr> {
    let banned = user::Entity::find()
        .select_only()
        .column(user::Column::Id)
        .filter(auth::not_banned().not())
        .into_tuple()
        .all(db)
        .await?;
    Ok(banned.into_iter().collect())
}

/// The connections of live pages, which the tracker of the app gives [`Watched`].
#[derive(Clone, Default)]
pub struct Streams(Arc<Mutex<Vec<Connections>>>);

impl Streams {
    async fn close(&self, user: &UserId) -> treat::Result<()> {
        let open = {
            let mut open = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            open.retain(|connections| !connections.dropped());
            open.clone()
        };
        for connections in open {
            let reason = Some(EndReason::Ban);
            connections
                .close_user(user.as_ref(), reason, None, Ends::Each)
                .await?;
        }
        Ok(())
    }
}

/// The [`Auth`] service as the identity of the live pages, which also gives [`Streams`] their
/// connections: a ban by the subcommand ends no connection of the server's own service.
pub struct Watched {
    auth: Auth<ShelterUsers>,
    streams: Streams,
}

impl Watched {
    pub fn new(state: &AppState) -> Self {
        Self {
            auth: state.auth.clone(),
            streams: state.auth_runtime.streams.clone(),
        }
    }
}

impl Identify for Watched {
    async fn identify(&self, context: &RequestContext) -> treat::Result<Identity> {
        self.auth.identify(context).await
    }

    async fn identify_bearer(&self, context: &RequestContext) -> treat::Result<Identity> {
        self.auth.identify_bearer(context).await
    }

    fn connect(&self, connections: Connections) {
        let mut open = self.streams.0.lock();
        open.as_mut()
            .unwrap_or_else(|error| error.get_mut())
            .push(connections.clone());
        self.auth.connect(connections);
    }
}

/// Ends what `banned` have open, and renders the open pages of all projects again, whose gates and
/// readers may have changed.
async fn settle(state: &AppState, banned: impl IntoIterator<Item = &UserId>) -> ApiResult<()> {
    let banned: Vec<&UserId> = banned.into_iter().collect();
    for user in &banned {
        let closed = state.auth_runtime.streams.close(user).await;
        closed.map_err(ApiError::internal)?;
    }
    state.debug_hub.recheck_access();
    let paths: Vec<String> = project::Entity::find()
        .select_only()
        .column(project::Column::Path)
        .into_tuple()
        .all(&state.db)
        .await?;
    for path in paths {
        state.live.touch(&path).await;
    }
    stop_work(state, banned).await
}

/// Stops the scratch runs and bisects that the `banned` started.
async fn stop_work(state: &AppState, banned: impl IntoIterator<Item = &UserId>) -> ApiResult<()> {
    for user in banned {
        ci_scratch::stop_runs_of(state, user).await?;
        ci_bisect::stop_runs_of(state, user).await?;
    }
    Ok(())
}

/// Lets the bans and admin changes of the subcommand reach what this server has open.
pub fn spawn_watcher(state: AppState) {
    let background = state.background.clone();
    background.clone().spawn(async move {
        let mut known: Option<Standing> = None;
        // Requests go on until the port closes.
        while !background.is_closing() {
            match standing(&state.db).await {
                Ok(now) => {
                    let settled = match &known {
                        Some(before) if *before != now => {
                            settle(&state, now.banned.difference(&before.banned)).await
                        }
                        Some(_) => Ok(()),
                        // A ban while no server ran.
                        None => stop_work(&state, &now.banned).await,
                    };
                    match settled {
                        Ok(()) => known = Some(now),
                        Err(error) => tracing::warn!("could not apply a ban yet: {error}"),
                    }
                }
                Err(error) => tracing::warn!("could not look for bans: {error}"),
            }
            let pause = tokio::time::sleep(WATCH_INTERVAL);
            background.until_close(pause).await;
        }
    });
}

/// Who is banned, and who is an admin.
#[derive(PartialEq, Eq)]
struct Standing {
    banned: HashSet<UserId>,
    admins: HashSet<UserId>,
}

async fn standing(db: &DatabaseConnection) -> Result<Standing, DbErr> {
    let admins = user::Entity::find()
        .select_only()
        .column(user::Column::Id)
        .filter(user::Column::IsAdmin.eq(true))
        .into_tuple()
        .all(db)
        .await?;
    Ok(Standing {
        banned: banned_users(db).await?,
        admins: admins.into_iter().collect(),
    })
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct AccountChangeForm {
    #[schema(as = String)]
    pub user_id: UserId,
    pub change: AccountChange,
}

/// Bans a user, lifts the ban, or changes who is a server admin (admins only), then shows
/// `/admin/invites`.
#[treat::rpc(browser)]
pub async fn change_account(
    state: &AppState,
    admin: Extract<Admin>,
    form: ValidatedForm<AccountChangeForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    apply(state, admin.user(), &form.user_id, form.change).await?;
    Err(treat::redirect_local(treat::href!("/admin/invites")).into())
}

/// Makes `wanted` of the account `user` for `admin`, and ends what a ban ends.
pub(crate) async fn apply(
    state: &AppState,
    admin: &user::Model,
    user: &UserId,
    wanted: AccountChange,
) -> ApiResult<()> {
    if wanted == AccountChange::Ban && admin.id == *user {
        return Err(ApiError::bad_request(
            "own_account",
            "You can’t ban yourself",
        ));
    }
    let user = user::Entity::find_by_id(user.clone())
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("not_found", "This account no longer exists"))?;
    change(&state.db, &state.auth_runtime.tokens, &user, wanted).await?;
    let banned = (wanted == AccountChange::Ban).then_some(&user.id);
    settle(state, banned).await
}

/// Lists and bans accounts, and says who is a server admin.
#[derive(Args, Debug)]
pub struct UserArgs {
    #[command(subcommand)]
    command: UserCommand,
}

#[derive(Subcommand, Debug)]
enum UserCommand {
    /// Lists the accounts: username, role, and ban.
    List,
    /// Bans a user: ends their sessions, API tokens, runners, scratch runs, and bisects, and their
    /// signatures and approvals no longer count.
    Ban(Login),
    /// Lifts a ban. The user has to sign in again.
    Unban(Login),
    /// Makes a user a server admin.
    Admin(Login),
    /// Takes the admin role away. The last admin keeps it.
    Unadmin(Login),
    /// Frees a login of SHELTER_ADMIN_GITHUB_LOGINS from the GitHub account that used it first. The
    /// next account that signs in with it becomes an admin.
    ReleaseLogin(Login),
}

#[derive(Args, Debug)]
struct Login {
    /// The user's GitHub login (Shelter username), case-insensitive.
    login: String,
}

/// Runs `shelter-server user …` on the database of `storage`.
pub async fn run(storage: Arc<Storage>, args: UserArgs) -> anyhow::Result<()> {
    let db = db::connect_sqlite(storage.pool().clone());
    db::sync_schema(&db).await?;
    Auth::<ShelterUsers>::migrate(storage.pool()).await?;
    let store = SqlStore::new(storage.pool().clone());
    let (login, wanted) = match args.command {
        UserCommand::List => return list(&db).await,
        UserCommand::ReleaseLogin(Login { login }) => {
            let login = normalize_github_login(&login);
            let released = listed_admin::Entity::delete_by_id(&login).exec(&db).await?;
            anyhow::ensure!(
                released.rows_affected > 0,
                "no account has used {login} as a listed login"
            );
            println!(
                "The next GitHub account that signs in as {login} becomes an admin, if it is still listed"
            );
            return Ok(());
        }
        UserCommand::Ban(login) => (login.login, AccountChange::Ban),
        UserCommand::Unban(login) => (login.login, AccountChange::Unban),
        UserCommand::Admin(login) => (login.login, AccountChange::MakeAdmin),
        UserCommand::Unadmin(login) => (login.login, AccountChange::RemoveAdmin),
    };
    let user = find_user(&db, &login).await?;
    let changed = change(&db, &store, &user, wanted).await;
    changed.map_err(|error| anyhow::Error::msg(error.message))?;
    let name = &user.username;
    match wanted {
        AccountChange::Ban => println!(
            "Banned {name}. A running server ends their open pages within {} seconds",
            WATCH_INTERVAL.as_secs()
        ),
        AccountChange::Unban => println!("{name} is no longer banned"),
        AccountChange::MakeAdmin => println!("{name} is a server admin"),
        AccountChange::RemoveAdmin => println!("{name} is no server admin"),
    }
    Ok(())
}

async fn list(db: &DatabaseConnection) -> anyhow::Result<()> {
    let banned = banned_users(db).await?;
    let users = user::Entity::find()
        .order_by_asc(user::Column::Username)
        .all(db)
        .await?;
    for user in users {
        let role = if user.is_admin { "admin" } else { "member" };
        let ban = if banned.contains(&user.id) {
            "  banned"
        } else {
            ""
        };
        println!("{}  {role}{ban}", user.username);
    }
    Ok(())
}
