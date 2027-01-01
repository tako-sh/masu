use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::sync::Arc;

mod cache;
pub(crate) use cache::{BaseRecord, CacheKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::tarwrite::HashingWriter;
use crate::{BuildError, Result};

/// Compression for newly created OCI layers. Inherited layers keep their format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayerCompression {
    /// Zstandard level 3.
    #[default]
    Zstd,
    /// Gzip with a zero modification time.
    Gzip,
}

impl LayerCompression {
    pub(crate) fn media_type(self) -> &'static str {
        match self {
            Self::Zstd => MEDIA_TAR_ZSTD,
            Self::Gzip => MEDIA_TAR_GZIP,
        }
    }

    // Retain pre-existing Zstandard receipts. Gzip needs its own blobs and
    // COPY prefix hints, even when the uncompressed diff ID is identical.
    pub(crate) fn cache_key(self, input: &serde_json::Value) -> String {
        match self {
            Self::Zstd => Store::json_cache_key(input),
            // Older gzip blobs could depend on the source read boundaries.
            Self::Gzip => Store::json_cache_key(&serde_json::json!(["gzip-v2", input])),
        }
    }

    pub(crate) fn linked_copy_key(self, diff_id: &str) -> String {
        self.cache_key(&serde_json::json!(["copy-linked-v1", diff_id]))
    }
}

pub(crate) enum LayerEncoder {
    Zstd(zstd::stream::write::Encoder<'static, HashingWriter<NamedTempFile>>),
    Gzip(BufWriter<flate2::write::GzEncoder<HashingWriter<NamedTempFile>>>),
}

impl Write for LayerEncoder {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Zstd(writer) => writer.write(data),
            Self::Gzip(writer) => {
                // Deflate decisions can depend on input chunk boundaries.
                // Feed the same full blocks for direct, staged and replayed
                // tars. A full BufWriter drains on the next nonempty write.
                let space = writer.capacity() - writer.buffer().len();
                let block = if space == 0 { writer.capacity() } else { space };
                let n = data.len().min(block);
                writer.write_all(&data[..n])?;
                Ok(n)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Zstd(writer) => writer.flush(),
            Self::Gzip(writer) => writer.flush(),
        }
    }
}

const DEFAULT_MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) fn min_free_bytes() -> u64 {
    DEFAULT_MIN_FREE_BYTES
}

pub(crate) fn free_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        Some((stat.f_bavail as u64).saturating_mul(block_size))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

pub(crate) fn ensure_free_space(path: &Path, what: &str) -> Result<()> {
    let required = min_free_bytes();
    if required == 0 {
        return Ok(());
    }
    if let Some(free) = free_disk_bytes(path)
        && free < required
    {
        return Err(BuildError::new(format!(
            "{what}: {free} bytes free on {}; at least {required} bytes required",
            path.display()
        )));
    }
    Ok(())
}

pub const MEDIA_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
pub const MEDIA_TAR_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
pub const MEDIA_TAR_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";
pub const MEDIA_DOCKER_TAR_GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
pub const MEDIA_DOCKER_TAR: &str = "application/vnd.docker.image.rootfs.diff.tar";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Layer {
    /// Digest of the uncompressed tar bytes (OCI diff_id).
    pub diff_id: String,
    /// Digest of the stored bytes (compressed or raw).
    pub digest: String,
    pub size: u64,
    pub media_type: String,
}

impl Layer {
    pub fn digest_hex(&self) -> Result<&str> {
        validate_digest(&self.digest)
    }

    pub fn diff_id_hex(&self) -> Result<&str> {
        validate_digest(&self.diff_id)
    }

    pub(crate) fn matches_file(&self, path: &Path) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if !meta.is_file() || meta.len() != self.size {
            return false;
        }
        let Ok(mut file) = File::open(path) else {
            return false;
        };
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => hasher.update(&buffer[..n]),
                Err(_) => return false,
            }
        }
        format!("sha256:{}", hex::encode(hasher.finalize())) == self.digest
    }

    pub fn is_gzip(&self) -> bool {
        matches!(
            self.media_type.as_str(),
            MEDIA_TAR_GZIP | MEDIA_DOCKER_TAR_GZIP
        )
    }

    pub fn is_zstd(&self) -> bool {
        self.media_type == MEDIA_TAR_ZSTD
    }

    pub fn is_raw(&self) -> bool {
        matches!(self.media_type.as_str(), MEDIA_TAR | MEDIA_DOCKER_TAR)
    }
}

pub fn validate_digest(digest: &str) -> Result<&str> {
    let hex = digest.strip_prefix("sha256:").unwrap_or_default();
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(BuildError::new(format!("invalid sha256 digest '{digest}'")));
    }
    Ok(hex)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Measurable cache blocks, including detached trees awaiting deletion.
/// Excludes workspaces, leases, lock files and unreadable retired trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheUsage {
    pub allocated_bytes: u64,
    /// Estimated removable bytes at the time of the scan. Active builds
    /// can acquire or release inputs before a subsequent prune.
    pub reclaimable_bytes: u64,
}

/// Measured outcome of a builder cache prune.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachePrune {
    /// Net decrease in allocated cache bytes.
    pub removed_bytes: u64,
    /// Measured bytes in detached cache trees still awaiting deletion.
    pub pending_bytes: u64,
    /// Some detached trees require a different user mapping to measure.
    pub pending_unreadable: bool,
}

const CACHE_DIRS: [&str; 5] = ["blobs/sha256", "refs", "steps", "lower", "cache-mounts"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Store {
    root: PathBuf,
    #[serde(skip)]
    lease: Option<Arc<cache::BuildLease>>,
}

impl Store {
    pub fn from_env() -> Result<Self> {
        if let Some(path) = std::env::var_os("ROKA_BUILDER_STORE").filter(|v| !v.is_empty()) {
            return Self::new(PathBuf::from(path));
        }
        let base = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| PathBuf::from(home).join(".cache"))
            })
            .unwrap_or_else(|| PathBuf::from(".roka-builder-cache"));
        Self::new(base.join("roka").join("builder"))
    }

    pub fn new(root: PathBuf) -> Result<Self> {
        let root = if root.is_absolute() {
            root
        } else {
            std::env::current_dir()?.join(root)
        };
        let store = Self { root, lease: None };
        for dir in [
            "blobs/sha256",
            "refs",
            "steps",
            "lower",
            "tmp",
            "cache-mounts",
            "locks",
            "leases",
        ] {
            fs::create_dir_all(store.root.join(dir))?;
        }
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs/sha256")
    }

    pub fn blob_path(&self, digest: &str) -> PathBuf {
        let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
        self.blobs_dir().join(hex)
    }

    pub fn blob_exists(&self, lead: &Layer) -> bool {
        let Ok(hex) = lead.digest_hex() else {
            return false;
        };
        fs::metadata(self.blobs_dir().join(hex))
            .is_ok_and(|meta| meta.is_file() && meta.len() == lead.size)
    }

    /// Verify a cached blob's size and compressed content digest before reuse.
    pub fn verify_blob(&self, lead: &Layer) -> bool {
        let Ok(hex) = lead.digest_hex() else {
            return false;
        };
        let path = self.blobs_dir().join(hex);
        lead.matches_file(&path)
    }

    pub fn put_blob_bytes(&self, bytes: &[u8]) -> Result<(String, u64)> {
        let digest = format!("sha256:{}", sha256_hex(bytes));
        self.pin_blob(&digest)?;
        let size = bytes.len() as u64;
        if self.read_blob_limited(&digest, size).is_err() {
            let mut temp = NamedTempFile::new_in(self.blobs_dir())?;
            temp.write_all(bytes)?;
            temp.as_file().sync_data()?;
            self.install_blob_file(temp, &digest, size)?;
        }
        Ok((digest, size))
    }

    pub fn read_blob_limited(&self, digest: &str, limit: u64) -> Result<Vec<u8>> {
        let path = self.blob_path(digest);
        let file = File::open(&path)
            .map_err(|e| BuildError::new(format!("read cached blob {}: {e}", path.display())))?;
        let meta = file.metadata()?;
        if meta.len() > limit {
            return Err(BuildError::new(format!(
                "blob {digest} exceeds {limit} bytes"
            )));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        let mut file = file;
        file.read_to_end(&mut bytes)?;
        if format!("sha256:{}", sha256_hex(&bytes)) != digest {
            return Err(BuildError::new(format!(
                "cached blob {digest} failed digest verification"
            )));
        }
        Ok(bytes)
    }

    pub fn open_blob(&self, digest: &str) -> Result<File> {
        let path = self.blob_path(digest);
        File::open(&path)
            .map_err(|e| BuildError::new(format!("open cached blob {}: {e}", path.display())))
    }

    /// Move a verified temporary file into the content-addressed store.
    pub fn install_blob_file(&self, temp: NamedTempFile, digest: &str, size: u64) -> Result<()> {
        let hex = validate_digest(digest)?;
        let meta = temp.as_file().metadata()?;
        if meta.len() != size {
            return Err(BuildError::new(format!("wrong size for blob {digest}")));
        }
        // A cache miss can be an existing damaged file. Publish verified
        // bytes atomically so readers holding the previous inode can finish.
        let _guard =
            self.account_publication(allocated(&meta), cache::Publication::Blob(digest))?;
        temp.persist(self.blobs_dir().join(hex))
            .map_err(|e| e.error)?;
        Ok(())
    }

    pub fn workdir(&self) -> Result<tempfile::TempDir> {
        let _guard = self.guard_gc()?;
        let workspace = tempfile::Builder::new()
            .prefix("build-")
            .tempdir_in(self.root.join("tmp"))?;
        if let Some(lease) = &self.lease {
            lease.record(workspace.path())?;
        }
        Ok(workspace)
    }

    pub fn scratch_file(&self, prefix: &str) -> Result<(PathBuf, File)> {
        let dir = self.root.join("tmp");
        fs::create_dir_all(&dir)?;
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{prefix}-{}-{id}", std::process::id()));
        let file = File::options().write(true).create_new(true).open(&path)?;
        Ok((path, file))
    }

    pub(crate) fn cached_copy(
        &self,
        key: &str,
        diff_id: &str,
        compression: LayerCompression,
    ) -> Option<Layer> {
        let layer = self.read_step(key)??;
        (layer.diff_id == diff_id
            && layer.media_type == compression.media_type()
            && self.verify_blob(&layer))
        .then_some(layer)
    }

    /// Compress a raw layer tar into the blob store with Zstandard level 3.
    pub fn store_layer_from_tar(&self, tar_path: &Path, diff_id: &str) -> Result<Layer> {
        self.store_layer_from_tar_with_compression(tar_path, diff_id, LayerCompression::default())
    }

    /// Store a raw layer tar with the requested compression. The caller
    /// supplies the SHA-256 diff ID of the uncompressed tar.
    pub fn store_layer_from_tar_with_compression(
        &self,
        tar_path: &Path,
        diff_id: &str,
        compression: LayerCompression,
    ) -> Result<Layer> {
        self.store_layer_from_reader(File::open(tar_path)?, diff_id, compression)
    }

    pub(crate) fn store_layer_from_reader(
        &self,
        mut source: impl Read,
        diff_id: &str,
        compression: LayerCompression,
    ) -> Result<Layer> {
        validate_digest(diff_id)?;
        let mut encoder = self.layer_encoder(compression)?;
        io::copy(&mut source, &mut encoder)?;
        self.finish_layer(encoder, diff_id)
    }

    pub(crate) fn layer_encoder(&self, compression: LayerCompression) -> Result<LayerEncoder> {
        let writer = HashingWriter::new(NamedTempFile::new_in(self.blobs_dir())?);
        Ok(match compression {
            LayerCompression::Zstd => {
                LayerEncoder::Zstd(zstd::stream::write::Encoder::new(writer, 3)?)
            }
            LayerCompression::Gzip => LayerEncoder::Gzip(BufWriter::with_capacity(
                64 * 1024,
                flate2::GzBuilder::new()
                    .mtime(0)
                    .write(writer, flate2::Compression::default()),
            )),
        })
    }

    pub(crate) fn finish_layer(&self, encoder: LayerEncoder, diff_id: &str) -> Result<Layer> {
        validate_digest(diff_id)?;
        let (writer, compression) = match encoder {
            LayerEncoder::Zstd(inner) => (inner.finish()?, LayerCompression::Zstd),
            LayerEncoder::Gzip(inner) => (
                inner
                    .into_inner()
                    .map_err(|err| err.into_error())?
                    .finish()?,
                LayerCompression::Gzip,
            ),
        };
        let (mut temp, digest, size) = writer.finish();
        temp.flush()?;
        temp.as_file().sync_all()?;
        let digest = format!("sha256:{}", hex::encode(digest));
        self.pin_blob(&digest)?;
        self.install_blob_file(temp, &digest, size)?;
        Ok(Layer {
            diff_id: diff_id.to_string(),
            digest,
            size,
            media_type: compression.media_type().to_string(),
        })
    }

    pub fn ref_path(&self, key: &str) -> PathBuf {
        self.root.join("refs").join(format!("{key}.json"))
    }

    pub fn step_path(&self, key: &str) -> PathBuf {
        self.root.join("steps").join(format!("{key}.json"))
    }

    pub fn lower_path(&self, key: &str) -> PathBuf {
        self.root.join("lower").join(key)
    }

    pub fn cache_mount_path(&self, key: &str) -> PathBuf {
        self.root.join("cache-mounts").join(key)
    }

    pub fn lock_path(&self, key: &str) -> PathBuf {
        self.root.join("locks").join(format!("{key}.lock"))
    }

    fn usage_marker(&self, kind: &str, key: &str) -> PathBuf {
        self.root.join(kind).join(format!("{key}.used"))
    }

    fn live_cache_size(&self) -> Result<u64> {
        let mut total = 0u64;
        for kind in CACHE_DIRS {
            total = total.saturating_add(tree_size(&self.root.join(kind))?);
        }
        Ok(total)
    }

    pub fn json_cache_key(parts: &serde_json::Value) -> String {
        sha256_hex(&serde_json::to_vec(parts).unwrap_or_default())
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| BuildError::new(format!("cache path has no parent: {}", path.display())))?;
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(&serde_json::to_vec(value).map_err(|e| BuildError::new(e.to_string()))?)?;
    temp.as_file().sync_data()?;
    temp.persist(path).map_err(|e| {
        BuildError::new(format!(
            "persist cache file {}: {}",
            path.display(),
            e.error
        ))
    })?;
    Ok(())
}

fn allocated(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks().saturating_mul(512)
}

fn tree_size(path: &Path) -> io::Result<u64> {
    measure_tree(path, |_, _| {})
}

fn measure_tree(path: &Path, mut linked: impl FnMut(&Path, &fs::Metadata)) -> io::Result<u64> {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;
    let mut seen = HashSet::new();
    let mut pending = vec![path.to_owned()];
    let mut total = 0u64;
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata()?;
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        } else if meta.nlink() > 1 {
            if meta.is_file() {
                linked(&path, &meta);
            }
            if !seen.insert((meta.dev(), meta.ino())) {
                continue;
            }
        }
        total = total.saturating_add(allocated(&meta));
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_free_disk_space_for_a_workspace() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_disk_bytes(dir.path()).unwrap() > 0);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn full_disk_while_finishing_a_layer_never_publishes_partial_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let raw = b"retryable layer";
        let diff_id = format!("sha256:{}", sha256_hex(raw));
        // Use the actual kernel ENOSPC error without filling the test volume.
        let temp = NamedTempFile::new_in(store.blobs_dir())
            .unwrap()
            .into_temp_path();
        let full = File::options().write(true).open("/dev/full").unwrap();
        let output = NamedTempFile::from_parts(full, temp);
        let mut encoder = zstd::stream::write::Encoder::new(HashingWriter::new(output), 3).unwrap();
        encoder.write_all(raw).unwrap();
        let err = store
            .finish_layer(LayerEncoder::Zstd(encoder), &diff_id)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains(&io::Error::from_raw_os_error(libc::ENOSPC).to_string())
        );
        assert_eq!(store.blobs_dir().read_dir().unwrap().count(), 0);
        let layer = store
            .store_layer_from_reader(raw.as_slice(), &diff_id, LayerCompression::Zstd)
            .unwrap();
        assert!(store.verify_blob(&layer));
    }

    #[test]
    fn layers_roundtrip_and_blob_verification_catches_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let raw = dir.path().join("layer.tar");
        let bytes = b"0123456789".repeat(1024);
        fs::write(&raw, &bytes).unwrap();
        let diff_id = format!("sha256:{}", sha256_hex(&bytes));
        let layer = store.store_layer_from_tar(&raw, &diff_id).unwrap();
        assert!(layer.is_zstd());
        assert!(store.blob_exists(&layer));
        assert_eq!(layer.diff_id, diff_id);
        let compressed = fs::read(store.blob_path(&layer.digest)).unwrap();
        assert_eq!(compressed.len() as u64, layer.size);
        let decoded = zstd::stream::decode_all(&compressed[..]).unwrap();
        assert_eq!(decoded, bytes);
        assert!(store.verify_blob(&layer));
        let gzip = store
            .store_layer_from_tar_with_compression(&raw, &diff_id, LayerCompression::Gzip)
            .unwrap();
        assert!(gzip.is_gzip());
        assert!(store.verify_blob(&gzip));
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(store.open_blob(&gzip.digest).unwrap())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, bytes);
        // Tampering is detected by bounded reads and cache verification.
        fs::write(store.blob_path(&layer.digest), b"bad").unwrap();
        assert!(!store.verify_blob(&layer));
        assert!(store.read_blob_limited(&layer.digest, 1024).is_err());
    }

    #[test]
    fn compressed_digests_are_independent_of_source_read_sizes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path().into())?;
        let mut bytes = vec![42; 512 * 1024 + 17];
        bytes[..512].fill(0);
        let diff_id = format!("sha256:{}", sha256_hex(&bytes));
        for compression in [LayerCompression::Zstd, LayerCompression::Gzip] {
            let expected = store.store_layer_from_reader(&bytes[..], &diff_id, compression)?;
            for chunk_size in [512, 8191, 65_536, 131_073] {
                let mut encoder = store.layer_encoder(compression)?;
                for chunk in bytes.chunks(chunk_size) {
                    encoder.write_all(chunk)?;
                }
                assert_eq!(store.finish_layer(encoder, &diff_id)?, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn tree_usage_counts_allocated_blocks_once_for_hard_links_and_sparse_files() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("nested");
        fs::create_dir(&dir).unwrap();
        let small = dir.join("one");
        fs::write(&small, b"x").unwrap();
        fs::hard_link(&small, dir.join("two")).unwrap();
        let sparse = dir.join("sparse");
        File::create(&sparse).unwrap().set_len(1 << 30).unwrap();
        let link = dir.join("link");
        symlink(&small, &link).unwrap();
        let expected: u64 = [root.path(), &dir, &small, &sparse, &link]
            .iter()
            .map(|p| p.symlink_metadata().unwrap().blocks() * 512)
            .sum();
        assert_eq!(tree_size(root.path()).unwrap(), expected);
    }

    #[test]
    fn maintenance_prunes_stale_workspaces_and_lru_trees_over_budget() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store")).unwrap();
        let tmp = store.root().join("tmp").join("stale-build");
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("data"), vec![0u8; 4096]).unwrap();

        let lower_a = store.lower_path("a");
        let lower_b = store.lower_path("b");
        fs::create_dir_all(&lower_a).unwrap();
        fs::create_dir_all(&lower_b).unwrap();
        fs::write(lower_a.join("blob"), vec![1u8; 60_000]).unwrap();
        fs::write(lower_b.join("blob"), vec![2u8; 60_000]).unwrap();
        store.touch_lower_usage("a", CacheKind::Builder, None);
        // Age a's marker by making b the most recently used tree.
        let marker = store.root().join("lower/a.used");
        let old = unsafe { libc::time(std::ptr::null_mut()) } - 100;
        let times = [
            libc::timespec {
                tv_sec: old,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: old,
                tv_nsec: 0,
            },
        ];
        let cpath = std::ffi::CString::new(marker.to_str().unwrap()).unwrap();
        unsafe {
            libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0);
        }
        store.touch_lower_usage("b", CacheKind::Builder, None);

        store.maintenance(125_000).unwrap();
        assert!(!tmp.exists(), "stale workspace should be gone");
        assert!(!lower_a.exists(), "oldest lower tree should be evicted");
        assert!(lower_b.exists(), "recent lower tree should stay");
        assert!(store.root_size().unwrap() < 125_000);
    }

    #[test]
    fn step_receipts_distinguish_empty_and_cached_layers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        assert_eq!(store.read_step("a"), None);
        store.write_step("a", None, CacheKind::Application).unwrap();
        assert_eq!(store.read_step("a"), Some(None));
        let layer = Layer {
            diff_id: format!("sha256:{}", "a".repeat(64)),
            digest: format!("sha256:{}", "b".repeat(64)),
            size: 7,
            media_type: MEDIA_TAR_ZSTD.into(),
        };
        store
            .write_step("b", Some(&layer), CacheKind::Application)
            .unwrap();
        assert_eq!(store.read_step("b"), Some(Some(layer)));
    }
}
