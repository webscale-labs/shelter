//! A read-only OpenSSH agent on a Unix socket, bridged into one effect's VM.
//!
//! The private keys stay in this process: the guest can list the identities and ask for signatures
//! (`PROTOCOL.agent`), nothing else. Every signature is recorded with the host it was for, which
//! OpenSSH 8.9 and later tell the agent (`session-bind@openssh.com`).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, anyhow, ensure};
use base64::Engine as _;
use ed25519_dalek::{Signer as _, SigningKey};
use parking_lot::Mutex;
use shelter_proto::runner::SshSignRef;
use ssh_key::{Certificate, PrivateKey, private::Ed25519Keypair};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::AbortHandle;

const MAX_MESSAGE: usize = 256 << 10;
/// Later signatures are made, but not recorded.
const MAX_SIGNS: usize = 256;

const FAILURE: u8 = 5;
const SUCCESS: u8 = 6;
const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;
const SIGN_REQUEST: u8 = 13;
const SIGN_RESPONSE: u8 = 14;
const EXTENSION: u8 = 27;

struct Identity {
    /// The public key or certificate in SSH's wire format.
    blob: Vec<u8>,
    comment: String,
    secret_id: Option<String>,
    key: SigningKey,
}

/// A new key that only lives in memory.
pub struct EphemeralKey(SigningKey);

impl EphemeralKey {
    pub fn generate() -> anyhow::Result<Self> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).context("generate an SSH key")?;
        Ok(Self(SigningKey::from_bytes(&seed)))
    }

    pub fn public_key(&self) -> anyhow::Result<String> {
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&self.0.to_bytes()));
        Ok(key.public_key().to_openssh().context("encode an SSH key")?)
    }
}

/// Parses an SSH key secret. The error says what a maintainer has to change.
pub fn parse_private_key(text: &str) -> anyhow::Result<PrivateKey> {
    let key = PrivateKey::from_openssh(text.trim()).map_err(|_| {
        anyhow!("The SSH key is not a private key in OpenSSH format (-----BEGIN OPENSSH PRIVATE KEY-----)")
    })?;
    ensure!(
        !key.is_encrypted(),
        "The SSH key has a passphrase; remove it with ssh-keygen -p"
    );
    ensure!(
        key.key_data().ed25519().is_some(),
        "The SSH key is not an Ed25519 key; create one with ssh-keygen -t ed25519"
    );
    Ok(key)
}

/// Collects what an [`SshAgent`] offers.
#[derive(Default)]
pub struct SshAgentBuilder {
    identities: Vec<Identity>,
}

impl SshAgentBuilder {
    /// Adds `key` with the certificate `openssh` that was signed for it.
    pub fn certificate(
        &mut self,
        key: EphemeralKey,
        openssh: &str,
        key_id: &str,
    ) -> anyhow::Result<()> {
        let certificate =
            Certificate::from_openssh(openssh).context("parse the signed SSH certificate")?;
        self.identities.push(Identity {
            blob: certificate
                .to_bytes()
                .context("encode the SSH certificate")?,
            comment: key_id.to_owned(),
            secret_id: None,
            key: key.0,
        });
        Ok(())
    }

    /// Adds the SSH key secret `name`.
    pub fn secret_key(&mut self, secret_id: &str, name: &str, openssh: &str) -> anyhow::Result<()> {
        let parsed = parse_private_key(openssh)
            .with_context(|| format!("read the SSH key secret {name}"))?;
        let pair = parsed
            .key_data()
            .ed25519()
            .expect("checked by parse_private_key");
        self.identities.push(Identity {
            blob: parsed
                .public_key()
                .to_bytes()
                .context("encode an SSH key")?,
            comment: format!("secret:{name}"),
            secret_id: Some(secret_id.to_owned()),
            key: SigningKey::from_bytes(pair.private.as_ref()),
        });
        Ok(())
    }

    /// Serves the identities until the result is dropped. `known_hosts` names the hosts in the record.
    pub fn start(self, known_hosts: &str) -> anyhow::Result<SshAgent> {
        let dir = tempfile::Builder::new()
            .prefix("shelter-ssh-agent-")
            .tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let socket = dir.path().join("agent.sock");
        let listener = UnixListener::bind(&socket).context("bind the SSH agent's socket")?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        let shared = Arc::new(Shared {
            identities: self.identities,
            hosts: host_keys(known_hosts),
            signs: Mutex::new(Vec::new()),
        });
        let serving = shared.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = serving.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, &shared).await;
                });
            }
        })
        .abort_handle();
        Ok(SshAgent {
            socket,
            _dir: dir,
            task,
            shared,
        })
    }
}

struct Shared {
    identities: Vec<Identity>,
    /// The key of each host, in SSH's wire format, with the host's name.
    hosts: Vec<(Vec<u8>, String)>,
    signs: Mutex<Vec<SshSignRef>>,
}

pub struct SshAgent {
    socket: PathBuf,
    _dir: tempfile::TempDir,
    task: AbortHandle,
    shared: Arc<Shared>,
}

impl Drop for SshAgent {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SshAgent {
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn signs(&self) -> Vec<SshSignRef> {
        self.shared.signs.lock().clone()
    }
}

/// The host keys of `known_hosts`. Hashed names stay unknown.
fn host_keys(known_hosts: &str) -> Vec<(Vec<u8>, String)> {
    known_hosts
        .lines()
        .filter(|line| !line.starts_with(['#', '@', '|']))
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let (names, _kind, key) = (fields.next()?, fields.next()?, fields.next()?);
            let key = base64::engine::general_purpose::STANDARD.decode(key).ok()?;
            Some((key, names.split(',').next()?.to_owned()))
        })
        .collect()
}

fn put(buffer: &mut Vec<u8>, bytes: &[u8]) {
    buffer.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buffer.extend_from_slice(bytes);
}

fn take<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, rest) = input.split_first_chunk::<4>()?;
    let (value, rest) = rest.split_at_checked(u32::from_be_bytes(*length) as usize)?;
    *input = rest;
    Some(value)
}

async fn serve(mut stream: UnixStream, shared: &Shared) -> std::io::Result<()> {
    // The host of this connection: OpenSSH opens one for each login.
    let mut host = None;
    loop {
        let mut length = [0u8; 4];
        match stream.read_exact(&mut length).await {
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        };
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > MAX_MESSAGE {
            return Ok(());
        }
        let mut message = vec![0u8; length];
        stream.read_exact(&mut message).await?;
        let answer = answer(&message, shared, &mut host).unwrap_or_else(|| vec![FAILURE]);
        let mut packet = Vec::with_capacity(answer.len() + 4);
        put(&mut packet, &answer);
        stream.write_all(&packet).await?;
    }
}

fn answer(message: &[u8], shared: &Shared, host: &mut Option<String>) -> Option<Vec<u8>> {
    let (&kind, mut body) = message.split_first()?;
    match kind {
        REQUEST_IDENTITIES => {
            let mut out = vec![IDENTITIES_ANSWER];
            out.extend_from_slice(&(shared.identities.len() as u32).to_be_bytes());
            for identity in &shared.identities {
                put(&mut out, &identity.blob);
                put(&mut out, identity.comment.as_bytes());
            }
            Some(out)
        }
        SIGN_REQUEST => {
            let (blob, data) = (take(&mut body)?, take(&mut body)?);
            let identity = shared
                .identities
                .iter()
                .find(|identity| identity.blob == blob)?;
            let mut signature = Vec::new();
            put(&mut signature, b"ssh-ed25519");
            put(&mut signature, &identity.key.sign(data).to_bytes());
            let mut signs = shared.signs.lock();
            if signs.len() < MAX_SIGNS {
                signs.push(SshSignRef {
                    key_id: identity.comment.clone(),
                    secret_id: identity.secret_id.clone(),
                    host: host.clone(),
                    at_ms: chrono::Utc::now().timestamp_millis(),
                });
            }
            let mut out = vec![SIGN_RESPONSE];
            put(&mut out, &signature);
            Some(out)
        }
        EXTENSION if take(&mut body)? == b"session-bind@openssh.com" => {
            let key = take(&mut body)?;
            *host = shared
                .hosts
                .iter()
                .find(|(known, _)| known == key)
                .map(|(_, name)| name.clone());
            Some(vec![SUCCESS])
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier as _};
    use ssh_key::LineEnding;

    async fn ask(stream: &mut UnixStream, message: &[u8]) -> Vec<u8> {
        let mut packet = Vec::new();
        put(&mut packet, message);
        stream.write_all(&packet).await.unwrap();
        let mut length = [0u8; 4];
        stream.read_exact(&mut length).await.unwrap();
        let mut answer = vec![0u8; u32::from_be_bytes(length) as usize];
        stream.read_exact(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn signatures_are_recorded_with_the_host_they_are_for() {
        let key = EphemeralKey::generate().unwrap();
        let verifying = key.0.verifying_key();
        let pem = PrivateKey::from(Ed25519Keypair::from_seed(&key.0.to_bytes()))
            .to_openssh(LineEnding::LF)
            .unwrap();
        let host = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))
            .public_key()
            .clone();

        let mut builder = SshAgentBuilder::default();
        builder.secret_key("sec_1", "DEPLOY", &pem).unwrap();
        let agent = builder
            .start(&format!(
                "# hosts\nweb1.example,10.0.0.1 {}\n",
                host.to_openssh().unwrap()
            ))
            .unwrap();
        let mut stream = UnixStream::connect(agent.socket()).await.unwrap();

        let mut identities = &ask(&mut stream, &[REQUEST_IDENTITIES]).await[5..];
        let blob = take(&mut identities).unwrap().to_vec();
        let mut bind = vec![EXTENSION];
        for part in [
            b"session-bind@openssh.com".as_slice(),
            &host.to_bytes().unwrap(),
            b"session",
            b"signature",
        ] {
            put(&mut bind, part);
        }
        bind.push(0);
        assert_eq!(ask(&mut stream, &bind).await, [SUCCESS]);

        let mut sign = vec![SIGN_REQUEST];
        put(&mut sign, &blob);
        put(&mut sign, b"challenge");
        sign.extend_from_slice(&[0; 4]);
        let answer = ask(&mut stream, &sign).await;
        assert_eq!(answer[0], SIGN_RESPONSE);
        let mut signature = take(&mut &answer[1..]).unwrap();
        assert_eq!(take(&mut signature).unwrap(), b"ssh-ed25519");
        let signature = Signature::from_slice(take(&mut signature).unwrap()).unwrap();
        verifying.verify(b"challenge", &signature).unwrap();

        // Adding an identity is refused.
        assert_eq!(ask(&mut stream, &[17]).await, [FAILURE]);
        let signs = agent.signs();
        assert_eq!(signs.len(), 1);
        assert_eq!(signs[0].host.as_deref(), Some("web1.example"));
        assert_eq!(signs[0].secret_id.as_deref(), Some("sec_1"));
        assert_eq!(signs[0].key_id, "secret:DEPLOY");
    }

    #[test]
    fn unusable_keys_are_refused_with_a_reason() {
        assert!(
            parse_private_key("not a key")
                .unwrap_err()
                .to_string()
                .contains("OpenSSH format")
        );
        let encrypted = "-----BEGIN OPENSSH PRIVATE KEY-----\n\
            b3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABAFlRMP5V\n";
        assert!(parse_private_key(encrypted).is_err());
    }
}
