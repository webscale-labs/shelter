//! End-to-end tests for Shelter's GitHub OAuth2 flow, `treat-auth` sessions,
//! `SHELTER_ADMIN_GITHUB_LOGINS` bootstrap, `server_invites` gate, email fallback,
//! `SignedIn` / `Admin` guards, API tokens on protocol POSTs and REST writes, and
//! `can_maintain`.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use chrono::Utc;
use http_body_util::BodyExt as _;
use prost::Message as _;
use sea_orm::{
    ActiveModelTrait,
    ActiveValue::{Set, Unchanged},
    ColumnTrait, EntityTrait, QueryFilter,
};
use serde_json::json;
use sha2::Digest as _;
use shelter_proto::http::DEVICE_SCOPE;
use shelter_proto::pb;
use tokio::net::TcpListener;
use tower::ServiceExt as _;
use treat::RequestContext;
use treat::axum::body::Body;
use treat::axum::extract::{Path, Query, State};
use treat::axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use treat::axum::middleware::from_fn_with_state;
use treat::axum::routing::{get, post};
use treat::axum::{Form, Json, Router};
use treat::extract::{Extract, FromTreatRequest};
use treat::form::{ActionError, ValidatedForm};
use treat_auth::{AuthStore as _, Callback, NativeResponse, SqlStore};

use super::{TestStore, create_project, router, temp_project};
use crate::AppState;
use crate::server::accounts::{AccountChange, apply};
use crate::server::auth::{
    Admin, ApiCaller, AuthConfig, CreateInviteForm, Credential, GITHUB_CALLBACK, GITHUB_PROVIDER,
    GitHubEndpoints, ReadCaller, RestOrDebugReader, SIGN_IN_ATTEMPTS, SignedIn, active_user,
    create_invite, github_callback, parse_github_logins, sync_github_profile,
};
use crate::server::device::CLIENT_NAME;
use crate::server::entities::{project, project_collaborator, server_invite, user};
use crate::server::enums::ProjectRole;
use crate::server::new_project::{self, NewProjectForm};
use crate::server::page_cache;
use crate::server::project::Limits;
use crate::server::projects::{can_maintain, read_project_header};
use crate::server::rest::MAX_JSON_BODY;
use crate::server::server_commit;
use crate::server::signing_keys::{self, AddSigningKeyForm};
use crate::server::storage::Listing;
use crate::server::tokens::{
    CreateApiTokenForm, RevokeApiTokenForm, api_tokens, create_api_token, find_user, issue,
    rest_end, revoke_api_token, token_key,
};
use crate::server::typeid::{ProjectCollaboratorId, ProjectId, ServerInviteId, UserId};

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
                    if code == "code_stuck" {
                        std::future::pending::<()>().await;
                    }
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
                            // One without a login is an answer that the server can't use.
                            Json(json!({
                                "id": u.id,
                                "login": (!u.login.is_empty()).then_some(&u.login),
                                "name": u.name,
                                "avatar_url": u.avatar_url,
                                "bio": u.bio,
                                "email": u.email,
                            })),
                        ),
                        None => (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "message": "bad token" })),
                        ),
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
                        None => (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "message": "bad token" })),
                        ),
                    }
                },
            ),
        )
        .route(
            "/user/{id}",
            get(
                |State(state): State<Arc<MockGitHubState>>,
                 Path(id): Path<u64>,
                 headers: HeaderMap| async move {
                    // Anonymous requests have a limit of 60 an hour.
                    let app = BASE64.encode("gh_client_id:gh_client_secret");
                    let user = headers.get(header::AUTHORIZATION);
                    assert_eq!(user.unwrap(), &format!("Basic {app}"));
                    match state.by_id.get(&id) {
                        Some(u) => (
                            StatusCode::OK,
                            Json(json!({
                                "id": u.id,
                                "login": u.login,
                            })),
                        ),
                        None => (
                            StatusCode::NOT_FOUND,
                            Json(json!({ "message": "not found" })),
                        ),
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
    context_with(state, cookies, HeaderMap::new())
}

fn context_with(
    state: &AppState,
    cookies: &[String],
    mut headers: HeaderMap,
) -> Arc<RequestContext> {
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
        // A removed cookie is empty; the end of a value can be padding.
        .filter(|pair| {
            pair.split_once('=')
                .is_some_and(|(_, value)| !value.is_empty())
        })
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
                trusted_proxies: Vec::new(),
            },
        )
        .await;

    // 1. Signed-out request is rejected by SignedIn guard.
    let anon_ctx = context_with_cookies(&state, &[]);
    assert!(
        SignedIn::from_treat_request(&anon_ctx, &state)
            .await
            .is_err()
    );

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

    // A browser sends the cookie with the WebSocket of any site's page, which must get no terminal.
    let origins = [
        (Some("http://localhost:7070"), true),
        (Some("http://preview.localhost:7070"), false),
        (Some("null"), false),
        (None, false),
    ];
    for (origin, may_upgrade) in origins {
        let origin = origin.map(|origin| (header::ORIGIN, HeaderValue::from_static(origin)));
        let context = context_with(&state, &admin_cookies, origin.into_iter().collect());
        let reader = RestOrDebugReader::from_treat_request(&context, &state)
            .await
            .unwrap();
        assert!(reader.caller.is_some());
        assert_eq!(reader.may_upgrade, may_upgrade);
    }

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
    // Everyone who may read a project sees who wrote a commit, but not the account's address.
    for (user, email) in [
        (&admin_user, "1001+leahadmin@users.noreply.github.com"),
        (&contrib_user, "3003+octocontrib@users.noreply.github.com"),
    ] {
        let signature = server_commit::signature(&state, user).await.unwrap();
        assert_eq!(
            (signature.name, signature.email),
            (user.display_name.clone(), email.into())
        );
    }

    let invite = server_invite::Entity::find()
        .filter(server_invite::Column::GithubLogin.eq("octocontrib"))
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(invite.accepted_user_id, Some(contrib_user.id.clone()));
    assert!(invite.accepted_at.is_some());

    let contrib_ctx = context_with_cookies(&state, &contrib_cookies);
    assert!(
        SignedIn::from_treat_request(&contrib_ctx, &state)
            .await
            .is_ok()
    );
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
    state
        .auth
        .sign_out(&contrib_ctx, &sign_out_res)
        .await
        .unwrap();
    assert!(
        SignedIn::from_treat_request(&contrib_ctx, &state)
            .await
            .is_err()
    );
}

#[test]
fn github_logins_are_trimmed_unprefixed_and_lowercased() {
    assert_eq!(
        parse_github_logins(" @Alice , bob, , "),
        BTreeSet::from(["alice".to_owned(), "bob".to_owned()])
    );
}

#[tokio::test]
async fn rest_reads_take_an_api_token_as_the_basic_password() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let nix = super::user_with_token(&state, "nix", false).await;
    let parts = |authorization: &str| {
        Request::builder()
            .uri("/api/v1/projects/alice/tool/releases/v1/tool-1.tar.gz")
            .header(header::AUTHORIZATION, authorization)
            .body(())
            .unwrap()
            .into_parts()
            .0
    };
    for authorization in [nix.basic(), nix.bearer()] {
        let caller = super::extract::<ReadCaller>(&state, &parts(&authorization))
            .await
            .unwrap();
        assert_eq!(caller.0.id, nix.user.id);
    }
    let wrong = format!("Basic {}", BASE64.encode("nix:wrong"));
    let err = super::extract::<ReadCaller>(&state, &parts(&wrong))
        .await
        .err()
        .unwrap();
    assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
}

/// Sends `body` to `uri` through the test API, with `Authorization: Bearer <token>` when
/// `token` is given and without credentials otherwise, and gives the status, the
/// `shelter-error-code` header, and the body.
async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Option<String>, Bytes) {
    let mut request = Request::builder().method(method).uri(uri);
    request = match token {
        Some(token) => request.header(header::AUTHORIZATION, format!("Bearer {token}")),
        None => request.header(super::ANONYMOUS, "1"),
    };
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let code = response
        .headers()
        .get("shelter-error-code")
        .map(|code| code.to_str().unwrap().to_owned());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, code, body)
}

/// The `code` of a REST error body.
fn rest_code(body: &Bytes) -> String {
    let error: serde_json::Value = serde_json::from_slice(body).unwrap();
    error["code"].as_str().unwrap().to_owned()
}

/// A server whose mock GitHub signs in the server admin `leahadmin` with the code `code_leah`.
async fn state_with_leah(store: &TestStore) -> AppState {
    let mock_base = spawn_mock_github(vec![(
        "code_leah",
        MockGitHubUser {
            id: 1001,
            login: "LeahAdmin".to_owned(),
            name: Some("Leah".to_owned()),
            avatar_url: None,
            bio: None,
            email: Some("leah@example.test".to_owned()),
            emails: vec![],
        },
    )])
    .await;
    store
        .state_with_auth(
            Limits::default(),
            AuthConfig {
                origin: "http://localhost:7070".to_owned(),
                auth_key: vec![0xAB; 32],
                github_client_id: Some("gh_client_id".to_owned()),
                github_client_secret: Some("gh_client_secret".to_owned()),
                admin_github_logins: parse_github_logins("LeahAdmin"),
                github_endpoints: GitHubEndpoints {
                    authorization_url: format!("{mock_base}/login/oauth/authorize"),
                    token_url: format!("{mock_base}/login/oauth/access_token"),
                    api_base: mock_base,
                },
                trusted_proxies: Vec::new(),
            },
        )
        .await
}

/// A server, its server admin `leahadmin`, and the context of a request with her session.
pub(super) async fn signed_in_leah(
    store: &TestStore,
) -> (AppState, user::Model, Arc<RequestContext>) {
    let state = state_with_leah(store).await;
    let (leah, cookies) = run_github_oauth_flow(&state, "code_leah").await.unwrap();
    let context = context_with_cookies(&state, &cookies);
    (state, leah, context)
}

#[tokio::test]
async fn api_tokens_authenticate_protocol_posts_and_rest_writes() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_leah(&store).await;
    let signed_in = || async {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };

    // A token from the RPC, and one from `shelter-server token create`.
    let name = CreateApiTokenForm {
        name: " laptop ".to_owned(),
    };
    let form = ValidatedForm::validate(name, &state, &context)
        .await
        .unwrap();
    let created = create_api_token(&state, &context, signed_in().await, form)
        .await
        .unwrap();
    assert_eq!(created.summary.name, "laptop");
    let operator = find_user(&state.db, "@leahadmin").await.unwrap();
    assert_eq!(operator.id, leah.id);
    let auth_store = SqlStore::new(store.storage.pool().clone());
    let now = Utc::now().timestamp().try_into().unwrap();
    let issued = issue(&auth_store, &operator, "ci", now).await.unwrap();
    let listed = api_tokens(&state, signed_in().await).await.unwrap();
    let mut names: Vec<_> = listed.iter().map(|token| token.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["ci", "laptop"]);

    let app = router(state.clone());
    create_project(&app, "alice/demo").await;
    let has = pb::HasRequest::default().encode_to_vec();
    let has_uri = "/api/shelter/v1/projects/alice/demo/has";

    // Protocol POSTs: the user with a token passes; anonymous and a wrong token get 401.
    for token in [Some(created.token.as_str()), Some(issued.token.as_str())] {
        let (status, _, body) = send(&app, "POST", has_uri, token, has.clone()).await;
        assert_eq!(status, StatusCode::OK, "{token:?}: {body:?}");
    }
    for token in [None, Some("wrong")] {
        let (status, code, _) = send(&app, "POST", has_uri, token, has.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
        assert_eq!(code.as_deref(), Some("unauthorized"));
    }
    // HTTP Basic whose password is an API token authenticates (the user name is ignored);
    // another password is a wrong token.
    for (credentials, status) in [
        (format!("anyone:{}", issued.token), StatusCode::OK),
        ("alice:secret".to_owned(), StatusCode::UNAUTHORIZED),
    ] {
        let basic = Request::builder()
            .method("POST")
            .uri(has_uri)
            .header(
                header::AUTHORIZATION,
                format!("Basic {}", BASE64.encode(&credentials)),
            )
            .body(Body::from(has.clone()))
            .unwrap();
        assert_eq!(app.clone().oneshot(basic).await.unwrap().status(), status);
    }
    // A header that isn't visible ASCII can't be read: it fails closed.
    let unreadable = Request::builder()
        .method("POST")
        .uri(has_uri)
        .header(
            header::AUTHORIZATION,
            header::HeaderValue::from_bytes(b"Bearer \xfftoken").unwrap(),
        )
        .body(Body::from(has.clone()))
        .unwrap();
    let response = app.clone().oneshot(unreadable).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get("shelter-error-code").unwrap(),
        "unauthorized"
    );

    // REST writes: a token passes authentication and reaches the resource (a create without a
    // source is a bad body).
    let rest_uri = "/api/v1/projects/alice/demo/proposals";
    let json = br#"{"title": "A proposal"}"#.to_vec();
    let (status, _, body) = send(&app, "POST", rest_uri, Some(&created.token), json.clone()).await;
    assert_eq!(
        (status, rest_code(&body)),
        (StatusCode::BAD_REQUEST, "bad_json".to_owned())
    );
    let (status, _, body) = send(&app, "PATCH", rest_uri, Some(&issued.token), b"{".to_vec()).await;
    assert_eq!(
        (status, rest_code(&body)),
        (StatusCode::BAD_REQUEST, "bad_json".to_owned())
    );
    let too_large = vec![b' '; usize::try_from(MAX_JSON_BODY).unwrap() + 1];
    let (status, _, _) = send(&app, "POST", rest_uri, Some(&issued.token), too_large).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let missing = "/api/v1/projects/alice/missing/proposals/1";
    let (status, _, body) = send(&app, "DELETE", missing, Some(&issued.token), vec![]).await;
    assert_eq!(
        (status, rest_code(&body)),
        (StatusCode::NOT_FOUND, "project_not_found".to_owned())
    );
    let (status, _, _) = send(&app, "POST", rest_uri, Some("wrong"), json.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Without credentials the session path rejects it: `401` on a native route. A test request
    // context is not native, so treat-auth answers with its `on_signed_out` redirect instead.
    let (status, _, _) = send(&app, "POST", rest_uri, None, json.clone()).await;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);

    // A revoked token is a wrong token.
    let revoke = || async {
        let key = created.summary.key.clone();
        let form = ValidatedForm::validate(RevokeApiTokenForm { key }, &state, &context);
        revoke_api_token(&state, signed_in().await, form.await.unwrap())
            .await
            .unwrap()
    };
    assert!(revoke().await);
    assert!(!revoke().await);
    let (status, _, _) = send(&app, "POST", has_uri, Some(&created.token), has).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn can_maintain_is_admin_owner_or_accepted_maintainer() {
    let store = TestStore::new().await;
    temp_project(&store.storage, "alice/demo").await;
    let state = store.state(Limits::default()).await;
    let project = project::Entity::find()
        .filter(project::Column::Path.eq("alice/demo"))
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();

    let mut users = HashMap::new();
    for (name, is_admin) in [
        ("admin", true),
        ("owner", false),
        ("maintainer", false),
        ("project_admin", false),
        ("invited", false),
        ("contributor", false),
        ("plain", false),
    ] {
        let model = user::ActiveModel {
            id: Set(UserId::new()),
            display_name: Set(name.to_owned()),
            username: Set(name.to_owned()),
            email: Set(format!("{name}@example.test")),
            bio: Set(String::new()),
            avatar_url: Set(None),
            is_admin: Set(is_admin),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&state.db)
        .await
        .unwrap();
        users.insert(name, model);
    }
    project::ActiveModel {
        id: Unchanged(project.id.clone()),
        owner_id: Set(Some(users["owner"].id.clone())),
        // Its row came from storage, so it is private.
        visibility: Set(crate::server::enums::ProjectVisibility::Members),
        ..Default::default()
    }
    .update(&state.db)
    .await
    .unwrap();
    for (name, role, pending_invite) in [
        ("maintainer", ProjectRole::Maintainer, false),
        ("project_admin", ProjectRole::Admin, false),
        ("invited", ProjectRole::Maintainer, true),
        ("contributor", ProjectRole::Contributor, false),
    ] {
        project_collaborator::ActiveModel {
            id: Set(ProjectCollaboratorId::new()),
            project_id: Set(project.id.clone()),
            user_id: Set(users[name].id.clone()),
            role: Set(role),
            pending_invite: Set(pending_invite),
            created_at: Set(Utc::now()),
        }
        .insert(&state.db)
        .await
        .unwrap();
    }

    for (name, expected) in [
        ("admin", true),
        ("owner", true),
        ("maintainer", true),
        ("project_admin", true),
        ("invited", false),
        ("contributor", false),
        ("plain", false),
    ] {
        let maintains = can_maintain(&state.db, &project.id, &users[name])
            .await
            .unwrap();
        assert_eq!(maintains, expected, "{name}");
        let header = read_project_header(&state.db, &users[name], "alice/demo")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(header.can_maintain, expected, "{name}");
    }
    let elsewhere = ProjectId::new();
    assert!(
        !can_maintain(&state.db, &elsewhere, &users["owner"])
            .await
            .unwrap()
    );
}

/// `token create --user` matches logins case-insensitively, but usernames are unique only
/// case-sensitively: a login that matches several users fails instead of picking one.
#[tokio::test]
async fn find_user_refuses_ambiguous_logins() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    for name in ["Alice", "alice", "bob"] {
        user::ActiveModel {
            id: Set(UserId::new()),
            display_name: Set(name.to_owned()),
            username: Set(name.to_owned()),
            email: Set(format!("{name}@example.test")),
            bio: Set(String::new()),
            avatar_url: Set(None),
            is_admin: Set(false),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&state.db)
        .await
        .unwrap();
    }
    assert_eq!(find_user(&state.db, "@BOB").await.unwrap().username, "bob");
    let err = find_user(&state.db, "alice").await.unwrap_err().to_string();
    assert!(err.contains("matches several users"), "{err}");
    let err = find_user(&state.db, "carol").await.unwrap_err().to_string();
    assert!(err.contains("no user carol"), "{err}");
}

#[tokio::test]
async fn the_new_project_form_refuses_a_subproject_path() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_leah(&store).await;
    let form = NewProjectForm {
        owner: leah.username.clone(),
        name: "tools+wiki".to_owned(),
        description: String::new(),
        trunk: false,
        flake: false,
        readme: false,
    };
    let form = ValidatedForm::validate(form, &state, &context)
        .await
        .unwrap();
    let signed_in = SignedIn::from_treat_request(&context, &state)
        .await
        .unwrap();
    let refused = new_project::create_project(&state, Extract::for_test(signed_in), form).await;
    let Err(ActionError::Issues(issues)) = refused else {
        panic!("the form was accepted");
    };
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code(), "bad_name");
    let stored = store
        .storage
        .list_projects(Listing::WithSubprojects, "", "", 10)
        .await;
    assert!(stored.unwrap().is_empty());
}

/// A first commit that the server can't sign leaves no project without its trunk behind.
#[tokio::test]
async fn a_server_with_a_replaced_signing_key_creates_no_project() {
    let store = TestStore::new().await;
    let state = state_with_leah(&store).await;
    let (leah, cookies) = run_github_oauth_flow(&state, "code_leah").await.unwrap();
    let context = context_with_cookies(&state, &cookies);
    let dir = tempfile::tempdir().unwrap();
    crate::server::server_signing::rotate(dir.path(), &state.db, false)
        .await
        .unwrap();
    let form = NewProjectForm {
        owner: leah.username.clone(),
        name: "tools".to_owned(),
        description: String::new(),
        trunk: true,
        flake: false,
        readme: true,
    };
    let form = ValidatedForm::validate(form, &state, &context)
        .await
        .unwrap();
    let signed_in = SignedIn::from_treat_request(&context, &state)
        .await
        .unwrap();
    let refused = new_project::create_project(&state, Extract::for_test(signed_in), form).await;
    assert!(matches!(refused, Err(ActionError::Error(_))), "{refused:?}");
    let stored = store
        .storage
        .list_projects(Listing::WithSubprojects, "", "", 10)
        .await;
    assert!(stored.unwrap().is_empty());
}

/// People who sign in wait for GitHub, but nobody waits for them, and not forever.
#[tokio::test]
async fn a_slow_github_keeps_no_one_from_signing_in() {
    let store = TestStore::new().await;
    let state = state_with_leah(&store).await;
    let context = context_with_cookies(&state, &[]);
    let started = NativeResponse::new();
    let provider = state.auth.provider(GITHUB_PROVIDER).unwrap();
    let url = provider.start(&context, &started, "/", None, &[]).await;
    let url = url.unwrap();
    let callback = |code: &str| {
        let state = extract_query_param(&url, "state");
        format!("{GITHUB_CALLBACK}?code={code}&state={state}")
    };
    let cookies = extract_cookies(&started.into_response(treat::redirect(url.clone())));
    let ended = async |State((state, cookies)): State<(AppState, Vec<String>)>,
                       Query(query): Query<Callback>| {
        let context = context_with_cookies(&state, &cookies);
        github_callback(&state, &context, &query).await
    };
    let app = Router::new()
        .route(GITHUB_CALLBACK, get(ended))
        .fallback(async || "a page")
        .with_state((state.clone(), cookies))
        .layer(from_fn_with_state(state.clone(), page_cache::serve));
    let open = async |uri: String| {
        let request = Request::get(uri).body(Body::empty()).unwrap();
        app.clone().oneshot(request).await.unwrap()
    };
    let limits = state.registry.limits();
    let count = limits.visitor_sign_ins.max(limits.visitor_renders) + 1;
    let stuck = futures::future::join_all((0..count).map(|_| open(callback("code_stuck"))));
    let others = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(open("/sign-in".to_owned()).await.status(), StatusCode::OK);
        let signed_in = open(callback("code_leah")).await;
        assert!(signed_in.status().is_redirection());
        assert!(!extract_cookies(&signed_in).is_empty());
    };
    let all = async { tokio::join!(stuck, others) };
    let (stuck, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), all)
        .await
        .expect("GitHub has a time limit");
    assert!(stuck.iter().all(|reply| !reply.status().is_success()));
}

fn github_user(id: u64, login: &str) -> MockGitHubUser {
    MockGitHubUser {
        id,
        login: login.to_owned(),
        name: None,
        avatar_url: None,
        bio: None,
        email: Some(format!("{id}@example.test")),
        emails: Vec::new(),
    }
}

/// A server that lists `leah` as an admin, with these GitHub accounts by sign-in code.
async fn state_with_accounts(store: &TestStore, users: Vec<(&str, MockGitHubUser)>) -> AppState {
    let api_base = spawn_mock_github(users).await;
    let config = AuthConfig {
        github_client_id: Some("gh_client_id".to_owned()),
        github_client_secret: Some("gh_client_secret".to_owned()),
        admin_github_logins: parse_github_logins("leah"),
        github_endpoints: GitHubEndpoints {
            authorization_url: format!("{api_base}/login/oauth/authorize"),
            token_url: format!("{api_base}/login/oauth/access_token"),
            api_base,
        },
        ..super::auth_config()
    };
    store.state_with_auth(Limits::default(), config).await
}

/// What the browser gets at the end of a sign-in with `code`.
async fn finish_sign_in(state: &AppState, code: &str) -> treat::axum::response::Response {
    let context = context_with_cookies(state, &[]);
    let started = NativeResponse::new();
    let provider = state.auth.provider(GITHUB_PROVIDER).unwrap();
    let url = provider
        .start(&context, &started, "/a?b=c", None, &[])
        .await;
    let url = url.unwrap();
    let query = Callback {
        code: Some(code.to_owned()),
        state: Some(extract_query_param(&url, "state")),
        error: None,
        result: None,
    };
    let cookies = extract_cookies(&started.into_response(treat::redirect(url)));
    github_callback(state, &context_with_cookies(state, &cookies), &query).await
}

fn location(response: &treat::axum::response::Response) -> &str {
    response.headers()[header::LOCATION].to_str().unwrap()
}

/// GitHub gives a login that its owner gave up to anyone. The admin role stays with the account
/// that had it first, and so does its other data.
#[tokio::test]
async fn a_listed_login_belongs_to_its_first_github_account() {
    let store = TestStore::new().await;
    let users = vec![
        ("renamed", github_user(1, "leah2")),
        // The last one of an ID is what GitHub says of it at a sign-up.
        ("leah", github_user(1, "Leah")),
        ("stranger", github_user(9, "leah")),
    ];
    let state = state_with_accounts(&store, users).await;
    let (leah, _) = run_github_oauth_flow(&state, "leah").await.unwrap();
    assert!(leah.is_admin);

    // She hasn't signed in since she gave the login up.
    let refused = finish_sign_in(&state, "stranger").await;
    assert_eq!(location(&refused), "/sign-in?problem=refused");
    assert_eq!(user::Entity::find().all(&state.db).await.unwrap().len(), 1);

    // An invite lets the stranger in, without her role and next to her account.
    let invite = |by: &user::Model| server_invite::ActiveModel {
        id: Set(ServerInviteId::new()),
        github_login: Set("leah".to_owned()),
        invited_by_user_id: Set(Some(by.id.clone())),
        accepted_user_id: Set(None),
        created_at: Set(Utc::now()),
        accepted_at: Set(None),
    };
    invite(&leah).insert(&state.db).await.unwrap();
    let (stranger, _) = run_github_oauth_flow(&state, "stranger").await.unwrap();
    assert_eq!(
        (stranger.username.as_str(), stranger.is_admin),
        ("leah", false)
    );
    let find = async |id: &UserId| {
        let found = user::Entity::find_by_id(id.clone()).one(&state.db).await;
        found.unwrap().unwrap()
    };
    let replaced = find(&leah.id).await;
    assert_eq!(replaced.username, format!("gh_{}", leah.id));
    assert!(replaced.is_admin);
    let (renamed, _) = run_github_oauth_flow(&state, "renamed").await.unwrap();
    assert_eq!(renamed.id, leah.id);
    assert_eq!(
        (renamed.username.as_str(), renamed.is_admin),
        ("leah2", true)
    );

    // The list makes an admin once: a role that was taken away doesn't come back.
    apply(&state, &leah, &stranger.id, AccountChange::MakeAdmin)
        .await
        .unwrap();
    apply(&state, &stranger, &leah.id, AccountChange::RemoveAdmin)
        .await
        .unwrap();
    let (again, _) = run_github_oauth_flow(&state, "leah").await.unwrap();
    assert_eq!((again.username.as_str(), again.is_admin), ("Leah", false));
}

/// A sign-in that fails ends on the sign-in page, and leaves no session behind.
#[tokio::test]
async fn a_failed_sign_in_says_why_and_leaves_no_session() {
    let store = TestStore::new().await;
    let users = vec![
        ("broken", github_user(1, "")),
        ("leah", github_user(1, "leah")),
        ("uninvited", github_user(2, "mallory")),
    ];
    let state = state_with_accounts(&store, users).await;
    let signed_in = finish_sign_in(&state, "leah").await;
    assert_eq!(location(&signed_in), "/a?b=c");
    let leah = find_user(&state.db, "leah").await.unwrap();
    let sessions = async || state.auth.sessions(&leah).await.unwrap().len();
    assert_eq!(sessions().await, 1);

    let broken = finish_sign_in(&state, "broken").await;
    let back = "/sign-in?problem=failed&next=%2Fa%3Fb%3Dc";
    assert_eq!(location(&broken), back);
    assert_eq!(extract_cookies(&broken), Vec::<String>::new());
    assert_eq!(sessions().await, 1);

    let unknown = finish_sign_in(&state, "no such code").await;
    assert_eq!(location(&unknown), "/sign-in?problem=failed");
    let uninvited = finish_sign_in(&state, "uninvited").await;
    assert_eq!(location(&uninvited), "/sign-in?problem=refused");
    let admin = leah.clone();
    let other = super::insert_user(&state, "other", true).await;
    apply(&state, &other, &admin.id, AccountChange::Ban)
        .await
        .unwrap();
    let banned = finish_sign_in(&state, "leah").await;
    assert_eq!(location(&banned), "/sign-in?problem=refused");
}

/// Inviting a login again helps once its invite was used, and keeps a pending one.
#[tokio::test]
async fn a_used_invite_can_be_given_again() {
    let store = TestStore::new().await;
    let users = vec![
        ("leah", github_user(1, "leah")),
        ("first", github_user(2, "octo")),
        ("second", github_user(3, "octo")),
    ];
    let state = state_with_accounts(&store, users).await;
    let (_, cookies) = run_github_oauth_flow(&state, "leah").await.unwrap();
    let context = context_with_cookies(&state, &cookies);
    let invite = async || {
        let admin = Admin::from_treat_request(&context, &state).await.unwrap();
        let form = CreateInviteForm {
            github_login: "@Octo".to_owned(),
        };
        let form = ValidatedForm::validate(form, &state, &context)
            .await
            .unwrap();
        // It ends with a redirect.
        let sent = create_invite(&state, Extract::for_test(admin), form).await;
        assert!(matches!(sent, Err(ActionError::Error(_))));
        let rows = server_invite::Entity::find().all(&state.db).await.unwrap();
        <[_; 1]>::try_from(rows).unwrap()
    };
    let [pending] = invite().await;
    assert_eq!(invite().await, [pending]);
    let (first, _) = run_github_oauth_flow(&state, "first").await.unwrap();
    assert!(run_github_oauth_flow(&state, "second").await.is_err());
    let [again] = invite().await;
    assert_eq!((again.accepted_at, again.accepted_user_id), (None, None));
    let (second, _) = run_github_oauth_flow(&state, "second").await.unwrap();
    assert_ne!(first.id, second.id);
    assert_eq!(second.username, "octo");
}

fn bearer(token: &str) -> HeaderMap {
    let value = HeaderValue::from_str(&format!("Bearer {token}")).unwrap();
    HeaderMap::from_iter([(header::AUTHORIZATION, value)])
}

/// Wrong tokens are limited by the address of the client, which a trusted proxy names, and never
/// lock out one that works.
#[tokio::test]
async fn failed_sign_ins_are_limited_per_client() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = super::user_with_token(&state, "alice", false).await;
    let call = async |token: &str| {
        let context = context_with(&state, &[], bearer(token));
        ApiCaller::from_treat_request(&context, &state).await
    };
    for _ in 0..SIGN_IN_ATTEMPTS {
        let refused = call("wrong").await.err().unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    }
    let refused = call("wrong").await.err().unwrap();
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(call(&alice.token).await.is_ok());
}

/// Every way in ends with a ban, and work that goes on sees it. No admin is left out by accident.
#[tokio::test]
async fn a_ban_ends_sessions_tokens_and_open_work() {
    let store = TestStore::new().await;
    let users = vec![
        ("leah", github_user(1, "leah")),
        ("octo", github_user(2, "octo")),
    ];
    let state = state_with_accounts(&store, users).await;
    let (leah, _) = run_github_oauth_flow(&state, "leah").await.unwrap();
    let octo = super::insert_user(&state, "octo", false).await;
    let token = super::user_with_token(&state, "octo", false).await.token;
    let now = Utc::now().timestamp().try_into().unwrap();
    let id = "ab".repeat(32);
    let session = treat_auth::AuthSession {
        key: treat_auth::SessionKey::from_bytes(sha2::Sha256::digest(&id).into()),
        user: octo.id.to_string(),
        session_version: treat_auth::SessionVersion::from_bytes([7; 16]),
        signed_in: now,
        last_use: now,
        expires: now + 3600,
        methods: Vec::new(),
        user_agent: None,
        client_address: None,
    };
    state
        .auth_runtime
        .tokens
        .add_session(&session)
        .await
        .unwrap();
    let cookie = HeaderValue::from_str(&format!("{}={id}", treat_auth::SESSION_COOKIE)).unwrap();
    let cookies = HeaderMap::from_iter([(header::COOKIE, cookie)]);
    // What an open terminal checks.
    let open = [Credential::of(&cookies), Credential::of(&bearer(&token))];
    for credential in &open {
        credential.check(&state).await.unwrap();
    }

    let refused = apply(&state, &leah, &leah.id, AccountChange::Ban).await;
    assert_eq!(refused.unwrap_err().code, "own_account");
    let refused = apply(&state, &leah, &leah.id, AccountChange::RemoveAdmin).await;
    assert_eq!(refused.unwrap_err().code, "last_admin");
    let refused = apply(&state, &octo, &leah.id, AccountChange::Ban).await;
    assert_eq!(refused.unwrap_err().code, "last_admin");

    let invite = async |login: &str, by: &user::Model, accepted: bool| {
        let row = server_invite::ActiveModel {
            id: Set(ServerInviteId::new()),
            github_login: Set(login.to_owned()),
            invited_by_user_id: Set(Some(by.id.clone())),
            accepted_user_id: Set(None),
            created_at: Set(Utc::now()),
            accepted_at: Set(accepted.then(Utc::now)),
        };
        row.insert(&state.db).await.unwrap();
    };
    invite("sock", &octo, false).await;
    invite("friend", &octo, true).await;
    invite("other", &leah, false).await;

    apply(&state, &leah, &octo.id, AccountChange::Ban)
        .await
        .unwrap();
    // Those who came stay. Nobody else comes on the word of a banned admin.
    let invites = server_invite::Entity::find().all(&state.db).await.unwrap();
    let mut invited: Vec<&str> = invites
        .iter()
        .map(|row| row.github_login.as_str())
        .collect();
    invited.sort_unstable();
    assert!(!invited.contains(&"sock"), "{invited:?}");
    assert!(
        invited.contains(&"friend") && invited.contains(&"other"),
        "{invited:?}"
    );
    for credential in &open {
        assert_eq!(credential.check(&state).await.unwrap_err().status, 401);
    }
    let context = context_with(&state, &[], bearer(&token));
    assert!(
        ApiCaller::from_treat_request(&context, &state)
            .await
            .is_err()
    );
    assert!(active_user(&state, &octo.id).await.is_err());
    // A banned admin is no other admin.
    apply(&state, &leah, &octo.id, AccountChange::MakeAdmin)
        .await
        .unwrap();
    let refused = apply(&state, &octo, &leah.id, AccountChange::RemoveAdmin).await;
    assert_eq!(refused.unwrap_err().code, "last_admin");

    apply(&state, &leah, &octo.id, AccountChange::Unban)
        .await
        .unwrap();
    assert!(active_user(&state, &octo.id).await.is_ok());
    for credential in &open {
        assert!(credential.check(&state).await.is_err());
    }
}

/// An old session, stolen or forgotten, binds no key to the account, on the web and over REST.
#[tokio::test]
async fn an_old_session_adds_no_signing_key() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = super::insert_user(&state, "alice", false).await;
    let now: u64 = Utc::now().timestamp().try_into().unwrap();
    let id = "ef".repeat(32);
    let session = treat_auth::AuthSession {
        key: treat_auth::SessionKey::from_bytes(sha2::Sha256::digest(&id).into()),
        user: alice.id.to_string(),
        session_version: treat_auth::SessionVersion::from_bytes([7; 16]),
        signed_in: now - 2 * 3600,
        last_use: now,
        expires: now + 3600,
        methods: Vec::new(),
        user_agent: None,
        client_address: None,
    };
    let added = state.auth_runtime.tokens.add_session(&session).await;
    added.unwrap();
    let context = context_with_cookies(&state, &[format!("{}={id}", treat_auth::SESSION_COOKIE)]);
    let caller = ApiCaller::from_treat_request(&context, &state).await;
    let reply = signing_keys::rest_add(&state, &caller.unwrap(), Body::from("{}")).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    let form = AddSigningKeyForm {
        title: String::new(),
        challenge: String::new(),
        signature: "x".to_owned(),
    };
    let form = ValidatedForm::validate(form, &state, &context)
        .await
        .unwrap();
    let signed_in = SignedIn::from_treat_request(&context, &state).await;
    let signed_in = Extract::for_test(signed_in.unwrap());
    let refused = signing_keys::add_signing_key(&state, signed_in, form).await;
    let Err(ActionError::Error(refused)) = refused else {
        panic!("an old session added a key");
    };
    assert_eq!(refused.code(), Some(treat_auth::codes::REAUTH_REQUIRED));
}

/// Revoking a token ends the work that it started; a logout revokes only what a login made.
#[tokio::test]
async fn a_logout_revokes_the_token_of_a_login_only() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = super::user_with_token(&state, "alice", false).await;
    let end = async |token: &str| {
        let reply = rest_end(&state, &alice.user, &bearer(token)).await;
        assert_eq!(reply.status(), StatusCode::OK);
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["revoked"] == true
    };
    assert!(!end(&alice.token).await);
    let by_hand = Credential::of(&bearer(&alice.token));
    by_hand.check(&state).await.unwrap();

    let now = Utc::now().timestamp().try_into().unwrap();
    let token = "cd".repeat(32);
    let scopes = [DEVICE_SCOPE.to_owned()];
    let added = state
        .auth_runtime
        .tokens
        .add_api_token(treat_auth::NewApiToken {
            key: token_key(&token),
            user: alice.user.id.as_ref(),
            name: CLIENT_NAME,
            scopes: &scopes,
            created: now,
            expires: now + 3600,
            signup: None,
            session_version: treat_auth::SessionVersion::from_bytes([7; 16]),
        });
    assert!(added.await.unwrap());
    let login = Credential::of(&bearer(&token));
    login.check(&state).await.unwrap();
    assert!(end(&token).await);
    assert!(login.check(&state).await.is_err());
}
