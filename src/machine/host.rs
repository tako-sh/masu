mod docker;
use super::*;
use std::{
    collections::HashMap,
    env,
    fs::{self, File},
    net::Ipv4Addr,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, UnixListener, UnixStream},
    sync::{Mutex, Semaphore},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep, sleep_until, timeout},
};

const IDLE: Duration = Duration::from_secs(300);
const BOOT: Duration = Duration::from_secs(90);
const SUBMIT: u8 = 1;
const STOP: u8 = 2;
const MEMORY: u8 = 3;
const RECLAIM: u8 = 4;
const DOCKER: u8 = 5;
const HOST_ACCESS: u8 = 6;

fn directory() -> io::Result<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME").ok_or_else(|| Error::other("missing HOME"))?);
    let dir = home.join(".roka");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let stat = fs::symlink_metadata(&dir)?;
    if !home.is_absolute()
        || !stat.is_dir()
        || stat.uid() != unsafe { libc::geteuid() }
        || stat.mode() & 0o077 != 0
    {
        return Err(Error::other(
            "~/.roka must be a private directory owned by you (0700)",
        ));
    }
    Ok(dir)
}

fn vm_cpus(value: &std::ffi::OsStr) -> io::Result<std::num::NonZeroU16> {
    value
        .to_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::other("ROKA_VM_CPUS must be a positive integer up to 65535"))
}

async fn connect(dir: &Path) -> io::Result<UnixStream> {
    let socket = dir.join("control.sock");
    if let Ok(stream) = UnixStream::connect(&socket).await {
        return Ok(stream);
    }
    let log = File::options()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("machine.log"))?;
    let mut start = std::process::Command::new(env::current_exe()?);
    start
        .arg("__roka-host")
        // The long-lived controller and VM helper never need caller secrets.
        .env_clear()
        .env("HOME", dir.parent().unwrap())
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // A running VM keeps its boot configuration. Forward only a validated
    // number when starting the controller, never the caller's environment.
    if let Some(value) = env::var_os("ROKA_VM_CPUS") {
        start.env("ROKA_VM_CPUS", vm_cpus(&value)?.to_string());
    }
    // Detach from the terminal without detaching foreground CLI commands.
    unsafe {
        start.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = start.spawn()?;
    timeout(BOOT, async {
        loop {
            if let Ok(stream) = UnixStream::connect(&socket).await {
                return Ok(stream);
            }
            if let Some(status) = child.try_wait()?
                && !status.success()
            {
                return Err(Error::other(
                    "machine failed to boot, see ~/.roka/machine.log",
                ));
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .map_err(|_| Error::other("machine boot timed out, see ~/.roka/machine.log"))?
}

fn local_args(cmd: &mut Command) -> io::Result<()> {
    match cmd {
        Command::Run(args) => {
            args.resolve_env()?;
            if args.publish.iter().any(|port| !port.2.is_tcp()) {
                return Err(Error::other("UDP publishing requires Linux"));
            }
            if args.job {
                return Err(Error::other("--job requires a Linux user service manager"));
            }
        }
        Command::Build(args) => {
            if args.store.is_some()
                || args.bundle.is_some()
                || args.oci.is_some()
                || args.docker_tar.is_some()
            {
                return Err(Error::other(
                    "local store and export paths are unavailable on macOS",
                ));
            }
            args.context = args.context.canonicalize()?;
            if !args.context.is_dir() || args.context.parent().is_none() {
                return Err(Error::other("expected a project directory"));
            }
            args.resolve_secrets()?;
            for (_, path) in &mut args.build_context {
                *path = path
                    .canonicalize()?
                    .strip_prefix(&args.context)
                    .map_err(|_| {
                        Error::other(
                            "named contexts must be inside the shared project directory on macOS",
                        )
                    })?
                    .to_owned();
            }
            if let Some(file) = &mut args.file {
                let absolute = args.context.join(&*file).canonicalize()?;
                *file = absolute
                    .strip_prefix(&args.context)
                    .map_err(|_| Error::other("Dockerfile must be inside the build context"))?
                    .to_owned();
            }
            if !args.secret_values.is_empty() {
                // Secrets are byte arrays in JSON. Check their encoded size before
                // starting the VM, including room for the controller's path rewrite.
                let prefix = format!("/mnt/roka/project-{}-{}/", u32::MAX, u64::MAX);
                let overhead = br#"{"Execute":{"Build":}}"#.len()
                    + prefix.len() * (1 + args.build_context.len());
                let limit = MAX_FRAME.saturating_sub(overhead);
                if args.secret_values.values().map(Vec::len).sum::<usize>() > limit
                    || serde_json::to_vec(args)?.len() > limit
                {
                    return Err(Error::other(
                        "build request including encoded --secret values exceeds the macOS VM's 1 MiB limit",
                    ));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) async fn run(mut cmd: Command) -> crate::Result<ExitCode> {
    let dir = directory()?;
    if let Command::Machine { action } = cmd {
        match action {
            Action::Start => {
                connect(&dir).await?;
                println!("running");
            }
            Action::HostAccess { ports } => {
                let mut stream = connect(&dir).await?;
                stream.write_u8(HOST_ACCESS).await?;
                send(&mut stream, &ports).await?;
                let message: String =
                    timeout(Duration::from_secs(30), receive(&mut stream)).await??;
                if !message.is_empty() {
                    return Err(message.into());
                }
                println!("Forwarding host.docker.internal to Mac loopback until Ctrl+C");
                tokio::select! {
                    signal=tokio::signal::ctrl_c()=>signal?,
                    error=receive::<String>(&mut stream)=>return Err(error?.into()),
                }
            }
            Action::Docker => {
                let mut stream = connect(&dir).await?;
                stream.write_u8(DOCKER).await?;
                let message: String =
                    timeout(Duration::from_secs(30), receive(&mut stream)).await??;
                if !message.is_empty() {
                    return Err(message.into());
                }
                println!("Listening on unix://{}", dir.join("docker.sock").display());
                loop {
                    tokio::select! {
                        signal = tokio::signal::ctrl_c() => {signal?;break;}
                        warning = receive::<String>(&mut stream) => eprintln!("roka: {}",warning?),
                    }
                }
            }
            Action::Reclaim => {
                let mut stream = connect(&dir).await?;
                stream.write_u8(RECLAIM).await?;
                let reply: Result<String, String> =
                    timeout(Duration::from_secs(90), receive(&mut stream)).await??;
                println!("{}", reply?);
            }
            Action::Status | Action::Stop => {
                let Ok(mut stream) = UnixStream::connect(dir.join("control.sock")).await else {
                    println!("stopped");
                    return Ok(ExitCode::SUCCESS);
                };
                if matches!(action, Action::Stop) {
                    stream.write_u8(STOP).await?;
                    let reply: String =
                        timeout(Duration::from_secs(50), receive(&mut stream)).await??;
                    if !reply.is_empty() {
                        return Err(reply.into());
                    }
                    println!("stopped");
                } else {
                    println!("running");
                }
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    local_args(&mut cmd)?;
    if let Command::Build(args) = &cmd {
        let state = dir.canonicalize()?;
        if state.starts_with(&args.context) || args.context.starts_with(&state) {
            return Err("choose a build directory separate from ~/.roka".into());
        }
    }
    // Share an isolated copy rather than the archive's parent directory.
    let mut archive_dir = None;
    let mut archive_out = None;
    match &mut cmd {
        Command::Load { input, .. }
        | Command::Volume(crate::cli::VolumeCommand::Restore { input, .. }) => {
            if !input.is_file() {
                return Err("expected a local archive".into());
            }
            let stage = tempfile::tempdir()?;
            std::fs::copy(&*input, stage.path().join("image.tar"))?;
            *input = stage.path().canonicalize()?;
            archive_dir = Some(stage);
        }
        Command::Save { output, .. }
        | Command::Volume(crate::cli::VolumeCommand::Backup { output, .. }) => {
            archive_out = output.take().map(crate::archive::Output::new).transpose()?;
        }
        _ => {}
    }
    let mut stream = connect(&dir).await?;
    stream.write_u8(SUBMIT).await?;
    send(&mut stream, &cmd).await?;
    if let Some((interactive, tty)) = cmd.session() {
        return Ok(crate::terminal::run(stream, interactive, tty).await?.into());
    }
    let (mut reader, mut writer) = stream.into_split();
    let forward = tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            if writer.write_u8(3).await.is_err() {
                break;
            }
        }
    });
    let mut stderr = tokio::io::stderr();
    let result = match archive_out.as_mut() {
        Some(file) => display(&mut reader, &mut file.writer, &mut stderr).await,
        None => display(&mut reader, &mut tokio::io::stdout(), &mut stderr).await,
    };
    forward.abort();
    drop(archive_dir);
    let status = result?;
    if status == ExitCode::SUCCESS
        && let Some(file) = archive_out
    {
        file.commit().await?;
    }
    Ok(status)
}

#[cfg(target_os = "macos")]
pub(crate) async fn running() -> crate::Result<Vec<roka_oci::client::TaskSummary>> {
    let dir = directory()?;
    let task = async {
        let mut transport = channel_at(&dir, ()).await?;
        send(&mut transport.stream, &Request::Tasks).await?;
        receive::<Result<Vec<roka_oci::client::TaskSummary>, String>>(&mut transport.stream)
            .await?
            .map_err(Error::other)
    };
    match timeout(Duration::from_secs(5), task).await {
        Ok(Ok(tasks)) => Ok(tasks),
        Ok(Err(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(Vec::new())
        }
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(Error::other("timed out listing running containers").into()),
    }
}

async fn display(
    reader: &mut (impl AsyncRead + Unpin),
    stdout: &mut (impl AsyncWrite + Unpin),
    stderr: &mut (impl AsyncWrite + Unpin),
) -> io::Result<ExitCode> {
    let mut bytes = Vec::new();
    loop {
        let kind = reader.read_u8().await?;
        let len = reader.read_u32().await? as usize;
        if len > MAX_FRAME {
            return Err(Error::other("invalid machine frame length"));
        }
        bytes.resize(len, 0);
        reader.read_exact(&mut bytes).await?;
        match kind {
            STDOUT => {
                stdout.write_all(&bytes).await?;
                stdout.flush().await?;
            }
            STDERR => {
                stderr.write_all(&bytes).await?;
                stderr.flush().await?;
            }
            EXIT if bytes.len() == 1 => return Ok(ExitCode::from(bytes[0])),
            _ => return Err(Error::other("invalid guest output")),
        }
    }
}

// The local socket is the lifetime of the VZ connection and optional share.
// Drop the data socket first. Never retry a mutation after handing it off.
struct Channel {
    stream: UnixStream,
    _lease: UnixStream,
}

async fn accept_channel(lease: UnixStream) -> io::Result<Channel> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, recvmsg};
    let fd = lease
        .async_io(tokio::io::Interest::READABLE, || {
            let mut tag = [0u8];
            let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let reply = recvmsg(
                &lease,
                &mut [io::IoSliceMut::new(&mut tag)],
                &mut control,
                RecvFlags::empty(),
            )?;
            if reply.bytes != 1 || tag != [1] || reply.flags.contains(ReturnFlags::CTRUNC) {
                return Err(Error::other("guest unavailable"));
            }
            let mut messages = control.drain();
            let Some(RecvAncillaryMessage::ScmRights(mut sockets)) = messages.next() else {
                return Err(Error::other("missing guest socket"));
            };
            let fd = sockets
                .next()
                .ok_or_else(|| Error::other("missing guest socket"))?;
            if sockets.next().is_some() || messages.next().is_some() {
                return Err(Error::other("unexpected guest sockets"));
            }
            Ok(fd)
        })
        .await?;
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    let stream = std::os::unix::net::UnixStream::from(fd);
    stream.set_nonblocking(true)?;
    // A wider socket buffer keeps a bulk stream from stalling on the host
    // side of the virtual connection; failure leaves the default in place.
    {
        use std::os::fd::AsRawFd;
        let size: libc::c_int = 1024 * 1024;
        let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
            // SAFETY: a valid descriptor and an initialized stack value.
            let _ = unsafe {
                libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    option,
                    (&size as *const libc::c_int).cast(),
                    len,
                )
            };
        }
    }
    Ok(Channel {
        stream: UnixStream::from_std(stream)?,
        _lease: lease,
    })
}

async fn channel_at(dir: &Path, request: impl Serialize) -> io::Result<Channel> {
    let mut lease = UnixStream::connect(dir.join("vz.sock")).await?;
    send(&mut lease, &request).await?;
    accept_channel(lease).await
}

async fn channel(request: impl Serialize) -> io::Result<Channel> {
    channel_at(Path::new("."), request).await
}

async fn host_access(client: &mut UnixStream) -> io::Result<()> {
    let ports: Vec<roka_oci::host::HostPort> =
        timeout(Duration::from_secs(5), receive(client)).await??;
    if ports.is_empty() || ports.len() > 32 {
        return Err(Error::other("expected 1 to 32 ports"));
    }
    let mut listeners = JoinSet::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(ports.len());
    for port in ports {
        let ready = tx.clone();
        listeners.spawn(port.forward(
            |request| async move {
                let mut guest = channel(()).await?;
                send(&mut guest.stream, &Request::Host(request)).await?;
                Ok((guest.stream, guest._lease))
            },
            move || {
                let _ = ready.try_send(());
            },
        ));
    }
    let mut pending = listeners.len();
    loop {
        tokio::select! {
            _=client.read_u8()=>return Ok(()),
            Some(result)=listeners.join_next()=>return result?,
            Some(())=rx.recv(),if pending>0=>{
                pending-=1;
                if pending==0{send(client,&"").await?;}
            }
        }
    }
}

async fn machine_metrics() -> io::Result<(GuestMemory, usize)> {
    timeout(Duration::from_secs(5), async {
        let mut transport = channel(["metrics"]).await?;
        send(&mut transport.stream, &Request::Memory).await?;
        receive(&mut transport.stream).await
    })
    .await?
}

async fn state() -> io::Result<State> {
    timeout(Duration::from_secs(5), async {
        let mut transport = channel(()).await?;
        send(&mut transport.stream, &Request::State).await?;
        receive(&mut transport.stream).await
    })
    .await?
}

// Each client connection takes a pre-connected guest channel when one is
// ready. The handshake is repeated in the background so the next connection
// does not wait for it. The guest waits a bounded time for a first request,
// so an idle spare is replaced before that deadline.
async fn forward(listener: TcpListener, port: u16) {
    let limit = Arc::new(Semaphore::new(64));
    let mut spare: Option<JoinHandle<io::Result<Channel>>> = Some(tokio::spawn(channel(())));
    let mut refresh = tokio::time::interval(Duration::from_secs(5));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    refresh.tick().await;
    'accept: loop {
        let permit = tokio::select! {
            permit = limit.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
            _ = refresh.tick() => {
                spare = Some(tokio::spawn(channel(())));
                continue 'accept;
            }
        };
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = refresh.tick() => {
                spare = Some(tokio::spawn(channel(())));
                continue 'accept;
            }
        };
        let Ok((mut tcp, _)) = accepted else {
            break;
        };
        let ready = spare.replace(tokio::spawn(channel(())));
        tokio::spawn(async move {
            let _permit = permit;
            let _ = tcp.set_nodelay(true);
            let mut guest = match ready {
                Some(task) => match task.await {
                    Ok(Ok(channel)) => channel,
                    _ => match channel(()).await {
                        Ok(channel) => channel,
                        Err(_) => return,
                    },
                },
                None => match channel(()).await {
                    Ok(channel) => channel,
                    Err(_) => return,
                },
            };
            if send(&mut guest.stream, &Request::Forward(port))
                .await
                .is_err()
            {
                // A spare may have expired while the listener was idle.
                let Ok(mut fresh) = channel(()).await else {
                    return;
                };
                if send(&mut fresh.stream, &Request::Forward(port))
                    .await
                    .is_err()
                {
                    return;
                }
                guest = fresh;
            }
            let _ = tokio::io::copy_bidirectional_with_sizes(
                &mut tcp,
                &mut guest.stream,
                STREAM_CHUNK,
                STREAM_CHUNK,
            )
            .await;
        });
    }
}

#[derive(Default)]
struct Ports {
    active: HashMap<u16, JoinHandle<()>>,
    pending: std::collections::HashSet<u16>,
}

impl Ports {
    async fn reserve(
        &mut self,
        ports: &[u16],
        snapshot: impl Future<Output = io::Result<State>>,
    ) -> io::Result<()> {
        // A disconnected foreground run may have finished guest cleanup
        // after our last snapshot. Refresh only on a settled conflict.
        if ports
            .iter()
            .any(|p| self.active.contains_key(p) && !self.pending.contains(p))
        {
            self.reconcile(&snapshot.await?).await;
        }
        self.bind_all(ports).await?;
        self.pending.extend(ports);
        Ok(())
    }

    async fn bind_all(&mut self, ports: &[u16]) -> io::Result<()> {
        let mut listeners = Vec::new();
        for &port in ports {
            if port < 1024 || self.active.contains_key(&port) {
                return Err(Error::other(format!("port {port} unavailable")));
            }
            listeners.push((
                port,
                TcpListener::bind((Ipv4Addr::LOCALHOST, port))
                    .await
                    .map_err(|e| Error::other(format!("cannot publish localhost:{port}: {e}")))?,
            ));
        }
        for (port, listener) in listeners {
            self.active
                .insert(port, tokio::spawn(forward(listener, port)));
        }
        Ok(())
    }

    // The guest allocates ephemeral ports and may reuse existing replicas.
    // Bind only missing listeners, under the same lock as single-container run.
    async fn publish_compose(&mut self, status: &State) -> io::Result<()> {
        let new: Vec<_> = status
            .compose_ports
            .iter()
            .copied()
            .filter(|port| status.ports.contains(port) && !self.active.contains_key(port))
            .collect();
        self.bind_all(&new).await
    }

    async fn reconcile(&mut self, state: &State) {
        for (_, task) in self
            .active
            .extract_if(|port, _| !self.pending.contains(port) && !state.ports.contains(port))
        {
            task.abort();
            // Wait for the listener to close before a new bind can race it.
            let _ = task.await;
        }
    }
}

fn project_share(context: &mut PathBuf) -> (String, PathBuf) {
    // The VM owns the share namespace for this controller's lifetime.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let key = format!("project-{}-{id}", std::process::id());
    let path = std::mem::replace(context, Path::new("/mnt/roka").join(&key));
    (key, path)
}

// Project shares are leased to a single request. Bind shares outlive the CLI
// for detached tasks. Stable names also keep the Compose request hash stable.
#[derive(Default)]
struct Shares(Vec<String>);

impl Shares {
    fn project(&mut self, root: &mut PathBuf, state: &Path) -> io::Result<()> {
        *root = root.canonicalize()?;
        if !root.is_dir()
            || root.parent().is_none()
            || state.starts_with(&*root)
            || root.starts_with(state)
        {
            return Err(Error::other("expected a project directory"));
        }
        let (key, path) = project_share(root);
        self.0.extend([
            "project".into(),
            key,
            path.into_os_string()
                .into_string()
                .map_err(|_| Error::other("expected UTF-8 share path"))?,
        ]);
        Ok(())
    }

    fn bind(&mut self, source: &mut String, read_only: bool, state: &Path) -> io::Result<()> {
        let dir = Path::new(source).canonicalize()?;
        if !dir.is_dir()
            || dir.parent().is_none()
            || state.starts_with(&dir)
            || dir.starts_with(state)
        {
            return Err(Error::other(
                "expected a directory outside the machine state",
            ));
        }
        let path = dir
            .to_str()
            .ok_or_else(|| Error::other("expected UTF-8 bind path"))?;
        let mode = if read_only { "ro" } else { "rw" };
        let key = format!(
            "bind-{}",
            roka_oci::install_scope(&format!("{mode}:{path}"))
        );
        *source = format!("/mnt/roka/{key}");
        if !self
            .0
            .as_chunks::<3>()
            .0
            .iter()
            .any(|entry| entry[1] == key)
        {
            self.0.extend([mode.into(), key, path.into()]);
        }
        Ok(())
    }

    fn prepare(cmd: &mut Command, state: &Path) -> io::Result<Self> {
        let mut shares = Shares::default();
        match cmd {
            Command::Build(args) => {
                shares.project(&mut args.context, state)?;
                for (_, path) in &mut args.build_context {
                    *path = args.context.join(&*path);
                }
            }
            Command::Load { input, .. }
            | Command::Volume(crate::cli::VolumeCommand::Restore { input, .. }) => {
                shares.project(input, state)?;
                input.push("image.tar");
            }
            Command::Run(args) => {
                for spec in args.volume.iter_mut().filter(|v| v.starts_with('/')) {
                    let (source, rest) = spec
                        .split_once(':')
                        .ok_or_else(|| Error::other("missing volume target"))?;
                    let mut path = source.to_owned();
                    let ro = match rest.split_once(':') {
                        None | Some((_, "rw")) => false,
                        Some((_, "ro")) => true,
                        _ => return Err(Error::other("expected ro or rw")),
                    };
                    shares.bind(&mut path, ro, state)?;
                    *spec = format!("{path}:{rest}");
                }
            }
            Command::Compose(args) => {
                let preview = args.preview();
                let plan = args
                    .plan
                    .as_mut()
                    .ok_or_else(|| Error::other("missing Compose plan"))?;
                for s in &mut plan.services {
                    for mount in &mut s.request.mounts {
                        if let roka_oci::service::Mount::Bind {
                            source, read_only, ..
                        } = mount
                        {
                            shares.bind(source, *read_only, state)?;
                        }
                    }
                }
                if preview {
                    return Ok(Self::default());
                }
                for build in plan
                    .services
                    .iter_mut()
                    .filter_map(|s| s.build.as_mut())
                    .chain(plan.build_inputs.values_mut())
                {
                    shares.project(&mut build.context, state)?;
                    for path in build.additional_contexts.values_mut() {
                        shares.project(path, state)?;
                    }
                }
            }
            _ => {}
        }
        Ok(shares)
    }
}

// Bind grants and their watches both last until this VM shuts down.
#[cfg(target_os = "macos")]
fn watch_binds(shares: &Shares) -> io::Result<()> {
    use roka_oci::bind_events::BindWatcher;
    static WATCHER: std::sync::Mutex<Option<BindWatcher>> = std::sync::Mutex::new(None);
    for entry in shares
        .0
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|e| e[0] != "project")
    {
        let mut watcher = WATCHER.lock().unwrap();
        if watcher.is_none() {
            let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
            *watcher = Some(BindWatcher::new(tx)?);
            tokio::spawn(async move {
                let mut events = Vec::new();
                let mut link = None;
                while rx.recv_many(&mut events, 256).await != 0 {
                    let result: io::Result<()> = async {
                        if link.is_none() {
                            let mut guest = channel(()).await?;
                            send(&mut guest.stream, &Request::BindEvents).await?;
                            link = Some(guest);
                        }
                        send(&mut link.as_mut().unwrap().stream, &events).await
                    }
                    .await;
                    if let Err(error) = result {
                        eprintln!("roka: bind events: {error}");
                        link = None;
                    }
                    events.clear();
                }
            });
        }
        watcher
            .as_mut()
            .unwrap()
            .watch(&entry[1], Path::new(&entry[2]))?;
    }
    Ok(())
}

async fn submit(client: &mut UnixStream, ports: &Mutex<Ports>) -> io::Result<()> {
    let mut cmd: Command = timeout(Duration::from_secs(5), receive(client)).await??;
    let shares = Shares::prepare(&mut cmd, &directory()?.canonicalize()?)?;
    let mut guest = channel((!shares.0.is_empty()).then_some(&shares.0)).await?;
    #[cfg(target_os = "macos")]
    if let Err(error) = watch_binds(&shares) {
        eprintln!("roka: could not watch bind mounts: {error}");
    }
    if cmd.session().is_some() {
        send(&mut guest.stream, &Request::Execute(Box::new(cmd))).await?;
        return relay_session(client, &mut guest.stream).await;
    }
    let published: Vec<_> = match &cmd {
        Command::Run(args) => args.publish.iter().map(|p| p.0).collect(),
        _ => vec![],
    };
    let tcp_published =
        matches!(&cmd, Command::Run(args) if args.publish.iter().any(|p| p.2.is_tcp()));
    let refresh = changes_ports(&cmd);
    let compose = matches!(cmd, Command::Compose(_));
    let start_domains = matches!(&cmd, Command::Start { .. });
    if !published.is_empty() {
        ports.lock().await.reserve(&published, state()).await?;
    }
    if tcp_published {
        let _ = crate::domain::ensure_auto();
    }
    let result: io::Result<Vec<u8>> = async {
        send(&mut guest.stream, &Request::Execute(Box::new(cmd))).await?;
        let (mut input, mut output) = client.split();
        let (mut reader, mut writer) = guest.stream.split();
        let mut interrupt = [0];
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            tokio::select! {
                kind = reader.read_u8() => {
                    let kind=kind?;
                    let len = reader.read_u32().await? as usize;
                    if len > MAX_FRAME {
                        return Err(Error::other("invalid machine frame length"));
                    }
                    if kind == EXIT {
                        let mut bytes = vec![0; len];
                        reader.read_exact(&mut bytes).await?;
                        return Ok(bytes);
                    }
                    output.write_u8(kind).await?;
                    output.write_all(&(len as u32).to_be_bytes()).await?;
                    let mut remaining = len;
                    while remaining > 0 {
                        let take = remaining.min(chunk.len());
                        reader.read_exact(&mut chunk[..take]).await?;
                        output.write_all(&chunk[..take]).await?;
                        remaining -= take;
                    }
                }
                count=input.read(&mut interrupt) => {
                    if count? == 0 { return Err(Error::other("client disconnected")); }
                    writer.write_all(&interrupt).await?;
                }
            }
        }
    }
    .await;
    if refresh {
        let mut ports = ports.lock().await;
        for p in published {
            ports.pending.remove(&p);
        }
        let snapshot = timeout(Duration::from_secs(5), async {
            if result.is_err() {
                return Err(Error::other("lost command stream"));
            }
            guest.stream.write_u8(READ_PORTS).await?;
            receive::<State>(&mut guest.stream).await
        })
        .await;
        let status = match snapshot {
            Ok(Ok(status)) => Some(status),
            _ if compose && result.is_ok() => {
                return Err(Error::other(
                    "cannot confirm published Compose ports. Check project status",
                ));
            }
            _ => {
                drop(guest);
                state().await.ok()
            }
        };
        if let Some(status) = status {
            ports.reconcile(&status).await;
            if compose {
                ports.publish_compose(&status).await?;
            }
            if !status.ports.is_empty() {
                let _ = crate::domain::ensure_auto();
            }
        }
    }
    if start_domains && result.is_ok() {
        crate::domain::ensure_if_active().await;
    }
    frame(client, EXIT, &result?).await
}

fn listener(path: &str) -> io::Result<UnixListener> {
    if Path::new(path).exists() {
        fs::remove_file(path)?;
    }
    UnixListener::bind(path)
}

async fn handshake(mut client: UnixStream) -> io::Result<(u8, UnixStream)> {
    let kind = timeout(Duration::from_secs(2), client.read_u8()).await??;
    Ok((kind, client))
}

// Only completed commands reset the deadline. Status connections and
// memory samples can wake the loop arbitrarily often. Keep the guest
// at its normal target until shutdown: inflating the balloon after 30s
// touched previously unused pages and grew the Mac VM's footprint.
struct IdleTimer {
    next: Instant,
}

impl IdleTimer {
    fn since(last: Instant) -> Self {
        Self { next: last + IDLE }
    }

    fn check_shutdown(&mut self, now: Instant) -> bool {
        if now < self.next {
            return false;
        }
        // A running container or an unavailable guest blocks shutdown.
        self.next = now + Duration::from_secs(10);
        true
    }
}

async fn control(helper_pid: u32) -> io::Result<Option<UnixStream>> {
    let listener = listener("control.sock")?;
    let ports = Arc::new(Mutex::new(Ports::default()));
    let mut clients = JoinSet::new();
    let mut handshakes = JoinSet::new();
    let mut timer = IdleTimer::since(Instant::now());
    loop {
        let idle = clients.is_empty() && handshakes.is_empty();
        if idle
            && timer.check_shutdown(Instant::now())
            && state().await.is_ok_and(|s| s.containers == 0)
        {
            return Ok(None);
        }
        tokio::select! {
            _ = sleep_until(timer.next), if idle => {}
            Some(_) = clients.join_next(), if !clients.is_empty() => {
                timer = IdleTimer::since(Instant::now());
            }
            incoming = listener.accept(), if handshakes.len() < 64 && clients.len() < 256 => {
                let (client,_) = incoming?;
                handshakes.spawn(handshake(client));
            }
            Some(result) = handshakes.join_next(), if !handshakes.is_empty() => {
                let Ok(Ok((kind, mut client))) = result else { continue };
                match kind {
                    STOP => {
                        while clients.try_join_next().is_some() {
                            timer = IdleTimer::since(Instant::now());
                        }
                        if clients.is_empty() && handshakes.is_empty() && state().await.is_ok_and(|s|s.containers == 0) {
                            return Ok(Some(client));
                        }
                        let _ = send(&mut client,&"machine in use, finish commands and remove containers first").await;
                    }
                    HOST_ACCESS => {
                        clients.spawn(async move {
                            if let Err(e)=host_access(&mut client).await{
                                let _=send(&mut client,&e.to_string()).await;
                            }
                        });
                    }
                    DOCKER => {
                        clients.spawn(docker::serve(client, ports.clone()));
                    }
                    RECLAIM => {
                        clients.spawn(async move {
                            let result = timeout(Duration::from_secs(75), async {
                                let mut transport = channel(()).await?;
                                send(&mut transport.stream, &Request::Reclaim).await?;
                                receive::<Result<String,String>>(&mut transport.stream).await
                            }).await.map_err(Error::from).and_then(|r|r)
                                .unwrap_or_else(|e| Err(e.to_string()));
                            let _ = send(&mut client, &result).await;
                        });
                    }
                    MEMORY => {
                        // Memory snapshots do not extend the VM lifetime.
                        if let Ok((sample, count)) = machine_metrics().await {
                            let _ = send(&mut client, &(std::process::id(), helper_pid, sample, count)).await;
                        }
                    }
                    SUBMIT => {
                        let ports=ports.clone();
                        clients.spawn(async move {
                            if let Err(error)=submit(&mut client,&ports).await {
                                let _=frame(&mut client,STDERR,format!("roka: {error}\n").as_bytes()).await;
                                let _=frame(&mut client,EXIT,&[1]).await;
                            }
                        });
                    }
                    _ => {}
                }
            }
        }
    }
}

pub(super) async fn serve() -> io::Result<()> {
    let dir = directory()?;
    env::set_current_dir(&dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open("machine.lock")?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(()),
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    let helper = env::current_exe()?.with_file_name("roka-vm");
    let socket = listener("vz.sock")?.into_std()?;
    let mut vm = tokio::process::Command::new(helper)
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(socket)))
        // Retain the flock in the helper as well. If the controller dies,
        // another VM cannot open the data disk while this one shuts down.
        // The helper sends all diagnostics and guest console I/O to stderr.
        .stdout(Stdio::from(lock.try_clone()?))
        .kill_on_drop(true)
        .spawn()?;
    let helper_pid = vm.id().ok_or_else(|| Error::other("VM helper exited"))?;
    let ready = async {
        timeout(BOOT, async {
            while state().await.is_err() {
                sleep(Duration::from_millis(35)).await;
            }
        })
        .await?;
        control(helper_pid).await
    };
    let stop = tokio::select! {
        status=vm.wait()=>return Err(Error::other(format!("VM stopped unexpectedly: {}",status?))),
        result=ready=>result?,
    };
    fs::remove_file("control.sock")?;
    // The native helper converts SIGTERM into an ACPI shutdown request.
    if let Some(pid) = vm.id() {
        // SAFETY: the child has not yet been reaped.
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
    if !timeout(Duration::from_secs(40), vm.wait())
        .await??
        .success()
    {
        return Err(Error::other("guest shutdown failed"));
    }
    if let Some(mut socket) = stop {
        send(&mut socket, &"").await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;
    use clap::Parser;

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn native_events_are_relative_to_the_bound_directory() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let mut watcher = roka_oci::bind_events::BindWatcher::new(tx)?;
        watcher.watch("example", &root)?;
        timeout(Duration::from_secs(10), async {
            loop {
                fs::write(root.join("file.txt"), "change")?;
                if let Ok(Some(event)) = timeout(Duration::from_millis(500), rx.recv()).await {
                    let data = serde_json::to_value(event)?;
                    if data["path"] == "file.txt" {
                        assert_eq!(data["share"], "example");
                        return Ok::<_, io::Error>(());
                    }
                }
            }
        })
        .await?
    }

    #[test]
    fn only_positive_cpu_counts_reach_the_vm_helper() {
        assert_eq!(vm_cpus("10".as_ref()).unwrap().get(), 10);
        for value in ["", "0", "-1", "2.5", "8x", "65536"] {
            assert!(vm_cpus(value.as_ref()).is_err());
        }
    }

    #[test]
    fn frequent_observations_preserve_idle_deadlines() {
        let start = Instant::now();
        let mut timer = IdleTimer::since(start);
        let checks: Vec<_> = (0..=310)
            .filter(|&seconds| timer.check_shutdown(start + Duration::from_secs(seconds)))
            .collect();
        assert_eq!(checks, [300, 310]);
        // A completed command resets the full idle interval even if the
        // previous shutdown check was about to retry.
        timer = IdleTimer::since(start + Duration::from_secs(319));
        assert!(!timer.check_shutdown(start + Duration::from_secs(320)));
        assert_eq!(timer.next, start + Duration::from_secs(619));
        assert!(timer.check_shutdown(start + Duration::from_secs(619)));
    }

    #[tokio::test]
    async fn direct_socket_tracks_its_share_lease_and_half_close() {
        use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
        use std::os::fd::AsFd;
        let (mut swift, lease) = UnixStream::pair().unwrap();
        let (guest, mut peer) = UnixStream::pair().unwrap();
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        let fds = [guest.as_fd()];
        assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
        sendmsg(
            &swift,
            &[io::IoSlice::new(&[1])],
            &mut control,
            SendFlags::empty(),
        )
        .unwrap();
        let mut channel = accept_channel(lease).await.unwrap();
        assert_eq!(
            swift.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        channel.stream.write_all(b"request").await.unwrap();
        channel.stream.shutdown().await.unwrap();
        let mut payload = Vec::new();
        peer.read_to_end(&mut payload).await.unwrap();
        assert_eq!(payload, b"request");
        peer.write_all(&[42]).await.unwrap();
        assert_eq!(channel.stream.read_u8().await.unwrap(), 42);
        drop(channel);
        assert_eq!(swift.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn rejects_a_handshake_without_a_socket() {
        let (mut swift, lease) = UnixStream::pair().unwrap();
        swift.write_all(&[1]).await.unwrap();
        assert!(accept_channel(lease).await.is_err());
    }

    #[tokio::test]
    async fn slow_handshake_cannot_block_a_ready_client() {
        let (_slow, first) = UnixStream::pair().unwrap();
        let (mut client, second) = UnixStream::pair().unwrap();
        let mut pending = JoinSet::new();
        pending.spawn(handshake(first));
        pending.spawn(handshake(second));
        client.write_u8(SUBMIT).await.unwrap();
        let next = timeout(Duration::from_secs(1), pending.join_next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.unwrap().unwrap().0, SUBMIT);
    }

    #[test]
    fn shares_only_the_build_context() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("a project");
        fs::create_dir(&project).unwrap();
        let file = project.join("Release");
        fs::write(&file, "FROM scratch").unwrap();
        let mut command = Cli::try_parse_from([
            "roka",
            "build",
            project.to_str().unwrap(),
            "-f",
            file.to_str().unwrap(),
        ])
        .unwrap()
        .command;
        local_args(&mut command).unwrap();
        let Command::Build(ref mut args) = command else {
            panic!()
        };
        assert_eq!(args.file.as_deref(), Some(Path::new("Release")));
        assert_eq!(args.context, project.canonicalize().unwrap());
        fs::write(root.path().join("private"), "never shared").unwrap();
        std::os::unix::fs::symlink("../private", project.join("outside")).unwrap();
        args.file = Some("outside".into());
        assert!(local_args(&mut command).is_err());
    }

    #[test]
    fn build_secrets_forward_only_requested_bytes_and_respect_the_frame_limit() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("app");
        fs::create_dir(&project).unwrap();
        let file = root.path().join("outside-project");
        let command = || {
            Cli::try_parse_from([
                "roka",
                "build",
                project.to_str().unwrap(),
                "--secret",
                &format!("id=key,src={}", file.display()),
            ])
            .unwrap()
            .command
        };
        fs::write(&file, [0, 128, 255]).unwrap();
        let mut cmd = command();
        local_args(&mut cmd).unwrap();
        let encoded = serde_json::to_string(&cmd).unwrap();
        assert!(!encoded.contains("outside-project"));
        let Command::Build(args) = serde_json::from_str(&encoded).unwrap() else {
            panic!()
        };
        assert_eq!(args.secret_values["key"], [0, 128, 255]);
        fs::write(&file, vec![255; MAX_FRAME / 4]).unwrap();
        let error = local_args(&mut command()).unwrap_err().to_string();
        assert!(
            error.contains("--secret") && error.contains("1 MiB"),
            "{error}"
        );
    }

    #[test]
    fn overlapping_builds_get_distinct_guest_mounts() {
        let project = PathBuf::from("/tmp/project with spaces");
        let mut first = project.clone();
        let mut second = project.clone();
        let (key, path) = project_share(&mut first);
        assert!(key.starts_with("project-") && !key.contains('/'));
        assert_eq!(first, Path::new("/mnt/roka").join(key));
        assert_eq!(path, project);
        assert_eq!(project_share(&mut second).1, project);
        assert_ne!(first, second);
    }

    #[test]
    fn binds_are_stable_per_directory_and_access_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().canonicalize().unwrap().join("state");
        fs::create_dir(&state).unwrap();
        let project = tmp.path().join("work");
        fs::create_dir(&project).unwrap();
        let mut shares = Shares::default();
        let make = || project.to_str().unwrap().to_owned();
        let mut ro = make();
        let mut again = make();
        let mut rw = make();
        shares.bind(&mut ro, true, &state).unwrap();
        shares.bind(&mut again, true, &state).unwrap();
        shares.bind(&mut rw, false, &state).unwrap();
        assert!(ro.starts_with("/mnt/roka/bind-"));
        assert_eq!(ro, again);
        assert_ne!(ro, rw);
        assert_eq!(shares.0.len(), 6);
        for path in [Path::new("/"), tmp.path(), &state] {
            assert!(
                shares
                    .bind(&mut path.display().to_string(), false, &state)
                    .is_err()
            );
        }
        let spec = format!("{}:/work:ro", project.display());
        let mut cmd = Cli::try_parse_from(["roka", "run", "-v", &spec, "image"])
            .unwrap()
            .command;
        local_args(&mut cmd).unwrap();
        Shares::prepare(&mut cmd, &state).unwrap();
        let Command::Run(args) = cmd else { panic!() };
        assert_eq!(args.volume, [format!("{ro}:/work:ro")]);
    }

    #[tokio::test]
    async fn command_and_output_preserve_argv_channels_and_exit_status() {
        let mut cmd = Cli::try_parse_from([
            "roka",
            "run",
            "-e",
            "PATH",
            "-e",
            "KEY=a=b",
            "demo",
            "echo",
            "$KEY",
            ";",
            "text with spaces",
        ])
        .unwrap()
        .command;
        local_args(&mut cmd).unwrap();
        let mut wire = vec![];
        send(&mut wire, &Request::Execute(Box::new(cmd)))
            .await
            .unwrap();
        let Request::Execute(cmd) = receive(&mut &wire[..]).await.unwrap() else {
            panic!()
        };
        let Command::Run(run) = *cmd else { panic!() };
        assert_eq!(run.command, ["echo", "$KEY", ";", "text with spaces"]);
        assert_eq!(
            run.env,
            [
                format!("PATH={}", env::var("PATH").unwrap()),
                "KEY=a=b".into()
            ]
        );
        let mut response = vec![];
        frame(&mut response, STDOUT, &[0, 255]).await.unwrap();
        frame(&mut response, STDERR, b"diagnostic").await.unwrap();
        frame(&mut response, EXIT, &[23]).await.unwrap();
        let (mut out, mut err) = (vec![], vec![]);
        let result = display(&mut &response[..], &mut out, &mut err)
            .await
            .unwrap();
        assert_eq!(result, ExitCode::from(23));
        assert_eq!(out, [0, 255]);
        assert_eq!(err, b"diagnostic");
        response.pop();
        assert!(
            display(&mut &response[..], &mut out, &mut err)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn port_reservations_are_atomic_and_prune_only_unowned_ports() {
        async fn unexpected_snapshot() -> io::Result<State> {
            panic!("ordinary binds and pending runs need no guest round trip")
        }
        let mut ports = Ports::default();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(ports.reserve(&[port], unexpected_snapshot()).await.is_err());
        drop(listener);
        assert!(
            ports
                .reserve(&[port, port], unexpected_snapshot())
                .await
                .is_err()
        );
        assert!(ports.active.is_empty());
        ports.reserve(&[port], unexpected_snapshot()).await.unwrap();
        ports.reconcile(&State::default()).await;
        assert!(ports.active.contains_key(&port));
        assert!(ports.reserve(&[port], unexpected_snapshot()).await.is_err());
        ports.pending.remove(&port);
        ports.reconcile(&State::default()).await;
        assert!(ports.active.is_empty());
    }

    #[tokio::test]
    async fn disconnected_run_releases_its_port_after_guest_cleanup() {
        let mut ports = Ports::default();
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        ports.reserve(&[port], state()).await.unwrap();
        ports.pending.remove(&port);
        // The first snapshot races guest cleanup and still reports the port.
        let occupied = State {
            containers: 1,
            ports: vec![port],
            ..State::default()
        };
        ports.reconcile(&occupied).await;
        let old = ports.active[&port].id();
        assert!(
            ports
                .reserve(&[port], async { Ok(occupied) })
                .await
                .is_err()
        );
        assert!(
            ports
                .reserve(&[port], async { Err(Error::other("guest unavailable")) })
                .await
                .is_err()
        );
        assert_eq!(ports.active[&port].id(), old);

        // Reuse on the first attempt after removal, with no intervening rm.
        ports
            .reserve(&[port], async { Ok(State::default()) })
            .await
            .unwrap();
        assert_ne!(ports.active[&port].id(), old);
        assert!(ports.pending.contains(&port));
    }

    #[tokio::test]
    async fn compose_publishes_only_its_own_ports_and_reuses_live_listeners() {
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut ports = Ports::default();
        let status = State {
            containers: 2,
            ports: vec![port, 22],
            compose_ports: vec![port, 23],
        };
        ports.publish_compose(&status).await.unwrap();
        assert_eq!(ports.active.len(), 1);
        let id = ports.active[&port].id();
        ports.publish_compose(&status).await.unwrap();
        assert_eq!(ports.active[&port].id(), id);
        ports.reconcile(&State::default()).await;
        assert!(ports.active.is_empty());
    }
}
