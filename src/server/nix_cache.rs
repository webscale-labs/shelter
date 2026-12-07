//! A project-scoped Nix binary cache: NAR bytes and signed `.narinfo` metadata, served to any
//! reader the project's REST API admits, so a clean Nix store can substitute a CI-built output
//! and its runtime closure instead of rebuilding it.
//!
//! The cache is separate from the CI dependency-staging cache (`ci_dependencies`): that one feeds
//! a build, this one publishes what a build produced. The guest never holds the signing key; it
//! only dumps NARs and metadata (`shelter-ci-export-cache` in `nix/ci-guest.nix`), and the host
//! validates every store path, hash, size, and reference before it signs and stores an entry. An
//! incomplete export therefore never appears as a cache hit: an entry exists only once its NAR
//! bytes are stored.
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

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signer as _, SigningKey};
use sha2::Digest as _;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::api::IMMUTABLE_PRIVATE;
use crate::server::error::{ApiError, ApiResult};
use crate::server::key_file;
use crate::server::nix_store::{self, HASH_LEN, SHA256_LEN, STORE_DIR};
use crate::server::project::Project;
use crate::server::reads;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::storage::Storage;
use crate::server::storage::now_millis;

/// The name Nix shows for the cache key and looks up in `trusted-public-keys`.
const KEY_NAME: &str = "shelter-cache";

/// The priority the cache advertises to Nix (lower is preferred).
const PRIORITY: u8 = 40;

/// The largest guest export the host accepts: a tar of NARs and their manifest.
pub const MAX_BUNDLE_BYTES: u64 = 2 << 30;

/// The largest number of store paths one export may publish.
const MAX_EXPORT_ENTRIES: usize = 512;

/// The largest NAR the host stores (a single store path's dump).
const MAX_NAR_BYTES: u64 = 512 << 20;

const MAX_MANIFEST_BYTES: u64 = 4 << 20;

/// The signing key of the binary cache, loaded once per process.
pub struct Cache {
    key: SigningKey,
}

impl Cache {
    /// Loads the cache key from `dir/nix-cache.key`, creating it on the first start. The file is
    /// 32 random bytes in hex; the public key is derived from them.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join("nix-cache.key");
        let file = key_file::load_or_create(&path)?;
        if file.created {
            tracing::info!(
                path = %path.display(),
                "created the Nix binary cache key; add its public key to trusted-public-keys"
            );
        }
        Ok(Self::from_seed(file.key))
    }

    pub(crate) fn from_seed(seed: [u8; 32]) -> Self {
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

    pub fn info(&self) -> String {
        format!("StoreDir: {STORE_DIR}\nWantMassQuery: 1\nPriority: {PRIORITY}\n")
    }

    fn sign(&self, fingerprint: &str) -> String {
        let signature = self.key.sign(fingerprint.as_bytes());
        format!("{KEY_NAME}:{}", BASE64.encode(signature.to_bytes()))
    }
}

/// One NAR export the CI guest reports, as its `manifest.json` lists it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Export {
    /// The Nix base32 SHA-256 of the NAR.
    pub nar_hash: String,
    pub store_path: String,
    pub nar_size: u64,
    /// The store paths the NAR references, other than itself, in any order.
    #[serde(default)]
    pub references: Vec<String>,
    /// The derivation that built it, if any.
    pub deriver: Option<String>,
}

impl Export {
    /// Checks a guest-reported entry: a store path, a Nix base32 SHA-256, a positive size, and
    /// references that are store paths other than the path itself.
    fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            nix_store::is_store_path(&self.store_path),
            "not a store path: {}",
            self.store_path
        );
        ensure!(
            nix_store::is_nix32(&self.nar_hash, SHA256_LEN),
            "not a NAR hash: {}",
            self.nar_hash
        );
        ensure!(
            self.nar_size != 0,
            "the NAR of {} is empty",
            self.store_path
        );
        for reference in &self.references {
            ensure!(
                nix_store::is_store_path(reference),
                "not a store path reference: {reference}"
            );
            ensure!(
                reference != &self.store_path,
                "{} references itself",
                self.store_path
            );
        }
        if let Some(deriver) = &self.deriver {
            ensure!(
                nix_store::is_store_path(deriver),
                "not a store path deriver: {deriver}"
            );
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
        let Self {
            store_path,
            nar_hash,
            nar_size,
            ..
        } = self;
        let mut text = format!(
            "StorePath: {store_path}\nURL: nar/{nar_hash}.nar\nCompression: none\n\
             FileHash: sha256:{nar_hash}\nFileSize: {nar_size}\n\
             NarHash: sha256:{nar_hash}\nNarSize: {nar_size}\n"
        );
        if !self.references.is_empty() {
            let mut references: Vec<&str> =
                self.references.iter().map(|path| base_name(path)).collect();
            references.sort();
            references.dedup();
            let _ = writeln!(text, "References: {}", references.join(" "));
        }
        if let Some(deriver) = &self.deriver {
            let _ = writeln!(text, "Deriver: {}", base_name(deriver));
        }
        let _ = writeln!(text, "Sig: {}", cache.sign(&self.fingerprint()));
        text
    }

    /// The store path's hash part, which Nix names its `.narinfo` request after.
    pub fn path_hash(&self) -> &str {
        nix_store::parse(&self.store_path).map_or("", |(hash, _)| hash)
    }
}

/// The base name of a store path, as Nix writes it in a `.narinfo`'s `References:` and
/// `Deriver:` lines (a fingerprint has full paths).
fn base_name(path: &str) -> &str {
    nix_store::base_name(path).unwrap_or(path)
}

/// A validated export with its NAR: the metadata, the NAR's bytes, and their SHA-256.
pub struct Entry {
    export: Export,
    nar: Vec<u8>,
    nar_sha256: [u8; 32],
}

impl Entry {
    /// Checks `export` and that `nar` has its size and hash; a mismatch is refused rather than
    /// signed.
    pub fn new(export: Export, nar: Vec<u8>) -> anyhow::Result<Self> {
        export.validate()?;
        ensure!(
            u64::try_from(nar.len()).is_ok_and(|len| len == export.nar_size),
            "the NAR of {} has size {}, not {}",
            export.store_path,
            nar.len(),
            export.nar_size
        );
        let nar_sha256: [u8; 32] = sha2::Sha256::digest(&nar).into();
        ensure!(
            nix_store::nix32(&nar_sha256) == export.nar_hash,
            "the NAR of {} does not hash to {}",
            export.store_path,
            export.nar_hash
        );
        Ok(Self {
            export,
            nar,
            nar_sha256,
        })
    }

    pub fn export(&self) -> &Export {
        &self.export
    }

    pub fn nar_sha256(&self) -> &[u8; 32] {
        &self.nar_sha256
    }
}

/// The Nix base32 hash of a NAR's bytes.
pub fn nar_hash(nar: &[u8]) -> String {
    nix_store::nix32(&sha2::Sha256::digest(nar))
}

/// Resolves `path` to its project, or `404`.
async fn project(state: &AppState, path: &str) -> ApiResult<Arc<Project>> {
    state.registry.get(&reads::project_path(path)?).await
}

fn no_nar(code: &'static str) -> ApiError {
    ApiError::not_found(code, "no such NAR in this cache")
}

/// `GET .../nix-cache/nix-cache-info`: the cache's identity.
pub async fn info(state: &AppState, path: &str) -> ApiResult<String> {
    project(state, path).await?;
    Ok(state.nix_cache.info())
}

/// `GET .../nix-cache/{path hash}.narinfo`: the signed metadata of the store path whose hash
/// part is `hash`, or `404`.
pub async fn narinfo(state: &AppState, path: &str, hash: &str) -> ApiResult<String> {
    if !nix_store::is_nix32(hash, HASH_LEN) {
        return Err(no_nar("narinfo_not_found"));
    }
    let project = project(state, path).await?;
    project
        .storage
        .read_narinfo(project.id, hash)
        .await?
        .map(|(narinfo, _)| narinfo)
        .ok_or_else(|| no_nar("narinfo_not_found"))
}

/// `GET .../nix-cache/nar/{hash}.nar`: the NAR bytes of `hash`, or `404`, as an
/// `application/x-nix-nar` response cached forever (a NAR hash names its content).
pub async fn nar_response(state: &AppState, path: &str, hash: &str) -> ApiResult<Response> {
    use treat::axum::http::HeaderValue;
    use treat::axum::http::header;
    use treat::axum::response::IntoResponse as _;

    if !nix_store::is_nix32(hash, SHA256_LEN) {
        return Err(no_nar("nar_not_found"));
    }
    let project = project(state, path).await?;
    let Some(bytes) = project.storage.read_nar(project.id, hash, None).await? else {
        return Err(no_nar("nar_not_found"));
    };
    let mut response = bytes.into_body().into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-nix-nar"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(IMMUTABLE_PRIVATE),
    );
    Ok(response)
}

/// Signs and stores one validated entry.
pub async fn publish(
    storage: &Storage,
    cache: &Cache,
    project: StorageProjectId,
    entry: &Entry,
) -> ApiResult<()> {
    let export = &entry.export;
    storage
        .put_nar(
            project,
            export.path_hash(),
            &export.nar_hash,
            &export.narinfo(cache),
            &entry.nar,
            now_millis(),
        )
        .await
}

/// Parses and fully validates a guest export tar: `manifest.json`, then a `nar/<hash>.nar`
/// member for each entry. Every NAR is re-hashed against the manifest; a manifest entry without
/// its NAR, or a NAR without its entry, is an error, so an incomplete export is rejected.
pub fn parse_bundle(tar_bytes: &[u8]) -> anyhow::Result<Vec<Entry>> {
    #[derive(serde::Deserialize)]
    struct Manifest {
        entries: Vec<Export>,
    }

    let mut archive = tar::Archive::new(tar_bytes);
    let mut manifest: Option<Manifest> = None;
    let mut nars: HashMap<String, Vec<u8>> = HashMap::new();
    for member in archive.entries()? {
        let mut member = member?;
        let path = member.path()?.into_owned();
        let path = path.to_str().context("a bundle member name is not UTF-8")?;
        ensure!(
            member.header().entry_type().is_file(),
            "the bundle holds a non-file member {path:?}"
        );
        if path == "manifest.json" {
            ensure!(
                member.size() <= MAX_MANIFEST_BYTES,
                "the bundle manifest exceeds its limit"
            );
            let mut bytes = Vec::new();
            member.read_to_end(&mut bytes)?;
            manifest = Some(serde_json::from_slice(&bytes).context("malformed bundle manifest")?);
            continue;
        }
        let Some(hash) = path
            .strip_prefix("nar/")
            .and_then(|name| name.strip_suffix(".nar"))
        else {
            bail!("unexpected bundle member {path:?}");
        };
        ensure!(
            nix_store::is_nix32(hash, SHA256_LEN),
            "a bundle NAR has an invalid name {path:?}"
        );
        ensure!(
            member.size() <= MAX_NAR_BYTES,
            "a bundle NAR exceeds the size limit"
        );
        let mut bytes = Vec::new();
        member.read_to_end(&mut bytes)?;
        nars.insert(hash.to_owned(), bytes);
    }
    let manifest = manifest.context("the bundle has no manifest.json")?;
    ensure!(
        manifest.entries.len() <= MAX_EXPORT_ENTRIES,
        "the bundle holds too many store paths"
    );
    let mut entries = Vec::with_capacity(manifest.entries.len());
    let mut seen = HashSet::new();
    for export in manifest.entries {
        ensure!(
            seen.insert(export.nar_hash.clone()),
            "the bundle lists a NAR twice: {}",
            export.nar_hash
        );
        let nar = nars
            .remove(&export.nar_hash)
            .with_context(|| format!("the bundle lacks the NAR of {}", export.store_path))?;
        entries.push(Entry::new(export, nar)?);
    }
    ensure!(
        nars.is_empty(),
        "the bundle holds {} NARs its manifest does not list",
        nars.len()
    );
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signature;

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
        let raw = BASE64
            .decode(sig.strip_prefix("shelter-cache:").unwrap())
            .unwrap();
        let signature = Signature::from_bytes(&raw.try_into().unwrap());
        let public = cache.key.verifying_key();
        assert!(
            public
                .verify_strict(fingerprint.as_bytes(), &signature)
                .is_ok()
        );
        assert!(
            public
                .verify_strict(b"another fingerprint", &signature)
                .is_err()
        );
        let narinfo = export.narinfo(&cache);
        assert!(
            narinfo.contains("URL: nar/0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73.nar")
        );
        assert!(narinfo.contains("References: 5yk9i4x442q0gi3xhjwlkmzq30m8dxmr-xgcc-16.2.0-libgcc b595iz5p53fs9lgf9204vrcmis10b2pp-libidn2-2.3.8"));
        assert!(narinfo.contains("Deriver: gg1090xrkfl4b84w4a8csyn75q3qas1p-glibc-2.44-57.drv"));
        assert!(narinfo.contains(&format!("Sig: {sig}")));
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
        let entries = parse_bundle(&bundle_tar(&manifest, &[(&hash, nar)])).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].export().nar_hash, hash);
        assert_eq!(entries[0].nar, nar);
        assert_eq!(entries[0].nar_sha256()[..], sha2::Sha256::digest(nar)[..]);

        assert!(parse_bundle(&bundle_tar(&manifest, &[(&hash, b"other")])).is_err());
        assert!(parse_bundle(&bundle_tar(&manifest, &[])).is_err());
        let empty = r#"{"entries":[]}"#;
        assert!(parse_bundle(&bundle_tar(empty, &[(&hash, nar)])).is_err());
    }
}
