//! Local imports in the Mac guest can consume one unpublished runtime
//! prefix or a checkpoint from a previous verified image. An early prefix
//! may be extended only under an empty directory. For published images,
//! only a suffix of plain files/directories with the same headers can be
//! replaced. umoci still creates every new file. No object or lease is kept
//! alive after an import, and nothing is shared writable between images.
use super::{Image, Store, check, collect, unpack};
use oci_spec::image::Descriptor;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Result, Seek},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

static LAST: Mutex<Option<Arc<Checkpoint>>> = Mutex::new(None);

// Single-use, private runtime setup for parallel stages. This holds the
// same staging lease as normal admission, never an alias or published ID.
// Only an empty, symlink-free working directory can receive a suffix.
struct Ready {
    stage: collect::Stage,
    count: usize,
    prefix: [u8; 32],
    remaining: Bounds,
    cwd: PathBuf,
    invalid: bool,
}
static EARLY: Mutex<Option<Ready>> = Mutex::new(None);

pub(super) fn discard() {
    if let Ok(mut slot) = EARLY.try_lock() {
        let stale = slot.take();
        drop(slot);
        drop(stale);
    }
}

fn prefix_key(store: &Store, layers: &[Descriptor], diffs: &[String]) -> Option<[u8; 32]> {
    let descriptors: Vec<_> = layers
        .iter()
        .map(|d| (d.media_type(), d.digest(), d.size()))
        .collect();
    let key = serde_json::to_vec(&(&store.objects, &store.map, descriptors, diffs)).ok()?;
    Some(Sha256::digest(key).into())
}

fn child_directory(root: &Path, path: &Path) -> Result<File> {
    use rustix::fs::{self as sys, Mode, OFlags, ResolveFlags};
    Ok(File::from(sys::openat2(
        super::directory(root)?,
        path,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?))
}

pub(super) fn prestage(layout: &Path, pin: &str, cwd: &str, clean: bool) -> Result<()> {
    if !clean && LAST.lock().is_ok_and(|last| last.is_some()) {
        return Ok(());
    }
    let Ok(mut slot) = EARLY.try_lock() else {
        return Ok(());
    };
    slot.take();
    let store = Store::open()?;
    let stage = store.stage()?;
    let cwd = PathBuf::from(cwd.trim_start_matches('/'));
    check(
        !cwd.as_os_str().is_empty()
            && cwd
                .components()
                .all(|v| matches!(v, std::path::Component::Normal(_))),
        "invalid working directory",
    )?;
    // Even discarded hints must leave room for a normal import.
    let disk = rustix::fs::statvfs(stage.path())?;
    check(
        disk.f_bavail.saturating_mul(disk.f_frsize) >= 6 * 1024 * 1024 * 1024,
        "low space",
    )?;
    let mut base = Import::refresh(&store);
    base.preparing = true;
    let input = stage.path().join("layout");
    let (_, transport) = super::admission::prepare(layout, &input, pin, &store.map, &mut base)?;
    let remaining = base
        .saved
        .take()
        .ok_or_else(|| std::io::Error::other("no prefix state"))?;
    check(
        super::admission::EXPANDED - remaining.expanded <= 512 * 1024 * 1024,
        "base too large",
    )?;
    drop(transport);
    let out = stage.path().join("prepared");
    super::private(&out)?;
    unpack::unpack(&input, &out)?;
    fs::remove_dir_all(&input)?;
    let root = out.join("rootfs");
    let _dir = child_directory(&root, &cwd)?;
    check(
        fs::read_dir(root.join(&cwd))?.next().is_none(),
        "occupied output",
    )?;
    *slot = Some(Ready {
        stage,
        count: base.split,
        prefix: base.prefix,
        remaining,
        cwd,
        invalid: false,
    });
    Ok(())
}

impl Ready {
    // The unpacker has already exited. Move whole children on the same
    // filesystem to preserve ownership, xattrs and hard links. No replace
    // or merge with a pre-existing name is allowed.
    fn install(&self, suffix: &Path) -> Result<()> {
        use rustix::fs::{self as sys, RenameFlags};
        check(!self.invalid, "unrelated suffix")?;
        let prefix = self.stage.path().join("prepared/rootfs");
        let source = child_directory(suffix, &self.cwd)?;
        // Reject side effects outside the admitted subtree, including
        // implicit entries introduced by a different unpacker.
        let mut parent = suffix.to_path_buf();
        for name in self.cwd.iter() {
            let mut entries = fs::read_dir(&parent)?;
            check(
                entries
                    .next()
                    .transpose()?
                    .is_some_and(|e| e.file_name() == name)
                    && entries.next().is_none(),
                "unexpected sibling",
            )?;
            parent.push(name);
        }
        let dest = child_directory(&prefix, &self.cwd)?;
        let meta = dest.metadata()?;
        let times = fs::FileTimes::new()
            .set_accessed(meta.accessed()?)
            .set_modified(meta.modified()?);
        for entry in fs::read_dir(suffix.join(&self.cwd))? {
            let name = entry?.file_name();
            sys::renameat_with(&source, &name, &dest, &name, RenameFlags::NOREPLACE)?;
        }
        dest.set_times(times)?;
        fs::rename(suffix, self.stage.path().join("remainder"))?;
        fs::rename(prefix, suffix)?;
        Ok(())
    }
}

struct Checkpoint {
    id: String,
    manifest: String,
    prefix: [u8; 32],
    remaining: Bounds,
    shape: [u8; 32],
    tree: [u8; 32],
}

#[derive(Clone)]
pub(super) struct Bounds {
    pub expanded: u64,
    pub entries: usize,
    pub links: BTreeSet<PathBuf>,
}

#[derive(Default)]
pub(super) struct Import<'a> {
    store: Option<&'a Store>,
    preparing: bool,
    early: Option<Ready>,
    previous: Option<Arc<Checkpoint>>,
    tree: Option<[u8; 32]>,
    split: usize,
    prefix: [u8; 32],
    saved: Option<Bounds>,
    reuse: Option<(Arc<Checkpoint>, Image)>,
    tail: Tail,
}

#[derive(Default)]
struct Tail {
    hash: Sha256,
    paths: BTreeMap<PathBuf, Option<[u8; 32]>>,
}

fn contents(mut file: impl Read, buf: &mut [u8]) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    loop {
        let n = file.read(buf)?;
        if n == 0 {
            return Ok(hash.finalize().into());
        }
        hash.update(&buf[..n]);
    }
}

impl Tail {
    fn add(&mut self, file: &mut File) -> Result<bool> {
        let mut buf = [0; 65536];
        file.rewind()?;
        let mut archive = tar::Archive::new(file);
        self.hash.update([0]);
        for entry in archive.entries_with_seek()?.raw(true) {
            let entry = entry?;
            let header = entry.header().clone();
            let kind = header.entry_type();
            if header.as_ustar().is_none() || !(kind.is_dir() || kind.is_file()) {
                return Ok(false);
            }
            let path = entry.path()?.into_owned();
            let Some(name) = path.to_str() else {
                return Ok(false);
            };
            if name
                .split('/')
                .any(|s| matches!(s, "" | "." | "..") || s.starts_with(".wh."))
                || self.paths.len() >= 4096
            {
                return Ok(false);
            }
            // The payload and length can change. All other metadata,
            // entry order and layer boundaries must match exactly.
            let content = if kind.is_file() {
                Some(contents(entry, &mut buf)?)
            } else {
                None
            };
            if self.paths.insert(path, content).is_some() {
                return Ok(false);
            }
            let mut normalized = header;
            normalized.set_size(0);
            normalized.set_cksum();
            self.hash.update([1]);
            self.hash.update(normalized.as_bytes());
        }
        Ok(true)
    }

    fn shape(&self) -> Option<[u8; 32]> {
        if !self.paths.values().any(Option::is_some)
            || self.paths.keys().any(|path| {
                path.ancestors()
                    .skip(1)
                    .any(|p| self.paths.get(p).is_some_and(Option::is_some))
            })
        {
            return None;
        }
        Some(self.hash.clone().finalize().into())
    }
}

// Check the resulting tree while accounting for blocks. Unlike a tar hash,
// this includes the actual ownership, links and directory metadata after
// extraction. The replacement payloads must match the newly admitted tar.
fn fingerprint(root: &Path, tail: &Tail) -> Result<(u64, [u8; 32])> {
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    let mut seen = 0;
    let mut links = BTreeMap::new();
    let bytes = collect::walk(root, true, |path, stat| {
        let rel = path.strip_prefix(root).unwrap();
        let name = rel.as_os_str().as_encoded_bytes();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name);
        hash.update(stat.mode().to_le_bytes());
        hash.update(stat.uid().to_le_bytes());
        hash.update(stat.gid().to_le_bytes());
        hash.update(stat.mtime().to_le_bytes());
        hash.update(stat.mtime_nsec().to_le_bytes());
        let replacement = tail.paths.get(rel);
        if let Some(content) = replacement {
            check(
                if content.is_some() {
                    stat.is_file() && stat.nlink() == 1
                } else {
                    stat.is_dir()
                },
                "unexpected unpacked file type",
            )?;
            seen += 1;
        }
        if stat.is_dir() {
            return Ok(());
        }
        hash.update(stat.nlink().to_le_bytes());
        if stat.nlink() > 1 {
            let next = links.len() as u64;
            let group = *links.entry((stat.dev(), stat.ino())).or_insert(next);
            hash.update(group.to_le_bytes());
            if group != next {
                return Ok(());
            }
        }
        if stat.is_symlink() {
            hash.update(Sha256::digest(
                fs::read_link(path)?.as_os_str().as_encoded_bytes(),
            ));
        } else {
            check(stat.is_file(), "unexpected inode type")?;
            let f = File::from(super::sys::open(
                path,
                super::OFlags::RDONLY | super::OFlags::NOFOLLOW | super::OFlags::CLOEXEC,
                super::Mode::empty(),
            )?);
            let digest = contents(f, &mut buf)?;
            if let Some(Some(expected)) = replacement {
                check(*expected == digest, "unpacked payload mismatch")?;
            } else {
                hash.update(digest);
            }
        }
        Ok(())
    })?;
    check(seen == tail.paths.len(), "incomplete replacement")?;
    Ok((bytes, hash.finalize().into()))
}

impl<'a> Import<'a> {
    pub fn local(store: &'a Store) -> Self {
        Self {
            previous: LAST.lock().ok().and_then(|last| last.clone()),
            early: EARLY.try_lock().ok().and_then(|mut v| v.take()),
            ..Self::refresh(store)
        }
    }

    pub fn refresh(store: &'a Store) -> Self {
        Self {
            store: Some(store),
            ..Self::default()
        }
    }

    // The exact ordered prefix authenticates the parser state, including
    // remaining budgets and symlinks, under this store's namespace mapping.
    pub fn plan(&mut self, layers: &[Descriptor], diffs: &[String]) -> Option<Bounds> {
        let store = self.store?;
        if self.preparing {
            self.split = layers.len();
            self.prefix = prefix_key(store, layers, diffs)?;
            return None;
        }
        const LARGE: u64 = 4 * 1024 * 1024;
        if let Some(n) = layers
            .iter()
            .rposition(|d| d.size() >= LARGE)
            .map(|i| i + 1)
            && n < layers.len()
            && layers[n..]
                .iter()
                .fold(0u64, |a, d| a.saturating_add(d.size()))
                <= LARGE
            && let Some(key) = prefix_key(store, &layers[..n], &diffs[..n])
        {
            self.prefix = key;
            self.split = n;
        }
        if let Some(ready) = self.early.take()
            && ready.count < layers.len()
            && ready.count > 0
            && prefix_key(store, &layers[..ready.count], &diffs[..ready.count])
                == Some(ready.prefix)
        {
            let remaining = ready.remaining.clone();
            if ready.count >= self.split {
                self.split = 0;
            }
            self.early = Some(ready);
            return Some(remaining);
        }
        if self.split == 0 {
            return None;
        }
        let previous = self.previous.take()?;
        if previous.prefix != self.prefix {
            return None;
        }
        let image = store.acquire(&previous.id).ok()?;
        if image.source_digest != previous.manifest {
            return None;
        }
        let bounds = previous.remaining.clone();
        self.reuse = Some((previous, image));
        Some(bounds)
    }

    pub fn skipping(&self, index: usize) -> bool {
        self.early.as_ref().is_some_and(|base| index < base.count)
            || (self.reuse.is_some() && index < self.split)
    }

    pub fn reused(&self) -> bool {
        self.reuse.is_some() || self.early.is_some()
    }
    pub fn verify_child(&mut self, path: &Path) {
        if let Some(ready) = &mut self.early
            && (path == ready.cwd
                || !path.starts_with(&ready.cwd)
                || path
                    .components()
                    .any(|c| c.as_os_str().as_encoded_bytes().starts_with(b".wh.")))
        {
            ready.invalid = true;
        }
    }

    pub fn observe(&mut self, index: usize, state: &Bounds, file: &mut File) {
        if self.split == 0 {
            return;
        }
        if index + 1 == self.split {
            if state.links.len() <= 8192
                && state
                    .links
                    .iter()
                    .map(|p| p.as_os_str().len())
                    .sum::<usize>()
                    <= 1024 * 1024
            {
                self.saved = Some(state.clone());
            }
        } else if index >= self.split {
            let saved = self
                .reuse
                .as_ref()
                .map(|(c, _)| &c.remaining)
                .or(self.saved.as_ref());
            if saved.is_some_and(|b| {
                b.expanded - state.expanded > 16 * 1024 * 1024
                    || !self.tail.add(file).unwrap_or(false)
            }) {
                self.saved = None;
                self.split = 0;
            }
        }
    }

    pub fn unpack(&mut self, synthetic: &Path, output: &Path) -> Result<u64> {
        if self.early.as_ref().is_some_and(|r| r.invalid) {
            return Err(std::io::Error::other("incompatible suffix"));
        }
        if let Some((previous, _)) = &self.reuse {
            check(
                self.split != 0 && self.tail.shape() == Some(previous.shape),
                "changed layer layout",
            )?;
        }
        unpack::unpack(synthetic, output)?;
        let root = output.join("rootfs");
        super::directory(&root)?;
        if let Some(ready) = &self.early {
            ready.install(&root)?;
        }
        if let Some((previous, image)) = &self.reuse {
            unpack::fill(&image.rootfs, output)?;
            let (allocated, tree) = fingerprint(&root, &self.tail)?;
            check(tree == previous.tree, "prepared tree mismatch")?;
            self.tree = Some(tree);
            return Ok(allocated);
        }
        if self.saved.is_some()
            && self.tail.shape().is_some()
            && let Ok((allocated, tree)) = fingerprint(&root, &self.tail)
        {
            self.tree = Some(tree);
            return Ok(allocated);
        }
        collect::allocated(&root)
    }

    pub fn remember(&mut self, id: &str, manifest: &str) {
        let Some(tree) = self.tree else { return };
        let Some(remaining) = self
            .saved
            .take()
            .or_else(|| self.reuse.as_ref().map(|(c, _)| c.remaining.clone()))
        else {
            return;
        };
        if let Some(shape) = self.tail.shape()
            && let Ok(mut slot) = LAST.lock()
        {
            *slot = Some(Arc::new(Checkpoint {
                id: id.into(),
                manifest: manifest.into(),
                prefix: self.prefix,
                remaining,
                shape,
                tree,
            }));
        }
    }
}

#[cfg(test)]
mod tests;
