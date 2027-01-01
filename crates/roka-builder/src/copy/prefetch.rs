//! Keep VirtioFS busy across directory boundaries. The walk queues entries in
//! tar order. Only the caller emits bytes, tracks hardlinks and reports errors.
use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{Builder, Scope};

use super::Tree;
use crate::layer;
use crate::{BuildError, Result};

// These requests spend most of their time waiting on the host. Start readers
// on demand and bound all outstanding bodies across the walk to about 1 MiB.
const WORKERS: usize = 32;
const WINDOW: usize = 128;
const FILE_LIMIT: u64 = 8192;

struct SmallFile {
    mode: u32,
    size: u64,
    body: Vec<u8>,
}

#[cfg(target_os = "linux")]
fn read_small(path: &Path) -> Result<Option<SmallFile>> {
    use rustix::fs::{AtFlags, CWD, FileType, flistxattr, fstat, statat};
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    // Basic attributes suffice. Requesting birth time via statx requires
    // an extra host round trip even immediately after a lookup.
    let meta = statat(CWD, path, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| BuildError::new(format!("inspect COPY source {}: {e}", path.display())))?;
    let size = meta.st_size as u64;
    if !FileType::from_raw_mode(meta.st_mode).is_file() {
        return Err(BuildError::new("COPY inputs changed while reading"));
    }
    if meta.st_nlink != 1 || size > FILE_LIMIT {
        return Ok(None);
    }

    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|e| BuildError::new(format!("open {}: {e}", path.display())))?;
    let opened = fstat(&file).map_err(std::io::Error::from)?;
    if opened.st_dev != meta.st_dev || opened.st_ino != meta.st_ino || opened.st_nlink != 1 {
        return Err(BuildError::new("COPY inputs changed while reading"));
    }
    // Keep attribute values out of the queue. A long list, any user
    // attribute or a failed probe takes the full serial path.
    let mut names = [0; 256];
    if !flistxattr(&file, &mut names).is_ok_and(|n| {
        !names[..n]
            .split(|&b| b == 0)
            .any(|name| name.starts_with(b"user."))
    }) {
        return Ok(None);
    }
    // The extra byte lets TarWriter detect growth as well as short reads.
    let mut body = Vec::with_capacity(size as usize + 1);
    file.take(size + 1).read_to_end(&mut body)?;
    Ok(Some(SmallFile {
        mode: opened.st_mode,
        size,
        body,
    }))
}

#[cfg(not(target_os = "linux"))]
fn read_small(_: &Path) -> Result<Option<SmallFile>> {
    Ok(None)
}

type Reply = Result<Option<SmallFile>>;

struct Worker {
    jobs: Sender<PathBuf>,
    results: Receiver<Reply>,
}

pub(super) struct Readers<'a, 'b> {
    scope: &'a Scope<'a, 'b>,
    workers: Vec<Worker>,
    next: usize,
    pending: VecDeque<(PathBuf, String, Input)>,
}

enum Input {
    Ready(fs::Metadata),
    Reading(usize),
}

impl<'a, 'b> Readers<'a, 'b> {
    pub(super) fn new(scope: &'a Scope<'a, 'b>) -> Self {
        Self {
            scope,
            workers: Vec::new(),
            next: 0,
            pending: VecDeque::new(),
        }
    }

    // Each reader returns results in request order. Record the assigned
    // reader on each pending entry so completion order never affects the tar.
    fn request(&mut self, path: &Path) -> Result<usize> {
        if self.workers.len() < WORKERS {
            let (send, jobs) = mpsc::channel::<PathBuf>();
            let (done, receive) = mpsc::channel();
            Builder::new().spawn_scoped(self.scope, move || {
                for path in jobs {
                    if done.send(read_small(&path)).is_err() {
                        break;
                    }
                }
            })?;
            self.workers.push(Worker {
                jobs: send,
                results: receive,
            });
        }
        let index = self.next;
        self.next = (index + 1) % WORKERS;
        self.workers[index]
            .jobs
            .send(path.to_owned())
            .map_err(|_| BuildError::new("COPY reader stopped"))?;
        Ok(index)
    }

    pub(super) fn push(
        &mut self,
        tree: &mut Tree<'_, impl Write>,
        source: PathBuf,
        dest: &str,
        meta: Option<fs::Metadata>,
    ) -> Result<()> {
        if self.pending.len() == WINDOW
            && let Err(err) = self.write_next(tree)
        {
            // Never emit a later entry or replace the first error on finish.
            self.pending.clear();
            return Err(err);
        }
        let input = match meta {
            Some(meta) => Input::Ready(meta),
            None => Input::Reading(self.request(&source)?),
        };
        self.pending.push_back((source, dest.to_owned(), input));
        Ok(())
    }

    pub(super) fn finish(&mut self, tree: &mut Tree<'_, impl Write>) -> Result<()> {
        while !self.pending.is_empty() {
            self.write_next(tree)?;
        }
        Ok(())
    }

    fn write_next(&mut self, tree: &mut Tree<'_, impl Write>) -> Result<()> {
        let Some((source, dest, input)) = self.pending.pop_front() else {
            return Ok(());
        };
        let owner = tree.mode.owner.unwrap_or_default();
        let mode = tree.mode.mode;
        let meta = match input {
            Input::Ready(meta) => meta,
            Input::Reading(index) => {
                layer::validate_dest_path(&dest)?;
                let reply = self.workers[index]
                    .results
                    .recv()
                    .map_err(|_| BuildError::new("COPY reader stopped"))??;
                if let Some(file) = reply {
                    let entry = layer::regular_entry(
                        &dest,
                        mode.map_or(file.mode, |m| m.apply(file.mode, false)),
                        owner,
                        file.size,
                        Vec::new(),
                    );
                    tree.writer.write_file(&entry, file.body.as_slice())?;
                    return Ok(());
                }
                let meta = fs::symlink_metadata(&source)?;
                if !meta.is_file() {
                    return Err(BuildError::new("COPY inputs changed while reading"));
                }
                meta
            }
        };
        tree.append(&source, &meta, &dest)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::copy::CopyMode;
    use crate::dockerignore::DockerIgnore;
    use crate::layer::LinkTracker;
    use crate::tarwrite::TarWriter;
    use crate::unpack::IdMap2;
    use rustix::fs::{XattrFlags, fsetxattr};
    use std::fs::File;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn emit(root: &Path, mode: &CopyMode<'_>, parallel: bool) -> Result<(Vec<u8>, usize)> {
        let mut writer = TarWriter::new(Vec::new());
        let mut emitted = 0;
        let mut tree = Tree {
            writer: &mut writer,
            links: &mut LinkTracker::new(),
            root,
            mode,
            ids: IdMap2 { uids: 1, gids: 1 },
            emitted: &mut emitted,
            seen: &mut None,
        };
        tree.run("src", "alias", "app", parallel)?;
        Ok((writer.finish()?, emitted))
    }

    fn mode() -> CopyMode<'static> {
        CopyMode {
            linked: false,
            owner: None,
            mode: None,
            directory_mode: None,
            parents: None,
            preserve_owner: false,
            ignore: None,
            exclude: None,
        }
    }

    #[test]
    fn shared_tree_matches_serial_tar_across_windows_and_restored_mtimes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("hidden"))?;
        fs::create_dir_all(src.join("nested"))?;
        fs::write(src.join("hidden/yes"), b"kept")?;
        fs::write(src.join("hidden/no"), b"skipped")?;
        for i in (0..3 * WINDOW).rev() {
            fs::write(src.join(format!("item-{i:03}")), i.to_le_bytes())?;
        }
        let edit = src.join("item-133");
        fs::set_permissions(&edit, fs::Permissions::from_mode(0o751))?;
        fs::write(src.join("large"), vec![7; FILE_LIMIT as usize + 1])?;
        fs::write(src.join("empty"), b"")?;
        fs::write(src.join("exact"), vec![7; FILE_LIMIT as usize])?;
        assert!(read_small(&src.join("large"))?.is_none());
        assert!(read_small(&src.join("exact"))?.is_some());
        fs::hard_link(src.join("item-000"), src.join("nested/also"))?;
        symlink("../outside", src.join("link"))?;
        let ignore = DockerIgnore::parse("alias/hidden\n!alias/hidden/yes\n")?;
        let exclude = DockerIgnore::parse("item-1*\n!item-133\n")?;
        let mut mode = CopyMode {
            ignore: Some(&ignore),
            exclude: Some((&exclude, "alias")),
            ..mode()
        };
        let before = emit(dir.path(), &mode, true)?;
        assert_eq!(before, emit(dir.path(), &mode, false)?);
        let stamp = fs::metadata(&edit)?.modified()?;
        fs::write(&edit, 134usize.to_le_bytes())?;
        File::open(&edit)?.set_modified(stamp)?;
        let edited = emit(dir.path(), &mode, true)?;
        assert_ne!(before, edited);
        assert_eq!(edited, emit(dir.path(), &mode, false)?);
        mode.owner = Some((21, 42));
        for chmod in ["0640", "u=rwX,go=rX"] {
            let change = crate::chmod::Chmod::parse(chmod)?;
            let mode = CopyMode {
                mode: Some(&change),
                ..mode
            };
            assert_eq!(
                emit(dir.path(), &mode, true)?,
                emit(dir.path(), &mode, false)?
            );
        }
        Ok(())
    }

    #[test]
    fn user_attributes_and_hardlinks_use_the_full_entry_path() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        fs::create_dir(&src)?;
        let path = src.join("small");
        fs::write(&path, b"data")?;
        assert_eq!(read_small(&path)?.unwrap().body, b"data");
        let link = src.join("symlink");
        symlink("small", &link)?;
        assert!(read_small(&link).is_err());
        let other = src.join("other");
        fs::hard_link(&path, &other)?;
        assert!(read_small(&path)?.is_none());
        fs::remove_file(other)?;
        let file = File::open(&path)?;
        match fsetxattr(&file, "user.test", b"a\0b", XattrFlags::empty()) {
            Err(rustix::io::Errno::OPNOTSUPP) => return Ok(()),
            result => result.unwrap(),
        }
        assert!(read_small(&path)?.is_none());
        for i in 0..16 {
            fsetxattr(
                &file,
                format!("user.very-long-entry-{i}").as_str(),
                b"value",
                XattrFlags::empty(),
            )
            .unwrap();
        }
        assert!(read_small(&path)?.is_none());
        assert_eq!(
            emit(dir.path(), &mode(), true)?,
            emit(dir.path(), &mode(), false)?
        );
        Ok(())
    }

    #[test]
    fn first_error_in_tar_order_wins_even_before_later_walk_errors() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("z"))?;
        for path in [".wh.a", ".wh.b"] {
            fs::write(src.join(path), b"")?;
        }
        fs::write(
            src.join("z").join(std::ffi::OsStr::from_bytes(b"\xff")),
            b"",
        )?;
        let serial = emit(dir.path(), &mode(), false).unwrap_err().to_string();
        assert!(serial.contains(".wh.a"));
        assert_eq!(
            emit(dir.path(), &mode(), true).unwrap_err().to_string(),
            serial
        );
        Ok(())
    }
}
