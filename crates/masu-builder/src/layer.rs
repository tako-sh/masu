use std::collections::{BTreeMap, HashMap};
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::store::LayerEncoder;
use crate::tarwrite::{Entry, EntryKind, HashingWriter, TarWriter};
use crate::unpack::IdMap2;
use crate::{BuildError, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

impl Stamp {
    fn from_meta(meta: &fs::Metadata) -> Self {
        Self {
            mode: meta.mode(),
            uid: meta.uid(),
            gid: meta.gid(),
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }

    fn same_type(&self, other: &Self) -> bool {
        self.mode & 0o170000 == other.mode & 0o170000
    }

    fn unchanged_from(&self, previous: &Self) -> bool {
        if !self.same_type(previous) {
            return false;
        }
        if self.mode != previous.mode || self.uid != previous.uid || self.gid != previous.gid {
            return false;
        }
        if self.is_dir() {
            return true;
        }
        self.ino == previous.ino
            && self.dev == previous.dev
            && self.ctime_sec == previous.ctime_sec
            && self.ctime_nsec == previous.ctime_nsec
            && self.size == previous.size
    }
}

pub type Snapshot = BTreeMap<String, Stamp>;

pub fn snapshot(root: &Path) -> Result<Snapshot> {
    let mut out = BTreeMap::new();
    scan_dir(root, "", &mut out, 0)?;
    Ok(out)
}

fn scan_dir(root: &Path, rel: &str, out: &mut Snapshot, depth: u32) -> Result<()> {
    if depth > 256 {
        return Err(BuildError::new("build tree is too deep"));
    }
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    // The snapshot already orders paths. Avoid a second sort and a
    // second allocation for each file in a directory.
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().into_string().map_err(|_| {
            BuildError::new(format!(
                "file name in build tree is not UTF-8: {}",
                entry.path().display()
            ))
        })?;
        let path = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let meta = entry
            .metadata()
            .map_err(|e| BuildError::new(format!("inspect build tree path /{path}: {e}")))?;
        if meta.is_dir() {
            scan_dir(root, &path, out, depth + 1)?;
        }
        out.insert(path, Stamp::from_meta(&meta));
    }
    Ok(())
}

pub struct TarBuilder<W: Write = File> {
    writer: TarWriter<HashingWriter<W>>,
}

impl TarBuilder {
    pub fn new(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            writer: TarWriter::new(HashingWriter::new(file)),
        })
    }

    pub fn finish(self) -> Result<String> {
        let (id, file, _) = self.finish_scratch()?;
        file.sync_data()?;
        Ok(id)
    }
}

pub(crate) enum CopyScratch {
    // A previously validated destination makes a cache hit likely. Retain
    // tiny copies but stop staging once content is eligible for reuse.
    Probe(Vec<u8>),
    HashOnly,
    Stage(BufWriter<tempfile::SpooledTempFile>),
    // The raw tar is unnecessary when there is no merge to validate.
    Compress(Box<LayerEncoder>),
}

pub(crate) enum CopyData {
    Tar(tempfile::SpooledData),
    Compressed(Box<LayerEncoder>),
}

pub(crate) const COPY_CACHE_MIN: u64 = 128 * 1024;

impl Write for CopyScratch {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Probe(prefix) => {
                if data.len() >= COPY_CACHE_MIN as usize - prefix.len() {
                    *self = Self::HashOnly;
                } else {
                    prefix.extend_from_slice(data);
                }
                Ok(data.len())
            }
            Self::HashOnly => Ok(data.len()),
            Self::Compress(encoder) => encoder.write(data),
            Self::Stage(spool) if spool.get_ref().is_rolled() => spool.write(data),
            // Until the first spill the outer write buffer is empty.
            Self::Stage(spool) => spool.get_mut().write(data),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        // Only finish_layer ends the compressed stream. Flushing the zstd
        // frame here would change the blob relative to a staged COPY.
        if let Self::Stage(spool) = self {
            spool.flush()?;
        }
        Ok(())
    }
}

impl CopyScratch {
    pub(crate) fn stage(dir: &Path) -> Self {
        let spool = tempfile::spooled_tempfile_in(8 * 1024 * 1024, dir);
        Self::Stage(BufWriter::with_capacity(128 * 1024, spool))
    }

    fn into_inner(self) -> io::Result<Option<CopyData>> {
        match self {
            Self::Probe(prefix) => Ok(Some(CopyData::Tar(tempfile::SpooledData::InMemory(
                io::Cursor::new(prefix),
            )))),
            Self::HashOnly => Ok(None),
            Self::Compress(encoder) => Ok(Some(CopyData::Compressed(encoder))),
            Self::Stage(spool) => Ok(Some(CopyData::Tar(
                spool.into_inner().map_err(|e| e.into_error())?.into_inner(),
            ))),
        }
    }

    // A miss after a hash-only pass needs a fresh tar. Never associate
    // bytes from a different walk with the digest or receipt we looked up.
    pub(crate) fn materialize(
        self,
        diff_id: &str,
        stage: impl FnOnce() -> Result<(String, Self, u64)>,
    ) -> Result<CopyData> {
        if let Some(data) = self.into_inner()? {
            return Ok(data);
        }
        let (second_id, staged, _) = stage()?;
        if second_id != diff_id {
            return Err(BuildError::new("COPY inputs changed while reading"));
        }
        staged
            .into_inner()?
            .ok_or_else(|| BuildError::new("missing staged COPY data"))
    }
}

impl TarBuilder<CopyScratch> {
    pub fn for_copy(scratch: CopyScratch) -> Self {
        Self {
            writer: TarWriter::new(HashingWriter::new(scratch)),
        }
    }
}

impl<W: Write> TarBuilder<W> {
    pub fn writer(&mut self) -> &mut TarWriter<HashingWriter<W>> {
        &mut self.writer
    }

    /// Finalize the stream for a cache lookup. Sync the file before consuming
    /// its contents, or discard it when the stored layer already matches.
    pub fn finish_scratch(self) -> Result<(String, W, u64)> {
        let (file, digest, length) = self.writer.finish()?.finish();
        Ok((format!("sha256:{}", hex::encode(digest)), file, length))
    }
}

#[derive(Default)]
pub struct LinkTracker {
    overlapping_sources: bool,
    links: HashMap<(u64, u64, u64, u64), String>,
}

impl LinkTracker {
    pub fn for_copy(overlapping_sources: bool) -> Self {
        Self {
            overlapping_sources,
            ..Self::default()
        }
    }

    pub fn new() -> Self {
        Self::default()
    }
}

pub fn append_whiteout<W: Write>(
    writer: &mut TarWriter<W>,
    parent: &str,
    name: &str,
) -> Result<()> {
    let path = if parent.is_empty() {
        format!(".wh.{name}")
    } else {
        format!("{parent}/.wh.{name}")
    };
    writer.write_file(
        &Entry {
            path,
            kind: EntryKind::Regular,
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 0,
            size: 0,
            ..Default::default()
        },
        std::io::empty(),
    )?;
    Ok(())
}

pub fn append_fs_entry<W: Write>(
    writer: &mut TarWriter<W>,
    source: &Path,
    meta: &fs::Metadata,
    dest: &str,
    owner: (u64, u64),
    mode_override: Option<u32>,
    links: &mut LinkTracker,
) -> Result<()> {
    let dest = dest.trim_start_matches('/');
    if dest.is_empty() {
        return Err(BuildError::new(format!(
            "cannot map {} to the filesystem root",
            source.display()
        )));
    }
    validate_dest_path(dest)?;
    let mode = mode_override.unwrap_or(meta.mode() & 0o7777);
    // Build layers are reproducible: entry timestamps are normalized to the
    // epoch so a rebuild with identical inputs yields identical diff IDs.
    let mtime = 0;
    let file_type = meta.file_type();
    if file_type.is_dir() {
        writer.add_empty(&Entry {
            path: dest.to_string(),
            kind: EntryKind::Directory,
            mode,
            uid: owner.0,
            gid: owner.1,
            mtime,
            xattrs: read_xattrs(source, true),
            ..Default::default()
        })?;
        return Ok(());
    }
    if file_type.is_symlink() {
        let target = fs::read_link(source)
            .map_err(|e| BuildError::new(format!("read link {}: {e}", source.display())))?;
        let target = target
            .to_str()
            .ok_or_else(|| {
                BuildError::new(format!("symlink target is not UTF-8: {}", source.display()))
            })?
            .to_string();
        writer.add_empty(&Entry {
            path: dest.to_string(),
            kind: EntryKind::Symlink,
            link: target,
            mode,
            uid: owner.0,
            gid: owner.1,
            mtime,
            xattrs: read_xattrs(source, true),
            ..Default::default()
        })?;
        return Ok(());
    }
    if !file_type.is_file() {
        return Err(BuildError::new(format!(
            "unsupported special file in build tree: {}",
            source.display()
        )));
    }
    // One directory walk cannot visit a singly-linked inode twice. Multiple
    // source arguments may select the same file under different names.
    if meta.nlink() > 1 || links.overlapping_sources {
        let key = (meta.dev(), meta.ino(), owner.0, owner.1);
        if let Some(first) = links.links.get(&key) {
            writer.add_empty(&Entry {
                path: dest.to_string(),
                kind: EntryKind::Hardlink,
                link: first.clone(),
                mode,
                uid: owner.0,
                gid: owner.1,
                mtime,
                ..Default::default()
            })?;
            return Ok(());
        }
        links.links.insert(key, dest.to_string());
    }
    let file = File::open(source)
        .map_err(|e| BuildError::new(format!("open {}: {e}", source.display())))?;
    let size = meta.len();
    let content_mode = mode & 0o7777;
    let mut entry = Entry {
        path: dest.to_string(),
        kind: EntryKind::Regular,
        mode: content_mode,
        uid: owner.0,
        gid: owner.1,
        mtime,
        size,
        xattrs: read_xattrs(source, false),
        ..Default::default()
    };
    if entry.xattrs.is_empty() {
        // Keep the fast path allocation-free for the common case.
    }
    // O_TRUNC is not used; reading the source is enough.
    writer.write_file(&entry, file)?;
    let _ = &mut entry;
    Ok(())
}

pub(crate) fn validate_dest_path(dest: &str) -> Result<()> {
    // A scratch COPY can be exported without first creating the paths on
    // disk. Enforce Linux path limits even when extraction is deferred.
    if dest.len() >= 4096 || dest.as_bytes().contains(&0) {
        return Err(BuildError::new(format!("invalid image path '{dest}'")));
    }
    for part in dest.split('/') {
        if part.is_empty() || part.len() > 255 || part == "." || part == ".." {
            return Err(BuildError::new(format!("invalid image path '{dest}'")));
        }
        if part.starts_with(".wh.") {
            return Err(BuildError::new(format!(
                "image path component '{part}' is reserved for whiteouts"
            )));
        }
    }
    Ok(())
}

pub fn write_delta(
    root: &Path,
    before: &Snapshot,
    after: &Snapshot,
    tar_path: &Path,
    ids: IdMap2,
) -> Result<Option<String>> {
    // Merge the two ordered snapshots once. Only deletions need a parent
    // lookup, and only surviving parents can carry a whiteout.
    let mut whiteouts = Vec::new();
    let mut changed = Vec::new();
    let mut next = after.iter().peekable();
    for (path, previous) in before {
        while next.peek().is_some_and(|(key, _)| *key < path) {
            changed.push(next.next().unwrap().0);
        }
        if let Some((key, stamp)) = next.next_if(|(key, _)| *key == path) {
            if !stamp.unchanged_from(previous) {
                changed.push(key);
            }
            if stamp.same_type(previous) {
                continue;
            }
        }
        let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
        if parent.is_empty() || after.get(parent).is_some_and(Stamp::is_dir) {
            whiteouts.push((parent, leaf));
        }
    }
    changed.extend(next.map(|(key, _)| key));
    whiteouts.sort_unstable();
    if whiteouts.is_empty() && changed.is_empty() {
        return Ok(None);
    }
    let mut builder = TarBuilder::new(tar_path)?;
    for (parent, leaf) in &whiteouts {
        append_whiteout(builder.writer(), parent, leaf)?;
    }
    let mut links = LinkTracker::new();
    for path in changed {
        let source = root.join(path);
        let meta = fs::symlink_metadata(&source)
            .map_err(|e| BuildError::new(format!("inspect changed path /{path}: {e}")))?;
        let owner = if ids.uids > 1 && ids.gids > 1 {
            (u64::from(meta.uid()), u64::from(meta.gid()))
        } else {
            (0, 0)
        };
        append_fs_entry(
            builder.writer(),
            &source,
            &meta,
            path,
            owner,
            None,
            &mut links,
        )?;
    }
    Ok(Some(builder.finish()?))
}

pub fn read_xattrs(path: &Path, symlink: bool) -> Vec<(String, Vec<u8>)> {
    #[cfg(target_os = "linux")]
    {
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
            return Vec::new();
        };
        let list_fn: unsafe extern "C" fn(
            *const libc::c_char,
            *mut libc::c_char,
            libc::size_t,
        ) -> isize = if symlink {
            libc::llistxattr
        } else {
            libc::listxattr
        };
        let get_fn: unsafe extern "C" fn(
            *const libc::c_char,
            *const libc::c_char,
            *mut libc::c_void,
            libc::size_t,
        ) -> isize = if symlink {
            libc::lgetxattr
        } else {
            libc::getxattr
        };
        let size = unsafe { list_fn(cpath.as_ptr(), std::ptr::null_mut(), 0) };
        if size <= 0 || size > 1024 * 1024 {
            return Vec::new();
        }
        let mut names = vec![0u8; size as usize];
        let actual = unsafe { list_fn(cpath.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
        if actual <= 0 {
            return Vec::new();
        }
        names.truncate(actual as usize);
        let mut out = Vec::new();
        for raw in names.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let Ok(name) = std::str::from_utf8(raw) else {
                continue;
            };
            if !name.starts_with("user.") {
                continue;
            }
            let Ok(cname) = CString::new(name) else {
                continue;
            };
            let len = unsafe { get_fn(cpath.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0) };
            if len <= 0 {
                continue;
            }
            let mut value = vec![0u8; len as usize];
            let got = unsafe {
                get_fn(
                    cpath.as_ptr(),
                    cname.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            if got == len {
                out.push((name.to_string(), value));
            }
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, symlink);
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_probe_retains_tiny_tars_and_checks_the_second_walk() {
        let dir = tempfile::tempdir().unwrap();
        let emit = |size, byte, probe| {
            let scratch = if probe {
                CopyScratch::Probe(Vec::new())
            } else {
                CopyScratch::stage(dir.path())
            };
            let mut tar = TarBuilder::for_copy(scratch);
            let entry = Entry {
                path: "data".into(),
                size,
                ..Default::default()
            };
            tar.writer()
                .write_file(&entry, &vec![byte; size as usize][..])?;
            tar.finish_scratch()
        };
        // A normal entry adds one 512-byte header and two end blocks.
        let size = COPY_CACHE_MIN - 1536;
        let (id, tiny, len) = emit(size - 512, 1, true).unwrap();
        assert_eq!(len, COPY_CACHE_MIN - 512);
        let data = tiny
            .materialize(&id, || panic!("unexpected second pass"))
            .unwrap();
        assert!(matches!(
            data,
            CopyData::Tar(tempfile::SpooledData::InMemory(_))
        ));

        let (id, probe, len) = emit(size, 1, true).unwrap();
        assert_eq!(len, COPY_CACHE_MIN);
        assert!(matches!(probe, CopyScratch::HashOnly));
        probe.materialize(&id, || emit(size, 1, false)).unwrap();
        let (_, changed, _) = emit(size, 1, true).unwrap();
        let result = changed.materialize(&id, || emit(size, 2, false));
        assert!(result.is_err_and(|err| err.to_string().contains("inputs changed")));
    }

    #[test]
    fn snapshots_and_deltas_capture_edits_deletions_and_hardlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc/keep"), b"keep").unwrap();
        fs::write(root.join("etc/change"), b"old").unwrap();
        fs::write(root.join("etc/remove"), b"bye").unwrap();
        let before = snapshot(&root).unwrap();
        fs::write(root.join("etc/change"), b"new-content").unwrap();
        fs::remove_file(root.join("etc/remove")).unwrap();
        fs::write(root.join("etc/added"), b"added").unwrap();
        fs::hard_link(root.join("etc/added"), root.join("etc/linked")).unwrap();
        let after = snapshot(&root).unwrap();
        let tar = dir.path().join("delta.tar");
        let diff = write_delta(&root, &before, &after, &tar, IdMap2::detect())
            .unwrap()
            .unwrap();
        assert!(diff.starts_with("sha256:"));
        let mut archive = tar::Archive::new(File::open(&tar).unwrap());
        let mut names = Vec::new();
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            names.push(entry.path().unwrap().to_string_lossy().into_owned());
        }
        assert!(names.contains(&"etc/.wh.remove".to_string()));
        assert!(names.contains(&"etc/change".to_string()));
        assert!(names.contains(&"etc/added".to_string()));
        assert!(names.contains(&"etc/linked".to_string()));
        assert!(!names.contains(&"etc/keep".to_string()));
    }

    #[test]
    fn unchanged_tree_produces_no_layer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a"), b"a").unwrap();
        let before = snapshot(&root).unwrap();
        let after = snapshot(&root).unwrap();
        assert!(
            write_delta(
                &root,
                &before,
                &after,
                &dir.path().join("d.tar"),
                IdMap2::detect()
            )
            .unwrap()
            .is_none()
        );
    }
}
