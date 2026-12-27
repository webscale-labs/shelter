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
use treat_auth::{Callback, NativeResponse, SqlStore};

use super::{TestStore, create_project, router, temp_project};
use crate::AppState;
use crate::server::auth::{
    Admin, AuthConfig, GITHUB_CALLBACK, GITHUB_PROVIDER, GitHubEndpoints, ReadCaller,
    RestOrDebugReader, SignedIn, github_callback, parse_github_logins, sync_github_profile,
};
use crate::server::entities::{project, project_collaborator, server_invite, user};
use crate::server::enums::ProjectRole;
use crate::server::new_project::{self, NewProjectForm};
use crate::server::page_cache;
use crate::server::project::Limits;
use crate::server::projects::{can_maintain, read_project_header};
use crate::server::rest::MAX_JSON_BODY;
use crate::server::server_commit;
use crate::server::storage::Listing;
use crate::server::tokens::{
    CreateApiTokenForm, RevokeApiTokenForm, api_tokens, create_api_token, find_user, issue,
    revoke_api_token,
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
                            Json(json!({
                                "id": u.id,
                                "login": u.login,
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
                |State(state): State<Arc<MockGitHubState>>, Path(id): Path<u64>| async move {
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
