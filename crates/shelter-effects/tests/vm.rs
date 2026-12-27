//! Runs effects in microVMs. Needs KVM and what Playpen's VM tests need:
//!
//! ```text
//! PLAYPEN_TEST_NIX_IMAGE=$(nix build --no-link --print-out-paths ../playpen#image-nix) \
//! PLAYPEN_VMM=$(nix build --no-link --print-out-paths ../playpen#vmm)/bin/playpen-vmm \
//!     cargo test -p shelter-effects --test vm
//! ```
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use playpen_nix::{
    CacheLimits, CacheScope, Limits, NixRunner, NixSession, RunnerConfig, SessionSpec,
};
use shelter_effects::{
    Certificate, DRY_RUN_LIMIT, EffectHost, EffectSource, Executor, ExecutorConfig, STATE_HOST,
    STATE_RULE,
};
use shelter_proto::runner::{EffectCredentialRuleRef, EffectJobConfig, RunnerJobStatus};

const SYSTEM: &str = "x86_64-linux";

/// The builders only have the image's shell and Nix. `request` sends a plain HTTP request through the
/// egress proxy and prints the answer.
const FLAKE: &str = r#"{
  outputs = { self }: let
    mk = args: script: derivation ({ system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" script ]; } // args);
    request = ''
      request() {
        exec 3<>/dev/tcp/127.0.0.1/3128
        printf '%s http://%s HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer %s\r\n%b' "$1" "$2" "$3" "$4" >&3
        while IFS= read -r line <&3 || [ -n "$line" ]; do echo "$line"; line=; done
      }
    '';
    message = mk { name = "message"; } "echo built-in-trunk > $out";
  in {
    herculesCI = { branch, rev, primaryRepo, ... }: {
      onPush.default.outputs.effects = if branch != "main" then { } else {
        deploy = mk {
          name = "deploy"; isEffect = true; effectTimeout = 120; inherit rev message; repo = primaryRepo.name;
          passAsFile = [ "note" ]; note = "a file";
        } ''
          ${request}
          read -r line < ${message}; echo "message: $line"
          read -r line < $notePath || true; echo "note: $line"
          echo "repo $repo at $rev, project $HERCULES_CI_PROJECT_PATH in $PWD, effect $IN_HERCULES_CI_EFFECT"
          secrets=$(< $HERCULES_CI_SECRETS_JSON)
          token=''${secrets#*'"token":"'}; token=''${token%%'"'*}
          file=''${secrets#*'"value":"'}; file=''${file%%'"'*}
          echo "file secret: $file"
          state=$STATE_URL/api/v1/current-task/state/app/data
          request PUT $state $token 'Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n'
          request GET $state $token '\r\n'
          request GET $state wrong '\r\n'
          exit 7
        '';
        notify = mk { name = "notify"; isEffect = true; } ''
          ${request}
          request POST prod.example/v1/deploys token 'Content-Length: 4\r\n\r\ntest'
          nix=(/nix/store/*-nix-2*/bin/nix)
          HOME=/build/home $nix --extra-experimental-features nix-command store prefetch-file https://prod.example/file 2>&1
          request GET other.example/ token '\r\n'
          echo done
        '';
        slow = mk { name = "slow"; isEffect = true; } "echo started; read -t 100 < /dev/zero; while :; do :; done";
        inputless = mk { name = "broken"; isEffect = true; input = mk { name = "bad"; } "echo no-luck; exit 1"; } "";
      };
      onSchedule.nightly = { when.hour = 3; outputs.effects.backup = mk { name = "backup"; isEffect = true; } ""; };
    };
  };
}"#;

struct Session(NixSession);

#[async_trait]
impl EffectSource for Session {
    async fn manifest(&self) -> anyhow::Result<Vec<u8>> {
        self.0
            .evaluate()
            .await
            .map(|evaluation| evaluation.manifest)
            .map_err(|failure| anyhow::anyhow!(failure.message))
    }

    async fn export(&self, derivation: &str, target: &Path) -> anyhow::Result<()> {
        let mut file = tokio::fs::File::create(target).await?;
        self.0.export_effect(derivation, &mut file).await?;
        file.sync_all().await?;
        Ok(())
    }
}

#[derive(Default)]
struct Host {
    state: Mutex<BTreeMap<String, Bytes>>,
    logs: Mutex<Vec<String>>,
}

#[async_trait]
impl EffectHost for Host {
    async fn certificate(&self, _: &str) -> anyhow::Result<Certificate> {
        anyhow::bail!("no certificate was asked for")
    }
    async fn read_state(&self, name: &str) -> anyhow::Result<Option<Bytes>> {
        Ok(self.state.lock().unwrap().get(name).cloned())
    }
    async fn write_state(&self, name: &str, data: Bytes) -> anyhow::Result<()> {
        self.state.lock().unwrap().insert(name.to_owned(), data);
        Ok(())
    }
    async fn log(&self, log: String) {
        self.logs.lock().unwrap().push(log);
    }
}

fn config(name: &str) -> EffectJobConfig {
    let file = serde_json::json!({
        "hercules-ci": { "data": { "token": "placeholder-of-the-state" } },
        "KEY": { "data": { "value": "hunter2-in-a-file" } },
    });
    EffectJobConfig {
        effect_name: name.into(),
        timeout_secs: 60,
        environment: BTreeMap::from([
            ("HERCULES_CI_PROJECT_PATH".into(), "alice/app".into()),
            ("STATE_URL".into(), STATE_HOST.into()),
        ]),
        secrets_json: file.to_string(),
        enters_vm_secrets: vec!["KEY".into()],
        http_rules: vec![EffectCredentialRuleRef {
            rule_id: STATE_RULE.into(),
            secret_name: "hercules-ci".into(),
            host: STATE_HOST.into(),
            header: Some("authorization".into()),
            placeholder: "placeholder-of-the-state".into(),
            real_value: "real-state-token".into(),
            allow_plain_http: true,
        }],
        ..EffectJobConfig::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_effect_runs_its_own_builder_and_a_dry_run_sends_nothing() {
    let Some(image) = std::env::var_os("PLAYPEN_TEST_NIX_IMAGE").map(PathBuf::from) else {
        eprintln!("skipped: PLAYPEN_TEST_NIX_IMAGE not set");
        return;
    };
    let vmm: PathBuf = std::env::var_os("PLAYPEN_VMM").expect("PLAYPEN_VMM").into();
    let dir = tempfile::tempdir().unwrap();
    let nix = NixRunner::open(RunnerConfig {
        vmm: vmm.clone(),
        image: image.clone(),
        state_dir: dir.path().join("nix"),
        cgroups: playpen::CgroupMode::Off,
        limits: Limits {
            memory_mib: 2048,
            ..Limits::default()
        },
        caches: CacheLimits::default(),
    })
    .unwrap();
    let executor = Executor::open(ExecutorConfig {
        vmm,
        image,
        state_dir: dir.path().join("effects"),
        cgroups: playpen::CgroupMode::Off,
        cpus: 2,
        memory_mib: 1024,
    })
    .unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("flake.nix"), FLAKE).unwrap();
    let session = Session(
        nix.start(SessionSpec::new(&source, &CacheScope::None))
            .await
            .unwrap(),
    );

    // Without a branch, the flake has no push effects.
    let names = async || {
        let effects =
            shelter_effects::meta::effects(&session.manifest().await.unwrap(), SYSTEM).unwrap();
        effects
            .into_iter()
            .map(|effect| effect.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names().await, ["schedule.nightly.backup"]);
    let repository =
        serde_json::json!({ "branch": "main", "rev": "0123456789abcdef", "name": "app" });
    session.0.set_repository(&repository).await.unwrap();
    assert_eq!(
        names().await,
        [
            "deploy",
            "inputless",
            "notify",
            "schedule.nightly.backup",
            "slow"
        ]
    );

    // The trunk session builds the inputs, and only those.
    let export = async |name: &str| {
        let closure = dir.path().join(format!("{name}.tar"));
        shelter_effects::export(&session, SYSTEM, name, &closure)
            .await
            .map(|_| closure)
    };
    let error = export("inputless").await.unwrap_err().to_string();
    assert!(
        error.contains("no-luck") && error.contains("inputs do not build"),
        "{error}"
    );
    let closure = export("deploy").await.unwrap();

    let host = Arc::new(Host::default());
    let report = executor
        .run(&config("deploy"), &closure, host.clone())
        .await;
    let log = &report.log;
    assert_eq!(
        (report.status, report.summary.exit_code),
        (RunnerJobStatus::Failed, Some(7)),
        "{log}"
    );
    for line in [
        "message: built-in-trunk",
        "note: a file",
        "repo app at 0123456789abcdef, project alice/app in /build, effect true",
        "file secret: ***",
        "hello",
        "HTTP/1.1 401",
    ] {
        assert!(log.contains(line), "{line} is not in {log}");
    }
    assert!(
        !log.contains("hunter2") && !log.contains("real-state-token"),
        "{log}"
    );
    assert_eq!(host.state.lock().unwrap()["app"], "hello");
    assert_eq!(report.summary.secrets_used, ["KEY"]);

    // Two effects at once, one of which runs out of time.
    let closure = export("slow").await.unwrap();
    let slow = EffectJobConfig {
        timeout_secs: 5,
        ..config("slow")
    };
    let (first, second) = tokio::join!(
        executor.run(&slow, &closure, host.clone()),
        executor.run(&slow, &closure, host.clone())
    );
    for report in [first, second] {
        assert_eq!(report.status, RunnerJobStatus::TimedOut, "{}", report.log);
        assert!(
            report
                .log
                .contains("started\nThe effect did not finish in 5 seconds."),
            "{}",
            report.log
        );
    }
    // A cancelled one still tells what it used.
    let stop = async {
        host.logs.lock().unwrap().clear();
        while !host
            .logs
            .lock()
            .unwrap()
            .iter()
            .any(|log| log.contains("started"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let report = executor
        .run_until(&config("slow"), &closure, host.clone(), stop)
        .await;
    assert_eq!(report.status, RunnerJobStatus::Cancelled, "{}", report.log);
    assert_eq!(report.summary.secrets_used, ["KEY"]);
    assert!(
        host.logs
            .lock()
            .unwrap()
            .iter()
            .any(|log| log.ends_with("started\n")),
        "the log did not stream"
    );

    let template = EffectJobConfig {
        dry_run: true,
        recorded_hosts: vec!["prod.example".into()],
        ..config("notify")
    };
    let report = shelter_effects::dry_run(
        &executor,
        &session,
        &template,
        SYSTEM,
        host.clone(),
        dir.path(),
        DRY_RUN_LIMIT,
    )
    .await
    .unwrap();
    assert_eq!(report.status, RunnerJobStatus::Passed, "{}", report.log);
    let recorded: Vec<_> = report
        .recorded
        .iter()
        .map(|request| {
            (
                &*request.method,
                &*request.host,
                &*request.path,
                request.content_length,
            )
        })
        .collect();
    assert!(
        recorded.starts_with(&[("POST", "prod.example", "/v1/deploys", 4)]),
        "{recorded:?}\n{}",
        report.log
    );
    // Over TLS too, which the proxy opens for the recorder.
    assert!(
        recorded.iter().any(|request| request.2 == "/file"),
        "{recorded:?}\n{}",
        report.log
    );
    assert!(
        recorded.contains(&("CONNECT", "other.example", "", 0)),
        "{recorded:?}\n{}",
        report.log
    );

    // However long an effect may run, the whole has its own limit.
    let template = EffectJobConfig {
        dry_run: true,
        ..config("slow")
    };
    let limit = std::time::Duration::from_secs(8);
    let report = shelter_effects::dry_run(
        &executor,
        &session,
        &template,
        SYSTEM,
        host,
        dir.path(),
        limit,
    )
    .await
    .unwrap();
    assert_eq!(report.status, RunnerJobStatus::TimedOut, "{}", report.log);
    assert!(
        report
            .log
            .contains("The dry run did not finish in 8 seconds."),
        "{}",
        report.log
    );
    session.0.close().await;
}
