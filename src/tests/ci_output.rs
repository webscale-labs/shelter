//! What a job may fetch with a project's credentials, and who may see what it got out of its inputs.

use sea_orm::{ActiveModelTrait as _, ActiveValue::Set, ConnectionTrait as _, TryIntoModel as _};
use serde_json::{Value, json};
use treat::axum::http::StatusCode;
use treat::extract::{Extract, FromTreatRequest as _};
use treat::form::ValidatedForm;

use super::fixture::{ProjectFixture, stored_manifest};
use super::objects::Objects;
use super::visibility::{set_visibility, signed_in_member};
use super::{create_project, project_row, project_uri, send_as, set_owner, update};
use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::ci;
use crate::server::ci_evaluations;
use crate::server::ci_report::CheckReportHead;
use crate::server::ci_repro;
use crate::server::ci_runners;
use crate::server::ci_shelter_pins::{self, OutputAudience, job_inputs, may_see_ci_output};
use crate::server::entities::project_collaborator;
use crate::server::enums::{ProjectRole, ProjectSecretKind, ProjectVisibility, SecretAvailability};
use crate::server::lock_update::auto_merge::record_update;
use crate::server::nix_eval;
use crate::server::proposals::rows;
use crate::server::secrets::{self, UpsertProjectSecret};
use crate::server::typeid::{ProjectCollaboratorId, ProjectId, UserId};

const HASH: &str = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";
const OTHER_HASH: &str = "sha256-ziZn2PvCJE5JEEpqTdxXwJpPB+L3YqoCpTAMCzyaP3U=";
const REV: &str = "c9fe7d12cd78d1adcd12dd15e24432dde5b155a0";
const FLAKE: &str = "{ outputs = _: { }; }";

/// A lock file whose root has the `inputs`.
fn lock(inputs: &[(&str, Value)]) -> String {
    let names: serde_json::Map<String, Value> = inputs
        .iter()
        .map(|(name, _)| ((*name).to_owned(), json!(name)))
        .collect();
    let mut nodes = json!({ "root": { "inputs": names } });
    for (name, locked) in inputs {
        nodes[name] = json!({ "locked": locked });
    }
    json!({ "version": 7, "root": "root", "nodes": nodes }).to_string()
}

fn gitlab(repo: &str, hash: &str) -> Value {
    json!({ "type": "gitlab", "owner": "acme", "repo": repo, "rev": REV, "narHash": hash })
}

async fn add_fetch_secret(f: &ProjectFixture, value: &str) {
    let secret = UpsertProjectSecret {
        name: "GITLAB".into(),
        kind: ProjectSecretKind::HttpHeader,
        header_name: Some("private-token".into()),
        allowed_hosts: vec!["gitlab.com".into()],
        availability: Some(SecretAvailability::SourceFetch),
        value: value.into(),
        dry_run_value: None,
    };
    secrets::upsert(&f.state, &f.alice.user, f.path, secret)
        .await
        .unwrap();
}

#[tokio::test]
async fn credentials_serve_only_pins_that_trunk_locks() {
    let f = ProjectFixture::new("alice/web").await;
    add_fetch_secret(&f, "glpat-0123456789").await;
    let github = json!({
        "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": REV, "narHash": HASH,
    });
    let trunk_lock = lock(&[("lib", gitlab("lib", HASH)), ("nixpkgs", github.clone())]);
    // An outsider asks for another repository of the token, and for the known one with a wrong hash,
    // whose error message would tell the real one.
    let probe_lock = lock(&[
        ("lib", gitlab("lib", HASH)),
        ("payroll", gitlab("payroll", OTHER_HASH)),
        ("nixpkgs", github),
    ]);
    let rehash_lock = lock(&[("lib", gitlab("lib", OTHER_HASH))]);
    let mut objects = Objects::new();
    let mut commit = |seed, parents: &[&bytes::Bytes], lock: &str| {
        let files = [("flake.nix", FLAKE), ("flake.lock", lock)];
        objects.commit_files(seed, parents, "c", &files)
    };
    let trunk = commit(1, &[], &trunk_lock);
    let probe = commit(2, &[&trunk], &probe_lock);
    let rehash = commit(3, &[&trunk], &rehash_lock);
    let refs = [("main", &trunk), ("probe", &probe), ("rehash", &rehash)];
    let refs = refs.map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, refs.to_vec()).await;
    let project = rows::project_id(&*f.project().await);
    let inputs = async |commit: &[u8]| {
        job_inputs(&f.state, &project, &hex::encode(commit))
            .await
            .unwrap()
    };
    let fetched = |inputs: &ci_shelter_pins::JobInputs| -> Vec<String> {
        let Some(fetch) = &inputs.credentials else {
            return Vec::new();
        };
        assert!(fetch.pins.github.is_empty(), "no credential is for GitHub");
        fetch
            .pins
            .gitlab
            .iter()
            .map(|pin| pin.repo.clone())
            .collect()
    };

    assert_eq!(fetched(&inputs(&trunk).await), ["lib"]);
    let probed = inputs(&probe).await;
    assert_eq!(probed.pins.gitlab.len(), 2);
    assert_eq!(fetched(&probed), ["lib"]);
    assert_eq!(probed.withheld, ["gitlab.com/acme/payroll at c9fe7d12cd78"]);
    let explained = probed.explain(anyhow::anyhow!("404")).to_string();
    assert!(
        explained.starts_with("404") && explained.contains("acme/payroll"),
        "{explained}"
    );
    let rehashed = inputs(&rehash).await;
    assert_eq!(fetched(&rehashed), Vec::<String>::new());
    assert_eq!(rehashed.withheld, ["gitlab.com/acme/lib at c9fe7d12cd78"]);

    // Once a maintainer has moved trunk to it, it is trusted, and so is the head before.
    let sql = format!(
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id) VALUES ('{project}', 'trunk', '1', '{}')",
        hex::encode(&trunk)
    );
    f.state.db.execute_unprepared(&sql).await.unwrap();
    f.set_trunk("rehash").await;
    assert_eq!(fetched(&inputs(&rehash).await), ["lib"]);
    assert_eq!(fetched(&inputs(&trunk).await), ["lib"]);
    assert_eq!(fetched(&inputs(&probe).await), Vec::<String>::new());

    // Only contributors see what such a fetch may have printed, also after the secret is gone.
    let web = project_row(&f.state, "alice/web")
        .await
        .try_into_model()
        .unwrap();
    let commit = hex::encode(&trunk);
    f.collaborate(&f.carol.user, ProjectRole::Contributor, false)
        .await;
    for deleted in [false, true] {
        if deleted {
            assert!(
                secrets::delete(&f.state, &f.alice.user, f.path, "GITLAB")
                    .await
                    .unwrap()
            );
        }
        for (viewer, sees) in [
            (Some(&f.alice), true),
            (Some(&f.carol), true),
            (Some(&f.dave), true),
            (Some(&f.bob), false),
            (None, false),
        ] {
            let viewer = viewer.map(|viewer| &viewer.user.id);
            let may = may_see_ci_output(&f.state, viewer, &web, &commit)
                .await
                .unwrap();
            assert_eq!(may, sees, "{viewer:?} {deleted}");
        }
    }
}

/// `web`, which everyone here reads, pins the private `api`, which allowed it. Gives their IDs and the
/// commits of `web`: the one of trunk, and the tip of proposal #1. Each has a finished job whose every
/// field quotes `api`.
async fn web_with_private_input(f: &ProjectFixture) -> (ProjectId, ProjectId, String, String) {
    let state = &f.state;
    create_project(&f.app, "alice/api").await;
    set_owner(state, "alice/api", &f.alice).await;
    let mut objects = Objects::new();
    let api = objects.commit_files(1, &[], "api", &[("lib.nix", "PRIVATE")]);
    let push = super::push_request(objects.finish(), vec![update("main", None, Some(&api))]);
    let uri = format!("{}/push", project_uri("alice/api"));
    let body = prost::Message::encode_to_vec(&push);
    let reply = send_as(&f.app, "POST", &uri, Some(&f.alice.bearer()), body).await;
    assert_eq!(reply.status, StatusCode::OK);
    set_visibility(state, "alice/api", ProjectVisibility::Private).await;

    let url = format!("{}/alice/api", state.auth_runtime.origin);
    let pin = json!({ "type": "git", "url": url, "rev": hex::encode(&api), "narHash": HASH });
    let lock = lock(&[("api", pin)]);
    let files = [("flake.nix", FLAKE), ("flake.lock", lock.as_str())];
    let mut objects = Objects::new();
    let trunk = objects.commit_files(2, &[], "trunk", &files);
    let tip = objects.commit_files(3, &[&trunk], "tip", &files);
    let refs = [("main", &trunk), ("p", &tip)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, refs.to_vec()).await;
    let web_id = rows::project_id(&*f.project().await);
    let api_id = project_row(state, "alice/api").await.id.unwrap();
    ci_shelter_pins::grant_input_access(state, &api_id, &web_id, &f.alice.user.id)
        .await
        .unwrap();

    let source = json!({ "title": "P", "source": { "bookmark": "p" } });
    f.propose(&f.alice, source).await;
    let (trunk, tip) = (hex::encode(trunk), hex::encode(tip));
    let output = |drv: char| {
        let drv = format!("/nix/store/{}-PRIVATE.drv", drv.to_string().repeat(32));
        json!([{ "kind": "packages", "system": "x86_64-linux", "name": "PRIVATE", "derivation": drv }])
    };
    let sql = |values: String| {
        format!(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, before_commit, status, log, manifest,
                 changes, build_graph) VALUES ('{web_id}', {values})"
        )
    };
    let manifest =
        |drv| stored_manifest(&json!({ "description": "PRIVATE", "outputs": output(drv) }));
    let changes = r#"[{"kind":"packages","system":"x86_64-linux","name":"PRIVATE","change":"added",
            "closureDiff":null,"drvDiff":null,"drvDiffNote":null}]"#;
    for values in [
        format!(
            "'trunk', 't', '{trunk}', NULL, 'passed', 'PRIVATE', '{}', '{changes}', NULL",
            manifest('a')
        ),
        format!(
            "'eval', 'e', '{tip}', '{trunk}', 'passed', 'PRIVATE', '{}', '{changes}', NULL",
            manifest('b')
        ),
    ] {
        state.db.execute_unprepared(&sql(values)).await.unwrap();
    }
    let insert = format!(
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, proposal_id, commit_id, status, log, report)
         SELECT '{web_id}', 'proposal', 'p', id, '{tip}', 'failed', 'PRIVATE', '{REPORT}' FROM proposals"
    );
    state.db.execute_unprepared(&insert).await.unwrap();
    (web_id, api_id, trunk, tip)
}

const REPORT: &str = r#"{"summary":{"passed":0,"failed":1,"skipped":0,"error":0,"flaky":0},"results":[{"check":"unit","name":"PRIVATE","status":"failed"}]}"#;

async fn read_api(state: &AppState, api: &ProjectId, user: &UserId) {
    project_collaborator::ActiveModel {
        id: Set(ProjectCollaboratorId::new()),
        project_id: Set(api.clone()),
        user_id: Set(user.clone()),
        role: Set(ProjectRole::Contributor),
        pending_invite: Set(false),
        created_at: Set(chrono::Utc::now()),
    }
    .insert(&state.db)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_viewer_who_cannot_read_an_input_sees_only_the_status() {
    use futures::StreamExt as _;

    let f = ProjectFixture::new("alice/web").await;
    let (web, api, trunk, tip) = web_with_private_input(&f).await;
    let (state, leah, context) = signed_in_member(&f.store).await;
    let state = &state;
    let viewer = async || {
        let signed_in = SignedIn::from_treat_request(&context, state).await.unwrap();
        Extract::for_test(signed_in)
    };
    let path = || "alice/web".to_owned();
    let hidden = Some(ci_shelter_pins::OUTPUT_HIDDEN);
    let report = CheckReportHead::of(REPORT).unwrap().id;
    let rebuilt = format!(
        "INSERT INTO shelter_reproducibility_results (project_id, commit_id, system, output_name,
             drv_path, store_path, status, log, checked_at, expires_at)
         VALUES ('{web}', '{trunk}', 'x86_64-linux', 'PRIVATE', '/nix/store/a.drv', '/nix/store/a',
             'failed', 'PRIVATE', 0, 0)"
    );
    state.db.execute_unprepared(&rebuilt).await.unwrap();

    for reads in [false, true] {
        if reads {
            read_api(state, &api, &leah.id).await;
        }
        let refused = |code: Option<&'static str>, what: &str| {
            assert_eq!(code == hidden, !reads, "{what}: {code:?}");
        };

        let check = Box::pin(ci::proposal_check(
            state,
            viewer().await,
            path(),
            1,
            tip.clone(),
        ));
        let run = check.await.unwrap().run.unwrap();
        assert_eq!(run.status, ci::CheckStatus::Failed);
        assert_eq!(run.log == "PRIVATE", reads, "{}", run.log);
        assert_eq!(run.report.is_some(), reads);
        let id = report.clone();
        let call = ci::proposal_check_report(state, viewer().await, path(), 1, tip.clone(), id);
        refused(Box::pin(call).await.err().map(|err| err.code), "report");
        let call =
            ci::proposal_check_graph(state, viewer().await, path(), 1, tip.clone(), "x".into());
        refused(Box::pin(call).await.err().map(|err| err.code), "graph");
        let events = ci::follow(state, &leah.id, &web, 1, &tip).await.unwrap();
        let events: Vec<_> = events.collect().await;
        assert_eq!(events.len(), 1);

        for commit in [&trunk, &tip] {
            let call =
                ci_evaluations::flake_evaluation(state, viewer().await, path(), commit.clone());
            let evaluation = Box::pin(call).await.unwrap().unwrap();
            assert!(matches!(
                evaluation.status,
                ci_evaluations::EvaluationStatus::Passed
            ));
            assert_eq!(evaluation.output_hidden, !reads);
            assert_eq!(evaluation.outputs.len(), usize::from(reads));
            assert_eq!(evaluation.changes.is_some(), reads);
            assert_eq!(evaluation.description.is_some(), reads);
            assert_eq!(evaluation.log.as_deref() == Some("PRIVATE"), reads);
        }
        let call = ci_evaluations::proposal_nix_impact(state, viewer().await, path(), tip.clone());
        let impact = Box::pin(call).await.unwrap();
        assert_eq!(impact.output_hidden.is_none(), reads);
        assert_eq!(impact.output_changes.is_some(), reads);
        let call = ci_repro::project_reproducibility(state, viewer().await, path());
        let result = Box::pin(call).await.unwrap().results.pop().unwrap();
        assert_eq!(result.status, "failed");
        assert_eq!(result.output_hidden.is_none(), reads);
        assert_eq!(result.drv_path.is_some(), reads);
        assert_eq!(result.store_path.is_some(), reads);
        assert_eq!(result.log.is_some(), reads);
        let call = ci_evaluations::flake_history(state, viewer().await, path(), None);
        let history = Box::pin(call).await.unwrap();
        assert_eq!(
            (history.len(), history[0].outputs.len()),
            (1, usize::from(reads))
        );
        let (attr, system) = ("PRIVATE".to_owned(), "x86_64-linux".to_owned());
        let call = ci_evaluations::closure_snapshot(
            state,
            viewer().await,
            path(),
            tip.clone(),
            attr.clone(),
            system.clone(),
        );
        refused(Box::pin(call).await.err().map(|err| err.code), "closure");
        let call = ci_evaluations::closure_diff(
            state,
            viewer().await,
            path(),
            trunk.clone(),
            tip.clone(),
            attr,
            system,
        );
        refused(
            Box::pin(call).await.err().map(|err| err.code),
            "closure diff",
        );
        // Without a runner the recorded evaluation answers, and first the cache.
        for _ in 0..2 {
            let rev = Some(tip.clone());
            let attr = "packages.x86_64-linux".to_owned();
            let call = nix_eval::inspect_flake_attr(state, viewer().await, path(), rev, attr);
            let value = Box::pin(call).await;
            refused(value.as_ref().err().map(|err| err.code), "eval");
            assert_eq!(
                value.is_ok_and(|value| value.value_json.contains("PRIVATE")),
                reads
            );
        }
    }

    // Each run keeps its results, by the ID of its report.
    let web_row = f.row(1).await.unwrap();
    let newer = REPORT.replace("unit", "lint");
    let newer_id = CheckReportHead::of(&newer).unwrap().id;
    f.add_check(web_row.proposal.id.as_str(), &tip, None, "failed", Some(&newer))
        .await;
    let read = async |id: &str| {
        let id = id.to_owned();
        let call = ci::proposal_check_report(state, viewer().await, path(), 1, tip.clone(), id);
        let report = Box::pin(call).await.map_err(|error| error.code)?;
        Ok::<_, &str>(report.results[0].check.clone())
    };
    assert_eq!(read(&newer_id).await.as_deref(), Ok("lint"));
    assert_eq!(read(&report).await.as_deref(), Ok("unit"));
    assert_eq!(read("another").await, Err("report_not_found"));

    // The same through REST: bob reads web only, alice both. A visitor can't start a VM even though
    // the project is public.
    let body = || json!({ "attrPath": "packages.x86_64-linux", "rev": tip });
    let compare = format!("compare/{trunk}/{tip}/closures");
    for (caller, allowed) in [(&f.bob, false), (&f.alice, true)] {
        let (status, answer) = f
            .rest(caller, "POST", "flake/eval", &[], Some(body()))
            .await;
        assert_eq!(status == StatusCode::OK, allowed, "{answer}");
        assert_eq!(answer.to_string().contains("PRIVATE"), allowed, "{answer}");
        let (status, answer) = f.rest(caller, "GET", &compare, &[], None).await;
        assert_eq!(status == StatusCode::OK, allowed, "{answer}");
    }
    set_visibility(&f.state, "alice/web", ProjectVisibility::Public).await;
    let uri = "/api/v1/projects/alice/web/flake/eval";
    let reply = send_as(&f.app, "POST", uri, None, body().to_string()).await;
    assert!(!reply.status.is_success(), "{}", reply.status);
    assert!(!String::from_utf8_lossy(&reply.body).contains("PRIVATE"));
}

#[tokio::test]
async fn the_inputs_of_a_job_stay_private_when_their_project_moves_or_goes() {
    let f = ProjectFixture::new("alice/web").await;
    let (web, api, trunk, _) = web_with_private_input(&f).await;
    let state = &f.state;
    // A job ran.
    job_inputs(state, &web, &trunk).await.unwrap();
    let sees = async |viewer: &UserId| {
        let audience = OutputAudience::of(state, &web, &trunk).await.unwrap();
        assert!(!audience.is_every_reader(state).await.unwrap());
        audience
            .refusal(&state.db, Some(viewer))
            .await
            .unwrap()
            .is_none()
    };
    assert!(sees(&f.alice.user.id).await);
    assert!(!sees(&f.bob.user.id).await);

    // Another project takes the path, which bob may read.
    let sql = format!("UPDATE projects SET path = 'alice/moved' WHERE id = '{api}'");
    state.db.execute_unprepared(&sql).await.unwrap();
    assert!(!sees(&f.alice.user.id).await, "the lock names no project");
    let sql = "UPDATE projects SET path = 'alice/api' WHERE path = 'alice/moved'";
    state.db.execute_unprepared(sql).await.unwrap();
    super::delete_project(state, "alice/api").await;
    create_project(&f.app, "alice/api").await;
    assert!(!sees(&f.bob.user.id).await);
}

#[tokio::test]
async fn a_maintainer_lets_exactly_one_commit_use_new_private_inputs() {
    let f = ProjectFixture::new("alice/web").await;
    add_fetch_secret(&f, "glpat-0123456789").await;
    let mut objects = Objects::new();
    let mut commit = |seed, parents: &[&bytes::Bytes], inputs: &[(&str, Value)]| {
        let lock = lock(inputs);
        let files = [("flake.nix", FLAKE), ("flake.lock", lock.as_str())];
        objects.commit_files(seed, parents, "c", &files)
    };
    let lib = ("lib", gitlab("lib", HASH));
    let payroll = ("payroll", gitlab("payroll", HASH));
    let trunk = commit(1, &[], std::slice::from_ref(&lib));
    let first = commit(2, &[&trunk], &[lib.clone(), payroll.clone()]);
    // The same lock file again, in another commit.
    let second = commit(3, &[&first], &[lib, payroll]);
    let refs = [("main", &trunk), ("p", &first)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, refs.to_vec()).await;
    let project = rows::project_id(&*f.project().await);
    let (first_id, second_id) = (hex::encode(&first), hex::encode(&second));
    let source = json!({ "title": "P", "source": { "bookmark": "p" } });
    f.propose(&f.bob, source).await;
    let systems = ["x86_64-linux".to_owned()];
    let user = f.alice.user.id.as_str();
    ci_runners::create_runner(&f.state.db, Some(&project), "ci", &systems, &[], 1, user)
        .await
        .unwrap();

    let fetched = async |commit: &str| -> Vec<String> {
        let inputs = job_inputs(&f.state, &project, commit).await.unwrap();
        let pins = inputs
            .credentials
            .map(|fetch| fetch.pins.gitlab)
            .unwrap_or_default();
        pins.into_iter().map(|pin| pin.repo).collect()
    };
    let (state, leah, context) = signed_in_member(&f.store).await;
    let state = &state;
    let viewer = async || {
        let signed_in = SignedIn::from_treat_request(&context, state).await.unwrap();
        Extract::for_test(signed_in)
    };
    let group = async || {
        let (_, detail) = f.rest(&f.alice, "GET", "proposals/1", &[], None).await;
        detail["groups"][0]["id"].as_str().unwrap().to_owned()
    };
    let check = async |commit: &str| {
        let path = "alice/web".to_owned();
        let call = ci::proposal_check(state, viewer().await, path, 1, commit.to_owned());
        Box::pin(call).await.unwrap().private_inputs
    };
    let run = async |commit: &str, private_inputs: &str| {
        let form = ci::RunProposalCheckForm {
            path: "alice/web".into(),
            number: 1,
            commit: commit.to_owned(),
            group: group().await,
            private_inputs: private_inputs.to_owned(),
        };
        let form = ValidatedForm::validate(form, state, &context)
            .await
            .unwrap();
        Box::pin(ci::run_proposal_check(state, viewer().await, form)).await
    };
    let sql = "UPDATE sandbox_jobs SET status = 'failed' WHERE kind IN ('proposal', 'eval')";
    let count = async |sql: &str| -> i64 {
        let row = state
            .db
            .query_one_raw(crate::server::query::statement(sql, []))
            .await;
        row.unwrap().unwrap().try_get_by_index(0).unwrap()
    };
    let approvals = "SELECT count(*) FROM ci_input_approvals";
    // The automatic jobs of the push failed for want of the input.
    state.db.execute_unprepared(sql).await.unwrap();
    assert_eq!(fetched(&first_id).await, ["lib"]);

    let name = "gitlab.com/acme/payroll at c9fe7d12cd78";
    for role in [None, Some(ProjectRole::Contributor)] {
        if let Some(role) = role {
            f.collaborate(&leah, role, false).await;
        }
        assert!(
            check(&first_id).await.is_none(),
            "they don't learn what the secrets cover"
        );
        assert!(run(&first_id, name).await.is_err(), "{role:?}");
    }
    let promote = "UPDATE project_collaborators SET role = 'maintainer'";
    state.db.execute_unprepared(promote).await.unwrap();
    assert_eq!(check(&first_id).await.unwrap().withheld, [name]);
    // A page that didn't show the input can't allow it.
    assert!(run(&first_id, "").await.is_err());
    assert_eq!(count(approvals).await, 0);
    assert_eq!(fetched(&first_id).await, ["lib"]);

    run(&first_id, name).await.unwrap();
    assert_eq!(fetched(&first_id).await, ["lib", "payroll"]);
    let shown = check(&first_id).await.unwrap();
    assert_eq!(
        (shown.withheld.len(), shown.approved_by),
        (0, Some(leah.username.clone()))
    );
    let queued = "SELECT count(DISTINCT kind) FROM sandbox_jobs WHERE status = 'queued'";
    assert_eq!(
        count(queued).await,
        2,
        "the check and the evaluation run again"
    );

    // The next push has the same inputs, but nobody has looked at its code.
    f.push(
        Objects::new(),
        vec![update("p", Some(&first), Some(&second))],
    )
    .await;
    assert_eq!(fetched(&second_id).await, ["lib"]);
    assert_eq!(check(&second_id).await.unwrap().withheld, [name]);

    // An update of the lock updater gets new commits of what trunk uses. The rest was chosen by whoever
    // writes to an updated input, so it waits for a maintainer.
    let bumped = {
        let mut lib = gitlab("lib", OTHER_HASH);
        lib["rev"] = json!("f4a03c008967841f2a0b3cb7c436fc6fc31671f6");
        let lock = lock(&[("lib", lib), ("payroll", gitlab("payroll", HASH))]);
        let mut objects = Objects::new();
        let files = [("flake.nix", FLAKE), ("flake.lock", lock.as_str())];
        let bumped = objects.commit_files(4, &[&trunk], "update", &files);
        f.push(objects, vec![update("updates", None, Some(&bumped))])
            .await;
        hex::encode(bumped)
    };
    assert_eq!(fetched(&bumped).await, Vec::<String>::new());
    let commit_id = |id: &str| jj_lib::backend::CommitId::try_from_hex(id).unwrap();
    record_update(&state.db, &project, &commit_id(&bumped))
        .await
        .unwrap();
    let inputs = job_inputs(&f.state, &project, &bumped).await.unwrap();
    assert_eq!(inputs.withheld, ["gitlab.com/acme/payroll at c9fe7d12cd78"]);
    assert_eq!(fetched(&bumped).await, ["lib"]);
    // Not on top of anyone else's commit.
    record_update(&state.db, &project, &commit_id(&second_id))
        .await
        .unwrap();
    assert_eq!(fetched(&second_id).await, ["lib"]);
}

/// The NAR of a directory with one file.
fn nar_of(name: &str, contents: &str) -> Vec<u8> {
    let mut nar = Vec::new();
    for token in [
        "nix-archive-1",
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        name,
        "node",
        "(",
        "type",
        "regular",
        "contents",
        contents,
        ")",
        ")",
        ")",
    ] {
        nar.extend((token.len() as u64).to_le_bytes());
        nar.extend(token.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    nar
}

/// Whoever reads `web` also reads the hash of its private input in the lock file, and a fixed-output
/// derivation with that hash has the input's store path. Needs what the tests of playpen-nix need, and
/// skips itself without it.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[tokio::test(flavor = "multi_thread")]
async fn a_build_with_the_hash_of_a_private_input_does_not_get_it_from_a_cache() {
    use super::ci_debug::vm;
    use base64::Engine as _;
    use sha2::Digest as _;

    let mut f = ProjectFixture::new("alice/web").await;
    let Some(runner) = vm::runner(&f.state) else {
        return;
    };
    create_project(&f.app, "alice/api").await;
    set_owner(&f.state, "alice/api", &f.alice).await;
    let mut objects = Objects::new();
    let api = objects.commit_files(1, &[], "api", &[("lib.nix", "TOP-SECRET\n")]);
    let push = super::push_request(objects.finish(), vec![update("main", None, Some(&api))]);
    let uri = format!("{}/push", project_uri("alice/api"));
    let body = prost::Message::encode_to_vec(&push);
    let reply = send_as(&f.app, "POST", &uri, Some(&f.alice.bearer()), body).await;
    assert_eq!(reply.status, StatusCode::OK);
    set_visibility(&f.state, "alice/api", ProjectVisibility::Private).await;
    let web_id = rows::project_id(&*f.project().await);
    let api_id = project_row(&f.state, "alice/api").await.id.unwrap();
    ci_shelter_pins::grant_input_access(&f.state, &api_id, &web_id, &f.alice.user.id)
        .await
        .unwrap();
    f.state.ci = Some(runner.clone());
    f.app = super::router(f.state.clone());

    let sha = sha2::Sha256::digest(nar_of("lib.nix", "TOP-SECRET\n"));
    let hash = format!(
        "sha256-{}",
        base64::engine::general_purpose::STANDARD.encode(sha)
    );
    let (url, rev) = (
        format!("{}/alice/api", f.state.auth_runtime.origin),
        hex::encode(&api),
    );
    let lock = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "api": "api" } },
        "api": {
            "flake": false,
            "locked": {
                "type": "git", "url": url, "rev": rev, "narHash": hash, "lastModified": 1, "revCount": 1,
            },
            "original": { "type": "git", "url": url },
        },
    }});
    let build = r#"
        build = script: derivation {
          name = "unit"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" script ];
        };"#;
    // What it builds refers to the input, so the job saves both.
    let uses = format!(
        r#"{{
      inputs.api = {{ url = "git+{url}"; flake = false; }};
      outputs = {{ self, api }}: let {build} in {{
        checks.x86_64-linux.unit = build "read x < ${{api}}/lib.nix; echo $x ${{api}} > $out";
      }};
    }}"#
    );
    let steals = format!(
        r#"{{
      outputs = _: let {build}
        source = derivation {{
          name = "source"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "exit 1" ];
          outputHashMode = "recursive"; outputHash = "{hash}";
        }};
      in {{
        checks.x86_64-linux.unit = build "read x < ${{source}}/lib.nix; echo got $x; exit 1";
      }};
    }}"#
    );
    let mut objects = Objects::new();
    let files = [
        ("flake.nix", uses.as_str()),
        ("flake.lock", &lock.to_string()),
    ];
    let trunk = objects.commit_files(2, &[], "trunk", &files);
    let thief = objects.commit_files(3, &[&trunk], "thief", &[("flake.nix", &steals)]);
    let refs = [("main", &trunk), ("thief", &thief)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, refs.to_vec()).await;
    vm::run_jobs(&f.state, &runner).await;
    let job = async |kind: &str| {
        let sql = "SELECT status, log FROM sandbox_jobs WHERE kind = ?";
        let row = f
            .state
            .db
            .query_one_raw(crate::server::query::statement(sql, [kind.into()]))
            .await
            .unwrap()
            .unwrap();
        let column = |at| {
            row.try_get_by_index::<Option<String>>(at)
                .unwrap()
                .unwrap_or_default()
        };
        (column(0), column(1))
    };
    let (status, log) = job("trunk").await;
    assert_eq!(status, "passed", "{log}");
    // The source is in a cache, just not in the one of commits without the input.
    let caches = f.state.data_dir.join("playpen/build-caches");
    let holds_source = std::fs::read_dir(&caches).unwrap().any(|project| {
        let images = std::fs::read_dir(project.unwrap().path())
            .into_iter()
            .flatten();
        images
            .flat_map(|image| std::fs::read_dir(image.unwrap().path()).unwrap())
            .any(|entry| {
                let info = std::fs::read(entry.unwrap().path()).unwrap_or_default();
                String::from_utf8_lossy(&info)
                    .lines()
                    .any(|line| line.starts_with("StorePath:") && line.ends_with("-source"))
            })
    });
    assert!(holds_source);

    let input = json!({ "commit_id": hex::encode(&thief), "change_id": "01".repeat(16) });
    let (status, scratch) = f
        .rest(&f.alice, "POST", "scratch-runs", &[], Some(input))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{scratch}");
    vm::run_jobs(&f.state, &runner).await;
    let (status, log) = job("scratch").await;
    assert_eq!(status, "failed", "{log}");
    assert!(
        log.contains("source") && !log.contains("TOP-SECRET"),
        "{log}"
    );
}
