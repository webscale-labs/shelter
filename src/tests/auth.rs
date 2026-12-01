//! End-to-end tests for Shelter's GitHub OAuth2 flow, `treat-auth` sessions,
//! `SHELTER_ADMIN_GITHUB_LOGINS` bootstrap, `server_invites` gate, email fallback,
//! and `SignedIn` / `Admin` guards.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use chrono::Utc;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
use serde_json::json;
use tokio::net::TcpListener;
use treat::axum::extract::{Path, State};
use treat::axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use treat::axum::routing::{get, post};
use treat::axum::{Form, Json, Router};
use treat::extract::FromTreatRequest;
use treat::RequestContext;
use treat_auth::{Callback, NativeResponse};

use super::TestStore;
use crate::AppState;
use crate::server::auth::{
    Admin, AuthConfig, GITHUB_PROVIDER, GitHubEndpoints, SignedIn, parse_github_logins,
    sync_github_profile,
};
use crate::server::entities::{server_invite, user};
use crate::server::project::Limits;
use crate::server::typeid::ServerInviteId;

#[derive(Clone)]
struct MockGitHubUser {
    id: u64,
    login: String,
    name: Option<String>,
    avatar_url: Option<String>,
    bio: Option<String>,
    email: Option<String>,
    emails: Vec<serde_json::Value>,
}

#[derive(Clone)]
struct MockGitHubState {
    by_code: HashMap<String, MockGitHubUser>,
    by_token: HashMap<String, MockGitHubUser>,
    by_id: HashMap<u64, MockGitHubUser>,
}

async fn spawn_mock_github(users: Vec<(&str, MockGitHubUser)>) -> String {
    let mut by_code = HashMap::new();
    let mut by_token = HashMap::new();
    let mut by_id = HashMap::new();
    for (code, user) in users {
        let token = format!("gho_token_{code}");
        by_code.insert(code.to_owned(), user.clone());
        by_token.insert(token, user.clone());
        by_id.insert(user.id, user);
    }
    let state = Arc::new(MockGitHubState {
        by_code,
        by_token,
        by_id,
    });

    let app = Router::new()
        .route(
            "/login/oauth/access_token",
            post(
                |State(state): State<Arc<MockGitHubState>>,
                 Form(form): Form<HashMap<String, String>>| async move {
                    let code = form.get("code").cloned().unwrap_or_default();
                    if state.by_code.contains_key(&code) {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": format!("gho_token_{code}"),
                                "token_type": "bearer",
                                "scope": "read:user,user:email",
                            })),
                        )
                    } else {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "bad_verification_code" })),
                        )
                    }
                },
            ),
        )
        .route(
            "/user",
            get(
                |State(state): State<Arc<MockGitHubState>>, headers: HeaderMap| async move {
                    let token = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer "))
                        .unwrap_or("");
                    match state.by_token.get(token) {
                        Some(u) => (
                            StatusCode::OK,
                            Json(json!({
                                "id": u.id,
                                "login": u.login,
                                "name": u.name,
                                "avatar_url": u.avatar_url,
                                "bio": u.bio,
                                "email": u.email,
                            })),
                        ),
                        None => (StatusCode::UNAUTHORIZED, Json(json!({ "message": "bad token" }))),
                    }
                },
            ),
        )
        .route(
            "/user/emails",
            get(
                |State(state): State<Arc<MockGitHubState>>, headers: HeaderMap| async move {
                    let token = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer "))
                        .unwrap_or("");
                    match state.by_token.get(token) {
                        Some(u) => (StatusCode::OK, Json(json!(u.emails))),
                        None => (StatusCode::UNAUTHORIZED, Json(json!({ "message": "bad token" }))),
                    }
                },
            ),
        )
        .route(
            "/user/{id}",
            get(
                |State(state): State<Arc<MockGitHubState>>, Path(id): Path<u64>| async move {
                    match state.by_id.get(&id) {
                        Some(u) => (
                            StatusCode::OK,
                            Json(json!({
                                "id": u.id,
                                "login": u.login,
                            })),
                        ),
                        None => (StatusCode::NOT_FOUND, Json(json!({ "message": "not found" }))),
                    }
                },
            ),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = treat::axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn context_with_cookies(state: &AppState, cookies: &[String]) -> Arc<RequestContext> {
    let mut headers = HeaderMap::new();
    if !cookies.is_empty() {
        let joined = cookies.join("; ");
        headers.insert(header::COOKIE, HeaderValue::from_str(&joined).unwrap());
    }
    let mut req = treat::axum::http::Request::builder()
        .method("GET")
        .uri("http://localhost:7070/")
        .body(())
        .unwrap();
    *req.headers_mut() = headers;
    req.extensions_mut().insert(state.auth.clone());
    RequestContext::for_test(req)
}

fn extract_cookies(response: &treat::axum::response::Response) -> Vec<String> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|raw| raw.split(';').next())
        .filter(|pair| !pair.ends_with('='))
        .map(str::to_owned)
        .collect()
}

fn extract_query_param(url: &str, key: &str) -> String {
    let query = url.split_once('?').unwrap().1;
    query
        .split('&')
        .find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == key).then(|| v.to_owned())
        })
        .unwrap()
}

async fn run_github_oauth_flow(
    state: &AppState,
    code: &str,
) -> treat::Result<(user::Model, Vec<String>)> {
    let start_ctx = context_with_cookies(state, &[]);
    let start_res = NativeResponse::new();
    let auth_url = state
        .auth
        .provider(GITHUB_PROVIDER)?
        .start(&start_ctx, &start_res, "/", None, &[])
        .await?;
    let state_param = extract_query_param(&auth_url, "state");
    let start_http = start_res.into_response(treat::redirect(auth_url));
    let flow_cookies = extract_cookies(&start_http);

    let cb_ctx = context_with_cookies(state, &flow_cookies);
    let cb_res = NativeResponse::new();
    let query = Callback {
        code: Some(code.to_owned()),
        state: Some(state_param),
        error: None,
        result: None,
    };
    let signed_in = state
        .auth
        .provider(GITHUB_PROVIDER)?
        .callback(&cb_ctx, &cb_res, &query)
        .await?;
    let synced = sync_github_profile(state, &signed_in.user).await?;
    let cb_http = cb_res.into_response(treat::redirect_local(signed_in.next));
    let session_cookies = extract_cookies(&cb_http);
    Ok((synced, session_cookies))
}

#[tokio::test]
async fn github_oauth_admin_invites_email_fallback_and_guards() {
    let admin_gh = MockGitHubUser {
        id: 1001,
        login: "LeahAdmin".to_owned(),
        name: Some("Leah".to_owned()),
        avatar_url: Some("https://avatars.githubusercontent.com/u/1001".to_owned()),
        bio: Some("Shelter maintainer".to_owned()),
        email: None,
        emails: vec![
            json!({ "email": "alt@example.test", "primary": false, "verified": true }),
            json!({ "email": "leah@example.test", "primary": true, "verified": true }),
        ],
    };
    let outsider_gh = MockGitHubUser {
        id: 2002,
        login: "uninvited_dev".to_owned(),
        name: Some("Outsider".to_owned()),
        avatar_url: None,
        bio: None,
        email: Some("outsider@example.test".to_owned()),
        emails: vec![],
    };
    let invited_gh = MockGitHubUser {
        id: 3003,
        login: "OctoContrib".to_owned(),
        name: None,
        avatar_url: Some("https://avatars.githubusercontent.com/u/3003".to_owned()),
        bio: None,
        email: None,
        emails: vec![],
    };

    let mock_base = spawn_mock_github(vec![
        ("code_admin", admin_gh),
        ("code_outsider", outsider_gh),
        ("code_invited", invited_gh),
    ])
    .await;

    let store = TestStore::new().await;
    let state = store
        .state_with_auth(
            Limits::default(),
            AuthConfig {
                origin: "http://localhost:7070".to_owned(),
                auth_key: vec![0xAB; 32],
                github_client_id: Some("gh_client_id".to_owned()),
                github_client_secret: Some("gh_client_secret".to_owned()),
                admin_github_logins: parse_github_logins("@LeahAdmin"),
                github_endpoints: GitHubEndpoints {
                    authorization_url: format!("{mock_base}/login/oauth/authorize"),
                    token_url: format!("{mock_base}/login/oauth/access_token"),
                    api_base: mock_base,
                },
            },
        )
        .await;

    // 1. Signed-out request is rejected by SignedIn guard.
    let anon_ctx = context_with_cookies(&state, &[]);
    assert!(SignedIn::from_treat_request(&anon_ctx, &state).await.is_err());

    // 2. Uninvited user is refused by Users::allow and leaves no user row behind.
    let err = run_github_oauth_flow(&state, "code_outsider")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(treat_auth::codes::REFUSED));
    assert_eq!(user::Entity::find().all(&state.db).await.unwrap().len(), 0);

    // 3. Admin in SHELTER_ADMIN_GITHUB_LOGINS signs up, syncs profile + primary verified email,
    //    gets is_admin = true, and passes both SignedIn and Admin guards.
    let (admin_user, admin_cookies) = run_github_oauth_flow(&state, "code_admin").await.unwrap();
    assert_eq!(admin_user.username, "LeahAdmin");
    assert_eq!(admin_user.display_name, "Leah");
    assert_eq!(admin_user.email, "leah@example.test");
    assert_eq!(admin_user.bio, "Shelter maintainer");
    assert_eq!(
        admin_user.avatar_url.as_deref(),
        Some("https://avatars.githubusercontent.com/u/1001")
    );
    assert!(admin_user.is_admin);
    assert!(!admin_cookies.is_empty());

    let admin_ctx = context_with_cookies(&state, &admin_cookies);
    let signed = SignedIn::from_treat_request(&admin_ctx, &state)
        .await
        .unwrap();
    assert_eq!(signed.0.user().id, admin_user.id);
    let admin_guard = Admin::from_treat_request(&admin_ctx, &state).await.unwrap();
    assert_eq!(admin_guard.0.user().id, admin_user.id);

    // 4. Admin invites OctoContrib (case-insensitive); OctoContrib signs up with noreply email
    //    fallback, invite is marked accepted, SignedIn passes, Admin rejects.
    server_invite::ActiveModel {
        id: Set(ServerInviteId::new()),
        github_login: Set("octocontrib".to_owned()),
        invited_by_user_id: Set(Some(admin_user.id.clone())),
        accepted_user_id: Set(None),
        created_at: Set(Utc::now()),
        accepted_at: Set(None),
    }
    .insert(&state.db)
    .await
    .unwrap();

    let (contrib_user, contrib_cookies) =
        run_github_oauth_flow(&state, "code_invited").await.unwrap();
    assert_eq!(contrib_user.username, "OctoContrib");
    assert_eq!(contrib_user.display_name, "OctoContrib");
    assert_eq!(
        contrib_user.email,
        "3003+octocontrib@users.noreply.github.com"
    );
    assert!(!contrib_user.is_admin);

    let invite = server_invite::Entity::find()
        .filter(server_invite::Column::GithubLogin.eq("octocontrib"))
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(invite.accepted_user_id, Some(contrib_user.id.clone()));
    assert!(invite.accepted_at.is_some());

    let contrib_ctx = context_with_cookies(&state, &contrib_cookies);
    assert!(SignedIn::from_treat_request(&contrib_ctx, &state).await.is_ok());
    let admin_err = Admin::from_treat_request(&contrib_ctx, &state)
        .await
        .unwrap_err();
    assert_eq!(admin_err.code(), Some(treat_auth::codes::REFUSED));

    // 5. Returning user signs in again without creating a duplicate user row.
    let (returning_user, _) = run_github_oauth_flow(&state, "code_invited").await.unwrap();
    assert_eq!(returning_user.id, contrib_user.id);
    assert_eq!(user::Entity::find().all(&state.db).await.unwrap().len(), 2);

    // 6. Sign-out revokes the server session.
    let sign_out_res = NativeResponse::new();
    state.auth.sign_out(&contrib_ctx, &sign_out_res).await.unwrap();
    assert!(SignedIn::from_treat_request(&contrib_ctx, &state).await.is_err());

    // Sanity check helper for admin login parsing.
    assert_eq!(
        parse_github_logins(" @Alice , bob, , "),
        BTreeSet::from(["alice".to_owned(), "bob".to_owned()])
    );
}
