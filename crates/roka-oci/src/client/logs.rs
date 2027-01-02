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

mod timestamps;
pub use timestamps::{LogOptions, parse_since};

pub(crate) const MAX: u64 = 64 * 1024 * 1024;
// Larger batches amortize the lock and blocking-read handoff on bulk streams.
const BATCH: u64 = 512 * 1024;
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
pub(crate) struct Writer {
    raw: File,
    times: File,
}

#[cfg(target_os = "linux")]
pub(crate) fn create(path: &Path, capacity: u64) -> Result<Writer> {
    Ok(Writer {
        raw: create_ring(path, capacity)?,
        times: create_ring(&path.with_extension("times"), BATCH)?,
    })
}

#[cfg(target_os = "linux")]
fn create_ring(path: &Path, capacity: u64) -> Result<File> {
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
pub(crate) fn append(file: &Writer, data: &[u8]) -> Result<()> {
    append_at(
        file,
        data,
        time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64,
    )
}

#[cfg(target_os = "linux")]
fn append_at(file: &Writer, data: &[u8], ns: i64) -> Result<()> {
    file.raw.lock()?;
    let _unlock = Unlock(&file.raw);
    let start = Cursor::read(&file.raw)?.end;
    // Write the index before publishing the new byte cursor. The plain stream
    // remains the source of truth and its original on-disk format is unchanged.
    let mut record = [0; 16];
    record[..8].copy_from_slice(&start.to_le_bytes());
    record[8..].copy_from_slice(&ns.to_le_bytes());
    append_ring(&file.times, &record)?;
    write_locked(&file.raw, data)
}

#[cfg(target_os = "linux")]
fn append_ring(file: &File, data: &[u8]) -> Result<()> {
    file.lock()?;
    let _unlock = Unlock(file);
    write_locked(file, data)
}

#[cfg(target_os = "linux")]
fn write_locked(file: &File, data: &[u8]) -> Result<()> {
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

fn read(file: &File, position: Option<u64>, limit: u64) -> Result<(Vec<u8>, u64, bool)> {
    file.lock_shared()?;
    let _unlock = Unlock(file);
    let cursor = Cursor::read(file)?;
    let end = cursor.end.min(limit);
    // A wrap can retire the entire snapshot. Only count gaps up to its end.
    let position = position
        .unwrap_or_else(|| end.saturating_sub(BATCH))
        .max(cursor.first.min(end));
    let size = end.saturating_sub(position).min(BATCH) as usize;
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
    let snapshot = |file: Arc<File>, position| {
        tokio::task::spawn_blocking(move || read(&file, position, u64::MAX))
    };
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
fn snapshot_range(file: &File, mut lines: Option<usize>) -> Result<std::ops::Range<u64>> {
    let mut end = None;
    let mut limit = u64::MAX;
    let mut last = true;
    let mut buffer = Vec::new();
    loop {
        file.lock_shared()?;
        let unlock = Unlock(file);
        let cursor = Cursor::read(file)?;
        let Some(lines) = lines.as_mut() else {
            return Ok(0..cursor.end);
        };
        let end = *end.get_or_insert(cursor.end);
        limit = limit.min(end);
        if *lines == 0 {
            return Ok(end..end);
        }
        if cursor.first >= limit {
            return Ok(cursor.first.min(end)..end);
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
                *lines -= 1;
                if *lines == 0 {
                    return Ok(start + offset as u64 + 1..end);
                }
            }
            last = false;
        }
        if start == cursor.first {
            return Ok(start..end);
        }
        limit = start;
    }
}

pub(super) async fn copy_until(
    path: &Path,
    output: impl tokio::io::AsyncWrite + Unpin,
    done: tokio::sync::watch::Receiver<bool>,
    tail: Option<usize>,
) -> Result<u64> {
    copy_options(
        path,
        output,
        done,
        LogOptions {
            tail,
            ..Default::default()
        },
    )
    .await
}

pub(super) async fn copy_options(
    path: &Path,
    mut output: impl tokio::io::AsyncWrite + Unpin,
    mut done: tokio::sync::watch::Receiver<bool>,
    options: LogOptions,
) -> Result<u64> {
    let tail = options.tail;
    let mut timed = timestamps::Reader::new(path, options)?;

    let mut subscription: Option<Option<AsyncFd<File>>> = None;
    let result = async {
        let file = Arc::new(open(path, false)?);
        // Read immediately. A short command often exits during the first read.
        // Subscribe only when the command is still running after that burst.
        let subscribe_at = tokio::time::Instant::now() + std::time::Duration::from_millis(3);
        let mut skipped = 0;
        // Non-following readers start finished. A live reader must still drain
        // any writes up to exit, even if the command exits during the tail scan.
        let snapshot = *done.borrow();
        let (mut cursor, limit) = if snapshot || tail.is_some() {
            let source = file.clone();
            let range =
                tokio::task::spawn_blocking(move || snapshot_range(&source, tail)).await??;
            (range.start, if snapshot { range.end } else { u64::MAX })
        } else {
            (0, u64::MAX)
        };
        // A writer that produces bursts smaller than a batch should still reach
        // the destination in full-size chunks. Hold a partial batch briefly while
        // more data is arriving; an idle stream flushes after this window.
        let coalesce = std::time::Duration::from_micros(500);
        let mut pending: Vec<u8> = Vec::new();
        loop {
            // Read the completion flag first so an exit racing the read always
            // gets a final pass. The runtime flushes both rings before reporting exit.
            let finished = *done.borrow_and_update();
            let source = file.clone();
            let ((data, end, linked), reader) = tokio::task::spawn_blocking(move || {
                let chunk = read(&source, Some(cursor), limit)?;
                if let Some(reader) = &mut timed {
                    reader.refresh()?;
                }
                Ok::<_, Error>((chunk, timed))
            })
            .await??;
            timed = reader;
            // The ring can retire unread bytes before the first read or while
            // the destination is blocked. Count only gaps, not bytes delivered.
            skipped += end - data.len() as u64 - cursor;
            let full = data.len() == BATCH as usize;
            let data = match &mut timed {
                Some(reader) => reader.render(&data, end, cursor)?,
                None => data,
            };
            cursor = end;
            if pending.is_empty() && (full || finished || !linked || subscription.is_none()) {
                output.write_all(&data).await?;
                if full && cursor < limit {
                    continue;
                }
                output.flush().await?;
                if finished || !linked {
                    return Ok(skipped);
                }
            } else {
                pending.extend_from_slice(&data);
                let batch = full || pending.len() >= BATCH as usize;
                if batch || finished || !linked || subscription.is_none() {
                    output.write_all(&pending).await?;
                    pending.clear();
                    if batch && cursor < limit {
                        continue;
                    }
                    output.flush().await?;
                    if finished || !linked {
                        return Ok(skipped);
                    }
                }
            }
            if let Some(ref events) = subscription {
                let deadline =
                    (!pending.is_empty()).then(|| tokio::time::Instant::now() + coalesce);
                tokio::select! {
                    event = change(Option::as_ref(events)) => event?,
                    changed = done.changed() => if changed.is_err() {return Ok(skipped);},
                    _ = async {
                        match deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        if !pending.is_empty() {
                            output.write_all(&pending).await?;
                            pending.clear();
                            output.flush().await?;
                        }
                    }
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
    .await;
    if let Some(Some(events)) = subscription.take() {
        // Closing an inotify descriptor can block; never do that on the
        // runtime thread that carries live commands.
        drop(tokio::task::spawn_blocking(move || drop(events)));
    }
    result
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
async fn snapshot_stops_at_its_initial_end_even_if_the_ring_wraps() {
    for tail in [None, Some(1)] {
        for wrap in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("log");
            let file = create(&path, 2 * BATCH).unwrap();
            append(&file, b"older\n").unwrap();
            append(&file, &vec![b'x'; BATCH as usize + 8]).unwrap();
            let (_, done) = tokio::sync::watch::channel(true);
            let (mut reader, writer) = tokio::io::duplex(1024);
            let copy = copy_until(&path, writer, done, tail);
            let consume = async {
                // Stall the first batch until the writer has advanced the ring.
                let mut output = vec![reader.read_u8().await.unwrap()];
                if wrap {
                    append(&file, &vec![b'y'; 3 * BATCH as usize]).unwrap();
                } else {
                    append(&file, b"later\n").unwrap();
                }
                reader.read_to_end(&mut output).await.unwrap();
                output
            };
            let (skipped, output) = tokio::join!(copy, consume);
            let mut expected = if tail.is_some() {
                vec![]
            } else {
                b"older\n".to_vec()
            };
            expected.extend_from_slice(&vec![b'x'; BATCH as usize + 8]);
            let lost = if wrap {
                expected.len() - BATCH as usize
            } else {
                0
            };
            assert_eq!(skipped.unwrap(), lost as u64);
            assert_eq!(output.len(), expected.len() - lost);
            assert_eq!(output, expected[..output.len()]);
        }
    }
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
