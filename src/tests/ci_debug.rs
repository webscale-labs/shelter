//! Debugging failed CI jobs over REST: who may, and, with KVM, what they can do.

use bytes::Bytes;
use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, EntityTrait as _, Set};
use serde_json::{Value, json};
use treat::axum::http::StatusCode;

use super::Answer as _;
use super::execute;
use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::{TestUser, code};
use crate::AppState;
use crate::server::entities::project_collaborator;
use crate::server::enums::{ProjectRole, ProjectVisibility};
use crate::server::proposals::rows;
use crate::server::query::statement;

/// A failed job of `kind` for `commit`, as the queue leaves it.
async fn failed_job(f: &ProjectFixture, kind: &str, key: &str, commit: &Bytes) -> i64 {
    let project = rows::project_id(&*f.project().await);
    let insert = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, log, target_system)
         VALUES (?, ?, ?, ?, 'failed', 'secret log', 'x86_64-linux') RETURNING id";
    let values: [sea_orm::Value; 4] = [
        project.as_str().into(),
        kind.into(),
        key.into(),
        hex::encode(commit).into(),
    ];
    let row = f.state.db.query_one_raw(statement(insert, values)).await;
    row.unwrap().unwrap().try_get_by_index(0).unwrap()
}

async fn context(f: &ProjectFixture, caller: &TestUser, job: i64) -> (StatusCode, Value) {
    let resource = format!("ci/jobs/{job}/failure-context");
    f.get(caller, &resource).await
}

/// A `shld_` token for `job` that `user` mints.
async fn mint(f: &ProjectFixture, user: &TestUser, job: i64) -> (TestUser, String) {
    let resource = format!("ci/jobs/{job}/debug-tokens");
    let minted = f
        .post(user, &resource, json!({}))
        .await
        .expect(StatusCode::CREATED);
    let token = TestUser {
        user: user.user.clone(),
        token: minted["token"].as_str().unwrap().to_owned(),
    };
    (token, minted["id"].as_str().unwrap().to_owned())
}

async fn commit(f: &ProjectFixture) -> Bytes {
    f.push_files(&[("README", "hi")]).await
}

#[tokio::test]
async fn a_token_serves_its_own_job_and_no_longer_than_its_user_may() {
    let f = ProjectFixture::new("alice/demo").await;
    f.collaborate(&f.bob, ProjectRole::Contributor, false).await;
    let commit = commit(&f).await;
    let own = failed_job(&f, "eval", "own", &commit).await;
    let other = failed_job(&f, "eval", "other", &commit).await;
    let (token, id) = mint(&f, &f.bob, own).await;

    let (status, body) = context(&f, &token, own).await;
    assert_eq!(
        (status, &body["log_tail"]),
        (StatusCode::OK, &json!("secret log"))
    );
    // The other job is real, and its user may debug it.
    assert_eq!(context(&f, &f.bob, other).await.0, StatusCode::OK);
    context(&f, &token, other)
        .await
        .refused(StatusCode::FORBIDDEN, "forbidden");
    for (method, resource) in [
        ("POST", format!("ci/jobs/{other}/debug-sessions")),
        ("GET", format!("ci/jobs/{other}/debug-sessions")),
        // Only people hand out tokens.
        ("POST", format!("ci/jobs/{own}/debug-tokens")),
        ("GET", format!("ci/jobs/{own}/debug-tokens")),
        ("DELETE", format!("ci/jobs/{own}/debug-tokens/{id}")),
    ] {
        let (status, body) = f
            .rest(&token, method, &resource, &[], Some(json!({})))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {resource}: {body}");
    }
    // Everything else.
    for (method, resource) in [
        ("GET", "refs"),
        ("GET", "scratch-runs"),
        ("POST", "scratch-runs"),
        ("GET", "ci/jobs"),
        ("PUT", "secrets/x"),
        ("DELETE", "secrets/x"),
    ] {
        let (status, body) = f.rest(&token, method, resource, &[], Some(json!({}))).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {resource}: {body}"
        );
    }

    // Everyone may still read the public project, but bob may no longer debug its jobs.
    project_collaborator::Entity::delete_many()
        .exec(&f.state.db)
        .await
        .unwrap();
    assert_eq!(context(&f, &token, own).await.0, StatusCode::FORBIDDEN);
    f.collaborate(&f.bob, ProjectRole::Contributor, false).await;
    assert_eq!(context(&f, &token, own).await.0, StatusCode::OK);
    let revoke = format!("ci/jobs/{own}/debug-tokens/{id}");
    f.rest_reply(&f.alice, "DELETE", &revoke, &[], None)
        .await
        .expect(StatusCode::NO_CONTENT);
    context(&f, &token, own)
        .await
        .expect(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_scratch_job_is_for_its_owner_and_maintainers() {
    let f = ProjectFixture::new("alice/demo").await;
    f.collaborate(&f.carol, ProjectRole::Contributor, false)
        .await;
    let commit = commit(&f).await;
    let job = failed_job(&f, "scratch", "scratch", &commit).await;
    let project = rows::project_id(&*f.project().await);
    let values: [sea_orm::Value; 3] = [
        project.as_str().into(),
        f.bob.id.as_str().into(),
        job.into(),
    ];
    let insert = "INSERT INTO shelter_scratch_runs
             (project_id, user_id, change_id, commit_id, ref_name, job_id, created_at, expires_at)
         VALUES (?, ?, 'aa', 'bb', 'scratch', ?, 0, 9999999999999)";
    execute(&f.state.db, insert, values).await;
    // Alice owns the project, and bob the run.
    for user in [&f.alice, &f.bob] {
        assert_eq!(context(&f, user, job).await.0, StatusCode::OK);
    }
    // Carol, who may debug the other jobs, sees what she sees of a job that does not exist.
    let (status, body) = context(&f, &f.carol, job).await;
    let (missing_status, missing) = context(&f, &f.carol, job + 100).await;
    assert_eq!((status, code(&body)), (missing_status, code(&missing)));
    assert_eq!(code(&body), "job_not_found");
    let info = async |user: &TestUser, job| {
        crate::server::ci_debug::debug_info(&f.state, user, &f.project_path(), job)
            .await
            .unwrap()
            .details
    };
    assert!(info(&f.bob, job).await.is_some());
    assert!(info(&f.carol, job).await.is_none());
    assert!(info(&f.carol, job + 100).await.is_none());
}

#[tokio::test]
async fn output_of_a_private_input_is_for_its_readers() {
    let f = ProjectFixture::new("alice/demo").await;
    f.collaborate(&f.bob, ProjectRole::Contributor, false).await;
    super::create_project(&f.app, "alice/private").await;
    super::set_owner(&f.state, "alice/private", &f.alice).await;
    let mut input = super::project_row(&f.state, "alice/private").await;
    input.visibility = Set(ProjectVisibility::Private);
    input.update(&f.state.db).await.unwrap();
    let lock = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": { "inputs": { "private": "private" } },
            "private": { "locked": {
                "type": "git",
                "url": format!("{}/alice/private.git", f.state.auth_runtime.origin),
                "rev": "11".repeat(20),
                "narHash": "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=",
            } },
        },
    });
    let mut objects = Objects::new();
    let files = [
        ("flake.nix", "{ outputs = _: { }; }"),
        ("flake.lock", &lock.to_string()),
    ];
    let commit = objects.commit_files(1, &[], "init", &files);
    f.push_new(objects, &[("main", &commit)]).await;
    let job = failed_job(&f, "trunk", "trunk", &commit).await;

    assert_eq!(context(&f, &f.alice, job).await.0, StatusCode::OK);
    for (method, resource) in [
        ("GET", "failure-context"),
        ("POST", "debug-sessions"),
        ("POST", "debug-tokens"),
    ] {
        let resource = format!("ci/jobs/{job}/{resource}");
        let body = f
            .rest(&f.bob, method, &resource, &[], Some(json!({})))
            .await
            .refused(StatusCode::FORBIDDEN, "ci_output_hidden");
        assert!(!body.to_string().contains("private"), "{body}");
    }
    let info = crate::server::ci_debug::debug_info(&f.state, &f.bob, &f.project_path(), job).await;
    assert!(info.unwrap().details.is_none());

    // The next commit drops the input, but its job also recorded what the one before showed.
    let mut objects = Objects::new();
    let files = [("flake.nix", "{ outputs = _: { }; }")];
    let next = objects.commit_files(2, &[&commit], "drop", &files);
    f.push_move(objects, "main", &commit, &next).await;
    let job = failed_job(&f, "trunk", "next", &next).await;
    let record = "UPDATE sandbox_jobs SET before_commit = ?, changes = '[]' WHERE id = ?";
    let values: [sea_orm::Value; 2] = [hex::encode(&commit).into(), job.into()];
    let recorded = f.state.db.execute_raw(statement(record, values)).await;
    assert_eq!(recorded.unwrap().rows_affected(), 1);
    let (_, body) = context(&f, &f.alice, job).await;
    let shown = [
        &body["log_tail"],
        &body["changes_summary"],
        &body["drv_diffs"],
    ];
    assert_eq!(shown, [&json!("secret log"), &json!([]), &json!([])]);
    let body = context(&f, &f.bob, job).await.ok();
    assert_eq!(
        (&body["changes_summary"], &body["drv_diffs"]),
        (&Value::Null, &Value::Null)
    );
    assert!(
        !body["log_tail"].as_str().unwrap().contains("secret log"),
        "{body}"
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) mod vm {
    //! These need what the tests of playpen-nix need, and skip themselves without it.

    use std::fs::Permissions;
    use std::io::Write as _;
    use std::os::unix::fs::{FileExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    use super::*;
    use crate::server::ci::Runner;
    use crate::server::ci_automation;
    use crate::server::ci_debug::DebugHub;
    use crate::server::ci_options::DebugOptions;
    use crate::server::enums::ProjectSecretKind;
    use crate::server::project_data::ProjectFiles;
    use crate::server::secrets::{self, UpsertProjectSecret};

    /// `unit` passes when the file `value` says `good`.
    const FLAKE: &str = r#"{
      outputs = { self }: {
        checks.x86_64-linux.unit = derivation {
          name = "unit"; system = "x86_64-linux"; builder = "/bin/sh";
          args = [ "-c" "read value < ${self}/value; [ $value = good ] && echo ok > $out" ];
        };
      };
    }"#;

    #[derive(clap::Parser)]
    struct Options {
        #[command(flatten)]
        ci: crate::server::ci_options::CiOptions,
    }

    /// The VMM and the guest image to test with.
    pub(in crate::tests) fn guest_image() -> Option<(PathBuf, PathBuf)> {
        let Some(image) = std::env::var_os("PLAYPEN_TEST_NIX_IMAGE") else {
            // Not `eprintln!`: the test harness hides that for tests that pass.
            let test = std::thread::current().name().unwrap_or_default().to_owned();
            let line = format!("skipped: {test}: PLAYPEN_TEST_NIX_IMAGE not set\n");
            std::io::stderr().write_all(line.as_bytes()).unwrap();
            return None;
        };
        let vmm = std::env::var_os("PLAYPEN_VMM").expect("PLAYPEN_VMM");
        Some((vmm.into(), image.into()))
    }

    pub(in crate::tests) fn runner(state: &AppState) -> Option<Arc<Runner>> {
        let (vmm, image) = guest_image()?;
        Some(open(state, &vmm, &image))
    }

    pub(in crate::tests) fn open(state: &AppState, vmm: &Path, image: &Path) -> Arc<Runner> {
        let options = <Options as clap::Parser>::parse_from(["test", "--ci-memory-mib=2048"]).ci;
        let state_dir = state.data_dir.join("playpen");
        Runner::open(vmm, image, &state_dir, &options).unwrap()
    }

    struct Debug<'a> {
        f: &'a ProjectFixture,
        caller: &'a TestUser,
        job: i64,
    }

    impl Debug<'_> {
        async fn call(&self, method: &str, resource: &str, body: Value) -> (StatusCode, Value) {
            let resource = format!("ci/jobs/{}/debug-sessions{resource}", self.job);
            let reply = self
                .f
                .rest_reply(self.caller, method, &resource, &[], Some(body))
                .await;
            let body = match reply.status {
                StatusCode::NO_CONTENT => Value::Null,
                _ => reply.json(),
            };
            (reply.status, body)
        }

        async fn ok(&self, method: &str, resource: &str, body: Value) -> Value {
            let (status, body) = self.call(method, resource, body).await;
            assert!(status.is_success(), "{method} {resource}: {status} {body}");
            body
        }
    }

    /// A project of a server that runs CI itself, with `runner`.
    pub(in crate::tests) async fn local(
        path: &'static str,
        runner: impl Fn(&AppState) -> Option<Arc<Runner>>,
    ) -> Option<(ProjectFixture, Arc<Runner>)> {
        let mut f = ProjectFixture::new(path).await;
        let runner = runner(&f.state)?;
        f.state.ci = Some(runner.clone());
        f.app = crate::tests::router(f.state.clone());
        Some((f, runner))
    }

    pub(in crate::tests) async fn run_jobs(state: &AppState, runner: &Arc<Runner>) {
        while ci_automation::run_next(state, runner).await.unwrap() {}
    }

    /// The status of the newest job of `kind`, with its ID.
    async fn newest(state: &AppState, kind: &str) -> (i64, String) {
        let query = "SELECT id, status FROM sandbox_jobs WHERE kind = ? ORDER BY id DESC LIMIT 1";
        let row = state
            .db
            .query_one_raw(statement(query, [kind.into()]))
            .await;
        let row = row.unwrap().unwrap();
        (
            row.try_get_by_index(0).unwrap(),
            row.try_get_by_index(1).unwrap(),
        )
    }

    /// A project with `flake` whose jobs, in contrast to those of other tests, run here.
    async fn project(flake: &str) -> Option<(ProjectFixture, Arc<Runner>)> {
        let (f, runner) = local("alice/demo", runner).await?;
        let mut objects = Objects::new();
        let files = [("flake.nix", flake), ("value", "bad\n")];
        let commit = objects.commit_files(1, &[], "init", &files);
        f.push_new(objects, &[("main", &commit)]).await;
        Some((f, runner))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_effect_is_tried_without_live_secrets() {
        let flake = r#"{
          outputs = { self }: {
            herculesCI.onPush.default.outputs.effects.deploy = derivation {
              name = "deploy"; isEffect = true; system = "x86_64-linux"; builder = "/bin/sh";
              args = [ "-c" "read value < ${self}/value; echo $(< $HERCULES_CI_SECRETS_JSON); [ $value = good ]" ];
            };
          };
        }"#;
        let Some((f, runner)) = project(flake).await else {
            return;
        };
        let secret = UpsertProjectSecret {
            name: "DEPLOY".into(),
            kind: ProjectSecretKind::File,
            header_name: None,
            allowed_hosts: Vec::new(),
            availability: None,
            value: "live-value".into(),
            dry_run_value: Some("dry-value".into()),
        };
        secrets::upsert(&f.state, &f.alice.user, f.path, secret)
            .await
            .unwrap();
        run_jobs(&f.state, &runner).await;
        // No one runs it here, and what would is not this test's.
        let failed = "UPDATE sandbox_jobs SET status = 'failed' WHERE kind = 'effect'";
        f.state.db.execute_unprepared(failed).await.unwrap();
        let (job, status) = newest(&f.state, "effect").await;
        assert_eq!(status, "failed");

        let debug = Debug {
            f: &f,
            caller: &f.alice,
            job,
        };
        let session = debug.ok("POST", "", json!({})).await;
        assert_eq!(
            (&session["mode"], &session["effect_dry_run"]),
            (&json!("cold_boot"), &json!(true))
        );
        let url = format!("/{}", session["session_id"].as_str().unwrap());
        let run = json!({ "argv": session["effect_command"], "timeout_secs": 120 });
        let tried = debug.ok("POST", &format!("{url}/exec"), run.clone()).await;
        assert_eq!(tried["exit_code"], 1, "{tried}");
        let output = tried["stdout"].as_str().unwrap();
        assert!(
            output.contains("dry-value") && !output.contains("live-value"),
            "{output}"
        );
        let fix = json!({ "content": "good\n" });
        let query = [("path", "value")];
        let resource = format!("ci/jobs/{job}/debug-sessions{url}/files");
        let (status, body) = f.rest(&f.alice, "PUT", &resource, &query, Some(fix)).await;
        assert!(status.is_success(), "{status} {body}");
        let fixed = debug.ok("POST", &format!("{url}/exec"), run).await;
        assert_eq!(fixed["exit_code"], 0, "{fixed}");

        // Its scratch run tries it once more, as a dry run.
        let promoted = debug.ok("POST", &format!("{url}/promote"), json!({})).await;
        run_jobs(&f.state, &runner).await;
        let (scratch, status) = newest(&f.state, "scratch").await;
        let (_, body) = context(&f, &f.alice, scratch).await;
        assert_eq!(
            (json!(scratch), status.as_str()),
            (promoted["job_id"].clone(), "passed"),
            "{body}"
        );
        assert!(
            body["log_tail"]
                .as_str()
                .unwrap()
                .contains("Dry run of the effect deploy"),
            "{body}"
        );
        debug.ok("DELETE", &url, Value::Null).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_trunk_build_is_fixed_in_a_debug_vm() {
        let Some((f, runner)) = project(FLAKE).await else {
            return;
        };
        run_jobs(&f.state, &runner).await;
        let (job, status) = newest(&f.state, "trunk").await;
        assert_eq!(status, "failed");
        let debug = Debug {
            f: &f,
            caller: &f.alice,
            job,
        };
        let (_, brief) = context(&f, &f.alice, job).await;
        assert_eq!(brief["snapshot_available"], true, "{brief}");
        assert_eq!(brief["build_dirs"], json!(["/tmp/nix-build-unnamed-0"]));

        // Who asks again during a start gets the same VM, unlike each of their tokens. Of the many
        // at once, two get a VM, and the others learn which.
        let mut tokens = Vec::new();
        for _ in 0..4 {
            tokens.push(mint(&f, &f.alice, job).await.0);
        }
        let (once, twice) = tokio::join!(
            debug.call("POST", "", json!({})),
            debug.call("POST", "", json!({}))
        );
        assert_eq!(
            (once.0, &once.1["session_id"]),
            (StatusCode::CREATED, &twice.1["session_id"])
        );
        let id = once.1["session_id"].as_str().unwrap();
        debug.ok("DELETE", &format!("/{id}"), Value::Null).await;
        let agents: Vec<_> = tokens
            .iter()
            .map(|caller| Debug { caller, ..debug })
            .collect();
        let starts = agents.iter().map(|agent| agent.call("POST", "", json!({})));
        let mut live = Vec::new();
        let mut refused = 0;
        for (status, body) in futures::future::join_all(starts).await {
            if status == StatusCode::CREATED {
                assert_eq!(body["mode"], "snapshot", "{body}");
                live.push(body["session_id"].as_str().unwrap().to_owned());
            } else {
                assert_eq!(
                    (status, code(&body)),
                    (StatusCode::CONFLICT, "debug_quota_user")
                );
                refused += 1;
            }
        }
        assert_eq!((live.len(), refused), (2, 2));
        let (_, body) = debug.call("POST", "", json!({})).await;
        assert_eq!(
            body["details"]["sessions"].as_array().unwrap().len(),
            2,
            "{body}"
        );
        let [first, second] = &live[..] else {
            unreachable!()
        };
        // A session is its user's.
        let dave = Debug {
            caller: &f.dave,
            ..debug
        };
        assert_eq!(dave.ok("GET", "", Value::Null).await, json!([]));
        dave.call("GET", &format!("/{first}/diff"), Value::Null)
            .await
            .expect(StatusCode::NOT_FOUND);

        // A command that never ends and never reads does not keep the VM from ending, and its place
        // is free once it has.
        let stuck = json!({ "argv": ["sleep", "10000"], "stdin": "x".repeat(4 << 20), "timeout_secs": 600 });
        let exec = format!("/{first}/exec");
        let closing = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let started = Instant::now();
            debug.ok("DELETE", &format!("/{first}"), Value::Null).await;
            started.elapsed()
        };
        let ((status, body), took) =
            tokio::join!(debug.call("POST", &exec, stuck.clone()), closing);
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "session_closed")
        );
        assert!(took < Duration::from_secs(10), "{took:?}");
        let sandboxes = f.state.data_dir.join("playpen/sandboxes");
        assert_eq!(std::fs::read_dir(&sandboxes).unwrap().count(), 1);
        let third = debug.ok("POST", "", json!({})).await["session_id"].clone();

        // A revoked token loses its commands at once.
        let (token, id) = mint(&f, &f.alice, job).await;
        let agent = Debug {
            caller: &token,
            ..debug
        };
        let exec = format!("/{}/exec", third.as_str().unwrap());
        let revoking = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let revoke = format!("ci/jobs/{job}/debug-tokens/{id}");
            f.rest_reply(&f.alice, "DELETE", &revoke, &[], None).await;
            Instant::now()
        };
        let ((status, body), revoked) = tokio::join!(agent.call("POST", &exec, stuck), revoking);
        assert_eq!(
            (status, code(&body)),
            (StatusCode::UNAUTHORIZED, "revoked_debug_token")
        );
        assert!(revoked.elapsed() < Duration::from_secs(5));

        // So does its terminal.
        let (token, id) = mint(&f, &f.alice, job).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = f.app.clone();
        let server = tokio::spawn(async move { treat::axum::serve(listener, app).await });
        let tty = format!(
            "ws://{address}/api/v1/projects/alice/demo/ci/jobs/{job}/debug-sessions/{}/tty",
            third.as_str().unwrap()
        );
        let mut request = tty.into_client_request().unwrap();
        let bearer = token.bearer().parse().unwrap();
        request.headers_mut().insert("authorization", bearer);
        let (mut terminal, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let typed = json!({ "type": "stdin", "data": "echo $((6 * 7))é; cat\n" }).to_string();
        terminal.send(typed.into()).await.unwrap();
        // All frames until `until` is in one of a `kind`.
        let mut wait_for = async |kind: &str, until: &str| {
            let mut seen = String::new();
            while !seen.contains(until) {
                let frame = tokio::time::timeout(Duration::from_secs(10), terminal.next()).await;
                let frame = frame
                    .expect(&seen)
                    .expect(&seen)
                    .unwrap()
                    .into_text()
                    .unwrap();
                let frame: Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(frame["type"], kind, "{frame}");
                seen += frame["data"].as_str().or(frame["code"].as_str()).unwrap();
            }
        };
        wait_for("stdout", "42é").await;
        let revoke = format!("ci/jobs/{job}/debug-tokens/{id}");
        f.rest_reply(&f.alice, "DELETE", &revoke, &[], None).await;
        wait_for("error", "revoked_debug_token").await;
        server.abort();

        // A list ends somewhere.
        let session = format!("/{second}");
        let list = format!("{session}/list");
        let listed = debug.ok("GET", &list, Value::Null).await;
        assert_eq!(listed["truncated"], false, "{listed}");
        let fill = "for ((i = 0; i < 6000; i++)); do : > name-$i; done";
        let clear = "rm name-*";
        for (script, cut) in [(fill, true), (clear, false)] {
            let run = json!({ "argv": ["bash", "-c", script] });
            let ran = debug.ok("POST", &format!("{session}/exec"), run).await;
            assert_eq!(ran["exit_code"], 0, "{ran}");
            let listed = debug.ok("GET", &list, Value::Null).await;
            assert_eq!(listed["truncated"], cut);
            assert_eq!(listed["entries"].as_array().unwrap().len() == 5000, cut);
        }

        // Links are followed in the project, and not out of it.
        let script = "ln -s value alias; ln -s /etc/passwd out; ln -s /etc outside";
        let link = json!({ "argv": ["bash", "-c", script] });
        let linked = debug.ok("POST", &format!("{session}/exec"), link).await;
        assert_eq!(linked["exit_code"], 0, "{linked}");
        let files = format!("ci/jobs/{job}/debug-sessions{session}/files");
        let read = async |path| {
            f.rest(&f.alice, "GET", &files, &[("path", path)], None)
                .await
        };
        assert_eq!(read("/workspace/alias").await.1["content"], "bad\n");
        for path in ["/workspace/out", "/workspace/outside/passwd"] {
            let (status, body) = read(path).await;
            assert_eq!(
                (status, code(&body)),
                (StatusCode::BAD_REQUEST, "read_file_failed"),
                "{path}: {body}"
            );
        }

        // Fix, verify, promote, and the scratch run passes.
        let script = "echo good > value; rm out outside; echo x > run; chmod +x run; mkdir -p .git && echo x > .git/config";
        let edit = json!({ "argv": ["bash", "-c", script] });
        let edited = debug.ok("POST", &format!("{session}/exec"), edit).await;
        assert_eq!(edited["exit_code"], 0, "{edited}");
        let rebuilt = debug
            .ok("POST", &format!("{session}/rebuild"), json!({}))
            .await;
        assert_eq!(rebuilt["passed"], true, "{rebuilt}");
        let promoted = debug
            .ok("POST", &format!("{session}/promote"), json!({}))
            .await;
        run_jobs(&f.state, &runner).await;
        let (scratch, status) = newest(&f.state, "scratch").await;
        assert_eq!(
            (json!(scratch), status.as_str()),
            (promoted["job_id"].clone(), "passed")
        );
        let snapshot = f.state.registry.snapshot(&f.project_path()).await.unwrap();
        let commit = promoted["commit_id"].as_str().unwrap();
        let commit = jj_lib::backend::CommitId::try_from_hex(commit).unwrap();
        let listed: Vec<String> = snapshot
            .with_repo(move |repo| {
                use jj_lib::backend::TreeValue;
                use jj_lib::repo::Repo as _;
                let tree = repo.store().get_commit(&commit).unwrap().tree();
                let entries = tree.entries().map(|(path, value)| {
                    let kind = match value.unwrap().into_resolved().unwrap().unwrap() {
                        TreeValue::File {
                            executable: true, ..
                        } => "exe",
                        TreeValue::File { .. } => "file",
                        TreeValue::Symlink(_) => "link",
                        other => panic!("{other:?}"),
                    };
                    format!("{kind} {}", path.as_internal_file_string())
                });
                entries.collect()
            })
            .await
            .unwrap();
        assert_eq!(
            listed,
            ["link alias", "file flake.nix", "exe run", "file value"]
        );

        for id in [second.as_str(), third.as_str().unwrap()] {
            debug.ok("DELETE", &format!("/{id}"), Value::Null).await;
        }
        assert_eq!(std::fs::read_dir(&sandboxes).unwrap().count(), 0);
        assert_eq!(debug.ok("GET", "", Value::Null).await, json!([]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_usable_snapshot_a_debug_vm_starts_from_the_commit() {
        let Some((mut f, runner)) = project(FLAKE).await else {
            return;
        };
        run_jobs(&f.state, &runner).await;
        let (job, status) = newest(&f.state, "trunk").await;
        assert_eq!(status, "failed");
        let project = rows::project_id(&*f.project().await);
        let snapshots = ProjectFiles::DebugSnapshots.dir(&f.state.data_dir, &project);
        let snapshot = snapshots.join(job.to_string());
        let start_as = async |f: &ProjectFixture, job, mode: &str| {
            let caller = &f.alice;
            let debug = Debug { f, caller, job };
            let session = debug.ok("POST", "", json!({})).await;
            assert_eq!(session["mode"], mode, "{session}");
            let url = format!("/{}", session["session_id"].as_str().unwrap());
            debug.ok("DELETE", &url, Value::Null).await;
            session["notice"].clone()
        };
        let start = async |f: &ProjectFixture, job| start_as(f, job, "cold_boot").await;

        // An error that passes costs no snapshot.
        let state = snapshot.join("state.bin");
        let mode = |mode| std::fs::set_permissions(&state, Permissions::from_mode(mode)).unwrap();
        mode(0);
        assert!(start(&f, job).await.is_string());
        mode(0o600);
        assert_eq!(start_as(&f, job, "snapshot").await, Value::Null);

        // As a VMM with another version of its format, which is behind a magic number of 8 bytes.
        let file = std::fs::File::options().write(true).open(&state).unwrap();
        file.write_all_at(&u32::MAX.to_le_bytes(), 8).unwrap();
        let notice = start(&f, job).await;
        let notice = notice.as_str().unwrap();
        assert!(notice.contains("the server was updated"), "{notice}");
        assert!(!notice.contains(f.state.data_dir.to_str().unwrap()));
        // It is not tried again.
        let (_, brief) = context(&f, &f.alice, job).await;
        assert_eq!(brief["snapshot_available"], false, "{brief}");
        assert!(!snapshot.exists());

        // One over the budget is not kept, which nobody has to be told.
        f.state.debug_hub = DebugHub::new(DebugOptions {
            ci_debug_snapshot_mib: 1,
            ..DebugOptions::default()
        });
        f.app = crate::tests::router(f.state.clone());
        let again = "UPDATE sandbox_jobs SET status = 'queued' WHERE kind = 'trunk'";
        f.state.db.execute_unprepared(again).await.unwrap();
        run_jobs(&f.state, &runner).await;
        assert_eq!(newest(&f.state, "trunk").await, (job, "failed".to_owned()));
        assert_eq!(std::fs::read_dir(&snapshots).unwrap().count(), 0);
        assert_eq!(start(&f, job).await, Value::Null);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_scratch_run_ends_its_debug_vm_and_deletes_the_snapshot() {
        let Some((f, runner)) = project(FLAKE).await else {
            return;
        };
        let commit = f
            .target(shelter_proto::pb::RefKind::Bookmark, "main")
            .await
            .unwrap();
        let start =
            json!({ "commit_id": hex::encode(&commit), "change_id": "05".repeat(16), "packs": [] });
        let run = f
            .post(&f.alice, "scratch-runs", start)
            .await
            .expect(StatusCode::CREATED);
        run_jobs(&f.state, &runner).await;
        let (job, status) = newest(&f.state, "scratch").await;
        assert_eq!(status, "failed");
        let debug = Debug {
            f: &f,
            caller: &f.alice,
            job,
        };
        let session = debug.ok("POST", "", json!({})).await;
        assert_eq!(session["mode"], "snapshot", "{session}");
        let project = rows::project_id(&*f.project().await);
        let snapshots = ProjectFiles::DebugSnapshots.dir(&f.state.data_dir, &project);
        let sandboxes = f.state.data_dir.join("playpen/sandboxes");
        let snapshot = snapshots.join(job.to_string());
        assert!(snapshot.exists());

        let uri = format!("scratch-runs/{}", run["id"]);
        f.rest_reply(&f.alice, "DELETE", &uri, &[], None)
            .await
            .expect(StatusCode::NO_CONTENT);
        let gone = async {
            while snapshot.exists() || std::fs::read_dir(&sandboxes).unwrap().count() > 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), gone)
            .await
            .expect("the VM or its snapshot is still there");
    }
}
