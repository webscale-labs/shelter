//! Editing, moving and deleting projects (`PATCH` and `DELETE /api/shelter/v1/projects/{path}`).

use bytes::Bytes;
use prost::Message as _;
use shelter_proto::pb;
use treat::axum::Router;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::objects::git_commit;
use super::subprojects::create_wiki;
use super::{
    TestStore, TestUser, call, call_err, commit_count, create_project, delete_project, get,
    parse_fetch, project_uri, push_pack, push_request, send_as, storage_id, update,
    user_with_token, view,
};
use crate::server::accounts::{self, AccountChange};
use crate::server::enums::ProjectRole;
use crate::server::ingest;
use crate::server::project::Limits;
use crate::server::projects::read_project_header;
use crate::server::push;
use crate::server::settings_deletion::{DELETION_DELAY, delete_due, schedule_deletion};
use crate::server::storage::{ProjectId, ProjectPath, now_millis};

async fn patch(app: &Router, path: &str, request: pb::UpdateProjectRequest) -> pb::ProjectInfo {
    let (status, body) = call(app, "PATCH", &project_uri(path), request.encode_to_vec()).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    pb::ProjectInfo::decode(body).unwrap()
}

async fn patch_err(
    app: &Router,
    path: &str,
    request: pb::UpdateProjectRequest,
) -> (StatusCode, String) {
    let (status, error) = call_err(app, "PATCH", &project_uri(path), request.encode_to_vec()).await;
    (status, error.code)
}

async fn info(app: &Router, path: &str) -> pb::ProjectInfo {
    let (status, body) = call(app, "GET", &project_uri(path), Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    pb::ProjectInfo::decode(body).unwrap()
}

async fn not_found(app: &Router, path: &str) {
    let (status, error) = call_err(app, "GET", &project_uri(path), Vec::new()).await;
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::NOT_FOUND, "project_not_found")
    );
}

async fn list(app: &Router) -> Vec<String> {
    let (status, body) = call(app, "GET", "/api/shelter/v1/projects", Vec::new()).await;
    assert_eq!(status, StatusCode::OK);
    let list = pb::ProjectList::decode(body).unwrap();
    list.projects
        .into_iter()
        .map(|project| project.path)
        .collect()
}

/// Fetches the given haves (none: a full clone, which follows the redirect to its snapshot) and
/// returns the number of commits received.
async fn fetch_commits(app: &Router, path: &str, haves: Vec<Bytes>) -> usize {
    let request = pb::FetchRequest {
        haves,
        ..Default::default()
    };
    let uri = format!("{}/fetch", project_uri(path));
    let (status, body) = call(app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    commit_count(&parse_fetch(&body).1)
}

/// The operation log at `path`, newest first: `(seq, description)`.
async fn ops(app: &Router, path: &str) -> Vec<(u64, String)> {
    let log = pb::OperationLog::decode(get(app, path, "ops").await).unwrap();
    log.operations
        .into_iter()
        .map(|op| {
            assert!(op.changes.is_empty() || op.client == "test", "{op:?}");
            (op.seq, op.description)
        })
        .collect()
}

#[tokio::test]
async fn edits_description_and_default_bookmark() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    let created = create_project(&app, "alice/demo").await;

    let edited = patch(
        &app,
        "alice/demo",
        pb::UpdateProjectRequest {
            description: Some("a demo".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(edited.description, "a demo");
    assert_eq!(edited.default_bookmark, "main");
    assert_eq!(edited.project_id, created.project_id);
    assert_eq!(edited.op_seq, 1);
    assert_eq!(info(&app, "alice/demo").await, edited);
    // The edit is an operation with an unchanged view.
    let log = pb::OperationLog::decode(get(&app, "alice/demo", "ops").await).unwrap();
    let op = &log.operations[0];
    assert_eq!((op.seq, op.description.as_str()), (1, "edit project"));
    assert!(op.changes.is_empty() && op.added_packs.is_empty());
    let view = view(&app, "alice/demo").await;
    assert_eq!(view.op_seq, 1);
    assert!(view.bookmarks.is_empty());

    // A request without any set field, or setting the current values, changes nothing.
    let same = patch(&app, "alice/demo", pb::UpdateProjectRequest::default()).await;
    assert_eq!(same, edited);
    let same = patch(
        &app,
        "alice/demo",
        pb::UpdateProjectRequest {
            path: Some("alice/demo".into()),
            description: Some("a demo".into()),
            default_bookmark: Some("main".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(same, edited);
    assert_eq!(ops(&app, "alice/demo").await.len(), 2);

    // The guard may name the project's own ID; "" clears the description.
    let edited = patch(
        &app,
        "alice/demo",
        pb::UpdateProjectRequest {
            project_id: created.project_id.clone(),
            description: Some(String::new()),
            default_bookmark: Some("trunk".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(edited.description, "");
    assert_eq!(edited.default_bookmark, "trunk");
    assert_eq!(edited.op_seq, 2);
    assert_eq!(edited.object_format, created.object_format);
    assert_eq!(edited.created_at_millis, created.created_at_millis);
    assert_eq!(info(&app, "alice/demo").await, edited);
    // Another process reads the edit from storage.
    let other = store.app(Limits::default()).await;
    assert_eq!(info(&other, "alice/demo").await, edited);

    // Invalid names, and names reserved for proposal refs (no push could create them).
    for bookmark in ["bad..name", "-x", "HEAD", "pr-1", "pr-2/x", &"a".repeat(40)] {
        let request = pb::UpdateProjectRequest {
            default_bookmark: Some(bookmark.into()),
            description: Some("not written".into()),
            ..Default::default()
        };
        assert_eq!(
            patch_err(&app, "alice/demo", request).await,
            (StatusCode::BAD_REQUEST, "bad_ref_name".into()),
            "{bookmark:?}"
        );
    }
    assert_eq!(info(&app, "alice/demo").await, edited);

    // "" means `main`, as at creation.
    let reset = patch(
        &app,
        "alice/demo",
        pb::UpdateProjectRequest {
            default_bookmark: Some(String::new()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!((reset.default_bookmark.as_str(), reset.op_seq), ("main", 3));
    assert_eq!(
        ops(&app, "alice/demo").await,
        [
            (3, "edit project".to_owned()),
            (2, "edit project".to_owned()),
            (1, "edit project".to_owned()),
            (0, "create project".to_owned()),
        ]
    );
    assert_eq!(info(&app, "alice/demo").await, reset);

    let request = pb::UpdateProjectRequest {
        description: Some("x".into()),
        ..Default::default()
    };
    assert_eq!(
        patch_err(&app, "alice/missing", request).await,
        (StatusCode::NOT_FOUND, "project_not_found".into())
    );
}

#[tokio::test]
async fn pushes_in_flight_continue_after_an_edit_and_fail_after_a_move() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, "alice/demo").await;
    let (pack, first) = git_commit("first", &[], &[("a.txt", b"a\n", None)]);
    push_pack(
        &app,
        "alice/demo",
        pack,
        vec![update("main", None, Some(&first))],
    )
    .await;
    let key = ProjectPath::parse("alice/demo").unwrap();

    // A push through the state loaded before an edit lands after the edit's operation.
    let project = state.registry.get(&key).await.unwrap();
    let request = pb::UpdateProjectRequest {
        description: Some("edited".into()),
        ..Default::default()
    };
    assert_eq!(patch(&app, "alice/demo", request).await.op_seq, 2);
    let (pack, second) = git_commit("second", &[], &[("b.txt", b"b\n", None)]);
    let response = push::push(
        &project,
        push_request(pack, vec![update("second", None, Some(&second))]),
        &Default::default(),
    )
    .await
    .unwrap();
    assert!(response.accepted, "{response:?}");
    assert_eq!(response.op_seq, 3);
    let pushed = view(&app, "alice/demo").await;
    assert_eq!((pushed.op_seq, pushed.bookmarks.len()), (3, 2));
    assert_eq!(info(&app, "alice/demo").await.description, "edited");

    // After a move, no push is accepted at the old path, also through earlier state.
    let project = state.registry.get(&key).await.unwrap();
    let request = pb::UpdateProjectRequest {
        path: Some("alice/moved".into()),
        ..Default::default()
    };
    assert_eq!(patch(&app, "alice/demo", request).await.op_seq, 4);
    let (pack, third) = git_commit("third", &[], &[("c.txt", b"c\n", None)]);
    let err = push::push(
        &project,
        push_request(pack.clone(), vec![update("third", None, Some(&third))]),
        &Default::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (StatusCode::NOT_FOUND, "project_not_found")
    );
    let uri = format!("{}/push", project_uri("alice/demo"));
    let request =
        push_request(pack.clone(), vec![update("third", None, Some(&third))]).encode_to_vec();
    let (status, error) = call_err(&app, "POST", &uri, request).await;
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::NOT_FOUND, "project_not_found")
    );
    push_pack(
        &app,
        "alice/moved",
        pack,
        vec![update("third", None, Some(&third))],
    )
    .await;
    assert_eq!(view(&app, "alice/moved").await.op_seq, 5);
}

#[tokio::test]
async fn moves_keep_the_project() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    let created = create_project(&app, "alice/demo").await;
    let (pack, first) = git_commit("first", &[], &[("a.txt", b"a\n", None)]);
    push_pack(
        &app,
        "alice/demo",
        pack,
        vec![update("main", None, Some(&first))],
    )
    .await;
    // A clone snapshot of the view, which the moved project keeps serving.
    assert_eq!(fetch_commits(&app, "alice/demo", vec![]).await, 1);
    let view_before = view(&app, "alice/demo").await;
    let ops_before = ops(&app, "alice/demo").await;
    create_project(&app, "bob/tools").await;

    // Moving onto the own path, or onto an invalid one, changes nothing.
    let same = patch(
        &app,
        "alice/demo",
        pb::UpdateProjectRequest {
            path: Some("alice/demo".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(same.path, "alice/demo");
    for path in ["bob/tools", "solo", "a//b", "alice/x/y"] {
        let request = pb::UpdateProjectRequest {
            path: Some(path.into()),
            ..Default::default()
        };
        let expected = if path == "bob/tools" {
            (StatusCode::CONFLICT, "project_exists".to_owned())
        } else {
            (StatusCode::BAD_REQUEST, "bad_project_path".to_owned())
        };
        assert_eq!(
            patch_err(&app, "alice/demo", request).await,
            expected,
            "{path}"
        );
    }
    assert_eq!(info(&app, "alice/demo").await, same);

    // A move to another owner, with an edit in the same request.
    let moved = patch(
        &app,
        "alice/demo",
        pb::UpdateProjectRequest {
            project_id: created.project_id.clone(),
            path: Some("carol/renamed".into()),
            description: Some("moved".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(moved.path, "carol/renamed");
    assert_eq!(moved.project_id, created.project_id);
    assert_eq!(moved.description, "moved");
    assert_eq!(moved.op_seq, 2);
    not_found(&app, "alice/demo").await;
    assert_eq!(info(&app, "carol/renamed").await, moved);
    let view_after = view(&app, "carol/renamed").await;
    assert_eq!(view_after.op_seq, 2);
    assert_eq!(view_after.bookmarks, view_before.bookmarks);
    // The log keeps every operation, followed by just the move (no separate edit).
    let mut expected = vec![(2, "move project from alice/demo".to_owned())];
    expected.extend(ops_before);
    assert_eq!(ops(&app, "carol/renamed").await, expected);
    assert_eq!(list(&app).await, ["bob/tools", "carol/renamed"]);

    // Push, fetch and clone work at the new path.
    assert_eq!(fetch_commits(&app, "carol/renamed", vec![]).await, 1);
    let (pack, second) = git_commit("second", &[], &[("b.txt", b"b\n", None)]);
    push_pack(
        &app,
        "carol/renamed",
        pack,
        vec![update("next", None, Some(&second))],
    )
    .await;
    assert_eq!(view(&app, "carol/renamed").await.op_seq, 3);
    assert_eq!(
        fetch_commits(&app, "carol/renamed", vec![first.clone()]).await,
        1
    );
    assert_eq!(fetch_commits(&app, "carol/renamed", vec![]).await, 2);

    // The old path is free again.
    let recreated = create_project(&app, "alice/demo").await;
    assert_ne!(recreated.project_id, created.project_id);
}

#[tokio::test]
async fn guards_protect_updates_and_deletes() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    let created = create_project(&app, "alice/demo").await;
    let other = Bytes::from(vec![9; 16]);

    let request = pb::UpdateProjectRequest {
        project_id: other.clone(),
        description: Some("x".into()),
        ..Default::default()
    };
    assert_eq!(
        patch_err(&app, "alice/demo", request).await,
        (StatusCode::CONFLICT, "project_id_mismatch".into())
    );
    let request = pb::UpdateProjectRequest {
        project_id: Bytes::from_static(&[1, 2, 3]),
        description: Some("x".into()),
        ..Default::default()
    };
    assert_eq!(
        patch_err(&app, "alice/demo", request).await,
        (StatusCode::BAD_REQUEST, "bad_project_id".into())
    );

    let delete = |query: String| format!("{}{query}", project_uri("alice/demo"));
    let (status, error) = call_err(
        &app,
        "DELETE",
        &delete(format!("?project_id={}", hex::encode(&other))),
        vec![],
    )
    .await;
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::CONFLICT, "project_id_mismatch")
    );
    let upper = hex::encode_upper(&created.project_id);
    for bad in ["", "abc", "zz", upper.as_str(), &"0".repeat(34)] {
        let (status, error) = call_err(
            &app,
            "DELETE",
            &delete(format!("?project_id={bad}")),
            vec![],
        )
        .await;
        assert_eq!(
            (status, error.code.as_str()),
            (StatusCode::BAD_REQUEST, "bad_project_id"),
            "{bad}"
        );
    }
    assert_eq!(info(&app, "alice/demo").await, created);

    // Existence is checked first, then the guard's form, then whether it matches, and only
    // then the fields (§5.13.1, §5.14).
    let (status, error) = call_err(
        &app,
        "DELETE",
        &format!("{}?project_id=zz", project_uri("alice/missing")),
        vec![],
    )
    .await;
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::NOT_FOUND, "project_not_found")
    );
    let malformed = |path: &str, project_id: Bytes| pb::UpdateProjectRequest {
        project_id,
        path: Some(path.into()),
        default_bookmark: Some("bad..name".into()),
        ..Default::default()
    };
    let missing = (StatusCode::NOT_FOUND, "project_not_found");
    let bad_id = (StatusCode::BAD_REQUEST, "bad_project_id");
    let mismatch = (StatusCode::CONFLICT, "project_id_mismatch");
    let bad_path = (StatusCode::BAD_REQUEST, "bad_project_path");
    for (path, project_id, expected) in [
        ("alice/missing", Bytes::from_static(&[1]), missing),
        ("alice/demo", Bytes::from_static(&[1]), bad_id),
        ("alice/demo", other.clone(), mismatch),
        ("alice/demo", created.project_id.clone(), bad_path),
    ] {
        let request = malformed("solo", project_id);
        assert_eq!(
            patch_err(&app, path, request).await,
            (expected.0, expected.1.to_owned()),
            "{path}"
        );
    }
    let request = pb::UpdateProjectRequest {
        path: Some("bob/free".into()),
        default_bookmark: Some("bad..name".into()),
        ..Default::default()
    };
    assert_eq!(
        patch_err(&app, "alice/demo", request).await,
        (StatusCode::BAD_REQUEST, "bad_ref_name".into())
    );
    assert_eq!(info(&app, "alice/demo").await, created);

    // Nothing was scheduled so far. The project's own ID passes, also to cancel.
    let id = storage_id(&created);
    assert_eq!(store.storage.deletion_at(id).await.unwrap(), None);
    let own = format!("?project_id={}", hex::encode(&created.project_id));
    let (status, _) = call(&app, "DELETE", &delete(own.clone()), vec![]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let due = store.storage.deletion_at(id).await.unwrap();
    assert!(due.is_some());
    let foreign = format!("/deletion?project_id={}", hex::encode(&other));
    for (query, expected) in [
        (foreign, mismatch),
        ("/deletion?project_id=zz".into(), bad_id),
    ] {
        let (status, error) = call_err(&app, "DELETE", &delete(query), vec![]).await;
        assert_eq!((status, error.code.as_str()), expected);
    }
    assert_eq!(store.storage.deletion_at(id).await.unwrap(), due);
    let (status, _) = call(&app, "DELETE", &delete(format!("/deletion{own}")), vec![]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(store.storage.deletion_at(id).await.unwrap(), None);
}

/// A `DELETE` schedules what the project settings schedule (§5.14), and the due job then deletes.
#[tokio::test]
async fn deletes_wait_and_can_be_cancelled() {
    let f = ProjectFixture::new("alice/demo").await;
    create_wiki(&f.state, "alice/demo").await;
    let maintainer = user_with_token(&f.state, "maintainer", false).await;
    f.collaborate(&maintainer, ProjectRole::Maintainer, false)
        .await;
    let admin = user_with_token(&f.state, "admin", false).await;
    f.collaborate(&admin, ProjectRole::Admin, false).await;
    let contributor = user_with_token(&f.state, "contributor", false).await;
    f.collaborate(&contributor, ProjectRole::Contributor, false)
        .await;
    let id = f.project().await.id;
    let storage = &f.store.storage;
    let at = async || storage.deletion_at(id).await.unwrap();
    let delete = async |user: &TestUser, endpoint: &str| {
        let uri = format!("{}{endpoint}", project_uri("alice/demo"));
        send_as(&f.app, "DELETE", &uri, Some(&user.bearer()), vec![]).await
    };

    for endpoint in ["", "/deletion"] {
        for user in [&contributor, &f.bob] {
            let reply = delete(user, endpoint).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{endpoint}");
        }
    }
    // A maintainer is enough, as in the settings, and so is any role above.
    for user in [&maintainer, &admin, &f.alice, &f.dave] {
        let now = now_millis();
        let reply = delete(user, "").await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
        let due = pb::ProjectDeletion::decode(reply.body)
            .unwrap()
            .delete_at_millis;
        assert_eq!(at().await, Some(due));
        let late = due - now - DELETION_DELAY.num_milliseconds();
        assert!((0..60_000).contains(&late), "{late}");

        // The settings of the project show the same deletion, and scheduling it again there or here
        // keeps the date.
        assert_eq!(
            schedule_deletion(&f.state, id, &f.alice.user.id)
                .await
                .unwrap(),
            due
        );
        storage.cancel_deletion(id).await.unwrap();
        storage
            .schedule_deletion(id, due - 5000, None)
            .await
            .unwrap();
        let again = delete(&f.alice, "").await;
        let again = pb::ProjectDeletion::decode(again.body)
            .unwrap()
            .delete_at_millis;
        assert_eq!(again, due - 5000);

        // The project keeps working until then.
        assert_eq!(
            info(&f.app, "alice/demo").await.subprojects,
            ["alice/demo+wiki"]
        );
        assert!(delete_due(&f.state, due - 5001).await.unwrap().is_empty());
        // Cancelling twice is fine too.
        for _ in 0..2 {
            assert_eq!(
                delete(user, "/deletion").await.status,
                StatusCode::NO_CONTENT
            );
            assert_eq!(at().await, None);
        }
        assert!(delete_due(&f.state, due + 1).await.unwrap().is_empty());
    }

    // The wiki by itself leaves the project; the project takes a new wiki along.
    let uri = project_uri("alice/demo+wiki");
    let reply = send_as(&f.app, "DELETE", &uri, Some(&maintainer.bearer()), vec![]).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);
    let due = pb::ProjectDeletion::decode(reply.body)
        .unwrap()
        .delete_at_millis;
    assert_eq!(delete_due(&f.state, due).await.unwrap().len(), 1);
    assert!(info(&f.app, "alice/demo").await.subprojects.is_empty());
    create_wiki(&f.state, "alice/demo").await;
    let due = pb::ProjectDeletion::decode(delete(&maintainer, "").await.body).unwrap();
    let deleted = delete_due(&f.state, due.delete_at_millis).await.unwrap();
    assert_eq!(deleted.len(), 2);
    for path in ["alice/demo", "alice/demo+wiki"] {
        not_found(&f.app, path).await;
    }
    let gone = delete(&f.alice, "/deletion").await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

/// A schedule holds only while who asked for it may still delete the project.
#[tokio::test]
async fn a_deletion_ends_with_the_rights_of_who_scheduled_it() {
    let f = ProjectFixture::new("alice/demo").await;
    f.collaborate(&f.bob.user, ProjectRole::Maintainer, false)
        .await;
    f.collaborate(&f.carol.user, ProjectRole::Contributor, false)
        .await;
    let uri = project_uri("alice/demo");
    let delete = async |user: &TestUser| {
        let reply = send_as(&f.app, "DELETE", &uri, Some(&user.bearer()), vec![]).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
        let deletion = pb::ProjectDeletion::decode(reply.body).unwrap();
        deletion.delete_at_millis
    };
    let shown = async |viewer: &TestUser| {
        let header = read_project_header(&f.state.db, &viewer.user, "alice/demo").await;
        let at = header.unwrap().unwrap().delete_at;
        at.map(|at| at.timestamp_millis())
    };
    let ban = async |change| {
        accounts::apply(&f.state, &f.dave.user, &f.bob.user.id, change)
            .await
            .unwrap();
    };

    let due = delete(&f.bob).await;
    assert_eq!(shown(&f.alice).await, Some(due));
    assert_eq!(shown(&f.carol).await, None);
    ban(AccountChange::Ban).await;
    assert_eq!(shown(&f.alice).await, None);
    assert_eq!(delete_due(&f.state, due).await.unwrap(), []);
    // It is gone for good, and the project is still there.
    ban(AccountChange::Unban).await;
    assert_eq!(shown(&f.alice).await, None);
    info(&f.app, "alice/demo").await;

    // The owner's own request doesn't take over the short rest of one that doesn't hold.
    let id = f.project().await.id;
    let bob = Some(f.bob.user.id.as_str());
    let storage = &f.store.storage;
    let soon = now_millis() + 1000;
    storage.schedule_deletion(id, soon, bob).await.unwrap();
    ban(AccountChange::Ban).await;
    let due = delete(&f.alice).await;
    assert!(due > soon + 60_000);
    assert_eq!(shown(&f.alice).await, Some(due));
    assert_eq!(delete_due(&f.state, due).await.unwrap().len(), 1);
}

#[tokio::test]
async fn deletes_release_everything_and_free_the_path() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let created = create_project(&app, "alice/demo").await;
    create_project(&app, "bob/tools").await;
    let project = storage_id(&created);
    let (pack, first) = git_commit("first", &[], &[("a.txt", b"a\n", None)]);
    push_pack(
        &app,
        "alice/demo",
        pack,
        vec![update("main", None, Some(&first))],
    )
    .await;
    assert_eq!(fetch_commits(&app, "alice/demo", vec![]).await, 1);
    // An upload that no push published yet.
    let (pending, _) = git_commit("pending", &[], &[("p.txt", b"p\n", None)]);
    let packs_uri = format!("{}/packs", project_uri("alice/demo"));
    let (status, body) = call(&app, "POST", &packs_uri, pending).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let packs = store.pack_ids(project).await;
    assert_eq!(packs.len(), 2);
    assert_eq!(store.clone_count(project).await, 1);
    let clones: Vec<String> = treat::assets::sqlx::query_scalar(
        "SELECT clone_id FROM shelter_clones WHERE project_id = ?",
    )
    .bind(project.as_bytes())
    .fetch_all(store.storage.pool())
    .await
    .unwrap();

    delete_project(&state, "alice/demo").await;
    not_found(&app, "alice/demo").await;
    let (status, error) = call_err(&app, "DELETE", &project_uri("alice/demo"), vec![]).await;
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::NOT_FOUND, "project_not_found")
    );
    assert_eq!(list(&app).await, ["bob/tools"]);

    // Its records are gone and its packs and snapshots released, published or not.
    let storage = &store.storage;
    assert!(store.pack_ids(project).await.is_empty());
    assert_eq!(store.clone_count(project).await, 0);
    assert_eq!(storage.latest_op(project).await.unwrap(), None);
    for pack in &packs {
        assert!(
            storage
                .read_pack(project, pack, None)
                .await
                .unwrap()
                .is_none()
        );
    }
    for clone in &clones {
        assert!(storage.read_clone(project, clone).await.unwrap().is_none());
    }

    // A project created at the path is a new one.
    let recreated = create_project(&app, "alice/demo").await;
    assert_ne!(recreated.project_id, created.project_id);
    assert_eq!(recreated.op_seq, 0);
    let view = view(&app, "alice/demo").await;
    assert!(view.bookmarks.is_empty() && view.tags.is_empty());
}

#[tokio::test]
async fn requests_in_flight_on_a_deleted_project_fail_with_project_not_found() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, "alice/demo").await;
    let (pack, first) = git_commit("first", &[], &[("a.txt", b"a\n", None)]);
    push_pack(
        &app,
        "alice/demo",
        pack,
        vec![update("main", None, Some(&first))],
    )
    .await;
    let (uploaded, second) = git_commit("second", &[], &[("b.txt", b"b\n", None)]);
    let packs_uri = format!("{}/packs", project_uri("alice/demo"));
    let (status, body) = call(&app, "POST", &packs_uri, uploaded).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let uploaded = pb::PackUploadResponse::decode(body).unwrap().pack_id;
    let project = state
        .registry
        .get(&ProjectPath::parse("alice/demo").unwrap())
        .await
        .unwrap();

    delete_project(&state, "alice/demo").await;

    let (pack, third) = git_commit("third", &[], &[("c.txt", b"c\n", None)]);
    let upload = ingest::ingest_pack(&project, pack.clone().into(), &[]).await;
    let no_proposals = push::PushContext::default();
    let inline = push::push(
        &project,
        push_request(pack, vec![update("third", None, Some(&third))]),
        &no_proposals,
    )
    .await;
    let mut listed = push_request(Bytes::new(), vec![update("second", None, Some(&second))]);
    listed.packs = vec![uploaded];
    let listed = push::push(&project, listed, &no_proposals).await;
    let moved = push::push(
        &project,
        push_request(Bytes::new(), vec![update("again", None, Some(&first))]),
        &no_proposals,
    )
    .await;
    for (what, err) in [
        ("upload", upload.err()),
        ("inline push", inline.err()),
        ("push of an uploaded pack", listed.err()),
        ("push of a known commit", moved.err()),
    ] {
        let err = err.unwrap_or_else(|| panic!("the {what} succeeded"));
        assert_eq!(
            (err.status, err.code),
            (StatusCode::NOT_FOUND, "project_not_found"),
            "{what}: {err}"
        );
    }
}

#[tokio::test]
async fn patch_and_delete_only_apply_to_projects() {
    let store = TestStore::new().await;
    let app = store.app(Limits::default()).await;
    create_project(&app, "alice/demo").await;
    for method in ["PATCH", "DELETE"] {
        for (endpoint, status, code) in [
            ("view", StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"),
            (
                "objects/file/00",
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
            ),
            ("bogus", StatusCode::NOT_FOUND, "not_found"),
        ] {
            let uri = format!("{}/{endpoint}", project_uri("alice/demo"));
            let (actual, error) = call_err(&app, method, &uri, vec![]).await;
            assert_eq!(
                (actual, error.code.as_str()),
                (status, code),
                "{method} {uri}"
            );
        }
        let (status, error) = call_err(&app, method, &project_uri("solo"), vec![]).await;
        assert_eq!(
            (status, error.code.as_str()),
            (StatusCode::BAD_REQUEST, "bad_project_path")
        );
    }
    info(&app, "alice/demo").await;
}

/// A description has the limit of the web forms. One from before the limit stays until it changes.
#[tokio::test]
async fn long_descriptions_are_refused() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let path = "alice/demo";
    let long = "x".repeat(2049);
    let create = pb::CreateProjectRequest {
        object_format: Some(super::objects::git_format()),
        description: long.clone(),
        ..Default::default()
    };
    let (status, error) = call_err(&app, "POST", &project_uri(path), create.encode_to_vec()).await;
    assert_eq!(
        (status, &*error.code),
        (StatusCode::BAD_REQUEST, "bad_description")
    );
    create_project(&app, path).await;
    let describe = |description: &str| pb::UpdateProjectRequest {
        description: Some(description.to_owned()),
        ..Default::default()
    };
    patch(&app, path, describe(&long[1..])).await;
    let body = describe(&long).encode_to_vec();
    let (status, error) = call_err(&app, "PATCH", &project_uri(path), body).await;
    assert_eq!(
        (status, &*error.code),
        (StatusCode::BAD_REQUEST, "bad_description")
    );

    let key = ProjectPath::parse(path).unwrap();
    let storage = state.registry.storage();
    let mut config = storage.project(&key).await.unwrap().unwrap();
    config.description = long.clone();
    let id = ProjectId::from_bytes(&config.project_id).unwrap();
    storage.update_project(id, &key, &config).await.unwrap();
    let kept = pb::UpdateProjectRequest {
        default_bookmark: Some("trunk".into()),
        ..describe(&long)
    };
    let edited = patch(&app, path, kept).await;
    assert_eq!(
        (&*edited.default_bookmark, edited.description),
        ("trunk", long)
    );
}
