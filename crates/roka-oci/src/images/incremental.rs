//! One in-memory checkpoint for successive local builds in the Mac guest.
//! Only a suffix of plain files/directories with the same headers can be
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
        const LARGE: u64 = 4 * 1024 * 1024;
        let n = 1 + layers.iter().rposition(|d| d.size() >= LARGE)?;
        if n == layers.len()
            || layers[n..]
                .iter()
                .fold(0u64, |a, d| a.saturating_add(d.size()))
                > LARGE
        {
            return None;
        }
        let descriptors: Vec<_> = layers[..n]
            .iter()
            .map(|d| (d.media_type(), d.digest(), d.size()))
            .collect();
        let key =
            serde_json::to_vec(&(&store.objects, &store.map, descriptors, &diffs[..n])).ok()?;
        self.prefix = Sha256::digest(key).into();
        self.split = n;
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
        self.reuse.is_some() && index < self.split
    }

    pub fn reused(&self) -> bool {
        self.reuse.is_some()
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
        if let Some((previous, _)) = &self.reuse {
            check(
                self.split != 0 && self.tail.shape() == Some(previous.shape),
                "changed layer layout",
            )?;
        }
        unpack::unpack(synthetic, output)?;
        let root = output.join("rootfs");
        super::directory(&root)?;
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
