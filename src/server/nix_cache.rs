//! A project-scoped Nix binary cache: NAR bytes and signed `.narinfo` metadata, served to any
//! reader the project's REST API admits, so a clean Nix store can substitute a CI-built output
//! and its runtime closure instead of rebuilding it.
//!
//! The cache is separate from the CI dependency-staging cache (`ci_dependencies`): that one feeds
//! a build, this one publishes what a build produced. The guest never holds the signing key; it
//! only dumps NARs and metadata ([`crate::server::ci::import_cache`]), and the host validates
//! every store path, hash, size, and reference before it signs and stores an entry. An incomplete
//! export therefore never appears as a cache hit: an entry exists only once its NAR bytes are
//! stored.
//!
//! Nix's substituter protocol is three reads, each under the project's REST path
//! `.../nix-cache`:
//!
//! | Request | Answer |
//! | --- | --- |
//! | `nix-cache-info` | the store directory, mass-query flag, priority, and the cache key |
//! | `{hash}.narinfo` | the signed metadata of that NAR |
//! | `nar/{hash}.nar` | the NAR bytes |
//!
//! The metadata is signed with a dedicated ed25519 key (`shelter-cache`), which an operator adds
//! to `trusted-public-keys`; its seed lives beside the database like the auth key.

use std::path::Path;

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};
use std::io::Read as _;

use crate::AppState;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::reads;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::storage::Storage;
use crate::server::storage::now_millis;
use treat::axum::response::Response;

/// The name Nix shows for the cache key and looks up in `trusted-public-keys`.
pub const KEY_NAME: &str = "shelter-cache";

/// The store directory every NAR lives under.
pub const STORE_DIR: &str = "/nix/store";

/// The priority the cache advertises to Nix (lower is preferred).
pub const PRIORITY: u8 = 40;

/// The signing key of the binary cache, loaded once per process.
pub struct Cache {
    key: SigningKey,
}

impl Cache {
    /// Loads the cache key from `dir/the cache key file`, creating it on the first start. The
    /// file is 32 random bytes in hex; the public key is derived from them.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join("nix-cache.key");
        let seed = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let bytes =
                    hex::decode(text.trim()).context("the Nix cache key is not hexadecimal")?;
                let bytes: [u8; 32] = bytes
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("the Nix cache key must be 32 bytes"))?;
                bytes
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut bytes = [0u8; 32];
                getrandom::fill(&mut bytes)
                    .map_err(|error| anyhow::anyhow!("random key failed: {error}"))?;
                std::fs::write(&path, format!("{}\n", hex::encode(bytes)))
                    .with_context(|| format!("failed to write {}", path.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                }
                tracing::info!(
                    path = %path.display(),
                    "created the Nix binary cache key; add its public key to trusted-public-keys"
                );
                bytes
            }
            Err(error) => {
                return Err(error).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        Ok(Self {
            key: SigningKey::from_bytes(&seed),
        })
    }

    /// A cache with an explicit key, for tests.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            key: SigningKey::from_bytes(&seed),
        }
    }

    /// The public key line an operator adds to `trusted-public-keys`:
    /// `shelter-cache:<base64 ed25519 public key>`.
    pub fn public_key(&self) -> String {
        format!(
            "{KEY_NAME}:{}",
            BASE64.encode(self.key.verifying_key().to_bytes())
        )
    }

    /// The body of `nix-cache-info`.
    pub fn info(&self) -> String {
        format!("StoreDir: {STORE_DIR}\nWantMassQuery: 1\nPriority: {PRIORITY}\n",)
    }

    /// Signs `fingerprint` and gives the `Sig:` value: `shelter-cache:<base64 signature>`.
    pub fn sign(&self, fingerprint: &str) -> String {
        let signature = self.key.sign(fingerprint.as_bytes());
        format!("{KEY_NAME}:{}", BASE64.encode(signature.to_bytes()))
    }

    /// Checks that a signature this cache made verifies. Used where a stored entry is re-read, so
    /// a corrupted narinfo is never served as trusted.
    pub fn verifies(public_key: &VerifyingKey, fingerprint: &str, sig: &str) -> bool {
        let Some(rest) = sig.strip_prefix(&format!("{KEY_NAME}:")) else {
            return false;
        };
        let Ok(raw) = BASE64.decode(rest) else {
            return false;
        };
        let Ok(bytes) = <[u8; 64]>::try_from(raw) else {
            return false;
        };
        public_key
            .verify_strict(
                fingerprint.as_bytes(),
                &ed25519_dalek::Signature::from_bytes(&bytes),
            )
            .is_ok()
    }
}

/// One validated NAR export from the CI guest, ready to sign and store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Export {
    /// The Nix base32 hash of the NAR.
    pub nar_hash: String,
    /// The store path the NAR holds.
    pub store_path: String,
    /// The NAR's size in bytes.
    pub nar_size: u64,
    /// The store paths the NAR references, sorted and deduplicated, without itself.
    pub references: Vec<String>,
    /// The derivation that built it, if any.
    pub deriver: Option<String>,
}

impl Export {
    /// Checks a guest-reported entry: a canonical store path under [`STORE_DIR`], a Nix base32
    /// hash of the right shape, a positive size, and references under [`STORE_DIR`] other than
    /// the path itself.
    pub fn validate(&self) -> anyhow::Result<()> {
        if !is_store_path(&self.store_path) {
            bail!("not a store path: {}", self.store_path);
        }
        if !is_nix32(&self.nar_hash) {
            bail!("not a NAR hash: {}", self.nar_hash);
        }
        if self.nar_size == 0 {
            bail!("the NAR of {} is empty", self.store_path);
        }
        for reference in &self.references {
            if !is_store_path(reference) {
                bail!("not a store path reference: {reference}");
            }
            if reference == &self.store_path {
                bail!("{} references itself", self.store_path);
            }
        }
        if let Some(deriver) = &self.deriver
            && !is_store_path(deriver)
        {
            bail!("not a store path deriver: {deriver}");
        }
        Ok(())
    }

    /// Nix's fingerprint of this path: `1;<store path>;<nar hash>;<nar size>;<references>`, the
    /// references comma-separated in sorted order. This is what the cache signs.
    pub fn fingerprint(&self) -> String {
        let mut references = self.references.clone();
        references.sort();
        references.dedup();
        format!(
            "1;{};sha256:{};{};{}",
            self.store_path,
            self.nar_hash,
            self.nar_size,
            references.join(",")
        )
    }

    /// The `.narinfo` text, served at `nar/{nar_hash}.nar`, uncompressed.
    pub(crate) fn narinfo(&self, cache: &Cache) -> String {
        let mut text = format!(
            "StorePath: {}\nURL: nar/{}.nar\nCompression: none\nFileHash: sha256:{}\nFileSize: {}\nNarHash: sha256:{}\nNarSize: {}\n",
            self.store_path,
            self.nar_hash,
            self.nar_hash,
            self.nar_size,
            self.nar_hash,
            self.nar_size
        );
        if !self.references.is_empty() {
            let mut references: Vec<&str> =
                self.references.iter().map(|path| base_name(path)).collect();
            references.sort();
            references.dedup();
            text.push_str(&format!("References: {}\n", references.join(" ")));
        }
        if let Some(deriver) = &self.deriver {
            text.push_str(&format!("Deriver: {}\n", base_name(deriver)));
        }
        text.push_str(&format!("Sig: {}\n", cache.sign(&self.fingerprint())));
        text
    }

    /// The store path's hash prefix: the 32 base32 characters Nix names its `.narinfo` request
    /// after (`/nix/store/<prefix>-<name>`).
    pub fn path_hash(&self) -> &str {
        self.store_path
            .strip_prefix("/nix/store/")
            .and_then(|rest| rest.split_once('-'))
            .map_or("", |(hash, _)| hash)
    }
}

/// Whether `path` is `/nix/store/<32 base32 chars>-<name>`.
fn is_store_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/nix/store/") else {
        return false;
    };
    let Some((hash, name)) = rest.split_once('-') else {
        return false;
    };
    hash.len() == 32
        && hash.bytes().all(|b| is_nix32_byte(b))
        && !name.is_empty()
        && name.len() <= 211
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
}

/// The base name of a store path: `/nix/store/<base name>` → `<base name>` (Nix writes base
/// names in a `.narinfo`'s `References:` and `Deriver:` lines, and full paths in a fingerprint).
fn base_name(path: &str) -> &str {
    path.strip_prefix("/nix/store/").unwrap_or(path)
}

fn is_nix32_byte(b: u8) -> bool {
    b"0123456789abcdfghijklmnpqrsvwxyz".contains(&b)
}

/// Whether `text` is a 52-digit Nix base32 SHA-256 hash.
fn is_nix32(text: &str) -> bool {
    is_hash32(text, 52)
}

/// Whether `text` is `len` Nix base32 digits (a 160-bit store-path prefix is 32, a SHA-256 is 52).
fn is_hash32(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(is_nix32_byte)
}

/// Nix's base32 text of `bytes` (little-endian 5-bit groups, reversed).
pub fn nix_base32(bytes: &[u8]) -> String {
    const CHARS: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    if bytes.is_empty() {
        return String::new();
    }
    let len = (bytes.len() * 8 - 1) / 5 + 1;
    let mut out = String::with_capacity(len);
    for n in (0..len).rev() {
        let bit = n * 5;
        let index = bit / 8;
        let offset = bit % 8;
        let mut value = (bytes[index] as u16) >> offset;
        if index + 1 < bytes.len() {
            value |= (bytes[index + 1] as u16) << (8 - offset);
        }
        out.push(CHARS[(value & 0x1f) as usize] as char);
    }
    out
}

/// The Nix base32 hash of a NAR's bytes.
pub fn nar_hash(nar: &[u8]) -> String {
    use sha2::Digest as _;
    nix_base32(&sha2::Sha256::digest(nar))
}

/// Resolves `path` to its project, or `404`.
async fn project(state: &AppState, path: &str) -> ApiResult<std::sync::Arc<Project>> {
    state.registry.get(&reads::project_path(path)?).await
}

/// `GET .../nix-cache/nix-cache-info`: the cache's identity.
pub async fn info(state: &AppState, path: &str) -> ApiResult<String> {
    project(state, path).await?;
    Ok(state.nix_cache.info())
}

/// `GET .../nix-cache/{path hash}.narinfo`: the signed metadata of the store path whose hash
/// prefix is `hash`, or `404`.
pub async fn narinfo(state: &AppState, path: &str, hash: &str) -> ApiResult<String> {
    if !is_hash32(hash, 32) {
        return Err(ApiError::not_found(
            "narinfo_not_found",
            "no such NAR in this cache",
        ));
    }
    let project = project(state, path).await?;
    match project.storage.read_narinfo(project.id, hash).await? {
        Some((narinfo, _)) => Ok(narinfo),
        None => Err(ApiError::not_found(
            "narinfo_not_found",
            "no such NAR in this cache",
        )),
    }
}

/// `GET .../nix-cache/nar/{hash}.nar`: the NAR bytes of `hash`, or `404`, as an
/// `application/x-nix-nar` response cached forever (a NAR hash names its content).
pub async fn nar_response(state: &AppState, path: &str, hash: &str) -> ApiResult<Response> {
    use treat::axum::http::HeaderValue;
    use treat::axum::http::header;
    use treat::axum::response::IntoResponse as _;

    if !is_nix32(hash) {
        return Err(ApiError::not_found(
            "nar_not_found",
            "no such NAR in this cache",
        ));
    }
    let project = project(state, path).await?;
    let Some(bytes) = project.storage.read_nar(project.id, hash, None).await? else {
        return Err(ApiError::not_found(
            "nar_not_found",
            "no such NAR in this cache",
        ));
    };
    let mut response = bytes.into_body().into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-nix-nar"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    Ok(response)
}

/// Validates, signs, and stores one guest export. `nar` is the NAR's bytes, whose hash must
/// match `export.nar_hash`; a mismatch is refused rather than signed.
pub async fn publish(
    storage: &Storage,
    cache: &Cache,
    project: StorageProjectId,
    export: &Export,
    nar: &[u8],
) -> anyhow::Result<()> {
    export.validate()?;
    let expected = nar_hash(nar);
    ensure!(
        expected == export.nar_hash,
        "the NAR of {} has hash {expected}, not {}",
        export.store_path,
        export.nar_hash
    );
    let narinfo = export.narinfo(cache);
    storage
        .put_nar(
            project,
            export.path_hash(),
            &export.nar_hash,
            &narinfo,
            nar,
            now_millis(),
        )
        .await?;
    Ok(())
}

/// One guest export: the metadata of each store path and its NAR's bytes.
pub struct Bundle {
    pub entries: Vec<(Export, Vec<u8>)>,
}

/// The largest guest export the host accepts: a tar of NARs and their manifest.
pub const MAX_BUNDLE_BYTES: u64 = 2 << 30;

/// The largest number of store paths one export may publish.
const MAX_EXPORT_ENTRIES: usize = 512;

/// Parses and fully validates a guest export tar ([`Bundle`]'s shape): `manifest.json`, then a
/// `nar/<hash>.nar` member for each entry. Every NAR is re-hashed against the manifest; a
/// manifest entry without its NAR, or a NAR without its entry, is an error, so an export
/// publishes silently only when it is complete.
pub fn parse_bundle(tar_bytes: &[u8]) -> anyhow::Result<Bundle> {
    #[derive(serde::Deserialize)]
    struct Manifest {
        entries: Vec<Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        nar_hash: String,
        store_path: String,
        nar_size: u64,
        #[serde(default)]
        references: Vec<String>,
        #[serde(default)]
        deriver: Option<String>,
    }

    let mut archive = tar::Archive::new(tar_bytes);
    let mut manifest: Option<Manifest> = None;
    let mut nars: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
    for member in archive.entries()? {
        let mut member = member?;
        let path = member.path()?.into_owned();
        let path = path.to_str().context("a bundle member name is not UTF-8")?;
        ensure!(
            member.header().entry_type().is_file(),
            "the bundle holds a non-file member {path:?}"
        );
        if path == "manifest.json" {
            let mut bytes = Vec::new();
            member
                .by_ref()
                .take(MAX_REPORT_BYTES as u64)
                .read_to_end(&mut bytes)?;
            ensure!(
                member.header().size()? as usize == bytes.len(),
                "the bundle manifest exceeds its limit"
            );
            manifest = Some(serde_json::from_slice(&bytes).context("malformed bundle manifest")?);
            continue;
        }
        let Some(hash) = path
            .strip_prefix("nar/")
            .and_then(|name| name.strip_suffix(".nar"))
        else {
            return Err(anyhow::anyhow!("unexpected bundle member {path:?}"));
        };
        ensure!(is_nix32(hash), "a bundle NAR has an invalid name {path:?}");
        ensure!(
            member.size() <= MAX_NAR_BYTES,
            "a bundle NAR exceeds the size limit"
        );
        let mut bytes = Vec::with_capacity(member.size() as usize);
        member.read_to_end(&mut bytes)?;
        nars.insert(hash.to_owned(), bytes);
    }
    let manifest = manifest.context("the bundle has no manifest.json")?;
    ensure!(
        manifest.entries.len() <= MAX_EXPORT_ENTRIES,
        "the bundle holds too many store paths"
    );
    let mut entries = Vec::with_capacity(manifest.entries.len());
    let mut seen = std::collections::HashSet::new();
    for entry in manifest.entries {
        let export = Export {
            nar_hash: entry.nar_hash,
            store_path: entry.store_path,
            nar_size: entry.nar_size,
            references: entry.references,
            deriver: entry.deriver,
        };
        export.validate()?;
        ensure!(
            seen.insert(export.nar_hash.clone()),
            "the bundle lists a NAR twice: {}",
            export.nar_hash
        );
        let nar = nars
            .remove(&export.nar_hash)
            .with_context(|| format!("the bundle lacks the NAR of {}", export.store_path))?;
        ensure!(
            nar.len() as u64 == export.nar_size,
            "the NAR of {} has size {}, not {}",
            export.store_path,
            nar.len(),
            export.nar_size
        );
        ensure!(
            nar_hash(&nar) == export.nar_hash,
            "the NAR of {} does not hash to the manifest's value",
            export.store_path
        );
        entries.push((export, nar));
    }
    ensure!(
        nars.is_empty(),
        "the bundle holds {} NARs its manifest does not list",
        nars.len()
    );
    Ok(Bundle { entries })
}

/// The largest NAR the host stores (a single store path's dump).
const MAX_NAR_BYTES: u64 = 512 << 20;

/// The largest manifest the host reads from a bundle.
const MAX_REPORT_BYTES: usize = 4 << 20;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix_base32_matches_nix_for_a_sha256() {
        use sha2::Digest as _;
        // `nix hash file --type sha256 --base32` of the empty file.
        let digest = sha2::Sha256::digest(b"");
        assert_eq!(
            nix_base32(&digest),
            "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"
        );
    }

    #[test]
    fn store_paths_and_hashes_are_checked() {
        assert!(is_store_path(
            "/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-glibc-2.44-57"
        ));
        assert!(!is_store_path("/nix/store/xxx-glibc"));
        assert!(!is_store_path("/etc/passwd"));
        assert!(is_nix32(
            "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"
        ));
        assert!(!is_nix32("a".repeat(51).as_str()));
    }

    #[test]
    fn fingerprint_references_and_signature_round_trip() {
        let export = Export {
            nar_hash: "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73".into(),
            store_path: "/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-glibc-2.44-57".into(),
            nar_size: 35578240,
            references: vec![
                "/nix/store/b595iz5p53fs9lgf9204vrcmis10b2pp-libidn2-2.3.8".into(),
                "/nix/store/5yk9i4x442q0gi3xhjwlkmzq30m8dxmr-xgcc-16.2.0-libgcc".into(),
                "/nix/store/b595iz5p53fs9lgf9204vrcmis10b2pp-libidn2-2.3.8".into(),
            ],
            deriver: Some("/nix/store/gg1090xrkfl4b84w4a8csyn75q3qas1p-glibc-2.44-57.drv".into()),
        };
        export.validate().unwrap();
        let fingerprint = export.fingerprint();
        assert_eq!(
            fingerprint,
            "1;/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-glibc-2.44-57;\
             sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73;35578240;\
             /nix/store/5yk9i4x442q0gi3xhjwlkmzq30m8dxmr-xgcc-16.2.0-libgcc,\
             /nix/store/b595iz5p53fs9lgf9204vrcmis10b2pp-libidn2-2.3.8",
            "the fingerprint sorts and dedups references"
        );
        let cache = Cache::from_seed([7u8; 32]);
        let sig = cache.sign(&fingerprint);
        assert!(Cache::verifies(
            &cache.key.verifying_key(),
            &fingerprint,
            &sig
        ));
        assert!(!Cache::verifies(
            &cache.key.verifying_key(),
            "another fingerprint",
            &sig
        ));
        let narinfo = export.narinfo(&cache);
        assert!(
            narinfo.contains("URL: nar/0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73.nar")
        );
        assert!(narinfo.contains("References: 5yk9i4x442q0gi3xhjwlkmzq30m8dxmr-xgcc-16.2.0-libgcc b595iz5p53fs9lgf9204vrcmis10b2pp-libidn2-2.3.8"));
        assert!(narinfo.contains("Deriver: gg1090xrkfl4b84w4a8csyn75q3qas1p-glibc-2.44-57.drv"));
        assert!(narinfo.contains("Sig: shelter-cache:"));
        assert!(cache.public_key().starts_with("shelter-cache:"));
    }

    /// Builds a bundle tar the way the guest does: a manifest, then each NAR.
    fn bundle_tar(manifest: &str, nars: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut tar = tar::Builder::new(&mut out);
            let mut add = |name: &str, body: &[u8]| {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, name, body).unwrap();
            };
            add("manifest.json", manifest.as_bytes());
            for (hash, nar) in nars {
                add(&format!("nar/{hash}.nar"), nar);
            }
            tar.finish().unwrap();
        }
        out
    }

    #[test]
    fn a_complete_bundle_round_trips_and_a_broken_one_is_refused() {
        let nar = b"a NAR body";
        let hash = nar_hash(nar);
        let manifest = format!(
            r#"{{"entries":[{{"nar_hash":"{hash}","store_path":"/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-demo","nar_size":{},"references":[]}}]}}"#,
            nar.len()
        );
        let bundle = parse_bundle(&bundle_tar(&manifest, &[(&hash, nar)])).unwrap();
        assert_eq!(bundle.entries.len(), 1);
        assert_eq!(bundle.entries[0].0.nar_hash, hash);
        assert_eq!(bundle.entries[0].1, nar);

        // A mismatched NAR body is refused, as is a missing NAR and a stray one.
        let wrong = format!(
            r#"{{"entries":[{{"nar_hash":"{hash}","store_path":"/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-demo","nar_size":{},"references":[]}}]}}"#,
            nar.len()
        );
        assert!(parse_bundle(&bundle_tar(&wrong, &[(&hash, b"other")])).is_err());
        assert!(parse_bundle(&bundle_tar(&wrong, &[])).is_err());
        let empty = r#"{"entries":[]}"#;
        assert!(parse_bundle(&bundle_tar(empty, &[(&hash, nar)])).is_err());
    }
}
