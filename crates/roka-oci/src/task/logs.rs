//! Jobs and detached tasks never receive the regular log descriptor.
//! Kernel pipes provide bounded buffering and backpressure while the runtime
//! is restarting. Only the daemon writes the service-private disk rings.
use crate::client::logs;
use rustix::fs::{CWD, Mode, mkfifoat};
use std::{
    fs::{self, File},
    io::{Error, ErrorKind, Read, Result},
    os::fd::AsRawFd,
    os::unix::fs::{
        DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, lchown,
    },
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::unix::AsyncFd,
    sync::{mpsc, oneshot},
};

type Flush = oneshot::Sender<()>;
pub(super) struct Output {
    senders: [mpsc::Sender<Flush>; 2],
}

fn pipe(bundle: &Path, name: &str, reader: bool) -> Result<File> {
    let path = bundle.join(format!("{name}.pipe"));
    if reader {
        match mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(e) => return Err(e.into()),
        }
        // A container can change its own stdout descriptor's mode or owner.
        // Restore those on adoption so one task cannot block daemon recovery.
        // Only the daemon can replace directory entries in this private bundle.
        let meta = path.symlink_metadata()?;
        if !meta.file_type().is_fifo() || meta.nlink() != 1 {
            return Err(Error::other("Unexpected task pipe entry"));
        }
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        if meta.uid() != uid || meta.gid() != gid {
            lchown(&path, Some(uid), Some(gid))?;
        }
        if meta.mode() & 0o7777 != 0o600 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
    }
    let flags = if reader { libc::O_NONBLOCK } else { 0 };
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | flags)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_fifo()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(Error::other("Unsafe task output pipe"));
    }
    if reader {
        // A larger pipe lets one drain step carry a whole burst from a
        // writing container instead of a page-sized chunk at a time.
        // Failure only leaves the default capacity in place.
        let _ = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETPIPE_SZ, 1 << 20) };
    }
    Ok(file)
}

impl Output {
    pub(super) fn open(directory: &Path, bundle: &Path, option: Option<&str>) -> Result<Self> {
        let capacity = match option {
            Some(s) => {
                let value = s
                    .strip_prefix("max-size=")
                    .ok_or(Error::other("Unsupported log option"))?;
                (crate::spec::limits::bytes(value).map_err(Error::other)? as u64).min(logs::MAX)
            }
            None => 10 * 1024 * 1024,
        };
        match fs::DirBuilder::new().mode(0o700).create(directory) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let meta = directory.symlink_metadata()?;
        if !meta.is_dir()
            || meta.mode() & 0o077 != 0
            || meta.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(Error::other("Unsafe task log directory"));
        }
        let attach = |name: &str| -> Result<_> {
            let file = logs::create(&directory.join(format!("{name}.log")), capacity)?;
            // SAFETY: registration owns this nonblocking FIFO descriptor exclusively.
            let reader = unsafe { AsyncFd::register(pipe(bundle, name, true)?) }?;
            let (send, recv) = mpsc::channel(1);
            tokio::spawn(async move {
                if let Err(e) = drain(reader, Arc::new(file), recv).await {
                    tracing::error!(%e,"Task output pipe failed");
                }
            });
            Ok(send)
        };
        Ok(Self {
            senders: [attach("stdout")?, attach("stderr")?],
        })
    }

    pub(super) async fn flush(&self) {
        // A completion receipt must not race the final reader wakeup. Drain
        // to WouldBlock after all writers exit before publishing task status.
        for stream in &self.senders {
            let (send, recv) = oneshot::channel();
            let wait = async {
                stream.send(send).await.map_err(|_| ())?;
                recv.await.map_err(|_| ())
            };
            if !matches!(
                tokio::time::timeout(Duration::from_secs(2), wait).await,
                Ok(Ok(()))
            ) {
                tracing::warn!("Task output did not drain before exit");
            }
        }
    }
}

// A short-lived task often writes one line, while a bulk writer produces
// many small pipe reads. Keep one large buffer and gather what is available
// before updating the ring; a small partial read pauses briefly so bursts
// become single updates. Bytes already appended are still delivered first.
const OUTPUT_CHUNK: usize = 512 * 1024;
const OUTPUT_START: usize = 16 * 1024;
const COALESCE_CHUNK: usize = 128 * 1024;
const COALESCE_PAUSE: Duration = Duration::from_micros(500);

fn fill_available(reader: &File, buffer: &mut Vec<u8>, filled: &mut usize) -> Result<()> {
    if buffer.is_empty() {
        buffer.resize(OUTPUT_START, 0);
    }
    let mut reader = reader;
    loop {
        while *filled < buffer.len() {
            match reader.read(&mut buffer[*filled..]) {
                Ok(0) => return Err(Error::from(ErrorKind::WouldBlock)),
                Ok(n) => *filled += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if buffer.len() >= OUTPUT_CHUNK {
            return Ok(());
        }
        let next = (buffer.len() * 2).min(OUTPUT_CHUNK);
        buffer.resize(next, 0);
    }
}

async fn drain(
    reader: AsyncFd<File>,
    file: Arc<File>,
    mut requests: mpsc::Receiver<Flush>,
) -> Result<()> {
    let mut flush: Option<Flush> = None;
    let mut failed = false;
    let mut buffer = Vec::new();
    let mut filled = 0usize;
    loop {
        let mut empty = false;
        let mut closing = false;
        let result = if flush.is_some() {
            fill_available(reader.get_ref(), &mut buffer, &mut filled)
        } else {
            tokio::select! {
                biased;
                request = requests.recv() => {
                    match request {
                        Some(request) => {
                            flush = Some(request);
                            continue;
                        }
                        None => {
                            if filled == 0 {
                                return Ok(());
                            }
                            closing = true;
                            fill_available(reader.get_ref(), &mut buffer, &mut filled)
                        }
                    }
                }
                ready = reader.readable() => {
                    match ready?.try_io(|fd| fill_available(fd.get_ref(), &mut buffer, &mut filled)) {
                        Ok(result) => result,
                        Err(_) => Err(Error::from(ErrorKind::WouldBlock)),
                    }
                }
            }
        };
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => empty = true,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        if filled == 0 {
            if empty {
                buffer = Vec::new();
            }
            if empty && flush.is_some() {
                if let Some(complete) = flush.take() {
                    let _ = complete.send(());
                }
            } else if closing {
                return Ok(());
            }
            continue;
        }
        if empty && flush.is_none() && !closing && filled < COALESCE_CHUNK {
            // While a burst is arriving, keep reading instead of sleeping in
            // the reactor after every small pipe write. Yield between tries so
            // other tasks still run; an idle writer ends the loop quickly.
            let deadline = tokio::time::Instant::now() + COALESCE_PAUSE;
            loop {
                match requests.try_recv() {
                    Ok(request) => {
                        flush = Some(request);
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        closing = true;
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {}
                }
                match fill_available(reader.get_ref(), &mut buffer, &mut filled) {
                    Ok(()) => {
                        empty = false;
                        break;
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
                if filled >= COALESCE_CHUNK {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        // Move the buffer through the blocking write and back to reuse it
        // without a second per-stream allocation.
        let data = std::mem::replace(&mut buffer, Vec::new());
        let sink = file.clone();
        let count = filled;
        // Continue draining a full disk to keep the application responsive.
        // Rate-limit diagnostics until the next successful write.
        let (returned, written) = tokio::task::spawn_blocking(move || {
            let written = logs::append(&sink, &data[..count]);
            (data, written)
        })
        .await?;
        buffer = returned;
        filled = 0;
        match written {
            Ok(()) => failed = false,
            Err(e) if !failed => {
                tracing::warn!(%e,"Discarding task output after log write error");
                failed = true
            }
            Err(_) => (),
        }
        if empty && flush.is_some() {
            if let Some(complete) = flush.take() {
                let _ = complete.send(());
            }
        }
        if empty {
            buffer = Vec::new();
        }
        if closing {
            return Ok(());
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tokio::{io::AsyncReadExt, time::timeout};

    async fn tail(dir: &Path, name: &str) -> Vec<u8> {
        let mut stream = logs::stream(&dir.join(format!("{name}.log")), false)
            .await
            .unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        bytes
    }

    #[tokio::test]
    async fn short_job_final_writes_visible_before_receipt() {
        let _fds = crate::TEST_FDS.read().await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let output = Output::open(&dir, temp.path(), None).unwrap();
        let status = tokio::process::Command::new("/bin/sh")
            .args(["-c", "echo done; echo warning >&2"])
            .stdout(pipe(temp.path(), "stdout", false).unwrap())
            .stderr(pipe(temp.path(), "stderr", false).unwrap())
            .status()
            .await
            .unwrap();
        assert!(status.success());
        output.flush().await;
        assert_eq!(tail(&dir, "stdout").await, b"done\n");
        assert_eq!(tail(&dir, "stderr").await, b"warning\n");
    }

    #[tokio::test]
    async fn disabled_logs_still_have_readable_empty_streams() {
        let _fds = crate::TEST_FDS.read().await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let output = Output::open(&dir, temp.path(), None).unwrap();
        let status = tokio::process::Command::new("/bin/sh")
            .args(["-c", "echo output; echo error >&2"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .unwrap();
        assert!(status.success());
        output.flush().await;
        for name in ["stdout", "stderr"] {
            assert!(tail(&dir, name).await.is_empty());
        }
    }

    #[tokio::test]
    async fn follow_wraps_and_reconnects_without_replaying_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let attach = || Output::open(&dir, temp.path(), Some("max-size=8")).unwrap();
        let output = attach();
        let mut app = pipe(temp.path(), "stdout", false).unwrap();
        let path = dir.join("stdout.log");
        let mut follow = logs::stream(&path, true).await.unwrap();
        let mut data = [0; 6];
        app.write_all(b"012345").unwrap();
        output.flush().await;
        timeout(Duration::from_secs(3), follow.read_exact(&mut data))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&data, b"012345");
        drop(output);
        tokio::task::yield_now().await;
        app.set_permissions(fs::Permissions::from_mode(0o666))
            .unwrap();
        app.write_all(b"6789ab").unwrap();
        let next = attach();
        assert_eq!(app.metadata().unwrap().mode() & 0o777, 0o600);
        next.flush().await;
        timeout(Duration::from_secs(3), follow.read_exact(&mut data))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&data, b"6789ab");
        assert_eq!(tail(&dir, "stdout").await, b"456789ab");
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(3), follow.read(&mut data))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn noisy_output_retains_only_its_configured_tail() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let output = Output::open(&dir, temp.path(), Some("max-size=2k")).unwrap();
        let mut app = pipe(temp.path(), "stdout", false).unwrap();
        let data = (0..500_000).map(|n| (n % 251) as u8).collect::<Vec<_>>();
        let expected = data[data.len() - 2048..].to_vec();
        tokio::task::spawn_blocking(move || app.write_all(&data))
            .await
            .unwrap()
            .unwrap();
        output.flush().await;
        assert_eq!(tail(&dir, "stdout").await, expected);
        assert!(dir.join("stdout.log").metadata().unwrap().len() <= 2048 + 24);
        assert!(
            temp.path()
                .join("stdout.pipe")
                .metadata()
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }
}
