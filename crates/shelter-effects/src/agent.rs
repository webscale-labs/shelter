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
use ed25519_dalek::{Signer as _, SigningKey, Verifier as _};
use parking_lot::Mutex;
use shelter_proto::host_pattern::{self, canonical_host_pattern};
use shelter_proto::runner::SshSignRef;
use ssh_key::{Certificate, PrivateKey, PublicKey, Signature, private::Ed25519Keypair};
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
    /// The only hosts for which it signs. Without any, all.
    hosts: Vec<String>,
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
            hosts: Vec::new(),
        });
        Ok(())
    }

    /// Adds the SSH key secret `name`, which only signs for `hosts` if there are any.
    pub fn secret_key(
        &mut self,
        secret_id: &str,
        name: &str,
        openssh: &str,
        hosts: &[String],
    ) -> anyhow::Result<()> {
        let hosts = hosts.iter().map(|host| ssh_host(host));
        let hosts = hosts.collect::<anyhow::Result<_>>()?;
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
            hosts,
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
    /// The key of each host, in SSH's wire format, with the names of the host.
    hosts: Vec<(Vec<u8>, Vec<String>)>,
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

/// The host keys of `known_hosts`, each with the names of all its lines: `ssh-keyscan` writes one for each
/// name. Hashed names stay unknown.
fn host_keys(known_hosts: &str) -> Vec<(Vec<u8>, Vec<String>)> {
    let lines = known_hosts
        .lines()
        .filter(|line| !line.starts_with(['#', '@', '|']));
    let lines = lines.filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        let (names, _kind, key) = (fields.next()?, fields.next()?, fields.next()?);
        let key = base64::engine::general_purpose::STANDARD.decode(key).ok()?;
        Some((key, names.split(',').map(str::to_owned)))
    });
    let mut hosts: Vec<(Vec<u8>, Vec<String>)> = Vec::new();
    for (key, names) in lines {
        match hosts.iter_mut().find(|(known, _)| *known == key) {
            Some((_, all)) => all.extend(names),
            None => hosts.push((key, names.collect())),
        }
    }
    hosts
}

/// The host pattern of an entry of an SSH key's hosts, for port 22 unless it says another one.
pub(crate) fn ssh_host(host: &str) -> anyhow::Result<String> {
    let host = canonical_host_pattern(host).with_context(|| format!("invalid host {host:?}"))?;
    Ok(match host_pattern::split_pattern(&host) {
        (_, Some(_)) => host,
        (_, None) => format!("{host}:22"),
    })
}

/// Whether one of `patterns` covers the host `name` of `known_hosts`, which is `host` or `[host]:port`.
fn covers(patterns: &[String], name: &str) -> bool {
    let (host, port) = match name
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("]:"))
    {
        Some((host, port)) => (host, port.parse().ok()),
        None => (name, Some(22)),
    };
    let host = host.to_ascii_lowercase();
    port.is_some_and(|port| {
        let mut patterns = patterns.iter();
        patterns.any(|pattern| host_pattern::covers(pattern, &host, port))
    })
}

/// The login that a connection to the agent is for.
struct Session {
    id: Vec<u8>,
    /// The names of its host.
    host: Vec<String>,
}

/// Reads `session-bind@openssh.com`: the host's key, the session, and the host's signature of that. The
/// guest could name any host whose public key it knows, but only the host itself can sign.
fn bind(body: &mut &[u8], shared: &Shared) -> Option<Session> {
    let (key, id, signature) = (take(body)?, take(body)?, take(body)?);
    let (_, host) = shared.hosts.iter().find(|(known, _)| known == key)?;
    let signature = Signature::try_from(signature).ok()?;
    let key = PublicKey::from_bytes(key).ok()?;
    key.key_data().verify(id, &signature).ok()?;
    Some(Session {
        id: id.to_vec(),
        host: host.clone(),
    })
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
    // OpenSSH opens a connection for each login.
    let mut session = None;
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
        let answer = answer(&message, shared, &mut session).unwrap_or_else(|| vec![FAILURE]);
        let mut packet = Vec::with_capacity(answer.len() + 4);
        put(&mut packet, &answer);
        stream.write_all(&packet).await?;
    }
}

fn answer(message: &[u8], shared: &Shared, session: &mut Option<Session>) -> Option<Vec<u8>> {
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
            // What a login signs starts with its session.
            let host = session
                .as_ref()
                .filter(|session| take(&mut &*data) == Some(&session.id));
            let host = host.map_or(&[][..], |session| &session.host);
            let host = match &identity.hosts[..] {
                [] => host.first(),
                allowed => Some(host.iter().find(|name| covers(allowed, name))?),
            };
            let mut signature = Vec::new();
            put(&mut signature, b"ssh-ed25519");
            put(&mut signature, &identity.key.sign(data).to_bytes());
            let mut signs = shared.signs.lock();
            if signs.len() < MAX_SIGNS {
                signs.push(SshSignRef {
                    key_id: identity.comment.clone(),
                    secret_id: identity.secret_id.clone(),
                    host: host.cloned(),
                    at_ms: chrono::Utc::now().timestamp_millis(),
                });
            }
            let mut out = vec![SIGN_RESPONSE];
            put(&mut out, &signature);
            Some(out)
        }
        EXTENSION if take(&mut body)? == b"session-bind@openssh.com" => {
            *session = bind(&mut body, shared);
            Some(vec![SUCCESS])
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// The key of a host, and its line in `known_hosts`.
    fn host(seed: u8, names: &str) -> (SigningKey, String) {
        let key = SigningKey::from_bytes(&[seed; 32]);
        let public = PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]));
        let public = public.public_key().to_openssh().unwrap();
        (key, format!("{names} {public}\n"))
    }

    /// Says that the connection is for `session` with the host whose public key is that of `host`, with a
    /// signature by `signer`.
    fn bind_to(host: &SigningKey, signer: &SigningKey, session: &[u8]) -> Vec<u8> {
        let mut key = Vec::new();
        put(&mut key, b"ssh-ed25519");
        put(&mut key, host.verifying_key().as_bytes());
        let mut signature = Vec::new();
        put(&mut signature, b"ssh-ed25519");
        put(&mut signature, &signer.sign(session).to_bytes());
        let mut bind = vec![EXTENSION];
        for part in [&b"session-bind@openssh.com"[..], &key, session, &signature] {
            put(&mut bind, part);
        }
        bind.push(0);
        bind
    }

    /// Asks for the signature of a login in `session` with the key `blob`.
    fn login(blob: &[u8], session: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut data = Vec::new();
        put(&mut data, session);
        data.push(50);
        let mut sign = vec![SIGN_REQUEST];
        put(&mut sign, blob);
        put(&mut sign, &data);
        sign.extend_from_slice(&[0; 4]);
        (sign, data)
    }

    async fn first_identity(stream: &mut UnixStream) -> Vec<u8> {
        let identities = ask(stream, &[REQUEST_IDENTITIES]).await;
        take(&mut &identities[5..]).unwrap().to_vec()
    }

    #[tokio::test]
    async fn signatures_are_recorded_with_the_host_they_are_for() {
        let key = EphemeralKey::generate().unwrap();
        let verifying = key.0.verifying_key();
        let pem = PrivateKey::from(Ed25519Keypair::from_seed(&key.0.to_bytes()))
            .to_openssh(LineEnding::LF)
            .unwrap();
        let (web, known) = host(7, "web1.example,10.0.0.1");
        let mut builder = SshAgentBuilder::default();
        builder.secret_key("sec_1", "DEPLOY", &pem, &[]).unwrap();
        let agent = builder.start(&format!("# hosts\n{known}")).unwrap();
        let mut stream = UnixStream::connect(agent.socket()).await.unwrap();

        let blob = first_identity(&mut stream).await;
        let bind = bind_to(&web, &web, b"session");
        assert_eq!(ask(&mut stream, &bind).await, [SUCCESS]);
        let (sign, data) = login(&blob, b"session");
        let answer = ask(&mut stream, &sign).await;
        assert_eq!(answer[0], SIGN_RESPONSE);
        let mut signature = take(&mut &answer[1..]).unwrap();
        assert_eq!(take(&mut signature).unwrap(), b"ssh-ed25519");
        let signature = take(&mut signature).unwrap();
        let signature = ed25519_dalek::Signature::from_slice(signature).unwrap();
        verifying.verify(&data, &signature).unwrap();
        // A key without hosts signs for any, and nobody vouches for this one.
        assert_eq!(
            ask(&mut stream, &login(&blob, b"other").0).await[0],
            SIGN_RESPONSE
        );

        // Adding an identity is refused.
        assert_eq!(ask(&mut stream, &[17]).await, [FAILURE]);
        let signs = agent.signs();
        assert_eq!(signs.len(), 2);
        assert_eq!(signs[0].host.as_deref(), Some("web1.example"));
        assert_eq!(signs[0].secret_id.as_deref(), Some("sec_1"));
        assert_eq!(signs[0].key_id, "secret:DEPLOY");
        assert_eq!(signs[1].host, None);
    }

    #[tokio::test]
    async fn a_key_with_hosts_signs_only_for_logins_on_these() {
        let pem = PrivateKey::from(Ed25519Keypair::from_seed(&[1; 32]))
            .to_openssh(LineEnding::LF)
            .unwrap();
        // As `ssh-keyscan 10.0.0.1 web1.example` writes them.
        let (web, first_line) = host(7, "10.0.0.1");
        let web_line = format!("{first_line}{}", host(7, "web1.example").1);
        let (alternate, alternate_line) = host(8, "[db.example]:2222");
        let (other, other_line) = host(9, "other.example,[web1.example]:2222");
        let (unknown, _) = host(10, "unknown");
        let mut builder = SshAgentBuilder::default();
        let hosts = ["web1.example", "db.example:2222"].map(str::to_owned);
        builder.secret_key("sec_1", "DEPLOY", &pem, &hosts).unwrap();
        let known = format!("{web_line}{alternate_line}{other_line}");
        let agent = builder.start(&known).unwrap();
        for (host, signer, bound, signed, allowed) in [
            (&web, &web, b"one", b"one", true),
            (&alternate, &alternate, b"one", b"one", true),
            (&other, &other, b"one", b"one", false),
            (&unknown, &unknown, b"one", b"one", false),
            // The guest names an allowed host, but talks to another one.
            (&web, &other, b"one", b"one", false),
            (&web, &web, b"one", b"two", false),
        ] {
            let mut stream = UnixStream::connect(agent.socket()).await.unwrap();
            let blob = first_identity(&mut stream).await;
            let (sign, _) = login(&blob, signed);
            assert_eq!(ask(&mut stream, &sign).await, [FAILURE], "without a host");
            ask(&mut stream, &bind_to(host, signer, bound)).await;
            assert_eq!(ask(&mut stream, &sign).await[0] == SIGN_RESPONSE, allowed);
        }
        let signs = agent.signs().into_iter().filter_map(|sign| sign.host);
        assert_eq!(
            signs.collect::<Vec<_>>(),
            ["web1.example", "[db.example]:2222"]
        );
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
