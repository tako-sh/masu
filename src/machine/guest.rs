use super::*;
use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::unix::AsyncFd,
    net::UnixStream,
    process::Child,
    task::{JoinSet, LocalSet},
    time::timeout,
};

async fn state() -> io::Result<State> {
    let (containers, ports) = roka_oci::client::machine_state()
        .await
        .map_err(Error::other)?;
    Ok(State {
        containers,
        ports,
        ..State::default()
    })
}

async fn output(stream: &mut UnixStream, child: &mut Child) -> io::Result<()> {
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (mut out, mut err) = (vec![0; STREAM_CHUNK], vec![0; STREAM_CHUNK]);
    let (mut a, mut b) = (true, true);
    while a || b {
        tokio::select! {
            n = stdout.read(&mut out), if a => {
                let n=n?;
                a=n!=0;
                if a { frame(stream,STDOUT,&out[..n]).await?; }
            },
            n = stderr.read(&mut err), if b => {
                let n=n?;
                b=n!=0;
                if b { frame(stream,STDERR,&err[..n]).await?; }
            },
            signal = stream.read_u8() => {
                if signal? != 3 { return Err(Error::other("invalid interrupt")); }
                interrupt(child);
            }
        }
    }
    let status = child.wait().await?;
    frame(stream, EXIT, &[status.code().unwrap_or(1) as u8]).await
}

fn interrupt(child: &Child) {
    if let Some(pid) = child.id() {
        // SAFETY: this is our unreaped child in its own process group.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGINT);
        }
    }
}

async fn build(mut stream: UnixStream, cmd: Command) -> io::Result<()> {
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .arg("__roka-child")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&cmd)?)
        .await?;
    let result = output(&mut stream, &mut child).await;
    if result.is_err() {
        interrupt(&child);
        let _ = timeout(Duration::from_secs(15), child.wait()).await;
    }
    result
}

// CLI code writes to bounded streams, never to the agent's own stdout.
// Only builds need a separate process for their inherited stdio and helpers.
async fn execute(mut stream: UnixStream, cmd: Command) -> io::Result<()> {
    if cmd.session().is_some()
        && let Command::Exec {
            container,
            command,
            size,
            ..
        } = cmd
    {
        return match roka_oci::client::exec_stream(container, command, size).await {
            Ok(mut runtime) => relay_session(&mut stream, &mut runtime).await,
            Err(e) => frame(&mut stream, 7, e.to_string().as_bytes()).await,
        };
    }
    if matches!(cmd, Command::Build(_)) {
        return build(stream, cmd).await;
    }
    let refresh = changes_ports(&cmd);
    let project = match &cmd {
        Command::Compose(args) => args.published_project(),
        _ => None,
    };
    let foreground = matches!(&cmd, Command::Run(args) if !args.detach)
        || matches!(&cmd, Command::Compose(args) if args.foreground());
    let (mut stdout, out) = tokio::io::duplex(STREAM_CHUNK);
    let (mut stderr, err) = tokio::io::duplex(STREAM_CHUNK);
    let (interrupt, stop) = tokio::sync::oneshot::channel();
    let mut interrupt = Some(interrupt);
    let command = crate::dispatch(cmd, out, err, async {
        let _ = stop.await;
        Ok(())
    });
    tokio::pin!(command);
    let mut response = None;
    let (mut a, mut b) = (true, true);
    let (mut buf, mut errors) = (vec![0; STREAM_CHUNK], vec![0; STREAM_CHUNK]);
    let relay: io::Result<()> = async {
        while a || b || response.is_none() {
            tokio::select! {
                result = &mut command, if response.is_none() => response = Some(result),
                n = stdout.read(&mut buf), if a => {
                    let n = n?;
                    a = n != 0;
                    if a { frame(&mut stream, STDOUT, &buf[..n]).await?; }
                }
                n = stderr.read(&mut errors), if b => {
                    let n = n?;
                    b = n != 0;
                    if b { frame(&mut stream, STDERR, &errors[..n]).await?; }
                }
                signal = stream.read_u8(), if interrupt.is_some() => {
                    if !matches!(signal, Ok(3)) {
                        return Err(Error::other("host disconnected"));
                    }
                    if let Some(sender) = interrupt.take() {
                        let _ = sender.send(());
                    }
                    if !foreground {
                        response = Some(Ok(130));
                        break;
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = relay {
        // Either the input or output side can notice a disconnect first.
        // Let a foreground run stop and remove its container in both cases.
        if foreground && response.is_none() {
            drop((interrupt, stdout, stderr));
            let _ = timeout(Duration::from_secs(15), &mut command).await;
        }
        return Err(error);
    }
    let code = match response.unwrap() {
        Ok(code) => code,
        Err(e) => {
            frame(&mut stream, STDERR, format!("roka: {e}\n").as_bytes()).await?;
            1
        }
    };
    frame(&mut stream, EXIT, &[code]).await?;
    // The host requests a fresh port snapshot after taking its publication
    // lock. Reuse this socket and never replay the completed command.
    if refresh
        && matches!(
            timeout(Duration::from_secs(5), stream.read_u8()).await,
            Ok(Ok(READ_PORTS))
        )
    {
        let mut status = state().await?;
        if let Some(name) = project {
            status.compose_ports = roka_compose::containers(&name)
                .await
                .map_err(Error::other)?
                .into_iter()
                .flat_map(|c| c.ports.into_iter().map(|(port, _)| port))
                .collect();
        }
        send(&mut stream, &status).await?;
    }
    Ok(())
}

// Only the systemd unit can issue FITRIM. The caller supplies no path,
// executable or arguments to the privileged side of the guest boundary.
async fn trim() -> io::Result<String> {
    let socket = UnixStream::connect("/run/roka-trim.sock").await?;
    let mut message = String::new();
    timeout(
        Duration::from_secs(60),
        socket.take(4096).read_to_string(&mut message),
    )
    .await??;
    if !message.starts_with("/home:") {
        return Err(Error::other(
            "guest data disk trim failed or discard is unavailable",
        ));
    }
    Ok(message.trim().to_owned())
}

fn memory() -> io::Result<GuestMemory> {
    let info = std::fs::read_to_string("/proc/meminfo")?;
    let kib = |key: &str| -> io::Result<u64> {
        info.lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|s| s.split_whitespace().next()?.parse().ok())
            .ok_or_else(|| Error::other("missing guest memory metrics"))
    };
    Ok(GuestMemory {
        total_kib: kib("MemTotal:")?,
        available_kib: kib("MemAvailable:")?,
    })
}

async fn docker_socket() -> io::Result<UnixStream> {
    let path = roka_oci::run_dir().join("docker.sock");
    if let Ok(socket) = UnixStream::connect(&path).await {
        return Ok(socket);
    }
    let status = tokio::process::Command::new("/usr/bin/systemctl")
        .args(["--user", "start", "roka-docker.service"])
        .status()
        .await?;
    if !status.success() {
        return Err(Error::other("failed to start guest Docker adapter"));
    }
    loop {
        match UnixStream::connect(&path).await {
            Ok(socket) => return Ok(socket),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

// AF_VSOCK socket option numbers from linux/vm_sockets.h. A 1 MiB buffer
// ceiling matches the host-side port allocation and lets a bulk stream keep
// more data in flight across the guest boundary.
const SO_VM_SOCKETS_BUFFER_SIZE: libc::c_int = 0;
const SO_VM_SOCKETS_BUFFER_MAX_SIZE: libc::c_int = 2;
const VSOCK_BUFFER: u64 = 1024 * 1024;

fn tune_vsock(fd: std::os::fd::RawFd) {
    let size = VSOCK_BUFFER;
    let len = std::mem::size_of::<u64>() as libc::socklen_t;
    // SAFETY: a valid descriptor owned by this process and a stack value.
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::AF_VSOCK,
            SO_VM_SOCKETS_BUFFER_MAX_SIZE,
            (&size as *const u64).cast(),
            len,
        );
        let _ = libc::setsockopt(
            fd,
            libc::AF_VSOCK,
            SO_VM_SOCKETS_BUFFER_SIZE,
            (&size as *const u64).cast(),
            len,
        );
    }
}

async fn handle(mut stream: UnixStream) -> io::Result<()> {
    tune_vsock(stream.as_raw_fd());
    match timeout(Duration::from_secs(15), receive(&mut stream)).await?? {
        Request::BindEvents => {
            let root = std::fs::File::open("/mnt/roka")?;
            let mut device = std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/roka-notify")?;
            loop {
                let events: Vec<roka_oci::bind_events::BindEvent> = receive(&mut stream).await?;
                // A file may already have disappeared by the time we open it.
                device = tokio::task::spawn_blocking({
                    let root = root.try_clone()?;
                    move || {
                        for event in events {
                            let _ = event.emit(&root, &mut device);
                        }
                        device
                    }
                })
                .await?;
            }
        }
        Request::Host(request) => {
            static ACCESS: std::sync::LazyLock<roka_oci::host::HostAccess> =
                std::sync::LazyLock::new(Default::default);
            ACCESS
                .serve(std::net::Ipv4Addr::new(192, 0, 2, 2), request, stream)
                .await
        }
        Request::Execute(command) => execute(stream, *command).await,
        Request::State => send(&mut stream, &state().await?).await,
        Request::Tasks => {
            let tasks: std::result::Result<Vec<_>, String> = roka_oci::client::ps(false)
                .await
                .map_err(|error| error.to_string());
            send(&mut stream, &tasks).await
        }
        Request::Memory => send(&mut stream, &(memory()?, state().await?.containers)).await,
        Request::Docker => {
            let adapter = timeout(Duration::from_secs(15), docker_socket())
                .await
                .map_err(Error::from)
                .and_then(|s| s);
            send(
                &mut stream,
                &adapter.as_ref().map(|_| ()).map_err(|e| e.to_string()),
            )
            .await?;
            let mut socket = adapter?;
            tokio::io::copy_bidirectional_with_sizes(
                &mut stream,
                &mut socket,
                STREAM_CHUNK,
                STREAM_CHUNK,
            )
            .await?;
            Ok(())
        }
        Request::Reclaim => {
            let result = trim().await.map_err(|e| e.to_string());
            send(&mut stream, &result).await
        }
        Request::Forward(port) => {
            let accepted = stream.into_std()?;
            roka_oci::client::forward_socket(port, accepted)
                .await
                .map_err(Error::other)
        }
    }
}

fn listener() -> io::Result<AsyncFd<OwnedFd>> {
    // Accept=no provides a single systemd activation descriptor on fd 3.
    if std::env::var("LISTEN_PID").ok().as_deref() != Some(&std::process::id().to_string())
        || std::env::var("LISTEN_FDS").as_deref() != Ok("1")
    {
        return Err(Error::other("expected socket activation"));
    }
    // SAFETY: fd 3 is systemd's inherited listener. Check the actual address
    // and set close-on-exec before accepting requests or spawning builders.
    unsafe {
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        let mut len = std::mem::size_of_val(&addr) as libc::socklen_t;
        if libc::getsockname(3, (&raw mut addr).cast(), &mut len) != 0
            || len as usize != std::mem::size_of_val(&addr)
            || addr.svm_family as i32 != libc::AF_VSOCK
            || addr.svm_port != 4050
        {
            return Err(Error::other("expected the Roka vsock listener"));
        }
        if libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) < 0
            || libc::fcntl(3, libc::F_SETFL, libc::O_NONBLOCK) < 0
        {
            return Err(Error::last_os_error());
        }
        tune_vsock(3);
        Ok(AsyncFd::register(OwnedFd::from_raw_fd(3))?)
    }
}

fn accept(listener: &OwnedFd) -> io::Result<Option<UnixStream>> {
    // SAFETY: accept4 initializes the peer and returns a new owned descriptor.
    let (fd, peer, len) = unsafe {
        let mut peer: libc::sockaddr_vm = std::mem::zeroed();
        let mut len = std::mem::size_of_val(&peer) as libc::socklen_t;
        let fd = libc::accept4(
            listener.as_raw_fd(),
            (&raw mut peer).cast(),
            &mut len,
            libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
        );
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        (std::os::unix::net::UnixStream::from_raw_fd(fd), peer, len)
    };
    if len as usize != std::mem::size_of_val(&peer)
        || peer.svm_family as i32 != libc::AF_VSOCK
        || peer.svm_cid != libc::VMADDR_CID_HOST
    {
        return Ok(None);
    }
    // Only byte-stream I/O is used on the connected vsock.
    UnixStream::from_std(fd).map(Some)
}

pub(super) async fn serve() -> io::Result<()> {
    let listener = listener()?;
    let mut clients = JoinSet::new();
    LocalSet::new().run_until(async {
        loop {
            tokio::select! {
                Some(_) = clients.join_next(), if !clients.is_empty() => {},
                ready = listener.readable(), if clients.len() < 256 => {
                    match ready?.try_io(|fd| accept(fd.get_ref())) {
                        Ok(Ok(Some(stream))) => { clients.spawn_local(handle(stream)); }
                        Ok(Ok(None)) | Err(_) => {}
                        Ok(Err(e)) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {}
                        Ok(Err(e)) => return Err(e),
                    }
                }
            }
        }
    }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_observation_needs_no_container() {
        let sample = memory().unwrap();
        assert!(sample.total_kib > 0 && sample.available_kib <= sample.total_kib);
    }

    #[tokio::test]
    async fn agent_replies_to_failed_commands_and_keeps_stderr_separate() {
        let (server, mut host) = UnixStream::pair().unwrap();
        let request = Command::Pull {
            image: "INVALID IMAGE".into(),
            platform: None,
        };
        let read = async {
            assert_eq!(host.read_u8().await.unwrap(), STDERR);
            assert!(read_bytes(&mut host).await.unwrap().starts_with(b"roka: "));
            assert_eq!(host.read_u8().await.unwrap(), EXIT);
            assert_eq!(read_bytes(&mut host).await.unwrap(), vec![1]);
        };
        timeout(Duration::from_secs(3), async {
            let (result, ()) = tokio::join!(execute(server, request), read);
            result.unwrap();
        })
        .await
        .unwrap();
    }
}
