//! One bounded disk ring per task stream. The header records byte positions,
//! not physical offsets. A follower therefore distinguishes a wrap from new
//! data at the same offset, including while the daemon is restarting.
use std::{
    fs::File,
    io::{Error, Read, Result},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::Path,
    sync::Arc,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, unix::AsyncFd};

pub(crate) const MAX: u64 = 64 * 1024 * 1024;
const BATCH: u64 = 64 * 1024;
const HEADER: u64 = 24;

struct Cursor {
    capacity: u64,
    first: u64,
    end: u64,
}

impl Cursor {
    fn read(file: &File) -> Result<Self> {
        let mut header = [0; HEADER as usize];
        file.read_exact_at(&mut header, 0)?;
        let word = |i| u64::from_le_bytes(header[i..i + 8].try_into().unwrap());
        let capacity = word(0);
        let first = word(8);
        let end = word(16);
        if !(1..=MAX).contains(&capacity) || first > end || end - first > capacity {
            return Err(Error::other("Invalid task log cursor"));
        }
        Ok(Self {
            capacity,
            first,
            end,
        })
    }

    fn segments(&self, position: u64, size: usize) -> (u64, usize) {
        let offset = position % self.capacity;
        (HEADER + offset, size.min((self.capacity - offset) as usize))
    }
}

// All locks are brief and cover only synchronous file I/O, never a socket,
// follow wait, or client write. A stopped process automatically releases them.
struct Unlock<'a>(&'a File);
impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn open(path: &Path, create: bool) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(Error::other("Unsafe task log file"));
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
pub(crate) fn create(path: &Path, capacity: u64) -> Result<File> {
    let file = open(path, true)?;
    if file.metadata()?.len() == 0 {
        let mut header = [0; HEADER as usize];
        header[..8].copy_from_slice(&capacity.to_le_bytes());
        file.write_all_at(&header, 0)?;
    }
    if Cursor::read(&file)?.capacity != capacity || file.metadata()?.len() > capacity + HEADER {
        return Err(Error::other("Invalid task log capacity"));
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
pub(crate) fn append(file: &File, data: &[u8]) -> Result<()> {
    file.lock()?;
    let _unlock = Unlock(file);
    let cursor = Cursor::read(file)?;
    let end = cursor
        .end
        .checked_add(data.len() as u64)
        .ok_or(Error::other("Task log cursor overflow"))?;
    // A previous interrupted write may already have retired a larger prefix.
    let first = cursor.first.max(end.saturating_sub(cursor.capacity));
    let data = &data[data.len().saturating_sub(cursor.capacity as usize)..];
    // Invalidate the portion about to be overwritten before touching payload.
    // If the writer dies here, the readable suffix still belongs to this stream.
    let retained = first.min(cursor.end);
    if retained > cursor.first {
        file.write_all_at(&retained.to_le_bytes(), 8)?;
    }
    let (at, split) = cursor.segments(end - data.len() as u64, data.len());
    file.write_all_at(&data[..split], at)?;
    file.write_all_at(&data[split..], HEADER)?;
    let mut positions = [0; 16];
    positions[..8].copy_from_slice(&first.to_le_bytes());
    positions[8..].copy_from_slice(&end.to_le_bytes());
    file.write_all_at(&positions, 8)
}

fn read(file: &File, position: Option<u64>) -> Result<(Vec<u8>, u64, bool)> {
    file.lock_shared()?;
    let _unlock = Unlock(file);
    let cursor = Cursor::read(file)?;
    let position = position
        .unwrap_or_else(|| cursor.end.saturating_sub(BATCH))
        .max(cursor.first);
    let size = cursor.end.saturating_sub(position).min(BATCH) as usize;
    let (at, split) = cursor.segments(position, size);
    let mut data = vec![0; size];
    file.read_exact_at(&mut data[..split], at)?;
    file.read_exact_at(&mut data[split..], HEADER)?;
    Ok((data, position + size as u64, file.metadata()?.nlink() != 0))
}

#[cfg(target_os = "linux")]
fn watch(path: &Path) -> Result<AsyncFd<File>> {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
    inotify::add_watch(
        &fd,
        path,
        WatchFlags::MODIFY | WatchFlags::ATTRIB | WatchFlags::DELETE_SELF,
    )?;
    // SAFETY: this nonblocking inotify descriptor is owned by the registration.
    Ok(unsafe { AsyncFd::register(File::from(fd)) }?)
}

#[cfg(not(target_os = "linux"))]
fn watch(_path: &Path) -> Result<AsyncFd<File>> {
    Err(Error::other("No inotify"))
}

async fn change(events: Option<&AsyncFd<File>>) -> Result<()> {
    let Some(events) = events else {
        // Reaching the per-user inotify limit must not lose a subscription.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        return Ok(());
    };
    loop {
        let mut ready = events.readable().await?;
        if let Ok(result) = ready.try_io(|events| events.get_ref().read(&mut [0; 4096])) {
            return result.map(|_| ());
        }
    }
}

pub(crate) async fn stream(path: &Path, follow: bool) -> Result<DuplexStream> {
    let file = Arc::new(open(path, false)?);
    let events = if follow { watch(path).ok() } else { None };
    let snapshot =
        |file: Arc<File>, position| tokio::task::spawn_blocking(move || read(&file, position));
    // Subscribe before taking the first snapshot to avoid missing an exit.
    let mut batch = snapshot(file.clone(), None).await??;
    let (reader, mut writer) = tokio::io::duplex(8192);
    tokio::spawn(async move {
        loop {
            let (data, position, linked) = batch;
            if writer.write_all(&data).await.is_err() || !follow || !linked {
                return;
            }
            if data.len() < BATCH as usize {
                tokio::select! {
                    result=change(events.as_ref())=>if result.is_err(){return},
                    _=writer.read_u8()=>return,
                }
            }
            match snapshot(file.clone(), Some(position)).await {
                Ok(Ok(next)) => batch = next,
                _ => return,
            }
        }
    });
    Ok(reader)
}

// Scan a fixed snapshot backwards, releasing the ring lock between
// batches. Writers may retire a prefix during the scan. Never seek below
// the new first byte, nor count concurrent appends against the tail.
fn tail_start(file: &File, mut lines: usize) -> Result<u64> {
    let mut end = None;
    let mut last = true;
    let mut buffer = Vec::new();
    loop {
        file.lock_shared()?;
        let unlock = Unlock(file);
        let cursor = Cursor::read(file)?;
        let limit = end.unwrap_or(cursor.end);
        if lines == 0 || cursor.first >= limit {
            return Ok(limit.max(cursor.first));
        }
        let start = limit.saturating_sub(BATCH).max(cursor.first);
        let size = (limit - start) as usize;
        buffer.resize(size, 0);
        let (at, split) = cursor.segments(start, size);
        file.read_exact_at(&mut buffer[..split], at)?;
        file.read_exact_at(&mut buffer[split..], HEADER)?;
        drop(unlock);
        for (offset, &byte) in buffer.iter().enumerate().rev() {
            if byte == b'\n' && !last {
                lines -= 1;
                if lines == 0 {
                    return Ok(start + offset as u64 + 1);
                }
            }
            last = false;
        }
        if start == cursor.first {
            return Ok(start);
        }
        end = Some(start);
    }
}

pub(super) async fn copy_until(
    path: &Path,
    mut output: impl tokio::io::AsyncWrite + Unpin,
    mut done: tokio::sync::watch::Receiver<bool>,
    tail: Option<usize>,
) -> Result<u64> {
    let file = Arc::new(open(path, false)?);
    // Read immediately. A short command often exits during the first read.
    // Closing inotify descriptors can block the guest's single I/O thread,
    // so only subscribe when the command is still running after that burst.
    let subscribe_at = tokio::time::Instant::now() + std::time::Duration::from_millis(3);
    let mut subscription = None;
    let mut skipped = 0;
    let mut cursor = match tail {
        Some(lines) => {
            let source = file.clone();
            tokio::task::spawn_blocking(move || tail_start(&source, lines)).await??
        }
        None => 0,
    };
    loop {
        // Read the completion flag first so an exit racing the read always
        // gets a final pass. The runtime flushes both rings before reporting exit.
        let finished = *done.borrow_and_update();
        let source = file.clone();
        let (data, end, linked) =
            tokio::task::spawn_blocking(move || read(&source, Some(cursor))).await??;
        // The ring can retire unread bytes before the first read or while
        // the destination is blocked. Count only gaps, not bytes delivered.
        skipped += end - data.len() as u64 - cursor;
        output.write_all(&data).await?;
        cursor = end;
        if data.len() == BATCH as usize {
            continue;
        }
        output.flush().await?;
        if finished || !linked {
            return Ok(skipped);
        }
        if let Some(ref events) = subscription {
            tokio::select! {
                event = change(Option::as_ref(events)) => event?,
                changed = done.changed() => if changed.is_err() {return Ok(skipped);},
            }
        } else {
            tokio::select! {
                biased;
                changed = done.changed() => if changed.is_err() {return Ok(skipped);},
                _ = tokio::time::sleep_until(subscribe_at) => {
                    subscription = Some(watch(path).ok());
                }
            }
            // Unconditionally re-read once armed. This includes any writes
            // between our snapshot and installing the watch.
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn foreground_copy_streams_before_exit_and_drains_the_final_write() {
    use tokio::time::{Duration, timeout};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let file = create(&path, 1024).unwrap();
    let (send, done) = tokio::sync::watch::channel(false);
    let (mut reader, writer) = tokio::io::duplex(64);
    let copy = copy_until(&path, writer, done, None);
    let app = async {
        let mut data = [0; 5];
        append(&file, b"first").unwrap();
        reader.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"first");
        append(&file, b"early").unwrap();
        reader.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"early");
        append(&file, b"later").unwrap();
        reader.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"later");
        append(&file, b"final").unwrap();
        send.send_replace(true);
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).await.unwrap();
        assert_eq!(&tail, b"final");
    };
    timeout(Duration::from_secs(2), async {
        let (copied, ()) = tokio::join!(copy, app);
        assert_eq!(copied.unwrap(), 0);
    })
    .await
    .unwrap();
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn foreground_copy_counts_gaps_before_and_during_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let file = create(&path, 4).unwrap();
    append(&file, b"123456").unwrap();
    let (send, done) = tokio::sync::watch::channel(false);
    let (mut reader, writer) = tokio::io::duplex(1);
    let copy = copy_until(&path, writer, done, None);
    let app = async {
        // The first batch is in memory but still blocked on the one-byte pipe.
        assert_eq!(reader.read_u8().await.unwrap(), b'3');
        append(&file, b"abcdefghi").unwrap();
        send.send_replace(true);
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"456fghi");
    };
    let (copied, ()) = tokio::join!(copy, app);
    assert_eq!(copied.unwrap(), 2 + 5);
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn finished_copy_reads_more_than_one_batch_and_preserves_ring_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let file = create(&path, BATCH + 10).unwrap();
    append(&file, &[1; 20]).unwrap();
    append(&file, &vec![2; BATCH as usize]).unwrap();
    let mut output = Vec::new();
    let (_, done) = tokio::sync::watch::channel(true);
    copy_until(&path, &mut output, done, None).await.unwrap();
    assert_eq!(output.len(), BATCH as usize + 10);
    assert_eq!(output[..10], [1; 10]);
    assert!(output[10..].iter().all(|byte| *byte == 2));
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn tail_counts_lines_across_wraps_batches_and_missing_final_newlines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let file = create(&path, BATCH + 16).unwrap();
    append(&file, &vec![b'x'; BATCH as usize + 8]).unwrap();
    append(&file, b"\nfirst\nsecond\n\n").unwrap();
    let tail = async |n| {
        let mut data = vec![];
        let (_, done) = tokio::sync::watch::channel(true);
        copy_until(&path, &mut data, done, Some(n)).await.unwrap();
        data
    };
    assert!(tail(0).await.is_empty());
    assert_eq!(tail(1).await, b"\n");
    assert_eq!(tail(2).await, b"second\n\n");
    assert_eq!(tail(3).await, b"first\nsecond\n\n");
    append(&file, &vec![0xff; BATCH as usize + 1]).unwrap();
    assert_eq!(tail(1).await, vec![0xff; BATCH as usize + 1]);
    assert_eq!(tail(usize::MAX).await.len(), BATCH as usize + 16);
}
