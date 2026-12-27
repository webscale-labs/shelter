//! Who can read a project: every entry point answers for an unreadable project as for a missing
//! one, and lists leave it out.

use prost::Message as _;
use sea_orm::{
    ActiveModelTrait as _, ActiveValue::Set, ActiveValue::Unchanged, ColumnTrait as _,
    ConnectionTrait as _, EntityTrait as _, QueryFilter as _,
};
use serde_json::json;
use shelter_proto::pb;
use treat::axum::Router;
use treat::axum::http::StatusCode;
use treat::extract::{Extract, FromTreatRequest as _};
use treat::form::ValidatedForm;

use super::auth::signed_in_leah;
use super::fixture::ProjectFixture;
use super::objects::{Objects, git_format};
use super::subprojects::create_wiki;
use super::{
    TestStore, TestUser, create_project, guard, project_row, project_uri, push_pack, rest, send,
    send_as, set_owner, update, user_with_token,
};
use crate::AppState;
use crate::server::assigned_issues::{AssignedIssueQuery, AssignedSort, assigned_issues};
use crate::server::auth::{SignedIn, Visitor};
use crate::server::ci_bisect::{BisectPredicateKind, StartBisectRequest};
use crate::server::ci_repro::UpdateReproducibilityConfig;
use crate::server::ci_scratch::RerunScratchRequest;
use crate::server::collaborators::{
    CollaboratorRoleForm, InviteCollaboratorForm, LeaveProjectForm, RemoveCollaboratorForm,
};
use crate::server::entities::project_collaborator::Entity as ProjectCollaborator;
use crate::server::entities::{
    issue, issue_assignee, project, project_collaborator, user, work_item,
};
use crate::server::enums::{
    DiffSide, IssueState, ProjectRole, ProjectSecretKind, ProjectVisibility, ProposalLinkKind,
    ProposalMergeStrategy, ProposalReviewState, ProposalState, WorkItemKind,
};
use crate::server::error::ApiError;
use crate::server::fetch_hosts::UpsertProjectFetchHost;
use crate::server::issues::{
    self, CreateIssueForm, DeleteIssueForm, EditIssueForm, IssueChange, IssueCommentForm,
    IssueDetailForm, IssueQuery, IssueSort, IssueStateForm, IssueVoteForm,
};
use crate::server::lock_update::{LockUpdateCadence, LockUpdateTarget, SaveLockUpdateSchedule};
use crate::server::personal_proposals::{ProposalWorklistTab, personal_proposals};
use crate::server::profiles::{ProfileSection, user_profile};
use crate::server::project::Limits;
use crate::server::projects::{self, all_projects, project_header};
use crate::server::proposals::merge::MergeOptions;
use crate::server::proposals::pins;
use crate::server::proposals::rows;
use crate::server::proposals::rpc::{
    self, EditProposalForm, NewProposalForm, ProposalCommentForm, ProposalReviewForm,
    ThreadCommentEditForm, ThreadReplyForm,
};
use crate::server::proposals::threads::ThreadDraft;
use crate::server::release_pins::WikiVersion;
use crate::server::releases::{ReleaseForm, ReleaseWikiForm};
use crate::server::secrets::UpsertProjectSecret;
use crate::server::settings::{
    self, ProjectDeletionForm, ProjectVisibilityForm, RenameProjectForm,
};
use crate::server::settings_wiki::{self, SaveWikiSettings};
use crate::server::ssh_ca::{ProjectDeploySettingsView, UpdateProjectDeploySettings};
use crate::server::storage::ProjectPath;
use crate::server::typeid::{IssueId, ProjectCollaboratorId, ProjectId, UserId, WorkItemId};
use crate::server::viewer::shell_viewer;
use crate::server::wiki::{self, SetUpWikiForm};
use crate::server::wiki_edit::{self, PageEdit, SaveTo};
use crate::server::{
    ci, ci_automation, ci_bisect, ci_cve, ci_debug, ci_effects, ci_repro, ci_runners, ci_schedules,
    ci_scratch, collaborators, compare, fetch_hosts, live, lock_update, nix_ecosystem, nix_eval,
    nix_nixos_diff, nix_options, reads, releases, scip_index, secrets, ssh_ca, wiki_search,
    work_item_search,
};

const SECRET: &str = "alice/secret";
const MISSING: &str = "alice/absent";
const ID: &str = "0101010101010101010101010101010101010101";

pub(super) async fn set_visibility(state: &AppState, path: &str, visibility: ProjectVisibility) {
    let mut row = project_row(state, path).await;
    row.visibility = Set(visibility);
    row.update(&state.db).await.unwrap();
}

/// The status and body of a request to `uri` with each `{}` replaced by `path`; the body names
/// `path` as `{}`. A protocol error is its code and message.
async fn answer(
    app: &Router,
    caller: &TestUser,
    path: &str,
    (method, uri, body): (&str, &str, &[u8]),
) -> (StatusCode, String) {
    let protocol = uri.starts_with("/api/shelter/");
    let uri = uri.replace("{}", path);
    let reply = send_as(app, method, &uri, Some(&caller.bearer()), body.to_vec()).await;
    let body = if protocol && !reply.status.is_success() {
        let error = pb::Error::decode(reply.body).unwrap();
        format!("{}: {}", error.code, error.message)
    } else {
        String::from_utf8_lossy(&reply.body).into_owned()
    };
    (reply.status, body.replace(path, "{}"))
}

#[tokio::test]
async fn a_private_project_answers_like_a_missing_one() {
    let fixture = ProjectFixture::new(SECRET).await;
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    fixture
        .push(objects, vec![update("main", None, Some(&trunk))])
        .await;
    let (state, app) = (&fixture.state, &fixture.app);
    set_visibility(state, SECRET, ProjectVisibility::Private).await;
    // carol's invite is pending, so she is as much an outsider as bob.
    fixture
        .collaborate(&fixture.carol, ProjectRole::Admin, true)
        .await;
    let erin = user_with_token(state, "erin", false).await;
    fixture
        .collaborate(&erin, ProjectRole::Contributor, false)
        .await;

    let object = format!("/api/shelter/v1/projects/{{}}/objects/commit/{ID}");
    let requests: &[(&str, &str, &[u8])] = &[
        ("GET", "/api/shelter/v1/projects/{}", b""),
        ("GET", "/api/shelter/v1/projects/{}/view", b""),
        ("GET", "/api/shelter/v1/projects/{}/ops", b""),
        ("GET", &object, b""),
        ("GET", "/api/shelter/v1/projects/{}/clones/00", b""),
        ("POST", "/api/shelter/v1/projects/{}/fetch", b""),
        ("POST", "/api/shelter/v1/projects/{}/has", b""),
        ("POST", "/api/shelter/v1/projects/{}/packs", b""),
        ("POST", "/api/shelter/v1/projects/{}/push", b""),
        ("PATCH", "/api/shelter/v1/projects/{}", b""),
        ("DELETE", "/api/shelter/v1/projects/{}", b""),
        ("GET", "/{}.git/info/refs?service=git-upload-pack", b""),
        ("POST", "/{}.git/git-upload-pack", b"0000"),
        ("GET", "/api/v1/projects/{}/refs", b""),
        ("GET", "/api/v1/projects/{}/log", b""),
        ("GET", "/api/v1/projects/{}/files/main", b""),
        ("GET", "/api/v1/projects/{}/raw/main/a.txt", b""),
        ("GET", "/api/v1/projects/{}/proposals", b""),
        ("GET", "/api/v1/projects/{}/proposals/1", b""),
        ("GET", "/api/v1/projects/{}/releases", b""),
        ("GET", "/api/v1/projects/{}/releases/v1/a.tar.gz", b""),
        ("GET", "/api/v1/projects/{}/nix-cache/nix-cache-info", b""),
        ("GET", "/api/v1/projects/{}/nix-cache/0.narinfo", b""),
        ("GET", "/api/v1/projects/{}/unknown", b""),
        ("POST", "/api/v1/projects/{}/proposals", b"{}"),
        ("PATCH", "/api/v1/projects/{}/proposals/1", b"{}"),
        (
            "PATCH",
            "/api/v1/projects/{}/releases/v1",
            b"{\"wiki\":{\"kind\":\"none\"}}",
        ),
        ("DELETE", "/api/v1/projects/{}/releases/v1", b""),
        ("DELETE", "/api/shelter/v1/projects/{}/deletion", b""),
        ("GET", "/api/v1/projects/{}/collaborators", b""),
        (
            "POST",
            "/api/v1/projects/{}/collaborators",
            b"{\"username\":\"bob\",\"role\":\"admin\"}",
        ),
        (
            "PATCH",
            "/api/v1/projects/{}/collaborators/erin",
            b"{\"role\":\"admin\"}",
        ),
        ("DELETE", "/api/v1/projects/{}/collaborators/erin", b""),
        ("DELETE", "/api/v1/projects/{}/collaborators/@me", b""),
    ];
    for &request in requests {
        for outsider in [&fixture.bob, &fixture.carol] {
            let missing = answer(app, outsider, MISSING, request).await;
            assert_eq!(missing.0, StatusCode::NOT_FOUND, "{request:?}: {missing:?}");
            let hidden = answer(app, outsider, SECRET, request).await;
            assert_eq!(hidden, missing, "{request:?}");
        }
    }
    let reads = [
        "/api/shelter/v1/projects/{}/view",
        "/api/v1/projects/{}/refs",
        requests[11].1,
    ];
    for uri in reads {
        for reader in [&fixture.alice, &erin, &fixture.dave] {
            let (status, body) = answer(app, reader, SECRET, ("GET", uri, b"")).await;
            assert_eq!(status, StatusCode::OK, "{} {uri}: {body}", reader.username);
        }
        for visibility in [ProjectVisibility::Members, ProjectVisibility::Public] {
            set_visibility(state, SECRET, visibility).await;
            let (status, _) = answer(app, &fixture.bob, SECRET, ("GET", uri, b"")).await;
            assert_eq!(status, StatusCode::OK, "{visibility:?} {uri}");
        }
        set_visibility(state, SECRET, ProjectVisibility::Private).await;
    }
    // Reading doesn't let a contributor delete.
    let delete = ("DELETE", "/api/shelter/v1/projects/{}", &b""[..]);
    assert_eq!(
        answer(app, &erin, SECRET, delete).await.0,
        StatusCode::FORBIDDEN
    );
    let cancel = ("DELETE", "/api/shelter/v1/projects/{}/deletion", &b""[..]);
    assert_eq!(
        answer(app, &erin, SECRET, cancel).await.0,
        StatusCode::FORBIDDEN
    );
}

/// A visitor reads a public project and nothing else: any other one, a missing one included,
/// answers `401`, and so does every write.
#[tokio::test]
async fn visitors_read_public_projects_only() {
    let fixture = ProjectFixture::new(SECRET).await;
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    fixture
        .push(objects, vec![update("main", None, Some(&trunk))])
        .await;
    let (state, app) = (&fixture.state, &fixture.app);
    create_wiki(state, SECRET).await;
    let reads: &[(&str, &str)] = &[
        ("GET", "/api/shelter/v1/projects/{}"),
        ("GET", "/api/shelter/v1/projects/{}/view"),
        ("POST", "/api/shelter/v1/projects/{}/fetch"),
        ("POST", "/api/shelter/v1/projects/{}/has"),
        ("GET", "/{}.git/info/refs?service=git-upload-pack"),
    ];
    let with_account: &[(&str, &str)] = &[
        ("GET", "/api/shelter/v1/projects/{}/ops"),
        ("POST", "/api/shelter/v1/projects/{}"),
        ("POST", "/api/shelter/v1/projects/{}/packs"),
        ("POST", "/api/shelter/v1/projects/{}/push"),
        ("PATCH", "/api/shelter/v1/projects/{}"),
        ("DELETE", "/api/shelter/v1/projects/{}"),
        ("DELETE", "/api/shelter/v1/projects/{}/deletion"),
    ];
    let send = async |(method, uri): (&str, &str), path: &str, authorization| {
        send_as(
            app,
            method,
            &uri.replace("{}", path),
            authorization,
            Vec::new(),
        )
        .await
    };
    let wiki = format!("{SECRET}+wiki");
    for visibility in [
        ProjectVisibility::Private,
        ProjectVisibility::Members,
        ProjectVisibility::Public,
    ] {
        set_visibility(state, SECRET, visibility).await;
        let public = visibility == ProjectVisibility::Public;
        for &request in reads {
            for path in [SECRET, &wiki] {
                let reply = send(request, path, None).await;
                if !public {
                    assert_eq!(
                        reply.status,
                        StatusCode::UNAUTHORIZED,
                        "{visibility:?} {path} {request:?}"
                    );
                    continue;
                }
                // A fetch of everything redirects to the stored clone, which visitors read too.
                let reply = match reply.headers.get("location") {
                    Some(location) => {
                        // Relative to the URL of the fetch.
                        let clone = format!(
                            "/api/shelter/v1/projects/{{}}/{}",
                            location.to_str().unwrap()
                        );
                        send(("GET", &clone), path, None).await
                    }
                    None => reply,
                };
                assert_eq!(reply.status, StatusCode::OK, "{path} {request:?}");
                if let Some(value) = reply
                    .headers
                    .get("cache-control")
                    .filter(|_| request.1.ends_with("/fetch"))
                {
                    // A clone never changes, but its project may close.
                    assert_eq!(value, "public, max-age=31536000, s-maxage=60, immutable");
                }
            }
            let missing = send(request, MISSING, None).await;
            assert_eq!(missing.status, StatusCode::UNAUTHORIZED, "{request:?}");
            if !public {
                let hidden = send(request, SECRET, None).await;
                assert_eq!(hidden.body, missing.body, "{visibility:?} {request:?}");
            }
            let wrong = send(request, SECRET, Some("Bearer wrong")).await;
            assert_eq!(
                wrong.status,
                StatusCode::UNAUTHORIZED,
                "{visibility:?} {request:?}"
            );
        }
        for &request in with_account {
            let status = send(request, SECRET, None).await.status;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{visibility:?} {request:?}"
            );
        }
    }

    // Visitors wait for each other, and never keep a user waiting.
    let limit = state.registry.caches().visitor_transfers.clone();
    let all = u32::try_from(limit.available_permits()).unwrap();
    let taken = limit.clone().acquire_many_owned(all).await.unwrap();
    let bob = fixture.bob.bearer();
    // Git shows its credentials only after a `401`.
    let refusals = [StatusCode::SERVICE_UNAVAILABLE, StatusCode::UNAUTHORIZED];
    for (request, refusal) in [reads[1], reads[4]].into_iter().zip(refusals) {
        let busy = send(request, SECRET, None).await;
        assert_eq!(busy.status, refusal, "{request:?}");
        assert!(busy.headers.contains_key("retry-after"), "{request:?}");
        let status = send(request, SECRET, Some(&bob)).await.status;
        assert_eq!(status, StatusCode::OK, "{request:?}");
    }
    drop(taken);
    for &request in reads {
        let status = send(request, SECRET, None).await.status;
        assert!(
            !status.is_client_error() && !status.is_server_error(),
            "{request:?}: {status}"
        );
    }
    // Each permit came back with the end of its response.
    assert_eq!(limit.available_permits(), all as usize);
}

/// The pages of a visitor: the reads behind them answer for a public project only, and those that
/// are slow or endless never.
#[tokio::test]
async fn visitors_open_the_pages_of_public_projects() {
    let fixture = ProjectFixture::new(SECRET).await;
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("README.md", "# Hi\n")]);
    fixture
        .push(objects, vec![update("main", None, Some(&trunk))])
        .await;
    let (state, app) = (&fixture.state, &fixture.app);
    let id = hex::encode(&trunk);
    let (parts, ()) = treat::axum::http::Request::builder()
        .uri("/")
        .body(())
        .unwrap()
        .into_parts();
    let visitor =
        async || Extract::for_test(super::extract::<Visitor>(state, &parts).await.unwrap());
    let main = || "main".to_owned();

    for visibility in [
        ProjectVisibility::Private,
        ProjectVisibility::Members,
        ProjectVisibility::Public,
    ] {
        set_visibility(state, SECRET, visibility).await;
        let public = visibility == ProjectVisibility::Public;
        for path in [SECRET, MISSING] {
            let open = public && path == SECRET;
            let path = || path.to_owned();
            macro_rules! check {
                ($($module:ident::$rpc:ident($($arg:expr),*);)*) => {$(
                    let result = $module::$rpc(state, visitor().await, $($arg),*).await;
                    let code = result.err().map(|err| err.code);
                    let expected = (!open).then_some("unauthorized");
                    assert_eq!(code, expected, "{visibility:?} {} {}", path(), stringify!($rpc));
                )*};
            }
            check! {
                reads::project_refs(path());
                reads::resolve_revision(path(), main());
                reads::commit_detail(path(), id.clone());
                reads::browse_files(path(), None, String::new());
                reads::browse_files(path(), Some(format!("commit_id({id})")), "README.md".into());
                reads::project_readme(path());
                reads::revision_diff(path(), id.clone());
                reads::flake_info(path(), None);
                releases::project_releases(path(), String::new(), 0);
                releases::latest_release(path());
                releases::project_release(path(), "v1".into());
                releases::release_wiki_bookmarks(path());
            }
            let header = project_header(state, visitor().await, path())
                .await
                .unwrap();
            assert_eq!(
                header.map(|header| header.can_maintain),
                open.then_some(false)
            );
        }
        // A query of the history, even where the project is public.
        let query = Some("latest(all())".to_owned());
        let refused =
            reads::browse_files(state, visitor().await, SECRET.into(), query, String::new());
        assert_eq!(refused.await.err().unwrap().code, "unauthorized");

        let get = async |path: &str, resource: &str| {
            let uri = format!("/api/v1/projects/{path}/{resource}");
            send(app, "GET", &uri, &[], Vec::new()).await.status
        };
        for resource in [
            "refs",
            "revisions/main",
            &format!("commits/{id}"),
            "files/main",
            "raw/main/README.md",
            "diff/main",
            "releases",
            "nix-cache/nix-cache-info",
        ] {
            let expected = if public {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            };
            assert_eq!(
                get(SECRET, resource).await,
                expected,
                "{visibility:?} {resource}"
            );
            assert_eq!(
                get(MISSING, resource).await,
                StatusCode::UNAUTHORIZED,
                "{resource}"
            );
        }
        for resource in [
            "log",
            "files/all()",
            "diff/all()",
            "conflicts/main",
            "compare/main/main",
            "proposals",
            "proposals/1",
            "unknown",
        ] {
            let status = get(SECRET, resource).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{visibility:?} {resource}"
            );
        }
    }

    let row = projects::find_by_path(&state.db, SECRET)
        .await
        .unwrap()
        .unwrap();
    insert_issue(state, &row.id, &fixture.alice.user.id, "It broke").await;
    let query = |search: &str, labels: &[&str], author: &str| IssueQuery {
        state: IssueState::Open,
        search: search.into(),
        labels: labels.iter().map(|&label| label.to_owned()).collect(),
        author: author.into(),
        sort: IssueSort::Newest,
        offset: 0,
    };
    let issues =
        async |query| issues::project_issues(state, visitor().await, SECRET.into(), query).await;
    let page = issues(query("", &[], "")).await.unwrap();
    assert_eq!(page.issues.len(), 1);
    assert!(!page.issues[0].voted);
    assert!(issues(query("", &["bug"], "")).await.is_ok());
    for endless in [
        query("broke", &[], ""),
        query("", &["a", "b"], ""),
        query("", &[], "alice"),
    ] {
        assert_eq!(issues(endless).await.err().unwrap().code, "unauthorized");
    }
    let number = page.issues[0].number;
    let detail = issues::issue_detail(state, visitor().await, SECRET.into(), number, None).await;
    let detail = detail.unwrap().unwrap();
    assert!(!detail.can_change_state && detail.viewer.is_none() && detail.people.is_empty());
    set_visibility(state, SECRET, ProjectVisibility::Members).await;
    let hidden = issues(query("", &[], "")).await.err().unwrap().code;
    assert_eq!(hidden, "unauthorized");
    let hidden = issues::issue_detail(state, visitor().await, SECRET.into(), number, None).await;
    assert_eq!(hidden.err().unwrap().code, "unauthorized");
    set_visibility(state, SECRET, ProjectVisibility::Public).await;

    let listed = projects::all_projects(state, visitor().await)
        .await
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|project| &*project.path)
            .collect::<Vec<_>>(),
        [SECRET]
    );
    create_wiki(state, SECRET).await;
    let mut pages = Objects::new();
    let first = pages.commit_files(1, &[], "first", &[("README.md", "# Home\n")]);
    let wiki_path = format!("{SECRET}+wiki");
    push_pack(
        app,
        &wiki_path,
        pages.finish(),
        vec![update("main", None, Some(&first))],
    )
    .await;
    let read = async |version: &str| {
        let version = Some(version.to_owned());
        wiki::wiki_page(
            state,
            visitor().await,
            SECRET.into(),
            version,
            String::new(),
        )
        .await
    };
    for version in ["latest", "trunk"] {
        let view = read(version).await.unwrap();
        assert!(
            !view.can_maintain && view.wiki.unwrap().page.is_some(),
            "{version}"
        );
    }
    // The page at any commit would have no end.
    assert_eq!(
        read(&hex::encode(&first)).await.err().unwrap().code,
        "unauthorized"
    );
    set_visibility(state, SECRET, ProjectVisibility::Members).await;
    assert_eq!(read("latest").await.err().unwrap().code, "unauthorized");
    assert!(
        projects::all_projects(state, visitor().await)
            .await
            .unwrap()
            .is_empty()
    );
    set_visibility(state, SECRET, ProjectVisibility::Public).await;

    // Pages of visitors wait for each other only.
    let limit = state.registry.caches().visitor_reads.clone();
    let all = u32::try_from(limit.available_permits()).unwrap();
    let _taken = limit.acquire_many_owned(all).await.unwrap();
    let busy = reads::project_refs(state, visitor().await, SECRET.into()).await;
    assert_eq!(busy.err().unwrap().code, "visitors_busy");
}

/// A visitor reads the proposals of a public project, but no pending comment, no list by a search or
/// filter, and no diff of commits that the proposal doesn't name.
#[tokio::test]
async fn visitors_read_the_proposals_of_public_projects() {
    let fixture = ProjectFixture::new(SECRET).await;
    let (state, app) = (&fixture.state, &fixture.app);
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let head = objects.commit_files(2, &[&trunk], "p", &[("a.txt", "b\n")]);
    let other = objects.commit_files(3, &[&trunk], "q", &[("a.txt", "c\n")]);
    let refs = [("main", &trunk), ("p", &head), ("q", &other)];
    let refs = refs.map(|(name, id)| update(name, None, Some(id)));
    fixture.push(objects, refs.to_vec()).await;
    let body = json!({ "title": "P", "source": { "bookmark": "p" } });
    let reply = rest(
        app,
        &fixture.alice,
        "POST",
        SECRET,
        "proposals",
        &[],
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{:?}", reply.body);
    let [trunk, head, other] = [trunk, head, other].map(hex::encode);
    let change = reply.json()["commits"][0]["change_id"].clone();
    for (body, pending) in [("sent", false), ("unsent", true)] {
        let thread = json!({ "change_id": change, "commit_id": head, "file_path": "a.txt",
            "side": "new", "line": 1, "body": body, "pending": pending });
        let to = "proposals/1/threads";
        let reply = rest(app, &fixture.alice, "POST", SECRET, to, &[], Some(thread)).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{:?}", reply.body);
    }

    let (parts, ()) = treat::axum::http::Request::builder()
        .uri("/")
        .body(())
        .unwrap()
        .into_parts();
    let visitor =
        async || Extract::for_test(super::extract::<Visitor>(state, &parts).await.unwrap());
    let path = || SECRET.to_owned();
    for visibility in [ProjectVisibility::Members, ProjectVisibility::Public] {
        set_visibility(state, SECRET, visibility).await;
        let expected = (visibility != ProjectVisibility::Public).then_some("unauthorized");
        macro_rules! check {
            ($($rpc:ident($($arg:expr),*);)*) => {$(
                let result = Box::pin(rpc::$rpc(state, visitor().await, $($arg),*)).await;
                assert_eq!(result.err().map(|err| err.code), expected, "{}", stringify!($rpc));
            )*};
        }
        check! {
            project_proposals(path(), None, None, None, None, None, None, false, None, None);
            proposal_index(path(), None);
            locate_proposal(path(), 1);
            proposal_detail(path(), 1);
            proposal_links(path(), 1);
            proposal_timeline(path(), 1, None);
            proposal_review_progress(path(), 1);
            proposal_threads(path(), 1, None);
            proposal_range_threads(path(), 1, trunk.clone(), head.clone());
            proposal_diff(path(), 1, trunk.clone(), head.clone());
        }
    }

    let detail = rpc::proposal_detail(state, visitor().await, path(), 1)
        .await
        .unwrap();
    assert!(!detail.can_edit && !detail.viewer_is_author);
    let threads = rpc::proposal_threads(state, visitor().await, path(), 1, None)
        .await
        .unwrap();
    let comments: Vec<&str> = (threads.threads.iter().flat_map(|thread| &thread.comments))
        .map(|c| &*c.body)
        .collect();
    assert_eq!(comments, ["sent"]);
    let index = rpc::proposal_index(state, visitor().await, path(), None)
        .await
        .unwrap();
    assert!(index.bookmarks.is_empty());

    let refused = |code: Option<&'static str>| assert_eq!(code, Some("unauthorized"));
    for (from, to) in [(&trunk, &other), (&other, &head)] {
        let diff = rpc::proposal_diff(state, visitor().await, path(), 1, from.clone(), to.clone());
        refused(diff.await.err().map(|err| err.code));
        let threads = rpc::proposal_range_threads(
            state,
            visitor().await,
            path(),
            1,
            from.clone(),
            to.clone(),
        );
        refused(threads.await.err().map(|err| err.code));
    }
    let some = || Some("alice".to_owned());
    for (author, source, search, ready) in [
        (some(), None, None, false),
        (None, some(), None, false),
        (None, None, some(), false),
        (None, None, None, true),
    ] {
        let viewer = visitor().await;
        let list = rpc::project_proposals(
            state,
            viewer,
            path(),
            None,
            None,
            author,
            source,
            search,
            None,
            ready,
            None,
            None,
        );
        refused(Box::pin(list).await.err().map(|err| err.code));
    }
}

/// Checks, their logs, and evaluations need an account on a public project too. Each RPC takes a
/// `SignedIn`, which a visitor never gets: `_calls` stops compiling once one takes a `Visitor`.
#[tokio::test]
async fn visitors_neither_see_nor_start_checks() {
    let fixture = ProjectFixture::new(SECRET).await;
    let state = &fixture.state;
    set_visibility(state, SECRET, ProjectVisibility::Public).await;
    let (parts, ()) = treat::axum::http::Request::builder()
        .uri("/")
        .body(())
        .unwrap()
        .into_parts();
    assert!(
        super::extract::<Visitor>(state, &parts)
            .await
            .unwrap()
            .user()
            .is_none()
    );
    assert!(super::extract::<SignedIn>(state, &parts).await.is_err());

    let _calls = async |user: fn() -> Extract<SignedIn>,
                        form: ValidatedForm<ci::RunProposalCheckForm>| {
        let (path, commit) = (|| SECRET.to_owned(), String::new);
        let _ = ci::proposal_check(state, user(), path(), 1, commit()).await;
        let _ = ci::proposal_check_report(state, user(), path(), 1, commit(), String::new()).await;
        let _ = ci::run_proposal_check(state, user(), form).await;
        let _ = ci_automation::flake_evaluation(state, user(), path(), commit()).await;
        let _ = ci_automation::evaluate_flake(state, user(), path(), commit()).await;
        let _ = nix_eval::inspect_flake_attr(state, user(), path(), None, String::new()).await;
    };
}

/// A move to a taken path fails with `project_exists`, so only the owner and server admins get
/// to try one: collaborators learn nothing about a private project at the new path.
#[tokio::test]
async fn only_the_owner_and_server_admins_rename_a_project() {
    let fixture = ProjectFixture::new("alice/tool").await;
    let (state, app) = (&fixture.state, &fixture.app);
    create_project(app, SECRET).await;
    set_owner(state, SECRET, &fixture.alice).await;
    set_visibility(state, SECRET, ProjectVisibility::Private).await;
    fixture
        .collaborate(&fixture.bob, ProjectRole::Maintainer, false)
        .await;
    fixture
        .collaborate(&fixture.carol, ProjectRole::Admin, false)
        .await;

    let patch = async |caller: &TestUser, from: &str, to: &str| {
        let request = pb::UpdateProjectRequest {
            path: Some(to.into()),
            description: Some(format!("By {}", caller.username)),
            ..Default::default()
        };
        let request = request.encode_to_vec();
        answer(
            app,
            caller,
            from,
            ("PATCH", "/api/shelter/v1/projects/{}", &request),
        )
        .await
    };
    for collaborator in [&fixture.bob, &fixture.carol] {
        let free = patch(collaborator, "alice/tool", MISSING).await;
        assert_eq!(free.0, StatusCode::FORBIDDEN, "{free:?}");
        assert!(free.1.contains("only the owner"), "{free:?}");
        assert_eq!(patch(collaborator, "alice/tool", SECRET).await, free);
        assert_eq!(patch(collaborator, "alice/tool", "bob/tool").await, free);
        // The current path is no move.
        let edit = patch(collaborator, "alice/tool", "alice/tool").await;
        assert_eq!(edit.0, StatusCode::OK, "{edit:?}");
    }
    let taken = patch(&fixture.alice, "alice/tool", SECRET).await;
    assert_eq!(taken.0, StatusCode::CONFLICT, "{taken:?}");
    let renamed = patch(&fixture.alice, "alice/tool", "alice/tools").await;
    assert_eq!(renamed.0, StatusCode::OK, "{renamed:?}");
    let moved = patch(&fixture.dave, "alice/tools", "erin/tools").await;
    assert_eq!(moved.0, StatusCode::OK, "{moved:?}");
}

/// A row can be missing after a lost write, until the next start.
#[tokio::test]
async fn only_server_admins_reach_a_project_without_a_row() {
    let fixture = ProjectFixture::new(SECRET).await;
    let (state, app) = (&fixture.state, &fixture.app);
    let row = projects::find_by_path(&state.db, SECRET)
        .await
        .unwrap()
        .unwrap();
    project::Entity::delete_by_id(row.id)
        .exec(&state.db)
        .await
        .unwrap();

    assert!(!can_view(app, &fixture.alice, SECRET).await);
    assert!(can_view(app, &fixture.dave, SECRET).await);
    let delete = ("DELETE", "/api/shelter/v1/projects/{}", &b""[..]);
    assert_eq!(
        answer(app, &fixture.alice, SECRET, delete).await.0,
        StatusCode::NOT_FOUND
    );
    assert!(
        answer(app, &fixture.dave, SECRET, delete)
            .await
            .0
            .is_success()
    );
    super::delete_project(state, SECRET).await;
    create_project(app, SECRET).await;
}

#[tokio::test]
async fn a_new_project_gets_its_owner_whatever_rows_there_are() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let alice = user_with_token(&state, "alice", false).await;

    // A lost deletion left a row at the path.
    create_project(&app, "alice/old").await;
    let mut old = project_row(&state, "alice/old").await;
    old.path = Set("alice/new".into());
    let old = old.update(&state.db).await.unwrap();
    let request = || pb::CreateProjectRequest {
        object_format: Some(git_format()),
        ..Default::default()
    };
    let path = ProjectPath::parse("alice/new").unwrap();
    projects::create(&state, &path, request(), &alice.id)
        .await
        .unwrap();
    let row = projects::find_by_path(&state.db, "alice/new")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(row.id, old.id);
    assert_eq!(row.owner_id.as_ref(), Some(&alice.id));
    assert_eq!(row.visibility, ProjectVisibility::Members);

    // Another process that starts between the two writes adds the row first.
    let path = ProjectPath::parse("alice/raced").unwrap();
    let stored = state
        .registry
        .create(&path, request(), async |_| Ok(()), async |_| ());
    let project = stored.await.unwrap();
    projects::reconcile(&state).await.unwrap();
    let mut row = projects::from_info(&project.info(), 0).unwrap();
    row.owner_id = Some(alice.id.clone());
    row.visibility = ProjectVisibility::Members;
    projects::insert(&state, row).await.unwrap();
    let row = projects::find_by_path(&state.db, "alice/raced")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.owner_id.as_ref(), Some(&alice.id));
    assert_eq!(row.visibility, ProjectVisibility::Members);
    assert!(can_view(&app, &alice, "alice/raced").await);

    // Without its row, a project isn't created at all, and its path stays free.
    let lock =
        "CREATE TRIGGER no_rows BEFORE INSERT ON projects BEGIN SELECT RAISE(ABORT, 'no'); END";
    state.db.execute_unprepared(lock).await.unwrap();
    let path = ProjectPath::parse("alice/failed").unwrap();
    assert!(
        projects::create(&state, &path, request(), &alice.id)
            .await
            .is_err()
    );
    state
        .db
        .execute_unprepared("DROP TRIGGER no_rows")
        .await
        .unwrap();
    projects::create(&state, &path, request(), &alice.id)
        .await
        .unwrap();
}

/// leah signed in, without the server admin role that her first sign-in gave her.
pub(super) async fn signed_in_member(
    store: &TestStore,
) -> (AppState, user::Model, std::sync::Arc<treat::RequestContext>) {
    let (state, leah, context) = signed_in_leah(store).await;
    let leah = user::ActiveModel {
        id: Unchanged(leah.id),
        is_admin: Set(false),
        ..Default::default()
    }
    .update(&state.db)
    .await
    .unwrap();
    (state, leah, context)
}

#[tokio::test]
async fn rpcs_hide_a_private_project() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_member(&store).await;
    let app = super::router(state.clone());
    create_project(&app, SECRET).await;
    // Something for the palette to find.
    let row = projects::find_by_path(&state.db, SECRET)
        .await
        .unwrap()
        .unwrap();
    insert_issue(&state, &row.id, &leah.id, "The secret plan").await;
    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    let path = || SECRET.to_owned();
    let main = || "main".to_owned();

    for private in [true, false] {
        let visibility = if private {
            ProjectVisibility::Private
        } else {
            ProjectVisibility::Members
        };
        set_visibility(&state, SECRET, visibility).await;
        // Each fails with `project_not_found` exactly when the project is private. The closure
        // keeps the future of each call out of the stack frame of this test, which holds only so
        // many of them.
        macro_rules! check {
            ($($module:ident::$rpc:ident($($arg:expr),*);)*) => {$(
                let call = |viewer| Box::pin($module::$rpc(&state, viewer, $($arg),*));
                let result = call(guard(&context, &state).await).await;
                let code = result.err().map(|err| err.code);
                assert_eq!(code == Some("project_not_found"), private, "{}: {code:?}", stringify!($rpc));
            )*};
        }
        check! {
            reads::project_refs(path());
            reads::resolve_revision(path(), main());
            reads::project_log(path(), None, None, None);
            reads::file_log(path(), None, String::new(), None, None);
            reads::file_symbols(path(), main(), "a.rs".into());
            reads::commit_detail(path(), ID.into());
            reads::browse_files(path(), None, String::new());
            reads::project_readme(path());
            reads::revision_diff(path(), main());
            reads::compare_revisions(path(), main(), main());
            reads::commit_conflicts(path(), main());
            reads::conflict_file(path(), main(), "a.txt".into());
            reads::flake_info(path(), None);
            compare::compare_changes(path(), main(), main());
            ci::proposal_check(path(), 1, ID.into());
            ci::proposal_check_report(path(), 1, ID.into(), String::new());
            ci_automation::flake_evaluation(path(), ID.into());
            ci_automation::evaluate_flake(path(), ID.into());
            nix_eval::inspect_flake_attr(path(), None, "packages".into());
            live::project_live_stamp(path());
            issues::issue_detail(path(), 1, None);
            issues::related_issues(path(), "Something broke".into());
            releases::project_releases(path(), String::new(), 0);
            releases::latest_release(path());
            releases::project_release(path(), "v1".into());
            releases::release_builds(path(), main());
            releases::release_wiki_bookmarks(path());
            releases::preview_release_wiki(path(), "v1".into(), WikiVersion::default());
            wiki::wiki_page(path(), None, String::new());
            wiki::wiki_links(path(), ID.into(), "README.md".into(), Vec::new());
            wiki_edit::wiki_editor(path(), None, String::new());
            wiki_edit::wiki_source(path(), "main".into(), None, "README.md".into());
            wiki_search::search_wiki(path(), "latest".into(), "plan".into(), 5);
            settings_wiki::wiki_settings(path());
            releases::delete_release_draft(path(), "v1".into());
            rpc::project_proposals(path(), None, None, None, None, None, None, false, None, None);
            rpc::proposal_index(path(), None);
            rpc::locate_proposal(path(), 1);
            rpc::proposal_preview(path(), main(), None);
            rpc::proposal_detail(path(), 1);
            rpc::proposal_links(path(), 1);
            rpc::plan_merge_set(path(), 1);
            rpc::merge_set(path(), 1, Vec::new());
            rpc::proposal_reviews(path(), 1);
            rpc::proposal_review_progress(path(), 1);
            rpc::proposal_timeline(path(), 1, None);
            rpc::proposal_evolution(path(), 1);
            rpc::proposal_interdiff(path(), 1, None, None, false);
            rpc::proposal_threads(path(), 1, None);
            rpc::proposal_range_threads(path(), 1, ID.into(), ID.into());
        }
        let query = IssueQuery {
            state: IssueState::Open,
            search: String::new(),
            labels: Vec::new(),
            author: String::new(),
            sort: IssueSort::Newest,
            offset: 0,
        };
        let vote = IssueVoteForm {
            path: path(),
            number: 1,
            voted: true,
        };
        let vote = ValidatedForm::validate(vote, &state, &context)
            .await
            .unwrap();
        check! {
            issues::project_issues(path(), query);
            issues::vote_on_issue(vote);
        }
        let bogus = || "none".to_owned();
        let options = || MergeOptions {
            head_commit_id: ID.into(),
            groups: 1,
            strategy: ProposalMergeStrategy::Rebase,
            delete_bookmark: false,
            close_issues: false,
        };
        let draft = ThreadDraft {
            change_id: bogus(),
            commit_id: ID.into(),
            file_path: "a.txt".into(),
            side: DiffSide::New,
            line: 1,
            body: "Hello".into(),
            pending: false,
        };
        let page = PageEdit {
            path: path(),
            bookmark: main(),
            file: "README.md".into(),
            commit_id: ID.into(),
            text: "Hello".into(),
            message: String::new(),
            key: bogus(),
        };
        check! {
            rpc::set_proposal_state(path(), 1, ProposalState::Closed);
            rpc::set_proposal_group_draft(path(), 1, bogus(), true);
            rpc::preview_merge(path(), 1, options());
            rpc::merge_proposal(path(), 1, options());
            rpc::add_proposal_cut(path(), 1, bogus());
            rpc::move_proposal_cut(path(), 1, bogus(), bogus());
            rpc::remove_proposal_cut(path(), 1, bogus());
            rpc::add_proposal_link(path(), 1, "#2".into(), ProposalLinkKind::Related);
            rpc::remove_proposal_link(path(), 1, "#2".into());
            rpc::remove_hidden_proposal_links(path(), 1, ProposalLinkKind::Related);
            rpc::set_proposal_file_viewed(path(), 1, "a.txt".into(), true);
            rpc::set_proposal_change_reviewed(path(), 1, bogus(), true);
            rpc::create_proposal_thread(path(), 1, draft);
            rpc::delete_proposal_thread_comment(path(), 1, bogus(), bogus());
            rpc::resolve_proposal_thread(path(), 1, bogus(), true);
            wiki_edit::save_wiki_page(page, SaveTo::Commit);
        }
        // The same for forms, whose errors keep only the message.
        let hidden = ApiError::project_not_found(SECRET).message;
        macro_rules! check_forms {
            ($($module:ident::$rpc:ident($form:expr);)*) => {$(
                let form = ValidatedForm::validate($form, &state, &context).await.unwrap();
                let call = |viewer| Box::pin($module::$rpc(&state, viewer, form));
                let result = call(guard(&context, &state).await).await;
                let refused = format!("{result:?}").contains(&hidden);
                assert_eq!(refused, private, "{}: {result:?}", stringify!($rpc));
            )*};
        }
        check_forms! {
            issues::create_issue(CreateIssueForm {
                path: path(),
                template: String::new(),
                title: "A secret plan".into(),
                body: String::new(),
                answers: Vec::new(),
            });
            releases::save_release(ReleaseForm {
                path: path(),
                draft: None,
                tag: "v1".into(),
                revision: main(),
                title: "One".into(),
                notes: String::new(),
                packages: Vec::new(),
                wiki: WikiVersion::default(),
                publish: false,
            });
            releases::save_release_wiki(ReleaseWikiForm {
                path: path(),
                tag: "v1".into(),
                wiki: WikiVersion::default(),
            });
            wiki::set_up_wiki(SetUpWikiForm { path: path() });
            settings_wiki::save_wiki_settings(SaveWikiSettings {
                path: path(),
                project_id: bogus(),
                opened: String::new(),
                description: String::new(),
                default_bookmark: main(),
            });
            rpc::create_proposal(NewProposalForm {
                path: path(),
                bookmark: "feature".into(),
                to_bookmark: main(),
                title: "Feature".into(),
                body: String::new(),
                draft: false,
                cuts: Vec::new(),
                closes: Vec::new(),
            });
            rpc::edit_proposal(EditProposalForm {
                path: path(),
                number: 1,
                title: "Feature".into(),
                body: String::new(),
                closes: Vec::new(),
                opened_title: "Feature".into(),
                opened_body: String::new(),
                opened_closes: Vec::new(),
            });
            rpc::submit_proposal_review(ProposalReviewForm {
                path: path(),
                number: 1,
                review_state: ProposalReviewState::Commented,
                body: "Hello".into(),
                group_id: String::new(),
                commit_ids: Vec::new(),
                head_commit_id: ID.into(),
            });
            rpc::comment_on_proposal(ProposalCommentForm {
                path: path(),
                number: 1,
                body: "Hello".into(),
            });
            rpc::reply_proposal_thread(ThreadReplyForm {
                path: path(),
                number: 1,
                thread_id: bogus(),
                body: "Hello".into(),
            });
            rpc::edit_proposal_thread_comment(ThreadCommentEditForm {
                path: path(),
                number: 1,
                thread_id: bogus(),
                comment_id: bogus(),
                body: "Hello".into(),
            });
        }

        let header = project_header(&state, guard(&context, &state).await, path())
            .await
            .unwrap();
        assert_eq!(header.is_none(), private);
        let palette = work_item_search::project_palette_matches(
            &state,
            viewer().await,
            path(),
            "secret".into(),
        );
        assert_eq!(palette.await.unwrap().is_empty(), private);
    }
}

/// The calls of the CI, the Nix pages, the settings, and issues: each answers for a private project
/// exactly as for a missing one, and otherwise for one that everyone may read.
#[tokio::test]
async fn every_other_rpc_hides_a_private_project() {
    let store = TestStore::new().await;
    let (state, _, context) = signed_in_member(&store).await;
    let app = super::router(state.clone());
    for path in [SECRET, "alice/other"] {
        create_project(&app, path).await;
    }
    let none = || "none".to_owned();
    let id = || ID.to_owned();

    // Only maintainers learn from these that a project exists, whoever may read it.
    let quiet = ["set_pin_updates_manual_only", "change_project_deletion"];
    let mut wrong = Vec::new();
    for private in [true, false] {
        let visibility = if private {
            ProjectVisibility::Private
        } else {
            ProjectVisibility::Members
        };
        set_visibility(&state, SECRET, visibility).await;
        // `$path` is the name of the path in the arguments.
        macro_rules! check {
            (|$path:ident| $($module:ident::$rpc:ident($($arg:expr),*);)*) => {$({
                let answer = async |path: &str| {
                    let $path = || path.to_owned();
                    let viewer = guard(&context, &state).await;
                    let result = Box::pin($module::$rpc(&state, viewer, $($arg),*)).await;
                    format!("{:?}", result.map(drop)).replace(path, "{}")
                };
                let (secret, missing) = (answer(SECRET).await, answer(MISSING).await);
                if (secret == missing) != (private || quiet.contains(&stringify!($rpc))) {
                        wrong.push(format!("private {private}: {}: {secret}", stringify!($rpc)));
                    }
            })*};
        }
        check! { |path|
            ci::proposal_check_graph(path(), 1, id(), none());
            ci_automation::closure_diff(path(), id(), id(), none(), none());
            ci_automation::closure_snapshot(path(), id(), none(), none());
            ci_automation::proposal_nix_impact(path(), id());
            ci_automation::flake_history(path(), None);
            ci_automation::binary_cache_gc_preview(path(), 10);
            ci_automation::run_binary_cache_gc(path(), 10, 0);
            ci_automation::project_dev_shell_cache_setting(path());
            ci_automation::set_project_dev_shell_cache(path(), true);
            ci_bisect::start_bisect(path(), StartBisectRequest {
                good_rev: id(),
                bad_rev: id(),
                predicate_kind: BisectPredicateKind::Check,
                predicate_value: none(),
                max_steps: None,
                system: None,
            });
            ci_bisect::project_bisect_runs(path());
            ci_bisect::get_bisect_run(path(), 1);
            ci_bisect::cancel_bisect_run(path(), 1);
            ci_cve::trunk_cve_report(path());
            ci_debug::job_debug_info(path(), 1);
            ci_debug::mint_job_debug_token(path(), 1, None, None, None);
            ci_debug::revoke_job_debug_token(path(), 1, none());
            ci_effects::project_effects(path(), None, None, None);
            ci_effects::commit_effects(path(), vec![id()]);
            ci_effects::project_effect_run(path(), 1);
            ci_effects::retry_project_effect(path(), 1);
            ci_effects::rollback_project_effect(path(), 1);
            ci_effects::deploy_project_host(path(), none());
            ci_repro::project_reproducibility(path());
            ci_repro::update_reproducibility_schedule(path(), UpdateReproducibilityConfig {
                enabled: true,
                outputs_selector: none(),
                hour_utc: 1,
                day_of_week: None,
            });
            ci_runners::project_ci_runners(path());
            ci_runners::create_project_ci_runner(path(), none(), Vec::new(), Vec::new(), 1);
            ci_runners::toggle_project_ci_runner(path(), none(), true);
            ci_runners::delete_project_ci_runner(path(), none());
            ci_schedules::project_ci_schedules(path());
            ci_schedules::set_ci_schedule_enabled(path(), 1, true);
            ci_scratch::project_scratch_runs(path(), None);
            ci_scratch::start_scratch_run(path(), id(), none(), false, None);
            ci_scratch::rerun_scratch(path(), 1, RerunScratchRequest { edits: Vec::new(), run_effects: None });
            ci_scratch::delete_scratch_run(path(), 1);
            ci_scratch::scratch_run_workbench(path(), 1);
            ci_scratch::read_scratch_file(path(), 1, none());
            ci_scratch::promote_scratch_to_proposal(path(), 1, none(), none());
            fetch_hosts::project_fetch_hosts(path());
            fetch_hosts::upsert_project_fetch_host(path(), UpsertProjectFetchHost {
                host: none(),
                allow_private: None,
            });
            fetch_hosts::delete_project_fetch_host(path(), none());
            fetch_hosts::project_input_grants(path());
            fetch_hosts::grant_project_input(path(), none());
            fetch_hosts::revoke_project_input(path(), none());
            lock_update::lock_update_status(path());
            lock_update::save_lock_update_schedule(SaveLockUpdateSchedule {
                path: path(),
                enabled: true,
                cadence: LockUpdateCadence::Weekly,
                target: LockUpdateTarget::Auto,
                filter_inputs: String::new(),
                auto_merge: false,
            });
            lock_update::trigger_lock_update(path(), None, None);
            nix_ecosystem::project_dependents(path());
            nix_ecosystem::open_follows_cleanup_proposal(path());
            nix_ecosystem::run_downstream_dry_run(path(), "alice/other".into(), None);
            nix_ecosystem::run_downstream_dry_run("alice/other".into(), path(), None);
            nix_nixos_diff::project_nixos_fleet(path());
            nix_options::nix_module_options(path(), id());
            pins::proposal_pins(path(), 1);
            pins::update_proposal_pin(path(), 1, none());
            scip_index::scip_search_symbols(path(), none(), None);
            scip_index::scip_file_occurrences(path(), id(), none());
            scip_index::scip_symbol(path(), id(), none(), none());
            scip_index::scip_references(path(), id(), none(), none());
            scip_index::scip_project_status(path());
            scip_index::upsert_scip_package_override(path(), none(), none(), "alice/other".into());
            secrets::project_secrets(path());
            secrets::upsert_project_secret(path(), UpsertProjectSecret {
                name: "TOKEN".into(),
                kind: ProjectSecretKind::File,
                header_name: None,
                allowed_hosts: Vec::new(),
                availability: None,
                value: none(),
                dry_run_value: None,
            });
            secrets::delete_project_secret(path(), none());
            secrets::project_secret_audit(path(), None);
            settings::set_pin_updates_manual_only(path(), true);
            ssh_ca::project_ssh_ca(path());
            ssh_ca::rotate_project_ssh_ca(path(), None);
            ssh_ca::revoke_project_ssh_ca(path(), none());
            ssh_ca::project_deploy_settings(path());
            ssh_ca::update_project_deploy_settings(path(), UpdateProjectDeploySettings {
                opened: ProjectDeploySettingsView {
                    deploy_bookmarks: Vec::new(),
                    ssh_principals: Vec::new(),
                    known_hosts: String::new(),
                    allowed_deploy_hosts: Vec::new(),
                    effect_timeout_secs: 600,
                    dry_run_ssh_enabled: false,
                    dry_run_ssh_principals: Vec::new(),
                    can_allow_private: false,
                },
                deploy_bookmarks: Vec::new(),
                ssh_principals: Vec::new(),
                known_hosts: String::new(),
                allowed_deploy_hosts: Vec::new(),
                effect_timeout_secs: 600,
                dry_run_ssh_enabled: false,
                dry_run_ssh_principals: Vec::new(),
                accept_unreviewed: false,
            });
        }
        macro_rules! check_forms {
            (|$path:ident| $($module:ident::$rpc:ident($form:expr);)*) => {$({
                let answer = async |path: &str| {
                    let $path = || path.to_owned();
                    let form = ValidatedForm::validate($form, &state, &context).await.unwrap();
                    let viewer = guard(&context, &state).await;
                    let result = Box::pin($module::$rpc(&state, viewer, form)).await;
                    format!("{:?}", result.map(drop)).replace(path, "{}")
                };
                let (secret, missing) = (answer(SECRET).await, answer(MISSING).await);
                if (secret == missing) != (private || quiet.contains(&stringify!($rpc))) {
                        wrong.push(format!("private {private}: {}: {secret}", stringify!($rpc)));
                    }
            })*};
        }
        check_forms! { |path|
            collaborators::invite_collaborator(InviteCollaboratorForm {
                path: path(),
                project_id: none(),
                username: "bob".into(),
                role: ProjectRole::Contributor,
            });
            collaborators::change_collaborator_role(CollaboratorRoleForm {
                path: path(),
                project_id: none(),
                collaborator_id: ProjectCollaboratorId::new(),
                role: ProjectRole::Admin,
            });
            collaborators::remove_collaborator(RemoveCollaboratorForm {
                path: path(),
                project_id: none(),
                collaborator_id: ProjectCollaboratorId::new(),
            });
            collaborators::leave_project(LeaveProjectForm { path: path(), project_id: none() });
            issues::comment_on_issue(IssueCommentForm { path: path(), number: 1, body: none() });
            issues::change_issue_state(IssueStateForm { path: path(), number: 1, closed: true });
            issues::edit_issue(EditIssueForm {
                path: path(),
                number: 1,
                title: none(),
                body: none(),
            });
            issues::delete_issue(DeleteIssueForm { path: path(), number: 1 });
            issues::update_issue_detail(IssueDetailForm {
                path: path(),
                number: 1,
                kind: IssueChange::Label,
                target: none(),
                enabled: true,
            });
            settings::change_project_deletion(ProjectDeletionForm {
                path: path(),
                project_id: none(),
                confirmation: path(),
                cancel: false,
            });
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

pub(super) async fn insert_issue(
    state: &AppState,
    project: &ProjectId,
    by: &UserId,
    name: &str,
) -> IssueId {
    let now = chrono::Utc::now();
    let issues = work_item::Entity::find()
        .filter(work_item::Column::ProjectId.eq(project.clone()))
        .filter(work_item::Column::Kind.eq(WorkItemKind::Issue));
    let number = 50 + issues.all(&state.db).await.unwrap().len() as i32;
    let item = work_item::ActiveModel {
        id: Set(WorkItemId::new()),
        project_id: Set(project.clone()),
        scoped_id: Set(number),
        kind: Set(WorkItemKind::Issue),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    let issue = issue::ActiveModel {
        id: Set(IssueId::new()),
        work_item_id: Set(item.id),
        author_id: Set(by.clone()),
        name: Set(name.into()),
        state: Set(IssueState::Open),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    issue.insert(&state.db).await.unwrap().id
}

#[tokio::test]
async fn lists_leave_out_private_projects() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_member(&store).await;
    let app = super::router(state.clone());
    let author = user_with_token(&state, &leah.username, false).await;
    let alice = user_with_token(&state, "alice", false).await;
    for path in ["alice/open", SECRET] {
        create_project(&app, path).await;
        set_owner(&state, path, &alice).await;
        let mut objects = Objects::new();
        let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
        let mine = objects.commit_files(2, &[&trunk], "mine", &[("a.txt", "b\n")]);
        let other = objects.commit_files(3, &[&trunk], "other", &[("a.txt", "c\n")]);
        let refs = [("main", &trunk), ("mine", &mine), ("other", &other)];
        let refs = refs.map(|(name, id)| update(name, None, Some(id)));
        push_pack(&app, path, objects.finish(), refs.to_vec()).await;
        for (by, bookmark) in [(&author, "mine"), (&alice, "other")] {
            let body = json!({ "title": bookmark, "source": { "bookmark": bookmark } });
            let reply = rest(&app, by, "POST", path, "proposals", &[], Some(body)).await;
            assert_eq!(reply.status, StatusCode::CREATED, "{:?}", reply.body);
        }
        let head = hex::encode(&other);
        let review = json!({ "state": "approved", "head_commit_id": head });
        let reply = rest(
            &app,
            &author,
            "POST",
            path,
            "proposals/2/reviews",
            &[],
            Some(review),
        )
        .await;
        assert!(reply.status.is_success(), "{:?}", reply.body);

        let project = projects::find_by_path(&state.db, path)
            .await
            .unwrap()
            .unwrap();
        let issue = insert_issue(&state, &project.id, &leah.id, "Broken").await;
        issue_assignee::ActiveModel {
            issue_id: Set(issue),
            user_id: Set(leah.id.clone()),
            assigned_by: Set(None),
            created_at: Set(chrono::Utc::now()),
        }
        .insert(&state.db)
        .await
        .unwrap();
    }

    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    for (visibility, count) in [
        (ProjectVisibility::Members, 2),
        (ProjectVisibility::Private, 1),
    ] {
        set_visibility(&state, SECRET, visibility).await;
        let expected = ["alice/open", SECRET];
        let expected = &expected[..count];
        let total = count as u64;

        let home = all_projects(&state, super::guard(&context, &state).await)
            .await
            .unwrap();
        assert_eq!(sorted(home.iter().map(|row| &row.path)), expected);

        let shell = shell_viewer(&state, viewer().await).await.unwrap();
        assert_eq!(
            (shell.open_proposals, shell.assigned_issues),
            (2 * total, total)
        );

        let query = AssignedIssueQuery {
            state: IssueState::Open,
            project: String::new(),
            sort: AssignedSort::Newest,
            offset: 0,
        };
        let assigned = assigned_issues(&state, viewer().await, query)
            .await
            .unwrap();
        assert_eq!(sorted(&assigned.projects), expected);
        assert_eq!(
            sorted(assigned.issues.iter().map(|row| &row.path)),
            expected
        );
        assert_eq!(assigned.open, count as i64);

        let mine = personal_proposals(&state, viewer().await, ProposalWorklistTab::Mine, 0);
        let mine = mine.await.unwrap();
        assert_eq!(
            (mine.counts.mine, mine.counts.reviewing),
            (count as i64, count as i64)
        );
        assert_eq!(sorted(mine.rows.iter().map(|row| &row.path)), expected);
        assert_eq!(
            sorted(mine.reviewing_preview.iter().map(|row| &row.path)),
            expected
        );

        // alice's profile, as leah sees it, and leah's own.
        let profile = async |name: &str, section| {
            let profile = user_profile(&state, viewer().await, name.to_owned(), section);
            profile.await.unwrap().unwrap()
        };
        let owned = profile("alice", ProfileSection::Projects).await;
        assert_eq!((owned.project_count, owned.proposal_count), (total, total));
        assert_eq!(sorted(owned.projects.iter().map(|row| &row.path)), expected);
        let authored = profile(&leah.username, ProfileSection::Proposals).await;
        assert_eq!(
            sorted(authored.proposals.iter().map(|row| &row.path)),
            expected
        );
        // An issue, a proposal, and an approval in each project.
        let activity = profile(&leah.username, ProfileSection::Activity)
            .await
            .activity;
        assert_eq!(activity.len(), 3 * count);
        assert_eq!(activity.iter().any(|row| row.path == SECRET), count == 2);
    }
}

fn sorted<'a>(paths: impl IntoIterator<Item = &'a String>) -> Vec<&'a str> {
    let mut paths: Vec<_> = paths.into_iter().map(String::as_str).collect();
    paths.sort_unstable();
    paths
}

#[tokio::test]
async fn the_protocol_list_skips_private_projects_without_naming_them() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let bob = user_with_token(&state, "bob", false).await;
    for (path, visibility) in [
        ("alice/a", ProjectVisibility::Private),
        ("alice/b", ProjectVisibility::Members),
        ("alice/c", ProjectVisibility::Private),
        ("alice/d", ProjectVisibility::Public),
        ("alice/e", ProjectVisibility::Private),
    ] {
        create_project(&app, path).await;
        set_visibility(&state, path, visibility).await;
    }
    for (query, listed, next_after) in [
        ("", "alice/b alice/d", ""),
        ("limit=1", "alice/b", "alice/b"),
        ("limit=1&after=alice/b", "alice/d", ""),
        ("limit=1&after=alice/d", "", ""),
        ("limit=2", "alice/b alice/d", ""),
        ("prefix=alice/a", "", ""),
    ] {
        let uri = format!("/api/shelter/v1/projects?{query}");
        let reply = send_as(&app, "GET", &uri, Some(&bob.bearer()), Vec::new()).await;
        let list = pb::ProjectList::decode(reply.body).unwrap();
        let paths: Vec<_> = list.projects.into_iter().map(|info| info.path).collect();
        let page = (paths.join(" "), list.next_after);
        assert_eq!(page, (listed.to_owned(), next_after.to_owned()), "{query}");
    }
}

pub(super) async fn can_view(app: &Router, caller: &TestUser, path: &str) -> bool {
    let uri = format!("{}/view", project_uri(path));
    let reply = send_as(app, "GET", &uri, Some(&caller.bearer()), Vec::new()).await;
    reply.status == StatusCode::OK
}

#[tokio::test]
async fn a_subproject_follows_its_parent() {
    let fixture = ProjectFixture::new(SECRET).await;
    let (state, app) = (&fixture.state, &fixture.app);
    create_wiki(state, SECRET).await;
    let wiki = "alice/secret+wiki";
    fixture
        .collaborate(&fixture.carol, ProjectRole::Contributor, false)
        .await;

    set_visibility(state, wiki, ProjectVisibility::Private).await;
    assert!(can_view(app, &fixture.bob, wiki).await);

    set_visibility(state, SECRET, ProjectVisibility::Private).await;
    set_visibility(state, wiki, ProjectVisibility::Public).await;
    assert!(!can_view(app, &fixture.bob, wiki).await);
    assert!(can_view(app, &fixture.carol, wiki).await);
    assert!(can_view(app, &fixture.alice, wiki).await);
}

#[tokio::test]
async fn an_upgrade_keeps_projects_open_and_a_rebuilt_row_is_private() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, SECRET).await;
    let bob = user_with_token(&state, "bob", false).await;
    let dave = user_with_token(&state, "dave", true).await;

    // A database from before the column.
    state
        .db
        .execute_unprepared("ALTER TABLE projects DROP COLUMN visibility")
        .await
        .unwrap();
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let row = projects::find_by_path(&state.db, SECRET)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.visibility, ProjectVisibility::Members);
    assert!(can_view(&app, &bob, SECRET).await);

    // A restart keeps the setting; a lost row comes back private.
    set_visibility(&state, SECRET, ProjectVisibility::Public).await;
    let state = store.state(Limits::default()).await;
    let row = projects::find_by_path(&state.db, SECRET)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.visibility, ProjectVisibility::Public);
    project::Entity::delete_by_id(row.id)
        .exec(&state.db)
        .await
        .unwrap();
    let app = super::router(store.state(Limits::default()).await);
    assert!(!can_view(&app, &bob, SECRET).await);
    assert!(can_view(&app, &dave, SECRET).await);
}

#[tokio::test]
async fn the_settings_form_renames_a_project_for_its_owner_only() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_member(&store).await;
    let app = super::router(state.clone());
    for path in ["leah/tool", "leah/taken"] {
        create_project(&app, path).await;
    }
    create_wiki(&state, "leah/tool").await;
    let id = projects::find_by_path(&state.db, "leah/tool")
        .await
        .unwrap()
        .unwrap()
        .id;
    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    // A successful rename redirects, which is an error value too.
    let rename = async |name: &str| {
        let form = RenameProjectForm {
            path: "leah/tool".into(),
            project_id: id.to_string(),
            name: name.into(),
        };
        let form = ValidatedForm::validate(form, &state, &context)
            .await
            .unwrap();
        let result = settings::rename_project(&state, viewer().await, form).await;
        format!("{:?}", result.unwrap_err())
    };
    let can_rename = async |path: &str| {
        let danger = settings::danger_settings(&state, viewer().await, path.into()).await;
        danger.unwrap().unwrap().can_rename
    };

    ProjectCollaborator::insert(project_collaborator::ActiveModel {
        id: Set(ProjectCollaboratorId::new()),
        project_id: Set(id.clone()),
        user_id: Set(leah.id.clone()),
        role: Set(ProjectRole::Admin),
        pending_invite: Set(false),
        created_at: Set(chrono::Utc::now()),
    })
    .exec(&state.db)
    .await
    .unwrap();
    assert!(!can_rename("leah/tool").await);
    let refused = rename("renamed").await;
    assert!(refused.contains("Only the project's owner"), "{refused}");

    let mut row = project_row(&state, "leah/tool").await;
    row.owner_id = Set(Some(leah.id.clone()));
    row.update(&state.db).await.unwrap();
    assert!(can_rename("leah/tool").await);
    assert!(!can_rename("leah/tool+wiki").await);
    for (name, code) in [
        ("taken", "project_exists"),
        ("a/b", "bad_name"),
        ("x+wiki", "bad_name"),
    ] {
        let refused = rename(name).await;
        assert!(refused.contains(code), "{name}: {refused}");
    }
    let renamed = rename(" renamed ").await;
    assert!(renamed.contains("/leah/renamed/settings"), "{renamed}");
    for (path, exists) in [
        ("leah/tool", false),
        ("leah/tool+wiki", false),
        ("leah/renamed", true),
        ("leah/renamed+wiki", true),
    ] {
        let row = projects::find_by_path(&state.db, path).await.unwrap();
        assert_eq!(row.is_some(), exists, "{path}");
    }
}

#[tokio::test]
async fn project_admins_change_the_visibility_in_the_settings() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_member(&store).await;
    let app = super::router(state.clone());
    let bob = user_with_token(&state, "bob", false).await;
    let path = "alice/tool";
    create_project(&app, path).await;
    create_wiki(&state, path).await;
    let id = projects::find_by_path(&state.db, path)
        .await
        .unwrap()
        .unwrap()
        .id;
    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    // A change redirects, which is an error value too.
    let change = async |path: &str, visibility| {
        let id = projects::find_by_path(&state.db, path)
            .await
            .unwrap()
            .unwrap()
            .id;
        let form = ProjectVisibilityForm {
            path: path.into(),
            project_id: id.to_string(),
            visibility,
        };
        let form = ValidatedForm::validate(form, &state, &context)
            .await
            .unwrap();
        let result = settings::change_project_visibility(&state, viewer().await, form).await;
        format!("{:?}", result.unwrap_err())
    };
    let settings = async |path: &str| {
        settings::danger_settings(&state, viewer().await, path.into())
            .await
            .unwrap()
    };
    let collaborate = async |role| {
        ProjectCollaborator::delete_many()
            .exec(&state.db)
            .await
            .unwrap();
        ProjectCollaborator::insert(project_collaborator::ActiveModel {
            id: Set(ProjectCollaboratorId::new()),
            project_id: Set(id.clone()),
            user_id: Set(leah.id.clone()),
            role: Set(role),
            pending_invite: Set(false),
            created_at: Set(chrono::Utc::now()),
        })
        .exec(&state.db)
        .await
        .unwrap();
    };

    collaborate(ProjectRole::Maintainer).await;
    assert!(!settings(path).await.unwrap().can_change_visibility);
    let refused = change(path, ProjectVisibility::Private).await;
    assert!(refused.contains("Only project admins"), "{refused}");
    assert!(can_view(&app, &bob, path).await);

    collaborate(ProjectRole::Admin).await;
    assert!(settings(path).await.unwrap().can_change_visibility);
    let wiki = "alice/tool+wiki";
    assert!(!settings(wiki).await.unwrap().can_change_visibility);
    let refused = change(wiki, ProjectVisibility::Private).await;
    assert!(refused.contains("same people as alice/tool"), "{refused}");

    for (visibility, readable) in [
        (ProjectVisibility::Private, false),
        (ProjectVisibility::Public, true),
        (ProjectVisibility::Members, true),
    ] {
        let before = state.live.stamp(path);
        let changed = change(path, visibility).await;
        assert!(
            changed.contains("/alice/tool/settings#danger-zone"),
            "{changed}"
        );
        assert_eq!(settings(path).await.unwrap().visibility, visibility);
        assert!(state.live.stamp(path) > before);
        for path in [path, wiki] {
            assert_eq!(can_view(&app, &bob, path).await, readable, "{path}");
            // Without an account, only a public project can be read.
            let uri = format!("/api/v1/projects/{path}/refs");
            let reply = super::send_as(&app, "GET", &uri, None, "").await;
            let open = visibility == ProjectVisibility::Public;
            assert_eq!(
                reply.status == StatusCode::OK,
                open,
                "{path} {visibility:?}"
            );
        }
    }
}

async fn project_path_of(state: &AppState, project: &ProjectId) -> String {
    let row = project::Entity::find_by_id(project.clone())
        .one(&state.db)
        .await
        .unwrap();
    row.unwrap().path
}

#[tokio::test]
async fn an_open_check_stream_ends_when_its_reader_loses_access() {
    use futures::StreamExt as _;

    let fixture = ProjectFixture::new(SECRET).await;
    let (state, app) = (&fixture.state, &fixture.app);
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let head = objects.commit_files(2, &[&trunk], "p", &[("a.txt", "b\n")]);
    let refs = [("main", &trunk), ("p", &head)].map(|(name, id)| update(name, None, Some(id)));
    fixture.push(objects, refs.to_vec()).await;
    let body = json!({ "title": "P", "source": { "bookmark": "p" } });
    let reply = rest(
        app,
        &fixture.alice,
        "POST",
        SECRET,
        "proposals",
        &[],
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{:?}", reply.body);
    let commit = hex::encode(&head);
    let project = rows::project_id(&*fixture.project().await);
    let run = async |status: &str| {
        let sql = format!(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, proposal_id, commit_id, status, log)
             SELECT '{project}', 'proposal', 'check', id, '{commit}', '{status}', 'the log'
             FROM proposals WHERE true
             ON CONFLICT DO UPDATE SET status = excluded.status"
        );
        state.db.execute_unprepared(&sql).await.unwrap();
    };

    for (visibility, ends) in [
        (ProjectVisibility::Members, false),
        (ProjectVisibility::Private, true),
    ] {
        set_visibility(state, SECRET, ProjectVisibility::Members).await;
        run("running").await;
        let events = ci::follow(state, &fixture.bob.user.id, &project, 1, &commit)
            .await
            .unwrap();
        let mut events = std::pin::pin!(events);
        assert!(events.next().await.is_some());
        set_visibility(state, SECRET, visibility).await;
        run("passed").await;
        assert_eq!(events.next().await.is_none(), ends, "{visibility:?}");
    }

    // The access that counts is that to the project of the check, not to one that took its path.
    for (path, visibility, ends) in [
        ("alice/moved", ProjectVisibility::Members, false),
        ("alice/hidden", ProjectVisibility::Private, true),
    ] {
        let from = project_path_of(state, &project).await;
        set_visibility(state, &from, ProjectVisibility::Members).await;
        run("running").await;
        let events = ci::follow(state, &fixture.bob.user.id, &project, 1, &commit)
            .await
            .unwrap();
        let mut events = std::pin::pin!(events);
        assert!(events.next().await.is_some());
        set_visibility(state, &from, visibility).await;
        let request = pb::UpdateProjectRequest {
            path: Some(path.into()),
            ..Default::default()
        };
        let key = ProjectPath::parse(&from).unwrap();
        projects::update(state, &key, Ok(None), request)
            .await
            .unwrap();
        create_project(app, &from).await;
        set_visibility(state, &from, ProjectVisibility::Members).await;
        run("passed").await;
        assert_eq!(events.next().await.is_none(), ends, "{path}");
    }
}
