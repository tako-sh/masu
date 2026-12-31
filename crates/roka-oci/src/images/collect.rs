//! Serialize visibility changes, then release the store lock before slow
//! recursive deletion. A task pin covers a mounted lower even across restarts.
use super::{Alias, Store, check, directory, parse_id, read};
use crate::protocol::{ImageSummary, PrunableImage};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, TryLockError},
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) struct Stage {
    temp: tempfile::TempDir,
    _lease: File,
}

enum Collection<'a> {
    Gc,
    Evict(&'a str),
    Prune { keep: &'a [String], apply: bool },
}

impl Stage {
    pub(super) fn path(&self) -> &Path {
        self.temp.path()
    }
}

fn recent(path: &Path) -> Result<bool> {
    // Bridge the interval between a pull/import and the publication of
    // the release record. Existing task and release pins last indefinitely.
    Ok(fs::symlink_metadata(path)?
        .modified()?
        .elapsed()
        .unwrap_or_default()
        < Duration::from_secs(600))
}

fn exclusive(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

impl Store {
    // The caller holds the store lock for a consistent alias/object snapshot.
    fn aliases(&self) -> Result<Vec<Alias>> {
        let mut aliases = Vec::new();
        for entry in fs::read_dir(&self.aliases)? {
            let entry = entry?;
            if entry.file_name().len() != 64 || !entry.file_type()?.is_file() {
                continue;
            }
            let alias: Alias = serde_json::from_slice(&read(&entry.path(), 8192)?)?;
            check(
                alias.version == 0 && self.alias_path(&alias.name) == entry.path(),
                "corrupt image alias",
            )?;
            aliases.push(alias);
        }
        Ok(aliases)
    }

    pub(super) fn list(&self) -> Result<Vec<ImageSummary>> {
        self.lock.lock_shared()?;
        let mut tags: HashMap<String, Vec<String>> = HashMap::new();
        for alias in self.aliases()? {
            if let Some(tag) = alias.name.strip_prefix(crate::client::TAG_PREFIX) {
                tags.entry(parse_id(&alias.id)?.to_owned())
                    .or_default()
                    .push(tag.into());
            }
        }
        let mut rows = Vec::new();
        for entry in fs::read_dir(&self.objects)? {
            let entry = entry?;
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !crate::valid_id(&id) || !entry.file_type()?.is_dir() {
                continue;
            }
            let record = self.record(&entry.path())?;
            let mut tags = tags.remove(&id).unwrap_or_default();
            tags.sort_unstable();
            rows.push(ImageSummary {
                id: format!("sha256:{id}"),
                digest: record.source_digest,
                tags,
                allocated_bytes: record.allocated_bytes,
            });
        }
        rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(rows)
    }

    pub(super) fn stage(&self) -> Result<Stage> {
        self.lock.lock_shared()?;
        let temp = tempfile::Builder::new()
            .prefix("incoming-")
            .tempdir_in(&self.staging)?;
        let lease = directory(temp.path())?;
        lease.lock_shared()?;
        self.lock.unlock()?;
        Ok(Stage {
            temp,
            _lease: lease,
        })
    }

    fn pins(&self, pins: &[String]) -> Result<HashSet<String>> {
        let mut keep = HashSet::new();
        for pin in pins {
            match self.id(pin) {
                Ok(id) => {
                    keep.insert(id);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(keep)
    }

    pub(super) fn collect(&self, pins: &[String], evict: Option<&str>) -> Result<()> {
        super::incremental::discard();
        self.sweep(pins, evict.map_or(Collection::Gc, Collection::Evict))?;
        Ok(())
    }

    pub(super) fn prune(
        &self,
        pins: &[String],
        keep: &[String],
        apply: bool,
    ) -> Result<Vec<PrunableImage>> {
        self.sweep(pins, Collection::Prune { keep, apply })
    }

    fn sweep(&self, pins: &[String], action: Collection<'_>) -> Result<Vec<PrunableImage>> {
        self.lock.lock()?;
        let mut keep = self.pins(pins)?;
        let mut report = Vec::new();
        let evict = match action {
            Collection::Gc => None,
            Collection::Evict(reference) => Some(reference),
            Collection::Prune { keep: external, .. } => {
                // A typo in an explicit pin must abort before any removal.
                for pin in external {
                    let image = self
                        .load(pin)
                        .map_err(|e| Error::other(format!("cannot keep image {pin:?}: {e}")))?;
                    keep.insert(parse_id(&image.id)?.to_owned());
                }
                None
            }
        };
        let victim = if let Some(reference) = evict {
            let id = self.id(reference)?;
            check(self.objects.join(&id).try_exists()?, "image not found")?;
            check(!keep.contains(&id), "image is in use")?;
            Some(id)
        } else {
            None
        };
        let mut aliases: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for alias in self.aliases()? {
            let id = parse_id(&alias.id)?.to_owned();
            // The CLI has no deployment ledger. Leave every alias intact,
            // including immutable release references older than the grace period.
            if matches!(action, Collection::Prune { .. }) {
                keep.insert(id);
                continue;
            }
            let path = self.alias_path(&alias.name);
            if evict.is_none()
                && (alias.name.starts_with(crate::client::TAG_PREFIX) || recent(&path)?)
            {
                keep.insert(id.clone());
            }
            aliases.entry(id).or_default().push(path);
        }
        let mut garbage = Vec::new();
        if matches!(action, Collection::Gc) {
            for entry in fs::read_dir(&self.staging)? {
                let entry = entry?;
                let name = entry.file_name();
                if !entry.file_type()?.is_dir()
                    || !name.as_encoded_bytes().starts_with(b"incoming-")
                {
                    continue;
                }
                match directory(&entry.path()) {
                    Ok(lease) if exclusive(&lease)? => garbage.push((lease, entry.path())),
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        for entry in fs::read_dir(&self.objects)? {
            let entry = entry?;
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if id.len() != 64
                || parse_id(&id).is_err()
                || !entry.file_type()?.is_dir()
                || keep.contains(&id)
                || victim.as_ref().is_some_and(|target| target != &id)
                || victim.is_none() && recent(&entry.path())?
            {
                continue;
            }
            let lease = directory(&entry.path())?;
            if !exclusive(&lease)? {
                if evict.is_some() {
                    return Err(Error::other("image is in use"));
                }
                continue;
            }
            if matches!(action, Collection::Prune { .. }) {
                report.push(PrunableImage {
                    id: format!("sha256:{id}"),
                    allocated_bytes: self.record(&entry.path())?.allocated_bytes,
                });
                continue;
            }
            let names = aliases.remove(&id).unwrap_or_default();
            if let Some(reference) = evict {
                if parse_id(reference).is_ok() {
                    check(
                        names.is_empty(),
                        "image still has tags or deployment aliases",
                    )?;
                } else if reference.starts_with(crate::client::TAG_PREFIX) || names.len() > 1 {
                    // A CLI tag is only a name. Leave even the last untagged
                    // object available by ID until explicitly removed or pruned.
                    fs::remove_file(self.alias_path(reference))?;
                    directory(&self.aliases)?.sync_all()?;
                    continue;
                }
            }
            for alias in names {
                fs::remove_file(alias)?;
            }
            let trash = tempfile::Builder::new()
                .prefix("incoming-")
                .tempdir_in(&self.staging)?;
            let dir = directory(trash.path())?;
            dir.lock()?;
            fs::rename(entry.path(), trash.path().join("evicted"))?;
            garbage.push((dir, trash.keep()));
        }
        if matches!(action, Collection::Prune { apply: true, .. }) && !report.is_empty() {
            // Every record has been checked. New leases and publications
            // require the store lock, still held through all the renames.
            let trash = tempfile::Builder::new()
                .prefix("incoming-")
                .tempdir_in(&self.staging)?;
            let dir = directory(trash.path())?;
            dir.lock()?;
            let trash = trash.keep();
            for image in &report {
                let id = parse_id(&image.id)?;
                fs::rename(self.objects.join(id), trash.join(id))?;
            }
            garbage.push((dir, trash));
        }
        self.lock.unlock()?;
        for (_lease, path) in garbage {
            fs::remove_dir_all(path)?;
        }
        report.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(report)
    }
}

// Charge each inode once, including directory blocks. Publication computes
// this only for the immutable lower. Writable task storage is separate.
pub(crate) fn allocated(root: &Path) -> Result<u64> {
    walk(root, false, |_, _| Ok(()))
}

pub(super) fn walk(
    root: &Path,
    ordered: bool,
    mut visit: impl FnMut(&Path, &fs::Metadata) -> Result<()>,
) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut links = HashSet::new();
    let mut total = 0u64;
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let stat = path.symlink_metadata()?;
        visit(&path, &stat)?;
        if stat.is_dir() {
            let offset = pending.len();
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
            if ordered {
                pending[offset..].sort_unstable_by(|l, r| l.as_os_str().cmp(r.as_os_str()));
            }
        } else if stat.nlink() > 1 && !links.insert((stat.dev(), stat.ino())) {
            continue;
        }
        total = total.saturating_add(stat.blocks().saturating_mul(512));
    }
    Ok(total)
}
