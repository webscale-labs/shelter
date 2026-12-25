//! Inviting people to a project, their roles, and removing them.

use sea_orm::ActiveValue::Set;
use sea_orm::{ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, QueryFilter as _};
use treat::extract::{Extract, FromTreatRequest as _};
use treat::form::ValidatedForm;

use super::subprojects::create_wiki;
use super::visibility::{can_view, set_visibility, signed_in_member};
use super::{TestStore, create_project, set_owner, user_with_token};
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::collaborators::{
    self, AnswerInviteForm, CollaboratorRoleForm, InviteCollaboratorForm, LeaveProjectForm,
    RemoveCollaboratorForm,
};
use crate::server::entities::project_collaborator::{self, Entity as Collaborators};
use crate::server::entities::user;
use crate::server::enums::{ProjectRole, ProjectVisibility};
use crate::server::projects;
use crate::server::typeid::{ProjectCollaboratorId, ProjectId};

const PATH: &str = "alice/secret";

async fn add(
    state: &crate::AppState,
    project: &ProjectId,
    user: &user::Model,
    role: ProjectRole,
    pending: bool,
) -> ProjectCollaboratorId {
    let id = ProjectCollaboratorId::new();
    project_collaborator::ActiveModel {
        id: Set(id.clone()),
        project_id: Set(project.clone()),
        user_id: Set(user.id.clone()),
        role: Set(role),
        pending_invite: Set(pending),
        created_at: Set(chrono::Utc::now()),
    }
    .insert(&state.db)
    .await
    .unwrap();
    id
}

/// Calls a form RPC as the signed-in user. Success redirects, which is an error value too.
macro_rules! submit {
    ($state:expr, $context:expr, $rpc:ident, $form:expr) => {{
        let viewer = SignedIn::from_treat_request(&$context, &$state).await.unwrap();
        let form = ValidatedForm::validate($form, &$state, &$context).await.unwrap();
        let result = collaborators::$rpc(&$state, Extract::for_test(viewer), form).await;
        format!("{:?}", result.unwrap_err())
    }};
}

#[tokio::test]
async fn project_admins_manage_the_people_of_a_project() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_member(&store).await;
    let app = super::router(state.clone());
    let alice = user_with_token(&state, "alice", false).await;
    let bob = user_with_token(&state, "bob", false).await;
    create_project(&app, PATH).await;
    set_owner(&state, PATH, &alice).await;
    let wiki = format!("{PATH}+wiki");
    create_wiki(&state, PATH).await;
    set_visibility(&state, PATH, ProjectVisibility::Private).await;
    let id = projects::find_by_path(&state.db, PATH).await.unwrap().unwrap().id;
    let own = add(&state, &id, &leah, ProjectRole::Maintainer, false).await;

    let invite = async |path: &str, username: &str| {
        let id = projects::find_by_path(&state.db, path).await.unwrap().unwrap().id;
        let form = InviteCollaboratorForm {
            path: path.into(),
            project_id: id.to_string(),
            username: username.into(),
            role: ProjectRole::Contributor,
        };
        submit!(state, context, invite_collaborator, form)
    };
    let change = async |collaborator_id: &ProjectCollaboratorId, role| {
        let form = CollaboratorRoleForm {
            path: PATH.into(),
            project_id: id.to_string(),
            collaborator_id: collaborator_id.clone(),
            role,
        };
        submit!(state, context, change_collaborator_role, form)
    };
    let remove = async |collaborator_id: &ProjectCollaboratorId| {
        let form = RemoveCollaboratorForm {
            path: PATH.into(),
            project_id: id.to_string(),
            collaborator_id: collaborator_id.clone(),
        };
        submit!(state, context, remove_collaborator, form)
    };
    let list = async |path: &str| {
        let viewer = SignedIn::from_treat_request(&context, &state).await.unwrap();
        collaborators::collaborator_settings(&state, Extract::for_test(viewer), path.into())
            .await
            .unwrap()
    };

    // A maintainer sees the list and can't change it, their own role included.
    let seen = list(PATH).await.unwrap();
    assert!(!seen.can_manage);
    assert_eq!(seen.owner.unwrap().username, "alice");
    for refused in [
        invite(PATH, "bob").await,
        change(&own, ProjectRole::Admin).await,
        remove(&own).await,
    ] {
        assert!(refused.contains("Only project admins"), "{refused}");
    }

    Collaborators::update(project_collaborator::ActiveModel {
        id: Set(own.clone()),
        role: Set(ProjectRole::Admin),
        ..Default::default()
    })
    .exec(&state.db)
    .await
    .unwrap();
    for (username, code) in
        [("nobody", "unknown_user"), ("Alice", "is_owner"), ("leahadmin", "already_listed")]
    {
        let refused = invite(PATH, username).await;
        assert!(refused.contains(code), "{username}: {refused}");
    }
    assert!(list(&wiki).await.is_none());
    let refused = invite(&wiki, "bob").await;
    assert!(refused.contains("has the collaborators of its project"), "{refused}");

    // An invite gives no access before it is accepted, and can't be sent twice.
    let sent = invite(PATH, " @BOB ").await;
    assert!(sent.contains("/alice/secret/settings#collaborators"), "{sent}");
    let refused = invite(PATH, "bob").await;
    assert!(refused.contains("already_listed"), "{refused}");
    let people = list(PATH).await.unwrap().people;
    let invited = people.iter().find(|person| person.username == "bob").unwrap();
    assert!(invited.pending_invite);
    let invited = invited.id.clone();
    assert!(!can_view(&app, &bob, PATH).await);

    // A new role keeps the invite open.
    change(&invited, ProjectRole::Maintainer).await;
    let row = Collaborators::find_by_id(invited.clone()).one(&state.db).await.unwrap().unwrap();
    assert_eq!((row.role, row.pending_invite), (ProjectRole::Maintainer, true));
    let mut row: project_collaborator::ActiveModel = row.into();
    row.pending_invite = Set(false);
    row.update(&state.db).await.unwrap();
    assert!(can_view(&app, &bob, PATH).await);
    assert!(can_view(&app, &bob, &wiki).await);

    // Removing takes the access away and tells the open pages.
    let before = state.live.stamp(PATH);
    remove(&invited).await;
    assert!(state.live.stamp(PATH) > before);
    assert!(!can_view(&app, &bob, PATH).await);
    let gone = remove(&invited).await;
    assert!(gone.contains("no longer on the list"), "{gone}");

    // A person listed on another project can't be changed through this one.
    create_project(&app, "alice/other").await;
    let other = projects::find_by_path(&state.db, "alice/other").await.unwrap().unwrap().id;
    let foreign = add(&state, &other, &bob, ProjectRole::Contributor, false).await;
    for refused in [change(&foreign, ProjectRole::Admin).await, remove(&foreign).await] {
        assert!(refused.contains("no longer on the list"), "{refused}");
    }

    // Admins who remove themselves from a private project go home, as its pages are gone.
    let left = remove(&own).await;
    assert!(!left.contains("alice/secret"), "{left}");
}

#[tokio::test]
async fn an_invitee_accepts_or_declines_only_their_own_open_invite() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_member(&store).await;
    let app = super::router(state.clone());
    let bob = user_with_token(&state, "bob", false).await;
    create_project(&app, PATH).await;
    set_visibility(&state, PATH, ProjectVisibility::Private).await;
    let id = projects::find_by_path(&state.db, PATH).await.unwrap().unwrap().id;
    let answer = async |invite_id: &ProjectCollaboratorId, accept| {
        let form = AnswerInviteForm {
            invite_id: invite_id.clone(),
            accept,
        };
        submit!(state, context, answer_project_invite, form)
    };
    let invites = async || {
        let viewer = SignedIn::from_treat_request(&context, &state).await.unwrap();
        collaborators::project_invites(&state, Extract::for_test(viewer)).await.unwrap()
    };
    let role = async || projects::role_of(&state.db, &id, &leah).await.unwrap();

    let foreign = add(&state, &id, &bob, ProjectRole::Admin, true).await;
    for accept in [true, false] {
        let refused = answer(&foreign, accept).await;
        assert!(refused.contains("no longer open"), "{refused}");
    }
    assert!(invites().await.is_empty());

    let own = add(&state, &id, &leah, ProjectRole::Maintainer, true).await;
    let open = invites().await;
    assert_eq!((open.len(), open[0].path.as_str()), (1, PATH));
    assert_eq!(role().await, None);
    answer(&own, false).await;
    assert!(invites().await.is_empty());
    let refused = answer(&own, true).await;
    assert!(refused.contains("no longer open"), "{refused}");

    let own = add(&state, &id, &leah, ProjectRole::Maintainer, true).await;
    let accepted = answer(&own, true).await;
    assert!(accepted.contains("/alice/secret"), "{accepted}");
    assert_eq!(role().await, Some(ProjectRole::Maintainer));
    assert!(invites().await.is_empty());
    // An accepted invite can't be declined later.
    let refused = answer(&own, false).await;
    assert!(refused.contains("no longer open"), "{refused}");
    let rows = Collaborators::find()
        .filter(project_collaborator::Column::UserId.eq(leah.id.clone()))
        .all(&state.db)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn collaborators_leave_and_the_owner_stays() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_member(&store).await;
    let app = super::router(state.clone());
    let alice = user_with_token(&state, "alice", false).await;
    create_project(&app, PATH).await;
    set_owner(&state, PATH, &alice).await;
    create_wiki(&state, PATH).await;
    let wiki = format!("{PATH}+wiki");
    let id = projects::find_by_path(&state.db, PATH).await.unwrap().unwrap().id;
    let leave_as = async |path: &str, project_id: String| {
        let form = LeaveProjectForm {
            path: path.into(),
            project_id,
        };
        submit!(state, context, leave_project, form)
    };
    let leave = async || leave_as(PATH, id.to_string()).await;
    let leavable = async || {
        let header = projects::read_project_header(&state.db, &leah, PATH).await.unwrap();
        header.and_then(|header| header.leavable_id)
    };

    // Everyone reads the project, but only its people can leave it.
    assert_eq!(leavable().await, None);
    let refused = leave().await;
    assert!(refused.contains("not a collaborator"), "{refused}");
    let invite = add(&state, &id, &leah, ProjectRole::Admin, true).await;
    assert_eq!(leavable().await, None);
    let refused = leave().await;
    assert!(refused.contains("not a collaborator"), "{refused}");
    Collaborators::delete_by_id(invite).exec(&state.db).await.unwrap();

    // Any role leaves, to the project while they can read it.
    for (visibility, role) in [
        (ProjectVisibility::Members, ProjectRole::Contributor),
        (ProjectVisibility::Private, ProjectRole::Contributor),
        (ProjectVisibility::Private, ProjectRole::Maintainer),
        (ProjectVisibility::Private, ProjectRole::Admin),
    ] {
        set_visibility(&state, PATH, visibility).await;
        add(&state, &id, &leah, role, false).await;
        assert_eq!(leavable().await, Some(id.to_string()));
        let other = projects::find_by_path(&state.db, &wiki).await.unwrap().unwrap().id;
        let refused = leave_as(PATH, other.to_string()).await;
        assert!(refused.contains("has changed"), "{refused}");
        let refused = leave_as(&wiki, other.to_string()).await;
        assert!(refused.contains("has the collaborators of its project"), "{refused}");

        let before = state.live.stamp(PATH);
        let left = leave().await;
        let stays = visibility == ProjectVisibility::Members;
        assert_eq!(left.contains("/alice/secret"), stays, "{visibility:?} {role:?}: {left}");
        assert!(state.live.stamp(PATH) > before);
        assert_eq!(projects::role_of(&state.db, &id, &leah).await.unwrap(), None);
        for path in [PATH, &wiki] {
            let seen = access::find(&state.db, &leah.id, path).await.unwrap().is_some();
            assert_eq!(seen, stays, "{visibility:?} {path}");
        }
    }
    // It is gone now, as one that never was.
    let refused = leave().await;
    assert!(refused.contains("not found"), "{refused}");

    // The owner can't leave, even with a row among the collaborators.
    set_owner(&state, PATH, &leah).await;
    add(&state, &id, &leah, ProjectRole::Admin, false).await;
    assert_eq!(leavable().await, None);
    let refused = leave().await;
    assert!(refused.contains("You own alice/secret"), "{refused}");
    assert_eq!(Collaborators::find().all(&state.db).await.unwrap().len(), 1);
}
