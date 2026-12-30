//! Interactive exec shares task identity checks with diagnostics. Only setup
//! takes the operation lock. Every session owns a separately killable subtree.
use super::{Process, Task, valid_args};
use crate::protocol::{
    EOF, ERROR, EXIT, INTERRUPT, RESIZE, STDERR, STDIN, STDOUT, read_frame, write_frame,
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{OFlags, fcntl_setfl},
    process::Signal,
    pty::{self, OpenptFlags},
    termios::{Winsize, tcsetwinsize},
};
use std::{
    fs::{self, File},
    io::{Error, ErrorKind, Read, Result, Write},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, Interest, unix::AsyncFd},
    net::{UnixStream, unix::ReadHalf},
    process::{Child, ChildStdin, Command},
    sync::{Semaphore, oneshot},
    time::{sleep, timeout},
};

// Bound the number of simultaneous helpers and their forwarding buffers.
static SESSIONS: Semaphore = Semaphore::const_new(128);
type Terminal = AsyncFd<File>;

fn resize(tty: &Terminal, rows: u16, cols: u16) -> Result<()> {
    if rows == 0 || cols == 0 {
        return Err(Error::other("invalid terminal dimensions"));
    }
    tcsetwinsize(
        tty.get_ref(),
        Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    Ok(())
}

fn spawn(mut command: Command, size: Option<(u16, u16)>) -> Result<(Child, Option<Terminal>)> {
    let tty = if let Some((rows, cols)) = size {
        let flags = OpenptFlags::RDWR | OpenptFlags::CLOEXEC | OpenptFlags::NOCTTY;
        let master = pty::openpt(flags)?;
        pty::grantpt(&master)?;
        pty::unlockpt(&master)?;
        let slave = pty::ioctl_tiocgptpeer(&master, flags)?;
        fcntl_setfl(&master, OFlags::NONBLOCK)?;
        // SAFETY: AsyncFd owns the master for the entire registration.
        let tty = unsafe { AsyncFd::register(File::from(master)) }?;
        resize(&tty, rows, cols)?;
        command
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        Some(tty)
    } else {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        None
    };
    Ok((command.kill_on_drop(true).spawn()?, tty))
}

async fn output(
    child: &mut Child,
    tty: Option<&Terminal>,
    socket: &mut tokio::net::unix::WriteHalf<'_>,
) -> Result<()> {
    let mut out = [0; 16384];
    if let Some(tty) = tty {
        loop {
            let result = tty
                .async_io(Interest::READABLE, |mut fd| fd.read(&mut out))
                .await;
            match result {
                Ok(0) => return Ok(()),
                // Linux PTY masters return EIO once the last slave closes.
                Err(e) if e.raw_os_error() == Some(libc::EIO) => return Ok(()),
                Ok(n) => write_frame(socket, STDOUT, &out[..n]).await?,
                Err(e) => return Err(e),
            }
        }
    }
    let mut err = [0; 16384];
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (mut out_open, mut err_open) = (true, true);
    while out_open || err_open {
        tokio::select! {
            n = stdout.read(&mut out), if out_open => match n? {
                0 => out_open = false,
                n => write_frame(socket, STDOUT, &out[..n]).await?,
            },
            n = stderr.read(&mut err), if err_open => match n? {
                0 => err_open = false,
                n => write_frame(socket, STDERR, &err[..n]).await?,
            },
        }
    }
    Ok(())
}

async fn send_input(
    tty: Option<&Terminal>,
    stdin: &mut Option<ChildStdin>,
    mut data: &[u8],
) -> Result<()> {
    if let Some(tty) = tty {
        while !data.is_empty() {
            let n = tty
                .async_io(Interest::WRITABLE, |mut fd| fd.write(data))
                .await?;
            if n == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            data = &data[n..];
        }
    } else if let Some(pipe) = stdin
        && let Err(e) = pipe.write_all(data).await
    {
        if e.kind() != ErrorKind::BrokenPipe {
            return Err(e);
        }
        *stdin = None;
    }
    Ok(())
}

// A full stdin pipe can prevent reading the next frame indefinitely. Check
// hangup only while backpressured, without queuing extra frames in memory.
async fn disconnected(socket: &UnixStream) -> Result<()> {
    loop {
        let mut fds = [PollFd::new(socket, PollFlags::RDHUP)];
        if poll(&mut fds, Some(&Timespec::default()))? != 0 {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        sleep(Duration::from_millis(250)).await;
    }
}

async fn interrupt(dir: &Path, id: &str) -> Result<()> {
    let pid = dir.join("pid");
    for ms in [1, 2, 4, 8, 16, 32, 64, 128, 256] {
        if pid.try_exists()? {
            break;
        }
        sleep(Duration::from_millis(ms)).await;
    }
    let process = Process::from_file(&pid, id)?;
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or(ErrorKind::InvalidData)?;
    let scope = format!("/roka-{id}.scope/{name}");
    let groups = fs::read_to_string(format!("/proc/{}/cgroup", process.pid))?;
    if !groups
        .lines()
        .any(|line| line.starts_with("0::/") && line.ends_with(&scope))
    {
        return Err(Error::other("unexpected exec process"));
    }
    process.signal(Signal::INT)
}

async fn input(
    mut reader: ReadHalf<'_>,
    mut stdin: Option<ChildStdin>,
    tty: Option<&Terminal>,
    dir: &Path,
    id: &str,
) -> Result<()> {
    let mut eof = false;
    loop {
        let (kind, payload) = read_frame(&mut reader).await?;
        let data = match (kind, payload.as_slice()) {
            (STDIN, bytes) if !eof => bytes,
            (EOF, []) if !eof => {
                eof = true;
                if tty.is_none() {
                    stdin.take();
                    continue;
                }
                b"\x04"
            }
            (INTERRUPT, []) if tty.is_some() => b"\x03",
            (INTERRUPT, []) => {
                interrupt(dir, id).await?;
                continue;
            }
            (RESIZE, &[a, b, c, d]) if tty.is_some() => {
                resize(
                    tty.unwrap(),
                    u16::from_be_bytes([a, b]),
                    u16::from_be_bytes([c, d]),
                )?;
                continue;
            }
            _ => return Err(Error::other("invalid exec input frame")),
        };
        tokio::select! {
            biased;
            result = send_input(tty, &mut stdin, data) => result?,
            result = disconnected(reader.as_ref()) => return result,
        }
    }
}

async fn pump(
    socket: &mut UnixStream,
    child: &mut Child,
    tty: Option<&Terminal>,
    dir: &Path,
    id: &str,
) -> Result<u8> {
    let (reader, mut writer) = socket.split();
    let stdin = child.stdin.take();
    tokio::select! {
        Err(e) = input(reader, stdin, tty, dir, id) => Err(e),
        result = async {
            output(child, tty, &mut writer).await?;
            child.wait().await?.code().and_then(|code| u8::try_from(code).ok())
                .ok_or(Error::other("exec helper stopped without an exit status"))
        } => result,
    }
}

impl Task {
    pub async fn exec_stream(
        &self,
        args: &[String],
        tty: Option<(u16, u16)>,
        mut socket: UnixStream,
    ) -> Result<()> {
        if !valid_args(args) {
            return write_frame(
                &mut socket,
                ERROR,
                b"invalid or oversized task exec request",
            )
            .await;
        }
        let Ok(permit) = SESSIONS.try_acquire() else {
            return write_frame(&mut socket, ERROR, b"too many interactive sessions").await;
        };
        let task = self.clone();
        let args = args.to_owned();
        let (mut reply, receiver) = oneshot::channel();
        // Cancellation of the daemon request must not skip subtree cleanup.
        tokio::spawn(async move {
            let _permit = permit;
            let result = task.session(&args, tty, &mut socket, &mut reply).await;
            let sent = timeout(Duration::from_secs(5), async {
                match result {
                    Ok(code) => write_frame(&mut socket, EXIT, &[code]).await,
                    Err(e) => write_frame(&mut socket, ERROR, e.to_string().as_bytes()).await,
                }
            })
            .await
            .unwrap_or_else(|_| Err(ErrorKind::TimedOut.into()));
            let _ = reply.send(sent);
        });
        receiver
            .await
            .map_err(|_| Error::other("exec session stopped"))?
    }

    async fn session(
        &self,
        args: &[String],
        size: Option<(u16, u16)>,
        socket: &mut UnixStream,
        reply: &mut oneshot::Sender<Result<()>>,
    ) -> Result<u8> {
        let (dir, mut child, tty) = {
            let _guard = tokio::select! {
                biased;
                _ = reply.closed() => return Err(ErrorKind::Interrupted.into()),
                Err(e) = disconnected(socket) => return Err(e),
                guard = self.inner.operations.lock() => guard,
            };
            let mode = if size.is_some() {
                "task-tty"
            } else {
                "task-stream"
            };
            let (command, dir, _) = self.prepare_exec(args, mode)?;
            let (child, tty) = spawn(command, size)?;
            (dir, child, tty)
        };
        let result = tokio::select! {
            _ = reply.closed() => Err(ErrorKind::Interrupted.into()),
            result = pump(socket, &mut child, tty.as_ref(), dir.path(), &self.inner.id) => result,
        };
        if result.is_err() {
            // Reap the launcher first so it cannot publish a late child.
            // The child also has PDEATHSIG. Kill any remaining descendants.
            let _ = child.kill().await;
            let mut cleanup = super::super::runtime::command()?;
            cleanup
                .arg("task-stream-kill")
                .arg(&self.inner.id)
                .arg(dir.path().file_name().ok_or(ErrorKind::InvalidData)?);
            if !timeout(Duration::from_secs(5), cleanup.status())
                .await??
                .success()
            {
                return Err(Error::other("failed to clean up exec session"));
            }
        } else if !dir.path().join("pid").is_file() {
            return Err(Error::other("exec failed before command startup"));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    async fn exercise<F: Future<Output = Result<()>>>(
        script: &str,
        size: Option<(u16, u16)>,
        client: impl FnOnce(UnixStream) -> F,
    ) -> Result<()> {
        let _fds = crate::TEST_FDS.read().await;
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        if size.is_some() {
            // SAFETY: match the launcher's two async-signal-safe syscalls.
            unsafe {
                command.pre_exec(|| {
                    rustix::process::setsid()?;
                    rustix::process::ioctl_tiocsctty(std::os::fd::BorrowedFd::borrow_raw(0))?;
                    Ok(())
                });
            }
        }
        let (mut child, tty) = spawn(command, size)?;
        let (mut server, peer) = UnixStream::pair()?;
        let daemon = async {
            let code = pump(
                &mut server,
                &mut child,
                tty.as_ref(),
                Path::new("."),
                "test",
            )
            .await?;
            write_frame(&mut server, EXIT, &[code]).await
        };
        let result = timeout(Duration::from_secs(5), async {
            tokio::try_join!(daemon, client(peer))
        })
        .await;
        if child.try_wait()?.is_none() {
            child.kill().await?;
        }
        result??;
        Ok(())
    }

    #[tokio::test]
    async fn full_duplex_pipes_preserve_binary_data_stderr_and_exit() -> Result<()> {
        exercise(
            "cat; printf error >&2; exit 42",
            None,
            |mut socket| async move {
                let (mut reader, mut writer) = socket.split();
                let send = async {
                    for n in 0..4 {
                        write_frame(&mut writer, STDIN, &vec![n; 65536]).await?;
                    }
                    write_frame(&mut writer, EOF, &[]).await
                };
                let receive = async {
                    let (mut out, mut err) = (Vec::new(), Vec::new());
                    loop {
                        let (kind, data) = read_frame(&mut reader).await?;
                        match kind {
                            STDOUT => out.extend(data),
                            STDERR => err.extend(data),
                            EXIT => {
                                assert_eq!(data, [42]);
                                break;
                            }
                            _ => panic!("invalid output frame"),
                        }
                    }
                    assert_eq!(out.len(), 4 * 65536);
                    assert!(
                        out.iter()
                            .enumerate()
                            .all(|(i, &v)| v as usize == i / 65536)
                    );
                    assert_eq!(err, b"error");
                    Ok::<_, Error>(())
                };
                tokio::try_join!(send, receive)?;
                Ok(())
            },
        )
        .await
    }

    #[tokio::test]
    async fn controlling_terminal_resizes_and_interrupts_foreground_process() -> Result<()> {
        let script = "trap 'exit 23' INT; stty size </dev/tty; read a; stty size; read b";
        exercise(script, Some((24, 80)), |mut socket| async move {
            for expected in ["24 80", "37 120"] {
                let mut out = String::new();
                while !out.contains(expected) {
                    let (kind, bytes) = read_frame(&mut socket).await?;
                    assert_eq!(kind, STDOUT, "{out}");
                    out.push_str(&String::from_utf8_lossy(&bytes));
                }
                if expected == "24 80" {
                    write_frame(&mut socket, RESIZE, &[0, 37, 0, 120]).await?;
                    write_frame(&mut socket, STDIN, b"next\n").await?;
                }
            }
            write_frame(&mut socket, INTERRUPT, &[]).await?;
            loop {
                let (kind, bytes) = read_frame(&mut socket).await?;
                if kind == EXIT {
                    assert_eq!(bytes, [23]);
                    return Ok(());
                }
            }
        })
        .await
    }

    #[tokio::test]
    async fn disconnect_cancels_even_a_blocked_stdin_pipe() {
        let err = exercise("exec sleep 30", None, |mut socket| async move {
            write_frame(&mut socket, STDIN, &vec![0; 65536]).await?;
            write_frame(&mut socket, STDIN, &vec![0; 65536]).await
        })
        .await
        .unwrap_err();
        assert!(matches!(
            err.kind(),
            ErrorKind::ConnectionAborted | ErrorKind::UnexpectedEof
        ));
    }
}
