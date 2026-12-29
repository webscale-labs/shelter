//! A project-scoped Nix binary cache: NAR bytes and signed `.narinfo` metadata, served to any
//! reader the project's REST API admits, so a clean Nix store can substitute a CI-built output
//! and its runtime closure instead of rebuilding it.
//!
//! The cache is separate from the build cache and the public cache of the CI runner
//! (`playpen-nix`): those feed a build and nobody signs them, this one publishes what a build
//! produced. The guest never holds the signing key; it only dumps NARs and metadata, and the host
//! validates every store path, hash, size, and reference of an export ([`Bundle`]) before it signs
//! and stores its first entry. An incomplete export therefore never appears as a cache hit: an
//! entry exists only once its NAR bytes are stored.
//!
//! Nix's substituter protocol is three reads, each under the project's REST path
//! `.../nix-cache`:
//!
//! | Request | Answer |
//! | --- | --- |
//! | `nix-cache-info` | the store directory, mass-query flag, and priority |
//! | `{hash}.narinfo` | the signed metadata of that NAR |
//! | `nar/{hash}.nar` | the NAR bytes |
//!
//! Each project has an ed25519 key of its own, which signs the metadata when it is served. So a
//! user of one project's cache trusts nobody but the people and runners of that project: a key for
//! the whole server would vouch for whatever any project's runner uploads.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read as _, Seek as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signer as _, SigningKey};
use sha2::Digest as _;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::api::IMMUTABLE_PRIVATE;
use crate::server::cache_storage::NewNar;
use crate::server::error::{ApiError, ApiResult};
use crate::server::key_file;
use crate::server::nix_store::{self, HASH_LEN, SHA256_LEN, STORE_DIR};
use crate::server::project::Project;
use crate::server::project_data::ProjectFiles;
use crate::server::proposals::rows::project_id;
use crate::server::reads;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::storage::{Storage, now_millis, stored_response};
use crate::server::typeid::ProjectId;

/// The priority the cache advertises to Nix (lower is preferred).
const PRIORITY: u8 = 40;

/// The largest number of store paths one export may publish, as in Playpen's `export-cache.py`.
const MAX_EXPORT_ENTRIES: usize = 4096;

/// The largest NAR the host stores (a single store path's dump).
const MAX_NAR_BYTES: u64 = 512 << 20;

const MAX_MANIFEST_BYTES: u64 = 16 << 20;

/// The binary caches' signing keys, one for each project.
pub struct Cache {
    data_dir: PathBuf,
    keys: parking_lot::Mutex<HashMap<ProjectId, Arc<CacheKey>>>,
}

impl Cache {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
            keys: Default::default(),
        }
    }

    /// The key of `project`, created when it is first asked for. The file, 32 random bytes in hex,
    /// goes with the project ([`ProjectFiles`]).
    pub async fn key(&self, project: &ProjectId) -> ApiResult<Arc<CacheKey>> {
        if let Some(key) = self.keys.lock().get(project) {
            return Ok(key.clone());
        }
        let dir = ProjectFiles::CacheKey.dir(&self.data_dir, project);
        let seed = tokio::task::spawn_blocking(move || {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .with_context(|| format!("failed to create {}", dir.display()))?;
            key_file::load_or_create(&dir.join("signing.key"))
        })
        .await
        .map_err(ApiError::internal)?
        .map_err(|error| ApiError::internal(format!("Nix binary cache key: {error:#}")))?
        .key;
        let key = Arc::new(CacheKey::new(project, seed));
        Ok(self
            .keys
            .lock()
            .entry(project.clone())
            .or_insert(key)
            .clone())
    }
}

/// The key that signs what one project's cache serves.
pub struct CacheKey {
    /// Nix looks a signature's key up by its name, so no two projects may have the same one. It is
    /// made of the ID, which a project keeps when it moves.
    name: String,
    key: SigningKey,
}

impl CacheKey {
    fn new(project: &ProjectId, seed: [u8; 32]) -> Self {
        let id = project.as_str();
        let id = id.rsplit_once('_').map_or(id, |(_, id)| id);
        Self {
            name: format!("shelter-cache-{id}"),
            key: SigningKey::from_bytes(&seed),
        }
    }

    /// The line that users of the cache add to `trusted-public-keys`:
    /// `shelter-cache-<project>:<base64 ed25519 public key>`.
    pub fn public_key(&self) -> String {
        let key = self.key.verifying_key();
        format!("{}:{}", self.name, BASE64.encode(key.to_bytes()))
    }

    fn sign(&self, fingerprint: &str) -> String {
        let signature = self.key.sign(fingerprint.as_bytes());
        format!("{}:{}", self.name, BASE64.encode(signature.to_bytes()))
    }

    /// The stored `.narinfo` `text` with this key's signature.
    fn signed(&self, text: &str) -> anyhow::Result<String> {
        let signature = self.sign(&Export::from_narinfo(text)?.fingerprint());
        Ok(format!("{text}Sig: {signature}\n"))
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

    /// Checks that a NAR of `size` bytes with the SHA-256 `sha256` is the one of this entry.
    fn validate_nar(&self, size: u64, sha256: &[u8; 32]) -> anyhow::Result<()> {
        ensure!(
            size == self.nar_size,
            "the NAR of {} has size {size}, not {}",
            self.store_path,
            self.nar_size
        );
        ensure!(
            nix_store::nix32(sha256) == self.nar_hash,
            "the NAR of {} does not hash to {}",
            self.store_path,
            self.nar_hash
        );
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

    /// The `.narinfo` text without a signature. The NAR is served at `nar/{nar_hash}.nar`,
    /// uncompressed.
    pub(crate) fn narinfo(&self) -> String {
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
        text
    }

    /// Reads the text of [`Self::narinfo`].
    pub(super) fn from_narinfo(text: &str) -> anyhow::Result<Self> {
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        };
        let required =
            |name: &str| field(name).with_context(|| format!("a stored narinfo has no {name}"));
        let nar_hash = required("NarHash")?;
        let export = Self {
            nar_hash: nar_hash
                .strip_prefix("sha256:")
                .unwrap_or(nar_hash)
                .to_owned(),
            store_path: required("StorePath")?.to_owned(),
            nar_size: required("NarSize")?.parse()?,
            references: field("References")
                .into_iter()
                .flat_map(str::split_whitespace)
                .map(|name| format!("{STORE_DIR}/{name}"))
                .collect(),
            deriver: field("Deriver").map(|name| format!("{STORE_DIR}/{name}")),
        };
        export.validate()?;
        Ok(export)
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

/// A validated export with its NAR.
pub struct Entry {
    export: Export,
    nar: Vec<u8>,
}

impl Entry {
    /// Checks `export` and that `nar` has its size and hash; a mismatch is refused rather than
    /// signed.
    pub fn new(export: Export, nar: Vec<u8>) -> anyhow::Result<Self> {
        export.validate()?;
        let nar_sha256 = sha2::Sha256::digest(&nar).into();
        export.validate_nar(nar.len() as u64, &nar_sha256)?;
        Ok(Self { export, nar })
    }

    pub fn export(&self) -> &Export {
        &self.export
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
    Ok(format!(
        "StoreDir: {STORE_DIR}\nWantMassQuery: 1\nPriority: {PRIORITY}\n"
    ))
}

/// `GET .../nix-cache/public-key`: the line for `trusted-public-keys`.
pub async fn public_key(state: &AppState, path: &str) -> ApiResult<String> {
    let project = project(state, path).await?;
    let key = state.nix_cache.key(&project_id(&project)).await?;
    Ok(key.public_key())
}

/// `GET .../nix-cache/{path hash}.narinfo`: the signed metadata of the store path whose hash
/// part is `hash`, or `404`.
pub async fn narinfo(state: &AppState, path: &str, hash: &str) -> ApiResult<String> {
    if !nix_store::is_nix32(hash, HASH_LEN) {
        return Err(no_nar("narinfo_not_found"));
    }
    let project = project(state, path).await?;
    let stored = project.storage.read_narinfo(project.id, hash).await?;
    let (narinfo, _) = stored.ok_or_else(|| no_nar("narinfo_not_found"))?;
    let key = state.nix_cache.key(&project_id(&project)).await?;
    key.signed(&narinfo)
        .map_err(|error| ApiError::internal(format!("narinfo of {hash}: {error:#}")))
}

/// `GET .../nix-cache/nar/{hash}.nar`: the NAR bytes of `hash`, or `404`, as an
/// `application/x-nix-nar` response cached forever (a NAR hash names its content).
pub async fn nar_response(state: &AppState, path: &str, hash: &str) -> ApiResult<Response> {
    use treat::axum::http::HeaderValue;
    use treat::axum::http::header;

    if !nix_store::is_nix32(hash, SHA256_LEN) {
        return Err(no_nar("nar_not_found"));
    }
    let project = project(state, path).await?;
    let Some(bytes) = project.storage.read_nar(project.id, hash, None).await? else {
        return Err(no_nar("nar_not_found"));
    };
    let mut response = stored_response(bytes);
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

/// What a cache holds for a store path.
pub struct Stored {
    pub export: Export,
    /// The hex SHA-256 of the NAR.
    pub nar_sha256: String,
}

/// Stores one validated entry, and gives what the cache holds for its path from then on: the first
/// NAR it got, which differs from this one if the path doesn't build the same twice.
pub async fn publish(
    storage: &Storage,
    project: StorageProjectId,
    entry: &Entry,
) -> ApiResult<Stored> {
    let export = &entry.export;
    let nar = NewNar {
        path_hash: export.path_hash(),
        nar_hash: &export.nar_hash,
        narinfo: &export.narinfo(),
        deriver: export.deriver.as_deref(),
        body: &entry.nar,
    };
    let (narinfo, nar_sha256) = storage.put_nar(project, nar, now_millis()).await?;
    let export = Export::from_narinfo(&narinfo).map_err(|error| {
        ApiError::internal(format!("narinfo of {}: {error:#}", export.store_path))
    })?;
    Ok(Stored { export, nar_sha256 })
}

/// A guest export on disk, all of it validated: the tar that the CI guest writes, with
/// a `manifest.json` and a `nar/<hash>.nar` member for each different NAR of its entries. Store paths with
/// the same contents, such as two builds of one library, share theirs.
///
/// Its methods block.
pub struct Bundle {
    file: File,
    /// The manifest's entries, and where the NAR of each one starts in the file.
    entries: Vec<(Export, u64)>,
}

/// A NAR of a [`Bundle`], as its bytes are.
struct BundledNar {
    offset: u64,
    size: u64,
    sha256: [u8; 32],
}

impl Bundle {
    /// Reads and validates the whole export, so that nothing of an incomplete one is published.
    /// Every NAR is hashed against the manifest; a manifest entry without its NAR, or a NAR
    /// without its entry, is an error. It holds no NAR in memory.
    pub fn open(mut file: File) -> anyhow::Result<Self> {
        #[derive(serde::Deserialize)]
        struct Manifest {
            entries: Vec<Export>,
        }

        file.rewind()?;
        let mut archive = tar::Archive::new(&file);
        let mut manifest: Option<Manifest> = None;
        let mut nars: HashMap<String, BundledNar> = HashMap::new();
        // Raw members: the archive reads a long-name or PAX member whole, whatever its size. The
        // guest's names and sizes need neither, so those are refused as non-files.
        for member in archive.entries()?.raw(true) {
            let mut member = member?;
            let path = member.path()?.into_owned();
            let path = path.to_str().context("a bundle member name is not UTF-8")?;
            ensure!(
                member.header().entry_type().is_file(),
                "the bundle holds a non-file member {path:?}"
            );
            if path == "manifest.json" {
                ensure!(manifest.is_none(), "the bundle has two manifests");
                ensure!(
                    member.size() <= MAX_MANIFEST_BYTES,
                    "the bundle manifest exceeds its limit"
                );
                let mut bytes = Vec::new();
                member.read_to_end(&mut bytes)?;
                manifest =
                    Some(serde_json::from_slice(&bytes).context("malformed bundle manifest")?);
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
            ensure!(
                nars.len() < MAX_EXPORT_ENTRIES,
                "the bundle holds too many NARs"
            );
            ensure!(
                !nars.contains_key(hash),
                "the bundle holds a NAR twice: {hash}"
            );
            let nar = BundledNar {
                offset: member.raw_file_position(),
                size: member.size(),
                sha256: sha256(&mut member)?,
            };
            nars.insert(hash.to_owned(), nar);
        }
        let manifest = manifest.context("the bundle has no manifest.json")?;
        ensure!(
            manifest.entries.len() <= MAX_EXPORT_ENTRIES,
            "the bundle holds too many store paths"
        );
        let mut entries = Vec::with_capacity(manifest.entries.len());
        let mut paths = HashSet::new();
        let mut listed = HashSet::new();
        for export in manifest.entries {
            export.validate()?;
            ensure!(
                paths.insert(export.path_hash().to_owned()),
                "the bundle lists {} twice",
                export.store_path
            );
            let nar = nars
                .get(&export.nar_hash)
                .with_context(|| format!("the bundle lacks the NAR of {}", export.store_path))?;
            export.validate_nar(nar.size, &nar.sha256)?;
            listed.insert(export.nar_hash.clone());
            entries.push((export, nar.offset));
        }
        ensure!(
            listed.len() == nars.len(),
            "the bundle holds {} NARs its manifest does not list",
            nars.len() - listed.len()
        );
        Ok(Self { file, entries })
    }

    /// The number of store paths it holds.
    pub fn count(&self) -> usize {
        self.entries.len()
    }

    /// The size of the NARs of all store paths together, also of those that share theirs.
    pub fn nar_bytes(&self) -> u64 {
        self.entries.iter().map(|(export, _)| export.nar_size).sum()
    }

    /// Fails if a store path refers to one that the export doesn't hold.
    pub fn check_references(&self) -> anyhow::Result<()> {
        let exports = || self.entries.iter().map(|(export, _)| export);
        let held: HashSet<&str> = exports().map(|export| &*export.store_path).collect();
        for reference in exports().flat_map(|export| &export.references) {
            ensure!(held.contains(&**reference), "the bundle lacks {reference}");
        }
        Ok(())
    }

    /// The NAR of `store_path`, if the export holds it.
    pub fn nar(&self, store_path: &str) -> std::io::Result<Option<impl std::io::Read>> {
        let mut entries = self.entries.iter();
        let Some((export, offset)) = entries.find(|(export, _)| export.store_path == store_path)
        else {
            return Ok(None);
        };
        let mut file = &self.file;
        file.seek(std::io::SeekFrom::Start(*offset))?;
        Ok(Some(std::io::BufReader::new(file.take(export.nar_size))))
    }

    /// The tar.
    pub fn into_file(self) -> File {
        self.file
    }

    /// Reads the entry `index` with its NAR, and validates it again.
    pub fn entry(&self, index: usize) -> anyhow::Result<Entry> {
        let (export, offset) = &self.entries[index];
        let mut nar = vec![0; usize::try_from(export.nar_size)?];
        self.file
            .read_exact_at(&mut nar, *offset)
            .with_context(|| format!("read the NAR of {}", export.store_path))?;
        Entry::new(export.clone(), nar)
    }

    /// Writes it all into the empty directory `dir` as a `file://` cache for Nix, without signatures. Nix
    /// can't make a missing part itself where it may only read.
    pub fn write_cache(&self, dir: &Path) -> anyhow::Result<()> {
        for part in ["nar", "log", "realisations"] {
            std::fs::create_dir(dir.join(part))?;
        }
        let info = format!("StoreDir: {STORE_DIR}\n");
        std::fs::write(dir.join("nix-cache-info"), info)?;
        let mut buffer = vec![0; 256 << 10];
        let mut written = HashSet::new();
        for (export, offset) in &self.entries {
            let narinfo = dir.join(export.path_hash()).with_extension("narinfo");
            std::fs::write(narinfo, export.narinfo())?;
            if !written.insert(&export.nar_hash) {
                continue;
            }
            let mut nar = File::create_new(dir.join(format!("nar/{}.nar", export.nar_hash)))?;
            let (mut offset, end) = (*offset, offset + export.nar_size);
            while offset < end {
                let size = buffer.len().min(usize::try_from(end - offset)?);
                self.file.read_exact_at(&mut buffer[..size], offset)?;
                nar.write_all(&buffer[..size])?;
                offset += size as u64;
            }
        }
        Ok(())
    }
}

fn sha256(reader: &mut impl std::io::Read) -> std::io::Result<[u8; 32]> {
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0; 256 << 10];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(hasher.finalize().into());
        }
        hasher.update(&buffer[..read]);
    }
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
        let project = ProjectId::new();
        let key = CacheKey::new(&project, [7u8; 32]);
        let sig = key.sign(&fingerprint);
        let (name, raw) = sig.split_once(':').unwrap();
        let raw = BASE64.decode(raw).unwrap();
        let signature = Signature::from_bytes(&raw.try_into().unwrap());
        let public = key.key.verifying_key();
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
        let narinfo = key.signed(&export.narinfo()).unwrap();
        assert!(
            narinfo.contains("URL: nar/0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73.nar")
        );
        assert!(narinfo.contains("References: 5yk9i4x442q0gi3xhjwlkmzq30m8dxmr-xgcc-16.2.0-libgcc b595iz5p53fs9lgf9204vrcmis10b2pp-libidn2-2.3.8"));
        assert!(narinfo.contains("Deriver: gg1090xrkfl4b84w4a8csyn75q3qas1p-glibc-2.44-57.drv"));
        assert!(narinfo.contains(&format!("Sig: {sig}")));
        assert!(key.public_key().starts_with(&format!("{name}:")));
        // Nix takes the first of two keys with the same name.
        assert_ne!(
            name,
            CacheKey::new(&ProjectId::new(), [7u8; 32]).name,
            "another project"
        );
    }

    const PATH_HASH: &str = "754mnxiiif3q5jm5qvczm0a0d50bp9z";

    /// The manifest of an export of `nars`, each at a store path of its own.
    fn manifest(nars: &[&[u8]]) -> String {
        let entries: Vec<_> = nars
            .iter()
            .enumerate()
            .map(|(index, nar)| {
                serde_json::json!({
                    "nar_hash": nar_hash(nar),
                    "store_path": format!("/nix/store/{PATH_HASH}{index}-demo"),
                    "nar_size": nar.len(),
                    "references": [],
                })
            })
            .collect();
        serde_json::json!({ "entries": entries }).to_string()
    }

    /// A tar of `members`, by their kind, name and content.
    fn tar_of(members: &[(tar::EntryType, &str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (kind, name, body) in members {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            if !kind.is_file() {
                header.set_link_name("manifest.json").unwrap();
            }
            tar.append_data(&mut header, name, *body).unwrap();
        }
        tar.into_inner().unwrap()
    }

    /// Builds a bundle tar the way the guest does: a manifest, then each NAR under its hash.
    fn bundle_tar(manifest: &str, nars: &[(&str, &[u8])]) -> Vec<u8> {
        let names: Vec<String> = nars.iter().map(|(hash, _)| nar_name(hash)).collect();
        let mut members = vec![(
            tar::EntryType::Regular,
            "manifest.json",
            manifest.as_bytes(),
        )];
        for (name, (_, nar)) in names.iter().zip(nars) {
            members.push((tar::EntryType::Regular, name, nar));
        }
        tar_of(&members)
    }

    fn nar_name(hash: &str) -> String {
        format!("nar/{hash}.nar")
    }

    /// Opens `tar` from a file whose position is at its end, as after writing it.
    fn open(tar: &[u8]) -> anyhow::Result<Bundle> {
        let mut file = tempfile::tempfile()?;
        std::io::Write::write_all(&mut file, tar)?;
        Bundle::open(file)
    }

    #[track_caller]
    fn refused(tar: &[u8], why: &str) {
        let error = open(tar).err().expect("the bundle was accepted");
        let error = format!("{error:#}");
        assert!(error.contains(why), "{error:?} does not say {why:?}");
    }

    #[test]
    fn a_complete_bundle_round_trips_and_a_broken_one_is_refused() {
        // Larger than a tar block and than the hashing buffer, and not a multiple of either.
        let nars: [&[u8]; 3] = [b"a NAR body", &[7; 300_001], &[1; 512]];
        let hashes = nars.map(nar_hash);
        let manifest_text = manifest(&nars);
        let members = [
            (&*hashes[0], nars[0]),
            (&*hashes[1], nars[1]),
            (&*hashes[2], nars[2]),
        ];
        let bundle = open(&bundle_tar(&manifest_text, &members)).unwrap();
        assert_eq!(bundle.count(), 3);
        // In any order, and more than once.
        for index in [2, 0, 1, 0] {
            let entry = bundle.entry(index).unwrap();
            assert_eq!(entry.export().nar_hash, hashes[index]);
            assert_eq!(entry.nar, nars[index]);
        }

        refused(&bundle_tar(&manifest_text, &members[..2]), "lacks the NAR");
        refused(
            &bundle_tar(&manifest(&nars[..2]), &members),
            "1 NARs its manifest does not list",
        );
        // A bad member refuses the good ones around it too.
        for bad in 0..3 {
            let mut members = members;
            members[bad].1 = b"other";
            refused(&bundle_tar(&manifest_text, &members), "has size 5");
            let mut same_size = nars[bad].to_vec();
            same_size[0] ^= 1;
            members[bad].1 = &same_size;
            refused(&bundle_tar(&manifest_text, &members), "does not hash to");
        }
        refused(&tar_of(&[]), "no manifest.json");
    }

    #[test]
    fn a_truncated_bundle_is_refused() {
        let nars: [&[u8]; 2] = [b"first", &[7; 2000]];
        let hashes = nars.map(nar_hash);
        let tar = bundle_tar(
            &manifest(&nars),
            &[(&hashes[0], nars[0]), (&hashes[1], nars[1])],
        );
        // Everything before the end marker, whose loss loses nothing.
        let end = tar.len() - 1024;
        for cut in (0..end).step_by(64).chain([end - 1]) {
            assert!(open(&tar[..cut]).is_err(), "accepted {cut} of {end} bytes");
        }
    }

    #[test]
    fn only_regular_files_with_the_expected_names_are_accepted() {
        use tar::EntryType;

        let nar: &[u8] = b"a NAR body";
        let manifest = manifest(&[nar]);
        let name = nar_name(&nar_hash(nar));
        let manifest = (EntryType::Regular, "manifest.json", manifest.as_bytes());
        for kind in [
            EntryType::Symlink,
            EntryType::Link,
            EntryType::Directory,
            EntryType::Fifo,
            EntryType::XHeader,
            EntryType::GNULongName,
        ] {
            refused(&tar_of(&[manifest, (kind, &name, b"")]), "non-file member");
        }
        refused(
            &tar_of(&[(EntryType::Symlink, "manifest.json", b"")]),
            "non-file member",
        );
        for name in ["nar/x.nar", "nar/", "other", "nar/sub/manifest.json"] {
            let tar = tar_of(&[manifest, (EntryType::Regular, name, nar)]);
            assert!(open(&tar).is_err(), "accepted {name}");
        }
    }

    #[test]
    fn store_paths_with_the_same_contents_share_a_nar() {
        let nars: [&[u8]; 3] = [b"a NAR body", b"another", b"a NAR body"];
        let hashes = nars.map(nar_hash);
        let members = [(&*hashes[0], nars[0]), (&*hashes[1], nars[1])];
        let bundle = open(&bundle_tar(&manifest(&nars), &members)).unwrap();
        assert_eq!(bundle.count(), 3);
        for (index, nar) in nars.into_iter().enumerate() {
            let entry = bundle.entry(index).unwrap();
            assert!(
                entry
                    .export()
                    .store_path
                    .ends_with(&format!("{index}-demo"))
            );
            assert_eq!(entry.nar, nar);
        }

        refused(
            &bundle_tar(&manifest(&nars), &[members[0], members[1], members[0]]),
            "holds a NAR twice",
        );
        let mut twice: serde_json::Value = serde_json::from_str(&manifest(&nars[..1])).unwrap();
        let entry = twice["entries"][0].clone();
        twice["entries"].as_array_mut().unwrap().push(entry);
        refused(
            &bundle_tar(&twice.to_string(), &members[..1]),
            "0-demo twice",
        );
    }
}
