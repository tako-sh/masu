use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use futures_util::stream::{self, StreamExt, TryStreamExt};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use reqwest::{Client, Method, Response, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio_util::io::ReaderStream;

use crate::builder::{BuiltImage, RemoteBase};
use crate::output::oci_manifest;
use crate::platform::Platform;
use crate::reference::ImageRef;
use crate::store::{
    BaseRecord, CacheKind, Layer, MEDIA_DOCKER_TAR, MEDIA_DOCKER_TAR_GZIP, MEDIA_TAR,
    MEDIA_TAR_GZIP, MEDIA_TAR_ZSTD, Store, sha256_hex, validate_digest,
};
use crate::{BuildError, Result};

const ACCEPT_MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json";
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 16 * 1024 * 1024;
const MAX_BLOB_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_CONCURRENT_DOWNLOADS: usize = 6;
const MAX_CONCURRENT_UPLOADS: usize = 4;

#[derive(Clone, Debug)]
pub struct BaseImage {
    pub reference: ImageRef,
    pub config: Value,
    pub layers: Vec<Layer>,
}

#[derive(Clone, Debug)]
struct Descriptor {
    media_type: String,
    digest: String,
    size: u64,
}

impl From<&Layer> for Descriptor {
    fn from(layer: &Layer) -> Self {
        Self {
            media_type: layer.media_type.clone(),
            digest: layer.digest.clone(),
            size: layer.size,
        }
    }
}

#[derive(Clone, Debug)]
struct Credentials {
    auths: HashMap<String, (String, String)>,
    cred_helpers: HashMap<String, String>,
    creds_store: Option<String>,
}

impl Credentials {
    fn load() -> Self {
        let mut auths = HashMap::new();
        let mut cred_helpers = HashMap::new();
        let mut creds_store = None;
        let path = std::env::var_os("DOCKER_CONFIG")
            .filter(|v| !v.is_empty())
            .map(|dir| std::path::PathBuf::from(dir).join("config.json"))
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| std::path::PathBuf::from(home).join(".docker/config.json"))
            });
        let Some(path) = path else {
            return Self {
                auths,
                cred_helpers,
                creds_store,
            };
        };
        let Ok(bytes) = fs::read(&path) else {
            return Self {
                auths,
                cred_helpers,
                creds_store,
            };
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return Self {
                auths,
                cred_helpers,
                creds_store,
            };
        };
        if let Some(entries) = value.get("auths").and_then(Value::as_object) {
            for (key, entry) in entries {
                let Some(auth) = entry.get("auth").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(auth) else {
                    continue;
                };
                let Ok(text) = String::from_utf8(decoded) else {
                    continue;
                };
                let Some((user, pass)) = text.split_once(':') else {
                    continue;
                };
                auths.insert(
                    normalize_auth_key(key),
                    (user.to_string(), pass.to_string()),
                );
            }
        }
        if let Some(helpers) = value.get("credHelpers").and_then(Value::as_object) {
            for (key, helper) in helpers {
                if let Some(helper) = helper.as_str() {
                    cred_helpers.insert(normalize_auth_key(key), helper.to_string());
                }
            }
        }
        creds_store = value
            .get("credsStore")
            .and_then(Value::as_str)
            .map(str::to_string);
        Self {
            auths,
            cred_helpers,
            creds_store,
        }
    }

    fn lookup(&self, registry: &str, endpoint: &str) -> Option<(String, String)> {
        let candidates = [
            registry.to_string(),
            endpoint.to_string(),
            format!("https://{registry}"),
            format!("https://{endpoint}"),
            if registry == "docker.io" || endpoint == "registry-1.docker.io" {
                "https://index.docker.io/v1/".to_string()
            } else {
                String::new()
            },
            if registry == "docker.io" {
                "index.docker.io".to_string()
            } else {
                String::new()
            },
        ];
        for raw in candidates.iter().filter(|c| !c.is_empty()) {
            let key = normalize_auth_key(raw);
            if let Some(creds) = self.auths.get(&key) {
                return Some(creds.clone());
            }
        }
        let helper = candidates
            .iter()
            .filter(|c| !c.is_empty())
            .find_map(|raw| self.cred_helpers.get(&normalize_auth_key(raw)))
            .cloned()
            .or_else(|| self.creds_store.clone())?;
        let server = if registry == "docker.io" {
            "https://index.docker.io/v1/"
        } else {
            registry
        };
        credential_helper(&helper, server)
    }
}

fn normalize_auth_key(key: &str) -> String {
    let trimmed = key.trim().trim_end_matches('/');
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    if without_scheme.ends_with("/v1") {
        without_scheme.trim_end_matches("/v1").to_string()
    } else {
        without_scheme.to_string()
    }
}

fn credential_helper(helper: &str, server: &str) -> Option<(String, String)> {
    let program = format!("docker-credential-{helper}");
    let mut child = Command::new(program)
        .arg("get")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(server.as_bytes());
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value: Value = serde_json::from_slice(&output.stdout).ok()?;
    let username = value.get("Username")?.as_str()?.to_string();
    let secret = value.get("Secret")?.as_str()?.to_string();
    Some((username, secret))
}

pub struct RegistryClient {
    client: Client,
    store: Store,
    credentials: Credentials,
    tokens: Mutex<HashMap<String, String>>,
    downloads: tokio::sync::Semaphore,
    blobs: Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
}

impl RegistryClient {
    pub fn new(store: Store) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(1800))
            .user_agent(concat!("roka-builder/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| BuildError::new(format!("initialize HTTP client: {e}")))?;
        Ok(Self {
            client,
            store,
            credentials: Credentials::load(),
            tokens: Mutex::new(HashMap::new()),
            downloads: tokio::sync::Semaphore::new(MAX_CONCURRENT_DOWNLOADS),
            blobs: Mutex::default(),
        })
    }

    /// Resolve a platform and verify the config. A push-only build can
    /// defer filesystem blobs until an instruction or an upload needs them.
    pub async fn pull(
        &self,
        reference: &ImageRef,
        platform: Platform,
        pull: bool,
        kind: CacheKind,
        defer_layers: bool,
    ) -> Result<BaseImage> {
        let canonical = reference.canonical_name();
        let cache_key = Store::json_cache_key(&serde_json::json!({
            "kind": "manifest-v0",
            "reference": canonical,
            "platform": platform.to_string(),
        }));
        let cached = if pull {
            None
        } else {
            self.store.read_base(&cache_key)
        };
        let manifest = cached.as_ref().and_then(|record| {
            self.store
                .read_blob_limited(&record.manifest_digest, MAX_MANIFEST_BYTES)
                .ok()
        });
        let (manifest_bytes, digest, save) = match (cached, manifest) {
            (Some(record), Some(bytes)) => (bytes, record.manifest_digest, kind > record.kind),
            _ => {
                let (bytes, digest, _) = self.fetch_manifest(reference, &platform).await?;
                (bytes, digest, true)
            }
        };
        let manifest: Value = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| BuildError::new(format!("invalid image manifest for {canonical}: {e}")))?;
        let config_desc = parse_descriptor(
            manifest.get("config").ok_or_else(|| {
                BuildError::new(format!("manifest for {canonical} has no config"))
            })?,
            &format!("config of {canonical}"),
        )?;
        if config_desc.size > MAX_CONFIG_BYTES {
            return Err(BuildError::new(format!(
                "config for {canonical} exceeds the size limit"
            )));
        }
        let layer_values = manifest
            .get("layers")
            .and_then(Value::as_array)
            .ok_or_else(|| BuildError::new(format!("manifest for {canonical} has no layers")))?;
        let mut layer_descs = Vec::with_capacity(layer_values.len());
        for value in layer_values {
            let desc = parse_descriptor(value, &format!("layer of {canonical}"))?;
            if desc.size > MAX_BLOB_BYTES {
                return Err(BuildError::new(format!(
                    "blob {} exceeds the maximum supported size",
                    desc.digest
                )));
            }
            if desc.media_type.contains("nondistributable") || desc.media_type.contains("foreign") {
                return Err(BuildError::new(format!(
                    "unsupported non-distributable base layer in {}",
                    reference.canonical_name()
                )));
            }
            layer_descs.push(desc);
        }
        // Keep all descriptors in the cache record. A later local build
        // still checks every blob and fills in any missing layers.
        let mut work = vec![config_desc.clone()];
        work.extend(layer_descs.iter().cloned());
        self.ensure_blobs(reference, if defer_layers { &work[..1] } else { &work })
            .await?;

        // Size is enough for scheduling downloads, but a cached config may
        // have changed without changing length. Repair it once on a bad read.
        let read_config = || {
            self.store
                .read_blob_limited(&config_desc.digest, MAX_CONFIG_BYTES)
        };
        let config_bytes = match read_config() {
            Ok(bytes) => bytes,
            Err(_) => {
                self.download_blob(reference, &config_desc).await?;
                read_config()?
            }
        };
        if config_bytes.len() as u64 != config_desc.size {
            return Err(BuildError::new(format!(
                "config blob size mismatch for {canonical}"
            )));
        }
        let config: Value = serde_json::from_slice(&config_bytes)
            .map_err(|e| BuildError::new(format!("invalid image config for {canonical}: {e}")))?;
        let os = config.get("os").and_then(Value::as_str).unwrap_or_default();
        let arch = config
            .get("architecture")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let variant = config.get("variant").and_then(Value::as_str);
        if !platform.matches_manifest(os, arch, variant) {
            return Err(BuildError::new(format!(
                "base image {canonical} is {os}/{arch}, expected {platform}"
            )));
        }
        let diff_ids = config
            .get("rootfs")
            .and_then(|r| r.get("diff_ids"))
            .and_then(Value::as_array)
            .ok_or_else(|| {
                BuildError::new(format!(
                    "image config for {canonical} has no rootfs.diff_ids"
                ))
            })?;
        if diff_ids.len() != layer_descs.len() {
            return Err(BuildError::new(format!(
                "base image {canonical} has {} layers but {} diff IDs",
                layer_descs.len(),
                diff_ids.len()
            )));
        }
        let mut layers = Vec::with_capacity(layer_descs.len());
        for (index, (desc, diff_id)) in layer_descs.iter().zip(diff_ids).enumerate() {
            let diff_id = diff_id.as_str().ok_or_else(|| {
                BuildError::new(format!("invalid diff ID {index} for {canonical}"))
            })?;
            validate_digest(diff_id)?;
            let media_type = normalize_layer_media_type(&desc.media_type)
                .ok_or_else(|| {
                    BuildError::new(format!(
                        "unsupported layer media type '{}' in {canonical}",
                        desc.media_type
                    ))
                })?
                .to_string();
            layers.push(Layer {
                diff_id: diff_id.to_string(),
                digest: desc.digest.clone(),
                size: desc.size,
                media_type,
            });
        }
        if save {
            self.store.write_base(
                &cache_key,
                &BaseRecord {
                    kind,
                    manifest_digest: digest,
                    blobs: work.into_iter().map(|desc| desc.digest).collect(),
                },
            )?;
        }
        Ok(BaseImage {
            reference: reference.clone(),
            config,
            layers,
        })
    }

    async fn fetch_manifest(
        &self,
        reference: &ImageRef,
        platform: &Platform,
    ) -> Result<(Vec<u8>, String, String)> {
        let scope = format!("repository:{}:pull", reference.repository);
        let url = format!(
            "{}/v2/{}/manifests/{}",
            registry_origin(reference.api_endpoint()),
            reference.repository,
            reference.reference()
        );
        let (bytes, content_type) = self
            .fetch_manifest_bytes(reference, &url, ACCEPT_MANIFESTS, &scope)
            .await?;
        let digest = format!("sha256:{}", sha256_hex(&bytes));
        if let Some(expected) = &reference.digest
            && expected != &digest
        {
            return Err(BuildError::new(format!(
                "manifest digest mismatch for {}: expected {expected}, got {digest}",
                reference.canonical_name()
            )));
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
            BuildError::new(format!(
                "invalid manifest from {}: {e}",
                reference.canonical_name()
            ))
        })?;
        if value.get("manifests").is_some() {
            let entries = value
                .get("manifests")
                .and_then(Value::as_array)
                .ok_or_else(|| BuildError::new("invalid image index"))?;
            let mut selected: Option<Descriptor> = None;
            for entry in entries {
                let Some(platform_obj) = entry.get("platform") else {
                    continue;
                };
                let os = platform_obj
                    .get("os")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let arch = platform_obj
                    .get("architecture")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let variant = platform_obj.get("variant").and_then(Value::as_str);
                if platform.matches_manifest(os, arch, variant) {
                    selected = Some(parse_descriptor(entry, "platform manifest")?);
                    break;
                }
            }
            let selected = selected.ok_or_else(|| {
                BuildError::new(format!(
                    "{} has no manifest for platform {platform}",
                    reference.canonical_name()
                ))
            })?;
            if !selected.media_type.contains("manifest") {
                return Err(BuildError::new(format!(
                    "selected platform descriptor for {} is not a manifest",
                    reference.canonical_name()
                )));
            }
            let child_url = format!(
                "{}/v2/{}/manifests/{}",
                registry_origin(reference.api_endpoint()),
                reference.repository,
                selected.digest
            );
            let accept = "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
            let (child_bytes, child_type) = self
                .fetch_manifest_bytes(reference, &child_url, accept, &scope)
                .await?;
            let actual = format!("sha256:{}", sha256_hex(&child_bytes));
            if actual != selected.digest || child_bytes.len() as u64 != selected.size {
                return Err(BuildError::new(format!(
                    "selected manifest digest or size mismatch for {}",
                    reference.canonical_name()
                )));
            }
            let child: Value = serde_json::from_slice(&child_bytes).map_err(|e| {
                BuildError::new(format!(
                    "invalid platform manifest for {}: {e}",
                    reference.canonical_name()
                ))
            })?;
            validate_manifest(&child, reference)?;
            let media_type = manifest_media_type(&child, &child_type, &selected.media_type);
            self.store.put_blob_bytes(&child_bytes)?;
            Ok((child_bytes, actual, media_type))
        } else {
            validate_manifest(&value, reference)?;
            let media_type = manifest_media_type(
                &value,
                &content_type,
                "application/vnd.oci.image.manifest.v1+json",
            );
            self.store.put_blob_bytes(&bytes)?;
            Ok((bytes, digest, media_type))
        }
    }

    async fn fetch_manifest_bytes(
        &self,
        reference: &ImageRef,
        url: &str,
        accept: &str,
        scope: &str,
    ) -> Result<(Vec<u8>, String)> {
        let response = self.get_auth(reference, url, Some(accept), scope).await?;
        let status = response.status();
        let content_type = header_string(&response, CONTENT_TYPE).unwrap_or_default();
        if status != StatusCode::OK {
            return Err(BuildError::new(format!(
                "registry manifest request for {} failed with HTTP {status}",
                reference.canonical_name()
            )));
        }
        let bytes = bounded_body(response, MAX_MANIFEST_BYTES).await?;
        Ok((bytes, content_type))
    }

    pub(crate) async fn ensure_layers(&self, reference: &ImageRef, layers: &[Layer]) -> Result<()> {
        let descriptors: Vec<_> = layers.iter().map(Descriptor::from).collect();
        self.ensure_blobs(reference, &descriptors).await
    }

    async fn ensure_blobs(&self, reference: &ImageRef, descriptors: &[Descriptor]) -> Result<()> {
        let mut missing = Vec::new();
        for descriptor in descriptors {
            if descriptor.size > MAX_BLOB_BYTES {
                return Err(BuildError::new(format!(
                    "blob {} exceeds the maximum supported size",
                    descriptor.digest
                )));
            }
            self.store.pin_blob(&descriptor.digest)?;
            let path = self.store.blob_path(&descriptor.digest);
            let present = fs::metadata(&path)
                .is_ok_and(|meta| meta.is_file() && meta.len() == descriptor.size);
            if !present {
                missing.push(descriptor.clone());
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        // Largest blobs first, matching bpack's cold-pull strategy. The
        // stream driver bounds concurrency without spawning detached tasks.
        missing.sort_by_key(|desc| std::cmp::Reverse(desc.size));
        stream::iter(
            missing
                .into_iter()
                .map(|desc| async move { self.fetch_blob(reference, &desc).await }),
        )
        .buffer_unordered(MAX_CONCURRENT_DOWNLOADS)
        .try_collect::<Vec<_>>()
        .await?;
        Ok(())
    }

    async fn fetch_blob(&self, reference: &ImageRef, descriptor: &Descriptor) -> Result<()> {
        // Multiple base images can share a layer. Let the first fetch finish
        // before checking again, without occupying another download slot.
        let gate = self
            .blobs
            .lock()
            .unwrap()
            .entry(descriptor.digest.clone())
            .or_default()
            .clone();
        let _blob = gate.lock().await;
        if fs::metadata(self.store.blob_path(&descriptor.digest))
            .is_ok_and(|m| m.is_file() && m.len() == descriptor.size)
        {
            return Ok(());
        }
        self.download_blob(reference, descriptor).await
    }

    // A remote layer may never have been unpacked. Check existing bytes
    // before sending them to another repository. A cache miss is hashed
    // once as it arrives and atomically replaces any damaged file.
    async fn prepare_upload_layer(&self, source: &ImageRef, layer: &Layer) -> Result<()> {
        self.store.pin_blob(&layer.digest)?;
        let path = self.store.blob_path(&layer.digest);
        if self.store.blob_exists(layer) {
            let cached = layer.clone();
            let file = path.clone();
            if tokio::task::spawn_blocking(move || cached.matches_file(&file))
                .await
                .map_err(|e| BuildError::new(format!("verify upload layer: {e}")))?
            {
                return Ok(());
            }
        }
        self.download_blob(source, &Descriptor::from(layer)).await
    }

    async fn download_blob(&self, reference: &ImageRef, descriptor: &Descriptor) -> Result<()> {
        let _slot = self
            .downloads
            .acquire()
            .await
            .expect("private download semaphore");
        let scope = format!("repository:{}:pull", reference.repository);
        let url = format!(
            "{}/v2/{}/blobs/{}",
            registry_origin(reference.api_endpoint()),
            reference.repository,
            descriptor.digest
        );
        let response = self.get_auth(reference, &url, None, &scope).await?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(BuildError::new(format!(
                "registry blob request for {} failed with HTTP {status}",
                descriptor.digest
            )));
        }
        if let Some(len) = response.content_length()
            && len != descriptor.size
        {
            return Err(BuildError::new(format!(
                "blob {} reported length {len}, expected {}",
                descriptor.digest, descriptor.size
            )));
        }
        let temp = NamedTempFile::new_in(self.store.blobs_dir())?;
        let path = temp.path().to_path_buf();
        let mut file = fs::File::create(&path)?;
        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        use std::io::Write as _;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                BuildError::new(format!("download blob {}: {e}", descriptor.digest))
            })?;
            written = written.saturating_add(chunk.len() as u64);
            if written > descriptor.size {
                return Err(BuildError::new(format!(
                    "blob {} exceeded its declared size",
                    descriptor.digest
                )));
            }
            hasher.update(&chunk);
            file.write_all(&chunk)?;
        }
        file.flush()?;
        file.sync_data()?;
        drop(file);
        if written != descriptor.size {
            return Err(BuildError::new(format!(
                "blob {} ended at {written} bytes, expected {}",
                descriptor.digest, descriptor.size
            )));
        }
        let actual = format!("sha256:{}", hex::encode(hasher.finalize()));
        if actual != descriptor.digest {
            return Err(BuildError::new(format!(
                "blob {} failed checksum verification",
                descriptor.digest
            )));
        }
        self.store
            .install_blob_file(temp, &descriptor.digest, descriptor.size)
    }

    async fn get_auth(
        &self,
        reference: &ImageRef,
        url: &str,
        accept: Option<&str>,
        scope: &str,
    ) -> Result<Response> {
        let token_key = format!("{}|{}", reference.api_endpoint(), scope);
        let cached = self.tokens.lock().unwrap().get(&token_key).cloned();
        if let Some(token) = cached {
            let mut request = self
                .client
                .get(url)
                .header(AUTHORIZATION, format!("Bearer {token}"));
            if let Some(accept) = accept {
                request = request.header(ACCEPT, accept);
            }
            let response = request
                .send()
                .await
                .map_err(|e| BuildError::new(format!("registry request failed: {e}")))?;
            if response.status() != StatusCode::UNAUTHORIZED {
                return Ok(response);
            }
        }
        let mut request = self.client.get(url);
        if let Some(accept) = accept {
            request = request.header(ACCEPT, accept);
        }
        let response = request
            .send()
            .await
            .map_err(|e| BuildError::new(format!("registry request failed: {e}")))?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let challenge = response
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let lower = challenge.to_ascii_lowercase();
        if lower.starts_with("bearer ") {
            let params = parse_challenge(&challenge);
            let realm = params
                .get("realm")
                .ok_or_else(|| BuildError::new("registry did not provide a bearer realm"))?;
            let service = params.get("service").cloned().unwrap_or_default();
            let challenge_scope = params
                .get("scope")
                .cloned()
                .unwrap_or_else(|| scope.to_string());
            let token = self
                .fetch_token(reference, realm, &service, &challenge_scope)
                .await?;
            self.tokens.lock().unwrap().insert(token_key, token.clone());
            let mut retry = self
                .client
                .get(url)
                .header(AUTHORIZATION, format!("Bearer {token}"));
            if let Some(accept) = accept {
                retry = retry.header(ACCEPT, accept);
            }
            return retry
                .send()
                .await
                .map_err(|e| BuildError::new(format!("registry request failed: {e}")));
        }
        if lower.starts_with("basic")
            && let Some((user, pass)) = self
                .credentials
                .lookup(&reference.registry, reference.api_endpoint())
        {
            let mut retry = self.client.get(url).basic_auth(user, Some(pass));
            if let Some(accept) = accept {
                retry = retry.header(ACCEPT, accept);
            }
            return retry
                .send()
                .await
                .map_err(|e| BuildError::new(format!("registry request failed: {e}")));
        }
        Err(BuildError::new(format!(
            "registry authentication required for {}",
            reference.canonical_name()
        )))
    }

    async fn fetch_token(
        &self,
        reference: &ImageRef,
        realm: &str,
        service: &str,
        scope: &str,
    ) -> Result<String> {
        if !realm.starts_with("https://") {
            return Err(BuildError::new("registry token endpoint must use HTTPS"));
        }
        let mut url = reqwest::Url::parse(realm)
            .map_err(|_| BuildError::new("invalid registry token realm"))?;
        url.query_pairs_mut().append_pair("service", service);
        for item in scope.split_ascii_whitespace() {
            url.query_pairs_mut().append_pair("scope", item);
        }
        let mut request = self.client.get(url);
        if let Some((user, pass)) = self
            .credentials
            .lookup(&reference.registry, reference.api_endpoint())
        {
            request = request.basic_auth(user, Some(pass));
        }
        let response = request
            .send()
            .await
            .map_err(|e| BuildError::new(format!("registry token request failed: {e}")))?;
        if response.status() != StatusCode::OK {
            return Err(BuildError::new(format!(
                "registry authorization failed with HTTP {}",
                response.status()
            )));
        }
        let bytes = bounded_body(response, 1024 * 1024).await?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|e| BuildError::new(format!("invalid registry token response: {e}")))?;
        if let Some(token) = value.get("token").and_then(Value::as_str) {
            return Ok(token.to_string());
        }
        if let Some(token) = value.get("access_token").and_then(Value::as_str) {
            return Ok(token.to_string());
        }
        Err(BuildError::new("registry token response has no token"))
    }
}

fn parse_descriptor(value: &Value, label: &str) -> Result<Descriptor> {
    let media_type = value
        .get("mediaType")
        .and_then(Value::as_str)
        .ok_or_else(|| BuildError::new(format!("{label} has no mediaType")))?
        .to_string();
    let digest = value
        .get("digest")
        .and_then(Value::as_str)
        .ok_or_else(|| BuildError::new(format!("{label} has no digest")))?
        .to_string();
    validate_digest(&digest)?;
    let size = value
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(|| BuildError::new(format!("{label} has no size")))?;
    Ok(Descriptor {
        media_type,
        digest,
        size,
    })
}

fn validate_manifest(value: &Value, reference: &ImageRef) -> Result<()> {
    if value.get("schemaVersion").and_then(Value::as_u64) != Some(2) {
        return Err(BuildError::new(format!(
            "unsupported manifest schema for {}",
            reference.canonical_name()
        )));
    }
    if let Some(media_type) = value.get("mediaType").and_then(Value::as_str)
        && media_type != "application/vnd.oci.image.manifest.v1+json"
        && media_type != "application/vnd.docker.distribution.manifest.v2+json"
    {
        return Err(BuildError::new(format!(
            "unsupported manifest media type '{media_type}' for {}",
            reference.canonical_name()
        )));
    }
    Ok(())
}

fn manifest_media_type(manifest: &Value, response_type: &str, fallback: &str) -> String {
    manifest
        .get("mediaType")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            let response_type = response_type.split(';').next().unwrap_or_default().trim();
            if response_type.starts_with("application/vnd.") {
                response_type.to_string()
            } else {
                fallback.to_string()
            }
        })
}

fn normalize_layer_media_type(media_type: &str) -> Option<&'static str> {
    match media_type {
        MEDIA_TAR => Some(MEDIA_TAR),
        MEDIA_TAR_GZIP | MEDIA_DOCKER_TAR_GZIP => Some(MEDIA_DOCKER_TAR_GZIP),
        MEDIA_TAR_ZSTD => Some(MEDIA_TAR_ZSTD),
        MEDIA_DOCKER_TAR => Some(MEDIA_DOCKER_TAR),
        _ if media_type == "application/vnd.docker.image.rootfs.diff.tar.gzip" => {
            Some(MEDIA_DOCKER_TAR_GZIP)
        }
        _ => None,
    }
}

fn header_string(response: &Response, name: reqwest::header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

async fn bounded_body(response: Response, limit: u64) -> Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| BuildError::new(format!("read registry response: {e}")))?;
        if bytes.len() as u64 + chunk.len() as u64 > limit {
            return Err(BuildError::new("registry response exceeded size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parse_challenge(header: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let rest = header
        .split_once(' ')
        .map(|(_, rest)| rest)
        .unwrap_or(header);
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' && bytes[i] != b' ' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = rest[key_start..i].trim().to_ascii_lowercase();
        i += 1;
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let value_start = i;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    break;
                }
                i += 1;
            }
            let value = rest[value_start..i.min(rest.len())].replace("\\\"", "\"");
            map.insert(key, value);
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let value_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            map.insert(key, rest[value_start..i].trim().to_string());
        }
    }
    map
}

fn registry_origin(endpoint: &str) -> String {
    let host = if let Some(rest) = endpoint.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        endpoint.split(':').next().unwrap_or(endpoint)
    };
    if matches!(host, "localhost" | "127.0.0.1" | "::1") {
        format!("http://{endpoint}")
    } else {
        format!("https://{endpoint}")
    }
}

fn check_reported_digest(response: &Response, expected: &str) -> Result<()> {
    if let Some(reported) = response.headers().get("docker-content-digest")
        && reported.as_bytes() != expected.as_bytes()
    {
        return Err(BuildError::new(format!(
            "registry returned an unexpected digest for {expected}"
        )));
    }
    Ok(())
}

enum PushBody {
    Empty,
    Bytes(Vec<u8>),
    File(PathBuf, u64),
}

impl PushBody {
    async fn apply(&self, request: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder> {
        Ok(match self {
            Self::Empty => request,
            Self::Bytes(bytes) => request
                .header(reqwest::header::CONTENT_LENGTH, bytes.len())
                .body(bytes.clone()),
            Self::File(path, size) => {
                let file = tokio::fs::File::open(path).await.map_err(|e| {
                    BuildError::new(format!("open registry upload {}: {e}", path.display()))
                })?;
                let meta = file.metadata().await?;
                if !meta.is_file() || meta.len() != *size {
                    return Err(BuildError::new(format!(
                        "upload blob {} has the wrong size",
                        path.display()
                    )));
                }
                let stream = ReaderStream::new(file);
                request
                    .header(reqwest::header::CONTENT_LENGTH, *size)
                    .body(reqwest::Body::wrap_stream(stream))
            }
        })
    }
}

pub(crate) fn validate_destination(reference: &ImageRef) -> Result<()> {
    if reference.digest.is_some() || reference.tag.is_none() {
        return Err(BuildError::new(
            "registry push requires a tagged repository",
        ));
    }
    Ok(())
}

pub async fn push_images(images: &[BuiltImage], reference: &ImageRef) -> Result<String> {
    if images.is_empty() {
        return Err(BuildError::new("no image to push"));
    }
    for image in images {
        if image.store.root() != images[0].store.root() {
            return Err(BuildError::new(
                "pushed images must share one builder store",
            ));
        }
    }
    validate_destination(reference)?;
    let client = RegistryClient::new(images[0].store.clone())?;
    client
        .push_images(
            reference,
            images.iter().map(|image| (image, None)).collect(),
        )
        .await
}

impl RemoteBase {
    fn can_mount_into(&self, destination: &ImageRef) -> bool {
        self.reference.api_endpoint() == destination.api_endpoint()
            && self.reference.repository != destination.repository
    }
}

impl RegistryClient {
    pub(crate) async fn push_images<'a>(
        &self,
        reference: &ImageRef,
        images: Vec<(&'a BuiltImage, Option<&'a RemoteBase>)>,
    ) -> Result<String> {
        let scope = format!("repository:{}:pull,push", reference.repository);
        struct PendingManifest {
            descriptor: Value,
            bytes: Vec<u8>,
        }
        // A locally generated layer can also be a later platform's base.
        // Resolve its transfer policy before deduplicating the uploads.
        let mut sources = HashMap::new();
        for &(image, base) in &images {
            let Some(base) = base else { continue };
            let mountable = base.can_mount_into(reference);
            for layer in image.layers.iter().take(base.layer_count) {
                if mountable {
                    sources.insert(&layer.digest, base);
                } else {
                    sources.entry(&layer.digest).or_insert(base);
                }
            }
        }
        let mut pending = Vec::new();
        let mut pushed = HashSet::new();
        for (image, _) in images {
            // Keep only the in-flight uploads alive, even for a long chain.
            // A config needs no data from the layer uploads.
            let mut uploads = stream::FuturesUnordered::new();
            uploads.push(self.upload_blob(
                reference,
                &image.config_id,
                PushBody::Bytes(image.config_bytes.clone()),
                &scope,
                None,
            ));
            for layer in &image.layers {
                if !pushed.insert(&layer.digest) {
                    continue;
                }
                if uploads.len() == MAX_CONCURRENT_UPLOADS {
                    uploads.try_next().await?;
                }
                let source = sources.get(&layer.digest).map(|&base| (base, layer));
                let body = PushBody::File(image.store.blob_path(&layer.digest), layer.size);
                uploads.push(self.upload_blob(reference, &layer.digest, body, &scope, source));
            }
            while uploads.try_next().await?.is_some() {}
            let (hex, bytes) = oci_manifest(image)?;
            let digest = format!("sha256:{hex}");
            let mut platform = json!({
                "architecture": image.platform.arch,
                "os": "linux",
            });
            if let Some(variant) = &image.platform.variant {
                platform["variant"] = json!(variant);
            }
            pending.push(PendingManifest {
                descriptor: json!({
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": digest,
                    "size": bytes.len(),
                    "platform": platform,
                }),
                bytes,
            });
        }
        let tag = reference.tag.as_deref().unwrap_or("latest");
        if pending.len() == 1 {
            let item = pending.pop().expect("one image");
            let digest = item.descriptor["digest"]
                .as_str()
                .expect("digest")
                .to_string();
            self.push_manifest(
                reference,
                tag,
                &item.bytes,
                "application/vnd.oci.image.manifest.v1+json",
                &scope,
            )
            .await?;
            return Ok(digest);
        }
        let mut manifests = Vec::with_capacity(pending.len());
        for item in pending {
            let digest = item.descriptor["digest"]
                .as_str()
                .ok_or_else(|| BuildError::new("internal manifest digest error"))?
                .to_string();
            self.push_manifest(
                reference,
                &digest,
                &item.bytes,
                "application/vnd.oci.image.manifest.v1+json",
                &scope,
            )
            .await?;
            manifests.push(item.descriptor);
        }
        let index = json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": manifests,
        });
        let index_bytes = serde_json::to_vec(&index).map_err(|e| BuildError::new(e.to_string()))?;
        let digest = format!("sha256:{}", sha256_hex(&index_bytes));
        self.push_manifest(
            reference,
            tag,
            &index_bytes,
            "application/vnd.oci.image.index.v1+json",
            &scope,
        )
        .await?;
        Ok(digest)
    }

    async fn start_upload(
        &self,
        reference: &ImageRef,
        url: &reqwest::Url,
        digest: &str,
        scope: &str,
        base: Option<&RemoteBase>,
    ) -> Result<Response> {
        if let Some(base) = base.filter(|b| b.can_mount_into(reference)) {
            let source = &base.reference;
            let mut mount = url.clone();
            mount
                .query_pairs_mut()
                .append_pair("mount", digest)
                .append_pair("from", &source.repository);
            let scopes = format!("{scope} repository:{}:pull", source.repository);
            let response = self
                .push_request(
                    reference,
                    Method::POST,
                    mount.as_str(),
                    &[],
                    &PushBody::Empty,
                    &scopes,
                )
                .await?;
            if base.remote_only && response.status() != StatusCode::CREATED {
                return Err(BuildError::new(format!(
                    "--remote-only could not mount base layer {digest} from {source} into {reference} (HTTP {})",
                    response.status()
                )));
            }
            // Distribution returns 201 for a mount or 202 with a ready
            // upload session. Some implementations reject mount parameters.
            if !matches!(
                response.status(),
                StatusCode::BAD_REQUEST
                    | StatusCode::FORBIDDEN
                    | StatusCode::NOT_FOUND
                    | StatusCode::METHOD_NOT_ALLOWED
                    | StatusCode::NOT_IMPLEMENTED
            ) {
                return Ok(response);
            }
        } else if let Some(base) = base.filter(|b| b.remote_only) {
            return Err(BuildError::new(format!(
                "--remote-only requires base layer {digest} in {reference}, and a mount from {} is unavailable",
                base.reference
            )));
        }
        self.push_request(
            reference,
            Method::POST,
            url.as_str(),
            &[],
            &PushBody::Empty,
            scope,
        )
        .await
    }

    async fn upload_blob(
        &self,
        reference: &ImageRef,
        digest: &str,
        body: PushBody,
        scope: &str,
        source: Option<(&RemoteBase, &Layer)>,
    ) -> Result<()> {
        let origin = registry_origin(reference.api_endpoint());
        let check_url = format!("{origin}/v2/{}/blobs/{digest}", reference.repository);
        let response = self
            .push_request(
                reference,
                Method::HEAD,
                &check_url,
                &[],
                &PushBody::Empty,
                scope,
            )
            .await?;
        if response.status().is_success() {
            return check_reported_digest(&response, digest);
        }
        if response.status() != StatusCode::NOT_FOUND {
            return Err(BuildError::new(format!(
                "registry blob check for {digest} failed with HTTP {}",
                response.status()
            )));
        }
        let upload_url = reqwest::Url::parse(&format!(
            "{origin}/v2/{}/blobs/uploads/",
            reference.repository
        ))
        .map_err(|_| BuildError::new("invalid registry upload URL"))?;
        let response = self
            .start_upload(
                reference,
                &upload_url,
                digest,
                scope,
                source.map(|(base, _)| base),
            )
            .await?;
        let status = response.status();
        if status != StatusCode::ACCEPTED && status != StatusCode::CREATED {
            return Err(BuildError::new(format!(
                "start registry upload for {digest} failed with HTTP {status}"
            )));
        }
        if status == StatusCode::CREATED {
            return check_reported_digest(&response, digest);
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| BuildError::new("registry upload did not return a location"))?;
        let mut target = upload_url
            .join(location)
            .map_err(|_| BuildError::new("invalid registry upload location"))?;
        target.query_pairs_mut().append_pair("digest", digest);
        if let Some((base, layer)) = source {
            self.prepare_upload_layer(&base.reference, layer).await?;
        }
        let response = if target.origin() == upload_url.origin() {
            self.push_request(
                reference,
                Method::PUT,
                target.as_str(),
                &[("Content-Type", "application/octet-stream")],
                &body,
                scope,
            )
            .await?
        } else {
            // A signed storage URL gets the body but no registry credentials.
            if target.scheme() != "https" {
                return Err(BuildError::new(
                    "external registry upload location must use HTTPS",
                ));
            }
            let put = self
                .client
                .put(target)
                .header(CONTENT_TYPE, "application/octet-stream");
            body.apply(put).await?.send().await.map_err(|e| {
                BuildError::new(format!(
                    "registry storage upload failed: {}",
                    e.without_url()
                ))
            })?
        };
        if !response.status().is_success() {
            return Err(BuildError::new(format!(
                "upload registry blob {digest} failed with HTTP {}",
                response.status()
            )));
        }
        check_reported_digest(&response, digest)
    }

    async fn push_manifest(
        &self,
        reference: &ImageRef,
        reference_or_digest: &str,
        bytes: &[u8],
        media_type: &str,
        scope: &str,
    ) -> Result<()> {
        let origin = registry_origin(reference.api_endpoint());
        let url = format!(
            "{origin}/v2/{}/manifests/{reference_or_digest}",
            reference.repository
        );
        let body = PushBody::Bytes(bytes.to_vec());
        let response = self
            .push_request(
                reference,
                Method::PUT,
                &url,
                &[("Content-Type", media_type)],
                &body,
                scope,
            )
            .await?;
        if !response.status().is_success() {
            return Err(BuildError::new(format!(
                "push registry manifest {reference_or_digest} failed with HTTP {}",
                response.status()
            )));
        }
        check_reported_digest(&response, &format!("sha256:{}", sha256_hex(bytes)))
    }

    async fn push_request(
        &self,
        reference: &ImageRef,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: &PushBody,
        scope: &str,
    ) -> Result<Response> {
        let token_key = format!("{}|{}", reference.api_endpoint(), scope);
        let mut basic: Option<(String, String)> = None;
        for attempt in 0..2 {
            let mut request = self.client.request(method.clone(), url);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            if let Some(token) = self.tokens.lock().unwrap().get(&token_key).cloned() {
                request = request.header(AUTHORIZATION, format!("Bearer {token}"));
            } else if let Some((user, pass)) = &basic {
                request = request.basic_auth(user, Some(pass));
            }
            let response = body
                .apply(request)
                .await?
                .send()
                .await
                .map_err(|e| BuildError::new(format!("registry push request failed: {e}")))?;
            if response.status() != StatusCode::UNAUTHORIZED || attempt == 1 {
                if response.status() == StatusCode::UNAUTHORIZED {
                    return Err(BuildError::new(format!(
                        "registry authentication required for {}",
                        reference.canonical_name()
                    )));
                }
                return Ok(response);
            }
            let challenge = response
                .headers()
                .get(WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let lower = challenge.to_ascii_lowercase();
            if lower.starts_with("bearer ") {
                let params = parse_challenge(&challenge);
                let realm = params
                    .get("realm")
                    .ok_or_else(|| BuildError::new("registry did not provide a bearer realm"))?;
                let service = params.get("service").cloned().unwrap_or_default();
                // A mount needs pull on the source as well as push on the
                // destination, even if the challenge names only the latter.
                let token = self.fetch_token(reference, realm, &service, scope).await?;
                self.tokens.lock().unwrap().insert(token_key.clone(), token);
            } else if lower.starts_with("basic") {
                basic = Some(
                    self.credentials
                        .lookup(&reference.registry, reference.api_endpoint())
                        .ok_or_else(|| {
                            BuildError::new(format!(
                                "registry authentication required for {}",
                                reference.canonical_name()
                            ))
                        })?,
                );
            } else {
                return Err(BuildError::new(format!(
                    "registry authentication required for {}",
                    reference.canonical_name()
                )));
            }
        }
        Err(BuildError::new("registry push authentication retry failed"))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BuildOptions, build, build_and_push, build_and_push_platforms};

    #[test]
    fn parses_bearer_challenges_with_quoted_values() {
        let params = parse_challenge(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#,
        );
        assert_eq!(params["realm"], "https://auth.docker.io/token");
        assert_eq!(params["service"], "registry.docker.io");
        assert_eq!(params["scope"], "repository:library/alpine:pull");
    }

    #[test]
    fn normalizes_auth_keys_and_rejects_bad_digests() {
        assert_eq!(
            normalize_auth_key("https://index.docker.io/v1/"),
            "index.docker.io"
        );
        assert_eq!(normalize_auth_key("ghcr.io/"), "ghcr.io");
        assert!(validate_digest("sha256:abc").is_err());
        assert!(validate_digest(&format!("sha256:{}", "a".repeat(64))).is_ok());
    }

    #[derive(Default)]
    struct RegistryData {
        files: HashMap<String, Vec<u8>>,
        requests: Vec<String>,
        mount_status: Option<u16>,
    }

    impl RegistryData {
        fn request(&mut self, method: &str, target: &str, body: Vec<u8>) -> (u16, String, Vec<u8>) {
            self.requests.push(format!("{method} {target}"));
            let url = reqwest::Url::parse(&format!("http://localhost{target}")).unwrap();
            let path = url.path();
            let params: HashMap<_, _> = url.query_pairs().collect();
            let mut headers = String::new();
            let mut data = Vec::new();
            let status = match method {
                "GET" | "HEAD" => match self.files.get(path) {
                    Some(bytes) => {
                        if method == "GET" {
                            data = bytes.clone();
                        }
                        200
                    }
                    None => 404,
                },
                "POST" if path.ends_with("/blobs/uploads/") => {
                    headers = format!("Location: {path}upload-1?state=ready\r\n");
                    if let Some(digest) = params.get("mount") {
                        if let Some(status) = self.mount_status {
                            return (status, headers, data);
                        }
                        let from = &params["from"];
                        let src = format!("/v2/{from}/blobs/{digest}");
                        let dest = format!("{}{digest}", path.strip_suffix("uploads/").unwrap());
                        let Some(bytes) = self.files.get(&src).cloned() else {
                            return (404, headers, data);
                        };
                        self.files.insert(dest, bytes);
                        headers = format!("Docker-Content-Digest: {digest}\r\n");
                        201
                    } else {
                        202
                    }
                }
                "PUT" if path.ends_with("/blobs/uploads/upload-1") => {
                    let digest = &params["digest"];
                    let prefix = path.strip_suffix("uploads/upload-1").unwrap();
                    if params["state"] != "ready"
                        || *digest != format!("sha256:{}", sha256_hex(&body))
                    {
                        return (400, headers, data);
                    }
                    self.files.insert(format!("{prefix}{digest}"), body);
                    201
                }
                "PUT" if path.contains("/manifests/") => {
                    self.files.insert(path.into(), body);
                    201
                }
                _ => 404,
            };
            (status, headers, data)
        }
    }

    fn spawn_mock_registry() -> (u16, std::sync::Arc<Mutex<RegistryData>>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stored = Arc::new(Mutex::new(RegistryData::default()));
        let state = stored.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let state = state.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let mut header_end = None;
                    let mut content_length = 0usize;
                    loop {
                        let n = match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]).to_string();
                            for line in headers.lines() {
                                if let Some(value) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && buf.len() >= end + content_length
                        {
                            break;
                        }
                    }
                    let Some(end) = header_end else { return };
                    let headers = String::from_utf8_lossy(&buf[..end - 4]).to_string();
                    let body = buf[end..end + content_length].to_vec();
                    let mut lines = headers.lines();
                    let request_line = lines.next().unwrap_or_default();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default();
                    let target = parts.next().unwrap_or_default();
                    let (status, extra_headers, bytes) =
                        state.lock().unwrap().request(method, target, body);
                    let response = format!(
                        "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.write_all(&bytes);
                });
            }
        });
        (port, stored)
    }

    struct Fixture {
        dir: tempfile::TempDir,
        source: ImageRef,
        base: BuiltImage,
        data: std::sync::Arc<Mutex<RegistryData>>,
    }

    impl Fixture {
        async fn new(extra: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (port, data) = spawn_mock_registry();
            let source = ImageRef::parse(&format!("127.0.0.1:{port}/upstream/base:v1")).unwrap();
            let context = dir.path().join("context");
            fs::create_dir(&context).unwrap();
            fs::write(context.join("seed"), "parent").unwrap();
            fs::write(context.join("app"), "new").unwrap();
            fs::write(
                context.join("Dockerfile"),
                format!("FROM scratch\nCOPY seed /data/seed\nENV BASE=original\n{extra}\n"),
            )
            .unwrap();
            let mut opts = BuildOptions::new(context);
            opts.store = Some(dir.path().join("seed"));
            let base = build(opts).await.unwrap();
            push_images(std::slice::from_ref(&base), &source)
                .await
                .unwrap();
            data.lock().unwrap().requests.clear();
            Self {
                dir,
                source,
                base,
                data,
            }
        }

        fn options(&self, name: &str, instructions: &str) -> BuildOptions {
            let context = self.dir.path().join("context");
            fs::write(
                context.join("Dockerfile"),
                format!("FROM {}\n{instructions}\n", self.source),
            )
            .unwrap();
            let mut opts = BuildOptions::new(context);
            opts.store = Some(self.dir.path().join(name));
            opts
        }

        fn dest(&self, name: &str) -> ImageRef {
            ImageRef::parse(&format!("{}/{name}:out", self.source.registry)).unwrap()
        }

        fn downloads(&self) -> usize {
            let request = format!("GET /v2/upstream/base/blobs/{}", self.base.layers[0].digest);
            self.data
                .lock()
                .unwrap()
                .requests
                .iter()
                .filter(|req| **req == request)
                .count()
        }
    }

    #[tokio::test]
    async fn pull_repairs_damaged_files_once_and_keeps_warm_hits_offline() {
        let f = Fixture::new("").await;
        let opts = f.options("repair", "");
        drop(build(opts.clone()).await.unwrap());
        let store = Store::new(opts.store.clone().unwrap()).unwrap();
        let manifest = f.data.lock().unwrap().files["/v2/upstream/base/manifests/v1"].clone();
        let config = store.blob_path(&f.base.config_id);
        let layer = store.blob_path(&f.base.layers[0].digest);
        let manifest = store.blob_path(&sha256_hex(&manifest));
        for (path, truncate) in [
            (&config, true),
            (&layer, true),
            (&manifest, true),
            (&config, false),
            (&manifest, false),
        ] {
            let original = fs::read(path).unwrap();
            let mut damaged = original.clone();
            damaged[0] ^= 1;
            if truncate {
                damaged.pop();
            }
            fs::write(path, &damaged).unwrap();
            let mut old_reader = fs::File::open(path).unwrap();
            f.data.lock().unwrap().requests.clear();
            drop(build(opts.clone()).await.unwrap());
            assert_eq!(fs::read(path).unwrap(), original);
            let mut prior = Vec::new();
            std::io::Read::read_to_end(&mut old_reader, &mut prior).unwrap();
            assert_eq!(prior, damaged);
            drop(build(opts.clone()).await.unwrap());
            assert_eq!(f.data.lock().unwrap().requests.len(), 1);
        }
        // An invalid download must not overwrite a previous entry.
        fs::write(&layer, b"short").unwrap();
        let key = format!("/v2/upstream/base/blobs/{}", f.base.layers[0].digest);
        f.data.lock().unwrap().files.get_mut(&key).unwrap()[0] ^= 1;
        assert!(build(opts).await.is_err());
        assert_eq!(fs::read(layer).unwrap(), b"short");
    }

    #[tokio::test]
    async fn push_reuses_remote_layers_and_local_exports_remain_complete() {
        let f = Fixture::new("").await;
        let opts = f.options("cold", "COPY --link app /etc/config\nLABEL mode=remote");
        let dest = f.dest("team/apps/service");
        let pushed = build_and_push(opts.clone(), &dest).await.unwrap();
        assert_eq!(pushed.layers.len(), 2);
        assert_eq!(pushed.layers[0], f.base.layers[0]);
        let store = Store::new(opts.store.clone().unwrap()).unwrap();
        assert!(!store.blob_path(&pushed.layers[0].digest).exists());
        assert_eq!(f.downloads(), 0);
        {
            let data = f.data.lock().unwrap();
            let app =
                &data.files[&format!("/v2/team/apps/service/blobs/{}", pushed.layers[1].digest)];
            assert_eq!(
                format!("sha256:{}", sha256_hex(app)),
                pushed.layers[1].digest
            );
            assert_eq!(
                data.requests
                    .iter()
                    .filter(|req| req.contains("?mount=") && req.contains("&from=upstream%2Fbase"))
                    .count(),
                1
            );
            let manifest = &data.files["/v2/team/apps/service/manifests/out"];
            assert_eq!(
                pushed.manifest_digest,
                format!("sha256:{}", sha256_hex(manifest))
            );
        }
        let local = build(opts.clone()).await.unwrap();
        assert_eq!(f.downloads(), 1);
        assert_eq!(local.config_id, pushed.config_id);
        assert_eq!(local.layers, pushed.layers);
        let layout = f.dir.path().join("layout");
        crate::export_oci_layout(&local, &layout, "local").unwrap();
        let manifest = layout
            .join("blobs/sha256")
            .join(validate_digest(&pushed.manifest_digest).unwrap());
        assert_eq!(
            fs::read(manifest).unwrap(),
            f.data.lock().unwrap().files["/v2/team/apps/service/manifests/out"]
        );
        let top = f.dir.path().join("unpacked");
        local.materialize_rootfs(&top).unwrap();
        assert_eq!(fs::read(top.join("data/seed")).unwrap(), b"parent");
        assert_eq!(fs::read(top.join("etc/config")).unwrap(), b"new");
        assert_eq!(
            push_images(&[local], &dest).await.unwrap(),
            pushed.manifest_digest
        );
        fs::write(opts.context.join("app"), "edit").unwrap();
        let edited = build_and_push(opts, &dest).await.unwrap();
        assert_ne!(edited.manifest_digest, pushed.manifest_digest);
        assert_ne!(edited.layers[1], pushed.layers[1]);
    }

    #[tokio::test]
    async fn push_only_reads_the_base_when_an_instruction_needs_files() {
        let f = Fixture::new("").await;
        let same = f.dest("upstream/base");
        let metadata = f.options("metadata", "ENV EDIT=one");
        let tagged = build_and_push(metadata, &same).await.unwrap();
        assert_eq!(tagged.layers, f.base.layers);
        assert_eq!(f.downloads(), 0);
        assert!(
            !f.data
                .lock()
                .unwrap()
                .requests
                .iter()
                .any(|s| s.contains("?mount="))
        );

        let plain = f.options("plain", "COPY app /data");
        let pushed = build_and_push(plain.clone(), &same).await.unwrap();
        assert_eq!(f.downloads(), 1);
        let local = build(plain).await.unwrap();
        assert_eq!(pushed.config_id, local.config_id);
        let top = f.dir.path().join("plain-root");
        local.materialize_rootfs(&top).unwrap();
        assert_eq!(fs::read(top.join("data/app")).unwrap(), b"new");

        let trigger = Fixture::new("ONBUILD COPY app /data").await;
        let opts = trigger.options("trigger", "ENV EDIT=two");
        let out = build_and_push(opts, &trigger.dest("team/app"))
            .await
            .unwrap();
        assert_eq!(trigger.downloads(), 1);
        assert_eq!(out.layers.len(), 2);
    }

    #[tokio::test]
    async fn programmatic_push_mounts_the_base_and_compresses_only_new_layers() {
        use crate::{ImageBuilder, LayerBuilder, LayerCompression};

        let f = Fixture::new("").await;
        let dest = f.dest("team/sdk");
        let builder = ImageBuilder::new()
            .base(f.source.clone())
            .store(f.dir.path().join("sdk"))
            .platform(f.base.platform.clone())
            .layer(LayerBuilder::new().data("/new", b"in memory", 0o644))
            .compression(LayerCompression::Gzip)
            .remote_only(true);
        f.data.lock().unwrap().mount_status = Some(202);
        let error = builder.clone().push(&dest).await.unwrap_err();
        assert!(error.to_string().contains("--remote-only"), "{error}");
        assert_eq!(f.downloads(), 0);

        f.data.lock().unwrap().mount_status = None;
        let image = builder.push(&dest).await.unwrap();
        assert_eq!(f.downloads(), 0);
        assert_eq!(image.layers.len(), 2);
        assert_eq!(image.layers[0], f.base.layers[0]);
        assert_eq!(image.layers[1].media_type, MEDIA_TAR_GZIP);
        let data = f.data.lock().unwrap();
        assert!(
            data.files
                .contains_key(&format!("/v2/team/sdk/blobs/{}", f.base.layers[0].digest))
        );
        let manifest: Value =
            serde_json::from_slice(&data.files["/v2/team/sdk/manifests/out"]).unwrap();
        assert_eq!(manifest["layers"][0]["mediaType"], MEDIA_TAR_ZSTD);
        assert_eq!(manifest["layers"][1]["mediaType"], MEDIA_TAR_GZIP);
        let bytes = &data.files[&format!("/v2/team/sdk/blobs/{}", image.layers[1].digest)];
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        let mut entry = tar.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().to_str(), Some("new"));
        assert_eq!(std::io::read_to_string(&mut entry).unwrap(), "in memory");
    }

    #[tokio::test]
    async fn remote_only_rejects_local_builds_and_base_access_before_download() {
        let f = Fixture::new("").await;
        let mut opts = f.options("cold", "COPY app /data");
        opts.remote_only = true;
        let error = build(opts.clone()).await.unwrap_err();
        assert!(error.to_string().contains("push-only"), "{error}");
        assert!(f.data.lock().unwrap().requests.is_empty());

        let dest = f.dest("team/app");
        let error = build_and_push(opts, &dest).await.unwrap_err();
        assert!(error.to_string().contains("--remote-only"), "{error}");
        assert!(error.to_string().contains("COPY --link"), "{error}");
        assert_eq!(f.downloads(), 0);

        // An external source needs its own filesystem even with an
        // independent destination. Check this with and without cached bytes.
        for name in ["cold", "warm"] {
            if name == "warm" {
                build(f.options(name, "")).await.unwrap();
                f.data.lock().unwrap().requests.clear();
            }
            let mut opts = f.options(
                name,
                &format!(
                    "FROM scratch\nCOPY --link --from={} /data/seed /app",
                    f.source
                ),
            );
            opts.remote_only = true;
            let error = build_and_push(opts, &dest).await.unwrap_err();
            assert!(error.to_string().contains("--remote-only"), "{error}");
            assert_eq!(f.downloads(), 0);
            let data = f.data.lock().unwrap();
            assert!(!data.requests.iter().any(|s| s.starts_with("PUT ")));
        }
    }

    #[tokio::test]
    async fn remote_only_never_falls_back_to_uploading_a_base_layer() {
        let f = Fixture::new("").await;
        let dest = f.dest("team/app");
        let digest = &f.base.layers[0].digest;
        for (name, status) in [("cold", 202), ("warm", 405)] {
            let mut opts = f.options(name, "ENV EDIT=one");
            if name == "warm" {
                build(opts.clone()).await.unwrap();
            }
            {
                let mut data = f.data.lock().unwrap();
                data.requests.clear();
                data.mount_status = Some(status);
            }
            opts.remote_only = true;
            let error = build_and_push(opts, &dest).await.unwrap_err();
            assert!(error.to_string().contains("--remote-only"), "{error}");
            assert!(error.to_string().contains(digest), "{error}");
            assert!(error.to_string().contains(&status.to_string()), "{error}");
            assert_eq!(f.downloads(), 0);
            let data = f.data.lock().unwrap();
            assert!(
                !data
                    .files
                    .contains_key(&format!("/v2/team/app/blobs/{digest}"))
            );
            assert!(!data.files.contains_key("/v2/team/app/manifests/out"));
        }
    }

    #[tokio::test]
    async fn remote_only_allows_cross_registry_pushes_only_for_existing_base_layers() {
        let f = Fixture::new("").await;
        let (port, data) = spawn_mock_registry();
        let dest = ImageRef::parse(&format!("127.0.0.1:{port}/out:v2")).unwrap();
        let mut opts = f.options("mirror", "COPY --link app /app");
        opts.remote_only = true;
        let error = build_and_push(opts.clone(), &dest).await.unwrap_err();
        assert!(error.to_string().contains("--remote-only"), "{error}");
        assert_eq!(f.downloads(), 0);
        let digest = &f.base.layers[0].digest;
        {
            let mut target = data.lock().unwrap();
            assert!(!target.files.contains_key("/v2/out/manifests/v2"));
            assert!(!target.requests.iter().any(|s| s.contains("?mount=")));
            let bytes =
                f.data.lock().unwrap().files[&format!("/v2/upstream/base/blobs/{digest}")].clone();
            target
                .files
                .insert(format!("/v2/out/blobs/{digest}"), bytes);
        }
        let image = build_and_push(opts, &dest).await.unwrap();
        assert_eq!(f.downloads(), 0);
        assert_eq!(image.layers[0], f.base.layers[0]);
        assert!(
            data.lock()
                .unwrap()
                .files
                .contains_key(&format!("/v2/out/blobs/{}", image.layers[1].digest))
        );
    }

    #[tokio::test]
    async fn mount_fallback_uses_the_offered_session_and_checks_downloads() {
        let f = Fixture::new("").await;
        for (index, status) in [202, 405].into_iter().enumerate() {
            {
                let mut data = f.data.lock().unwrap();
                data.mount_status = Some(status);
                data.requests.clear();
            }
            let name = format!("mirror{index}");
            let opts = f.options(&name, "");
            let pushed = build_and_push(opts, &f.dest(&name)).await.unwrap();
            assert_eq!(pushed.layers, f.base.layers);
            assert_eq!(f.downloads(), 1);
            let data = f.data.lock().unwrap();
            let posts = data
                .requests
                .iter()
                .filter(|s| s.starts_with("POST "))
                .count();
            // Exactly one config upload plus a single layer upload session.
            assert_eq!(posts, if status == 202 { 2 } else { 3 });
            assert_eq!(
                data.files[&format!("/v2/{name}/blobs/{}", pushed.layers[0].digest)],
                data.files[&format!("/v2/upstream/base/blobs/{}", pushed.layers[0].digest)]
            );
        }

        let blob = format!("/v2/upstream/base/blobs/{}", f.base.layers[0].digest);
        f.data.lock().unwrap().files.get_mut(&blob).unwrap()[0] ^= 1;
        let error = build_and_push(f.options("broken", ""), &f.dest("broken"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("checksum"), "{error}");
        assert!(
            !f.data
                .lock()
                .unwrap()
                .files
                .contains_key("/v2/broken/manifests/out")
        );
    }

    #[tokio::test]
    async fn upload_fallback_repairs_same_size_cache_damage_before_sending() {
        let f = Fixture::new("").await;
        let opts = f.options("transfer", "LABEL build=one");
        let local = build(opts.clone()).await.unwrap();
        let layer = &local.layers[0];
        let path = local.blob_path(&layer.digest);
        let original = fs::read(&path).unwrap();
        let mut damaged = original.clone();
        damaged[0] ^= 1;
        fs::write(&path, &damaged).unwrap();
        {
            let mut data = f.data.lock().unwrap();
            data.mount_status = Some(202);
            data.requests.clear();
        }
        build_and_push(opts.clone(), &f.dest("repair"))
            .await
            .unwrap();
        assert_eq!(f.downloads(), 1);
        assert_eq!(fs::read(&path).unwrap(), original);
        let uploaded = format!("/v2/repair/blobs/{}", layer.digest);
        assert_eq!(f.data.lock().unwrap().files[&uploaded], original);
        build_and_push(opts, &f.dest("reuse")).await.unwrap();
        assert_eq!(f.downloads(), 1);
    }

    #[tokio::test]
    async fn cross_registry_push_never_sends_a_mount_request() {
        let f = Fixture::new("").await;
        let (port, data) = spawn_mock_registry();
        let dest = ImageRef::parse(&format!("127.0.0.1:{port}/out:v2")).unwrap();
        let pushed = build_and_push(f.options("mirror", "LABEL build=1"), &dest)
            .await
            .unwrap();
        assert_eq!(f.downloads(), 1);
        let data = data.lock().unwrap();
        assert!(
            !data
                .requests
                .iter()
                .any(|s| s.contains("?mount=") || s.contains("upstream"))
        );
        assert!(
            data.files
                .contains_key(&format!("/v2/out/blobs/{}", pushed.layers[0].digest))
        );
    }

    #[tokio::test]
    async fn derives_an_index_without_downloading_shared_layers_or_publishing_partial_builds() {
        let f = Fixture::new("").await;
        let platforms = [
            Platform::parse("linux/amd64").unwrap(),
            Platform::parse("linux/arm64").unwrap(),
        ];
        let mut base = BuildOptions::new(f.dir.path().join("context"));
        base.store = Some(f.dir.path().join("multi-base"));
        let base_digest = build_and_push_platforms(base, &platforms, &f.source)
            .await
            .unwrap();
        f.data.lock().unwrap().requests.clear();
        let dest = f.dest("team/multi");
        let mut opts = f.options(
            "multi",
            "ARG TARGETARCH\nCOPY --link app /config\nENV TARGET=$TARGETARCH",
        );
        opts.pull = true;
        opts.remote_only = true;
        let digest = build_and_push_platforms(opts.clone(), &platforms, &dest)
            .await
            .unwrap();
        assert_ne!(digest, base_digest);
        assert_eq!(f.downloads(), 0);
        let tag = "/v2/team/multi/manifests/out";
        {
            let data = f.data.lock().unwrap();
            assert_eq!(
                data.requests
                    .iter()
                    .filter(|s| s.contains("?mount="))
                    .count(),
                1
            );
            let index = &data.files[tag];
            assert_eq!(format!("sha256:{}", sha256_hex(index)), digest);
            let index: Value = serde_json::from_slice(index).unwrap();
            assert_eq!(index["manifests"].as_array().unwrap().len(), 2);
            for (i, platform) in platforms.iter().enumerate() {
                let child = &index["manifests"][i];
                assert_eq!(child["platform"]["architecture"], platform.arch);
                let id = child["digest"].as_str().unwrap();
                let manifest: Value =
                    serde_json::from_slice(&data.files[&format!("/v2/team/multi/manifests/{id}")])
                        .unwrap();
                assert_eq!(manifest["layers"][0]["digest"], f.base.layers[0].digest);
                let config_id = manifest["config"]["digest"].as_str().unwrap();
                let config: Value = serde_json::from_slice(
                    &data.files[&format!("/v2/team/multi/blobs/{config_id}")],
                )
                .unwrap();
                assert_eq!(config["architecture"], platform.arch);
                assert!(
                    config["config"]["Env"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(format!("TARGET={}", platform.arch)))
                );
            }
        }
        // amd64 emits the same bytes that arm64 inherits. The remote base
        // must still be mounted when the local layer appears first.
        fs::write(
            opts.context.join("Dockerfile"),
            format!(
                "FROM scratch AS amd64\nCOPY seed /data/seed\nFROM {} AS arm64\nFROM $TARGETARCH\n",
                f.source
            ),
        )
        .unwrap();
        f.data.lock().unwrap().mount_status = Some(202);
        let error = build_and_push_platforms(opts.clone(), &platforms, &f.dest("team/overlap"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--remote-only"), "{error}");
        assert_eq!(f.downloads(), 0);
        f.data.lock().unwrap().requests.clear();
        let invalid = [
            platforms[0].clone(),
            Platform::parse("linux/amd64/v1").unwrap(),
        ];
        assert!(
            build_and_push_platforms(opts.clone(), &invalid, &dest)
                .await
                .is_err()
        );
        assert!(f.data.lock().unwrap().requests.is_empty());
        fs::write(opts.context.join("amd64"), "only available on amd64").unwrap();
        let failed = f.options("multi", "ARG TARGETARCH\nCOPY --link $TARGETARCH /app");
        let error = build_and_push_platforms(failed, &platforms, &dest)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("linux/arm64"), "{error}");
        let data = f.data.lock().unwrap();
        assert!(!data.requests.iter().any(|s| s.starts_with("PUT ")));
        assert_eq!(format!("sha256:{}", sha256_hex(&data.files[tag])), digest);
    }

    #[tokio::test]
    async fn pushes_single_and_multi_platform_images_with_bounded_oci_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store")).unwrap();
        let raw = dir.path().join("layer.tar");
        let bytes = b"layer payload".repeat(100);
        fs::write(&raw, &bytes).unwrap();
        let diff_id = format!("sha256:{}", sha256_hex(&bytes));
        let layer = store.store_layer_from_tar(&raw, &diff_id).unwrap();
        let make_image = |arch: &str| {
            let config = json!({
                "architecture": arch,
                "os": "linux",
                "config": {"Cmd": ["/bin/true"]},
                "rootfs": {"type": "layers", "diff_ids": [diff_id]},
            });
            let config_bytes = serde_json::to_vec(&config).unwrap();
            BuiltImage {
                store: store.clone(),
                config_id: format!("sha256:{}", sha256_hex(&config_bytes)),
                config,
                config_bytes,
                layers: vec![layer.clone()],
                platform: Platform::parse(&format!("linux/{arch}")).unwrap(),
            }
        };
        let (port, stored) = spawn_mock_registry();
        let reference = ImageRef::parse(&format!("localhost:{port}/team/app:ci")).unwrap();

        let image = make_image("arm64");
        let digest = push_images(std::slice::from_ref(&image), &reference)
            .await
            .unwrap();
        let manifest_bytes = stored
            .lock()
            .unwrap()
            .files
            .get("/v2/team/app/manifests/ci")
            .cloned()
            .unwrap();
        assert_eq!(digest, format!("sha256:{}", sha256_hex(&manifest_bytes)));
        let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
        assert_eq!(manifest["config"]["digest"], image.config_id);
        assert_eq!(manifest["layers"][0]["digest"], layer.digest);
        assert_eq!(
            manifest["layers"][0]["mediaType"],
            "application/vnd.oci.image.layer.v1.tar+zstd"
        );
        {
            let locked = stored.lock().unwrap();
            let compressed = fs::read(store.blob_path(&layer.digest)).unwrap();
            assert_eq!(
                locked
                    .files
                    .get(&format!("/v2/team/app/blobs/{}", layer.digest))
                    .unwrap(),
                &compressed
            );
            assert_eq!(
                locked
                    .files
                    .get(&format!("/v2/team/app/blobs/{}", image.config_id))
                    .unwrap(),
                &image.config_bytes
            );
        }

        let second = make_image("amd64");
        let index_digest = push_images(&[image, second], &reference).await.unwrap();
        let stored = stored.lock().unwrap();
        let index_bytes = stored
            .files
            .get("/v2/team/app/manifests/ci")
            .unwrap()
            .clone();
        assert_eq!(index_digest, format!("sha256:{}", sha256_hex(&index_bytes)));
        let index: Value = serde_json::from_slice(&index_bytes).unwrap();
        assert_eq!(
            index["mediaType"],
            "application/vnd.oci.image.index.v1+json"
        );
        let manifests = index["manifests"].as_array().unwrap();
        assert_eq!(manifests.len(), 2);
        assert_eq!(manifests[0]["platform"]["architecture"], "arm64");
        assert_eq!(manifests[1]["platform"]["architecture"], "amd64");
        for manifest in manifests {
            let digest = manifest["digest"].as_str().unwrap();
            assert!(
                stored
                    .files
                    .contains_key(&format!("/v2/team/app/manifests/{digest}"))
            );
        }
    }
}
