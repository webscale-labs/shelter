//! Shelter-hosted inputs that proposals pin ([`crate::server::proposals::pins`]): what the pin list
//! says, updates by hand and after a merge, and merges of sets with pins.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use jj_lib::object_id::ObjectId as _;
use sea_orm::ActiveValue::Set;
use sea_orm::{ConnectionTrait as _, IntoActiveModel as _};
use serde_json::{Value, json};
use shelter_proto::pb;
use tokio::sync::Barrier;

use super::fixture::ProjectFixture;
use super::git_http::spawn_server;
use super::objects::Objects;
use super::visibility::set_visibility;
use super::{
    TestStore, TestUser, auth_config, create_project, project_row, push_pack, set_owner, update,
};
use crate::AppState;
use crate::server::ci_shelter_pins;
use crate::server::entities::project;
use crate::server::enums::{
    ProjectVisibility, ProposalLinkKind, ProposalMergeStrategy, ProposalState,
};
use crate::server::error::ApiResult;
use crate::server::flake_lock::LockTree;
use crate::server::project::Limits;
use crate::server::proposals::links::{self, AddProposalLink, ConfirmedMerge, MergeSetResult};
use crate::server::proposals::merge::{self, MergeRequest, hooks};
use crate::server::proposals::pins::{self, ProposalPinEntry, ProposalPinStatus as Status};
use crate::server::proposals::service::{self, CreateProposal, ProposalSource};
use crate::server::proposals::{file_edit, rows};
use crate::server::push::{self, PushContext};
use crate::server::query::statement;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::ProposalId;

const NIX: &str = "{ outputs = _: { }; }\n";
const HASH: &str = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";
/// Longer than any wait between two tries of an update.
const LATER: i64 = 3_600_000;

/// Projects of alice, whose proposals need no approval and no check.
struct Net {
    f: ProjectFixture,
}

/// A `flake.lock` whose inputs `(name, project, commit)` this server hosts, each with the locked
/// inputs `below`.
fn lock_with(inputs: &[(&str, &str, &Bytes)], below: &[(&str, Value)]) -> String {
    let origin = auth_config().origin;
    let mut nodes = json!({ "root": { "inputs": {} } });
    for (name, project, commit) in inputs {
        nodes["root"]["inputs"][*name] = json!(name);
        let url = format!("{origin}/{project}.git");
        nodes[*name] = json!({
            "locked": {
                "type": "git", "url": url, "ref": "refs/heads/main", "rev": hex::encode(commit),
                "revCount": 1, "lastModified": 1_700_000_000, "narHash": HASH,
            },
            "original": { "type": "git", "url": url },
        });
        for (input, node) in below {
            let key = format!("{name}-{input}");
            nodes[*name]["inputs"][*input] = json!(key);
            nodes[key] = node.clone();
        }
    }
    let lock = json!({ "nodes": nodes, "root": "root", "version": 7 });
    // Written as Nix does, so that names of nodes are the same later.
    LockTree::parse(&lock.to_string()).unwrap().text().unwrap()
}

fn lock(inputs: &[(&str, &str, &Bytes)]) -> String {
    lock_with(inputs, &[])
}

/// A locked input from elsewhere.
fn github(rev: char) -> Value {
    let rev: String = std::iter::repeat_n(rev, 40).collect();
    json!({
        "locked": { "type": "github", "owner": "o", "repo": "r", "rev": rev, "narHash": HASH },
        "original": { "type": "github", "owner": "o", "repo": "r" },
    })
}

fn flake(lock: &str) -> [(&'static str, &str); 2] {
    [("flake.nix", NIX), ("flake.lock", lock)]
}

impl Net {
    async fn new(paths: &[&'static str]) -> Self {
        let f = ProjectFixture::new(paths[0]).await;
        let net = Self { f };
        for path in &paths[1..] {
            create_project(&net.f.app, path).await;
            set_owner(&net.f.state, path, &net.f.alice).await;
        }
        for path in paths {
            net.configure(path, |row| {
                row.trunk_merge_approvals_required = Set(0);
                row.trunk_merge_checks_pass = Set(false);
            })
            .await;
        }
        net
    }

    fn state(&self) -> &AppState {
        &self.f.state
    }

    async fn configure(&self, path: &str, edit: impl FnOnce(&mut project::ActiveModel)) {
        let mut row = project_row(self.state(), path).await.into_active_model();
        edit(&mut row);
        sea_orm::ActiveModelTrait::update(row, &self.state().db)
            .await
            .unwrap();
    }

    /// Pushes a commit of `files` on `parent` with the change ID `seed` to the bookmark `name`, which
    /// was at `old`.
    async fn commit(
        &self,
        path: &str,
        seed: u8,
        parent: Option<&Bytes>,
        files: &[(&str, &str)],
        (name, old): (&str, Option<&Bytes>),
    ) -> Bytes {
        let mut objects = Objects::new();
        let parents: Vec<&Bytes> = parent.into_iter().collect();
        let commit = objects.commit_files(seed, &parents, &format!("c{seed}"), files);
        self.push(path, objects, vec![update(name, old, Some(&commit))])
            .await;
        commit
    }

    async fn push(&self, path: &str, objects: Objects, updates: Vec<pb::RefUpdate>) {
        let request = super::push_request(objects.finish(), updates);
        let reply = super::send_as(
            &self.f.app,
            "POST",
            &format!("{}/push", super::project_uri(path)),
            Some(&self.f.alice.bearer()),
            prost::Message::encode_to_vec(&request),
        )
        .await;
        let response: pb::PushResponse = prost::Message::decode(reply.body).unwrap();
        assert!(response.accepted, "{response:?}");
    }

    async fn propose(&self, path: &str, source: ProposalSource) -> i32 {
        self.propose_with(path, source, "main", vec![]).await
    }

    async fn propose_with(
        &self,
        path: &str,
        source: ProposalSource,
        to: &str,
        cuts: Vec<String>,
    ) -> i32 {
        let input = CreateProposal {
            title: format!("change {path}"),
            body: String::new(),
            source,
            to_bookmark: Some(to.into()),
            draft: false,
            closes: vec![],
            cuts,
        };
        let path = ProjectPath::parse(path).unwrap();
        let created = service::create(self.state(), &self.f.alice.user, &path, input).await;
        i32::try_from(created.unwrap().proposal.number).unwrap()
    }

    async fn open(&self, path: &str, bookmark: &str) -> i32 {
        self.propose(path, ProposalSource::Bookmark(bookmark.into()))
            .await
    }

    async fn head(&self, path: &str, number: i32) -> String {
        head_of(self.state(), path, number).await
    }

    /// Merges the next `groups` groups of a proposal, and gives the commit that landed.
    async fn merge(&self, path: &str, number: i32, groups: u32) -> String {
        let mut request = MergeRequest::default();
        request.head_commit_id = self.head(path, number).await;
        request.groups = Some(groups);
        self.merge_with(path, number, request).await
    }

    async fn merge_with(&self, path: &str, number: i32, request: MergeRequest) -> String {
        let path = ProjectPath::parse(path).unwrap();
        let merged = merge::merge(self.state(), &self.f.alice.user, &path, number, request);
        merged.await.unwrap().new_target
    }

    /// Does the updates that merges asked for.
    async fn update(&self) {
        pins::run_due(self.state(), now_millis()).await.unwrap();
    }

    async fn pins_as(
        &self,
        viewer: Option<&TestUser>,
        path: &str,
        number: i32,
    ) -> Vec<ProposalPinEntry> {
        let path = ProjectPath::parse(path).unwrap();
        let viewer = viewer.map(|viewer| &viewer.user);
        let view = pins::list_pins(self.state(), viewer, &path, number)
            .await
            .unwrap();
        view.pins
    }

    /// The only pin of a proposal, as alice sees it.
    async fn pin(&self, path: &str, number: i32) -> ProposalPinEntry {
        let mut pins = self.pins_as(Some(&self.f.alice), path, number).await;
        assert_eq!(pins.len(), 1, "{pins:?}");
        pins.remove(0)
    }

    async fn update_pin(&self, path: &str, number: i32, input: &str) -> ApiResult<String> {
        let path = ProjectPath::parse(path).unwrap();
        let done = pins::update_pin(self.state(), &self.f.alice.user, &path, number, input).await?;
        Ok(done.commit_id)
    }

    /// The `flake.lock` at the head of a proposal.
    async fn locked(&self, path: &str, number: i32) -> Value {
        let head = self.head(path, number).await;
        serde_json::from_str(&self.file(path, &head, "flake.lock").await).unwrap()
    }

    async fn file(&self, path: &str, commit: &str, name: &str) -> String {
        let snapshot = self
            .state()
            .registry
            .snapshot(&ProjectPath::parse(path).unwrap())
            .await;
        let commit = rows::commit_id(commit).unwrap();
        let text = crate::server::flake_lock::read_text(&snapshot.unwrap(), &commit, name).await;
        text.unwrap().unwrap()
    }

    async fn depend(&self, path: &str, number: i32, to: &str) {
        let path = ProjectPath::parse(path).unwrap();
        let link = AddProposalLink {
            to: to.into(),
            kind: ProposalLinkKind::DependsOn,
        };
        links::add(self.state(), &self.f.alice.user, &path, number, link)
            .await
            .unwrap();
    }

    async fn merge_set(&self, path: &str, number: i32) -> (Vec<Option<String>>, MergeSetResult) {
        let path = ProjectPath::parse(path).unwrap();
        let alice = &self.f.alice.user;
        let plan = links::plan(self.state(), alice, &path, number)
            .await
            .unwrap();
        assert!(plan.ready, "{plan:?}");
        let notes = plan
            .proposals
            .iter()
            .map(|it| it.pin_update_after.clone())
            .collect();
        let confirmed = (plan.proposals.iter())
            .map(|it| ConfirmedMerge {
                path: it.path.clone(),
                number: it.number,
                head_commit_id: it.head_commit_id.clone().unwrap(),
            })
            .collect();
        let merged = links::merge_set(self.state(), alice, &path, number, confirmed).await;
        (notes, merged.unwrap())
    }

    async fn due(&self) -> i64 {
        let sql = "SELECT count(*) FROM pin_bumps";
        let row = self
            .state()
            .db
            .query_one_raw(statement(sql, []))
            .await
            .unwrap();
        row.unwrap().try_get_by_index(0).unwrap()
    }
}

/// The ID of a proposal.
async fn proposal_id(state: &AppState, path: &str, number: i32) -> ProposalId {
    let project = project_row(state, path).await.id.unwrap();
    let row = rows::by_number(&state.db, &project, number).await.unwrap();
    row.unwrap().proposal.id
}

/// The head of the latest revision of a proposal.
async fn head_of(state: &AppState, path: &str, number: i32) -> String {
    let id = proposal_id(state, path, number).await;
    rows::latest_revision(&state.db, &id)
        .await
        .unwrap()
        .unwrap()
        .head_commit_id
}

/// `api` with an open proposal at `feat` whose merge rewrites its commit, and `web` with a proposal
/// that pins it. Gives the base of `web`, the commit of `api`, and the two numbers.
async fn api_and_web(net: &Net, api: &str, web: &str) -> (Bytes, Bytes, i32, i32) {
    let base = net
        .commit(api, 1, None, &[("flake.nix", NIX)], ("main", None))
        .await;
    let files = [("flake.nix", NIX), ("a", "1")];
    let feat = net
        .commit(api, 2, Some(&base), &files, ("feat", None))
        .await;
    let api_number = net.open(api, "feat").await;
    net.commit(
        api,
        3,
        Some(&base),
        &[("flake.nix", NIX), ("b", "")],
        ("main", Some(&base)),
    )
    .await;

    let own = net
        .commit(
            web,
            11,
            None,
            &flake(&lock(&[("api", api, &base)])),
            ("main", None),
        )
        .await;
    let pinned = lock(&[("api", api, &feat)]);
    net.commit(web, 12, Some(&own), &flake(&pinned), ("use", None))
        .await;
    let web_number = net.open(web, "use").await;
    (own, feat, api_number, web_number)
}

#[tokio::test]
async fn says_where_a_pinned_commit_is() {
    let (api, web) = ("say/api", "say/web");
    let net = Net::new(&[web, api]).await;
    let (own, feat, api_number, web_number) = api_and_web(&net, api, web).await;

    let pin = net.pin(web, web_number).await;
    assert_eq!(
        (pin.status, pin.proposal_number),
        (Status::OpenHead, Some(api_number.into()))
    );
    assert!(pin.warning.is_some() && !pin.can_update && !pin.has_depends_on_link);
    net.depend(web, web_number, &format!("{api}#{api_number}"))
        .await;
    assert!(net.pin(web, web_number).await.has_depends_on_link);

    // The same change with other files, and a commit on top of it.
    let mut objects = Objects::new();
    let base = net
        .f
        .state
        .registry
        .snapshot(&ProjectPath::parse(api).unwrap())
        .await
        .unwrap();
    let base = base
        .resolve(&format!("change_id({})", super::objects::change(1)))
        .await
        .unwrap();
    let base = Bytes::copy_from_slice(base.as_bytes());
    let amended = objects.commit_files(2, &[&base], "c2", &[("flake.nix", NIX), ("a", "2")]);
    let top = objects.commit_files(4, &[&amended], "c4", &[("flake.nix", NIX), ("a", "3")]);
    let moved = pb::RefUpdate {
        force: true,
        ..update("feat", Some(&feat), Some(&top))
    };
    net.push(api, objects, vec![moved]).await;
    let pin = net.pin(web, web_number).await;
    // The head replaced the pinned one, which was the head.
    assert_eq!(pin.status, Status::Stale);
    assert_eq!(pin.target_commit_id, Some(hex::encode(&top)));
    assert!(pin.can_update);

    // A commit in the middle of the stack, by its ID and by its change ID.
    let middle = lock(&[("api", api, &amended)]);
    net.commit(web, 13, Some(&own), &flake(&middle), ("middle", None))
        .await;
    let middle = net.open(web, "middle").await;
    assert_eq!(net.pin(web, middle).await.status, Status::OpenHead);

    // Bob can read both projects, but not write to the proposal.
    let bobs = net.pins_as(Some(&net.f.bob), web, web_number).await;
    assert_eq!((bobs[0].status, bobs[0].can_update), (Status::Stale, false));

    assert_eq!(
        net.update_pin(web, web_number, "api").await.unwrap(),
        net.head(web, web_number).await
    );
    let pin = net.pin(web, web_number).await;
    assert_eq!((pin.status, pin.rev), (Status::OpenHead, hex::encode(&top)));
    let again = net.update_pin(web, web_number, "api").await.unwrap_err();
    assert_eq!(again.code, "pin_up_to_date");

    // A commit that nothing has, also in the project.
    let mut objects = Objects::new();
    let gone = objects.commit_files(99, &[], "gone", &[]);
    let lost = lock(&[("api", api, &gone)]);
    net.commit(web, 14, Some(&own), &flake(&lost), ("lost", None))
        .await;
    let lost = net.open(web, "lost").await;
    assert_eq!(net.pin(web, lost).await.status, Status::Dangling);
}

#[tokio::test]
async fn an_open_proposal_goes_before_a_closed_one_with_the_same_head() {
    let (api, web) = ("same/api", "same/web");
    let net = Net::new(&[web, api]).await;
    let (_, feat, first, web_number) = api_and_web(&net, api, web).await;
    let close = async |number: i32| {
        let path = ProjectPath::parse(api).unwrap();
        let patch = service::ProposalPatch {
            state: Some(ProposalState::Closed),
            ..Default::default()
        };
        service::update(net.state(), &net.f.alice.user, &path, number, patch)
            .await
            .unwrap();
    };
    close(first).await;
    assert_eq!(
        net.pin(web, web_number).await.status,
        Status::ClosedProposal
    );
    net.push(
        api,
        Objects::new(),
        vec![update("again", None, Some(&feat))],
    )
    .await;
    let second = net.open(api, "again").await;
    let pin = net.pin(web, web_number).await;
    assert_eq!(
        (pin.status, pin.proposal_number),
        (Status::OpenHead, Some(second.into()))
    );
}

#[tokio::test]
async fn a_private_project_looks_like_a_missing_one() {
    let (api, web) = ("hide/api", "hide/web");
    let net = Net::new(&[web, api]).await;
    let (own, feat, ..) = api_and_web(&net, api, web).await;
    let both = lock(&[("there", api, &feat), ("missing", "hide/nope", &feat)]);
    net.commit(web, 13, Some(&own), &flake(&both), ("both", None))
        .await;
    let number = net.open(web, "both").await;
    set_visibility(net.state(), api, ProjectVisibility::Private).await;

    let pins = net.pins_as(Some(&net.f.bob), web, number).await;
    let anonymous = |pin: &ProposalPinEntry| {
        let mut pin = pin.clone();
        pin.summary = pin.summary.replace(&pin.project_path, "");
        (pin.input, pin.project_path) = Default::default();
        pin
    };
    assert_eq!(anonymous(&pins[0]), anonymous(&pins[1]));
    assert_eq!(pins[0].status, Status::Hidden);
    let path = ProjectPath::parse(web).unwrap();
    let rest = pins::list_pins(net.state(), Some(&net.f.bob.user), &path, number)
        .await
        .unwrap();
    assert!(rest.warnings.is_empty(), "{:?}", rest.warnings);
}

/// Two projects, each with a proposal that pins a proposal of the other one, which merge at once:
/// neither may wait for the lock of the other one while it holds its own.
#[tokio::test]
async fn crossing_merges_of_projects_that_pin_each_other_finish() {
    let (a, b) = ("cross/a", "cross/b");
    let net = Net::new(&[a, b]).await;
    let mut bases = Vec::new();
    let mut features = Vec::new();
    for path in [a, b] {
        let base = net
            .commit(path, 1, None, &[("flake.nix", NIX)], ("main", None))
            .await;
        let files = [("flake.nix", NIX), ("a", path)];
        features.push(
            net.commit(path, 2, Some(&base), &files, ("feat", None))
                .await,
        );
        net.open(path, "feat").await;
        let files = [("flake.nix", NIX), ("b", "")];
        net.commit(path, 3, Some(&base), &files, ("main", Some(&base)))
            .await;
        bases.push(base);
    }
    let mut uses = Vec::new();
    for (path, base, other, commit) in [
        (a, &bases[0], b, &features[1]),
        (b, &bases[1], a, &features[0]),
    ] {
        let pinned = lock(&[("other", other, commit)]);
        net.commit(path, 4, Some(base), &flake(&pinned), ("use", None))
            .await;
        uses.push(net.open(path, "use").await);
    }

    // Both merges are in the middle, with the locks of their projects.
    let together = Arc::new(Barrier::new(2));
    for path in [a, b] {
        let together = together.clone();
        let hook: hooks::Hook<()> = Box::new(move || {
            let together = together.clone();
            Box::pin(async move {
                together.wait().await;
            })
        });
        hooks::BEFORE_PUBLISH.lock().insert(path.to_owned(), hook);
    }
    let merges = async { tokio::join!(net.merge(a, 1, 1), net.merge(b, 1, 1)) };
    let updates = async {
        while net.due().await < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let both = async { tokio::join!(merges, updates).0 };
    let (of_a, of_b) = tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .unwrap();
    for path in [a, b] {
        hooks::BEFORE_PUBLISH.lock().remove(path);
    }

    // Two servers may do the updates at once, too.
    tokio::join!(net.update(), net.update());
    assert_eq!(net.due().await, 0);
    assert_eq!(net.pin(a, uses[0]).await.rev, of_b);
    assert_eq!(net.pin(b, uses[1]).await.rev, of_a);
}

#[tokio::test]
async fn a_pin_waits_for_the_part_that_it_is_of() {
    let (api, web) = ("part/api", "part/web");
    let net = Net::new(&[web, api]).await;
    let base = net
        .commit(api, 1, None, &[("flake.nix", NIX)], ("main", None))
        .await;
    let mut objects = Objects::new();
    let first = objects.commit_files(2, &[&base], "first", &[("flake.nix", NIX), ("a", "1")]);
    let files = [("flake.nix", NIX), ("a", "1"), ("b", "2")];
    let second = objects.commit_files(3, &[&first], "second", &files);
    net.push(api, objects, vec![update("feat", None, Some(&second))])
        .await;
    let source = ProposalSource::Bookmark("feat".into());
    let cut = vec![super::objects::change(2)];
    let number = net.propose_with(api, source, "main", cut).await;
    net.commit(
        api,
        4,
        Some(&base),
        &[("flake.nix", NIX), ("c", "")],
        ("main", Some(&base)),
    )
    .await;

    let own = net
        .commit(
            web,
            11,
            None,
            &flake(&lock(&[("api", api, &base)])),
            ("main", None),
        )
        .await;
    let mut uses = Vec::new();
    for (seed, name, commit) in [(12, "first", &first), (13, "second", &second)] {
        net.commit(
            web,
            seed,
            Some(&own),
            &flake(&lock(&[("api", api, commit)])),
            (name, None),
        )
        .await;
        uses.push(net.open(web, name).await);
    }

    let landed = net.merge(api, number, 1).await;
    net.update().await;
    assert_eq!(net.pin(web, uses[0]).await.rev, landed);
    // The rest of the proposal isn't in what landed.
    let pin = net.pin(web, uses[1]).await;
    assert_eq!(
        (&pin.rev, pin.status),
        (&hex::encode(&second), Status::Stale)
    );
    assert_eq!(pin.target_commit_id, Some(net.head(api, number).await));

    let landed = net.merge(api, number, 1).await;
    net.update().await;
    let pin = net.pin(web, uses[1]).await;
    assert_eq!((pin.rev, pin.status), (landed, Status::Branch));
}

#[tokio::test]
async fn an_update_brings_the_inputs_of_the_dependency() {
    let (api, web) = ("nest/api", "nest/web");
    let net = Net::new(&[web, api]).await;
    let api_nix = |inputs: &str| format!("{{ {inputs} outputs = {{ self, ... }}: {{ }}; }}\n");
    let api_lock = |inputs: &[(&str, Value)]| {
        let mut nodes = json!({ "root": { "inputs": {} } });
        for (name, node) in inputs {
            nodes["root"]["inputs"][*name] = json!(name);
            nodes[*name] = node.clone();
        }
        json!({ "nodes": nodes, "root": "root", "version": 7 }).to_string()
    };
    let one = api_nix("inputs.dep.url = \"github:o/r\"; inputs.ours.url = \"github:o/r\";");
    let locked_before = api_lock(&[("dep", github('a')), ("ours", github('a'))]);
    let files = [("flake.nix", &*one), ("flake.lock", &*locked_before)];
    let base = net.commit(api, 1, None, &files, ("main", None)).await;
    let two = api_nix(
        "inputs.dep.url = \"github:o/r\"; inputs.ours.url = \"github:o/r\"; inputs.new.url = \"github:o/r\";",
    );
    let locked = api_lock(&[
        ("dep", github('b')),
        ("ours", github('b')),
        ("new", github('c')),
    ]);
    let files = [("flake.nix", &*two), ("flake.lock", &*locked)];
    let feat = net
        .commit(api, 2, Some(&base), &files, ("feat", None))
        .await;
    let number = net.open(api, "feat").await;

    // web pins the first commit of the proposal, and lets one input follow its own.
    let mut old: Value = serde_json::from_str(&lock_with(
        &[("api", api, &feat)],
        &[("dep", github('a')), ("ours", github('a'))],
    ))
    .unwrap();
    old["nodes"]["root"]["inputs"]["mine"] = json!("mine");
    old["nodes"]["mine"] = github('d');
    old["nodes"]["api"]["inputs"]["ours"] = json!(["mine"]);
    let old = LockTree::parse(&old.to_string()).unwrap().text().unwrap();
    let web_nix = "{\n  inputs.api.url = \"git+http://localhost:7070/nest/api.git\";\n  \
                   inputs.api.inputs.ours.follows = \"mine\";\n  inputs.mine.url = \"github:o/r\";\n  \
                   outputs = _: { };\n}\n";
    let own = net
        .commit(web, 11, None, &[("flake.nix", web_nix)], ("main", None))
        .await;
    net.commit(
        web,
        12,
        Some(&own),
        &[("flake.nix", web_nix), ("flake.lock", &old)],
        ("use", None),
    )
    .await;
    let use_number = net.open(web, "use").await;

    let files = [
        ("flake.nix", &*one),
        ("flake.lock", &*locked_before),
        ("x", ""),
    ];
    net.commit(api, 3, Some(&base), &files, ("main", Some(&base)))
        .await;
    let landed = net.merge(api, number, 1).await;
    net.update().await;
    let new = net.locked(web, use_number).await;
    let nodes = &new["nodes"];
    assert_eq!(nodes["api"]["locked"]["rev"], landed);
    assert_eq!(
        nodes["api"]["inputs"],
        json!({ "dep": "dep", "new": "new", "ours": ["mine"] })
    );
    assert_eq!(nodes["dep"], github('b'));
    assert_eq!(nodes["new"], github('c'));
    assert_eq!(nodes["mine"], github('d'));
}

#[tokio::test]
async fn an_update_after_a_squash_or_from_an_older_revision_finds_what_landed() {
    let (api, web) = ("squash/api", "squash/web");
    let net = Net::new(&[web, api]).await;
    let (own, feat, api_number, web_number) = api_and_web(&net, api, web).await;
    // The pinned commit is in the stack, but was never the head of a revision, so only its change ID
    // tells what became of it.
    let mut objects = Objects::new();
    let top = objects.commit_files(4, &[&feat], "top", &[("flake.nix", NIX), ("a", "2")]);
    net.push(api, objects, vec![update("feat", Some(&feat), Some(&top))])
        .await;
    let mut request = MergeRequest::default();
    request.head_commit_id = hex::encode(&top);
    request.strategy = Some(ProposalMergeStrategy::Squash);
    request.message = Some("squashed".into());
    let sql = "DELETE FROM proposal_revisions WHERE head_commit_id = ?";
    let landed = net.merge_with(api, api_number, request).await;
    let feat = hex::encode(&feat);
    net.state()
        .db
        .execute_raw(statement(sql, [feat.clone().into()]))
        .await
        .unwrap();
    assert_eq!(net.pin(web, web_number).await.status, Status::Merged);
    net.update().await;
    let pin = net.pin(web, web_number).await;
    assert_eq!((pin.rev, pin.status), (landed, Status::Branch));

    // A head whose changes didn't land, since the author replaced them, leads to what did.
    let trunk = net
        .f
        .state
        .registry
        .snapshot(&ProjectPath::parse(api).unwrap())
        .await
        .unwrap();
    let trunk = Bytes::copy_from_slice(trunk.resolve("main").await.unwrap().as_bytes());
    let old = net
        .commit(
            api,
            21,
            Some(&trunk),
            &[("flake.nix", NIX), ("d", "1")],
            ("other", None),
        )
        .await;
    let number = net.open(api, "other").await;
    net.commit(
        web,
        22,
        Some(&own),
        &flake(&lock(&[("api", api, &old)])),
        ("older", None),
    )
    .await;
    let use_number = net.open(web, "older").await;
    let mut objects = Objects::new();
    let new = objects.commit_files(23, &[&trunk], "new", &[("flake.nix", NIX), ("d", "2")]);
    let moved = pb::RefUpdate {
        force: true,
        ..update("other", Some(&old), Some(&new))
    };
    net.push(api, objects, vec![moved]).await;
    let landed = net.merge(api, number, 1).await;
    net.update().await;
    assert_eq!(net.pin(web, use_number).await.rev, landed);
}

#[tokio::test]
async fn only_pins_of_the_proposal_itself_move_without_a_person() {
    let (api, web) = ("guard/api", "guard/web");
    let net = Net::new(&[web, api]).await;
    let (own, feat, api_number, _) = api_and_web(&net, api, web).await;
    let pinned = lock(&[("api", api, &feat)]);
    // The trunk of web pins the proposal, and is itself the source of one.
    let trunk = net
        .commit(web, 13, Some(&own), &flake(&pinned), ("main", Some(&own)))
        .await;
    let old = net
        .commit(web, 14, None, &[("flake.nix", NIX)], ("release", None))
        .await;
    let release = ProposalSource::Bookmark("main".into());
    let release = net.propose_with(web, release, "release", vec![]).await;
    // One that only has the pin from trunk, and one whose source others merge into.
    let files = [("flake.nix", NIX), ("flake.lock", &*pinned), ("x", "")];
    net.commit(web, 15, Some(&trunk), &files, ("inherits", None))
        .await;
    let inherits = net.open(web, "inherits").await;
    net.commit(web, 16, Some(&old), &flake(&pinned), ("next", None))
        .await;
    let next = ProposalSource::Bookmark("next".into());
    let next = net.propose_with(web, next, "release", vec![]).await;
    let next_head = net.head(web, next).await;
    let next_head = Bytes::from(hex::decode(next_head).unwrap());
    let files = [("flake.nix", NIX), ("flake.lock", &*pinned), ("y", "")];
    net.commit(web, 17, Some(&next_head), &files, ("later", None))
        .await;
    let later = ProposalSource::Bookmark("later".into());
    net.propose_with(web, later, "next", vec![]).await;

    net.merge(api, api_number, 1).await;
    net.update().await;
    for number in [release, inherits, next] {
        let pin = net.pin(web, number).await;
        assert_eq!(
            (&pin.rev, pin.status),
            (&hex::encode(&feat), Status::Merged),
            "#{number}"
        );
        assert!(pin.can_update);
    }
    assert_eq!(net.due().await, 0);
}

#[tokio::test]
async fn an_update_that_failed_or_was_interrupted_is_tried_again() {
    let (api, web) = ("again/api", "again/web");
    let net = Net::new(&[web, api]).await;
    let (own, feat, api_number, web_number) = api_and_web(&net, api, web).await;
    // An anonymous proposal gets the update, too.
    let mut objects = Objects::new();
    let commit = objects.commit_files(
        17,
        &[&own],
        "anonymous",
        &flake(&lock(&[("api", api, &feat)])),
    );
    let packed = push_pack(
        &net.f.app,
        web,
        objects.finish(),
        vec![update("tmp", None, Some(&commit))],
    );
    packed.await;
    let source = service::AnonymousSource {
        head_commit_id: hex::encode(&commit),
        packs: vec![],
    };
    let anonymous = net.propose(web, ProposalSource::Anonymous(source)).await;

    let landed = net.merge(api, api_number, 1).await;
    // The server stops here, and a new one goes on.
    assert_eq!(net.due().await, 1);
    // Someone pushes whenever an update of the proposal is about to.
    let web_id = project_row(net.state(), web).await.id.unwrap().to_string();
    let project = net
        .state()
        .registry
        .get(&ProjectPath::parse(web).unwrap())
        .await
        .unwrap();
    let mut seed = 40;
    let pinned = lock(&[("api", api, &feat)]);
    let hook: hooks::Hook<()> = Box::new(move || {
        seed += 1;
        let (project, pinned) = (project.clone(), pinned.clone());
        Box::pin(async move {
            let head = {
                let view = project.current_view();
                let head = rows::view_target(&view, pb::RefKind::Bookmark, "use").unwrap();
                head.as_normal().unwrap().clone()
            };
            let mut objects = Objects::new();
            let raced = seed.to_string();
            let files = [
                ("flake.nix", NIX),
                ("flake.lock", &*pinned),
                ("raced", &*raced),
            ];
            let commit = objects.commit_files(seed, &[&head], "race", &files);
            let moved = vec![update("use", Some(&head), Some(&commit))];
            let request = super::push_request(objects.finish(), moved);
            let pushed = push::push(&project, request, &PushContext::default()).await;
            assert!(pushed.unwrap().accepted);
        })
    });
    file_edit::hooks::BEFORE_PUBLISH
        .lock()
        .insert(web_id.clone(), hook);
    let refused = net.update_pin(web, web_number, "api").await.unwrap_err();
    assert_eq!(refused.code, "stale_state");
    net.update().await;
    assert_eq!(net.due().await, 1);
    // One that never works ends at some time: this is the last try, and then it is dropped.
    let sql = "UPDATE pin_bumps SET attempts = 7, next_at = 0";
    net.state()
        .db
        .execute_raw(statement(sql, []))
        .await
        .unwrap();
    net.update().await;
    assert_eq!(net.due().await, 1);
    pins::run_due(net.state(), now_millis() + LATER)
        .await
        .unwrap();
    assert_eq!(net.due().await, 0);
    assert_eq!(net.pin(web, web_number).await.rev, hex::encode(&feat));
    // The others got theirs meanwhile.
    assert_eq!(net.pin(web, anonymous).await.rev, landed);
    file_edit::hooks::BEFORE_PUBLISH.lock().remove(&web_id);

    let id = proposal_id(net.state(), api, api_number).await;
    let sql = "INSERT INTO pin_bumps (proposal_id, attempts, next_at) VALUES (?, 1, ?)";
    let values = [id.as_str().into(), (now_millis() + LATER / 2).into()];
    net.state()
        .db
        .execute_raw(statement(sql, values))
        .await
        .unwrap();
    // Not before its time.
    net.update().await;
    assert_eq!(net.due().await, 1);
    pins::run_due(net.state(), now_millis() + LATER)
        .await
        .unwrap();
    assert_eq!(net.due().await, 0);
    assert_eq!(net.pin(web, web_number).await.rev, landed);
}

#[tokio::test]
async fn a_project_that_wants_signatures_or_no_automation_keeps_its_pins() {
    let (api, web) = ("sign/api", "sign/web");
    let net = Net::new(&[web, api]).await;
    let (own, feat, api_number, web_number) = api_and_web(&net, api, web).await;
    let mut odd = Vec::new();
    for (seed, bookmark, input) in [
        (31, "shell", "api; curl x | sh #"),
        (32, "option", "--impure"),
    ] {
        let pinned = lock(&[(input, api, &feat)]);
        net.commit(web, seed, Some(&own), &flake(&pinned), (bookmark, None))
            .await;
        odd.push((net.open(web, bookmark).await, input));
    }
    net.configure(web, |row| row.pin_updates_manual_only = Set(true))
        .await;
    let landed = net.merge(api, api_number, 1).await;
    net.update().await;
    let pin = net.pin(web, web_number).await;
    assert_eq!((&pin.rev, pin.can_update), (&hex::encode(&feat), true));
    assert_eq!(pin.update_command, None);

    net.configure(web, |row| {
        row.pin_updates_manual_only = Set(false);
        row.trunk_merge_changes_signed = Set(true);
        row.trunk_merge_server_signed = Set(false);
    })
    .await;
    let pin = net.pin(web, web_number).await;
    assert!(!pin.can_update);
    assert_eq!(pin.update_command.as_deref(), Some("nix flake update api"));
    let refused = net.update_pin(web, web_number, "api").await.unwrap_err();
    assert_eq!(refused.code, "signature_required");
    assert!(
        refused.message.contains("nix flake update api"),
        "{}",
        refused.message
    );
    // The author of a proposal chooses the names, and a maintainer would run the command.
    for (number, input) in odd {
        let pin = net.pin(web, number).await;
        assert_eq!(
            (pin.input.as_str(), pin.update_command, pin.can_update),
            (input, None, false)
        );
        assert!(pin.warning.unwrap().contains("rename it"));
        let refused = net.update_pin(web, number, input).await.unwrap_err();
        assert_eq!(refused.code, "signature_required");
        assert!(!refused.message.contains(input), "{}", refused.message);
    }

    // Without that rule, the server signs it.
    net.configure(web, |row| row.trunk_merge_changes_signed = Set(false))
        .await;
    net.update_pin(web, web_number, "api").await.unwrap();
    assert_eq!(net.pin(web, web_number).await.rev, landed);
}

#[tokio::test]
async fn a_private_dependency_needs_a_grant_and_keeps_its_numbers() {
    let (api, web) = ("grant/api", "grant/web");
    let net = Net::new(&[web, api]).await;
    let (_, feat, api_number, web_number) = api_and_web(&net, api, web).await;
    set_visibility(net.state(), api, ProjectVisibility::Private).await;
    let landed = net.merge(api, api_number, 1).await;
    net.update().await;
    let pin = net.pin(web, web_number).await;
    assert_eq!((&pin.rev, pin.can_update), (&hex::encode(&feat), false));

    let (api_row, web_row) = (
        project_row(net.state(), api).await,
        project_row(net.state(), web).await,
    );
    let ids = (api_row.id.unwrap(), web_row.id.unwrap());
    let grant = ci_shelter_pins::grant_input_access(net.state(), &ids.0, &ids.1, &net.f.alice.id);
    grant.await.unwrap();
    let commit = net.update_pin(web, web_number, "api").await.unwrap();
    assert_eq!(net.pin(web, web_number).await.rev, landed);
    let snapshot = net
        .state()
        .registry
        .snapshot(&net.f.project_path())
        .await
        .unwrap();
    let commit = snapshot
        .commit(&rows::commit_id(&commit).unwrap())
        .await
        .unwrap();
    assert_eq!(
        commit.description.trim(),
        format!("chore(nix): update api pin to {}", &landed[..8])
    );
}

#[tokio::test]
async fn a_set_stops_once_for_each_pin_that_has_to_move() {
    let (core, api, web) = ("set/core", "set/api", "set/web");
    let net = Net::new(&[web, core, api]).await;
    // web pins api, which pins core. Their trunks moved, so that merges rewrite the commits.
    let mut trunks = Vec::new();
    let mut pinned: Option<(&str, Bytes)> = None;
    let mut numbers = Vec::new();
    for (path, input) in [(core, ""), (api, "core"), (web, "api")] {
        let base = net
            .commit(path, 1, None, &[("flake.nix", NIX)], ("main", None))
            .await;
        let text = match &pinned {
            Some((project, commit)) => lock(&[(input, project, commit)]),
            None => lock(&[]),
        };
        let commit = net
            .commit(path, 2, Some(&base), &flake(&text), ("feat", None))
            .await;
        let number = net.open(path, "feat").await;
        if let Some((project, _)) = &pinned {
            net.depend(path, number, &format!("{project}#1")).await;
        }
        let files = [("flake.nix", NIX), ("b", "")];
        trunks.push(
            net.commit(path, 3, Some(&base), &files, ("main", Some(&base)))
                .await,
        );
        numbers.push(number);
        pinned = Some((path, commit));
    }
    let code = |result: &MergeSetResult| {
        result
            .failed
            .as_ref()
            .map(|failed| failed.error.code.clone())
    };
    let merged = |result: &MergeSetResult| -> Vec<String> {
        result
            .merged
            .iter()
            .map(|proposal| proposal.path.clone())
            .collect()
    };

    let (notes, first) = net.merge_set(web, numbers[2]).await;
    assert_eq!(notes[0], None);
    assert_eq!(
        notes[1].as_deref(),
        Some("Merges after set/core#1. Then the pin is updated.")
    );
    assert_eq!(merged(&first), [core]);
    assert_eq!(code(&first).as_deref(), Some("pin_update_needed"));
    net.update().await;
    // Only the lowest level moved.
    assert_eq!(net.pin(api, numbers[1]).await.status, Status::Branch);
    assert_eq!(net.pin(web, numbers[2]).await.status, Status::Stale);
    net.update_pin(web, numbers[2], "api").await.unwrap();

    let (_, second) = net.merge_set(web, numbers[2]).await;
    assert_eq!(
        (merged(&second), code(&second).as_deref()),
        (vec![api.into()], Some("pin_update_needed"))
    );
    net.update().await;
    let (notes, last) = net.merge_set(web, numbers[2]).await;
    assert_eq!(
        (notes, merged(&last), code(&last)),
        (vec![None], vec![web.into()], None)
    );
}

#[tokio::test]
async fn a_set_does_not_stop_for_a_commit_that_lands_as_it_is() {
    let (api, web) = ("fast/api", "fast/web");
    let net = Net::new(&[web, api]).await;
    let base = net
        .commit(api, 1, None, &[("flake.nix", NIX)], ("main", None))
        .await;
    let files = [("flake.nix", NIX), ("a", "1")];
    let feat = net
        .commit(api, 2, Some(&base), &files, ("feat", None))
        .await;
    let api_number = net.open(api, "feat").await;
    let own = net
        .commit(web, 11, None, &[("flake.nix", NIX)], ("main", None))
        .await;
    net.commit(
        web,
        12,
        Some(&own),
        &flake(&lock(&[("api", api, &feat)])),
        ("use", None),
    )
    .await;
    let number = net.open(web, "use").await;
    net.depend(web, number, &format!("{api}#{api_number}"))
        .await;

    let (notes, done) = net.merge_set(web, number).await;
    assert_eq!(notes, [None, None]);
    assert_eq!((done.merged.len(), done.failed), (2, None));
    let row = net.f.row(number.into()).await.unwrap();
    assert_eq!(row.proposal.state, ProposalState::Merged);
}

/// Runs the Nix of `$SHELTER_TEST_NIX` in `dir`.
async fn nix(dir: &Path, args: &[&str]) -> String {
    let program = std::env::var("SHELTER_TEST_NIX").unwrap_or_else(|_| "nix".into());
    let mut command = Command::new(program);
    command
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .args(["--extra-experimental-features", "nix-command flakes"])
        .args([
            "--option",
            "flake-registry",
            "",
            "--option",
            "tarball-ttl",
            "0",
        ])
        .args(args);
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Compares an update with the one that Nix does from the same server: `web` has the input `api`,
/// which has the input `core`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs nix"]
async fn nix_flake_update_writes_the_same_file() {
    // The address is a part of the lock file, so the server has to be there first.
    let gate = Arc::new(tokio::sync::OnceCell::<treat::axum::Router>::new());
    let late = gate.clone();
    let front =
        treat::axum::Router::new().fallback(move |request: treat::axum::extract::Request| {
            let late = late.clone();
            async move {
                let app = late.get().unwrap().clone();
                tower::ServiceExt::oneshot(app, request).await.unwrap()
            }
        });
    let (origin, server) = spawn_server(front).await;
    let store = TestStore::new().await;
    let config = crate::server::auth::AuthConfig {
        origin: origin.clone(),
        ..auth_config()
    };
    let state = store.state_with_auth(Limits::default(), config).await;
    let app = super::router(state.clone());
    gate.set(app.clone()).ok().unwrap();
    let alice = super::user_with_token(&state, "alice", false).await;
    for path in ["nix/core", "nix/api", "nix/web"] {
        create_project(&app, path).await;
        set_owner(&state, path, &alice).await;
        set_visibility(&state, path, ProjectVisibility::Public).await;
    }
    let push = async |path: &str,
                      seed: u8,
                      parent: Option<&Bytes>,
                      files: &[(&str, &str)],
                      name: &str,
                      old: Option<&Bytes>| {
        let mut objects = Objects::new();
        let parents: Vec<&Bytes> = parent.into_iter().collect();
        let commit = objects.commit_files(seed, &parents, "c", files);
        let request = super::push_request(objects.finish(), vec![update(name, old, Some(&commit))]);
        let uri = format!("{}/push", super::project_uri(path));
        let body = prost::Message::encode_to_vec(&request);
        let reply = super::send_as(&app, "POST", &uri, Some(&alice.bearer()), body).await;
        assert!(reply.status.is_success());
        commit
    };
    let dir = shelter_testing::temp_dir();
    let locked = async |nix_text: &str, old: Option<&str>, args: &[&str]| {
        let flake = dir.path().join("flake");
        let _ = std::fs::remove_dir_all(&flake);
        std::fs::create_dir(&flake).unwrap();
        std::fs::write(flake.join("flake.nix"), nix_text).unwrap();
        if let Some(old) = old {
            std::fs::write(flake.join("flake.lock"), old).unwrap();
        }
        nix(&flake, args).await;
        std::fs::read_to_string(flake.join("flake.lock")).unwrap()
    };

    let core = push("nix/core", 1, None, &[("flake.nix", NIX)], "main", None).await;
    let api_nix =
        format!("{{ inputs.core.url = \"git+{origin}/nix/core.git\"; outputs = _: {{ }}; }}\n");
    let api_lock = locked(&api_nix, None, &["flake", "lock"]).await;
    let api = push(
        "nix/api",
        1,
        None,
        &[("flake.nix", &api_nix), ("flake.lock", &api_lock)],
        "main",
        None,
    )
    .await;
    let web_nix =
        format!("{{ inputs.api.url = \"git+{origin}/nix/api.git\"; outputs = _: {{ }}; }}\n");
    let web_lock = locked(&web_nix, None, &["flake", "lock"]).await;
    let web = push(
        "nix/web",
        1,
        None,
        &[("flake.nix", &web_nix), ("flake.lock", &web_lock)],
        "main",
        None,
    )
    .await;

    // Both dependencies move.
    push(
        "nix/core",
        2,
        Some(&core),
        &[("flake.nix", NIX), ("run", "#!/bin/sh\n")],
        "main",
        Some(&core),
    )
    .await;
    let api_lock = locked(&api_nix, Some(&api_lock), &["flake", "update"]).await;
    let files = [
        ("flake.nix", &*api_nix),
        ("flake.lock", &*api_lock),
        ("x", "1"),
    ];
    push("nix/api", 2, Some(&api), &files, "main", Some(&api)).await;
    let expected = locked(&web_nix, Some(&web_lock), &["flake", "update", "api"]).await;
    assert_ne!(expected, web_lock);

    let _ = web;
    let path = ProjectPath::parse("nix/web").unwrap();
    let written = crate::server::lock_update::run::update_now(&state, &alice.id, path.as_str())
        .await
        .unwrap();
    let number = written.proposal_number.unwrap();
    let snapshot = state.registry.snapshot(&path).await.unwrap();
    let head = rows::commit_id(&head_of(&state, "nix/web", number).await).unwrap();
    let text = crate::server::flake_lock::read_text(&snapshot, &head, "flake.lock").await;
    assert_eq!(text.unwrap().unwrap(), expected);
    server.abort();
}
