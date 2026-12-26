//! In-memory ephemeral ed25519 SSH agent for remote `shelter-runner` effect jobs.
//!
//! Generates a fresh ed25519 keypair in memory, submits only the public key to Shelter's
//! `/api/v1/runner/jobs/{id}/ssh-cert` endpoint, and serves the resulting short-lived OpenSSH
//! user certificate over a `0600` Unix socket bridged into Playpen's 4th vsock port
//! (`SSH_AGENT_PORT`). The private key never touches disk or enters the VM.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context as _;
use ed25519_dalek::{Signer as _, SigningKey};
use ssh_key::{Certificate, PublicKey};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::AbortHandle;

const MAX_AGENT_MSG_LEN: usize = 256 << 10;
const SSH_AGENT_FAILURE: u8 = 5;
const SSH_AGENTC_REQUEST_IDENTITIES: u8 = 11;
const SSH_AGENT_IDENTITIES_ANSWER: u8 = 12;
const SSH_AGENTC_SIGN_REQUEST: u8 = 13;
const SSH_AGENT_SIGN_RESPONSE: u8 = 14;

/// Fresh ephemeral ed25519 keypair generated in runner memory for one effect attempt.
pub struct EphemeralKeypair {
    signing_key: SigningKey,
    public_key_openssh: String,
}

impl EphemeralKeypair {
    pub fn generate() -> anyhow::Result<Self> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|err| anyhow::anyhow!("getrandom failed: {err}"))?;
        let signing_key = SigningKey::from_bytes(&seed);
        let pub_key = PublicKey::from(ssh_key::public::Ed25519PublicKey(
            signing_key.verifying_key().to_bytes(),
        ));
        let public_key_openssh = pub_key
            .to_openssh()
            .context("encode ephemeral ed25519 public key")?;
        Ok(Self {
            signing_key,
            public_key_openssh,
        })
    }

    pub fn public_key_openssh(&self) -> &str {
        &self.public_key_openssh
    }
}

struct AgentIdentity {
    blob: Vec<u8>,
    comment: String,
    signing_key: SigningKey,
}

/// Running host-side read-only OpenSSH agent for one effect lease.
pub struct RunnerSshAgent {
    socket_path: PathBuf,
    _dir: tempfile::TempDir,
    task: AbortHandle,
    sign_count: Arc<AtomicU64>,
}

impl Drop for RunnerSshAgent {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl RunnerSshAgent {
    /// Starts an agent holding the ephemeral keypair's signed OpenSSH user certificate.
    pub fn start(
        keypair: EphemeralKeypair,
        certificate_openssh: &str,
        key_id: &str,
    ) -> anyhow::Result<Self> {
        let cert = Certificate::from_openssh(certificate_openssh)
            .context("parse signed OpenSSH certificate from server")?;
        let cert_blob = cert
            .to_bytes()
            .context("encode OpenSSH certificate wire blob")?;

        let identities = Arc::new(vec![AgentIdentity {
            blob: cert_blob,
            comment: key_id.to_owned(),
            signing_key: keypair.signing_key,
        }]);
        Self::spawn_with_identities(identities)
    }

    /// Starts an empty agent (used when SSH deploy principals are not configured).
    pub fn start_empty() -> anyhow::Result<Self> {
        Self::spawn_with_identities(Arc::new(Vec::new()))
    }

    fn spawn_with_identities(identities: Arc<Vec<AgentIdentity>>) -> anyhow::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("shelter-runner-ssh-agent-")
            .tempdir()
            .context("create temp dir for runner SSH agent")?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let socket_path = dir.path().join("agent.sock");
        let listener =
            UnixListener::bind(&socket_path).context("bind runner SSH agent Unix socket")?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;

        let sign_count = Arc::new(AtomicU64::new(0));
        let sign_count_bg = Arc::clone(&sign_count);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let ids = Arc::clone(&identities);
                let counter = Arc::clone(&sign_count_bg);
                tokio::spawn(async move {
                    let _ = serve_conn(stream, ids, counter).await;
                });
            }
        })
        .abort_handle();

        Ok(Self {
            socket_path,
            _dir: dir,
            task,
            sign_count,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn sign_count(&self) -> u64 {
        self.sign_count.load(Ordering::Relaxed)
    }
}

fn push_ssh_string(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
}

fn read_ssh_string<'a>(slice: &mut &'a [u8]) -> Option<&'a [u8]> {
    if slice.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes(slice[..4].try_into().ok()?) as usize;
    *slice = &slice[4..];
    if slice.len() < len {
        return None;
    }
    let out = &slice[..len];
    *slice = &slice[len..];
    Some(out)
}

async fn serve_conn(
    mut stream: UnixStream,
    identities: Arc<Vec<AgentIdentity>>,
    sign_count: Arc<AtomicU64>,
) -> std::io::Result<()> {
    loop {
        let mut len_buf = [0u8; 4];
        match stream.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(err),
        }
        let msg_len = u32::from_be_bytes(len_buf) as usize;
        if msg_len == 0 || msg_len > MAX_AGENT_MSG_LEN {
            return Ok(());
        }
        let mut msg = vec![0u8; msg_len];
        stream.read_exact(&mut msg).await?;

        let reply = handle_message(&msg, &identities, &sign_count);
        stream.write_all(&(reply.len() as u32).to_be_bytes()).await?;
        stream.write_all(&reply).await?;
        stream.flush().await?;
    }
}

fn handle_message(msg: &[u8], identities: &[AgentIdentity], sign_count: &AtomicU64) -> Vec<u8> {
    let Some((&msg_type, mut body)) = msg.split_first() else {
        return vec![SSH_AGENT_FAILURE];
    };
    match msg_type {
        SSH_AGENTC_REQUEST_IDENTITIES => {
            let mut out = Vec::new();
            out.push(SSH_AGENT_IDENTITIES_ANSWER);
            out.extend_from_slice(&(identities.len() as u32).to_be_bytes());
            for id in identities {
                push_ssh_string(&mut out, &id.blob);
                push_ssh_string(&mut out, id.comment.as_bytes());
            }
            out
        }
        SSH_AGENTC_SIGN_REQUEST => {
            let Some(key_blob) = read_ssh_string(&mut body) else {
                return vec![SSH_AGENT_FAILURE];
            };
            let Some(data) = read_ssh_string(&mut body) else {
                return vec![SSH_AGENT_FAILURE];
            };
            let Some(identity) = identities.iter().find(|id| id.blob == key_blob) else {
                return vec![SSH_AGENT_FAILURE];
            };
            let sig = identity.signing_key.sign(data);
            let mut sig_blob = Vec::with_capacity(4 + 11 + 4 + 64);
            push_ssh_string(&mut sig_blob, b"ssh-ed25519");
            push_ssh_string(&mut sig_blob, &sig.to_bytes());
            sign_count.fetch_add(1, Ordering::Relaxed);

            let mut out = Vec::with_capacity(1 + 4 + sig_blob.len());
            out.push(SSH_AGENT_SIGN_RESPONSE);
            push_ssh_string(&mut out, &sig_blob);
            out
        }
        _ => vec![SSH_AGENT_FAILURE],
    }
}
