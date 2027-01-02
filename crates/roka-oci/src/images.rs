//! Private prepared image store for the mapped runtime daemon.
//!
//! Each object pairs its authenticated transport with a prepared rootfs,
//! keyed by the original configuration digest. Only the mapped daemon writes
//! it. Readers hold a lease on a complete image, never its staging tree.
mod admission;
mod archive;
mod assets;
mod collect;
pub(crate) use collect::allocated;
mod incremental;
mod registry;
mod unpack;

pub use assets::{directory_in_root, open_in_root};
pub use registry::checked_skopeo;
pub use unpack::checked_umoci;

use rustix::{
    fs::{self as sys, Mode, OFlags, RenameFlags},
    process::{getegid, geteuid},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Error, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

type Api<T> = Result<T, String>;

#[derive(Clone)]
pub struct Image {
    /// Canonical sha256: prefix plus config digest.
    pub id: String,
    pub rootfs: PathBuf,
    /// Runtime defaults, retaining Docker extensions such as Healthcheck.
    pub config: Value,
    /// The original OCI image configuration, including rootfs.diff_ids.
    pub manifest: Value,
    source_digest: String,
    allocated_bytes: u64,
    has_transport: bool,
    _lease: Arc<File>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u8,
    source_digest: String,
    allocated_bytes: u64,
    mapping: Mapping,
}

#[derive(Serialize, Deserialize)]
struct Alias {
    version: u8,
    name: String,
    id: String,
}

fn check(ok: bool, message: &'static str) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Error::new(ErrorKind::InvalidData, message))
    }
}

fn parse_id(id: &str) -> io::Result<&str> {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    check(
        hex.len() == 64
            && hex
                .bytes()
                .all(|v| v.is_ascii_hexdigit() && !v.is_ascii_uppercase()),
        "invalid image config ID",
    )?;
    Ok(hex)
}

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> io::Result<T> + Send + 'static) -> Api<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn directory(path: &Path) -> io::Result<File> {
    Ok(sys::open(
        path,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
    )?
    .into())
}

fn private(path: &Path) -> io::Result<File> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let dir = directory(path)?;
    let meta = dir.metadata()?;
    check(
        meta.uid() == geteuid().as_raw() && meta.mode() & 0o077 == 0,
        "image store must be private",
    )?;
    Ok(dir)
}

fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = File::from(sys::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    check(file.metadata()?.is_file(), "invalid image metadata file")?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    check(bytes.len() as u64 <= limit, "oversized image metadata")?;
    Ok(bytes)
}

fn write(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = File::create_new(path)?;
    f.write_all(data)?;
    f.sync_all()
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Mapping {
    uid: String,
    gid: String,
}

fn ranges(map: &str) -> io::Result<Vec<std::ops::Range<u64>>> {
    map.lines()
        .map(|line| {
            let values = line
                .split_ascii_whitespace()
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
                .map_err(Error::other)?;
            let [inner, outer, size] = values[..] else {
                return Err(Error::other("invalid user namespace mapping"));
            };
            check(
                outer > 0 && size > 0 && size <= u32::MAX as u64 && inner <= u32::MAX as u64 - size,
                "unprivileged UID/GID mappings required",
            )?;
            Ok(inner..inner + size)
        })
        .collect()
}

impl Mapping {
    fn current() -> io::Result<Self> {
        let uid = fs::read_to_string("/proc/self/uid_map")?;
        let gid = fs::read_to_string("/proc/self/gid_map")?;
        check(
            geteuid().is_root()
                && getegid().is_root()
                && [&uid, &gid]
                    .into_iter()
                    .all(|map| ranges(map).is_ok_and(|r| r.iter().any(|v| v.contains(&0)))),
            "image store requires mapped root in an unprivileged user namespace",
        )?;
        Ok(Self { uid, gid })
    }
}

// Share a parsed config only while tasks lease its immutable store object.
// Weak references cannot pin images against GC. Always re-resolve aliases,
// validate the mapping and verify the on-disk config before using a hit.
#[derive(Default)]
pub(crate) struct TaskImages(Mutex<HashMap<String, Weak<Image>>>);

impl TaskImages {
    pub(crate) async fn resolve(self: &Arc<Self>, reference: &str) -> Api<Arc<Image>> {
        self.lookup(reference)
            .await?
            .ok_or_else(|| "image not found".into())
    }

    pub(crate) async fn lookup(self: &Arc<Self>, reference: &str) -> Api<Option<Arc<Image>>> {
        let reference = reference.to_owned();
        let cache = self.clone();
        tokio::task::spawn_blocking(move || {
            let store = Store::open()?;
            store.lock.lock_shared()?;
            store.lookup_task(&reference, &cache)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(resolve_error)
    }
}

struct Store {
    aliases: PathBuf,
    objects: PathBuf,
    staging: PathBuf,
    lock: File,
    map: Mapping,
}

impl Store {
    fn open() -> io::Result<Self> {
        Self::at(crate::data_dir().join("images"), Mapping::current()?)
    }

    fn at(base: PathBuf, map: Mapping) -> io::Result<Self> {
        let lock = private(&base)?;
        let aliases = base.join("aliases");
        let objects = base.join("objects");
        let staging = base.join("staging");
        for path in [&aliases, &objects, &staging] {
            private(path)?;
        }
        Ok(Self {
            aliases,
            objects,
            staging,
            lock,
            map,
        })
    }

    fn alias_path(&self, name: &str) -> PathBuf {
        self.aliases.join(sha(name.as_bytes()))
    }

    fn id(&self, reference: &str) -> io::Result<String> {
        if let Ok(hex) = parse_id(reference) {
            return Ok(hex.to_owned());
        }
        let alias: Alias = serde_json::from_slice(&read(&self.alias_path(reference), 8192)?)?;
        check(
            alias.version == 0 && alias.name == reference,
            "invalid image alias",
        )?;
        Ok(parse_id(&alias.id)?.to_owned())
    }

    fn load(&self, reference: &str) -> io::Result<Image> {
        self.load_shared(reference, None).map(Arc::unwrap_or_clone)
    }

    // Called under the store lock. A missing file in an existing image is
    // a store error. Only an absent local tag permits an automatic pull.
    fn lookup_task(&self, reference: &str, cache: &TaskImages) -> io::Result<Option<Arc<Image>>> {
        match self.load_shared(reference, Some(cache)) {
            Ok(image) => Ok(Some(image)),
            Err(e)
                if e.kind() == ErrorKind::NotFound
                    && reference.starts_with(crate::client::TAG_PREFIX)
                    && self
                        .alias_path(reference)
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    fn record(&self, path: &Path) -> io::Result<Record> {
        let record: Record = serde_json::from_slice(&read(&path.join("record.json"), 1 << 20)?)?;
        check(
            record.version <= 1 && record.mapping == self.map,
            "image UID/GID mapping changed, reimport required",
        )?;
        Ok(record)
    }

    fn load_shared(&self, reference: &str, cache: Option<&TaskImages>) -> io::Result<Arc<Image>> {
        let hex = self.id(reference)?;
        let path = self.objects.join(&hex);
        let lease = directory(&path)?;
        lease.lock_shared()?;
        let record = self.record(&path)?;
        let bytes = read(&path.join("config.json"), admission::METADATA)?;
        check(sha(&bytes) == hex, "stored image config digest mismatch")?;
        let rootfs = path.join("rootfs");
        directory(&rootfs)?;
        if let Some(cache) = cache {
            let found = cache.0.lock().unwrap().get(&hex).and_then(Weak::upgrade);
            if let Some(image) = found {
                let old = image._lease.metadata()?;
                let new = lease.metadata()?;
                if old.dev() == new.dev()
                    && old.ino() == new.ino()
                    && image.source_digest == record.source_digest
                    && image.allocated_bytes == record.allocated_bytes
                {
                    return Ok(image);
                }
            }
        }
        let manifest: Value = serde_json::from_slice(&bytes)?;
        let config = if manifest["config"].is_null() {
            json!({})
        } else {
            manifest["config"].clone()
        };
        check(config.is_object(), "invalid OCI image defaults")?;
        let image = Arc::new(Image {
            id: format!("sha256:{hex}"),
            rootfs,
            config,
            manifest,
            source_digest: record.source_digest,
            allocated_bytes: record.allocated_bytes,
            has_transport: record.version == 1,
            _lease: Arc::new(lease),
        });
        if let Some(cache) = cache {
            let mut entries = cache.0.lock().unwrap();
            if entries.len() >= 256 {
                entries.retain(|_, image| image.strong_count() > 0);
            }
            if entries.len() < 256 {
                entries.insert(hex, Arc::downgrade(&image));
            }
        }
        Ok(image)
    }

    fn acquire(&self, reference: &str) -> io::Result<Image> {
        self.lock.lock_shared()?;
        let image = self.load(reference);
        self.lock.unlock()?;
        image
    }

    // A stored image whose verified source manifest matches `digest`
    // already satisfies a pull of that digest. Return its config ID without
    // fetching or unpacking the layout again.
    fn find_pulled(&self, digest: &str, arch: &str) -> io::Result<Option<String>> {
        for entry in fs::read_dir(&self.objects)? {
            let Ok(entry) = entry else { continue };
            let Some(hex) = entry.file_name().into_string().ok() else {
                continue;
            };
            if parse_id(&hex).is_err() || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = self.objects.join(&hex);
            let Ok(record) = self.record(&path) else {
                continue;
            };
            if record.version != 1 || record.source_digest != digest {
                continue;
            }
            let Ok(image) = self.load(&hex) else {
                continue;
            };
            if image.manifest["architecture"].as_str() != Some(arch) {
                continue;
            }
            return Ok(Some(image.id));
        }
        Ok(None)
    }

    fn reuse(&self, id: &str, tag: Option<&str>) -> io::Result<bool> {
        parse_id(id)?;
        // Keep the prepared image leased across any tag change.
        // Missing or pre-export images need import. Corrupt records fail closed.
        let image = match self.acquire(id) {
            Ok(image) => image,
            Err(err)
                if err.kind() == ErrorKind::NotFound
                    && !self.objects.join(parse_id(id)?).try_exists()? =>
            {
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        if !image.has_transport {
            // Upgrade pre-export images once from the original builder layout.
            return Ok(false);
        }
        if let Some(name) = tag {
            check(
                name.starts_with(crate::client::TAG_PREFIX),
                "expected a local tag",
            )?;
            self.alias(id, name)?;
        }
        Ok(true)
    }

    fn alias(&self, source: &str, name: &str) -> io::Result<()> {
        check(
            !name.is_empty()
                && name.len() <= 1024
                && !name.chars().any(char::is_control)
                && parse_id(name).is_err(),
            "invalid private image alias",
        )?;
        self.lock.lock()?;
        let image = self.load(source)?;
        let target = self.alias_path(name);
        // Named CLI tags can follow a rebuild. Pinned deployment aliases
        // remain immutable, and existing tasks hold the original image ID.
        let mutable = name.starts_with(crate::client::TAG_PREFIX);
        if mutable && self.id(name).is_ok_and(|id| id == image.id[7..]) {
            return Ok(());
        }
        if !mutable && target.try_exists()? {
            let previous = self.load(name)?;
            // Equivalent rebuilds can share a Compose fingerprint despite
            // different creation dates and therefore different config IDs.
            check(
                previous.id == image.id || previous.runtime_identity() == image.runtime_identity(),
                "image alias already names another image",
            )?;
            return Ok(());
        }
        let mut temp = tempfile::NamedTempFile::new_in(&self.aliases)?;
        serde_json::to_writer(
            &mut temp,
            &Alias {
                version: 0,
                name: name.into(),
                id: image.id,
            },
        )?;
        temp.as_file().sync_all()?;
        if mutable {
            temp.persist(target).map_err(|e| e.error)?;
        } else {
            temp.persist_noclobber(target).map_err(|e| e.error)?;
        }
        directory(&self.aliases)?.sync_all()
    }

    fn publish(
        &self,
        stage: &Path,
        layout: &Path,
        pin: &str,
        expected: Option<&str>,
    ) -> io::Result<String> {
        self.publish_with(
            stage,
            layout,
            pin,
            expected,
            None,
            incremental::Import::default(),
        )
    }

    fn publish_build(&self, layout: &Path, pin: &str, id: &str) -> io::Result<String> {
        let stage = self.stage()?;
        if !roka_dns::enabled() {
            return self.publish(stage.path(), layout, pin, Some(id));
        }
        self.publish_with(
            stage.path(),
            layout,
            pin,
            Some(id),
            None,
            incremental::Import::local(self),
        )
    }

    fn publish_with(
        &self,
        stage: &Path,
        layout: &Path,
        pin: &str,
        expected: Option<&str>,
        expected_arch: Option<&str>,
        mut import: incremental::Import<'_>,
    ) -> io::Result<String> {
        let synthetic = stage.join("local");
        let (bytes, transport) =
            admission::prepare(layout, &synthetic, pin, &self.map, &mut import)?;
        if let Some(arch) = expected_arch {
            // A single-manifest registry response can ignore --override-arch.
            // Check the verified config before publishing or reusing an image.
            check(
                serde_json::from_slice::<Value>(&bytes)?["architecture"] == arch,
                "pulled image does not match the requested platform",
            )?;
        }
        let hex = sha(&bytes);
        if let Some(id) = expected {
            check(parse_id(id)? == hex, "imported config ID mismatch")?;
        }
        if let Ok(existing) = self.acquire(&hex) {
            if !existing.has_transport {
                self.upgrade_transport(&hex, pin, transport)?;
            }
            return Ok(existing.id);
        }
        let output = stage.join("output");
        private(&output)?;
        let root_bytes = match import.unpack(&synthetic, &output) {
            Ok(bytes) => bytes,
            Err(_) if import.reused() => {
                // Re-admit the same pinned layout in a fresh staging directory.
                // Never publish a partial result or downgrade a validation error.
                drop(transport);
                let fresh = self.stage()?;
                return self.publish_with(
                    fresh.path(),
                    layout,
                    pin,
                    expected,
                    expected_arch,
                    incremental::Import::refresh(self),
                );
            }
            Err(e) => return Err(e),
        };
        // Publish control metadata only after the unpacker's writable bind
        // mount has gone away. An archive entry never supplies a store key.
        fs::hard_link(transport.path().join(&hex), output.join("config.json"))?;
        let allocated_bytes = root_bytes.saturating_add(collect::allocated(transport.path())?);
        fs::rename(transport.path(), output.join("transport"))?;
        write(
            &output.join("record.json"),
            &serde_json::to_vec(&Record {
                version: 1,
                source_digest: pin.into(),
                allocated_bytes,
                mapping: Mapping {
                    uid: self.map.uid.clone(),
                    gid: self.map.gid.clone(),
                },
            })?,
        )?;
        directory(&output)?.sync_all()?;
        self.lock.lock()?;
        let target = self.objects.join(&hex);
        if !target.try_exists()? {
            sys::renameat_with(sys::CWD, &output, sys::CWD, &target, RenameFlags::NOREPLACE)?;
            directory(&self.objects)?.sync_all()?;
            import.remember(&hex, pin);
        }
        self.load(&hex).map(|image| image.id)
    }

    // A lease on the old object keeps the rootfs live. Publish the new record
    // last so a failed or interrupted upgrade can be retried without unpacking.
    fn upgrade_transport(
        &self,
        hex: &str,
        pin: &str,
        transport: tempfile::TempDir,
    ) -> io::Result<()> {
        let path = self.objects.join(hex);
        let bytes = collect::allocated(transport.path())?;
        self.lock.lock()?;
        let mut record = self.record(&path)?;
        if record.version == 1 {
            return Ok(());
        }
        record.version = 1;
        record.allocated_bytes = record.allocated_bytes.saturating_add(bytes);
        record.source_digest = pin.into();
        let mut temp = tempfile::NamedTempFile::new_in(&path)?;
        serde_json::to_writer(&mut temp, &record)?;
        temp.as_file().sync_all()?;
        let target = path.join("transport");
        if target.try_exists()? {
            fs::rename(&target, transport.path().with_extension("interrupted"))?;
        }
        fs::rename(transport.path(), target)?;
        temp.persist(path.join("record.json"))
            .map_err(|e| e.error)?;
        directory(&path)?.sync_all()
    }
}

impl Image {
    fn transport(&self) -> io::Result<(PathBuf, Vec<u8>)> {
        check(
            self.has_transport,
            "this image predates export support. Pull or import it again",
        )?;
        let dir = self.rootfs.with_file_name("transport");
        let raw = read(&dir.join("manifest.json"), admission::METADATA)?;
        check(
            sha(&raw) == parse_id(&self.source_digest)?,
            "stored manifest digest mismatch",
        )?;
        Ok((dir, raw))
    }

    fn runtime_identity(&self) -> Value {
        let m = &self.manifest;
        json!({"Config":self.config,"Os":m["os"],"Architecture":m["architecture"],
            "Variant":m["variant"],"OsVersion":m["os.version"],"OsFeatures":m["os.features"],
            "RootFS":{"Type":"layers","Layers":m["rootfs"]["diff_ids"]}})
    }

    fn inspect(&self) -> Value {
        let mut value = self.runtime_identity();
        value["Id"] = json!(&self.id[7..]);
        value["Digest"] = json!(self.source_digest);
        value["Size"] = json!(self.allocated_bytes);
        value
    }
}

/// Validate an explicit runtime platform before pulling or launching. Native
/// Linux keeps native-only admission. The managed Apple Silicon guest also
/// admits amd64 when its pinned binfmt interpreter is available.
pub fn runtime_architecture(platform: Option<&str>) -> Api<&'static str> {
    let host = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        _ => return Err("unsupported server image architecture".into()),
    };
    let Some(platform) = platform else {
        return Ok(host);
    };
    let arch = match platform {
        "linux/amd64" | "linux/x86_64" | "linux/amd64/v1" => "amd64",
        "linux/arm64" | "linux/aarch64" | "linux/arm64/v8" => "arm64",
        _ => return Err(format!("unsupported image platform {platform}")),
    };
    if arch == host || (host == "arm64" && arch == "amd64" && amd64_guest()) {
        Ok(arch)
    } else {
        Err(format!("image platform must be linux/{host}"))
    }
}

fn amd64_guest() -> bool {
    cfg!(target_arch = "aarch64")
        && roka_dns::enabled()
        && fs::read_to_string("/proc/sys/fs/binfmt_misc/qemu-x86_64").is_ok_and(|s| {
            s.starts_with("enabled\n")
                && s.lines()
                    .any(|l| l.strip_prefix("flags: ").is_some_and(|f| f.contains('F')))
        })
}

pub fn resolve(reference: &str) -> Api<Image> {
    Store::open()
        .and_then(|store| store.acquire(reference))
        .map_err(resolve_error)
}

fn resolve_error(e: io::Error) -> String {
    if e.kind() == ErrorKind::NotFound {
        "image not found".into()
    } else {
        e.to_string()
    }
}

async fn resolve_async(reference: &str) -> Api<Image> {
    let reference = reference.to_owned();
    tokio::task::spawn_blocking(move || resolve(&reference))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn exists(reference: &str) -> bool {
    resolve_async(reference).await.is_ok()
}

pub async fn inspect(reference: &str) -> Api<Value> {
    Ok(resolve_async(reference).await?.inspect())
}

pub(crate) async fn list() -> Api<Vec<crate::protocol::ImageSummary>> {
    blocking(|| Store::open()?.list()).await
}

pub async fn tag(source: &str, alias: &str) -> Api<()> {
    let source = source.to_owned();
    let alias = alias.to_owned();
    blocking(move || Store::open()?.alias(&source, &alias)).await
}

pub(crate) async fn prestage(layout: PathBuf, pin: String, cwd: String, clean: bool) -> Api<()> {
    if roka_dns::enabled() {
        blocking(move || incremental::prestage(&layout, &pin, &cwd, clean)).await?;
    }
    Ok(())
}
pub(crate) async fn reuse(id: String, tag: Option<String>) -> Api<bool> {
    blocking(move || {
        let hit = Store::open()?.reuse(&id, tag.as_deref())?;
        if hit && roka_dns::enabled() {
            incremental::discard();
        }
        Ok(hit)
    })
    .await
}

pub(crate) async fn import_layout(path: PathBuf, manifest: String, id: String) -> Api<String> {
    blocking(move || {
        parse_id(&id)?;
        parse_id(&manifest)?;
        let store = Store::open()?;
        // The builder is an untrusted producer. Use the same size, digest,
        // platform and filesystem checks as a registry image.
        store.publish_build(&path, &manifest, &id)
    })
    .await
}

pub async fn import_archive(path: &Path, id: &str) -> Api<String> {
    import(path, Some(id.to_owned())).await
}

pub(crate) async fn load_archive(path: &Path) -> Api<String> {
    import(path, None).await
}

pub(crate) async fn save(reference: &str) -> Api<File> {
    let reference = reference.to_owned();
    blocking(move || {
        let store = Store::open()?;
        let image = store.acquire(&reference)?;
        archive::save(&image, &store.staging)
    })
    .await
}

async fn import(path: &Path, id: Option<String>) -> Api<String> {
    // Open immediately. The daemon may outlive the client's temporary name.
    let source = File::from(
        sys::open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| e.to_string())?,
    );
    blocking(move || {
        let store = Store::open()?;
        let stage = store.stage()?;
        let layout = stage.path().join("input");
        let pin = archive::convert(source, &layout, id.as_deref())?;
        store.publish(stage.path(), &layout, &pin, id.as_deref())
    })
    .await
}

type Pull = tokio::sync::OnceCell<Api<String>>;

fn in_flight(key: String) -> Arc<Pull> {
    static PULLS: std::sync::LazyLock<Mutex<HashMap<String, Weak<Pull>>>> =
        std::sync::LazyLock::new(Mutex::default);
    let mut pulls = PULLS.lock().unwrap();
    pulls.retain(|_, weak| weak.strong_count() > 0);
    if let Some(cell) = pulls.get(&key).and_then(Weak::upgrade) {
        return cell;
    }
    let cell = Arc::new(Pull::new());
    pulls.insert(key, Arc::downgrade(&cell));
    cell
}

pub async fn pull(reference: &str, platform: Option<&str>) -> Api<String> {
    let (store, stage) = blocking(|| {
        let store = Store::open()?;
        let stage = store.stage()?;
        Ok((store, stage))
    })
    .await?;
    // Resolve each mutable tag independently. Only overlap transfers for the
    // same registry, repository, immutable manifest and architecture.
    let (source, arch) = registry::resolve(reference, platform, stage.path()).await?;
    // A warm pull whose resolved manifest is already stored needs no
    // transfer: compare the pinned source digest first.
    if let Some((_, digest)) = source.rsplit_once('@') {
        let digest = digest.to_owned();
        if let Some(id) = blocking(move || Store::open()?.find_pulled(&digest, arch)).await? {
            return Ok(id);
        }
    }
    let pull = in_flight(format!("{arch}:{source}"));
    pull.get_or_init(|| async move {
        let layout = stage.path().join("registry");
        let pin = registry::copy(&source, arch, &layout).await?;
        blocking(move || {
            store.publish_with(
                stage.path(),
                &layout,
                &pin,
                None,
                Some(arch),
                incremental::Import::default(),
            )
        })
        .await
    })
    .await
    .clone()
}

pub(crate) async fn push(reference: &str, destination: &str) -> Api<String> {
    let reference = reference.to_owned();
    let (image, source, stage) = blocking(move || {
        let store = Store::open()?;
        let image = store.acquire(&reference)?;
        let (source, _) = image.transport()?;
        Ok((image, source, store.stage()?))
    })
    .await?;
    registry::push(&image, &source, destination, stage.path()).await
}

pub async fn copy_assets(reference: &str, source: &str) -> Api<File> {
    let image = resolve_async(reference).await?;
    let source = source.to_owned();
    blocking(move || assets::tar(&image.rootfs, &source)).await
}

pub async fn gc(pins: &[String]) -> Api<()> {
    let pins = pins.to_vec();
    blocking(move || Store::open()?.collect(&pins, None)).await
}

pub(crate) async fn prune(
    pins: Vec<String>,
    keep: Vec<String>,
    apply: bool,
) -> Api<Vec<crate::protocol::PrunableImage>> {
    blocking(move || Store::open()?.prune(&pins, &keep, apply)).await
}

pub async fn remove(reference: &str, pins: &[String]) -> Api<()> {
    let reference = reference.to_owned();
    let pins = pins.to_vec();
    blocking(move || Store::open()?.collect(&pins, Some(&reference))).await
}

#[cfg(test)]
mod tests;
