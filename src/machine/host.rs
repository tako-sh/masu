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
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, UnixListener, UnixStream},
    sync::{Mutex, Semaphore},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep, timeout},
};

const IDLE: Duration = Duration::from_secs(300);
const BOOT: Duration = Duration::from_secs(90);
const SUBMIT: u8 = 1;
const STOP: u8 = 2;

fn directory() -> io::Result<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME").ok_or_else(|| Error::other("missing HOME"))?);
    let dir = home.join(".masu");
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
            "~/.masu must be a private directory owned by you (0700)",
        ));
    }
    Ok(dir)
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
        .arg("__masu-host")
        // The long-lived controller and VM helper never need caller secrets.
        .env_clear()
        .env("HOME", dir.parent().unwrap())
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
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
                    "machine failed to boot, see ~/.masu/machine.log",
                ));
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| Error::other("machine boot timed out, see ~/.masu/machine.log"))?
}

fn local_args(cmd: &mut Command) -> io::Result<()> {
    match cmd {
        Command::Run(args) => {
            for pair in &mut args.env {
                if !pair.contains('=') {
                    let value = env::var(&*pair).map_err(|_| {
                        Error::other(format!("missing environment variable {pair}"))
                    })?;
                    pair.push('=');
                    pair.push_str(&value);
                }
            }
        }
        Command::Build(args) => {
            if args.store.is_some()
                || args.bundle.is_some()
                || args.oci.is_some()
                || args.docker_tar.is_some()
            {
                return Err(Error::other(
                    "local store and export paths are unavailable in the Mac preview",
                ));
            }
            args.context = args.context.canonicalize()?;
            if !args.context.is_dir() || args.context.parent().is_none() {
                return Err(Error::other("expected a project directory"));
            }
            if let Some(file) = &mut args.file {
                let absolute = args.context.join(&*file).canonicalize()?;
                *file = absolute
                    .strip_prefix(&args.context)
                    .map_err(|_| Error::other("Dockerfile must be inside the build context"))?
                    .to_owned();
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
            return Err("choose a build directory separate from ~/.masu".into());
        }
    }
    let mut stream = connect(&dir).await?;
    stream.write_u8(SUBMIT).await?;
    send(&mut stream, &cmd).await?;
    let (mut reader, mut writer) = stream.into_split();
    let forward = tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            if writer.write_u8(3).await.is_err() {
                break;
            }
        }
    });
    let result = display(
        &mut reader,
        &mut tokio::io::stdout(),
        &mut tokio::io::stderr(),
    )
    .await;
    forward.abort();
    Ok(result?)
}

async fn display(
    reader: &mut (impl AsyncRead + Unpin),
    stdout: &mut (impl AsyncWrite + Unpin),
    stderr: &mut (impl AsyncWrite + Unpin),
) -> io::Result<ExitCode> {
    loop {
        let kind = reader.read_u8().await?;
        let bytes = read_bytes(reader).await?;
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

// Swift owns the VZ instance. The first message leases a read-only directory
// to this connection only. Wait for a connected vsock before sending any
// command. Never retry a mutation after sending it.
async fn channel(share: Option<(&str, &Path)>) -> io::Result<UnixStream> {
    let mut transport = UnixStream::connect("vz.sock").await?;
    send(&mut transport, &share).await?;
    if transport.read_u8().await? != 1 {
        return Err(Error::other("guest unavailable"));
    }
    Ok(transport)
}

async fn state() -> io::Result<State> {
    timeout(Duration::from_secs(5), async {
        let mut transport = channel(None).await?;
        send(&mut transport, &Request::State).await?;
        receive(&mut transport).await
    })
    .await?
}

async fn forward(listener: TcpListener, port: u16) {
    let limit = Arc::new(Semaphore::new(64));
    while let Ok(permit) = limit.clone().acquire_owned().await {
        let Ok((mut tcp, _)) = listener.accept().await else {
            break;
        };
        tokio::spawn(async move {
            let _permit = permit;
            let mut guest = channel(None).await?;
            send(&mut guest, &Request::Forward(port)).await?;
            tokio::io::copy_bidirectional(&mut tcp, &mut guest).await
        });
    }
}

#[derive(Default)]
struct Ports {
    active: HashMap<u16, JoinHandle<()>>,
    pending: std::collections::HashSet<u16>,
}

impl Ports {
    async fn reserve(&mut self, ports: &[u16]) -> io::Result<()> {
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
            self.pending.insert(port);
        }
        Ok(())
    }

    fn reconcile(&mut self, state: &State) {
        self.active.retain(|port, task| {
            if self.pending.contains(port) || state.ports.contains(port) {
                return true;
            }
            task.abort();
            false
        });
    }
}

async fn submit(client: &mut UnixStream, ports: &Mutex<Ports>) -> io::Result<()> {
    let mut cmd: Command = timeout(Duration::from_secs(5), receive(client)).await??;
    let share = if let Command::Build(args) = &mut cmd {
        let id = tempfile::Builder::new()
            .prefix("project-")
            .tempdir_in(".")?;
        let key = id
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let path = std::mem::replace(&mut args.context, Path::new("/mnt/masu").join(&key));
        Some((id, key, path))
    } else {
        None
    };
    let mut guest = channel(
        share
            .as_ref()
            .map(|(_, key, path)| (key.as_str(), path.as_path())),
    )
    .await?;
    let published: Vec<_> = match &cmd {
        Command::Run(args) => args.publish.iter().map(|p| p.0).collect(),
        _ => vec![],
    };
    let refresh = !published.is_empty() || matches!(cmd, Command::Rm { .. });
    if !published.is_empty() {
        ports.lock().await.reserve(&published).await?;
    }
    let result: io::Result<Vec<u8>> = async {
        send(&mut guest, &Request::Execute(Box::new(cmd))).await?;
        let (mut input, mut output) = client.split();
        let (mut reader, mut writer) = guest.split();
        let mut interrupt = [0];
        loop {
            tokio::select! {
                kind = reader.read_u8() => {
                    let kind=kind?;
                    let bytes=read_bytes(&mut reader).await?;
                    if kind == EXIT { return Ok(bytes); }
                    frame(&mut output,kind,&bytes).await?;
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
        if let Ok(status) = state().await {
            ports.reconcile(&status);
        }
    }
    frame(client, EXIT, &result?).await
}

fn listener(path: &str) -> io::Result<UnixListener> {
    if Path::new(path).exists() {
        fs::remove_file(path)?;
    }
    UnixListener::bind(path)
}

async fn control() -> io::Result<Option<UnixStream>> {
    let listener = listener("control.sock")?;
    let ports = Arc::new(Mutex::new(Ports::default()));
    let mut clients = JoinSet::new();
    let mut last = Instant::now();
    loop {
        tokio::select! {
            Some(_) = clients.join_next() => last=Instant::now(),
            incoming = listener.accept() => {
                let (mut client,_)=incoming?;
                last=Instant::now();
                match timeout(Duration::from_secs(2),client.read_u8()).await {
                    Ok(Ok(STOP)) => {
                        while clients.try_join_next().is_some() {}
                        if clients.is_empty() && state().await.is_ok_and(|s|s.containers == 0) {
                            return Ok(Some(client));
                        }
                        send(&mut client,&"machine in use, finish commands and remove containers first").await?;
                    }
                    Ok(Ok(SUBMIT)) => {
                        let ports=ports.clone();
                        clients.spawn(async move {
                            if let Err(error)=submit(&mut client,&ports).await {
                                let _=frame(&mut client,STDERR,format!("masu: {error}\n").as_bytes()).await;
                                let _=frame(&mut client,EXIT,&[1]).await;
                            }
                        });
                    }
                    _ => {}
                }
            }
            _ = sleep(Duration::from_secs(10)), if clients.is_empty() => {
                if last.elapsed() >= IDLE && state().await.is_ok_and(|s|s.containers==0) {
                    return Ok(None);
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
    let helper = env::current_exe()?.with_file_name("masu-vm");
    let socket = listener("vz.sock")?.into_std()?;
    let mut vm = tokio::process::Command::new(helper)
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(socket)))
        // Retain the flock in the helper as well. If the controller dies,
        // another VM cannot open the data disk while this one shuts down.
        // The helper sends all diagnostics and guest console I/O to stderr.
        .stdout(Stdio::from(lock.try_clone()?))
        .kill_on_drop(true)
        .spawn()?;
    let ready = async {
        timeout(BOOT, async {
            while state().await.is_err() {
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await?;
        control().await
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

    #[test]
    fn shares_only_the_build_context() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("a project");
        fs::create_dir(&project).unwrap();
        let file = project.join("Release");
        fs::write(&file, "FROM scratch").unwrap();
        let mut command = Cli::try_parse_from([
            "masu",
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

    #[tokio::test]
    async fn command_and_output_preserve_argv_channels_and_exit_status() {
        let mut cmd = Cli::try_parse_from([
            "masu",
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
        let mut ports = Ports::default();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(ports.reserve(&[port]).await.is_err());
        drop(listener);
        assert!(ports.reserve(&[port, port]).await.is_err());
        assert!(ports.active.is_empty());
        ports.reserve(&[port]).await.unwrap();
        ports.reconcile(&State::default());
        assert!(ports.active.contains_key(&port));
        ports.pending.remove(&port);
        ports.reconcile(&State {
            containers: 1,
            ports: vec![port],
        });
        assert!(ports.active.contains_key(&port));
        ports.reconcile(&State::default());
        assert!(ports.active.is_empty());
    }
}
