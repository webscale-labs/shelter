//! The roles and merge rules of a wiki, which are those of its parent
//! ([`crate::server::projects::governing`]), whatever the wiki's own row says.

use std::ops::Deref;

use bytes::Bytes;
use chrono::Utc;
use prost::Message as _;
use sea_orm::{
    ActiveModelTrait as _, ActiveValue::Set, ActiveValue::Unchanged, ColumnTrait as _,
    EntityTrait as _, IntoActiveModel as _, QueryFilter as _,
};
use serde_json::{Value, json};
use shelter_proto::{ObjectKind, pb};
use treat::assets::sqlx;
use treat::axum::http::StatusCode;
use treat::extract::{Extract, FromTreatRequest as _};
use treat::form::{ActionError, ValidatedForm};

use super::auth::signed_in_leah;
use super::fixture::ProjectFixture;
use super::objects::{COMMIT_TIME, Objects, change, commit_body};
use super::signing::{key, public_line, sign};
use super::subprojects::create_wiki;
use super::{
    TestStore, TestUser, code, create_project, error_code, project_row, project_uri, push_request,
    send_as, set_owner, update, user_with_token,
};
use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::ci_automation::evaluate_flake;
use crate::server::entities::{project, project_collaborator, user};
use crate::server::enums::ProjectRole;
use crate::server::projects::{self, find_by_path, maintainer_ids, merge_rules};
use crate::server::proposals::dto::ProposalRepo;
use crate::server::proposals::{indexer, rows, service};
use crate::server::settings::{self, GeneralSettings, SaveProjectSettings};
use crate::server::signing_keys;
use crate::server::typeid::ProjectCollaboratorId;

const PARENT: &str = "nea/shelter";
const WIKI: &str = "nea/shelter+wiki";

async fn row(state: &AppState, path: &str) -> project::Model {
    find_by_path(&state.db, path).await.unwrap().unwrap()
}

/// Makes `user` a collaborator of the project at `path`, also of the wiki itself, which
/// `ActiveModel::insert` refuses.
async fn collaborate(
    state: &AppState,
    path: &str,
    user: &user::Model,
    role: ProjectRole,
    pending: bool,
) {
    project_collaborator::Entity::insert(project_collaborator::ActiveModel {
        id: Set(ProjectCollaboratorId::new()),
        project_id: Set(row(state, path).await.id),
        user_id: Set(user.id.clone()),
        role: Set(role),
        pending_invite: Set(pending),
        created_at: Set(Utc::now()),
    })
    .exec(&state.db)
    .await
    .unwrap();
}

/// What a user may do in the wiki, tried through the protocol and REST. A merge needs a
/// maintainer in these tests.
#[derive(Debug, PartialEq, Eq)]
struct Rights {
    push_trunk: bool,
    push_foreign_proposal: bool,
    edit_foreign_proposal: bool,
    merge: bool,
    edit_project: bool,
}

impl Rights {
    fn of(role: Option<ProjectRole>) -> Self {
        let maintains = role >= Some(ProjectRole::Maintainer);
        Self {
            push_trunk: role == Some(ProjectRole::Admin),
            push_foreign_proposal: maintains,
            edit_foreign_proposal: maintains,
            merge: maintains,
            edit_project: maintains,
        }
    }
}

/// The wiki of `nea/shelter`, which alice owns. `dave` is a server admin, the others have no
/// role.
struct Fixture(ProjectFixture);

impl Deref for Fixture {
    type Target = ProjectFixture;

    fn deref(&self) -> &ProjectFixture {
        &self.0
    }
}

impl Fixture {
    async fn new() -> Self {
        let mut f = ProjectFixture::new(PARENT).await;
        create_wiki(&f.state, PARENT).await;
        f.path = WIKI;
        Self(f)
    }

    async fn user(&self, name: &str) -> TestUser {
        user_with_token(&self.state, name, false).await
    }

    /// Changes the row of the parent. [`ProjectFixture::configure`] changes the wiki's.
    async fn configure_parent(&self, edit: impl FnOnce(&mut project::ActiveModel)) {
        let mut row = project_row(&self.state, PARENT).await;
        edit(&mut row);
        row.update(&self.state.db).await.unwrap();
    }

    /// Changes the collaborator row of `user` in the parent, or deletes it.
    async fn change_role(&self, user: &user::Model, role: Option<(ProjectRole, bool)>) {
        let row = project_collaborator::Entity::find()
            .filter(project_collaborator::Column::UserId.eq(user.id.clone()))
            .one(&self.state.db)
            .await
            .unwrap()
            .unwrap();
        let mut row = row.into_active_model();
        match role {
            Some((role, pending)) => {
                row.role = Set(role);
                row.pending_invite = Set(pending);
                row.update(&self.state.db).await.unwrap();
            }
            None => {
                row.delete(&self.state.db).await.unwrap();
            }
        }
    }

    /// Proposes `source` to trunk as `caller`.
    async fn propose(&self, caller: &TestUser, source: Value) -> Value {
        let body = json!({ "title": "Docs", "source": source });
        let (status, detail) = self
            .rest(caller, "POST", "proposals", &[], Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{detail}");
        detail
    }

    /// The gates of the first group of proposal `#number`.
    async fn gates(&self, number: i64) -> Value {
        let resource = format!("proposals/{number}");
        let (status, detail) = self.rest(&self.dave, "GET", &resource, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail["groups"][0]["gates"].clone()
    }

    /// Merges proposal `#number`, or only plans it.
    async fn merge(&self, caller: &TestUser, number: i64, dry_run: bool) -> (StatusCode, Value) {
        let head = self.row(number).await.unwrap().proposal;
        let kind = rows::source_kind(&head);
        let head = match kind {
            pb::RefKind::Proposal => self.proposal_head(&head.source_ref).await,
            _ => self.target(kind, &head.source_ref).await.unwrap(),
        };
        self.rest(
            caller,
            "POST",
            &format!("proposals/{number}/merge"),
            &[("dry_run", if dry_run { "true" } else { "false" })],
            Some(json!({ "head_commit_id": hex::encode(head) })),
        )
        .await
    }

    async fn proposal_head(&self, name: &str) -> Bytes {
        self.target(pb::RefKind::Proposal, name).await.unwrap()
    }

    /// The error code of a merge plan, which must fail.
    async fn blocked(&self, caller: &TestUser, number: i64) -> (String, Value) {
        let (status, body) = self.merge(caller, number, true).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        (code(&body).to_owned(), body)
    }

    async fn plans(&self, caller: &TestUser, number: i64) {
        let (status, body) = self.merge(caller, number, true).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// Pushes `request` as `caller`: whether the server took it, and the error code.
    async fn try_push(&self, caller: &TestUser, request: pb::PushRequest) -> (bool, String) {
        let uri = format!("{}/push", project_uri(self.path));
        let bearer = caller.bearer();
        let body = request.encode_to_vec();
        let reply = send_as(&self.app, "POST", &uri, Some(&bearer), body).await;
        let accepted = reply.status == StatusCode::OK
            && pb::PushResponse::decode(reply.body).unwrap().accepted;
        (accepted, error_code(&reply.headers).to_owned())
    }

    /// Moves trunk as `caller` to the one of `commits` where it isn't.
    async fn push_trunk(&self, caller: &TestUser, commits: &[Bytes; 2]) -> (bool, String) {
        let old = self.target(pb::RefKind::Bookmark, "main").await.unwrap();
        let new = commits.iter().find(|commit| **commit != old).unwrap();
        let request = push_request(Bytes::new(), vec![update("main", Some(&old), Some(new))]);
        self.try_push(caller, request).await
    }
}

/// A wiki with trunk and proposal `#1` of `author`, who has no role: `trunk` and `heads` are the
/// commits that [`Contested::rights`] moves trunk and `pr-1` between.
struct Contested {
    f: Fixture,
    trunk: [Bytes; 2],
    heads: [Bytes; 2],
}

impl Deref for Contested {
    type Target = Fixture;

    fn deref(&self) -> &Fixture {
        &self.f
    }
}

impl Contested {
    async fn new() -> Self {
        let f = Fixture::new().await;
        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", &[("a.md", "a\n")]);
        let t2 = objects.commit_files(2, &[&t1], "more", &[("a.md", "a\n"), ("b.md", "b\n")]);
        let bookmarks = vec![
            update("main", None, Some(&t1)),
            update("spare", None, Some(&t2)),
        ];
        f.push(objects, bookmarks).await;
        let mut objects = Objects::new();
        let p1 = objects.commit_files(10, &[&t1], "docs", &[("a.md", "a\n"), ("c.md", "c\n")]);
        let p2 = objects.commit_files(11, &[&p1], "docs 2", &[("a.md", "a\n"), ("c.md", "d\n")]);
        f.push(objects, vec![update("next", None, Some(&p2))]).await;
        let author = f.user("author").await;
        let source = json!({ "anonymous": { "head_commit_id": hex::encode(&p1), "packs": [] } });
        f.propose(&author, source).await;
        f.configure_parent(|row| {
            row.trunk_merge_role = Set(ProjectRole::Maintainer);
            row.trunk_merge_approvals_required = Set(0);
        })
        .await;
        Self {
            f,
            trunk: [t1, t2],
            heads: [p1, p2],
        }
    }

    async fn rights(&self, user: &TestUser) -> Rights {
        let (merge, _) = self.merge(user, 1, true).await;
        let title = Some(json!({ "title": format!("Docs by {}", user.username) }));
        let (edit, _) = self.rest(user, "PATCH", "proposals/1", &[], title).await;
        let old = self.proposal_head("pr-1").await;
        let new = self.heads.iter().find(|head| **head != old).unwrap();
        let request = pb::PushRequest {
            proposals: vec![update("pr-1", Some(&old), Some(new))],
            ..Default::default()
        };
        let (push_foreign_proposal, _) = self.try_push(user, request).await;
        let (push_trunk, refused) = self.push_trunk(user, &self.trunk).await;
        // `unauthorized` is a banned user.
        let codes = ["trunk_push_forbidden", "unauthorized"];
        assert!(push_trunk || codes.contains(&refused.as_str()), "{refused}");
        let edit_project = pb::UpdateProjectRequest {
            description: Some(format!("The wiki of {}", user.username)),
            ..Default::default()
        };
        let edit_project = send_as(
            &self.app,
            "PATCH",
            &project_uri(WIKI),
            Some(&user.bearer()),
            edit_project.encode_to_vec(),
        )
        .await;
        if edit_project.status == StatusCode::OK {
            // Whoever may edit it hears that it doesn't move, not that someone else may move it.
            let request = pb::UpdateProjectRequest {
                path: Some("nea/elsewhere+wiki".into()),
                ..Default::default()
            };
            let body = request.encode_to_vec();
            let uri = project_uri(WIKI);
            let moved = send_as(&self.app, "PATCH", &uri, Some(&user.bearer()), body).await;
            assert_eq!(moved.status, StatusCode::BAD_REQUEST);
            let error = pb::Error::decode(moved.body).unwrap();
            assert!(
                error.message.contains("can't be moved by itself"),
                "{}",
                error.message
            );
        }
        Rights {
            push_trunk,
            push_foreign_proposal,
            edit_foreign_proposal: edit == StatusCode::OK,
            merge: merge == StatusCode::OK,
            edit_project: edit_project.status == StatusCode::OK,
        }
    }
}

#[tokio::test]
async fn the_wiki_has_the_roles_of_its_parent_and_none_of_its_own() {
    let f = Contested::new().await;
    // Each of these would change a result below if anything read it.
    f.configure(|row| {
        row.owner_id = Set(Some(f.bob.id.clone()));
        row.trunk_merge_role = Set(ProjectRole::Contributor);
        row.trunk_merge_approvals_required = Set(9);
        row.trunk_moved_by_admin_push = Set(false);
    })
    .await;
    collaborate(&f.state, WIKI, &f.carol, ProjectRole::Admin, false).await;

    let mut cases = vec![
        (f.user("nobody").await, None),
        (f.user("bob").await, None),
        (f.user("carol").await, None),
    ];
    for (name, role, pending) in [
        ("invited", ProjectRole::Admin, true),
        ("contributor", ProjectRole::Contributor, false),
        ("maintainer", ProjectRole::Maintainer, false),
        ("admin", ProjectRole::Admin, false),
    ] {
        let user = f.user(name).await;
        collaborate(&f.state, PARENT, &user, role, pending).await;
        cases.push((user, (!pending).then_some(role)));
    }
    cases.push((f.user("alice").await, Some(ProjectRole::Admin)));
    cases.push((f.user("dave").await, Some(ProjectRole::Admin)));

    let wiki = row(&f.state, WIKI).await;
    let maintainers = maintainer_ids(&f.state.db, &wiki).await.unwrap();
    for (user, role) in &cases {
        let name = &user.username;
        assert_eq!(f.rights(user).await, Rights::of(*role), "{name}");
        let maintains = *role >= Some(ProjectRole::Maintainer);
        let header = projects::read_project_header(&f.state.db, &**user, WIKI);
        assert_eq!(
            header.await.unwrap().unwrap().can_maintain,
            maintains,
            "{name}"
        );
        assert_eq!(maintainers.contains(&user.id), maintains, "{name}");
        // Any other bookmark takes everyone's push, as in an ordinary project.
        let bookmark = update(&format!("docs-{name}"), None, Some(&f.trunk[0]));
        let pushed = f
            .try_push(user, push_request(Bytes::new(), vec![bookmark]))
            .await;
        assert!(pushed.0, "{name}: {pushed:?}");
    }

    let maintainer = f.user("maintainer").await;
    let (status, body) = f.merge(&maintainer, 1, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["proposal"]["proposal"]["state"], "merged");

    // Deleting the wiki takes a maintainer of the parent too.
    let delete = async |user: &TestUser| {
        let bearer = user.bearer();
        send_as(
            &f.app,
            "DELETE",
            &project_uri(WIKI),
            Some(&bearer),
            Bytes::new(),
        )
        .await
        .status
    };
    assert_eq!(delete(&f.user("bob").await).await, StatusCode::FORBIDDEN);
    assert_eq!(
        delete(&f.user("contributor").await).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(delete(&maintainer).await, StatusCode::ACCEPTED);
    assert!(find_by_path(&f.state.db, PARENT).await.unwrap().is_some());
}

#[tokio::test]
async fn a_role_changed_in_the_parent_changes_in_the_wiki_at_once() {
    use ProjectRole::{Admin, Contributor, Maintainer};

    let f = Contested::new().await;
    let mia = f.user("mia").await;
    collaborate(&f.state, PARENT, &mia, Admin, true).await;
    assert_eq!(f.rights(&mia).await, Rights::of(None));
    for (role, pending) in [
        (Admin, false),
        (Contributor, false),
        (Maintainer, false),
        (Admin, true),
        (Admin, false),
    ] {
        f.change_role(&mia, Some((role, pending))).await;
        let expected = Rights::of((!pending).then_some(role));
        assert_eq!(
            f.rights(&mia).await,
            expected,
            "{role:?}, pending: {pending}"
        );
    }
    f.change_role(&mia, None).await;
    assert_eq!(f.rights(&mia).await, Rights::of(None));

    // The parent gets another owner.
    set_owner(&f.state, PARENT, &mia).await;
    assert_eq!(f.rights(&mia).await, Rights::of(Some(Admin)));
    assert_eq!(f.rights(&f.alice).await, Rights::of(None));

    // A ban ends the owner's tokens.
    f.state.auth.ban(&mia.id).await.unwrap();
    assert_eq!(f.rights(&mia).await, Rights::of(None));
}

#[tokio::test]
async fn merges_and_pushes_follow_the_rules_of_the_parent() {
    let f = Fixture::new().await;
    let maintainer = f.user("maintainer").await;
    collaborate(
        &f.state,
        PARENT,
        &maintainer,
        ProjectRole::Maintainer,
        false,
    )
    .await;
    // The wiki's own row allows everything, to everyone here.
    collaborate(&f.state, WIKI, &f.carol, ProjectRole::Admin, false).await;
    f.configure(|row| {
        row.trunk_merge_role = Set(ProjectRole::Contributor);
        row.trunk_merge_approvals_required = Set(0);
        row.trunk_merge_changes_signed = Set(false);
        row.trunk_merge_server_signed = Set(true);
        row.trunk_merge_no_conflicts = Set(false);
        row.trunk_moved_by_admin_push = Set(true);
    })
    .await;

    // #1 is signed by alice and rebases cleanly, #2 conflicts with trunk.
    let alice_key = key(1, "");
    signing_keys::add(&f.state.db, &f.alice, "", &public_line(&alice_key))
        .await
        .unwrap();
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("a.md", "a\n")]);
    let t2 = objects.commit_files(2, &[&t1], "trunk 2", &[("a.md", "trunk\n")]);
    let t3 = objects.commit_files(3, &[&t2], "trunk 3", &[("a.md", "trunk 3\n")]);
    let tree = objects.tree(&[("a.md", b"a\n"), ("c.md", b"c\n")]);
    let headers = format!("change-id {}\n", change(10));
    let body = commit_body(&tree, &[&t1], COMMIT_TIME, &headers, "clean\n");
    let clean = objects.raw(ObjectKind::Commit, &sign(&body, &alice_key, "git"));
    let conflicting = objects.commit_files(20, &[&t1], "conflicting", &[("a.md", "mine\n")]);
    f.push(
        objects,
        vec![
            update("main", None, Some(&t2)),
            update("next", None, Some(&t3)),
            update("clean", None, Some(&clean)),
            update("conflicting", None, Some(&conflicting)),
        ],
    )
    .await;
    f.propose(&f.alice, json!({ "bookmark": "clean" })).await;
    f.propose(&f.alice, json!({ "bookmark": "conflicting" }))
        .await;

    // Approvals: the parent's count, by the parent's maintainers.
    f.configure_parent(|row| {
        row.trunk_merge_role = Set(ProjectRole::Maintainer);
        row.trunk_merge_approvals_required = Set(1);
    })
    .await;
    let approve = async |user: &TestUser, counts: bool| {
        let (_, detail) = f.rest(user, "GET", "proposals/1", &[], None).await;
        let head = &detail["proposal"]["head_commit_id"];
        let body = Some(json!({ "state": "approved", "head_commit_id": head }));
        let (status, review) = f.rest(user, "POST", "proposals/1/reviews", &[], body).await;
        assert_eq!(status, StatusCode::CREATED, "{review}");
        assert_eq!(review["counts"], counts, "{review}");
    };
    approve(&f.carol, false).await;
    let approvals = f.gates(1).await["approvals"].clone();
    let expected = json!({ "count": 0, "total": 1, "required": 1, "satisfied": false });
    assert_eq!(approvals, expected);
    assert_eq!(f.blocked(&maintainer, 1).await.0, "not_mergeable");
    approve(&maintainer, true).await;
    f.plans(&maintainer, 1).await;
    f.configure_parent(|row| row.trunk_merge_approvals_required = Set(2))
        .await;
    assert_eq!(f.blocked(&maintainer, 1).await.0, "not_mergeable");
    f.configure_parent(|row| row.trunk_merge_approvals_required = Set(1))
        .await;
    // The approval of someone who lost the role no longer counts.
    f.change_role(&maintainer, Some((ProjectRole::Contributor, false)))
        .await;
    assert_eq!(f.gates(1).await["approvals"]["count"], 0);
    f.change_role(&maintainer, Some((ProjectRole::Maintainer, false)))
        .await;

    // The role.
    f.configure_parent(|row| row.trunk_merge_role = Set(ProjectRole::Admin))
        .await;
    let (error, body) = f.blocked(&maintainer, 1).await;
    assert_eq!(error, "not_mergeable");
    let role = &body["details"]["groups"][0]["role"];
    assert_eq!(*role, json!({ "required": "admin", "satisfied": false }));
    f.plans(&f.alice, 1).await;
    f.configure_parent(|row| {
        row.trunk_merge_role = Set(ProjectRole::Maintainer);
        row.trunk_merge_approvals_required = Set(0);
    })
    .await;

    // Conflicts, both ways round.
    assert_eq!(f.blocked(&maintainer, 2).await.0, "merge_conflict");
    f.configure_parent(|row| row.trunk_merge_no_conflicts = Set(false))
        .await;
    f.configure(|row| row.trunk_merge_no_conflicts = Set(true))
        .await;
    f.plans(&maintainer, 2).await;

    // Signatures: of users, or of the server too when the parent accepts them.
    let next = [t2.clone(), t3.clone()];
    f.configure_parent(|row| row.trunk_merge_changes_signed = Set(true))
        .await;
    let unsigned = f.push_trunk(&f.alice, &next).await;
    assert_eq!(unsigned, (false, "unsigned_commits".to_owned()));
    assert_eq!(f.blocked(&maintainer, 2).await.0, "not_mergeable");
    f.plans(&maintainer, 1).await;
    f.configure_parent(|row| row.trunk_merge_server_signed = Set(false))
        .await;
    assert_eq!(f.blocked(&maintainer, 1).await.0, "not_mergeable");
    f.configure_parent(|row| {
        row.trunk_merge_changes_signed = Set(false);
        row.trunk_merge_server_signed = Set(true);
    })
    .await;

    // Direct pushes.
    f.configure_parent(|row| row.trunk_moved_by_admin_push = Set(false))
        .await;
    let refused = f.push_trunk(&f.alice, &next).await;
    assert_eq!(refused, (false, "trunk_push_forbidden".to_owned()));
    f.configure_parent(|row| row.trunk_moved_by_admin_push = Set(true))
        .await;
    assert!(f.push_trunk(&f.alice, &next).await.0);
}

/// The queued sandbox jobs, as `path|kind`.
async fn jobs(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT p.path || '|' || s.kind FROM sandbox_jobs s JOIN projects p ON p.id = s.project_id
         ORDER BY s.id",
    )
    .fetch_all(f.store.storage.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn a_wiki_never_waits_for_checks_and_queues_none() {
    let mut f = Fixture::new().await;
    f.configure_parent(|row| {
        row.trunk_merge_checks_pass = Set(true);
        row.trunk_merge_approvals_required = Set(0);
    })
    .await;
    f.configure(|row| row.trunk_merge_checks_pass = Set(true))
        .await;

    let mut numbers = Vec::new();
    // The parent and its wiki get the same trunk and proposal, with sandbox CI on.
    for (path, checks, expected) in [
        (WIKI, "not_required", &[][..]),
        (
            PARENT,
            "not_configured",
            &[
                "nea/shelter|trunk",
                "nea/shelter|proposal",
                "nea/shelter|eval",
            ][..],
        ),
    ] {
        f.0.path = path;
        let project = f.project().await;
        let rules = merge_rules(&f.state.db, &row(&f.state, path).await)
            .await
            .unwrap();
        assert_eq!(rules.checks_pass, path == PARENT);

        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", &[("a.md", "a\n")]);
        let c = objects.commit_files(10, &[&t1], "docs", &[("a.md", "b\n")]);
        f.push(
            objects,
            vec![
                update("main", None, Some(&t1)),
                update("docs", None, Some(&c)),
            ],
        )
        .await;
        let detail = f.propose(&f.alice, json!({ "bookmark": "docs" })).await;
        let number = detail["proposal"]["number"].as_i64().unwrap();
        numbers.push(number);
        assert_eq!(f.gates(number).await["checks"]["status"], checks, "{path}");

        // Without CI on the test server the indexer queued nothing, so it runs again with it, on
        // the same operations.
        sqlx::query("DELETE FROM proposal_revisions")
            .execute(f.store.storage.pool())
            .await
            .unwrap();
        project::ActiveModel {
            id: Unchanged(rows::project_id(&project)),
            proposals_op_seq: Set(0),
            ..Default::default()
        }
        .update(&f.state.db)
        .await
        .unwrap();
        indexer::index_project_with_automation(&f.state, &project, None, true)
            .await
            .unwrap();
        assert_eq!(jobs(&f).await, expected, "{path}");
        assert_eq!(f.revisions(number).await.len(), 1, "{path}");
        let indexed = row(&f.state, path).await.proposals_op_seq;
        assert_eq!(indexed as u64, project.current_op().seq, "{path}");
    }

    f.0.path = WIKI;
    let filter = service::ProposalFilter {
        repo: Some(ProposalRepo::Wiki),
        ready_only: true,
        ..Default::default()
    };
    let ready = service::list(&f.state, &f.alice, &f.project_path(), filter)
        .await
        .unwrap();
    assert_eq!(ready.proposals.len(), 1);
    let (status, body) = f.merge(&f.alice, numbers[0], false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn form(path: &str, settings: &GeneralSettings) -> SaveProjectSettings {
    SaveProjectSettings {
        path: path.into(),
        project_id: settings.id.clone(),
        opened: settings.opened.clone(),
        description: settings.description.clone(),
        default_bookmark: settings.default_bookmark.clone(),
        role: settings.role,
        approvals: settings.approvals.max(1),
        require_approvals: settings.approvals > 0,
        checks: settings.checks,
        signed: settings.signed,
        server_signed: settings.server_signed,
        no_conflicts: settings.no_conflicts,
        admin_push: settings.admin_push,
    }
}

#[tokio::test]
async fn the_settings_of_a_wiki_show_the_rules_of_its_parent_and_cannot_change_them() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_leah(&store).await;
    let app = super::router(state.clone());
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;
    user::ActiveModel {
        id: Unchanged(leah.id.clone()),
        is_admin: Set(false),
        ..Default::default()
    }
    .update(&state.db)
    .await
    .unwrap();
    let mut parent = project_row(&state, PARENT).await;
    parent.trunk_merge_role = Set(ProjectRole::Maintainer);
    parent.trunk_merge_approvals_required = Set(3);
    parent.trunk_merge_checks_pass = Set(true);
    parent.trunk_merge_changes_signed = Set(true);
    parent.trunk_merge_server_signed = Set(false);
    parent.trunk_merge_no_conflicts = Set(false);
    parent.trunk_moved_by_admin_push = Set(false);
    parent.update(&state.db).await.unwrap();

    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    let load = async |path: &str| {
        settings::general_settings(&state, viewer().await, path.into())
            .await
            .unwrap()
    };
    let save = async |form: SaveProjectSettings| {
        let form = ValidatedForm::validate(form, &state, &context)
            .await
            .unwrap();
        settings::save_project_settings(&state, viewer().await, form).await
    };

    // A role in the wiki itself opens nothing.
    collaborate(&state, WIKI, &leah, ProjectRole::Admin, false).await;
    assert!(load(WIKI).await.is_none());
    set_owner(&state, PARENT, &leah).await;

    let shown = load(WIKI).await.unwrap();
    assert_eq!(shown.parent.as_deref(), Some(PARENT));
    assert_eq!((shown.role, shown.approvals), (ProjectRole::Maintainer, 3));
    assert!(!shown.checks);
    let flags = (
        shown.signed,
        shown.server_signed,
        shown.no_conflicts,
        shown.admin_push,
    );
    assert_eq!(flags, (true, false, false, false));

    // The owner of the parent may change the wiki's description, and none of the rules.
    let before = [row(&state, PARENT).await, row(&state, WIKI).await];
    let changes: [fn(&mut SaveProjectSettings); 8] = [
        |form| form.role = ProjectRole::Contributor,
        |form| form.approvals = 1,
        |form| form.require_approvals = false,
        |form| form.checks = true,
        |form| form.signed = false,
        |form| form.server_signed = true,
        |form| form.no_conflicts = true,
        |form| form.admin_push = true,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut form = form(WIKI, &shown);
        form.description = "Refused".into();
        change(&mut form);
        let Err(ActionError::Error(refused)) = save(form).await else {
            panic!("change {index} was saved");
        };
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "change {index}");
        let message = refused.to_string();
        assert!(
            message.contains(&format!("settings of {PARENT}.")),
            "{message}"
        );
    }
    assert_eq!([row(&state, PARENT).await, row(&state, WIKI).await], before);
    let mut described = form(WIKI, &shown);
    described.description = "Docs".into();
    save(described).await.unwrap();
    let mut saved = row(&state, WIKI).await;
    assert_eq!(saved.description, "Docs");
    // Every edit of a project is an operation.
    saved.description = before[1].description.clone();
    saved.op_seq = before[1].op_seq;
    saved.updated_at = before[1].updated_at;
    assert_eq!([row(&state, PARENT).await, saved], before);

    // A visit of the wiki's Flake page evaluates nothing, whether or not the server runs CI.
    let evaluation = evaluate_flake(&state, viewer().await, WIKI.into(), "1".repeat(40))
        .await
        .unwrap();
    assert!(evaluation.log.unwrap().contains("wiki"));

    // A rule changed in the parent shows in the wiki.
    let shown = load(PARENT).await.unwrap();
    assert_eq!((shown.parent.as_deref(), shown.checks), (None, true));
    let mut change = form(PARENT, &shown);
    change.require_approvals = false;
    save(change).await.unwrap();
    assert_eq!(load(WIKI).await.unwrap().approvals, 0);
}

#[tokio::test]
async fn a_wiki_takes_no_collaborators() {
    let f = Fixture::new().await;
    let [parent, wiki] = [row(&f.state, PARENT).await.id, row(&f.state, WIKI).await.id];
    let collaborator = |project| project_collaborator::ActiveModel {
        id: Set(ProjectCollaboratorId::new()),
        project_id: Set(project),
        user_id: Set(f.bob.id.clone()),
        role: Set(ProjectRole::Maintainer),
        pending_invite: Set(false),
        created_at: Set(Utc::now()),
    };
    let refused = collaborator(wiki.clone())
        .insert(&f.state.db)
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains(&format!("collaborators of {PARENT}")),
        "{refused}"
    );
    let added = collaborator(parent).insert(&f.state.db).await.unwrap();
    let mut moved = added.clone().into_active_model();
    moved.project_id = Set(wiki);
    moved.update(&f.state.db).await.unwrap_err();
    let left = project_collaborator::Entity::find()
        .all(&f.state.db)
        .await
        .unwrap();
    assert_eq!(left, [added]);
}
