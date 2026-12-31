//! Runs effects and apps in microVMs. Needs KVM and what Playpen's VM tests need:
//!
//! ```text
//! PLAYPEN_TEST_NIX_IMAGE=$(nix build --no-link --print-out-paths .#ci-guest.image) \
//! PLAYPEN_VMM=$(nix build --no-link --print-out-paths .#ci-guest.vmm)/bin/playpen-vmm \
//! SHELTER_TEST_APP=$(nix build --no-link --print-out-paths .#test-app) \
//! SHELTER_TEST_DATABASES=$(nix build --no-link --print-out-paths .#test-databases) \
//!     cargo nextest run -p shelter-effects --test vm
//! ```
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use playpen_nix::{
    CacheLimits, CacheScope, Limits, NixRunner, NixSession, RunnerConfig, SessionSpec,
};
use shelter_effects::app::{
    App, AppEnd, AppOutput, AppRuntime, AppVm, Disk, Provided, Reachable, Refused, RunningApp,
    START_LIMIT, Token, healthy,
};
use shelter_effects::{
    Certificate, Cgroups, DRY_RUN_LIMIT, EffectHost, EffectSource, Executor, ExecutorConfig, Mask,
    STATE_HOST, STATE_RULE,
};
use shelter_proto::runner::{EffectCredentialRuleRef, EffectJobConfig, RunnerJobStatus};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::time::Instant;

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
    let dir = shelter_testing::temp_dir();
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
            tokio::time::sleep(Duration::from_millis(50)).await;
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
    let limit = Duration::from_secs(8);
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

/// The apps of a test, all with the package in `SHELTER_TEST_APP`.
struct Apps {
    runtime: AppRuntime,
    package: String,
    dir: tempfile::TempDir,
}

impl Apps {
    fn open() -> Option<Self> {
        Self::with("SHELTER_TEST_APP")
    }

    /// Those with the package in the variable `package`.
    fn with(package: &str) -> Option<Self> {
        let Some(image) = std::env::var_os("PLAYPEN_TEST_NIX_IMAGE").map(PathBuf::from) else {
            eprintln!("skipped: PLAYPEN_TEST_NIX_IMAGE not set");
            return None;
        };
        let package = std::env::var(package).expect(package);
        let vmm = std::env::var_os("PLAYPEN_VMM").expect("PLAYPEN_VMM").into();
        let dir = shelter_testing::temp_dir();
        // As after a crash.
        std::fs::create_dir_all(dir.path().join("files/old")).unwrap();
        std::fs::create_dir_all(dir.path().join("sandboxes/old")).unwrap();
        let runtime = AppRuntime::open(vmm, &image, dir.path(), Cgroups::Off).unwrap();
        let apps = Self {
            runtime,
            package,
            dir,
        };
        assert_eq!(apps.left(), 0);
        Some(apps)
    }

    /// Writes the closure of the package as `Bundle::write_cache` of the server does.
    fn unpack(&self) -> impl FnOnce(&Path) -> anyhow::Result<()> + Send + 'static {
        let package = self.package.clone();
        move |dir| {
            let status = std::process::Command::new("nix")
                .args([
                    "--extra-experimental-features",
                    "nix-command",
                    "copy",
                    "--quiet",
                ])
                .arg("--to")
                .arg(format!("file://{}?compression=none", dir.display()))
                .arg(package)
                .status()?;
            anyhow::ensure!(status.success(), "nix copy failed");
            for part in ["log", "realisations"] {
                std::fs::create_dir_all(dir.join(part))?;
            }
            Ok(())
        }
    }

    async fn start(&self, app: &App) -> RunningApp {
        self.start_with(app, &Provided::default()).await
    }

    async fn start_with(&self, app: &App, provided: &Provided) -> RunningApp {
        let start = (self.runtime).start(app, &self.package, provided, self.unpack());
        start.await.unwrap()
    }

    /// How many VMs and closures are on the host.
    fn left(&self) -> usize {
        ["files", "sandboxes"]
            .map(|name| {
                std::fs::read_dir(self.dir.path().join(name))
                    .unwrap()
                    .count()
            })
            .iter()
            .sum()
    }

    /// The processes of its VMs. Each has a file of its sandbox among its arguments.
    fn pids(&self) -> Vec<i32> {
        let sandboxes = self.dir.path().join("sandboxes");
        let sandboxes = sandboxes.as_os_str().as_encoded_bytes();
        let processes = std::fs::read_dir("/proc").unwrap().flatten();
        processes
            .filter(|dir| {
                // One that just ended has no arguments.
                let arguments = std::fs::read(dir.path().join("cmdline")).unwrap_or_default();
                let mut parts = arguments.windows(sandboxes.len());
                parts.any(|part| part == sandboxes)
            })
            .filter_map(|dir| dir.file_name().to_str()?.parse().ok())
            .collect()
    }

    async fn nothing_is_left(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.left() + self.pids().len() > 0 {
            assert!(
                Instant::now() < deadline,
                "{} files and {} processes left",
                self.left(),
                self.pids().len()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn app(arguments: &[&str]) -> App {
    let command = std::iter::once(&"bin/test-app").chain(arguments);
    App {
        command: command.map(ToString::to_string).collect(),
        port: 4321,
        health: Some("/".into()),
        secrets: Default::default(),
        hosts: Default::default(),
        data: false,
        try_network: false,
    }
}

/// Sends a `GET` for `target` with more header lines.
async fn request(vm: &RunningApp, target: &str, headers: &str) -> UnixStream {
    let mut stream = vm.connect().await.unwrap();
    let head = format!("GET {target} HTTP/1.1\r\nHost: x\r\n{headers}\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

/// The whole answer to a `GET`.
async fn get(vm: &RunningApp, target: &str) -> String {
    let mut answer = String::new();
    let mut stream = request(vm, target, "").await;
    stream.read_to_string(&mut answer).await.unwrap();
    answer
}

/// All output until the end, and the end.
async fn output(vm: &RunningApp) -> (String, AppEnd) {
    let mut all = Vec::new();
    loop {
        match vm.next_output().await {
            AppOutput::Text(text) => all.extend(text),
            AppOutput::Blocked(line) => all.extend(format!("{line}\n").into_bytes()),
            AppOutput::Ended(end) => return (String::from_utf8(all).unwrap(), end),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_answers_as_a_user_without_network_and_ends_on_sigterm() {
    let Some(apps) = Apps::open() else { return };
    // The words of its command reach it as they are.
    let app = app(&["--public", "a b $HOME;"]);
    let vm = apps.start(&app).await;
    let host = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = host.local_addr().unwrap().port();
    let visit = async {
        healthy(&vm, &app, Instant::now() + START_LIMIT)
            .await
            .unwrap();
        let about = get(&vm, "/about").await;
        let (_, about) = about.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            about,
            format!(
                "env HOME=/home/agent\nenv IS_SANDBOX=1\nenv LANG=C.UTF-8\nenv LOGNAME=agent\n\
                 env PATH={}/bin\nenv PORT=4321\nenv SHELL=/bin/sh\nenv TERM=dumb\nenv USER=agent\n\
                 argument --public\nargument a b $HOME;\n\
                 Uid:\t1000\t1000\t1000\t1000\nGroups:\t1000 \n\
                 directory /home/agent\nhome Ok(\"x\")\n",
                apps.package
            )
        );
        assert!(get(&vm, "/reach?4321").await.ends_with("\ntrue\n"));
        let reach = format!("/reach?{host}");
        assert!(get(&vm, &reach).await.ends_with("\nfalse\n"));

        // The first event arrives before the last one is made.
        let mut events = request(&vm, "/stream", "").await;
        let (mut seen, mut piece) = (String::new(), [0; 1024]);
        while !seen.contains("data: 1") {
            let read = events.read(&mut piece).await.unwrap();
            assert_ne!(read, 0, "{seen}");
            seen.push_str(std::str::from_utf8(&piece[..read]).unwrap());
        }
        assert!(!seen.contains("data: 4"), "{seen}");
        events.read_to_string(&mut seen).await.unwrap();
        assert!(seen.ends_with("data: 4\n\n"), "{seen}");

        let key = "Upgrade: websocket\r\nConnection: Upgrade\r\n\
                   Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
        let mut socket = request(&vm, "/websocket", key).await;
        // "hey" and then a close, with the mask 1 2 3 4.
        let sent = b"\x81\x83\x01\x02\x03\x04igz\x88\x80\x01\x02\x03\x04";
        socket.write_all(sent).await.unwrap();
        let mut answer = Vec::new();
        socket.read_to_end(&mut answer).await.unwrap();
        let answer = String::from_utf8_lossy(&answer).into_owned();
        assert!(answer.starts_with("HTTP/1.1 101 "), "{answer}");
        assert!(answer.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "{answer}");
        assert!(answer.contains("\u{3}hey"), "{answer}");

        // One that hangs doesn't keep the VM.
        let mut hanging = request(&vm, "/hang", "").await;
        vm.stop().await;
        assert_eq!(apps.left(), 0);
        assert_eq!(hanging.read(&mut piece).await.unwrap_or(0), 0);
        assert!(vm.connect().await.is_err());
        vm.stop().await;
    };
    let ((), (output, end)) = tokio::join!(visit, output(&vm));
    assert_eq!(end, AppEnd::Exited(0), "{output}");
    assert_eq!(vm.next_output().await, AppOutput::Ended(end));
    for part in [
        "argument a b $HOME;",
        "to standard error\n",
        "got SIGTERM\n",
    ] {
        assert!(output.contains(part), "{part} is not in {output}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_secrets_of_an_app_are_only_in_the_memory_of_its_vm() {
    let Some(apps) = Apps::open() else { return };
    let app = app(&[]);
    // More than one frame of the protocol, and not all of it text.
    let long = "line of a key\u{0}\n".repeat(1024);
    let provided = Provided {
        preview: true,
        files: [
            ("SESSION_KEY", "hunter2-on-no-disk\n"),
            ("LONG", long.as_str()),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into(),
        ..Provided::default()
    };
    let vm = apps.start_with(&app, &provided).await;
    let visit = async {
        let deadline = Instant::now() + START_LIMIT;
        healthy(&vm, &app, deadline).await.unwrap();
        // Of the user of the program, and of nobody else.
        for name in ["SESSION_KEY", "LONG"] {
            let answer = get(&vm, &format!("/secret?{name}")).await;
            assert!(answer.ends_with("\r\n\r\n1000 400\n1000 500\n"), "{answer}");
        }
        let about = get(&vm, "/about").await;
        for line in [
            "env SESSION_KEY_FILE=/run/secrets/SESSION_KEY\n",
            "env LONG_FILE=/run/secrets/LONG\n",
            "env SHELTER_PREVIEW=1\n",
        ] {
            assert!(about.contains(line), "{about}");
        }
        assert!(!about.contains("hunter2"), "{about}");
        let is_on_disk = |text: &str| {
            let mut search = std::process::Command::new("grep");
            search.args(["--recursive", "--quiet", "--fixed-strings", "--text"]);
            let found = search.arg(text).arg(apps.dir.path()).status().unwrap();
            assert!(found.code().is_some_and(|code| code < 2), "{found}");
            found.success()
        };
        // The program is there.
        assert!(is_on_disk("to standard error"));
        assert!(!is_on_disk("hunter2-on-no-disk"));
        vm.stop().await;
    };
    let ((), (printed, _)) = tokio::join!(visit, output(&vm));
    assert!(printed.contains("secret: hunter2-on-no-disk\n"));
    assert!(printed.contains(&format!("secret: {long}")));
    let mut mask = Mask::new(provided.files.values().map(String::as_str));
    let mut log = Vec::new();
    mask.push(printed.as_bytes(), |text| log.extend_from_slice(text));
    mask.cut(|text| log.extend_from_slice(text));
    let log = String::from_utf8(log).unwrap();
    assert!(
        log.contains("secret: ***\n") && !log.contains("hunter2"),
        "{log}"
    );
}

/// Takes one connection after the other. Answers an HTTP request with its head, and says when the end of any
/// other came.
async fn listener() -> (u16, tokio::sync::mpsc::UnboundedReceiver<String>) {
    listener_at(0).await
}

async fn listener_at(port: u16) -> (u16, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (heard, hears) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let heard = heard.clone();
            tokio::spawn(async move {
                let mut piece = [0; 4096];
                let read = stream.read(&mut piece).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&piece[..read]).into_owned();
                if text.starts_with("GET ") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nhello, guest\n")
                        .await;
                    let _ = heard.send(text);
                    return;
                }
                let _ = heard.send(text);
                while stream.read(&mut piece).await.is_ok_and(|read| read > 0) {}
                let _ = heard.send("the end".into());
            });
        }
    });
    (port, hears)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_reaches_its_hosts_and_nothing_else() {
    let Some(apps) = Apps::open() else { return };
    let app = app(&[]);
    let (open, mut hears) = listener().await;
    let (closed, mut hears_nothing) = listener().await;
    let (database, mut hears_tunnel) = listener().await;
    let database = format!("127.0.0.1:{database}");
    let (own, private) = (format!("127.0.0.1:{open}"), format!("localhost:{closed}"));
    let host = |host: &str, allow_private: bool| Reachable {
        host: host.into(),
        allow_private,
    };
    let provided = Provided {
        // The second one is allowed, but leads to a private address.
        hosts: vec![
            host(&own, true),
            host(&database, true),
            host(&private, false),
        ],
        tokens: vec![Token {
            name: "STRIPE".into(),
            header: "authorization".into(),
            placeholder: "shlsec_placeholder".into(),
            value: "real-value".into(),
            hosts: vec![own.clone()],
        }],
        ..Provided::default()
    };
    let vm = apps.start_with(&app, &provided).await;
    let visit = async {
        let deadline = Instant::now() + START_LIMIT;
        healthy(&vm, &app, deadline).await.unwrap();
        let about = get(&vm, "/about").await;
        for line in [
            "env STRIPE=shlsec_placeholder\n",
            "env HTTPS_PROXY=http://127.0.0.1:3128\n",
        ] {
            assert!(about.contains(line), "{about}");
        }
        assert!(!about.contains("real-value"), "{about}");

        let answer = get(&vm, &format!("/proxy?{own}")).await;
        assert!(answer.contains("hello, guest"), "{answer}");
        // It isn't encrypted, so the value stays here.
        let heard = hears.recv().await.unwrap();
        assert!(
            heard.contains("shlsec_placeholder") && !heard.contains("real-value"),
            "{heard}"
        );
        assert!(vm.uses().await.is_empty());

        for (target, why) in [
            (format!("127.0.0.1:{closed}"), "is not allowed"),
            (format!("localhost:{open}"), "is not allowed"),
            ("169.254.169.254".to_owned(), "is not allowed"),
            ("other.example".to_owned(), "is not allowed"),
            (private.clone(), "resolves to a private"),
        ] {
            let answer = get(&vm, &format!("/proxy?{target}")).await;
            assert!(
                answer.contains("403 Forbidden") && answer.contains(why),
                "{answer}"
            );
        }
        // Nor without the proxy.
        assert!(
            get(&vm, &format!("/reach?{open}"))
                .await
                .ends_with("\nfalse\n")
        );
        assert!(hears_nothing.try_recv().is_err());

        // The end of the app ends its connections.
        let answer = get(&vm, &format!("/tunnel?{database}")).await;
        assert!(answer.contains("HTTP/1.1 200 OK\r\n"), "{answer}");
        let next = async |hears: &mut tokio::sync::mpsc::UnboundedReceiver<String>| {
            let next = tokio::time::timeout(Duration::from_secs(10), hears.recv()).await;
            next.unwrap().unwrap()
        };
        assert_eq!(next(&mut hears_tunnel).await, "through the tunnel");
        assert!(hears_tunnel.try_recv().is_err());
        vm.stop().await;
        assert_eq!(next(&mut hears_tunnel).await, "the end");
    };
    let ((), (output, _)) = tokio::join!(visit, output(&vm));
    for line in [
        format!("Blocked: 127.0.0.1:{closed} is not allowed.\n"),
        "Blocked: 169.254.169.254:80 is not allowed.\n".to_owned(),
        format!("Blocked: {private} leads to an address that only an admin can allow.\n"),
    ] {
        assert_eq!(output.matches(&*line).count(), 1, "{line} in {output}");
    }

    // Without hosts there is no proxy.
    let vm = apps.start(&app).await;
    let visit = async {
        let deadline = Instant::now() + START_LIMIT;
        healthy(&vm, &app, deadline).await.unwrap();
        assert!(get(&vm, "/reach?3128").await.ends_with("\nfalse\n"));
        vm.stop().await;
    };
    tokio::join!(visit, self::output(&vm));
}

/// Hosts that may lead to this machine, as names below `localhost` do.
fn with_hosts(hosts: &[&str]) -> Provided {
    let hosts = hosts.iter().map(|host| Reachable {
        host: (*host).to_owned(),
        allow_private: true,
    });
    Provided {
        hosts: hosts.collect(),
        ..Provided::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_client_reaches_the_hosts_of_its_environment_by_name() {
    let Some(apps) = Apps::open() else { return };
    let app = app(&[]);
    let (live, mut hears_live) = listener().await;
    let (test, mut hears_test) = listener().await;
    let (live, test) = (
        format!("live.localhost:{live}"),
        format!("test.localhost:{test}"),
    );
    // `localhost` is the VM itself, so it gets no tunnel, and its app starts anyway.
    let production = with_hosts(&[&live, "localhost:5432", "api.example.com"]);
    let preview = Provided {
        preview: true,
        ..with_hosts(&[&test])
    };
    let (production, preview) = tokio::join!(
        apps.start_with(&app, &production),
        apps.start_with(&app, &preview)
    );
    let visit = async {
        let deadline = Instant::now() + START_LIMIT;
        for vm in [&production, &preview] {
            healthy(vm, &app, deadline).await.unwrap();
        }
        let ask = async |vm: &RunningApp, host: &str| {
            let answer = get(vm, &format!("/client?{host}")).await;
            answer.split_once("\r\n\r\n").unwrap().1.to_owned()
        };
        let own = ask(&production, &live).await;
        assert!(own.contains("hello, guest"), "{own}");
        let own_address = own.split(' ').next().unwrap();
        assert!(
            own_address.starts_with("127.") && own_address != "127.0.0.1",
            "{own}"
        );
        let own = ask(&preview, &test).await;
        assert!(own.contains("hello, guest"), "{own}");
        hears_live.recv().await.unwrap();
        hears_test.recv().await.unwrap();

        // Neither by its name, nor at the address that it has in the other VM, nor by asking the proxy.
        let port = live.split_once(':').unwrap().1;
        for host in [
            &live,
            &format!("{own_address}:{port}"),
            &format!("test.localhost:{port}"),
        ] {
            let refused = ask(&preview, host).await;
            assert!(refused.starts_with("error: "), "{host}: {refused}");
        }
        let refused = get(&preview, &format!("/tunnel?{live}")).await;
        assert!(refused.contains("403 Forbidden"), "{refused}");
        assert!(ask(&production, &test).await.starts_with("error: "));
        assert!(hears_live.try_recv().is_err() && hears_test.try_recv().is_err());
        tokio::join!(production.stop(), preview.stop());
    };
    let ((), _, (printed, _)) = tokio::join!(visit, output(&production), output(&preview));
    let line = format!("Blocked: {live} is not allowed.\n");
    assert_eq!(printed.matches(&*line).count(), 1, "{printed}");
}

/// Two names whose hash is the same: Playpen leads a name to an address that depends on it alone.
#[tokio::test(flavor = "multi_thread")]
async fn two_hosts_with_the_same_address_are_refused_by_name() {
    let Some(apps) = Apps::open() else { return };
    let address = |name: &str| {
        let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
        hash % (0x7fff_fffe - 0x7f00_0100 + 1)
    };
    let mut names = std::collections::HashMap::new();
    let (one, other) = (0..)
        .map(|index| format!("db-{index}.localhost"))
        .find_map(|name| Some((names.insert(address(&name), name.clone())?, name)))
        .unwrap();
    let provided = with_hosts(&[&format!("{one}:5432"), &format!("{other}:6379")]);
    let app = app(&[]);
    let start = (apps.runtime).start(&app, &apps.package, &provided, apps.unpack());
    let error = start.await.err().expect("it started");
    let Some(Refused(why)) = error.downcast_ref() else {
        panic!("{error:#}");
    };
    let text = format!(
        "The app can't have both hosts {one} and {other}: their names happen to get the same address in its virtual \
         machine. Use another name for one of them."
    );
    assert_eq!(*why, text);
    apps.nothing_is_left().await;
    // On the ports of the web, neither needs one.
    let vm = apps.start_with(&app, &with_hosts(&[&one, &other])).await;
    vm.stop().await;
}

/// A server of the tests, on this machine. Dropping it kills it.
struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// With TLS, and with a certificate for the name that the app has to check.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_with_data_and_a_secret_reaches_postgresql_and_redis_by_name() {
    let Some(databases) = std::env::var_os("SHELTER_TEST_DATABASES") else {
        eprintln!("skipped: SHELTER_TEST_DATABASES not set");
        return;
    };
    let Some(mut apps) = Apps::open() else { return };
    let databases = PathBuf::from(databases);
    apps.package = databases.to_str().unwrap().to_owned();
    let dir = shelter_testing::temp_dir();
    let dir = dir.path();
    let command = |name: &str| {
        // PostgreSQL looks for its other files beside it.
        let program = databases.join("bin").join(name).canonicalize().unwrap();
        let mut command = std::process::Command::new(program);
        command.current_dir(dir).env("LC_ALL", "C");
        command.stdout(std::process::Stdio::null());
        command
    };
    let done = |command: &mut std::process::Command| {
        let status = command
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "{command:?}");
    };
    done(
        command("openssl")
            .args([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
            ])
            .args(["-subj", "/CN=db", "-keyout", "key.pem", "-out", "cert.pem"])
            .args([
                "-addext",
                "subjectAltName=DNS:pg.localhost,DNS:redis.localhost,DNS:web.localhost",
            ]),
    );
    std::fs::write(dir.join("password"), "hunter2-hunter2").unwrap();
    done(command("initdb").args([
        "-D",
        "pg",
        "-U",
        "app",
        "--auth=scram-sha-256",
        "--pwfile=password",
        "--no-sync",
    ]));
    // Free a moment ago.
    let port = || {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    };
    let (postgres, redis, web) = (port(), port(), port());
    let _postgres = command("postgres")
        .args([
            "-D",
            "pg",
            "-h",
            "127.0.0.1",
            "-k",
            "",
            "-p",
            &postgres.to_string(),
        ])
        .args([
            "-c",
            "ssl=on",
            "-c",
            "ssl_cert_file=../cert.pem",
            "-c",
            "ssl_key_file=../key.pem",
        ])
        .spawn()
        .map(Server)
        .unwrap();
    let _redis = command("redis-server")
        .args([
            "--bind",
            "127.0.0.1",
            "--port",
            "0",
            "--tls-port",
            &redis.to_string(),
        ])
        .args([
            "--tls-cert-file",
            "cert.pem",
            "--tls-key-file",
            "key.pem",
            "--tls-ca-cert-file",
            "cert.pem",
        ])
        .args([
            "--tls-auth-clients",
            "no",
            "--requirepass",
            "hunter2-hunter2",
            "--save",
            "",
        ])
        .spawn()
        .map(Server)
        .unwrap();
    let _web = command("openssl")
        .args(["s_server", "-www", "-accept", &web.to_string()])
        .args(["-cert", "cert.pem", "-key", "key.pem"])
        .stdin(std::process::Stdio::null())
        .spawn()
        .map(Server)
        .unwrap();
    for port in [postgres, redis, web] {
        let deadline = Instant::now() + Duration::from_secs(60);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "no server at {port}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    let script = format!(
        r#"
        set -e
        export PGPASSFILE=$HOME/pgpass PGCONNECT_TIMEOUT=20
        echo "*:*:*:*:$(cat $PASSWORD_FILE)" > $PGPASSFILE; chmod 600 $PGPASSFILE
        db="host=pg.localhost port={postgres} user=app dbname=postgres sslmode=verify-full sslrootcert=$CA_FILE"
        psql "$db" -Atc "create table t as select n from generate_series(1, 200000) n" -c "select 'sum', sum(n) from t"
        psql "$db" -Atc "select 'encrypted', ssl from pg_stat_ssl where pid = pg_backend_pid()"
        psql "$db" -Atc "copy t to stdout" | wc -l
        export REDISCLI_AUTH=$(cat $PASSWORD_FILE)
        ask() {{ redis-cli -h redis.localhost -p {redis} --tls --cacert $CA_FILE --sni redis.localhost "$@"; }}
        ask set key value-from-redis; ask get key
        psql "${{db/pg.localhost/redis.localhost}}" -c "select 1" 2>&1 | head -c 300
        # As in the test of the web ports, the proxy opens this one for the secret, and ends it there. For curl,
        # `localhost` in a name is always this machine.
        curl -sS --noproxy "" -H "Authorization: Bearer $STRIPE" https://web.localhost:{web}/
        [ ! -e /data/rows ] || echo "before: $(wc -l < /data/rows) rows"
        psql "$db" -Atc "copy t to stdout" > /data/rows
        psql "$db" -Atc "drop table t"
        "#
    );
    let app = App {
        command: vec!["bin/bash".into(), "-c".into(), script],
        ..app(&[])
    };
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    let files = [("CA", read("cert.pem")), ("PASSWORD", read("password"))];
    let web = format!("web.localhost:{web}");
    let hosts = [
        &format!("pg.localhost:{postgres}"),
        &format!("redis.localhost:{redis}"),
        &web,
    ];
    let provided = Provided {
        files: files.map(|(name, value)| (name.to_owned(), value)).into(),
        tokens: vec![Token {
            name: "STRIPE".into(),
            header: "authorization".into(),
            placeholder: "shlsec_placeholder".into(),
            value: "real-value".into(),
            hosts: vec![web.clone()],
        }],
        disk: disk(&apps, 256).await.disk,
        ..with_hosts(&hosts.map(|host| &**host))
    };
    let mut printed = String::new();
    for start in 0..2 {
        let vm = apps.start_with(&app, &provided).await;
        let (said, end) = output(&vm).await;
        vm.stop().await;
        assert_eq!(end, AppEnd::Exited(0), "{said}");
        for line in [
            "sum|20000100000\n",
            "encrypted|t\n",
            "\n200000\n",
            "\nOK\nvalue-from-redis\n",
            &format!("playpen egress: {web}"),
        ] {
            assert!(said.contains(line), "{line} is not in {said}");
        }
        assert_eq!(said.contains("before: 200000 rows\n"), start == 1, "{said}");
        assert!(!said.contains("real-value"), "{said}");
        printed = said;
    }
    // That port is only open for the other name.
    assert!(printed.contains("Connection refused"), "{printed}");
}

/// Set in the network namespace of a test, see [`runs_in_namespace`].
const IN_NAMESPACE: &str = "SHELTER_TEST_IN_NAMESPACE";

/// The names are in a file, which the name service of the system would not read. Nix asks its daemon, as this user
/// looks like root there.
const NAMESPACE: &str = r#"
set -e
ip link set lo up
ip addr add 9.9.9.9/32 dev lo
mount --bind "$1" "$(readlink -f /etc/hosts)"
if [ -d /run/nscd ]; then mount -t tmpfs none /run/nscd; fi
export NIX_REMOTE=daemon
exec "$2" --exact "$3" --nocapture
"#;

/// Runs `test` once more, where this machine has the public address 9.9.9.9 for itself alone, all ports are free, and
/// the lines `names` say where names lead. False for the one who is there already. True once it passed, or without
/// `needs`, a variable.
fn runs_in_namespace(test: &str, names: &str, needs: &str) -> bool {
    if std::env::var_os(IN_NAMESPACE).is_some() {
        return false;
    }
    if std::env::var_os(needs).is_none() {
        eprintln!("skipped: {needs} not set");
        return true;
    }
    let dir = shelter_testing::temp_dir();
    let hosts = dir.path().join("hosts");
    std::fs::write(&hosts, format!("127.0.0.1 localhost\n{names}")).unwrap();
    let mut run = std::process::Command::new("unshare");
    run.args(["-Urnm", "sh", "-c", NAMESPACE, "sh"]).arg(&hosts);
    run.arg(std::env::current_exe().unwrap()).arg(test);
    let run = run.env(IN_NAMESPACE, "1").output().unwrap();
    let text = String::from_utf8_lossy(&run.stdout) + String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success() && text.contains("1 passed"), "{text}");
    true
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_reaches_this_machine_by_no_name() {
    let names = "9.9.9.9 own.example admin.example\n168.63.129.16 azure.example\n";
    let test = "an_app_reaches_this_machine_by_no_name";
    if runs_in_namespace(test, names, "PLAYPEN_TEST_NIX_IMAGE") {
        return;
    }
    let apps = Apps::open().unwrap();
    let app = app(&[]);
    let (port, mut hears) = listener().await;
    let [own, admin, azure] =
        ["own", "admin", "azure"].map(|name| format!("{name}.example:{port}"));
    let hosts = [(&own, false), (&admin, true), (&azure, false)];
    let hosts = hosts.map(|(host, allow_private)| Reachable {
        host: host.clone(),
        allow_private,
    });
    let provided = Provided {
        hosts: hosts.into(),
        ..Provided::default()
    };
    let vm = apps.start_with(&app, &provided).await;
    let visit = async {
        let deadline = Instant::now() + START_LIMIT;
        healthy(&vm, &app, deadline).await.unwrap();
        for host in [&own, &azure] {
            let answer = get(&vm, &format!("/proxy?{host}")).await;
            assert!(answer.contains("403 Forbidden"), "{host}: {answer}");
        }
        assert!(hears.try_recv().is_err());
        // An admin said that this one may.
        let answer = get(&vm, &format!("/proxy?{admin}")).await;
        assert!(answer.contains("hello, guest"), "{answer}");
        vm.stop().await;
    };
    let ((), (output, _)) = tokio::join!(visit, output(&vm));
    for host in [&own, &azure] {
        let line = format!("Blocked: {host} leads to an address that only an admin can allow.\n");
        assert_eq!(output.matches(&*line).count(), 1, "{line} in {output}");
    }
}

/// Some clients, such as Ruby's, take no proxy for a name that leads to 127.x, as one with a tunnel does.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_with_a_database_keeps_its_web_ports_and_their_rules() {
    let names = "127.0.0.1 both.example other.example database.example gone.example\n\
                 9.9.9.9 own.example\n10.200.0.1 private.example\n";
    let test = "a_host_with_a_database_keeps_its_web_ports_and_their_rules";
    if runs_in_namespace(test, names, "SHELTER_TEST_DATABASES") {
        return;
    }
    let mut apps = Apps::open().unwrap();
    apps.package = std::env::var("SHELTER_TEST_DATABASES").unwrap();
    let dir = shelter_testing::temp_dir();
    let dir = dir.path();
    let openssl = || {
        let mut openssl = std::process::Command::new(format!("{}/bin/openssl", apps.package));
        openssl.current_dir(dir).stdin(std::process::Stdio::null());
        openssl.stdout(std::process::Stdio::null());
        openssl.stderr(std::process::Stdio::null());
        openssl
    };
    let made = openssl()
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=web",
        ])
        .args(["-keyout", "key.pem", "-out", "cert.pem"])
        .args([
            "-addext",
            "subjectAltName=DNS:both.example,DNS:other.example",
        ])
        .status();
    assert!(made.unwrap().success());
    let (_, mut hears) = listener_at(80).await;
    let _https = openssl()
        .args([
            "s_server", "-www", "-accept", "443", "-cert", "cert.pem", "-key", "key.pem",
        ])
        .spawn()
        .map(Server)
        .unwrap();
    while std::net::TcpStream::connect("127.0.0.1:443").is_err() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let host = |host: &str, allow_private: bool| Reachable {
        host: host.into(),
        allow_private,
    };
    let provided = Provided {
        files: [(
            "CA".to_owned(),
            std::fs::read_to_string(dir.join("cert.pem")).unwrap(),
        )]
        .into(),
        tokens: vec![Token {
            name: "STRIPE".into(),
            header: "authorization".into(),
            placeholder: "shlsec_placeholder".into(),
            value: "real-value".into(),
            hosts: vec!["both.example".into()],
        }],
        hosts: vec![
            host("both.example", true),
            // The same port twice is one tunnel.
            host("both.example:443", true),
            host("both.example:5432", true),
            host("database.example:5432", true),
            host("other.example", true),
            host("other.example:5432", true),
            host("own.example", false),
            host("own.example:5432", false),
            host("private.example", false),
            // That an admin allowed this port says nothing of the web.
            host("private.example:5432", true),
        ],
        ..Provided::default()
    };
    let script = r#"
        ask() { echo "== $1"; shift
            curl -sS --max-time 20 -H "Authorization: Bearer $STRIPE" -w '\nstatus %{http_code}\n' "$@" 2>&1; }
        ask http --noproxy '*' http://both.example/
        ask https --noproxy '*' https://both.example/
        ask other-https --noproxy '*' --cacert $CA_FILE https://other.example/
        for name in own private database gone; do
            ask $name-http --noproxy '*' http://$name.example/
            ask $name-https --noproxy '*' https://$name.example/
            ask $name-proxy http://$name.example/
        done
        echo "== end"
    "#;
    let app = App {
        command: vec!["bin/bash".into(), "-c".into(), script.into()],
        ..app(&[])
    };
    let vm = apps.start_with(&app, &provided).await;
    let (printed, _) = output(&vm).await;
    let uses = vm.uses().await;
    vm.stop().await;
    let said = |name: &str| {
        let part = printed.split_once(&format!("== {name}\n"));
        let part = part.unwrap_or_else(|| panic!("{name}: {printed}")).1;
        part.split("== ").next().unwrap()
    };
    assert!(said("http").contains("hello, guest"), "{printed}");
    // The proxy opened this TLS, as it does for the hosts of a secret. It gives the value to no server without a
    // public certificate, so there the test ends.
    let https = said("https");
    assert!(
        https.contains("playpen egress: both.example:443"),
        "{printed}"
    );
    assert!(https.contains("status 502"), "{printed}");
    // It passed this one on unopened, up to the certificate of the server, so it added nothing.
    assert!(said("other-https").contains("status 200"), "{printed}");
    let heard = hears.recv().await.unwrap();
    assert!(heard.contains("Bearer shlsec_placeholder"), "{heard}");
    assert!(hears.try_recv().is_err());
    assert!(!printed.contains("real-value"), "{printed}");

    // The proxy refuses the first two by their address, which curl may notice while it still connects. The third has
    // no web port, and the last isn't there.
    let refused = ["reset", "Could not connect"];
    for (name, why) in [
        ("own", &refused[..]),
        ("private", &refused[..]),
        ("database", &["Could not connect"]),
        ("gone", &["Could not resolve host"]),
    ] {
        for scheme in ["http", "https"] {
            let said = said(&format!("{name}-{scheme}"));
            assert!(
                why.iter().any(|why| said.contains(why)) && said.contains("status 000"),
                "{name}: {printed}"
            );
        }
        assert!(
            said(&format!("{name}-proxy")).contains("status 403"),
            "{printed}"
        );
    }
    for name in ["own", "private"] {
        for port in [80, 443] {
            let why = "leads to an address that only an admin can allow";
            let line = format!("Blocked: {name}.example:{port} {why}.\n");
            assert_eq!(printed.matches(&*line).count(), 1, "{line} {printed}");
        }
    }
    assert!(uses.is_empty(), "{uses:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_prints_without_end_waits_and_is_killed() {
    let Some(apps) = Apps::open() else { return };
    let app = app(&[]);
    let vm = apps.start(&app).await;
    let deadline = Instant::now() + START_LIMIT;
    healthy(&vm, &app, deadline).await.unwrap();
    get(&vm, "/ignore-sigterm").await;
    let mut printing = request(&vm, "/print?1073741824", "").await;

    // It is read at a rate, however much there is.
    let started = Instant::now();
    let mut read = 0;
    while started.elapsed() < Duration::from_secs(3) {
        match vm.next_output().await {
            AppOutput::Text(text) => read += text.len(),
            AppOutput::Blocked(line) => panic!("{line}"),
            AppOutput::Ended(end) => panic!("{end:?}"),
        }
    }
    let most = started.elapsed().as_secs_f64() * f64::from(1 << 20) + f64::from(1 << 17);
    assert!(read > 1 << 20 && (read as f64) < most, "{read} bytes");
    // Without a reader the program waits.
    let waits = tokio::time::timeout(Duration::from_secs(1), printing.read_u8()).await;
    assert!(waits.is_err());

    // It doesn't end by itself.
    let started = Instant::now();
    vm.stop().await;
    assert!(started.elapsed() >= Duration::from_secs(5));
    assert_eq!(apps.left(), 0);
    assert!(matches!(output(&vm).await.1, AppEnd::Lost(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_logs_short_lines_does_not_wait_for_its_log() {
    let Some(apps) = Apps::open() else { return };
    let app = app(&[]);
    let vm = apps.start(&app).await;
    let visit = async {
        let deadline = Instant::now() + START_LIMIT;
        healthy(&vm, &app, deadline).await.unwrap();
        let answer = get(&vm, "/log?3000").await;
        let slowest = answer.trim_end().rsplit_once('\n').unwrap().1;
        assert!(slowest.parse::<u64>().unwrap() < 500, "{slowest} ms");
        let started = Instant::now();
        vm.stop().await;
        assert!(started.elapsed() < Duration::from_secs(3));
    };
    let ((), (output, end)) = tokio::join!(visit, output(&vm));
    assert_eq!(end, AppEnd::Exited(0));
    let line = "x".repeat(99);
    assert_eq!(output.lines().filter(|text| *text == line).count(), 9000);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_an_app_says_how_it_came() {
    let Some(apps) = Apps::open() else { return };
    let missing = App {
        command: vec!["bin/missing".into()],
        ..app(&[])
    };
    let exiting = app(&["--exit", "7"]);
    let (vm, exits) = tokio::join!(apps.start(&missing), apps.start(&exiting));
    let (text, end) = output(&vm).await;
    assert_eq!(end, AppEnd::Exited(126));
    assert!(text.contains("bin/missing: No such file"), "{text}");
    vm.stop().await;
    assert_eq!(output(&exits).await.1, AppEnd::Exited(7));
    // Without `stop`.
    drop(exits);
    apps.nothing_is_left().await;

    let app = app(&[]);
    let vm = apps.start(&app).await;
    let deadline = Instant::now() + START_LIMIT;
    healthy(&vm, &app, deadline).await.unwrap();
    let fill = async { request(&vm, "/fill?4096", "").await.read_u8().await };
    let (answer, (_, end)) = tokio::join!(fill, output(&vm));
    assert!(answer.is_err());
    assert_eq!(end, AppEnd::Killed(9));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_fails_or_is_cancelled_leaves_nothing() {
    let Some(apps) = Apps::open() else { return };
    let app = app(&[]);
    let start = async |unpack: fn(&Path) -> anyhow::Result<()>| {
        let provided = Provided::default();
        let started = (apps.runtime).start(&app, &apps.package, &provided, unpack);
        let started = started.await;
        let error = started.err().expect("it started").to_string();
        apps.nothing_is_left().await;
        error
    };
    let error = start(|dir| {
        std::fs::write(dir.join("half"), "x")?;
        anyhow::bail!("no space")
    });
    assert_eq!(error.await, "unpack the closure");
    let error = start(|_| Ok(())).await;
    assert!(error.starts_with("import the closure: "), "{error}");

    // While it unpacks. The thread goes on, and ends after the start is gone.
    let provided = Provided::default();
    let (begins, begun) = tokio::sync::oneshot::channel();
    let (ends, ended) = std::sync::mpsc::channel::<()>();
    let start = (apps.runtime).start(&app, &apps.package, &provided, move |_| {
        begins.send(()).unwrap();
        let _ = ended.recv();
        Ok(())
    });
    tokio::select! {
        _ = start => panic!("it started without its closure"),
        begun = begun => begun.unwrap(),
    }
    assert_eq!((apps.left(), apps.pids().len()), (1, 0));
    drop(ends);
    apps.nothing_is_left().await;

    // Each time it has to wait for something: first the first time, then the second, until it waits no more. How
    // long anything takes doesn't matter.
    let mut with_vm = 0;
    for waits in 1.. {
        let start = (apps.runtime).start(&app, &apps.package, &provided, apps.unpack());
        let mut start = Box::pin(start);
        let mut left = waits;
        let started = std::future::poll_fn(|context| {
            let polled = start.as_mut().poll(context).map(Some);
            left -= usize::from(polled.is_pending());
            if left == 0 { Poll::Ready(None) } else { polled }
        });
        let started = started.await;
        let has_vm = !apps.pids().is_empty();
        drop(start);
        let is_done = started.map(Result::unwrap).is_some();
        apps.nothing_is_left().await;
        if is_done {
            break;
        }
        with_vm += usize::from(has_vm);
    }
    // While it boots, and for each command in it.
    assert!(with_vm >= 3, "{with_vm} of them had a VM");
}

/// The disk of an app, with a file system.
async fn disk(apps: &Apps, size_mib: u32) -> Provided {
    let path = apps.dir.path().join("data.img");
    let file = std::fs::File::create_new(&path).unwrap();
    file.set_len(u64::from(size_mib) << 20).unwrap();
    apps.runtime.format(&path).await.unwrap();
    Provided {
        disk: Some(Disk { path, size_mib }),
        ..Provided::default()
    }
}

async fn open(apps: &Apps, app: &App, provided: &Provided) -> RunningApp {
    let vm = apps.start_with(app, provided).await;
    let deadline = Instant::now() + START_LIMIT;
    healthy(&vm, app, deadline).await.unwrap();
    vm
}

/// Stops it as the server does, which reads its output meanwhile.
async fn stop(vm: &RunningApp) {
    tokio::join!(vm.stop(), output(vm));
}

/// The body of the answer to a `GET` for `target`.
async fn body(vm: &RunningApp, target: &str) -> String {
    let answer = get(vm, target).await;
    let (_, body) = answer.split_once("\r\n\r\n").unwrap_or_default();
    body.to_owned()
}

/// Whether the file system was unmounted, so that no journal is left to read.
fn is_clean(disk: &Path) -> bool {
    use std::os::unix::fs::FileExt as _;

    let mut block = [0; 1024];
    let file = std::fs::File::open(disk).unwrap();
    file.read_exact_at(&mut block, 1024).unwrap();
    assert_eq!(block[56..58], [0x53, 0xef], "no ext4");
    // The state, and the feature that says that the journal has something.
    block[58] & 1 == 1 && block[96] & 4 == 0
}

#[tokio::test]
async fn the_data_of_an_app_outlives_its_machine() {
    let Some(apps) = Apps::open() else { return };
    let app = app(&[]);
    // Without data, there is no folder for it.
    let vm = apps.start(&app).await;
    assert_eq!(body(&vm, "/data").await, "");
    stop(&vm).await;

    let mut provided = disk(&apps, 256).await;
    let path = provided.disk.clone().unwrap().path;
    assert!(is_clean(&path));
    let used = |path: &Path| {
        use std::os::unix::fs::MetadataExt as _;
        path.metadata().unwrap().blocks() >> 11
    };
    assert!(used(&path) < 32, "{} MiB", used(&path));
    provided.trial = true;
    let vm = open(&apps, &app, &provided).await;
    assert_eq!(body(&vm, "/data").await, "1000 700 []\n");
    let about = body(&vm, "/about").await;
    assert!(about.contains("env SHELTER_TRY=1\n"), "{about}");
    assert_eq!(body(&vm, "/store?one").await, "");
    stop(&vm).await;

    // Killed, right after it stored something.
    provided.trial = false;
    let vm = open(&apps, &app, &provided).await;
    let about = body(&vm, "/about").await;
    assert!(!about.contains("SHELTER_TRY"), "{about}");
    assert_eq!(body(&vm, "/store?two").await, "one");
    drop(vm);
    apps.nothing_is_left().await;
    assert!(!is_clean(&path));

    // A process that stays behind keeps nobody from unmounting the disk.
    let vm = open(&apps, &app, &provided).await;
    assert_eq!(body(&vm, "/store?three").await, "two");
    assert_eq!(body(&vm, "/linger").await, "lingers\n");
    let stopped = Instant::now();
    stop(&vm).await;
    assert!(stopped.elapsed() < Duration::from_secs(4));
    assert!(is_clean(&path));

    // Full, it still answers. Then it grows.
    let vm = open(&apps, &app, &provided).await;
    let filled = body(&vm, "/fill-data").await;
    assert!(filled.contains("No space left on device"), "{filled}");
    let usage = vm.data_usage().await.unwrap();
    assert!(usage.size < 256 << 20 && usage.used > usage.size * 9 / 10);
    assert_eq!(body(&vm, "/").await, "Hello from a microVM.\n");
    stop(&vm).await;
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_len(1 << 30).unwrap();
    let vm = open(&apps, &app, &provided).await;
    let usage = vm.data_usage().await.unwrap();
    assert!(usage.size > 900 << 20, "{usage:?}");
    assert_eq!(body(&vm, "/store?four").await, "three");
    stop(&vm).await;
    apps.nothing_is_left().await;
}

/// A process with much memory has its files for a moment after it was killed.
#[tokio::test]
async fn a_stop_keeps_what_was_written_last() {
    let Some(apps) = Apps::open() else { return };
    let (app, provided) = (app(&[]), disk(&apps, 256).await);
    let path = &provided.disk.as_ref().unwrap().path;
    let mut last = String::new();
    for round in 0..10 {
        let vm = open(&apps, &app, &provided).await;
        let next = format!("round-{round}");
        assert_eq!(body(&vm, &format!("/stay?{next}")).await, last);
        stop(&vm).await;
        assert!(is_clean(path), "{next}");
        last = next;
    }
}

/// The disk of the server is slow, so unmounting takes a while: here, all of the machine stands still.
#[tokio::test]
async fn a_stop_waits_for_a_slow_disk() {
    let Some(mut apps) = Apps::open() else { return };
    apps.runtime = apps.runtime.with_silence(Duration::from_secs(10));
    assert!(stands_still(&apps, Some(Duration::from_secs(8))).await);
}

#[tokio::test]
async fn a_dead_machine_does_not_hold_up_a_stop() {
    let Some(mut apps) = Apps::open() else { return };
    apps.runtime = apps.runtime.with_silence(Duration::from_secs(3));
    let began = Instant::now();
    assert!(!stands_still(&apps, None).await);
    assert!(began.elapsed() < Duration::from_secs(15));
    apps.nothing_is_left().await;
}

/// The disk of a machine never gets done. Someone ends it, and the next start has all that was synced.
#[tokio::test]
async fn a_stop_that_takes_too_long_can_be_ended() {
    let Some(apps) = Apps::open() else { return };
    let (app, provided) = (app(&[]), disk(&apps, 256).await);
    let vm = open(&apps, &app, &provided).await;
    body(&vm, "/store?synced").await;
    let began = Instant::now();
    let (is_stored, ()) = tokio::join!(vm.stop(), async {
        output(&vm).await;
        for pid in apps.pids() {
            // SAFETY: it only sends a signal, to a process of this test.
            unsafe { libc::kill(pid, libc::SIGSTOP) };
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        vm.give_up();
    });
    assert!(!is_stored);
    assert!(began.elapsed() < Duration::from_secs(10));
    apps.nothing_is_left().await;
    let vm = open(&apps, &app, &provided).await;
    assert_eq!(body(&vm, "/store?next").await, "synced");
    stop(&vm).await;
}

/// The machine stands still for so long once the program ended, or for ever. Whether its data was stored.
async fn stands_still(apps: &Apps, long: Option<Duration>) -> bool {
    let (app, provided) = (app(&[]), disk(apps, 256).await);
    let vm = open(apps, &app, &provided).await;
    body(&vm, "/stay?last").await;
    let (is_stored, ()) = tokio::join!(vm.stop(), async {
        output(&vm).await;
        let machine = apps.pids();
        let signal = |signal| {
            for pid in &machine {
                // SAFETY: it only sends a signal, to a process of this test.
                unsafe { libc::kill(*pid, signal) };
            }
        };
        signal(libc::SIGSTOP);
        if let Some(long) = long {
            tokio::time::sleep(long).await;
            signal(libc::SIGCONT);
        }
    });
    assert_eq!(is_clean(&provided.disk.unwrap().path), is_stored);
    is_stored
}

#[tokio::test]
async fn a_stop_does_not_wait_for_a_copy() {
    let Some(apps) = Apps::open() else { return };
    let (app, provided) = (app(&[]), disk(&apps, 2048).await);
    let vm = open(&apps, &app, &provided).await;
    let filled = body(&vm, "/fill-data").await;
    assert!(filled.contains("No space left on device"), "{filled}");
    let to = apps.dir.path().join("copy.img");
    let (copied, took) = tokio::join!(vm.copy_data(&to), async {
        // Until the program stands still.
        let answers =
            async || tokio::time::timeout(Duration::from_millis(100), body(&vm, "/")).await;
        while answers().await.is_ok() {}
        let stopped = Instant::now();
        stop(&vm).await;
        stopped.elapsed()
    });
    copied.unwrap_err();
    assert!(!to.exists());
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert!(is_clean(&provided.disk.unwrap().path));
}

/// The names are the program's, so nothing here may follow or believe them.
#[tokio::test]
async fn the_files_of_a_disk_come_as_a_tar() {
    let Some(apps) = Apps::open() else { return };
    let (app, provided) = (app(&[]), disk(&apps, 256).await);
    let path = provided.disk.clone().unwrap().path;
    let vm = open(&apps, &app, &provided).await;
    body(&vm, "/store?one").await;
    assert_eq!(body(&vm, "/odd-names").await, "made\n");
    // As a copy of a disk in use, which was never unmounted.
    let copy = apps.dir.path().join("copy.img");
    vm.copy_data(&copy).await.unwrap();
    stop(&vm).await;
    for disk in [path, copy] {
        let (out, mut pieces) = tokio::sync::mpsc::channel(4);
        let received = async {
            let mut all = Vec::new();
            while let Some(piece) = pieces.recv().await {
                all.extend(piece);
            }
            all
        };
        let (sent, all) = tokio::join!(apps.runtime.archive(&disk, out), received);
        sent.unwrap();
        let text = String::from_utf8_lossy(&all);
        for name in [
            "./value",
            "./\u{1b}[31mred",
            "../../etc/passwd",
            "./many/19999",
        ] {
            assert!(text.contains(name), "{name:?}");
        }
        // Whole blocks, and two of zeros at the end.
        assert_eq!(all.len() % 512, 0);
        assert!(all.ends_with(&[0; 1024]), "{} bytes", all.len());
    }
    // Whoever doesn't read on ends it.
    let (out, pieces) = tokio::sync::mpsc::channel(1);
    drop(pieces);
    let path = provided.disk.unwrap().path;
    apps.runtime.archive(&path, out).await.unwrap_err();
    apps.nothing_is_left().await;
}

#[tokio::test]
async fn a_second_machine_waits_for_the_disk() {
    let Some(apps) = Apps::open() else { return };
    let (app, provided) = (app(&[]), disk(&apps, 256).await);
    let first = open(&apps, &app, &provided).await;
    body(&first, "/store?one").await;
    let second = open(&apps, &app, &provided);
    tokio::pin!(second);
    let early = tokio::time::timeout(Duration::from_secs(5), &mut second).await;
    assert!(early.is_err());
    assert_eq!(body(&first, "/store?two").await, "one");
    // It isn't stopped, as if the server had lost it.
    drop(first);
    let second = second.await;
    assert_eq!(body(&second, "/store?three").await, "two");
    stop(&second).await;
}

#[tokio::test]
async fn a_copy_of_the_data_starts_beside_the_app() {
    let Some(apps) = Apps::open() else { return };
    let (app, provided) = (app(&[]), disk(&apps, 1024).await);
    let vm = open(&apps, &app, &provided).await;
    body(&vm, "/store?one").await;
    let to = apps.dir.path().join("copy.img");
    vm.copy_data(&to).await.unwrap();
    assert_eq!(body(&vm, "/store?two").await, "one");
    let copy = Provided {
        disk: Some(Disk {
            path: to.clone(),
            size_mib: 1024,
        }),
        ..Provided::default()
    };
    let other = open(&apps, &app, &copy).await;
    assert_eq!(body(&other, "/store?of the copy").await, "one");
    stop(&other).await;
    assert_eq!(body(&vm, "/store?three").await, "two");
    // It keeps what is there already.
    vm.copy_data(&to).await.unwrap_err();
    stop(&vm).await;
    let late = apps.dir.path().join("late.img");
    vm.copy_data(&late).await.unwrap_err();
    assert!(!late.exists());
}

/// SQLite confirms a commit before the disk has that its journal is gone, and a copy without that takes the commit back.
#[tokio::test]
async fn a_copy_has_what_was_written_before_it() {
    let Some(apps) = Apps::open() else { return };
    let (app, provided) = (app(&[]), disk(&apps, 256).await);
    let vm = open(&apps, &app, &provided).await;
    body(&vm, "/write?unsynced").await;
    let path = apps.dir.path().join("copy.img");
    vm.copy_data(&path).await.unwrap();
    stop(&vm).await;
    let size_mib = 256;
    let copy = Provided {
        disk: Some(Disk { path, size_mib }),
        ..Provided::default()
    };
    let other = open(&apps, &app, &copy).await;
    assert_eq!(body(&other, "/store?x").await, "unsynced");
    stop(&other).await;
}

/// More than the memory of the machine.
#[tokio::test]
async fn an_app_serves_a_large_file_of_its_data_and_all_comes_as_a_tar() {
    let Some(apps) = Apps::open() else { return };
    let (app, provided) = (app(&[]), disk(&apps, 1024).await);
    let vm = open(&apps, &app, &provided).await;
    body(&vm, "/fill-data").await;
    stop(&vm).await;
    let vm = open(&apps, &app, &provided).await;
    let mut stream = request(&vm, "/filled", "").await;
    let (mut head, mut piece) = (Vec::new(), vec![0; 1 << 20]);
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    let mut served = 0;
    loop {
        let read = stream.read(&mut piece).await.unwrap();
        if read == 0 {
            break;
        }
        assert!(piece[..read].iter().all(|byte| *byte == 1));
        served += read;
    }
    let head = String::from_utf8(head).unwrap();
    assert!(
        head.contains(&format!("Content-Length: {served}\r\n")),
        "{served} {head}"
    );
    assert!(served > 800 << 20, "{served}");
    assert_eq!(body(&vm, "/").await, "Hello from a microVM.\n");
    stop(&vm).await;
    let disk = provided.disk.unwrap().path;
    let (out, mut pieces) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    let received = async {
        let mut bytes = 0;
        while let Some(piece) = pieces.recv().await {
            bytes += piece.len();
        }
        bytes
    };
    let (sent, bytes) = tokio::join!(apps.runtime.archive(&disk, out), received);
    sent.unwrap();
    assert!(bytes > 800 << 20, "{bytes}");
}

#[tokio::test]
async fn damaged_data_is_neither_used_nor_formatted() {
    use std::os::unix::fs::FileExt as _;

    let Some(apps) = Apps::open() else { return };
    let (app, provided) = (app(&[]), disk(&apps, 256).await);
    let path = provided.disk.clone().unwrap().path;
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    // Its first block, and those that would replace it.
    let mut whole = vec![0; 256 << 20];
    file.read_exact_at(&mut whole, 0).unwrap();
    for at in (0..whole.len()).step_by(1 << 20) {
        file.write_all_at(&[0x5a; 4096], at as u64).unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let start = (apps.runtime).start(&app, &apps.package, &provided, apps.unpack());
    let error = start.await.err().unwrap();
    let refused = error.downcast::<Refused>().unwrap();
    assert_eq!(
        refused.0,
        "The data of the app is damaged. Restore a backup."
    );
    assert!(std::fs::read(&path).unwrap() == before);
    apps.nothing_is_left().await;
}

/// Kills the machine of two databases while they commit, 5 times or `SHELTER_TEST_KILLS`.
#[tokio::test]
async fn databases_keep_what_they_confirmed() {
    let Some(apps) = Apps::with("SHELTER_TEST_DATABASES") else {
        return;
    };
    let kills = std::env::var("SHELTER_TEST_KILLS").map_or(5, |kills| kills.parse().unwrap());
    let app = App {
        command: vec!["bin/test-databases".into()],
        ..app(&[])
    };
    let provided = disk(&apps, 1024).await;
    let mut confirmed: BTreeMap<String, u64> = BTreeMap::new();
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    for kill in 0..=kills {
        let vm = apps.start_with(&app, &provided).await;
        let (mut said, mut read) = (String::new(), 0);
        let (mut kept, mut until, mut began) = (0, None, None);
        loop {
            let output = match until {
                Some(until) => match tokio::time::timeout_at(until, vm.next_output()).await {
                    Ok(output) => output,
                    Err(_) => break,
                },
                None => vm.next_output().await,
            };
            let AppOutput::Text(text) = output else {
                panic!("{output:?}\n{said}");
            };
            said.push_str(&String::from_utf8(text).unwrap());
            while let Some(end) = said[read..].find('\n') {
                let line = &said[read..read + end];
                read += end + 1;
                let words: Vec<&str> = line.split(' ').collect();
                match words[..] {
                    ["kept", name, last, state] => {
                        let last: u64 = last.parse().unwrap();
                        let least = confirmed.get(name).copied().unwrap_or_default();
                        assert!(state == "whole" && last >= least, "{line}, not {least}");
                        confirmed.insert(name.to_owned(), last);
                        kept += 1;
                    }
                    [name @ ("sqlite" | "postgres"), last] => {
                        assert_eq!(kept, 2, "{said}");
                        confirmed.insert(name.to_owned(), last.parse().unwrap());
                        if until.is_none() {
                            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                            let wait = Duration::from_millis(u64::from(seed >> 16) % 1500);
                            let now = Instant::now();
                            (until, began) = (Some(now + wait), Some((now, confirmed.clone())));
                        }
                    }
                    _ => {}
                }
            }
            if until.is_some_and(|until| Instant::now() >= until) {
                break;
            }
        }
        let (since, before) = began.unwrap();
        let rate = |name| {
            (confirmed[name] - before.get(name).unwrap_or(&0)) as f64
                / since.elapsed().as_secs_f64()
        };
        eprintln!(
            "{kill}: {confirmed:?}, a second: sqlite {:.0}, postgres {:.0}",
            rate("sqlite"),
            rate("postgres")
        );
        drop(vm);
    }
    apps.nothing_is_left().await;
}
