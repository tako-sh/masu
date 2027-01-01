//! Cache ownership is by digest. A receipt or registry reference owns blobs,
//! a mount or extracted tree owns its directory. Builds pin their live inputs.
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    CACHE_DIRS, CachePrune, CacheUsage, Layer, Store, allocated, free_disk_bytes, min_free_bytes,
    tree_size, validate_digest, write_json_atomic,
};
use crate::Result;
use crate::copy_stream::CopyHint;

const RETIRED: &str = "retired-";
const DEFAULT_LIMIT: u64 = 5 * 1024 * 1024 * 1024;
const RESCAN_INTERVAL: Duration = Duration::from_secs(60);

pub(super) enum Publication<'a> {
    Blob(&'a str),
    Step(Option<&'a Layer>),
}

// A short-lived estimate only controls when to scan. Eviction always
// recomputes ownership and allocated space under the store lock.
#[derive(Serialize, Deserialize)]
struct Sweep {
    at: SystemTime,
    budget: u64,
    remaining: u64,
    // Until a matching receipt owns this publication, a sweep is mandatory.
    // Overlapping publications fall back to a scan instead of keeping a log.
    pending: Option<String>,
}

impl Sweep {
    fn save(&self, path: &Path) -> std::io::Result<()> {
        fs::write(
            path,
            serde_json::to_vec(self).map_err(std::io::Error::other)?,
        )
    }
}

fn budget() -> u64 {
    std::env::var("ROKA_BUILDER_CACHE_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_LIMIT)
}

// In eviction order. Age breaks ties within a class.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CacheKind {
    Application,
    Compilation,
    Dependencies,
    Downloads,
    ExtractedRuntime,
    ExtractedBuilder,
    Runtime,
    Builder,
}

impl CacheKind {
    fn lifetime(self) -> Duration {
        let hours = match self {
            Self::Application => 1,
            Self::Compilation => 6,
            Self::Dependencies | Self::ExtractedRuntime => 12,
            Self::ExtractedBuilder => 24,
            Self::Downloads => 48,
            Self::Runtime => 7 * 24,
            Self::Builder => 14 * 24,
        };
        Duration::from_secs(hours * 3600)
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct BaseRecord {
    pub kind: CacheKind,
    pub manifest_digest: String,
    pub blobs: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct StepRecord {
    kind: CacheKind,
    layer: Option<Layer>,
    // All output COPY layers of one terminal RUN, published atomically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    outputs: Vec<Layer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outputs_id: Option<String>,
    // Only the content receipt owns the blob. A prefix hint may
    // go stale after eviction and does not extend the lifetime of a layer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    copy: Vec<CopyHint>,
}

#[derive(Serialize, Deserialize)]
struct TreeUsage {
    kind: CacheKind,
    bytes: Option<u64>,
}

#[derive(Debug)]
pub(super) struct BuildLease {
    store: Store,
    name: String,
    pins: File,
}

impl BuildLease {
    // All paths are generated store keys. Store relative paths so helpers
    // and concurrent clients can use different aliases for the store root.
    pub(super) fn record(&self, path: &Path) -> Result<()> {
        let relative = path.strip_prefix(&self.store.root).expect("store path");
        (&self.pins).write_all(format!("{}\n", relative.display()).as_bytes())?;
        Ok(())
    }
}

impl Drop for BuildLease {
    fn drop(&mut self) {
        let _ = self.pins.unlock();
        // The rootless helper and its parent share this lease. The parent
        // still pins all intermediate files until it receives the result.
        // Sweep only when the last holder finishes, including on errors.
        if !matches!(self.pins.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
            let _ = self.pins.unlock();
            if let Err(error) = self.store.collect(budget(), true) {
                tracing::warn!("Builder cache collection failed: {error}");
            }
        }
    }
}

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn expired(path: &Path, kind: CacheKind) -> bool {
    path.metadata()
        .and_then(|meta| meta.modified())
        .is_ok_and(|time| time.elapsed().unwrap_or_default() >= kind.lifetime())
}

fn touch(path: &Path) {
    if let Ok(file) = File::open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

impl Store {
    fn lock_file(path: &Path) -> Result<File> {
        Ok(File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?)
    }

    pub(crate) fn begin_build(self) -> Result<Self> {
        // Sweep before the first build following an idle period or low-space
        // failure. Every completion still collects leases and scratch space.
        if !self
            .root
            .join(".maintenance")
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|time| {
                time.elapsed()
                    .is_ok_and(|age| age < CacheKind::Application.lifetime())
            })
            || free_disk_bytes(&self.root).is_some_and(|n| n < 2 * min_free_bytes())
        {
            self.maybe_maintenance();
        }
        let _guard = self.guard_gc()?;
        let lease = tempfile::NamedTempFile::new_in(self.root.join("leases"))?;
        let name = lease
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        lease.keep().map_err(|e| e.error)?;
        self.join_build(name)
    }

    // The parent holds the lease while a rootless helper adds its pins.
    // The helper can only join a lease that already exists in this store.
    pub(crate) fn join_build(mut self, name: String) -> Result<Self> {
        if Path::new(&name).file_name() != Some(name.as_ref()) {
            return Err("Invalid build lease name".into());
        }
        let pins = File::options()
            .read(true)
            .append(true)
            .open(self.root.join("leases").join(&name))?;
        pins.lock_shared()?;
        self.lease = Some(Arc::new(BuildLease {
            store: self.clone(),
            name,
            pins,
        }));
        Ok(self)
    }

    pub(crate) fn lease_name(&self) -> &str {
        &self.lease.as_ref().expect("active build").name
    }

    // A pin is recorded before checking or publishing a path. Collection
    // excludes new pins only during the sweep, never for a RUN or download.
    pub(super) fn guard_gc(&self) -> Result<File> {
        let lock = Self::lock_file(&self.root.join(".lock"))?;
        lock.lock_shared()?;
        Ok(lock)
    }

    pub(crate) fn pin(&self, path: &Path) -> Result<()> {
        if let Some(lease) = &self.lease {
            let _guard = self.guard_gc()?;
            lease.record(path)?;
        }
        Ok(())
    }

    pub(crate) fn pin_blob(&self, digest: &str) -> Result<()> {
        self.pin(&self.blobs_dir().join(validate_digest(digest)?))
    }

    // An export needs the final image only. Release build intermediates,
    // mounts and extracted trees before the potentially long push starts.
    pub(crate) fn retain_output(&self, layers: &[Layer]) -> Result<()> {
        let lease = self.lease.as_ref().expect("active build");
        let _guard = self.guard_gc()?;
        lease.pins.set_len(0)?;
        for layer in layers {
            lease.record(&self.blobs_dir().join(layer.digest_hex()?))?;
        }
        Ok(())
    }

    // OS locks disappear on process death, so interrupted builds never
    // need a timeout or a PID check to reclaim their pins.
    fn active_pins(&self, clean: bool) -> Result<Option<HashSet<PathBuf>>> {
        let mut active = None;
        for entry in fs::read_dir(self.root.join("leases"))? {
            let path = entry?.path();
            let file = File::open(&path)?;
            match file.try_lock() {
                Ok(()) if clean => fs::remove_file(path)?,
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    let pins = active.get_or_insert_with(HashSet::new);
                    pins.extend(fs::read_to_string(path)?.lines().map(|p| self.root.join(p)));
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        Ok(active)
    }

    // After a rootless build, only the helper's user namespace may be able
    // to remove files owned by subordinate UIDs.
    pub(crate) fn retry_retired(&self) {
        let Ok(_guard) = self.guard_gc() else {
            return;
        };
        let Ok(entries) = fs::read_dir(self.root.join("tmp")) else {
            return;
        };
        for entry in entries.flatten() {
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(RETIRED.as_bytes())
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    pub(crate) fn lock_entry(&self, kind: &str, key: &str) -> Result<File> {
        let lock = Self::lock_file(&self.lock_path(&format!("{kind}-{key}")))?;
        lock.lock()?;
        Ok(lock)
    }

    pub(crate) fn lock_cache_mount(&self, key: &str, exclusive: bool) -> Result<File> {
        let lock = Self::lock_file(&self.lock_path(key))?;
        if exclusive {
            lock.lock()?;
        } else {
            lock.lock_shared()?;
        }
        Ok(lock)
    }

    pub(crate) fn read_base(&self, key: &str) -> Option<BaseRecord> {
        let _guard = self.guard_gc().ok()?;
        let path = self.ref_path(key);
        let record: BaseRecord = read(&path)?;
        if expired(&path, record.kind) {
            return None;
        }
        if let Some(lease) = &self.lease {
            // Keep the entire pull usable offline if a sweep runs while
            // the registry client is still parsing the cached manifest.
            for digest in std::iter::once(&record.manifest_digest).chain(&record.blobs) {
                let hex = validate_digest(digest).ok()?;
                lease.record(&self.blobs_dir().join(hex)).ok()?;
            }
        }
        touch(&path);
        Some(record)
    }

    pub(crate) fn write_base(&self, key: &str, record: &BaseRecord) -> Result<()> {
        let _guard = self.guard_gc()?;
        write_json_atomic(&self.ref_path(key), record)
    }

    pub fn read_step(&self, key: &str) -> Option<Option<Layer>> {
        self.read_step_with_usage(key)
            .and_then(|(record, _)| record.outputs.is_empty().then_some(record.layer))
    }

    pub(crate) fn read_outputs(&self, key: &str) -> Option<Vec<Layer>> {
        let (record, _) = self.read_step_with_usage(key)?;
        // Bind the whole ordered group to this RUN and these copy
        // instructions. A misplaced or partially stale receipt is a miss.
        let id = record.outputs_id?;
        (record.layer.is_none()
            && !record.outputs.is_empty()
            && id == Store::json_cache_key(&serde_json::json!([key, record.outputs])))
        .then_some(record.outputs)
    }

    pub(crate) fn write_outputs(&self, key: &str, layers: &[Layer]) -> Result<()> {
        self.write_record(
            key,
            StepRecord {
                kind: CacheKind::Application,
                layer: None,
                outputs: layers.to_vec(),
                outputs_id: Some(Store::json_cache_key(&serde_json::json!([key, layers]))),
                copy: Vec::new(),
            },
        )
    }

    pub(crate) fn read_copy_destination(&self, key: &str) -> Option<(SystemTime, Vec<CopyHint>)> {
        let (record, used) = self.read_step_with_usage(key)?;
        (record.layer.is_none() && record.outputs.is_empty()).then_some((used, record.copy))
    }

    fn read_step_with_usage(&self, key: &str) -> Option<(StepRecord, SystemTime)> {
        // Pin the result in the same critical section as the lookup. A
        // concurrent sweep may then evict the receipt without racing reuse.
        let _guard = self.guard_gc().ok()?;
        let path = self.step_path(key);
        let record: StepRecord = read(&path)?;
        let used = path.metadata().ok()?.modified().ok()?;
        if used.elapsed().unwrap_or_default() >= record.kind.lifetime() {
            return None;
        }
        if let Some(lease) = &self.lease {
            for layer in record.layer.iter().chain(&record.outputs) {
                lease
                    .record(&self.blobs_dir().join(layer.digest_hex().ok()?))
                    .ok()?;
            }
        }
        touch(&path);
        Some((record, used))
    }

    pub(crate) fn write_step(
        &self,
        key: &str,
        layer: Option<&Layer>,
        kind: CacheKind,
    ) -> Result<()> {
        self.write_record(
            key,
            StepRecord {
                kind,
                layer: layer.cloned(),
                outputs: Vec::new(),
                outputs_id: None,
                copy: Vec::new(),
            },
        )
    }

    pub(crate) fn write_copy_destination(&self, key: &str, copy: Vec<CopyHint>) -> Result<()> {
        self.write_record(
            key,
            StepRecord {
                kind: CacheKind::Application,
                layer: None,
                outputs: Vec::new(),
                outputs_id: None,
                copy,
            },
        )
    }

    fn write_record(&self, key: &str, record: StepRecord) -> Result<()> {
        let path = self.step_path(key);
        let guard = self.guard_gc()?;
        write_json_atomic(&path, &record)?;
        drop(guard);
        let bytes = path.metadata().map(|m| allocated(&m)).unwrap_or(u64::MAX);
        self.account_publication(bytes, Publication::Step(record.layer.as_ref()))?;
        Ok(())
    }

    // The marker is only a scheduling hint. Count the entire allocation of
    // each replacement without subtracting guessed savings. If a layer is
    // uncached, failed, or still being published, collect it normally.
    pub(super) fn account_publication(&self, bytes: u64, item: Publication<'_>) -> Result<File> {
        let lock = Self::lock_file(&self.root.join(".lock"))?;
        lock.lock()?;
        let marker = self.root.join(".maintenance");
        if let Some(mut sweep) = read::<Sweep>(&marker)
            && sweep.remaining > 0
        {
            match item {
                Publication::Blob(digest) => {
                    if sweep.pending.replace(digest.to_owned()).is_some() {
                        sweep.remaining = 0;
                    }
                }
                Publication::Step(Some(layer)) if sweep.pending.as_ref() == Some(&layer.digest) => {
                    sweep.pending = None;
                }
                Publication::Step(_) => {}
            }
            sweep.remaining = sweep.remaining.saturating_sub(bytes);
            sweep.save(&marker)?;
        }
        Ok(lock)
    }

    // Called with the per-base lock held. Keep oversized trees private so
    // they can be used directly without allocating a second writable copy.
    pub(crate) fn publish_lower(&self, key: &str, kind: CacheKind, path: &Path) -> Result<bool> {
        let Ok(bytes) = tree_size(path) else {
            return Ok(false);
        };
        if bytes > budget().saturating_mul(3) / 5
            || free_disk_bytes(path)
                .is_some_and(|free| free < bytes.saturating_add(min_free_bytes()))
        {
            return Ok(false);
        }
        fs::rename(path, self.lower_path(key))?;
        self.touch_lower_usage(key, kind, Some(bytes));
        Ok(true)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn inspect_delta(&self, path: &Path) -> Option<(u64, Vec<Vec<PathBuf>>)> {
        use std::os::unix::fs::MetadataExt;
        let mut groups = HashMap::new();
        let bytes = super::measure_tree(path, |file, meta| {
            groups
                .entry((meta.dev(), meta.ino(), meta.nlink()))
                .or_insert_with(Vec::new)
                .push(file.strip_prefix(path).unwrap().to_owned());
        })
        .ok()?;
        if bytes > budget() / 5
            || free_disk_bytes(path)
                .is_none_or(|free| free < bytes.saturating_add(min_free_bytes()))
            || groups.iter().any(|((_, _, n), v)| *n != v.len() as u64)
        {
            return None;
        }
        Some((bytes, groups.into_values().collect()))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn publish_delta(&self, key: &str, path: &Path, bytes: u64) -> Result<()> {
        fs::rename(path, self.lower_path(key))?;
        self.touch_lower_usage(key, CacheKind::Application, Some(bytes));
        Ok(())
    }

    pub(crate) fn touch_lower_usage(&self, key: &str, kind: CacheKind, bytes: Option<u64>) {
        // A tree is disposable even when its compressed layers are valuable.
        let kind = match kind {
            CacheKind::Builder => CacheKind::ExtractedBuilder,
            CacheKind::Runtime => CacheKind::ExtractedRuntime,
            kind => kind,
        };
        let marker = self.usage_marker("lower", key);
        let usage = read::<TreeUsage>(&marker);
        if bytes.is_none() && usage.as_ref().is_some_and(|u| u.kind >= kind) {
            touch(&marker);
        } else {
            let bytes = bytes.or_else(|| usage.and_then(|u| u.bytes));
            let _ = write_json_atomic(&marker, &TreeUsage { kind, bytes });
        }
    }

    pub(crate) fn touch_cache_usage(&self, key: &str, kind: CacheKind) {
        // A writable mount can grow during this RUN. Measure it on the next
        // collection, and reuse that measurement while the mount stays idle.
        let _ = write_json_atomic(
            &self.usage_marker("cache-mounts", key),
            &TreeUsage { kind, bytes: None },
        );
    }

    pub fn maybe_maintenance(&self) {
        if let Err(error) = self.maintenance(budget()) {
            tracing::warn!("Builder cache collection failed: {error}");
        }
    }

    pub fn maintenance(&self, max_bytes: u64) -> Result<()> {
        self.collect(max_bytes, false)
    }

    // Entry::remove detaches a tree before attempting recursive deletion.
    // Only a later helper may have permission to finish that deletion.
    fn retired_cache_size(&self) -> Result<(u64, bool)> {
        let mut bytes = 0u64;
        let mut unreadable = false;
        for entry in fs::read_dir(self.root.join("tmp"))? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(suffix) = name.as_encoded_bytes().strip_prefix(RETIRED.as_bytes()) else {
                continue;
            };
            // clean_scratch also retires abandoned build workspaces.
            if suffix.starts_with(b"build-") || !entry.file_type()?.is_dir() {
                continue;
            }
            match tree_size(&entry.path()) {
                Ok(size) => bytes = bytes.saturating_add(size),
                // Only a helper may be able to inspect this tree. Do not
                // prevent cleanup of unrelated entries or the helper retry.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => unreadable = true,
                Err(e) => return Err(e.into()),
            }
        }
        Ok((bytes, unreadable))
    }

    /// Measurable blocks allocated to live and retired cache entries, in bytes.
    pub fn root_size(&self) -> Result<u64> {
        Ok(self
            .live_cache_size()?
            .saturating_add(self.retired_cache_size()?.0))
    }

    /// Preview a zero-budget collection without retiring leases, changing
    /// timestamps or refreshing usage markers. No scan runs on cache hits.
    pub fn cache_usage(&self) -> Result<CacheUsage> {
        let _guard = self.exclusive_gc()?;
        let active = self.active_pins(false)?;
        let live = self.live_cache_size()?;
        let mut retained = 0u64;
        for kind in CACHE_DIRS {
            let dir = self.root.join(kind);
            retained = retained.saturating_add(allocated(&dir.metadata()?));
            // At zero budget every receipt is disposable. Live leases pin
            // their inputs directly, including a mount's accounting file.
            let Some(pins) = &active else { continue };
            if matches!(kind, "refs" | "steps") {
                continue;
            }
            for item in fs::read_dir(dir)? {
                let path = item?.path();
                let held = if kind == "blobs/sha256" {
                    path.file_name()
                        .is_some_and(|s| s.as_encoded_bytes().starts_with(b"."))
                } else {
                    path.extension().is_some_and(|s| s == "used")
                        && pins.contains(&path.with_extension(""))
                };
                if held || pins.contains(&path) {
                    retained = retained.saturating_add(tree_size(&path)?);
                }
            }
        }
        Ok(CacheUsage {
            allocated_bytes: live.saturating_add(self.retired_cache_size()?.0),
            reclaimable_bytes: live.saturating_sub(retained),
        })
    }

    /// Recheck live build and export leases, collect unused cache entries,
    /// and return the measured decrease in allocated cache bytes.
    pub fn prune_cache(&self) -> Result<u64> {
        Ok(self.prune_cache_report()?.removed_bytes)
    }

    /// Prune unused cache entries and report any outstanding deletions.
    pub fn prune_cache_report(&self) -> Result<CachePrune> {
        let _guard = self.exclusive_gc()?;
        let before = self.root_size()?;
        self.collect_locked(0, false)?;
        let (pending_bytes, pending_unreadable) = self.retired_cache_size()?;
        let after = self.live_cache_size()?.saturating_add(pending_bytes);
        Ok(CachePrune {
            removed_bytes: before.saturating_sub(after),
            pending_bytes,
            pending_unreadable,
        })
    }

    // New step receipts debit the available headroom without extending
    // the deadline. Other publications still trigger a complete sweep.
    fn recently_collected(&self, max_bytes: u64) -> bool {
        let marker = self.root.join(".maintenance");
        let Some(sweep) = read::<Sweep>(&marker) else {
            return false;
        };
        let Ok(updated) = marker.metadata().and_then(|m| m.modified()) else {
            return false;
        };
        sweep.budget == max_bytes
            && sweep.pending.is_none()
            && sweep.remaining > 0
            && sweep.at.elapsed().is_ok_and(|age| age < RESCAN_INTERVAL)
            && updated.elapsed().is_ok_and(|age| age < RESCAN_INTERVAL)
            && ["refs", "lower", "cache-mounts"].iter().all(|dir| {
                self.root
                    .join(dir)
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|changed| changed < sweep.at)
            })
            && free_disk_bytes(&self.root).is_some_and(|n| n >= 2 * min_free_bytes())
    }

    fn exclusive_gc(&self) -> Result<File> {
        let lock = Self::lock_file(&self.root.join(".lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    fn collect(&self, max_bytes: u64, allow_defer: bool) -> Result<()> {
        let _guard = self.exclusive_gc()?;
        self.collect_locked(max_bytes, allow_defer)
    }

    fn collect_locked(&self, max_bytes: u64, allow_defer: bool) -> Result<()> {
        let active = self.active_pins(true)?;
        let idle = active.is_none();
        let pins = active.unwrap_or_default();
        self.clean_scratch(idle, &pins)?;
        // Other leases alone do not require a sweep. Always collect pins
        // and scratch above, even while deferring the ownership scan.
        if allow_defer && self.recently_collected(max_bytes) {
            return Ok(());
        }
        let mut entries = self.entries(&pins)?;
        let mut owners = HashMap::<String, usize>::new();
        let mut total = 0u64;
        for entry in &entries {
            total = total.saturating_add(entry.bytes);
            for hex in &entry.blobs {
                *owners.entry(hex.clone()).or_default() += 1;
            }
        }
        for item in fs::read_dir(self.blobs_dir())? {
            let file = item?;
            let name = file.file_name();
            // A download or compressor can be writing a temporary blob.
            if !idle && name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            if !file.file_type()?.is_file() {
                continue;
            }
            if pins.contains(&file.path()) {
                *owners
                    .entry(name.to_string_lossy().into_owned())
                    .or_default() += 1;
            }
            let size = allocated(&file.metadata()?);
            if owners.contains_key(name.to_string_lossy().as_ref())
                || fs::remove_file(file.path()).is_err()
            {
                total = total.saturating_add(size);
            }
        }
        let pressure = self.evict(&mut entries, owners, total, max_bytes);
        // Never defer the next sweep if the current one retained pinned
        // blobs or was under pressure. Empty markers from old versions
        // also force a full sweep.
        let marker = self.root.join(".maintenance");
        if idle && !pressure {
            Sweep {
                at: SystemTime::now(),
                budget: max_bytes,
                remaining: (max_bytes.saturating_mul(4) / 5).saturating_sub(total),
                pending: None,
            }
            .save(&marker)?;
        } else {
            fs::write(marker, [])?;
        }
        Ok(())
    }

    fn clean_scratch(&self, idle: bool, pins: &HashSet<PathBuf>) -> Result<()> {
        for dir in ["tmp", "locks"] {
            // Replacing a lock inode could let a new caller bypass waiters.
            if !idle && dir == "locks" {
                continue;
            }
            for item in fs::read_dir(self.root.join(dir))? {
                let entry = item?;
                if pins.contains(&entry.path()) {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    if fs::remove_dir_all(entry.path()).is_err()
                        && dir == "tmp"
                        && let Some(name) = entry.file_name().to_str()
                        && name.starts_with("build-")
                    {
                        let _ = fs::rename(
                            entry.path(),
                            entry.path().with_file_name(format!("{RETIRED}{name}")),
                        );
                    }
                } else if idle {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }

    fn evict(
        &self,
        entries: &mut [Entry],
        mut owners: HashMap<String, usize>,
        mut total: u64,
        max_bytes: u64,
    ) -> bool {
        let now = SystemTime::now();
        let expired = |entry: &Entry| {
            now.duration_since(entry.used).unwrap_or_default() >= entry.kind.lifetime()
        };
        entries.sort_by_key(|entry| (!expired(entry), entry.kind, entry.used));
        let low_space =
            (2 * min_free_bytes()).saturating_sub(free_disk_bytes(&self.root).unwrap_or(u64::MAX));
        let pressure = total >= max_bytes.saturating_mul(4) / 5 || low_space > 0;
        let target = if pressure {
            (max_bytes.saturating_mul(3) / 5).min(total.saturating_sub(low_space))
        } else {
            total
        };
        for entry in entries {
            if !expired(entry) && total <= target {
                break;
            }
            if !entry.remove(&self.root.join("tmp")) {
                continue;
            }
            total = total.saturating_sub(entry.bytes);
            for hex in &entry.blobs {
                let count = owners.get_mut(hex).expect("counted receipt");
                *count -= 1;
                if *count == 0 {
                    let path = self.blobs_dir().join(hex);
                    if let Ok(meta) = path.metadata()
                        && fs::remove_file(path).is_ok()
                    {
                        total = total.saturating_sub(allocated(&meta));
                    }
                }
            }
        }
        pressure
    }

    fn entries(&self, pins: &HashSet<PathBuf>) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for dir in ["steps", "refs"] {
            for item in fs::read_dir(self.root.join(dir))? {
                let path = item?.path();
                let meta = path.symlink_metadata()?;
                if !meta.is_file() {
                    continue;
                }
                let record = if dir == "steps" {
                    read::<StepRecord>(&path).map(|record| {
                        (
                            record.kind,
                            record
                                .layer
                                .into_iter()
                                .chain(record.outputs)
                                .map(|layer| layer.digest)
                                .collect(),
                        )
                    })
                } else {
                    read::<BaseRecord>(&path).map(|mut record| {
                        record.blobs.push(record.manifest_digest);
                        (record.kind, record.blobs)
                    })
                };
                let Some((kind, digests)) = record else {
                    let _ = fs::remove_file(path);
                    continue;
                };
                let blobs = digests
                    .iter()
                    .filter_map(|digest| validate_digest(digest).ok().map(str::to_owned))
                    .collect();
                entries.push(Entry {
                    path,
                    marker: None,
                    kind,
                    used: meta.modified()?,
                    bytes: allocated(&meta),
                    blobs,
                });
            }
        }
        for dir in ["lower", "cache-mounts"] {
            for item in fs::read_dir(self.root.join(dir))? {
                let item = item?;
                if !item.file_type()?.is_dir() {
                    continue;
                }
                let path = item.path();
                if pins.contains(&path) {
                    continue;
                }
                let marker = self.usage_marker(dir, &item.file_name().to_string_lossy());
                let mut used = marker.metadata().or_else(|_| path.metadata())?.modified()?;
                let mut usage = read::<TreeUsage>(&marker).unwrap_or(TreeUsage {
                    kind: CacheKind::Application,
                    bytes: None,
                });
                let bytes = match usage.bytes {
                    Some(bytes) => bytes,
                    None if let Ok(size) = tree_size(&path) => {
                        usage.bytes = Some(size);
                        write_json_atomic(&marker, &usage)?;
                        File::open(&marker)?.set_modified(used)?;
                        size
                    }
                    // An unreadable subtree must not block collection of
                    // the rest of the store or be cached as zero bytes.
                    None => {
                        used = SystemTime::UNIX_EPOCH;
                        0
                    }
                };
                let bytes = bytes
                    .saturating_add(marker.metadata().map(|m| allocated(&m)).unwrap_or_default());
                entries.push(Entry {
                    path,
                    marker: Some(marker),
                    kind: usage.kind,
                    used,
                    bytes,
                    blobs: Vec::new(),
                });
            }
        }
        Ok(entries)
    }
}

struct Entry {
    path: PathBuf,
    marker: Option<PathBuf>,
    kind: CacheKind,
    used: SystemTime,
    bytes: u64,
    blobs: Vec<String>,
}

impl Entry {
    fn remove(&self, tmp: &Path) -> bool {
        if let Some(marker) = &self.marker {
            // Detach first. An interrupted recursive delete must never leave
            // a partially populated lower directory available to the next RUN.
            let Ok(trash) = tempfile::Builder::new().prefix(RETIRED).tempdir_in(tmp) else {
                return false;
            };
            if fs::rename(&self.path, trash.path().join("retired")).is_err() {
                return false;
            }
            let _ = fs::remove_file(marker);
            trash.close().is_ok()
        } else {
            fs::remove_file(&self.path).is_ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(store: &Store, value: u8) -> Layer {
        let (digest, size) = store.put_blob_bytes(&[value; 8192]).unwrap();
        Layer {
            diff_id: digest.clone(),
            digest,
            size,
            media_type: super::super::MEDIA_TAR.into(),
        }
    }

    fn age(path: &Path, hours: u64) {
        File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(hours * 3600))
            .unwrap();
    }

    // Trigger the 80% high-water mark from measured usage so these tests
    // work with different filesystem block sizes and directory layouts.
    fn collect_under_pressure(store: &Store) {
        let entries = store.entries(&HashSet::new()).unwrap();
        let records: u64 = entries.iter().map(|e| e.bytes).sum();
        let digests: HashSet<_> = entries.iter().flat_map(|e| &e.blobs).collect();
        let blobs: u64 = digests
            .into_iter()
            .map(|d| allocated(&store.blobs_dir().join(d).metadata().unwrap()))
            .sum();
        store.maintenance((records + blobs) * 5 / 4).unwrap();
    }

    #[test]
    fn output_groups_are_ordered_pinned_and_evicted_together() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let layers = vec![layer(&store, 1), layer(&store, 2)];
        store.write_outputs("a", &layers).unwrap();
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(layers.iter().all(|l| store.verify_blob(l)));
        assert_eq!(store.read_outputs("a").as_ref(), Some(&layers));
        assert!(store.read_step("a").is_none());
        assert!(store.read_copy_destination("a").is_none());

        fs::copy(store.step_path("a"), store.step_path("b")).unwrap();
        assert!(store.read_outputs("b").is_none());
        let mut record: StepRecord = read(&store.step_path("b")).unwrap();
        record.outputs.reverse();
        store.write_record("a", record).unwrap();
        assert!(store.read_outputs("a").is_none());

        store.write_outputs("a", &layers).unwrap();
        let live = store.clone().begin_build().unwrap();
        assert_eq!(live.read_outputs("a").unwrap(), layers);
        store.maintenance(0).unwrap();
        assert!(layers.iter().all(|l| store.blob_exists(l)));
        drop(live);
        store.maintenance(0).unwrap();
        assert!(layers.iter().all(|l| !store.blob_exists(l)));
    }

    #[test]
    fn copy_hints_are_optional_and_do_not_pin_layers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let path = store.step_path("dest");
        fs::write(&path, br#"{"kind":"Application","layer":null}"#).unwrap();
        let (_, mut hints) = store.read_copy_destination("dest").unwrap();
        assert!(hints.is_empty());

        let blob = layer(&store, 42);
        CopyHint {
            digest: blob.digest.clone(),
            checkpoints: vec![42, 7],
        }
        .remember(&mut hints);
        store.write_copy_destination("dest", hints).unwrap();
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.blob_exists(&blob));
        let (_, hints) = store.read_copy_destination("dest").unwrap();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].checkpoints, [42, 7]);
    }

    #[test]
    fn deferred_collection_still_cleans_scratch_and_checks_budget() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().into()).unwrap();
        let marker = root.path().join(".maintenance");
        store
            .write_step("old", None, CacheKind::Application)
            .unwrap();
        store.maintenance(DEFAULT_LIMIT).unwrap();
        // Make ordering deterministic even on a coarse filesystem.
        for dir in ["steps", "refs", "lower", "cache-mounts", "blobs/sha256"] {
            age(&root.path().join(dir), 1);
        }
        age(&store.step_path("old"), 2);
        let tmp = root.path().join("tmp/abandoned");
        fs::write(&tmp, "").unwrap();
        assert!(!store.recently_collected(DEFAULT_LIMIT / 2));
        assert!(store.recently_collected(DEFAULT_LIMIT));
        store.collect(DEFAULT_LIMIT, true).unwrap();
        assert!(!tmp.exists());
        assert!(store.step_path("old").exists());
        assert!(store.read_step("old").is_none());

        // An unclaimed blob requires collection even within the interval.
        let orphan = layer(&store, 3);
        assert!(!store.recently_collected(DEFAULT_LIMIT));
        store.collect(DEFAULT_LIMIT, true).unwrap();
        assert!(!store.blob_exists(&orphan));
        assert!(!store.step_path("old").exists());
        age(&marker, 1);
        assert!(!store.recently_collected(DEFAULT_LIMIT));
    }

    #[test]
    fn small_edits_share_a_sweep_until_the_original_deadline_or_high_water_mark() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().into()).unwrap();
        let marker = store.root.join(".maintenance");
        store
            .write_step("old", None, CacheKind::Application)
            .unwrap();
        store.maintenance(DEFAULT_LIMIT).unwrap();
        let before = read::<Sweep>(&marker).unwrap();
        age(&store.step_path("old"), 2);
        let writer = store.clone().begin_build().unwrap();
        let blob = layer(&writer, 7);
        writer
            .write_step("new", Some(&blob), CacheKind::Application)
            .unwrap();
        drop(writer);
        let mut after = read::<Sweep>(&marker).unwrap();
        assert_eq!(before.at, after.at);
        assert!(store.step_path("old").exists());
        let bytes = allocated(&store.step_path("new").metadata().unwrap())
            + allocated(&store.blob_path(&blob.digest).metadata().unwrap());
        assert_eq!(before.remaining - after.remaining, bytes);
        // Replacing an existing receipt must also consume headroom.
        after.remaining = allocated(&store.step_path("new").metadata().unwrap());
        after.save(&marker).unwrap();
        let writer = store.clone().begin_build().unwrap();
        writer
            .write_step("new", Some(&blob), CacheKind::Application)
            .unwrap();
        assert!(!store.recently_collected(DEFAULT_LIMIT));
        drop(writer);
        assert!(!store.step_path("old").exists());
        assert!(store.blob_exists(&blob));
        after.remaining = DEFAULT_LIMIT;
        after.at = SystemTime::now() - RESCAN_INTERVAL;
        after.save(&marker).unwrap();
        assert!(!store.recently_collected(DEFAULT_LIMIT));
        for invalid in ["", "1234", "{"] {
            fs::write(&marker, invalid).unwrap();
            assert!(!store.recently_collected(DEFAULT_LIMIT));
        }
    }

    #[test]
    fn an_owned_step_cannot_hide_an_unclaimed_blob() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().into()).unwrap();
        for _ in 0..3 {
            let writer = store.clone().begin_build().unwrap();
            let orphan = layer(&writer, 1);
            let owned = layer(&writer, 2);
            writer
                .write_step("cached", Some(&owned), CacheKind::Application)
                .unwrap();
            assert!(!store.recently_collected(DEFAULT_LIMIT));
            drop(writer);
            assert!(!store.blob_exists(&orphan));
            assert!(store.blob_exists(&owned));
        }
    }

    #[test]
    fn a_waiting_peer_does_not_force_a_full_scan_on_every_hit() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().into()).unwrap();
        store
            .write_step("old", None, CacheKind::Application)
            .unwrap();
        store.maintenance(DEFAULT_LIMIT).unwrap();
        for dir in ["steps", "refs", "lower", "cache-mounts", "blobs/sha256"] {
            age(&root.path().join(dir), 1);
        }
        // A full scan would remove this expired, unrelated receipt.
        age(&store.step_path("old"), 2);
        let peer = store.clone().begin_build().unwrap();
        for _ in 0..2 {
            drop(store.clone().begin_build().unwrap());
            assert!(store.step_path("old").exists());
            assert_eq!(fs::read_dir(root.path().join("leases")).unwrap().count(), 1);
        }
        let pinned = layer(&peer, 1);
        drop(store.clone().begin_build().unwrap());
        assert!(!store.step_path("old").exists());
        assert!(store.blob_exists(&pinned));
        drop(peer);
        assert!(!store.blob_exists(&pinned));
    }

    #[test]
    fn pressure_or_live_pins_force_another_full_sweep() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().into()).unwrap();
        let marker = root.path().join(".maintenance");
        store.maintenance(0).unwrap();
        assert!(fs::read(&marker).unwrap().is_empty());
        let other = store.clone().begin_build().unwrap();
        let pinned = layer(&other, 1);
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(fs::read(&marker).unwrap().is_empty());
        assert!(store.blob_exists(&pinned));
        drop(other);
        assert!(!store.blob_exists(&pinned));
    }

    #[test]
    fn hits_refresh_idle_time_and_shared_blobs_survive_one_expired_owner() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let shared = layer(&store, 1);
        for (key, kind) in [
            ("old", CacheKind::Application),
            ("hot", CacheKind::Application),
            ("deps", CacheKind::Dependencies),
        ] {
            store.write_step(key, Some(&shared), kind).unwrap();
            if key != "hot" {
                age(&store.step_path(key), 2);
            }
        }
        let past = SystemTime::now() - Duration::from_secs(3500);
        File::open(store.step_path("hot"))
            .unwrap()
            .set_modified(past)
            .unwrap();
        assert_eq!(store.read_step("hot"), Some(Some(shared.clone())));
        assert!(
            store
                .step_path("hot")
                .metadata()
                .unwrap()
                .modified()
                .unwrap()
                > past
        );
        assert_eq!(store.read_step("old"), None);
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert_eq!(store.read_step("old"), None);
        assert!(store.step_path("hot").exists());
        assert!(store.step_path("deps").exists());
        assert!(store.blob_exists(&shared));
        age(&store.step_path("hot"), 2);
        age(&store.step_path("deps"), 13);
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.blob_exists(&shared));
    }

    #[test]
    fn pressure_prefers_builder_and_clears_orphans_without_a_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let base = layer(&store, 1);
        let deps = layer(&store, 2);
        let app = layer(&store, 3);
        let orphan = layer(&store, 4);
        let manifest = store.put_blob_bytes(b"manifest").unwrap().0;
        store
            .write_base(
                "base",
                &BaseRecord {
                    kind: CacheKind::Builder,
                    manifest_digest: manifest.clone(),
                    blobs: vec![base.digest.clone()],
                },
            )
            .unwrap();
        age(&store.ref_path("base"), 24);
        store
            .write_step("deps", Some(&deps), CacheKind::Dependencies)
            .unwrap();
        store
            .write_step("app", Some(&app), CacheKind::Application)
            .unwrap();
        collect_under_pressure(&store);
        assert!(store.blob_exists(&base));
        assert!(store.blob_exists(&deps));
        assert!(!store.blob_exists(&app));
        assert!(!store.blob_exists(&orphan));
        collect_under_pressure(&store);
        assert!(store.blob_exists(&base));
        assert!(!store.blob_exists(&deps));
        store.maintenance(0).unwrap();
        assert!(!store.blob_exists(&base));
        assert!(!store.blob_path(&manifest).exists());
    }

    #[test]
    fn extracted_and_compressed_bases_expire_independently() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let shared = layer(&store, 1);
        for (key, kind) in [
            ("runtime", CacheKind::Runtime),
            ("builder", CacheKind::Builder),
        ] {
            let manifest = store.put_blob_bytes(key.as_bytes()).unwrap().0;
            store
                .write_base(
                    key,
                    &BaseRecord {
                        kind,
                        manifest_digest: manifest,
                        blobs: vec![shared.digest.clone()],
                    },
                )
                .unwrap();
            fs::create_dir(store.lower_path(key)).unwrap();
            store.touch_lower_usage(key, kind, None);
            age(&store.usage_marker("lower", key), 13);
            age(&store.ref_path(key), 13);
        }
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.lower_path("runtime").exists());
        assert!(store.lower_path("builder").exists());
        assert!(store.ref_path("runtime").exists());
        age(&store.usage_marker("lower", "builder"), 25);
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.lower_path("builder").exists());
        assert!(store.ref_path("builder").exists());
        assert!(store.blob_exists(&shared));
        for key in ["runtime", "builder"] {
            age(&store.ref_path(key), 7 * 24 + 1);
        }
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.ref_path("runtime").exists());
        assert!(store.ref_path("builder").exists());
        assert!(store.blob_exists(&shared));
        age(&store.ref_path("builder"), 14 * 24 + 1);
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.blob_exists(&shared));
    }

    #[test]
    fn pressure_reclaims_extractions_before_older_compressed_layers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let blob = layer(&store, 1);
        store
            .write_base(
                "runtime",
                &BaseRecord {
                    kind: CacheKind::Runtime,
                    manifest_digest: store.put_blob_bytes(b"manifest").unwrap().0,
                    blobs: vec![blob.digest.clone()],
                },
            )
            .unwrap();
        age(&store.ref_path("runtime"), 72);
        for (key, kind) in [
            ("runtime", CacheKind::Runtime),
            ("builder", CacheKind::Builder),
        ] {
            let tree = tempfile::tempdir_in(dir.path()).unwrap();
            fs::write(tree.path().join("data"), [1; 8192]).unwrap();
            assert!(store.publish_lower(key, kind, tree.path()).unwrap());
        }
        store.touch_lower_usage("builder", CacheKind::Runtime, None);
        // Each pass should remove one tree.
        collect_under_pressure(&store);
        assert!(!store.lower_path("runtime").exists());
        assert!(store.lower_path("builder").exists());
        assert!(store.blob_exists(&blob));
        collect_under_pressure(&store);
        assert!(!store.lower_path("builder").exists());
        assert!(store.blob_exists(&blob));
    }

    #[test]
    fn mutable_mounts_are_remeasured_and_expire_before_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        for (key, kind) in [
            ("go", CacheKind::Compilation),
            ("npm", CacheKind::Downloads),
        ] {
            fs::create_dir(store.cache_mount_path(key)).unwrap();
            store.touch_cache_usage(key, kind);
            age(&store.usage_marker("cache-mounts", key), 7);
        }
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.cache_mount_path("go").exists());
        assert!(store.cache_mount_path("npm").exists());
        store.touch_cache_usage("npm", CacheKind::Downloads);
        fs::write(store.cache_mount_path("npm").join("file"), [0; 1024]).unwrap();
        store.maintenance(1000).unwrap();
        assert!(!store.cache_mount_path("npm").exists());
    }

    #[test]
    fn a_helper_and_export_only_protect_their_live_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let parent = store.clone().begin_build().unwrap();
        let helper = store
            .clone()
            .join_build(parent.lease_name().to_owned())
            .unwrap();
        let output = layer(&helper, 1);
        let intermediate = layer(&helper, 2);
        let lower = helper.lower_path("base");
        let mount = helper.cache_mount_path("deps");
        for path in [&lower, &mount] {
            helper.pin(path).unwrap();
            fs::create_dir(path).unwrap();
        }
        let temp = tempfile::NamedTempFile::new_in(store.blobs_dir()).unwrap();
        let workspace = helper.workdir().unwrap();
        let abandoned = store.root.join("tmp/build-abandoned");
        fs::create_dir(&abandoned).unwrap();
        let unrelated = layer(&store, 3);
        store
            .write_step("unrelated", Some(&unrelated), CacheKind::Dependencies)
            .unwrap();
        store.maintenance(0).unwrap();
        assert!(!store.blob_exists(&unrelated));
        assert!(store.blob_exists(&intermediate));
        assert!(lower.exists() && mount.exists());
        assert!(workspace.path().exists() && temp.path().exists());
        assert!(!abandoned.exists());
        drop(workspace);
        drop(helper);
        assert!(store.blob_exists(&output));
        parent.retain_output(std::slice::from_ref(&output)).unwrap();
        store.maintenance(0).unwrap();
        assert!(store.blob_exists(&output));
        assert!(!store.blob_exists(&intermediate));
        assert!(!lower.exists() && !mount.exists());
        drop(parent);
        assert!(!store.blob_exists(&output));
        assert_eq!(fs::read_dir(store.root.join("leases")).unwrap().count(), 0);
    }

    #[test]
    fn registry_hit_keeps_manifest_config_and_layers_through_concurrent_gc() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let layer = layer(&store, 1);
        let manifest = store.put_blob_bytes(b"manifest").unwrap().0;
        let config = store.put_blob_bytes(b"config").unwrap().0;
        store
            .write_base(
                "base",
                &BaseRecord {
                    kind: CacheKind::Builder,
                    manifest_digest: manifest.clone(),
                    blobs: vec![config.clone(), layer.digest.clone()],
                },
            )
            .unwrap();
        let reader = store.clone().begin_build().unwrap();
        assert!(reader.read_base("base").is_some());
        store.maintenance(0).unwrap();
        assert!(!store.ref_path("base").exists());
        assert!(store.blob_path(&manifest).exists());
        assert!(store.blob_path(&config).exists());
        assert!(store.blob_exists(&layer));
        drop(reader);
        assert_eq!(fs::read_dir(store.blobs_dir()).unwrap().count(), 0);
    }

    #[test]
    fn retired_cache_counts_until_removed_and_workspaces_stay_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let baseline = store.root_size().unwrap();
        let retired = store.root.join("tmp/retired-old");
        let workspace = store.root.join("tmp/build-example");
        let abandoned = store.root.join("tmp/retired-build-abandoned");
        for path in [&retired, &workspace, &abandoned] {
            fs::create_dir(path).unwrap();
            fs::write(path.join("data"), [1; 8192]).unwrap();
        }
        let pending = tree_size(&retired).unwrap();
        let usage = store.cache_usage().unwrap();
        assert_eq!(usage.allocated_bytes, baseline + pending);
        assert_eq!(usage.reclaimable_bytes, 0);
        assert!(retired.exists() && workspace.exists());
        assert_eq!(store.prune_cache().unwrap(), pending);
        assert!(!retired.exists());
        assert_eq!(store.root_size().unwrap(), baseline);
    }

    #[test]
    fn inaccessible_retired_trees_do_not_block_other_cache_cleanup() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let retired = store.root.join("tmp/retired-old");
        fs::create_dir(&retired).unwrap();
        fs::write(retired.join("data"), [1; 8192]).unwrap();
        fs::set_permissions(&retired, fs::Permissions::from_mode(0o000)).unwrap();
        let other = layer(&store, 1);
        let usage = store.cache_usage().unwrap();
        let report = store.prune_cache_report().unwrap();
        if retired.exists() {
            fs::set_permissions(&retired, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(report.pending_unreadable);
            assert_eq!(report.removed_bytes, usage.reclaimable_bytes);
        }
        assert!(!store.blob_exists(&other));
    }

    #[test]
    fn prune_credits_only_blocks_removed_from_a_read_only_mount() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let baseline = store.root_size().unwrap();
        let mount = store.cache_mount_path("deps");
        let nested = mount.join("files");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("data"), [1; 16384]).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o555)).unwrap();
        let before = store.root_size().unwrap();
        let report = store.prune_cache_report().unwrap();
        assert!(!mount.exists());
        // A privileged runner may have been able to delete the whole tree.
        let mut pending = 0;
        for item in fs::read_dir(store.root.join("tmp")).unwrap() {
            let path = item.unwrap().path();
            pending += tree_size(&path).unwrap();
            fs::set_permissions(
                path.join("retired/files"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        assert_eq!(report.pending_bytes, pending);
        assert_eq!(
            report.removed_bytes,
            before.saturating_sub(baseline + pending)
        );
        assert_eq!(
            store.cache_usage().unwrap().allocated_bytes,
            baseline + pending
        );
        assert_eq!(store.prune_cache().unwrap(), pending);
    }

    #[test]
    fn preview_does_not_collect_and_apply_rechecks_late_export_leases() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let baseline = store.root_size().unwrap();
        let build = store.clone().begin_build().unwrap();
        let mount = store.cache_mount_path("deps");
        build.pin(&mount).unwrap();
        fs::create_dir(&mount).unwrap();
        fs::write(mount.join("index"), [1u8; 8192]).unwrap();
        build.touch_cache_usage("deps", CacheKind::Downloads);
        let marker = store.usage_marker("cache-mounts", "deps");
        let usage = fs::read(&marker).unwrap();
        let temp = tempfile::NamedTempFile::new_in(store.blobs_dir()).unwrap();
        fs::write(temp.path(), b"pending").unwrap();
        let first = layer(&store, 1);
        let second = layer(&store, 2);
        let stale = store.root.join("leases/stale");
        fs::write(&stale, b"").unwrap();

        let preview = store.cache_usage().unwrap();
        let size = |layer: &Layer| allocated(&store.blob_path(&layer.digest).metadata().unwrap());
        assert_eq!(preview.allocated_bytes, store.root_size().unwrap());
        assert_eq!(preview.reclaimable_bytes, size(&first) + size(&second));
        assert_eq!(fs::read(&marker).unwrap(), usage);
        assert!(stale.exists());
        build.pin_blob(&first.digest).unwrap();
        let expected = size(&second);
        assert_eq!(store.prune_cache().unwrap(), expected);
        assert!(store.blob_exists(&first) && !store.blob_exists(&second));
        assert!(!stale.exists() && marker.exists() && temp.path().exists());
        assert_eq!(store.cache_usage().unwrap().reclaimable_bytes, 0);
        drop(temp);
        drop(build);
        let before = store.cache_usage().unwrap();
        assert_eq!(store.prune_cache().unwrap(), before.reclaimable_bytes);
        assert_eq!(store.cache_usage().unwrap().allocated_bytes, baseline);
    }

    #[test]
    fn interrupted_builder_releases_its_workspace_and_incomplete_publications() {
        const CHILD: &str = "ROKA_TEST_INTERRUPTED_STORE";
        if let Some(root) = std::env::var_os(CHILD) {
            let build = Store::new(root.into()).unwrap().begin_build().unwrap();
            let output = layer(&build, 1);
            build
                .write_step("complete", Some(&output), CacheKind::Application)
                .unwrap();
            let workspace = build.workdir().unwrap();
            fs::write(workspace.path().join("pending"), b"partial").unwrap();
            let _unclaimed = layer(&build, 2);
            let _pending = tempfile::NamedTempFile::new_in(build.blobs_dir()).unwrap();
            // Exit without running the build lease or temp file destructors.
            std::process::exit(0);
        }
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::cache::tests::interrupted_builder_releases_its_workspace_and_incomplete_publications"])
            .env(CHILD, dir.path())
            .status().unwrap();
        assert!(status.success());
        let store = Store::new(dir.path().into()).unwrap();
        let count = |dir: &str| fs::read_dir(store.root.join(dir)).unwrap().count();
        assert_eq!(
            (count("leases"), count("tmp"), count("blobs/sha256")),
            (1, 1, 3)
        );
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert_eq!(
            (count("leases"), count("tmp"), count("blobs/sha256")),
            (0, 0, 1)
        );
        let output = store.read_step("complete").unwrap().unwrap();
        assert!(store.verify_blob(&output));
    }

    #[test]
    fn abandoned_lease_does_not_keep_blobs_alive() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let blob = layer(&store, 1);
        let lease = store.root.join("leases/abandoned");
        fs::write(
            &lease,
            format!("blobs/sha256/{}\n", blob.digest_hex().unwrap()),
        )
        .unwrap();
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!lease.exists() && !store.blob_exists(&blob));
    }

    #[test]
    fn small_files_trigger_pressure_even_with_few_logical_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let mount = store.cache_mount_path("small-files");
        fs::create_dir(&mount).unwrap();
        for n in 0..64 {
            fs::write(mount.join(n.to_string()), b"x").unwrap();
        }
        store.touch_cache_usage("small-files", CacheKind::Downloads);
        store.maintenance(32 * 1024).unwrap();
        assert!(!mount.exists());
    }

    #[test]
    fn helper_retries_only_detached_trees() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into())
            .unwrap()
            .begin_build()
            .unwrap();
        let active = store.workdir().unwrap();
        let retired = store.root.join("tmp/retired-old");
        fs::create_dir(&retired).unwrap();
        fs::write(retired.join("file"), "old").unwrap();
        store.retry_retired();
        assert!(!retired.exists());
        assert!(active.path().exists());
    }

    #[test]
    fn concurrent_builds_protect_exports_and_serialize_only_matching_steps() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let first = store.clone().begin_build().unwrap();
        let second = store.clone().begin_build().unwrap();
        let output = layer(&first, 1);
        let step = first.lock_entry("run", "install").unwrap();
        let other = second.lock_entry("run", "other-lockfile").unwrap();
        let lower = second.lock_entry("lower", "install").unwrap();
        let other_lower = File::open(first.lock_path("lower-install")).unwrap();
        assert!(matches!(
            other_lower.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(lower);
        other_lower.try_lock().unwrap();
        drop(other_lower);
        let contender = File::open(second.lock_path("run-install")).unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        first
            .write_step("install", Some(&output), CacheKind::Dependencies)
            .unwrap();
        drop(step);
        contender.try_lock().unwrap();
        assert_eq!(second.read_step("install"), Some(Some(output.clone())));
        drop((other, contender, second));
        let export = first.clone();
        drop(first);
        store.maintenance(0).unwrap();
        assert!(store.blob_exists(&output));
        drop(export);
        store.maintenance(0).unwrap();
        assert!(!store.blob_exists(&output));
    }
}
