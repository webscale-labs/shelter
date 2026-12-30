//! Previews of proposals ([`crate::server::site_previews`]): whose commits go online, and what a maintainer
//! allows, with the real runner and a virtual machine that is none.

use bytes::Bytes;
use jj_lib::backend::CommitId;
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::pb::RefUpdate;
use shelter_proto::runner::{ClaimedJob, RunnerFileKind, RunnerJobStatus, SITE_FILE, SiteExport};
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::http::StatusCode;

use super::ci_debug::vm;
use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::runner::{FakeVm, RemoteVms, Runners, SYSTEM, Script, drv, output_of};
use super::site_deployments::{Hosted, MKDIR, hosting, passed, script};
use super::visibility::set_visibility;
use super::{
    Refusal as _, TestUser, create_project, execute, push_request, send, set_owner, update,
};
use crate::server::accounts::{self, AccountChange};
use crate::server::ci_evaluations;
use crate::server::ci_runners;
use crate::server::enums::ProjectRole::{Contributor, Maintainer};
use crate::server::enums::ProjectVisibility::{Members, Private, Public};
use crate::server::error::ApiResult;
use crate::server::proposals::file_edit::{self, FileEdit, SaveTo};
use crate::server::proposals::service;
use crate::server::query::{column, scalar};
use crate::server::site_previews;
use crate::server::sites::{HostingSettings, ProjectSites};
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProposalId, ProposalRevisionId, WorkItemId};

/// The status and the page at `/` of the preview of proposal `#number`.
async fn page(f: &ProjectFixture, listener: &Router, number: i64) -> (u16, String) {
    let label = "SELECT e.label FROM site_environments e JOIN proposals q ON q.id = e.proposal_id
                     JOIN work_items w ON w.id = q.work_item_id WHERE w.scoped_id = ?";
    let label: Option<String> = scalar(&f.state.db, label, [number.into()]).await.unwrap();
    let host = format!("{}.previews.test", label.unwrap_or("none".into()));
    let reply = send(listener, "GET", "/", &[("host", &host)], Body::empty()).await;
    let text = String::from_utf8(reply.body.to_vec()).unwrap();
    (reply.status.as_u16(), text)
}

const NOTHING: &str = "Nothing is deployed here yet.";
const NEWER: &str = "The proposal has a newer commit. Look at it first.";

/// A public project of alice with previews, whose trunk has the site `site-1`. carol is a contributor, and
/// bob an outsider.
struct Previews {
    h: Hosted,
    trunk: Bytes,
}

impl Previews {
    async fn new(path: &'static str) -> Self {
        let h = Hosted::new(path).await;
        let trunk = h.push(1, "v1", None).await;
        h.run().await;
        let f = &h.r.f;
        f.collaborate(&f.carol.user, Contributor, false).await;
        let trunk = hex::decode(trunk).unwrap().into();
        let previews = Self { h, trunk };
        assert!(previews.switch(true).await.previews);
        previews
    }

    fn f(&self) -> &ProjectFixture {
        &self.h.r.f
    }

    async fn switch(&self, on: bool) -> HostingSettings {
        let viewer = super::guard(&self.h.context, &self.h.web).await;
        let path = self.f().path.to_owned();
        let switched = site_previews::set_previews(&self.h.web, viewer, path, on).await;
        switched.unwrap()
    }

    /// A commit with `flake` on `parent`.
    fn commit(&self, seed: u8, flake: &str, parent: &Bytes) -> (Objects, Bytes) {
        let mut objects = Objects::new();
        let commit = objects.commit_files(seed, &[parent], flake, &[("flake.nix", flake)]);
        (objects, commit)
    }

    async fn push(&self, user: &TestUser, objects: Objects, moves: Vec<RefUpdate>) {
        let pushed = self
            .f()
            .push_as(user, push_request(objects.finish(), moves))
            .await;
        assert!(pushed.accepted, "{pushed:?}");
    }

    /// Pushes a commit with `flake` on trunk to `bookmark`, away from `from`.
    async fn move_to(
        &self,
        user: &TestUser,
        bookmark: &str,
        from: Option<&Bytes>,
        (seed, flake): (u8, &str),
    ) -> Bytes {
        let (objects, commit) = self.commit(seed, flake, &self.trunk);
        let moved = update(bookmark, from, Some(&commit));
        self.push(user, objects, vec![moved]).await;
        commit
    }

    async fn propose(&self, user: &TestUser, bookmark: &str) -> i64 {
        let proposal = json!({ "title": bookmark, "source": { "bookmark": bookmark } });
        let detail = self.f().propose(user, proposal).await;
        detail["proposal"]["number"].as_i64().unwrap()
    }

    /// Pushes a commit with `flake` to a new bookmark, and proposes that.
    async fn open(
        &self,
        user: &TestUser,
        bookmark: &str,
        (seed, flake): (u8, &str),
    ) -> (i64, Bytes) {
        let commit = self.move_to(user, bookmark, None, (seed, flake)).await;
        (self.propose(user, bookmark).await, commit)
    }

    async fn page(&self, number: i64) -> (u16, String) {
        page(self.f(), &self.h.listener, number).await
    }

    async fn shows(&self, number: i64, text: &str) {
        assert_eq!(self.page(number).await, (200, text.to_owned()));
    }

    /// The preview of proposal `#number`, as `user` sees it.
    async fn preview(&self, user: &TestUser, number: i64) -> Value {
        let (status, detail) = self.f().get(user, &format!("proposals/{number}")).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail["site_preview"].clone()
    }

    /// Whether the head of proposal `#number` waits for a maintainer.
    async fn waits(&self, number: i64) -> bool {
        self.preview(&self.f().bob, number).await["next"]["needs_approval"] == true
    }

    async fn approve(&self, user: &TestUser, number: i64, commit: &Bytes) -> ApiResult<()> {
        let (state, number) = (&self.f().state, i32::try_from(number).unwrap());
        let commit = hex::encode(commit);
        site_previews::approve(state, &user.user, self.f().path, number, &commit).await
    }

    async fn publish(
        &self,
        user: &TestUser,
        deployment: &Value,
        inputs: &[&str],
    ) -> ApiResult<ProjectSites> {
        let (state, id) = (&self.f().state, deployment.as_i64().unwrap());
        let inputs: Vec<String> = inputs.iter().map(|&input| input.to_owned()).collect();
        site_previews::publish(state, &user.user, self.f().path, id, &inputs).await
    }

    async fn set_state(&self, number: i64, state: &str) {
        let body = json!({ "state": state });
        let resource = format!("proposals/{number}");
        let (status, body) = self.f().patch(&self.f().alice, &resource, body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// Runs the check of `commit` of proposal `#number` again.
    async fn check_again(&self, number: i64, commit: &Bytes) {
        let row = self.f().row(number).await.unwrap();
        let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, proposal_id, proposal_number,
                       commit_id, target_system)
                   SELECT ?, 'proposal', 'again:' || count(*) || ':' || ?2, ?3, ?4, ?5, ?2 FROM sandbox_jobs";
        let values = [
            self.h.r.project.as_str().into(),
            SYSTEM.into(),
            row.proposal.id.as_str().into(),
            number.into(),
            hex::encode(commit).into(),
        ];
        execute(&self.f().state.db, sql, values).await;
    }

    async fn end(&self, job: ClaimedJob) {
        self.h.execute(&self.h.runner, job, &self.h.vm).await;
    }

    /// Gives `commit` the input `path`, a project.
    async fn pin(&self, commit: &Bytes, path: &str) {
        let sql = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
                   SELECT ?, ?, id FROM projects WHERE path = ?";
        let values = [
            self.h.r.project.as_str().into(),
            hex::encode(commit).into(),
            path.into(),
        ];
        execute(&self.f().state.db, sql, values).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_collaborators_commit_goes_online_and_one_of_an_outsider_waits() {
    let p = Previews::new("alice/web").await;
    let f = p.f();
    let (own, first) = p.open(&f.carol, "own", (2, "v2")).await;
    let (other, theirs) = p.open(&f.bob, "other", (3, "v3")).await;
    assert_eq!(
        p.h.run().await,
        [
            "check limited site-2",
            "site site-2",
            "check limited site-3",
            "site site-3"
        ]
    );
    p.shows(own, "site-2").await;
    let preview = p.preview(&f.bob, own).await;
    let url = preview["online"]["url"].as_str().unwrap();
    assert!(url.starts_with(&format!("https://web-{own}-")), "{url}");
    assert_eq!(preview["online"]["commit_id"], hex::encode(&first));
    assert_eq!(preview["next"], Value::Null);
    // Production has nothing to do with it.
    assert_eq!(p.h.production().await, Value::Null);

    assert_eq!(p.page(other).await, (404, NOTHING.to_owned()));
    let preview = p.preview(&f.bob, other).await;
    assert_eq!(preview["online"], Value::Null);
    assert_eq!(preview["next"]["commit_id"], hex::encode(&theirs));
    assert_eq!(
        (&preview["next"]["needs_approval"], &preview["can_maintain"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(p.preview(&f.alice, other).await["can_maintain"], true);
    // A contributor is no maintainer.
    for user in [&f.bob, &f.carol] {
        let refused = p.approve(user, other, &theirs).await;
        refused.refused(StatusCode::FORBIDDEN, "forbidden");
    }
    p.approve(&f.alice, other, &theirs).await.unwrap();
    p.shows(other, "site-3").await;
    assert_eq!(p.preview(&f.bob, other).await["next"], Value::Null);
    // Someone else was faster.
    p.approve(&f.alice, other, &theirs).await.unwrap();

    // The next one waits again, while the approved one is served.
    let next = p.move_to(&f.bob, "other", Some(&theirs), (4, "v4")).await;
    p.h.run().await;
    p.shows(other, "site-3").await;
    assert!(p.waits(other).await);
    let online = &p.preview(&f.bob, other).await["online"]["commit_id"];
    assert_eq!(*online, hex::encode(&theirs));
    let (_, sites) = f.get(&f.bob, "sites").await;
    let [newest, oldest] = sites["previews"].as_array().unwrap().as_slice() else {
        panic!("{sites}");
    };
    assert_eq!(
        (&newest["number"], &newest["next"]),
        (&json!(other), &json!("waiting"))
    );
    assert_eq!(
        (&oldest["url"], &oldest["next"]),
        (&json!(url), &Value::Null)
    );

    // One that leaves the site as it is changes nothing, whoever pushed it.
    p.move_to(&f.bob, "other", Some(&next), (5, "v3")).await;
    assert_eq!(p.h.run().await, ["check limited site-3"]);
    p.shows(other, "site-3").await;
    assert_eq!(p.preview(&f.bob, other).await["next"], Value::Null);
}

/// The commit that a maintainer looked at is no longer the head when they click.
#[tokio::test(flavor = "multi_thread")]
async fn an_approval_counts_for_the_commit_that_was_shown_only() {
    let p = Previews::new("alice/force").await;
    let f = p.f();
    let (number, shown) = p.open(&f.bob, "x", (2, "v2")).await;
    p.h.run().await;
    let evil = p.move_to(&f.bob, "x", Some(&shown), (3, "v3")).await;
    // Before and after the check of the new one.
    for _ in 0..2 {
        let refused = p.approve(&f.alice, number, &shown).await;
        let refused = refused.refused(StatusCode::CONFLICT, "stale_state");
        assert_eq!(refused.message, NEWER);
        assert_eq!(p.page(number).await.0, 404);
        p.h.run().await;
    }
    p.approve(&f.alice, number, &evil).await.unwrap();
    p.shows(number, "site-3").await;
    // Back to the first one, which nobody approved.
    p.push(
        &f.bob,
        Objects::new(),
        vec![update("x", Some(&evil), Some(&shown))],
    )
    .await;
    p.h.run().await;
    p.shows(number, "site-3").await;
    assert!(p.waits(number).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_role_counts_when_the_check_ends() {
    let p = Previews::new("alice/roles").await;
    let f = p.f();
    let set = async |sql: &str| p.h.sql(sql).await;
    // carol loses her role before the end, or is banned.
    let (lost, first) = p.open(&f.carol, "lost", (2, "v2")).await;
    set("UPDATE project_collaborators SET pending_invite = 1").await;
    p.h.run().await;
    assert!(p.waits(lost).await);
    // What waits doesn't go online by itself when she gets it back.
    set("UPDATE project_collaborators SET pending_invite = 0").await;
    p.h.run().await;
    assert_eq!(p.page(lost).await.0, 404);
    assert!(p.waits(lost).await);
    p.approve(&f.alice, lost, &first).await.unwrap();
    p.shows(lost, "site-2").await;

    // What was online stays when she loses it, and the next commit waits.
    let (own, second) = p.open(&f.carol, "own", (3, "v3")).await;
    p.h.run().await;
    p.shows(own, "site-3").await;
    let ban = AccountChange::Ban;
    accounts::apply(&f.state, &f.dave.user, &f.carol.user.id, ban)
        .await
        .unwrap();
    p.shows(own, "site-3").await;
    p.check_again(own, &second).await;
    p.h.run().await;
    p.shows(own, "site-3").await;
    let (banned, _) = {
        let (objects, commit) = p.commit(4, "v4", &p.trunk);
        p.push(&f.bob, objects, vec![update("late", None, Some(&commit))])
            .await;
        let pushed = "UPDATE site_pushes SET user_id = ? WHERE commit_id = ?";
        let of = [f.carol.user.id.as_str().into(), hex::encode(&commit).into()];
        execute(&f.state.db, pushed, of).await;
        (p.propose(&f.bob, "late").await, commit)
    };
    p.h.run().await;
    assert!(p.waits(banned).await);
}

/// Who pushes the commits of others vouches for them.
#[tokio::test(flavor = "multi_thread")]
async fn a_collaborator_who_pushes_an_outsiders_commits_vouches_for_them() {
    let p = Previews::new("alice/vouch").await;
    let f = p.f();
    let (number, theirs) = p.open(&f.bob, "x", (2, "v2")).await;
    p.h.run().await;
    assert!(p.waits(number).await);
    let (objects, on_top) = p.commit(3, "v3", &theirs);
    p.push(
        &f.carol,
        objects,
        vec![update("x", Some(&theirs), Some(&on_top))],
    )
    .await;
    p.h.run().await;
    p.shows(number, "site-3").await;
    // The outsider's next one is on top of hers.
    let (objects, next) = p.commit(4, "v4", &on_top);
    p.push(
        &f.bob,
        objects,
        vec![update("x", Some(&on_top), Some(&next))],
    )
    .await;
    p.h.run().await;
    p.shows(number, "site-3").await;
    assert!(p.waits(number).await);

    // The very same commit, as an anonymous proposal of hers.
    let source = json!({ "anonymous": { "head_commit_id": hex::encode(&theirs), "packs": [] } });
    let own = f
        .propose(&f.carol, json!({ "title": "own", "source": source }))
        .await;
    p.h.run().await;
    p.shows(own["proposal"]["number"].as_i64().unwrap(), "site-2")
        .await;
}

/// `proposal_revisions.actor_id` names someone with a role in each case, but nobody with a role pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_that_no_collaborator_pushed_waits_whatever_a_revision_says() {
    let p = Previews::new("alice/unknown").await;
    let f = p.f();
    // A maintainer opens a proposal from the bookmark of an outsider, whose push is the last operation.
    let theirs = p.move_to(&f.bob, "opened", None, (2, "v2")).await;
    let opened = p.propose(&f.alice, "opened").await;
    let actor = f.revisions(opened).await[0].actor_id.clone();
    assert_eq!(actor.as_ref(), Some(&f.alice.user.id));
    p.h.run().await;
    assert!(p.waits(opened).await);

    // The bookmark moves while the proposal is closed. Then nobody knows who pushed.
    p.set_state(opened, "closed").await;
    p.move_to(&f.bob, "opened", Some(&theirs), (3, "v3")).await;
    p.set_state(opened, "open").await;
    p.h.run().await;
    assert_eq!(f.revisions(opened).await.last().unwrap().actor_id, None);
    assert!(p.waits(opened).await);

    // The server writes a commit in the name of the author, on top of one of an outsider.
    let (number, own) = p.open(&f.carol, "auto", (4, "v4")).await;
    p.move_to(&f.bob, "auto", Some(&own), (5, "v5")).await;
    p.h.run().await;
    let edit = |by_hand: bool, base: CommitId| FileEdit {
        file: jj_lib::repo_path::RepoPathBuf::from_internal_string("notes.txt").unwrap(),
        base,
        contents: format!("{by_hand}\n"),
        more: Vec::new(),
        message: "update".into(),
        key: format!("{by_hand}"),
        updater: false,
        by_hand,
    };
    let (project, carol) = (f.project_path(), &f.carol.user.id);
    for by_hand in [false, true] {
        let to = SaveTo::Proposal {
            number: i32::try_from(number).unwrap(),
            to: "main".into(),
        };
        let head = f
            .revisions(number)
            .await
            .last()
            .unwrap()
            .head_commit_id
            .clone();
        let base = CommitId::try_from_hex(head).unwrap();
        file_edit::save(&f.state, carol, &project, edit(by_hand, base), to)
            .await
            .unwrap();
        let actor = f.revisions(number).await.last().unwrap().actor_id.clone();
        assert_eq!(actor.as_ref(), Some(carol));
        p.h.run().await;
        assert_eq!(p.waits(number).await, !by_hand);
    }
    p.shows(number, "site-5").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preview_ends_with_its_proposal_and_comes_back_with_it() {
    let p = Previews::new("alice/ends").await;
    let f = p.f();
    let (closed, first) = p.open(&f.bob, "closed", (2, "v2")).await;
    let (merged, _) = p.open(&f.carol, "merged", (3, "v3")).await;
    p.h.run().await;
    p.approve(&f.alice, closed, &first).await.unwrap();
    let ended = (404, "This preview has ended.".to_owned());
    p.set_state(closed, "closed").await;
    assert_eq!(p.page(closed).await, ended);
    assert_eq!(p.preview(&f.alice, closed).await, Value::Null);
    p.set_state(closed, "open").await;
    p.shows(closed, "site-2").await;
    p.set_state(closed, "draft").await;
    p.shows(closed, "site-2").await;

    // What a check builds while the proposal is closed shows once it opens again.
    p.move_to(&f.carol, "closed", Some(&first), (4, "v4")).await;
    let job = p.h.r.start(&p.h.runner).await;
    p.set_state(closed, "closed").await;
    p.end(job).await;
    assert_eq!(p.page(closed).await, ended);
    p.set_state(closed, "open").await;
    p.shows(closed, "site-4").await;

    f.require_approvals(0).await;
    let merge = format!("proposals/{merged}/merge");
    let head = f.revisions(merged).await[0].head_commit_id.clone();
    let body = json!({ "head_commit_id": head });
    let (status, body) = f.post(&f.dave, &merge, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(p.page(merged).await, ended);

    // Seven days later, it is gone.
    p.set_state(closed, "closed").await;
    let day = chrono::Duration::days(1);
    let (kept, gone) = (chrono::Utc::now() - day * 6, chrono::Utc::now() - day * 7);
    let state = &f.state;
    for (over, environments) in [(kept, 2), (gone, 1)] {
        let sql = "UPDATE proposals SET merged_at = ? WHERE state = 'merged'";
        execute(&state.db, sql, [over.into()]).await;
        site_previews::clean_up(state).await.unwrap();
        assert_eq!(p.h.count("site_environments").await, environments);
        assert_eq!(p.h.count("shelter_site_nars").await, environments);
    }
    // One that is open again stays, however old.
    execute(
        &state.db,
        "UPDATE proposals SET closed_at = ? WHERE state = 'closed'",
        [gone.into()],
    )
    .await;
    p.set_state(closed, "open").await;
    site_previews::clean_up(state).await.unwrap();
    p.shows(closed, "site-4").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_proposal_of_a_stack_has_a_preview_of_its_own() {
    let p = Previews::new("alice/stack").await;
    let f = p.f();
    let (below, first) = p.open(&f.bob, "below", (2, "v2")).await;
    let (objects, second) = p.commit(3, "v3", &first);
    p.push(&f.bob, objects, vec![update("above", None, Some(&second))])
        .await;
    let stacked =
        json!({ "title": "above", "source": { "bookmark": "above" }, "to_bookmark": "below" });
    let above = f.propose(&f.bob, stacked).await["proposal"]["number"]
        .as_i64()
        .unwrap();
    // The commit of the one below is the head of a third one, too.
    p.push(
        &f.bob,
        Objects::new(),
        vec![update("same", None, Some(&first))],
    )
    .await;
    let same = p.propose(&f.bob, "same").await;
    p.h.run().await;
    p.approve(&f.alice, below, &first).await.unwrap();
    p.shows(below, "site-2").await;
    for number in [above, same] {
        assert_eq!(p.page(number).await.0, 404);
        assert!(p.waits(number).await);
    }
    // The commit of another proposal is none of its own.
    p.approve(&f.alice, above, &first)
        .await
        .refused(StatusCode::CONFLICT, "stale_state");
    p.approve(&f.alice, above, &second).await.unwrap();
    p.approve(&f.alice, same, &first).await.unwrap();
    p.shows(above, "site-3").await;
    p.shows(same, "site-2").await;
    // Both have the same files. What takes those of one leaves the other online.
    p.set_state(same, "closed").await;
    let old = "UPDATE proposals SET closed_at = '2020-01-01T00:00:00+00:00' WHERE state = 'closed'";
    p.h.sql(old).await;
    site_previews::clean_up(&f.state).await.unwrap();
    assert_eq!(p.h.count("site_environments").await, 2);
    p.shows(below, "site-2").await;

    // A commit that a collaborator pushed for one proposal is theirs in each.
    let (own, commit) = p.open(&f.carol, "own", (4, "v4")).await;
    p.push(
        &f.bob,
        Objects::new(),
        vec![update("copy", None, Some(&commit))],
    )
    .await;
    let copy = p.propose(&f.bob, "copy").await;
    p.h.run().await;
    p.shows(own, "site-4").await;
    p.shows(copy, "site-4").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_check_or_a_second_one_shows_no_older_commit() {
    let p = Previews::new("alice/late").await;
    let f = p.f();
    let (number, first) = p.open(&f.carol, "x", (2, "v2")).await;
    let late = p.h.r.start(&p.h.runner).await;
    let second = p.move_to(&f.carol, "x", Some(&first), (3, "v3")).await;
    // Its commit is no longer the head, also before the next one has passed.
    p.end(late).await;
    assert_eq!(p.preview(&f.bob, number).await, Value::Null);
    p.h.run().await;
    p.shows(number, "site-3").await;
    // The number of a job says nothing: the old commit is checked once more, last.
    p.check_again(number, &first).await;
    p.h.run().await;
    p.shows(number, "site-3").await;

    // A second check of the same commit changes nothing, and keeps the approval.
    let theirs = p.move_to(&f.bob, "x", Some(&second), (4, "v4")).await;
    p.h.run().await;
    p.approve(&f.alice, number, &theirs).await.unwrap();
    p.check_again(number, &theirs).await;
    assert_eq!(p.h.run().await, ["check limited site-4"]);
    p.shows(number, "site-4").await;
    // Also if it brings other files, as the old ones closed, and if it fails.
    p.h.sql("UPDATE site_deployments SET store_path = 'other'")
        .await;
    p.check_again(number, &theirs).await;
    assert_eq!(p.h.run().await, ["check limited site-4", "site site-4"]);
    p.shows(number, "site-4").await;
    assert_eq!(p.h.count("site_deployments").await, 1);
    p.check_again(number, &theirs).await;
    let failing = FakeVm::new(Script {
        check: Some(RunnerJobStatus::Failed),
        ..script()
    });
    let job = p.h.r.start(&p.h.runner).await;
    p.h.execute(&p.h.runner, job, &failing).await;
    p.shows(number, "site-4").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn previews_that_are_switched_off_go_at_once() {
    let p = Previews::new("alice/off").await;
    let f = p.f();
    let (number, first) = p.open(&f.carol, "x", (2, "v2")).await;
    p.h.run().await;
    p.shows(number, "site-2").await;
    let second = p.move_to(&f.bob, "x", Some(&first), (3, "v3")).await;
    let job = p.h.r.start(&p.h.runner).await;
    assert!(!p.switch(false).await.previews);
    assert_eq!(p.page(number).await.0, 401);
    p.end(job).await;
    assert_eq!(p.preview(&f.alice, number).await, Value::Null);
    let refused = p.approve(&f.alice, number, &second).await;
    refused.refused(StatusCode::CONFLICT, "stale_state");
    for table in ["site_environments", "site_deployments", "shelter_site_nars"] {
        assert_eq!(p.h.count(table).await, 0, "{table}");
    }

    // A check that began meanwhile runs once more, as it was planned without the site.
    p.check_again(number, &second).await;
    let job = p.h.r.start(&p.h.runner).await;
    let client = p.h.r.client(&p.h.runner);
    let evaluated = script().manifests["v3"].clone();
    let planned = client.plan(&job, &evaluated.to_string()).await.unwrap();
    assert_eq!(planned.site, None);
    p.switch(true).await;
    p.h.vm.calls();
    client.complete(&job, &passed(&evaluated)).await.unwrap();
    assert_eq!(p.h.run().await, ["check limited site-3", "site site-3"]);
    assert!(p.waits(number).await);
    let running = "sandbox_jobs WHERE status IN ('queued', 'running')";
    assert_eq!(p.h.count(running).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_that_leaves_the_site_alone_has_no_preview() {
    let p = Previews::new("alice/same").await;
    let f = p.f();
    let (number, first) = p.open(&f.carol, "x", (2, "v1 and more")).await;
    assert_eq!(p.h.run().await, ["check limited app"]);
    assert_eq!(p.preview(&f.bob, number).await, Value::Null);
    assert_eq!(p.h.count("site_environments").await, 0);
    let second = p.move_to(&f.carol, "x", Some(&first), (3, "v2")).await;
    p.h.run().await;
    let url = p.preview(&f.bob, number).await["online"]["url"].clone();
    // Back to trunk's.
    let third = p
        .move_to(&f.carol, "x", Some(&second), (4, "v1 and more"))
        .await;
    p.h.run().await;
    assert_eq!(p.preview(&f.bob, number).await, Value::Null);
    assert_eq!(p.page(number).await, (404, NOTHING.to_owned()));
    assert_eq!(p.h.count("shelter_site_nars").await, 0);
    // The address stays.
    let fourth = p.move_to(&f.carol, "x", Some(&third), (5, "v3")).await;
    p.h.run().await;
    assert_eq!(p.preview(&f.bob, number).await["online"]["url"], url);

    // Without the package that trunk has.
    let fifth = p.move_to(&f.carol, "x", Some(&fourth), (6, "none")).await;
    p.h.run().await;
    let preview = p.preview(&f.bob, number).await;
    assert_eq!(
        preview["next"]["reason"],
        "The proposal has no package `site`."
    );
    assert_eq!(preview["next"]["waiting"], false);
    p.shows(number, "site-3").await;
    // The page says nothing of it once there is a newer commit.
    p.move_to(&f.carol, "x", Some(&fifth), (7, "v4")).await;
    assert_eq!(p.preview(&f.bob, number).await["next"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_maintainer_publishes_the_private_inputs_that_they_can_read() {
    let p = Previews::new("alice/inputs").await;
    let f = p.f();
    f.collaborate(&f.bob.user, Maintainer, false).await;
    for path in ["alice/lib", "alice/more"] {
        create_project(&f.app, path).await;
        set_owner(&f.state, path, &f.alice).await;
        set_visibility(&f.state, path, Private).await;
    }
    let (number, first) = p.open(&f.carol, "x", (2, "v2")).await;
    p.pin(&first, "alice/lib").await;
    // A site has no secrets, so it is no matter which runner sent it.
    let other = p.h.r.enroll(false).await;
    let job = p.h.r.start(&other).await;
    p.h.execute(&other, job, &p.h.vm).await;
    let next = async |user| p.preview(user, number).await["next"].clone();
    let waiting = next(&f.alice).await;
    assert_eq!(waiting["needs_approval"], false);
    assert_eq!(waiting["private_inputs"], json!(["alice/lib"]));
    // Who can't read it learns that there is one, but not which, and can't allow it.
    let hidden = next(&f.bob).await;
    assert_eq!(
        (&hidden["private_inputs"], &hidden["hidden_inputs"]),
        (&json!([]), &json!(true))
    );
    let id = &waiting["deployment"];
    for inputs in [&[][..], &["alice/lib"]] {
        let refused = p.publish(&f.bob, id, inputs).await;
        let refused = refused.refused(StatusCode::FORBIDDEN, "private_inputs");
        assert_eq!(
            refused.message,
            "Contains private inputs that you can't read."
        );
    }
    p.publish(&f.carol, id, &["alice/lib"])
        .await
        .refused(StatusCode::FORBIDDEN, "forbidden");
    // Approving the commit doesn't allow the input.
    p.approve(&f.bob, number, &first).await.unwrap();
    assert_eq!(p.page(number).await.0, 404);
    // Another input became private since the page showed them.
    p.publish(&f.alice, id, &[])
        .await
        .refused(StatusCode::CONFLICT, "stale_state");
    assert_eq!(p.page(number).await.0, 404);
    p.publish(&f.alice, id, &["alice/lib"]).await.unwrap();
    p.shows(number, "site-2").await;
    p.publish(&f.alice, id, &["alice/lib"])
        .await
        .refused(StatusCode::CONFLICT, "stale_state");

    // Another check of the same commit changes nothing.
    p.check_again(number, &first).await;
    p.h.run().await;
    p.shows(number, "site-2").await;
    assert_eq!(next(&f.alice).await, Value::Null);

    // The next commit waits again: carol, who pushed it, can't read the input.
    let second = p.move_to(&f.carol, "x", Some(&first), (3, "v3")).await;
    p.pin(&second, "alice/lib").await;
    p.pin(&second, "alice/more").await;
    p.h.run().await;
    p.shows(number, "site-2").await;
    let waiting = next(&f.alice).await;
    assert_eq!(
        waiting["private_inputs"],
        json!(["alice/lib", "alice/more"])
    );
    // Nobody can publish a commit that is no longer the head.
    let fourth = p.move_to(&f.carol, "x", Some(&second), (5, "v5")).await;
    let refused = p
        .publish(
            &f.alice,
            &waiting["deployment"],
            &["alice/lib", "alice/more"],
        )
        .await;
    assert_eq!(
        refused.refused(StatusCode::CONFLICT, "stale_state").message,
        NEWER
    );

    // An outsider's commit needs both words.
    execute(
        &f.state.db,
        "DELETE FROM site_pushes WHERE commit_id = ?",
        [hex::encode(&fourth).into()],
    )
    .await;
    p.pin(&fourth, "alice/more").await;
    p.h.run().await;
    let waiting = next(&f.alice).await;
    assert_eq!(waiting["needs_approval"], true);
    assert_eq!(waiting["private_inputs"], json!(["alice/more"]));
    p.publish(&f.alice, &waiting["deployment"], &["alice/more"])
        .await
        .unwrap();
    p.shows(number, "site-2").await;
    p.approve(&f.alice, number, &fourth).await.unwrap();
    p.shows(number, "site-5").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_maintainer_publishes_the_private_inputs_of_production() {
    let p = Previews::new("alice/prod").await;
    let f = p.f();
    create_project(&f.app, "alice/lib").await;
    set_owner(&f.state, "alice/lib", &f.alice).await;
    set_visibility(&f.state, "alice/lib", Private).await;
    p.h.switch(true).await.unwrap();
    p.h.run().await;
    p.h.shows("site-1").await;
    let second = p.h.push(2, "v2", Some(&hex::encode(&p.trunk))).await;
    let second = Bytes::from(hex::decode(second).unwrap());
    p.pin(&second, "alice/lib").await;
    let restrict = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input) VALUES (?, ?, 'source_fetch')";
    let of = [p.h.r.project.as_str().into(), hex::encode(&second).into()];
    execute(&f.state.db, restrict, of).await;
    p.h.run().await;
    p.h.shows("site-1").await;
    let newest = async |user| f.get(user, "sites").await.1["production"]["deployments"][0].clone();
    let hidden = newest(&f.bob).await;
    assert_eq!(
        (&hidden["privateInputs"], &hidden["hiddenInputs"]),
        (&json!([]), &json!(true))
    );
    let waiting = newest(&f.alice).await;
    let inputs = ["alice/lib", "source_fetch"];
    assert_eq!(
        (&waiting["privateInputs"], &waiting["hiddenInputs"]),
        (&json!(inputs), &json!(false))
    );
    let sites = p.publish(&f.alice, &waiting["id"], &inputs).await.unwrap();
    assert!(sites.production.unwrap().deployments[0].active);
    p.h.shows("site-2").await;
    // One that can't be told, as its project is gone, can be allowed by nobody.
    let third = p.h.push(3, "v3", Some(&hex::encode(&second))).await;
    let unknown =
        "INSERT INTO ci_restricted_inputs (project_id, commit_id, input) VALUES (?, ?, ?)";
    let gone = crate::server::typeid::ProjectId::new();
    let of = [
        p.h.r.project.as_str().into(),
        third.into(),
        gone.as_str().into(),
    ];
    execute(&f.state.db, unknown, of).await;
    p.h.run().await;
    let waiting = newest(&f.dave).await;
    assert_eq!(waiting["hiddenInputs"], true);
    let refused = p.publish(&f.dave, &waiting["id"], &[]).await;
    refused.refused(StatusCode::FORBIDDEN, "private_inputs");
    p.h.shows("site-2").await;
}

/// Who may see what the check of the commit printed may open its preview, and sees the link.
#[tokio::test(flavor = "multi_thread")]
async fn the_preview_of_a_private_project_follows_the_rule_of_ci_output() {
    let p = Previews::new("alice/private").await;
    let f = p.f();
    create_project(&f.app, "alice/lib").await;
    set_owner(&f.state, "alice/lib", &f.alice).await;
    set_visibility(&f.state, "alice/lib", Private).await;
    set_visibility(&f.state, f.path, Members).await;
    let (number, first) = p.open(&f.carol, "x", (2, "v2")).await;
    p.pin(&first, "alice/lib").await;
    p.h.run().await;
    // Not everyone can open it, so it needs nobody's word.
    assert_eq!(p.page(number).await.0, 401);
    let link = async |user| p.preview(user, number).await["online"].is_object();
    assert!(link(&f.alice).await);
    assert!(!link(&f.carol).await);
    // An outsider's commit does.
    let second = p.move_to(&f.bob, "x", Some(&first), (3, "v3")).await;
    p.h.run().await;
    assert!(p.waits(number).await);
    p.approve(&f.alice, number, &second).await.unwrap();
    assert!(link(&f.bob).await);
    // With the project, it opens to everyone.
    set_visibility(&f.state, f.path, Public).await;
    p.shows(number, "site-3").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn any_runner_builds_a_preview_and_only_one_of_several_systems() {
    let p = Previews::new("alice/runners").await;
    let f = p.f();
    let other = p.h.r.enroll(false).await;
    let intel = ["x86_64-linux".to_owned()];
    let alice = f.alice.user.id.as_str();
    let intel = ci_runners::create_runner(
        &f.state.db,
        Some(&p.h.r.project),
        "intel",
        &intel,
        &[],
        1,
        alice,
    )
    .await
    .unwrap();
    // Production is hosted on another system than this server's.
    p.h.sql(
        "INSERT INTO site_environments (project_id, label, system, created_at)
         SELECT id, 'main', 'aarch64-linux', 0 FROM projects",
    )
    .await;
    let (number, _) = p.open(&f.carol, "x", (2, "v2")).await;
    let on_intel = p.h.r.claim_for(&intel, "x86_64-linux").await.unwrap();
    let client = p.h.r.client(&intel);
    let evaluated = script().manifests["v2"].clone();
    let planned = client
        .plan(&on_intel, &evaluated.to_string())
        .await
        .unwrap();
    assert_eq!(planned.site, None);
    client
        .complete(&on_intel, &passed(&evaluated))
        .await
        .unwrap();
    assert_eq!(p.preview(&f.bob, number).await, Value::Null);

    // The other one is for all projects, and nobody trusts it.
    let job = p.h.r.start(&other).await;
    let client = p.h.r.client(&other);
    let dir = shelter_testing::temp_dir();
    let file = dir.path().join("nar");
    std::fs::write(&file, "no NAR").unwrap();
    let kind = RunnerFileKind::Site;
    client
        .upload_file(&job, kind, SITE_FILE, &file)
        .await
        .unwrap();
    let mut result = passed(&evaluated);
    result.site = Some(SiteExport::Sent {
        store_path: output_of(&drv("site-2")),
    });
    client.complete(&job, &result).await.unwrap();
    let statuses = "SELECT DISTINCT status FROM sandbox_jobs WHERE kind = 'proposal'";
    let statuses: Vec<String> = column(&f.state.db, statuses, []).await.unwrap();
    assert_eq!(statuses, ["passed"]);
    let preview = p.preview(&f.bob, number).await;
    assert!(preview["next"]["reason"].is_string(), "{preview}");
    // Another try, with a site.
    let head = f.revisions(number).await[0].head_commit_id.clone();
    p.check_again(number, &hex::decode(head).unwrap().into())
        .await;
    let job = p.h.r.start(&other).await;
    p.h.execute(&other, job, &p.h.vm).await;
    p.shows(number, "site-2").await;
}

impl Previews {
    /// Adds the previews of `count` proposals that are online, with the files of that of `#like`.
    async fn fill(&self, count: i64, like: i64) {
        let project = self.h.r.project.as_str();
        let author = self.f().alice.user.id.as_str();
        for number in 1000..1000 + count {
            let (work_item, proposal) = (WorkItemId::new(), ProposalId::new());
            let (work_item, proposal) = (work_item.as_str(), proposal.as_str());
            for (sql, values) in [
                (
                    "INSERT INTO work_items (id, project_id, scoped_id, kind, created_at)
                     VALUES (?, ?, ?, 'proposal', '2026-01-01T00:00:00Z')",
                    vec![work_item.into(), project.into(), number.into()],
                ),
                (
                    "INSERT INTO proposals (id, work_item_id, author_id, name, body, state, source_kind,
                         source_ref, to_bookmark, created_at, updated_at)
                     VALUES (?, ?, ?, 'A', '', 'draft', 'bookmark', 'main', 'main',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    vec![proposal.into(), work_item.into(), author.into()],
                ),
                (
                    "INSERT INTO proposal_revisions (id, proposal_id, version, op_seq, head_commit_id,
                         base_commit_id, trigger, created_at)
                     VALUES (?1, ?2, 1, 1, ?3, ?3, 'opened', '2026-01-01T00:00:00Z')",
                    vec![
                        ProposalRevisionId::new().as_str().into(),
                        proposal.into(),
                        hex::encode(&self.trunk).into(),
                    ],
                ),
                (
                    "INSERT INTO site_environments (project_id, proposal_id, label, system, created_at)
                     VALUES (?1, ?2, ?2, 'aarch64-linux', 0)",
                    vec![project.into(), proposal.into()],
                ),
                (
                    "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id, spa,
                         private_inputs, state, created_at)
                     SELECT e.id, 0, 'c', 's', d.nar_id, 0, '[]', 'ready', 0
                     FROM site_environments e, site_deployments d
                         JOIN site_environments o ON o.active_id = d.id
                         JOIN proposals q ON q.id = o.proposal_id
                         JOIN work_items w ON w.id = q.work_item_id
                     WHERE e.proposal_id = ? AND w.scoped_id = ?",
                    vec![proposal.into(), like.into()],
                ),
                (
                    "UPDATE site_environments SET active_id = (SELECT max(id) FROM site_deployments)
                     WHERE proposal_id = ?",
                    vec![proposal.into()],
                ),
            ] {
                execute(&self.f().state.db, sql, values).await;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_has_fifty_previews_and_those_that_are_offline_go_first() {
    let p = Previews::new("alice/many").await;
    let f = p.f();
    let (oldest, _) = p.open(&f.carol, "oldest", (2, "v2")).await;
    p.h.run().await;
    p.fill(48, oldest).await;
    let online = "site_environments WHERE active_id IS NOT NULL";
    assert_eq!(p.h.count(online).await, 49);
    // The 50th waits. The 51st replaces it, and not one that is online.
    let (waiting, _) = p.open(&f.bob, "waiting", (3, "v3")).await;
    p.h.run().await;
    assert!(p.waits(waiting).await);
    let (new, _) = p.open(&f.carol, "new", (4, "v4")).await;
    p.h.run().await;
    p.shows(new, "site-4").await;
    p.shows(oldest, "site-2").await;
    assert_eq!(p.preview(&f.bob, waiting).await, Value::Null);
    assert_eq!(p.h.count(online).await, 50);
    // One more of an outsider has no room, and says so.
    let (refused, _) = p.open(&f.bob, "refused", (5, "v5")).await;
    p.h.run().await;
    let reason = &p.preview(&f.bob, refused).await["next"]["reason"];
    assert_eq!(*reason, "The project's sites have no room for this one.");
    p.shows(oldest, "site-2").await;
    // One that goes online replaces the one built longest ago.
    let (newest, _) = p.open(&f.carol, "newest", (6, "v6")).await;
    p.h.run().await;
    p.shows(newest, "site-6").await;
    p.shows(new, "site-4").await;
    assert_eq!(p.page(oldest).await, (404, NOTHING.to_owned()));
    assert_eq!(p.h.count(online).await, 50);
    // The files that it shared with others are still there.
    assert_eq!(
        p.h.count("site_deployments d WHERE nar_id IS NOT NULL")
            .await,
        50
    );
    assert_eq!(p.h.count("shelter_site_nars").await, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_space_goes_to_what_is_online() {
    let p = Previews::new("alice/space").await;
    let f = p.f();
    p.h.switch(true).await.unwrap();
    p.h.run().await;
    let trunk = p.h.push(2, "v2", Some(&hex::encode(&p.trunk))).await;
    p.h.run().await;
    let (oldest, _) = p.open(&f.carol, "oldest", (3, "v3")).await;
    let (waiting, _) = p.open(&f.bob, "waiting", (4, "v4")).await;
    p.h.run().await;
    assert_eq!(p.h.count("shelter_site_nars").await, 4);
    // Room for four, and the new one is small. An outsider's takes that of another that waits.
    let full = async || {
        p.h.sql("UPDATE shelter_site_nars SET size = (2 << 30) / 4")
            .await
    };
    full().await;
    let (second, theirs) = p.open(&f.bob, "second", (5, "v5")).await;
    p.h.run().await;
    assert_eq!(p.preview(&f.bob, waiting).await, Value::Null);
    assert!(p.waits(second).await);
    p.shows(oldest, "site-3").await;
    let rollbacks = async || {
        p.h.production().await["deployments"]
            .as_array()
            .unwrap()
            .len()
    };
    assert_eq!(rollbacks().await, 2);
    // Once it is online, a new one takes that of the old production site, and then of the oldest preview.
    p.approve(&f.alice, second, &theirs).await.unwrap();
    full().await;
    let (third, _) = p.open(&f.carol, "third", (6, "v6")).await;
    p.h.run().await;
    assert_eq!(rollbacks().await, 1);
    p.shows(oldest, "site-3").await;
    full().await;
    let (fourth, _) = p.open(&f.carol, "fourth", (7, "v7")).await;
    p.h.run().await;
    for (number, text) in [(second, "site-5"), (third, "site-6"), (fourth, "site-7")] {
        p.shows(number, text).await;
    }
    assert_eq!(p.page(oldest).await, (404, NOTHING.to_owned()));
    p.h.shows("site-2").await;
    // An outsider's has no room among them. One of a proposal that is over makes some.
    full().await;
    let (fifth, _) = p.open(&f.bob, "fifth", (8, "v8")).await;
    p.h.run().await;
    let reason = &p.preview(&f.bob, fifth).await["next"]["reason"];
    assert_eq!(*reason, "The project's sites have no room for this one.");
    p.set_state(fourth, "closed").await;
    p.h.push(9, "v9", Some(&trunk)).await;
    p.h.run().await;
    p.h.shows("site-9").await;
    p.shows(second, "site-5").await;
    p.shows(third, "site-6").await;
}

/// Pushes trunk with one site, and proposes another one on it, which a real virtual machine builds.
async fn a_real_preview(f: &ProjectFixture, listener: &Router, run: impl AsyncFn()) {
    execute(&f.state.db, "UPDATE projects SET site_previews = 1", []).await;
    let flake = r#"{ outputs = { self }: { packages.x86_64-linux.site = derivation {
        name = "site"; system = "x86_64-linux"; builder = "/bin/sh";
        args = [ "-c" "${self}/mkdir $out; read page < ${self}/page; echo $page > $out/index.html" ];
    }; }; }"#;
    let mut objects = Objects::new();
    let mut commit = |seed: u8, parents: &[&Bytes], page: &[u8]| {
        let files: [(&str, &str, &[u8]); 3] = [
            ("100644", "flake.nix", flake.as_bytes()),
            ("100755", "mkdir", MKDIR),
            ("100644", "page", page),
        ];
        let files =
            files.map(|(mode, name, body)| (mode, name, objects.raw(ObjectKind::File, body)));
        let entries = files
            .each_ref()
            .map(|(mode, name, id)| (*mode, *name, &id[..]));
        let tree = objects.tree_entries(&entries);
        objects.commit(seed, parents, &tree, "site")
    };
    let trunk = commit(1, &[], b"trunk\n");
    let change = commit(2, &[&trunk], b"a preview from a VM\n");
    f.push_new(objects, &[("main", &trunk)]).await;
    run().await;
    f.push_new(Objects::new(), &[("x", &change)]).await;
    let proposal = json!({ "title": "x", "source": { "bookmark": "x" } });
    let detail = f.propose(&f.alice, proposal).await;
    run().await;
    let log =
        "SELECT group_concat(kind || ' ' || status || ': ' || coalesce(log, '')) FROM sandbox_jobs";
    let log: Option<String> = scalar(&f.state.db, log, []).await.unwrap();
    let number = detail["proposal"]["number"].as_i64().unwrap();
    let shown = page(f, listener, number).await;
    assert_eq!(shown, (200, "a preview from a VM\n".to_owned()), "{log:?}");
    // Nobody said that a runner for all projects may have secrets. This server may.
    let trusted = "SELECT trusted_build = (j.runner_id IS NULL) FROM site_deployments d
                       JOIN sandbox_jobs j ON j.id = d.job_id";
    let as_expected: Vec<bool> = column(&f.state.db, trusted, []).await.unwrap();
    assert_eq!(as_expected, [true]);
}

impl Previews {
    /// Starts the checks of trunk again, whose evaluation no longer counts until they end.
    async fn trunk_again(&self) {
        let (state, trunk) = (&self.f().state, hex::encode(&self.trunk));
        let project = self.f().project().await;
        ci_evaluations::start_trunk_checks(state, &project, &trunk, false)
            .await
            .unwrap();
    }

    /// Merges the head `commit` of proposal `#number`, which needs its check and no approval.
    async fn merge(&self, number: i64, commit: &Bytes) -> (StatusCode, Value) {
        let body = json!({ "head_commit_id": hex::encode(commit) });
        let merge = format!("proposals/{number}/merge");
        self.f().post(&self.f().alice, &merge, body).await
    }

    /// The status and the number of runs of each check of a proposal.
    async fn check_runs(&self) -> Vec<String> {
        let sql =
            "SELECT status || ' ' || attempt FROM sandbox_jobs WHERE kind = 'proposal' ORDER BY id";
        column(&self.f().state.db, sql, []).await.unwrap()
    }

    async fn need_checks(&self) {
        self.f().require_approvals(0).await;
        self.f()
            .configure(|row| row.trunk_merge_checks_pass = sea_orm::Set(true))
            .await;
    }
}

/// What the plan of a check says about the site holds until it ends, whatever becomes of trunk.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_leaves_the_site_alone_ends_at_its_first_pass() {
    let evaluated = script().manifests["v1 and more"].clone();
    let p = Previews::new("alice/again").await;
    let f = p.f();
    p.need_checks().await;
    let client = p.h.r.client(&p.h.runner);

    let (number, head) = p.open(&f.carol, "x", (2, "v1 and more")).await;
    let job = p.h.r.start(&p.h.runner).await;
    let plan = client.plan(&job, &evaluated.to_string()).await.unwrap();
    assert_eq!(plan.site, None);
    p.trunk_again().await;
    client.complete(&job, &passed(&evaluated)).await.unwrap();
    assert_eq!(p.preview(&f.alice, number).await, Value::Null);
    assert_eq!(p.check_runs().await, ["passed 1"]);

    // A whole check while trunk's runs again.
    let (other, _) = p.open(&f.bob, "y", (3, "v1 and more")).await;
    p.h.run().await;
    p.trunk_again().await;
    let sql = "UPDATE sandbox_jobs SET status = 'running' WHERE kind = 'trunk'";
    p.h.sql(sql).await;
    let commit = f.revisions(other).await[0].head_commit_id.clone();
    p.check_again(other, &hex::decode(commit).unwrap().into())
        .await;
    p.h.run().await;
    assert_eq!(p.preview(&f.alice, other).await, Value::Null);

    let (status, body) = p.merge(number, &head).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A part that lands by fast-forward moves the base of a check that runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_ends_at_its_first_pass_after_a_part_landed() {
    let evaluated = script().manifests["v1 and more"].clone();
    let p = Previews::new("alice/parts").await;
    let f = p.f();
    f.require_approvals(0).await;
    let mut objects = Objects::new();
    let flake = ("flake.nix", "v1 and more");
    let lower = objects.commit_files(2, &[&p.trunk], "lower", &[flake]);
    let top = objects.commit_files(3, &[&lower], "top", &[flake, ("a.txt", "a")]);
    p.push(&f.carol, objects, vec![update("x", None, Some(&top))])
        .await;
    let cuts = [super::objects::change(2)];
    let body = json!({ "title": "x", "source": { "bookmark": "x" }, "cuts": cuts });
    let detail = f.propose(&f.carol, body).await;
    let number = detail["proposal"]["number"].as_i64().unwrap();
    let job = p.h.r.start(&p.h.runner).await;
    let client = p.h.r.client(&p.h.runner);
    client.plan(&job, &evaluated.to_string()).await.unwrap();
    assert_eq!(p.merge(number, &top).await.0, StatusCode::OK);
    client.complete(&job, &passed(&evaluated)).await.unwrap();
    assert_eq!(p.preview(&f.alice, number).await, Value::Null);
    assert_eq!(p.check_runs().await, ["passed 1"]);
}

/// Two checks of the same head at once, neither of which ever brings the site.
#[tokio::test(flavor = "multi_thread")]
async fn two_checks_without_a_site_end() {
    let p = Previews::new("alice/loop").await;
    let f = p.f();
    let (number, online) = p.open(&f.carol, "x", (9, "v9")).await;
    p.h.run().await;
    let head = p.move_to(&f.carol, "x", Some(&online), (2, "v2")).await;
    p.check_again(number, &head).await;
    let evaluated = script().manifests["v2"].clone();
    let second = p.h.r.enroll(true).await;
    let mut runs = 0;
    loop {
        let mut held = Vec::new();
        for runner in [&p.h.runner, &second] {
            if let Some(job) = p.h.r.claim(runner).await {
                held.push((p.h.r.client(runner), job));
            }
        }
        if held.is_empty() {
            break;
        }
        runs += held.len();
        assert!(runs < 10, "the checks don't end");
        for (client, job) in held {
            client.complete(&job, &passed(&evaluated)).await.unwrap();
        }
    }
    p.shows(number, "site-9").await;
    let next = p.preview(&f.alice, number).await["next"].clone();
    assert_eq!(next["reason"], "The checks passed without the site.");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_leaves_no_files_of_old_previews() {
    let p = Previews::new("alice/first").await;
    let f = p.f();
    let (number, _) = p.open(&f.carol, "x", (2, "v2")).await;
    p.h.run().await;
    p.set_state(number, "closed").await;
    let files = [("index.html", crate::server::nar::testing::file(b"other"))];
    let other = super::sites::put_site(&f.state, "alice/second", Public, "web-k3f9x2ab7q", &files);
    super::sites::make_preview(&f.state, other.await).await;
    p.h.sql("UPDATE proposals SET state = 'closed', closed_at = '2020-01-01T00:00:00+00:00'")
        .await;
    let busy = async |on: bool| {
        let id = hex::encode(p.h.r.project.storage_id().as_bytes());
        let sql = format!(
            "CREATE TRIGGER busy BEFORE DELETE ON shelter_site_nars WHEN old.project_id = x'{id}'
             BEGIN SELECT raise(ABORT, 'database is locked'); END"
        );
        p.h.sql(if on { &sql } else { "DROP TRIGGER busy" }).await;
    };
    let left = async || {
        let (environments, files) = ("site_environments", "shelter_site_nars");
        (p.h.count(environments).await, p.h.count(files).await)
    };
    assert_eq!(left().await, (2, 2));
    busy(true).await;
    // The other project loses its preview all the same.
    let _ = site_previews::clean_up(&f.state).await;
    assert_eq!(left().await, (1, 1));
    // Switching previews off happens as a whole, or not.
    let viewer = super::guard(&p.h.context, &p.h.web).await;
    let off = site_previews::set_previews(&p.h.web, viewer, f.path.to_owned(), false).await;
    assert!(off.is_err());
    assert_eq!(left().await, (1, 1));
    busy(false).await;
    site_previews::clean_up(&f.state).await.unwrap();
    assert_eq!(left().await, (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn approving_what_had_to_go_says_so() {
    let p = Previews::new("alice/gone").await;
    let f = p.f();
    let (oldest, _) = p.open(&f.carol, "oldest", (2, "v2")).await;
    p.h.run().await;
    p.fill(48, oldest).await;
    let (waiting, commit) = p.open(&f.bob, "waiting", (3, "v3")).await;
    p.h.run().await;
    assert!(p.waits(waiting).await);
    p.open(&f.carol, "new", (4, "v4")).await;
    p.h.run().await;
    let refused = p.approve(&f.alice, waiting, &commit).await;
    assert_eq!(
        refused.refused(StatusCode::CONFLICT, "stale_state").message,
        "This site no longer waits. Look at the newest one."
    );
}

/// Also the first one, whose proposal has no address yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_site_that_cannot_be_stored_is_a_failed_preview() {
    let p = Previews::new("alice/full").await;
    let f = p.f();
    let full = "CREATE TRIGGER full BEFORE INSERT ON shelter_site_nars
                BEGIN SELECT raise(ABORT, 'the store is full'); END";
    p.h.sql(full).await;
    let (number, _) = p.open(&f.carol, "x", (2, "v2")).await;
    p.h.run().await;
    let next = p.preview(&f.alice, number).await["next"].clone();
    let reason = next["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("could not be stored"), "{next}");
}

/// The reason can have what the build printed.
#[tokio::test(flavor = "multi_thread")]
async fn visitors_see_that_a_preview_failed_but_not_why() {
    let p = Previews::new("alice/broken").await;
    let f = p.f();
    let (number, _) = p.open(&f.carol, "x", (2, "none")).await;
    p.h.run().await;
    let missing = "The proposal has no package `site`.";
    // bob only reads the project.
    let path = ProjectPath::parse(f.path).unwrap();
    for (viewer, reason) in [(Some(&f.bob.user), Some(missing)), (None, None)] {
        let detail = service::detail(&f.state, viewer, &path, number.try_into().unwrap());
        let next = detail.await.unwrap().site_preview.unwrap().next.unwrap();
        assert!(!next.waiting);
        assert_eq!(next.reason.as_deref(), reason);
    }
}

/// A runner that gives a word of the server's as the path of its site.
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_store_path_removes_no_deployments() {
    let p = Previews::new("alice/mark").await;
    p.h.switch(true).await.unwrap();
    p.h.run().await;
    let trunk = hex::encode(&p.trunk);
    p.h.push(3, "v3", Some(&trunk)).await;
    let mut evaluated = script().manifests["v3"].clone();
    evaluated["drv_outputs"][drv("site-3")]["out"] = Value::Null;
    let job = p.h.r.start(&p.h.runner).await;
    let client = p.h.r.client(&p.h.runner);
    client.plan(&job, &evaluated.to_string()).await.unwrap();
    let mut result = passed(&evaluated);
    result.site = Some(SiteExport::Sent {
        store_path: "trunk".into(),
    });
    client.complete(&job, &result).await.unwrap();
    p.h.shows("site-1").await;
    let production = p.h.production().await;
    let [failed, _online] = production["deployments"].as_array().unwrap().as_slice() else {
        panic!("{production}");
    };
    assert_eq!(failed["state"], "failed");
}

/// Needs what the tests of playpen-nix need, and skips itself without it.
#[tokio::test(flavor = "multi_thread")]
async fn a_preview_comes_out_of_a_real_vm() {
    let Some((mut local, runner)) = vm::local("alice/here", vm::runner).await else {
        return;
    };
    let mut remote = ProjectFixture::new("alice/there").await;
    let here = hosting(&mut local).await;
    let there = hosting(&mut remote).await;
    let r = Runners::of(remote).await;
    let vms = RemoteVms::new(&r).await;
    tokio::join!(
        a_real_preview(&local, &here, async || vm::run_jobs(&local.state, &runner)
            .await),
        a_real_preview(&r.f, &there, async || vms.run_jobs(&r).await),
    );
}
