//! Forward native Mac file events to Linux watchers on VirtioFS bind mounts.
//! No file contents cross the event channel. Paths are relative to a share.
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};

#[derive(Debug, Serialize, Deserialize)]
pub struct BindEvent {
    share: String,
    path: PathBuf,
    change: Change,
}

#[derive(Debug, Serialize, Deserialize)]
enum Change {
    Create(bool),
    Remove(bool),
    Modify,
}

#[cfg(target_os = "macos")]
pub use mac::BindWatcher;

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use notify::{
        RecommendedWatcher, RecursiveMode, Watcher,
        event::{CreateKind, EventKind, ModifyKind, RemoveKind},
    };
    use std::{
        path::Path,
        sync::{Arc, Mutex},
    };
    use tokio::sync::mpsc;

    /// Keep alive for the lifetime of the Mac VM's bind shares.
    pub struct BindWatcher {
        roots: Arc<Mutex<Vec<(String, PathBuf)>>>,
        watcher: RecommendedWatcher,
    }

    impl BindWatcher {
        pub fn new(sender: mpsc::Sender<BindEvent>) -> io::Result<Self> {
            let roots = Arc::new(Mutex::new(Vec::<(String, PathBuf)>::new()));
            let registered = roots.clone();
            let watcher =
                notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                    let Ok(event) = event else { return };
                    let roots = registered.lock().unwrap();
                    for path in event.paths {
                        for (share, root) in roots.iter() {
                            let Ok(relative) = path.strip_prefix(root) else {
                                continue;
                            };
                            if relative.as_os_str().is_empty() || relative.to_str().is_none() {
                                continue;
                            }
                            let change = match event.kind {
                                EventKind::Create(kind) => {
                                    Change::Create(kind == CreateKind::Folder)
                                }
                                EventKind::Remove(kind) => {
                                    Change::Remove(kind == RemoveKind::Folder)
                                }
                                EventKind::Modify(ModifyKind::Name(_)) => {
                                    match path.symlink_metadata() {
                                        Ok(meta) => Change::Create(meta.is_dir()),
                                        Err(_) => Change::Remove(false),
                                    }
                                }
                                EventKind::Modify(_) => Change::Modify,
                                _ => continue,
                            };
                            let _ = sender.try_send(BindEvent {
                                share: share.clone(),
                                path: relative.to_owned(),
                                change,
                            });
                        }
                    }
                })
                .map_err(io::Error::other)?;
            Ok(Self { roots, watcher })
        }
        pub fn watch(&mut self, share: &str, root: &Path) -> io::Result<()> {
            let roots = self.roots.lock().unwrap();
            if roots.iter().any(|(k, _)| k == share) {
                return Ok(());
            }
            let new = !roots.iter().any(|(_, path)| path == root);
            drop(roots);
            if new {
                self.watcher
                    .watch(root, RecursiveMode::Recursive)
                    .map_err(io::Error::other)?;
            }
            self.roots.lock().unwrap().push((share.into(), root.into()));
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
impl BindEvent {
    /// Send to the guest module without following symlinks or opening files for writing.
    pub fn emit(&self, root: &std::fs::File, device: &mut std::fs::File) -> io::Result<()> {
        use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
        use std::{io::Write, os::fd::AsRawFd, path::Component};
        if !self
            .share
            .strip_prefix("bind-")
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            || !self
                .path
                .components()
                .all(|p| matches!(p, Component::Normal(_)))
        {
            return Err(io::Error::other("invalid bind event"));
        }
        let name = self
            .path
            .file_name()
            .ok_or_else(|| io::Error::other("missing filename"))?;
        let path = PathBuf::from(&self.share).join(&self.path);
        let (target, kind) = match self.change {
            Change::Modify => (path.as_path(), b'm'),
            Change::Create(dir) => (path.parent().unwrap(), if dir { b'C' } else { b'c' }),
            Change::Remove(dir) => (path.parent().unwrap(), if dir { b'D' } else { b'd' }),
        };
        let fd = openat2(
            root,
            target,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?;
        let mut data = fd.as_raw_fd().to_ne_bytes().to_vec();
        data.push(kind);
        if kind != b'm' {
            data.extend_from_slice(name.as_encoded_bytes());
        }
        device.write_all(&data)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs::File;
    #[test]
    fn only_bind_paths_without_symlink_traversal_reach_device() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = File::open(tmp.path())?;
        let share = format!("bind-{}", "a".repeat(64));
        let dir = tmp.path().join(&share);
        std::fs::create_dir(&dir)?;
        std::os::unix::fs::symlink("/tmp", dir.join("link"))?;
        let mut device = tempfile::tempfile()?;
        let mut event = BindEvent {
            share,
            path: "test".into(),
            change: Change::Remove(false),
        };
        event.emit(&root, &mut device)?;
        for name in ["../file", "/tmp/file", "link/file", ""] {
            event.path = name.into();
            assert!(event.emit(&root, &mut device).is_err());
        }
        event.path = "test".into();
        event.share = "project-temp".into();
        assert!(event.emit(&root, &mut device).is_err());
        assert_eq!(device.metadata()?.len(), 9);
        Ok(())
    }
}
