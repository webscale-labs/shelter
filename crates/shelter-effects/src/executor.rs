//! Boots the microVM of an effect and runs its builder there.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use parking_lot::Mutex;
use playpen::egress::{CredentialRule, EgressPolicy, HostPattern, Route, Secret, Verdict};
use playpen::{
    ExecOptions, Image, Mount, Network, Output, Runtime, RuntimeConfig, Sandbox, SandboxSetup,
    SandboxSpec, SlotKind,
};
use shelter_proto::runner::{CredentialHit, EffectJobConfig, EffectResultSummary, RunnerJobStatus};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant as Deadline;

use crate::agent::{EphemeralKey, SshAgent, SshAgentBuilder, ssh_host};
use crate::mask::MaskedLog;
use crate::services::{MemoryStore, Recorder, STATE_HOST, Service, Store};
use crate::{EffectHost, EffectReport, IMPORT_LIMIT_SECS, STATE_RULE};

type GuestFiles = [(&'static str, String); 3];

/// Where the VM sees its files.
pub const FILES: &str = "/run/shelter-effect";
/// The one of them with the effect's environment variables.
pub const ENVIRONMENT: &str = "environment.json";
const ARCHIVE: &str = "/run/shelter-effect-closure";
/// What `playpen-nix-run-effect` prints on stderr right before it becomes the builder.
const STARTED: &[u8] = b"Running the effect.";
/// How much of an effect's description is read. A tenth of that is a very long script.
const MAX_EFFECT_BYTES: u64 = 16 << 20;
/// The secret in which effects look for the token of the state API.
const STATE_SECRET: &str = "hercules-ci";
const LOG_INTERVAL: Duration = Duration::from_secs(1);
const MAX_HOSTS: usize = 64;

pub struct ExecutorConfig {
    pub vmm: PathBuf,
    /// The Playpen Nix image that also evaluates flakes.
    pub image: PathBuf,
    /// Owned by this executor alone.
    pub state_dir: PathBuf,
    pub cgroups: playpen::CgroupMode,
    pub cpus: u8,
    pub memory_mib: u32,
}

/// Runs effects, several at a time if asked to.
pub struct Executor {
    runtime: Arc<Runtime>,
    spec: SandboxSpec,
    /// For the files with secrets that running effects read. Empty when the executor opens.
    files: PathBuf,
}

/// The directory `files` in the state directory of a runtime, which has locked that. So what was in it is
/// of a process that is gone.
pub(crate) fn empty_files(state_dir: &Path) -> anyhow::Result<PathBuf> {
    let files = state_dir.join("files");
    if files.try_exists()? {
        std::fs::remove_dir_all(&files)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(&files)?;
    Ok(files)
}

/// How the builder ended.
struct Ended {
    status: RunnerJobStatus,
    exit_code: Option<i32>,
}

/// What is known of a run while it goes on, and stays known when it fails.
struct Observed {
    log: MaskedLog,
    hosts: Arc<Mutex<BTreeSet<String>>>,
    recorder: Recorder,
    hits: Vec<CredentialHit>,
    key_id: Option<String>,
    /// The `file` secrets that the effect got.
    entered: Vec<String>,
}

impl Executor {
    pub fn open(config: ExecutorConfig) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&config.state_dir)?;
        let mut runtime = RuntimeConfig::new(&config.state_dir);
        runtime.vmm_binary = config.vmm;
        runtime.cgroups = config.cgroups;
        runtime.enable_ssh_agent = true;
        runtime.fs_slots = vec![SlotKind::ReadOnly; 2];
        runtime.no_jail = false;
        let mut spec =
            SandboxSpec::new(Image::open(&config.image).context("open the effects image")?);
        spec.cpus = config.cpus;
        spec.memory_mib = config.memory_mib;
        let runtime = Runtime::new(runtime).context("start the effects runtime")?;
        Ok(Self {
            runtime,
            spec,
            files: empty_files(&config.state_dir)?,
        })
    }

    /// Runs the effect whose closure `playpen-nix-export-effect` wrote to `archive`. Dropping the future
    /// kills the VM.
    pub async fn run(
        &self,
        config: &EffectJobConfig,
        archive: &Path,
        host: Arc<dyn EffectHost>,
    ) -> EffectReport {
        self.run_until(config, archive, host, std::future::pending())
            .await
    }

    /// Like [`Executor::run`], but when `stop` is over, the VM stops too, and the report says what the
    /// effect had used until then.
    pub async fn run_until(
        &self,
        config: &EffectJobConfig,
        archive: &Path,
        host: Arc<dyn EffectHost>,
        stop: impl Future<Output = ()> + Send,
    ) -> EffectReport {
        let started = Instant::now();
        let mut seen = Observed {
            log: MaskedLog::new(config),
            hosts: Arc::default(),
            recorder: Recorder::default(),
            hits: Vec::new(),
            key_id: None,
            entered: Vec::new(),
        };
        let mut signs = Vec::new();
        let ended = async {
            let agent = start_agent(config, &*host, &mut seen.key_id).await?;
            let ended = self
                .run_in_vm(config, archive, host.clone(), &agent, &mut seen, stop)
                .await;
            signs = agent.signs();
            ended
        }
        .await;
        let Ended { status, exit_code } = ended.unwrap_or_else(|error| {
            seen.log
                .line(&format!("Shelter could not run the effect: {error:#}"));
            Ended {
                status: RunnerJobStatus::Error,
                exit_code: None,
            }
        });

        let mut secrets: BTreeSet<String> = seen.entered.iter().cloned().collect();
        for hit in seen.hits.iter().filter(|hit| hit.hits > 0) {
            if let Some(rule) = config
                .http_rules
                .iter()
                .find(|rule| rule.rule_id == hit.rule_id)
            {
                secrets.insert(rule.secret_name.clone());
            }
        }
        for sign in &signs {
            if let Some(key) = config
                .ssh_keys
                .iter()
                .find(|key| Some(&key.secret_id) == sign.secret_id.as_ref())
            {
                secrets.insert(key.name.clone());
            }
        }
        EffectReport {
            status,
            log: seen.log.finish(),
            summary: EffectResultSummary {
                exit_code,
                duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
                secrets_used: secrets.into_iter().collect(),
                hosts_used: seen.hosts.lock().iter().cloned().collect(),
                enters_vm_secrets: seen.entered,
                ssh_sign_count: i64::try_from(signs.len()).unwrap_or(i64::MAX),
                ca_key_id: seen.key_id,
            },
            credential_hits: seen.hits,
            ssh_signs: signs,
            recorded: seen.recorder.take(),
        }
    }

    async fn run_in_vm(
        &self,
        config: &EffectJobConfig,
        archive: &Path,
        host: Arc<dyn EffectHost>,
        agent: &SshAgent,
        seen: &mut Observed,
        stop: impl Future<Output = ()> + Send,
    ) -> anyhow::Result<Ended> {
        let secrets = secrets_file(config, archive)?;
        let token = config
            .http_rules
            .iter()
            .find(|rule| rule.rule_id == STATE_RULE)
            .context("the effect has no credential for its state")?;
        let store = if config.dry_run {
            Store::Memory(MemoryStore::new(seen.recorder.clone()))
        } else {
            Store::Host(host.clone())
        };
        let state = Service::state(&token.real_value, store)?;
        let recorder = Service::recorder(seen.recorder.clone())?;
        let mut policy = egress(config, state.socket(), recorder.socket())?;
        let (events, mut requests) = mpsc::channel(1024);
        policy.events = Some(events);
        let (hosts, blocked) = (
            seen.hosts.clone(),
            config.dry_run.then(|| seen.recorder.clone()),
        );
        // Ends with the sandbox, which holds the sender.
        tokio::spawn(async move {
            while let Some(event) = requests.recv().await {
                let port = event.port;
                let name = if matches!(port, 80 | 443) {
                    event.host
                } else {
                    format!("{}:{port}", event.host)
                };
                match (event.verdict, &blocked) {
                    _ if name == STATE_HOST => {}
                    (Verdict::Allowed | Verdict::Routed, _) => {
                        let mut hosts = hosts.lock();
                        if hosts.len() < MAX_HOSTS {
                            hosts.insert(name);
                        }
                    }
                    (_, Some(recorder)) => recorder.add("CONNECT".into(), String::new(), name, 0),
                    (_, None) => {}
                }
            }
        });

        let files = tempfile::Builder::new()
            .prefix("effect-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.files)?;
        for (name, text) in guest_files(config, &secrets.json)? {
            let path = files.path().join(name);
            std::fs::write(&path, text)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        let environment = format!("{FILES}/{ENVIRONMENT}");

        // A directory of its own for the archive: a mount shows everything beside a file.
        let closure = tempfile::Builder::new()
            .prefix("closure-")
            .tempdir_in(archive.parent().context("the closure has no directory")?)?;
        std::fs::hard_link(archive, closure.path().join("effect.tar"))
            .context("open the effect's closure")?;

        let mut setup = SandboxSetup::default()
            .mount(Mount::ro(files.path(), FILES))
            .mount(Mount::ro(closure.path(), ARCHIVE))
            .ssh_agent(agent.socket());
        setup.network = Network::Proxy(policy);
        let sandbox = self
            .runtime
            .create(self.spec.clone(), setup)
            .await
            .context("start the effect's VM")?;

        seen.entered = secrets.entered;
        let (updates, changed) = watch::channel(String::new());
        let archive = format!("{ARCHIVE}/effect.tar");
        let ended = tokio::select! {
            // First, so that an effect whose lease ended while its VM started does nothing.
            biased;
            () = stop => Ok(Ended { status: RunnerJobStatus::Cancelled, exit_code: None }),
            ended = supervise(&sandbox, &archive, &environment, config.timeout_secs, &mut seen.log, updates) => ended,
            _ = publish(changed, &*host) => unreachable!("the log's sender lives as long as the effect"),
        };
        seen.hits = sandbox
            .egress_credential_hits()
            .unwrap_or_default()
            .into_iter()
            .filter(|(rule_id, hits)| *hits > 0 && rule_id != STATE_RULE)
            .map(|(rule_id, hits)| CredentialHit { rule_id, hits })
            .collect();
        sandbox.kill().await;
        ended
    }
}

/// Names and contents of what a debug VM of a failed effect needs in [`FILES`] to run it. If the closure
/// in `archive` is gone, or can't say which secrets the effect wants, that has all that it may name.
pub fn debug_files(config: &EffectJobConfig, archive: Option<&Path>) -> anyhow::Result<GuestFiles> {
    let secrets = match archive.map(|archive| secrets_file(config, archive)) {
        Some(Ok(secrets)) => secrets,
        _ => unmapped_secrets(config)?,
    };
    guest_files(config, &secrets.json)
}

/// The variables in [`ENVIRONMENT`] name the other files.
fn guest_files(config: &EffectJobConfig, secrets_json: &str) -> anyhow::Result<GuestFiles> {
    let (secrets, known_hosts) = ("secrets.json", "known_hosts");
    let mut environment = config.environment.clone();
    let mut set = |name: &str, value: String| environment.insert(name.to_owned(), value);
    set("IN_HERCULES_CI_EFFECT", "true".into());
    set("HERCULES_CI_API_BASE_URL", format!("http://{STATE_HOST}"));
    set("HERCULES_CI_SECRETS_JSON", format!("{FILES}/{secrets}"));
    set("SHELTER_KNOWN_HOSTS", format!("{FILES}/{known_hosts}"));
    set("SHELTER_EFFECT_NAME", config.effect_name.clone());
    if config.dry_run {
        set("SHELTER_DRY_RUN", "1".into());
        set(
            "SHELTER_DRY_RUN_SSH",
            if config.ssh_enabled { "1" } else { "0" }.into(),
        );
    }
    Ok([
        (secrets, secrets_json.to_owned()),
        (known_hosts, config.known_hosts.clone()),
        (ENVIRONMENT, serde_json::to_string(&environment)?),
    ])
}

struct SecretsFile {
    json: String,
    /// The project's `file` secrets in it.
    entered: Vec<String>,
}

/// The secrets file of an effect that names none.
fn unmapped_secrets(config: &EffectJobConfig) -> anyhow::Result<SecretsFile> {
    if !config.only_mapped_secrets {
        return Ok(SecretsFile {
            json: config.secrets_json.clone(),
            entered: config.enters_vm_secrets.clone(),
        });
    }
    let mut file: BTreeMap<String, serde_json::Value> = serde_json::from_str(&config.secrets_json)?;
    file.retain(|name, _| name == STATE_SECRET);
    Ok(SecretsFile {
        json: serde_json::to_string(&file)?,
        entered: Vec::new(),
    })
}

/// The secrets file for the effect in `archive`. Effects of `hercules-ci-effects` name the secrets they
/// want in `secretsMap`, and get those alone, by their own names for them. For a derivation without one, see
/// [`unmapped_secrets`].
fn secrets_file(config: &EffectJobConfig, archive: &Path) -> anyhow::Result<SecretsFile> {
    #[derive(serde::Deserialize)]
    struct Effect {
        #[serde(default)]
        env: serde_json::Map<String, serde_json::Value>,
        #[serde(default)]
        structured: serde_json::Map<String, serde_json::Value>,
    }
    let mut tar = tar::Archive::new(std::fs::File::open(archive)?);
    let entry = tar
        .entries()?
        .next()
        .context("the effect's closure is empty")??;
    anyhow::ensure!(
        entry.path_bytes().as_ref() == b"effect.json",
        "the effect's closure does not start with the effect"
    );
    let effect: Effect =
        serde_json::from_reader(std::io::BufReader::new(entry.take(MAX_EFFECT_BYTES)))
            .context("read the effect of its closure")?;
    let map = effect
        .structured
        .get("secretsMap")
        .or_else(|| effect.env.get("secretsMap"));
    let map: BTreeMap<String, serde_json::Value> = match map {
        None => return unmapped_secrets(config),
        Some(serde_json::Value::String(json)) => serde_json::from_str(json),
        Some(map) => serde_json::from_value(map.clone()),
    }
    .context("the effect's secretsMap is not a set")?;

    let all: BTreeMap<String, serde_json::Value> = serde_json::from_str(&config.secrets_json)?;
    let mut file: BTreeMap<&str, &serde_json::Value> = BTreeMap::new();
    let mut entered = BTreeSet::new();
    for (name, wanted) in &map {
        let serde_json::Value::String(secret) = wanted else {
            anyhow::bail!(
                "the effect's secretsMap asks for {name} as {wanted}, but Shelter only has the project's own secrets"
            );
        };
        let value = all.get(secret).with_context(|| {
            format!(
                "the effect asks for the secret {secret}, but the project has none of that name for such effects, \
                 or it is an SSH key, which stays in the agent at SSH_AUTH_SOCK"
            )
        })?;
        file.insert(name, value);
        if config.enters_vm_secrets.contains(secret) {
            entered.insert(secret.clone());
        }
    }
    // Always there, for the state files.
    if let Some(state) = all.get(STATE_SECRET) {
        file.insert(STATE_SECRET, state);
    }
    Ok(SecretsFile {
        json: serde_json::to_string(&file)?,
        entered: entered.into_iter().collect(),
    })
}

async fn start_agent(
    config: &EffectJobConfig,
    host: &dyn EffectHost,
    key_id: &mut Option<String>,
) -> anyhow::Result<SshAgent> {
    let mut agent = SshAgentBuilder::default();
    if config.ssh_enabled {
        let key = EphemeralKey::generate()?;
        let certificate = host
            .certificate(&key.public_key()?)
            .await
            .context("get an SSH certificate")?;
        agent.certificate(key, &certificate.openssh, &certificate.key_id)?;
        *key_id = Some(certificate.key_id);
    }
    for key in &config.ssh_keys {
        agent.secret_key(
            &key.secret_id,
            &key.name,
            &key.private_key,
            &key.allowed_hosts,
        )?;
    }
    agent.start(&config.known_hosts)
}

/// Runs the builder to its end or its time limit, which starts once the closure is imported.
async fn supervise(
    sandbox: &Sandbox,
    archive: &str,
    environment: &str,
    timeout_secs: u64,
    log: &mut MaskedLog,
    updates: watch::Sender<String>,
) -> anyhow::Result<Ended> {
    let mut deadline = Deadline::now() + Duration::from_secs(IMPORT_LIMIT_SECS);
    let mut running = false;
    let argv = [playpen_nix::RUN_EFFECT, archive, environment];
    let mut process = sandbox.exec(argv, ExecOptions::default()).await?;
    let mut messages = Vec::new();
    // When to publish the log next, if it changed since.
    let mut publish_at = None;
    loop {
        let record = tokio::select! {
            record = process.next() => record?,
            _ = tokio::time::sleep_until(publish_at.unwrap_or(deadline)), if publish_at.is_some() => {
                publish_at = None;
                updates.send_replace(log.render());
                continue;
            }
            _ = tokio::time::sleep_until(deadline) => {
                let what = if running {
                    format!("The effect did not finish in {timeout_secs} seconds.")
                } else {
                    format!("The effect's closure was not imported in {IMPORT_LIMIT_SECS} seconds.")
                };
                log.line(&what);
                return Ok(Ended { status: RunnerJobStatus::TimedOut, exit_code: None });
            }
        };
        match record {
            Some(Output::Stdout(bytes)) => log.push(&bytes),
            Some(Output::Stderr(bytes)) => {
                log.push(&bytes);
                messages.extend_from_slice(&bytes);
                if !running
                    && messages
                        .windows(STARTED.len())
                        .any(|window| window == STARTED)
                {
                    running = true;
                    messages = Vec::new();
                    deadline = Deadline::now() + Duration::from_secs(timeout_secs);
                }
            }
            None => break,
        }
        publish_at.get_or_insert_with(|| Deadline::now() + LOG_INTERVAL);
    }
    let exit_code = process.status().and_then(|status| status.code);
    if let (true, Some(code @ 1..)) = (running, exit_code) {
        log.line(&format!("The effect exited with code {code}."));
    }
    let status = match exit_code {
        Some(0) => RunnerJobStatus::Passed,
        _ if !running => RunnerJobStatus::Error,
        _ => RunnerJobStatus::Failed,
    };
    Ok(Ended { status, exit_code })
}

async fn publish(mut log: watch::Receiver<String>, host: &dyn EffectHost) {
    while log.changed().await.is_ok() {
        let text = log.borrow_and_update().clone();
        host.log(text).await;
    }
    // The effect's own future decides how this ends.
    std::future::pending::<()>().await;
}

fn pattern(host: &str) -> anyhow::Result<HostPattern> {
    host.parse()
        .with_context(|| format!("invalid host {host:?}"))
}

/// The port of `host[:port]`.
fn port(host: &str) -> Option<&str> {
    match host.strip_prefix('[') {
        Some(rest) => rest.split_once("]:").map(|(_, port)| port),
        None => host.split_once(':').map(|(_, port)| port),
    }
}

/// What the effect may reach, and where a dry run sends it instead.
fn egress(config: &EffectJobConfig, state: &Path, recorder: &Path) -> anyhow::Result<EgressPolicy> {
    let mut policy = EgressPolicy {
        idle_timeout: Some(Duration::from_secs(config.timeout_secs.max(300) + 60)),
        ..EgressPolicy::default()
    };
    policy.routes.push(Route {
        host: pattern(STATE_HOST)?,
        socket: state.to_owned(),
    });

    let mut recorded: BTreeSet<&str> = config.recorded_hosts.iter().map(String::as_str).collect();
    for entry in &config.allowed_deploy_hosts {
        let host = entry.host.as_str();
        let allowed = if entry.allow_private {
            &mut policy.allow_private_hosts
        } else {
            &mut policy.allow
        };
        // An entry without a port is for the web and for SSH. Any other port may speak anything.
        let (web, other) = match port(host) {
            None => (Some(host), Some(format!("{host}:22"))),
            Some("80" | "443") => (Some(host), None),
            Some(_) => (None, Some(host.to_owned())),
        };
        if let Some(web) = web {
            if !config.dry_run {
                allowed.push(pattern(web)?);
            } else if !config.http_rules.iter().any(|rule| rule.host == web) {
                recorded.insert(web);
            }
        }
        if let Some(other) = other
            && (!config.dry_run || config.ssh_enabled)
        {
            allowed.push(pattern(&other)?);
        }
    }
    for host in config.ssh_keys.iter().flat_map(|key| &key.allowed_hosts) {
        policy.allow.push(pattern(&ssh_host(host)?)?);
    }
    for rule in &config.http_rules {
        let host = pattern(&rule.host)?;
        if rule.host != STATE_HOST && !recorded.contains(rule.host.as_str()) {
            policy.allow.push(host.clone());
        }
        let mut credential =
            CredentialRule::replace(host, &rule.placeholder, Secret::new(&rule.real_value))
                .with_id(&rule.rule_id);
        if let Some(header) = &rule.header {
            credential = credential.with_header(header);
        }
        policy
            .credentials
            .push(credential.with_plain_http(rule.allow_plain_http));
    }
    for host in recorded {
        policy.routes.push(Route {
            host: pattern(host)?,
            socket: recorder.to_owned(),
        });
        // The proxy only opens TLS, which the recorder does not speak, for hosts with a credential.
        policy.credentials.push(CredentialRule::replace(
            pattern(host)?,
            "shelter-dry-run-placeholder",
            Secret::new("-"),
        ));
    }
    Ok(policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_effect_gets_the_secrets_that_it_maps_by_its_own_names() {
        let config = EffectJobConfig {
            secrets_json: r#"{"hercules-ci":{"data":{"token":"t"}},"API":{"data":{"value":"a"}},"OTHER":{"data":{}}}"#.into(),
            enters_vm_secrets: vec!["API".into(), "OTHER".into()],
            ..EffectJobConfig::default()
        };
        let file = |env: serde_json::Value| {
            let effect = serde_json::json!({ "name": "e", "env": env }).to_string();
            let mut header = tar::Header::new_gnu();
            header.set_size(effect.len() as u64);
            header.set_cksum();
            let archive = tempfile::NamedTempFile::new().unwrap();
            let mut tar = tar::Builder::new(archive.reopen().unwrap());
            tar.append_data(&mut header, "effect.json", effect.as_bytes())
                .unwrap();
            tar.finish().unwrap();
            secrets_file(&config, archive.path())
        };
        let mapped = file(serde_json::json!({ "secretsMap": r#"{"mine":"API"}"# })).unwrap();
        assert_eq!(
            mapped.json,
            r#"{"hercules-ci":{"data":{"token":"t"}},"mine":{"data":{"value":"a"}}}"#
        );
        assert_eq!(mapped.entered, ["API"]);
        let none = file(serde_json::json!({ "secretsMap": "{}" })).unwrap();
        assert_eq!(
            (none.json.as_str(), none.entered.len()),
            (r#"{"hercules-ci":{"data":{"token":"t"}}}"#, 0)
        );
        assert_eq!(
            file(serde_json::json!({})).unwrap().entered,
            ["API", "OTHER"]
        );
        // Not even their names, where the author of the effect may not know them.
        let strict = EffectJobConfig {
            only_mapped_secrets: true,
            ..config.clone()
        };
        let shown = debug_files(&strict, None).unwrap();
        assert_eq!(shown[0].1, r#"{"hercules-ci":{"data":{"token":"t"}}}"#);
        for map in [r#"{"mine":"MISSING"}"#, r#"{"mine":{"type":"GitToken"}}"#] {
            assert!(file(serde_json::json!({ "secretsMap": map })).is_err());
        }
    }
    use shelter_proto::runner::{EffectCredentialRuleRef, EffectHostEntryRef, EffectSshKeyRef};

    fn policy(dry_run: bool, ssh_enabled: bool) -> EgressPolicy {
        let rule = |host: &str| EffectCredentialRuleRef {
            rule_id: host.into(),
            secret_name: host.into(),
            host: host.into(),
            header: None,
            placeholder: "shlsec_x".into(),
            real_value: "value".into(),
            allow_plain_http: false,
        };
        let config = EffectJobConfig {
            dry_run,
            ssh_enabled,
            timeout_secs: 60,
            allowed_deploy_hosts: ["web.example", "db.example:5432", "api.example"]
                .map(|host| EffectHostEntryRef {
                    host: host.into(),
                    allow_private: host.starts_with("db"),
                })
                .into(),
            // The server sends no keys for a dry run.
            ssh_keys: if dry_run {
                Vec::new()
            } else {
                vec![EffectSshKeyRef {
                    secret_id: "sec_1".into(),
                    name: "DEPLOY".into(),
                    private_key: String::new(),
                    allowed_hosts: vec!["key.example".into(), "other.example:2222".into()],
                }]
            },
            http_rules: vec![rule("api.example")],
            recorded_hosts: if dry_run {
                vec!["prod.example".into()]
            } else {
                Vec::new()
            },
            ..EffectJobConfig::default()
        };
        egress(&config, Path::new("/state"), Path::new("/recorder")).unwrap()
    }

    fn reaches(policy: &EgressPolicy, host: &str, port: u16) -> &'static str {
        if let Some(route) = policy
            .routes
            .iter()
            .find(|route| route.host.matches(host, port))
        {
            return if route.socket == Path::new("/recorder") {
                "recorder"
            } else {
                "state"
            };
        }
        let mut allowed = policy.allow.iter().chain(&policy.allow_private_hosts);
        if allowed.any(|pattern| pattern.matches(host, port)) {
            "network"
        } else {
            "nothing"
        }
    }

    #[test]
    fn a_dry_run_only_reaches_hosts_with_a_dry_run_value() {
        let real = policy(false, true);
        for (host, port) in [
            ("web.example", 443),
            ("web.example", 22),
            ("db.example", 5432),
            ("api.example", 443),
            ("key.example", 22),
            ("other.example", 2222),
        ] {
            assert_eq!(reaches(&real, host, port), "network", "{host}:{port}");
        }
        assert_eq!(reaches(&real, "db.example", 443), "nothing");
        assert_eq!(reaches(&real, "key.example", 443), "nothing");
        assert_eq!(reaches(&real, "other.example", 22), "nothing");
        assert_eq!(reaches(&real, STATE_HOST, 80), "state");

        for (ssh, raw) in [(false, "nothing"), (true, "network")] {
            let dry = policy(true, ssh);
            assert_eq!(reaches(&dry, "web.example", 443), "recorder");
            assert_eq!(reaches(&dry, "prod.example", 443), "recorder");
            assert_eq!(reaches(&dry, "api.example", 443), "network");
            assert_eq!(reaches(&dry, "web.example", 22), raw);
            assert_eq!(reaches(&dry, "db.example", 5432), raw);
            assert_eq!(reaches(&dry, "other.example", 443), "nothing");
        }
    }
}
