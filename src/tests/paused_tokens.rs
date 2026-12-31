//! Who gets into a server after it was restored from a backup ([`crate::server::restore`]).

use std::collections::BTreeSet;
use std::sync::Arc;

use clap::Parser as _;
use sea_orm::DatabaseConnection;
use serde_json::json;
use shelter_proto::runner::HeartbeatRequest;
use shelter_testing::assert_contains;
use treat::RequestContext;
use treat::axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use treat::extract::FromTreatRequest;
use treat::form::ActionError;

use super::fixture::ProjectFixture;
use super::restore::restored;
use super::runner::{Runners, SYSTEM};
use super::{Answer as _, TestUser, execute, guard, project_uri, send_as, session_cookie, valid};
use crate::AppState;
use crate::server::accounts::{AccountChange, apply};
use crate::server::auth::{ApiCaller, SignedIn, Visitor};
use crate::server::ci_debug::verify_debug_token;
use crate::server::ci_runners::set_runner_enabled;
use crate::server::query::{column, scalar};
use crate::server::tokens::{
    self, ApiTokenSummary, ConfirmTokensForm, RevokeApiTokenForm, SIGN_INS, TokenArgs,
    confirm_paused_tokens, paused_tokens, revoke_api_token, token_key,
};

/// A request with `headers`, as a guard sees it.
fn context(state: &AppState, headers: &[(header::HeaderName, &str)]) -> Arc<RequestContext> {
    let mut request = Request::builder()
        .uri("http://localhost:7070/")
        .body(())
        .unwrap();
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(name, HeaderValue::from_str(value).unwrap());
    }
    *request.headers_mut() = map;
    request.extensions_mut().insert(state.auth.clone());
    RequestContext::for_test(request)
}

/// A request in a new session of `user`.
pub(super) async fn browser(state: &AppState, user: &TestUser) -> Arc<RequestContext> {
    let end = chrono::Utc::now().timestamp() + 24 * 3600;
    let cookie = session_cookie(state, &user.id, end).await;
    context(state, &[(header::COOKIE, &cookie)])
}

async fn paused(state: &AppState, browser: &RequestContext) -> Vec<ApiTokenSummary> {
    let signed_in = guard(browser, state).await;
    paused_tokens(state, signed_in).await.unwrap()
}

/// Confirms the token `key`, or all. Gives those that still wait.
async fn confirm(
    state: &AppState,
    browser: &RequestContext,
    key: Option<String>,
) -> Result<Vec<ApiTokenSummary>, ActionError> {
    let form = valid(ConfirmTokensForm { key }, state, browser).await;
    confirm_paused_tokens(state, guard(browser, state).await, form).await
}

fn key(user: &TestUser) -> String {
    token_key(&user.token).to_string()
}

/// Whether the server takes the token of `user`. If not, it says why.
async fn comes_in(f: &ProjectFixture, user: &TestUser) -> bool {
    let view = format!("{}/view", project_uri(f.path));
    let git = format!("/{}.git/info/refs?service=git-upload-pack", f.path);
    let mut all = BTreeSet::new();
    for credential in [user.bearer(), user.basic()] {
        let answer = send_as(&f.app, "GET", &view, Some(&credential), "").await;
        all.insert(answer.status == StatusCode::OK);
        if answer.status != StatusCode::OK {
            answer.refused(StatusCode::FORBIDDEN, "token_paused");
        }
        let answer = send_as(&f.app, "GET", &git, Some(&credential), "").await;
        all.insert(answer.status == StatusCode::OK);
        if answer.status != StatusCode::OK {
            // After a `401`, Git deletes the token.
            assert!(answer.headers.get(header::WWW_AUTHENTICATE).is_none());
            let text = String::from_utf8(answer.expect(StatusCode::FORBIDDEN).to_vec()).unwrap();
            assert_contains(&text, "Confirm it at http://localhost:7070/settings.");
        }
    }
    let (status, body) = f.get(user, "collaborators").await;
    all.insert(status == StatusCode::OK);
    if status != StatusCode::OK {
        assert_eq!(
            (status, &body["code"]),
            (StatusCode::FORBIDDEN, &json!("token_paused"))
        );
    }
    // Without the answer above, no guard would take it either.
    let context = context(&f.state, &[(header::AUTHORIZATION, &user.bearer())]);
    let caller = ApiCaller::from_treat_request(&context, &f.state).await;
    all.insert(caller.is_ok());
    assert_eq!(all.len(), 1, "one way takes it, and another doesn't");
    all.contains(&true)
}

#[tokio::test]
async fn nobody_comes_in_with_what_they_had_before() {
    let r = Runners::new("alice/closed").await;
    let f = &r.f;
    let commit = r.commit(1, "{ }", None).await;
    let (own, all) = (r.enroll(true).await, r.enroll(false).await);
    let build = r.queue("trunk", &commit, None, None).await;
    let claimed = r.start(&own).await;
    let end = chrono::Utc::now().timestamp() + 24 * 3600;
    let cookie = session_cookie(&f.state, &f.alice.id, end).await;
    let failed = r.queue("eval", &commit, None, None).await;
    let fail = "UPDATE sandbox_jobs SET status = 'failed' WHERE id = ?";
    execute(&f.state.db, fail, [failed.into()]).await;
    let minted = f
        .post(
            &f.alice,
            &format!("ci/jobs/{failed}/debug-tokens"),
            json!({}),
        )
        .await
        .expect(StatusCode::CREATED);
    let debug_token = minted["token"].as_str().unwrap();
    // The browser of a user, and the machine of a stranger, that signs in right now.
    let signs_in = async |state: &AppState| {
        let context = context(state, &[(header::COOKIE, &cookie)]);
        let visitor = Visitor::from_treat_request(&context, state).await.unwrap();
        let user = SignedIn::from_treat_request(&context, state).await;
        assert_eq!(user.is_ok(), visitor.user().is_some());
        user.is_ok()
    };
    assert!(signs_in(&f.state).await && comes_in(f, &f.alice).await);
    assert!(verify_debug_token(&f.state, debug_token).await.is_ok());

    let after = Runners::of(restored(f).await).await;
    let f = &after.f;
    assert!(!signs_in(&f.state).await);
    for user in [&f.alice, &f.bob, &f.dave] {
        assert!(!comes_in(f, user).await);
    }
    let refused = verify_debug_token(&f.state, debug_token).await;
    assert_eq!(refused.unwrap_err().code, "invalid_debug_token");
    // Neither runner gets work, and the job that one had is free.
    let beat = HeartbeatRequest::default();
    let client = after.client(&own);
    let beat = client.heartbeat(&claimed.job_id, &claimed.lease_token, &beat);
    assert!(beat.await.is_err());
    assert_eq!(after.status(build).await, "queued");
    for runner in [&own, &all] {
        assert!(after.claim(runner).await.is_none());
    }
    // An unknown one is refused as always.
    let stranger = after.try_claim("shlr_stranger", SYSTEM).await;
    assert!(stranger.is_err());

    // Those who may pause a runner resume it: an admin that for all projects.
    let resumed = set_runner_enabled(&f.state.db, &all.runner.id, None, true).await;
    assert!(resumed.unwrap());
    assert_eq!(after.start(&all).await.job_id, claimed.job_id);
    // This try is the first one that counts.
    let tries = "SELECT attempt - earlier_attempts FROM sandbox_jobs WHERE id = ?";
    let tries: Option<i64> = scalar(&f.state.db, tries, [build.into()]).await.unwrap();
    assert_eq!(tries, Some(1));
}

#[tokio::test]
async fn only_its_owner_confirms_a_token() {
    let f = ProjectFixture::new("alice/tokens").await;
    let more = async |user: &str| super::user_with_token(&f.state, user, false).await;
    let (second, third, revoked) = (
        more("alice").await,
        more("alice").await,
        more("alice").await,
    );
    let alice = browser(&f.state, &f.alice).await;
    let form = RevokeApiTokenForm { key: key(&revoked) };
    let form = valid(form, &f.state, &alice).await;
    let gone = revoke_api_token(&f.state, guard(&alice, &f.state).await, form).await;
    assert!(gone.unwrap());
    // One that is over by the time that someone looks.
    let over = more("alice").await;
    let end = "UPDATE treat_auth_api_tokens SET expires_at = 1 WHERE token_hash = ?";
    let hash = hex::decode(key(&over)).unwrap();
    execute(&f.state.db, end, [hash.into()]).await;

    let f = restored(&f).await;
    let state = &f.state;
    let alice = browser(state, &f.alice).await;
    let keys = |tokens: Vec<ApiTokenSummary>| -> BTreeSet<String> {
        tokens.into_iter().map(|token| token.key).collect()
    };
    let hers = BTreeSet::from([key(&f.alice), key(&second), key(&third)]);
    assert_eq!(keys(paused(state, &alice).await), hers);

    // Nobody confirms that of someone else, not even an admin, and it doesn't do it itself.
    for other in [&f.bob, &f.dave] {
        let other = browser(state, other).await;
        let left = confirm(state, &other, Some(key(&f.alice)))
            .await
            .ok()
            .unwrap();
        assert!(left.len() == 1 && !hers.contains(&left[0].key));
        assert!(!comes_in(&f, &f.alice).await);
    }
    let bearer = context(state, &[(header::AUTHORIZATION, &f.alice.bearer())]);
    assert!(SignedIn::from_treat_request(&bearer, state).await.is_err());
    // Nor does an old session, which someone may have stolen.
    let old = "UPDATE treat_auth_sessions SET signed_in = signed_in - 7200";
    execute(&state.db, old, []).await;
    let Err(ActionError::Error(error)) = confirm(state, &alice, None).await else {
        panic!("an old session confirmed the tokens");
    };
    assert_eq!(error.code(), Some(treat_auth::codes::REAUTH_REQUIRED));
    assert_eq!(keys(paused(state, &alice).await), hers);

    let alice = browser(state, &f.alice).await;
    let left = confirm(state, &alice, Some(key(&f.alice)))
        .await
        .ok()
        .unwrap();
    assert_eq!(keys(left), BTreeSet::from([key(&second), key(&third)]));
    assert!(comes_in(&f, &f.alice).await);
    assert!(!comes_in(&f, &second).await);
    // One that they don't want back is gone.
    let form = valid(RevokeApiTokenForm { key: key(&third) }, state, &alice).await;
    let gone = revoke_api_token(state, guard(&alice, state).await, form).await;
    assert!(gone.unwrap());
    assert!(confirm(state, &alice, None).await.ok().unwrap().is_empty());
    assert!(comes_in(&f, &second).await);
    let view = format!("{}/view", project_uri(f.path));
    for unknown in [&third, &revoked, &over] {
        let answer = send_as(&f.app, "GET", &view, Some(&unknown.bearer()), "").await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    }

    // A ban ends the tokens of an account for good.
    let bob = browser(state, &f.bob).await;
    assert_eq!(paused(state, &bob).await.len(), 1);
    for change in [AccountChange::Ban, AccountChange::Unban] {
        apply(state, &f.dave, &f.bob.id, change).await.unwrap();
    }
    let bob = browser(state, &f.bob).await;
    assert!(paused(state, &bob).await.is_empty());
    assert!(confirm(state, &bob, None).await.ok().unwrap().is_empty());
    let answer = send_as(&f.app, "GET", &view, Some(&f.bob.bearer()), "").await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
}

#[derive(clap::Parser)]
struct Options {
    #[command(flatten)]
    args: TokenArgs,
}

/// Without GitHub, nobody can sign in.
#[tokio::test]
async fn an_operator_confirms_and_makes_tokens_on_the_server() {
    let f = ProjectFixture::new("alice/operator").await;
    let second = super::user_with_token(&f.state, "alice", false).await;
    let f = restored(&f).await;
    let run = async |args: &[&str]| {
        let args = Options::parse_from([&["token"], args].concat()).args;
        tokens::run(f.store.storage.clone(), args).await
    };
    run(&["list", "--user", "alice"]).await.unwrap();
    let of_alice = key(&f.alice);
    run(&["confirm", "--user", "bob", &of_alice])
        .await
        .unwrap_err();
    assert!(!comes_in(&f, &f.alice).await);
    run(&["confirm", "--user", "alice", &of_alice])
        .await
        .unwrap();
    assert!(comes_in(&f, &f.alice).await && !comes_in(&f, &second).await);
    run(&["confirm", "--user", "alice", &of_alice])
        .await
        .unwrap_err();
    run(&["confirm", "--user", "alice", "--all"]).await.unwrap();
    assert!(comes_in(&f, &second).await);
    run(&["revoke", "--user", "carol", &key(&f.carol)])
        .await
        .unwrap();
    run(&["confirm", "--user", "carol", "--all"])
        .await
        .unwrap_err();
    // One of them has to be named.
    assert!(Options::try_parse_from(["token", "confirm", "--user", "alice"]).is_err());

    // A new one works at once.
    let new = super::user_with_token(&f.state, "dave", true).await;
    assert!(comes_in(&f, &new).await && !comes_in(&f, &f.dave).await);
}

/// If the sign-in library gets another table, someone has to decide what a restore does with it.
#[tokio::test]
async fn a_restore_knows_every_table_of_the_sign_ins() {
    let f = ProjectFixture::new("alice/tables").await;
    let kept = [
        "accounts",
        // Moved to `shelter_paused_tokens`.
        "api_tokens",
        "ended_sessions",
        "ended_versions",
        "external_accounts",
        "migrations",
        "passkeys",
        "passwords",
        "provider_token_leases",
        "provider_tokens",
        "second_factor_failures",
        "second_factors",
        "throttle",
    ];
    let known: BTreeSet<String> = kept
        .iter()
        .map(|name| format!("treat_auth_{name}"))
        .collect();
    let known: BTreeSet<String> = known
        .into_iter()
        .chain(SIGN_INS.map(str::to_owned))
        .collect();
    let all = async |db: &DatabaseConnection| -> BTreeSet<String> {
        let sql = "SELECT name FROM sqlite_schema WHERE type = 'table' AND name LIKE 'treat\\_auth\\_%' ESCAPE '\\'";
        column(db, sql, []).await.unwrap()
    };
    assert_eq!(all(&f.state.db).await, known);
}
