//! Effects of a pushed flake, from the trunk build to their result, in microVMs. These need what the
//! tests of playpen-nix need, and skip themselves without it.

use std::sync::Arc;
use std::time::Duration;

use sea_orm::ConnectionTrait as _;
use serde_json::{Value, json};
use shelter_runner::backend::{CgroupSelection, PlaypenBackend, PlaypenBackendConfig};
use shelter_runner::client::RunnerClient;
use shelter_runner::worker::{WorkerConfig, WorkerPool};
use treat::axum::http::StatusCode;

use super::ci_debug::vm::{guest_image, run_jobs, runner};
use super::fixture::ProjectFixture;
use super::git_http::spawn_server;
use super::objects::Objects;
use super::update;
use crate::server::enums::{ProjectSecretKind, SecretAvailability};
use crate::server::proposals::rows;
use crate::server::query::statement;
use crate::server::secrets::{self, UpsertProjectSecret};
use crate::server::{ci_effects, ci_runners};

/// `deploy` keeps a counter in a state file and reads its secrets; `notify` sends a request.
const FLAKE: &str = r#"{
  outputs = { self }: {
    herculesCI = { branch, rev, ... }: {
      onPush.default.outputs.effects = let
        mk = args: script: derivation ({ system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" script ]; } // args);
        request = ''
          request() {
            exec 3<>/dev/tcp/127.0.0.1/3128
            printf '%s http://%s HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer %s\r\n%b' "$1" "$2" "$3" "$4" >&3
            while IFS= read -r line <&3 || [ -n "$line" ]; do echo "$line"; line=; done
          }
        '';
        built = mk { name = "built"; } "echo built-in-trunk > $out";
      in {
        deploy = mk { name = "deploy"; isEffect = true; inherit branch rev built; shelterHosts = [ "web1" ]; } ''
          ${request}
          read -r line < $built; echo "input: $line"
          echo "branch $branch at $rev of $HERCULES_CI_PROJECT_PATH, dry run ''${SHELTER_DRY_RUN:-no}"
          secrets=$(< $HERCULES_CI_SECRETS_JSON)
          field() { rest=''${secrets#*\"$1\"}; rest=''${rest#*\"$2\"*\"}; echo "''${rest%%\"*}"; }
          echo "file secret: $(field KUBECONFIG value)"
          state=''${HERCULES_CI_API_BASE_URL#http://}/api/v1/current-task/state/count/data
          token=$(field hercules-ci token)
          count=$(request GET $state $token '\r\n')
          echo "state: $count"
          request PUT $state $token 'Transfer-Encoding: chunked\r\n\r\n5\r\nsaved\r\n0\r\n\r\n' >/dev/null
        '';
        notify = mk { name = "notify"; isEffect = true; } ''
          ${request}
          request POST prod.example/v1/deploys token 'Content-Length: 4\r\n\r\ntest'
        '';
      };
    };
  };
}"#;

struct Ended {
    status: String,
    log: String,
    result: Value,
}

async fn effect(f: &ProjectFixture, name: &str) -> Ended {
    for _ in 0..600 {
        let query =
            "SELECT status, coalesce(log, ''), coalesce(result_json, 'null') FROM sandbox_jobs
             WHERE kind = 'effect' AND effect_name = ? ORDER BY id DESC LIMIT 1";
        let row = f.state.db.query_one_raw(statement(query, [name.into()]));
        let row = row
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{name} was not queued"));
        let column = |index| row.try_get_by_index::<String>(index).unwrap();
        if !matches!(column(0).as_str(), "queued" | "running") {
            let result = serde_json::from_str(&column(2)).unwrap();
            return Ended {
                status: column(0),
                log: column(1),
                result,
            };
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("{name} did not end")
}

async fn with_secrets(f: &ProjectFixture) {
    for (name, kind, host, value) in [
        (
            "KUBECONFIG",
            ProjectSecretKind::File,
            None,
            "hunter2-in-a-file",
        ),
        // Without a dry-run value.
        (
            "PROD",
            ProjectSecretKind::HttpHeader,
            Some("prod.example:80"),
            "Bearer real",
        ),
    ] {
        let input = UpsertProjectSecret {
            name: name.into(),
            kind,
            header_name: None,
            allowed_hosts: host.map(str::to_owned).into_iter().collect(),
            availability: Some(SecretAvailability::TrunkEffects),
            value: value.into(),
            dry_run_value: None,
        };
        secrets::upsert(&f.state, &f.alice.user, &f.project_path(), input)
            .await
            .unwrap();
    }
}

/// Checks the result of `deploy` at `commit`, whoever ran it.
async fn check_deploy(f: &ProjectFixture, commit: &str) {
    let ended = effect(f, "deploy").await;
    let log = &ended.log;
    assert_eq!(ended.status, "passed", "{log}");
    for line in [
        "input: built-in-trunk".to_owned(),
        format!("branch main at {commit} of {}, dry run no", f.path),
        "file secret: ***".to_owned(),
        "HTTP/1.1 404".to_owned(),
    ] {
        assert!(log.contains(&line), "{line} is not in {log}");
    }
    assert!(!log.contains("hunter2"), "{log}");
    assert_eq!(ended.result["exitCode"], 0, "{}", ended.result);
    let project = rows::project_id(&*f.project().await);
    assert_eq!(
        ci_effects::read_effect_state(&f.state.data_dir, &project, "count")
            .await
            .unwrap()
            .unwrap(),
        b"saved"
    );
    // The secret that entered the VM has its row in the audit log.
    let row = f.state.db.query_one_raw(statement(
        "SELECT secret_name FROM secret_audit_events WHERE secret_name = 'KUBECONFIG'",
        [],
    ));
    assert!(row.await.unwrap().is_some());
}

/// Starts a scratch run of all effects at `commit`. Gives its resource.
async fn dry_run(f: &ProjectFixture, commit: &str) -> String {
    let input = json!({ "commit_id": commit, "change_id": "01".repeat(16), "run_effects": true });
    let (status, scratch) = f
        .rest(&f.alice, "POST", "scratch-runs", &[], Some(input))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{scratch}");
    format!("scratch-runs/{}", scratch["id"])
}

async fn check_dry_run(f: &ProjectFixture, resource: &str) {
    let (_, scratch) = f.rest(&f.alice, "GET", resource, &[], None).await;
    let log = scratch["log"].as_str().unwrap();
    assert_eq!(scratch["status"], "passed", "{log}");
    assert!(
        log.contains("dry run 1") && !log.contains("hunter2"),
        "{log}"
    );
    let recorded = scratch["recordedRequests"].as_array().unwrap();
    let recorded: Vec<_> = recorded
        .iter()
        .map(|r| [&r["method"], &r["host"], &r["path"]])
        .collect();
    assert_eq!(
        recorded,
        [
            ["PUT", "shelter.internal", "state/count"],
            ["POST", "prod.example", "/v1/deploys"]
        ]
    );
}

async fn queue_trunk(f: &ProjectFixture, commit: &str) {
    let project = rows::project_id(&*f.project().await);
    let insert = statement(
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, bookmark)
         VALUES (?, 'trunk', '1:x86_64-linux', ?, 'x86_64-linux', 'main')",
        [project.as_str().into(), commit.into()],
    );
    f.state.db.execute_raw(insert).await.unwrap();
}

/// Waits until no job of `kind` waits or runs.
async fn ended(f: &ProjectFixture, kind: &str) {
    for _ in 0..600 {
        let query =
            "SELECT count(*) FROM sandbox_jobs WHERE kind = ? AND status IN ('queued', 'running')";
        let row = f
            .state
            .db
            .query_one_raw(statement(query, [kind.into()]))
            .await
            .unwrap()
            .unwrap();
        if row.try_get_by_index::<i64>(0).unwrap() == 0 {
            let query = "SELECT status, coalesce(log, '') FROM sandbox_jobs WHERE kind = ?";
            for row in f
                .state
                .db
                .query_all_raw(statement(query, [kind.into()]))
                .await
                .unwrap()
            {
                let column = |index| row.try_get_by_index::<String>(index).unwrap();
                assert_eq!(column(0), "passed", "{kind}: {}", column(1));
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("a {kind} job did not end")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_runs_its_effects_and_a_scratch_run_only_records_them() {
    let mut f = ProjectFixture::new("alice/demo").await;
    let Some(runner) = runner(&f.state) else {
        return;
    };
    f.state.ci = Some(runner.clone());
    f.app = super::router(f.state.clone());
    with_secrets(&f).await;
    let mut objects = Objects::new();
    let commit = objects.commit_files(1, &[], "init", &[("flake.nix", FLAKE)]);
    f.push(objects, vec![update("main", None, Some(&commit))])
        .await;
    let commit = hex::encode(&commit);

    // First the dry run, whose state must not reach the project's.
    let scratch = dry_run(&f, &commit).await;
    run_jobs(&f.state, &runner).await;
    check_dry_run(&f, &scratch).await;

    ci_effects::spawn_local_pool(f.state.clone());
    check_deploy(&f, &commit).await;
}

/// The same with a remote runner in place of the server's own CI: `shelter-runner` with its real VMs,
/// over HTTP.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_runner_does_what_the_server_does() {
    let f = ProjectFixture::new("alice/demo").await;
    let Some((vmm, image)) = guest_image() else {
        return;
    };
    with_secrets(&f).await;
    let (url, server) = spawn_server(super::runner::routes(f.state.clone())).await;
    // It has the project's own runner, which needs no trust from an admin.
    let project = rows::project_id(&*f.project().await);
    let systems = ["x86_64-linux".to_owned()];
    let created = ci_runners::create_runner(
        &f.state.db,
        Some(&project),
        "own",
        &systems,
        &[],
        1,
        f.alice.user.id.as_str(),
    );
    let token = created.await.unwrap().token;
    let state_dir = tempfile::tempdir().unwrap();
    let backend = PlaypenBackend::open(PlaypenBackendConfig {
        vmm,
        image,
        state_dir: state_dir.path().to_path_buf(),
        cgroup: CgroupSelection::Off,
        cpus: 2,
        memory_mib: 2048,
        check_timeout_secs: 120,
        build_cache_mib: 1024,
        public_cache_mib: 1024,
    });
    let config = WorkerConfig {
        labels: Vec::new(),
        concurrency: 1,
        poll_wait_secs: 1,
    };
    let pool = WorkerPool::new(
        RunnerClient::new(&url, token).unwrap(),
        Arc::new(backend.unwrap()),
        config,
    );
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(async move { pool.run(stopped).await });

    let mut objects = Objects::new();
    let commit = objects.commit_files(1, &[], "init", &[("flake.nix", FLAKE)]);
    f.push(objects, vec![update("main", None, Some(&commit))])
        .await;
    let commit = hex::encode(&commit);
    // The fixture has no CI of its own, so its indexer queues nothing.
    queue_trunk(&f, &commit).await;
    ended(&f, "trunk").await;
    check_deploy(&f, &commit).await;
    ended(&f, "effect").await;

    let scratch = dry_run(&f, &commit).await;
    ended(&f, "scratch").await;
    check_dry_run(&f, &scratch).await;
    stop.send(true).unwrap();
    worker.await.unwrap();
    server.abort();
}
