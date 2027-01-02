use crate::Result;
#[cfg(not(feature = "guest"))]
use minato::Lan;
use minato::{Config, Gateway, Routes};
use roka_oci::client::TaskSummary;
#[cfg(not(feature = "guest"))]
use roka_oci::domains::Selection;
#[cfg(not(feature = "guest"))]
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command as Process, ExitCode, Stdio},
    time::{Duration, Instant},
};

const HTTP_PORT: u16 = 8088;
const POLL: Duration = Duration::from_millis(500);
const START_GRACE: Duration = Duration::from_secs(5);
const IDLE_GRACE: Duration = Duration::from_secs(1);

#[cfg(not(feature = "guest"))]
pub(crate) type MdnsConfig = (Option<Ipv4Addr>, Vec<(String, String)>);

#[derive(clap::Args)]
pub(crate) struct Portless {
    /// Remove this user's setup
    #[arg(long)]
    uninstall: bool,
    /// Print the platform setup script without making changes
    #[arg(long)]
    dry_run: bool,
}

use roka_oci::domains::Discovery;

fn base_config() -> Config {
    let mut config = Config::new("roka", roka_oci::data_dir().join("domains"));
    config.http_port = HTTP_PORT;
    config
}

fn auto_config() -> Config {
    let mut config = base_config();
    if config.directory.join("https").try_exists().unwrap_or(false) {
        config = config.with_test_domains();
    }
    config
}

pub(crate) fn internal() -> Option<Result<ExitCode>> {
    if cfg!(feature = "guest") || std::env::args_os().nth(1)?.to_str() != Some("__portless-auto") {
        return None;
    }
    Some((|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(auto())?;
        Ok(ExitCode::SUCCESS)
    })())
}

pub(crate) fn run(args: Portless) -> Result<ExitCode> {
    let base = base_config();
    let enabled = base.directory.join("https");
    use minato::setup::Action::{Install, Remove};
    let setup = if args.uninstall { Remove } else { Install };
    if args.dry_run {
        print!("{}", setup.script(&base)?);
        return Ok(ExitCode::SUCCESS);
    }
    stop_auto()?;
    setup.apply(&base)?;
    if args.uninstall {
        if enabled.try_exists()? {
            fs::remove_file(enabled)?;
        }
    } else {
        fs::write(enabled, [])?;
    }
    if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        runtime.block_on(ensure_if_active());
    }
    Ok(ExitCode::SUCCESS)
}

fn domains_dir() -> Result<PathBuf> {
    let dir = roka_oci::data_dir().join("domains");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err("invalid portless state directory".into());
    }
    Ok(dir)
}

fn lock_file(dir: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("gateway.lock"))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("invalid portless lock file"));
    }
    Ok(file)
}

fn try_lock(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

fn acquire_lock() -> Result<Option<File>> {
    let dir = domains_dir()?;
    let file = lock_file(&dir)?;
    Ok(try_lock(&file)?.then_some(file))
}

fn write_pid(file: &File) -> io::Result<()> {
    file.set_len(0)?;
    file.write_all_at(format!("{}\n", std::process::id()).as_bytes(), 0)
}

fn read_pid(file: &File) -> io::Result<Option<i32>> {
    let mut buf = [0u8; 32];
    let mut len = 0;
    while len < buf.len() {
        let n = file.read_at(&mut buf[len..], len as u64)?;
        if n == 0 {
            break;
        }
        len += n;
    }
    Ok(String::from_utf8_lossy(&buf[..len])
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|pid| *pid > 1))
}

pub(crate) fn ensure_auto() -> Result<()> {
    let dir = domains_dir()?;
    let file = lock_file(&dir)?;
    let free = try_lock(&file)?;
    drop(file);
    if !free {
        return Ok(());
    }
    let mut command = Process::new(std::env::current_exe()?);
    command
        .arg("__portless-auto")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    use std::os::unix::process::CommandExt;
    // SAFETY: pre_exec runs after fork before exec and only calls setsid.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let _ = std::thread::Builder::new()
        .name("portless-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

pub(crate) async fn ensure_if_active() {
    if running()
        .await
        .is_ok_and(|tasks| tasks.iter().any(|task| !task.ports.is_empty()))
    {
        let _ = ensure_auto();
    }
}

fn stop_auto() -> Result<()> {
    let dir = domains_dir()?;
    let file = lock_file(&dir)?;
    if try_lock(&file)? {
        let _ = file.set_len(0);
        return Ok(());
    }
    let mut deadline = Instant::now() + Duration::from_secs(2);
    let pid = loop {
        if let Some(pid) = read_pid(&file)? {
            break pid;
        }
        if Instant::now() >= deadline {
            return Err("invalid portless gateway pid".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // SAFETY: the private lock file records the live lock holder's pid.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if try_lock(&file)? {
            let _ = file.set_len(0);
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("could not stop portless gateway".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

async fn auto() -> Result<()> {
    let Some(lock) = acquire_lock()? else {
        return Ok(());
    };
    write_pid(&lock)?;
    let started = Instant::now();
    let mut seen = false;
    let mut config = auto_config();
    loop {
        let secure = config.https.is_some();
        match Gateway::bind(config).await {
            Ok(gateway) => {
                let suffix = if secure {
                    ".test".to_string()
                } else {
                    format!(".localhost:{}", gateway.http_addr()?.port())
                };
                return run_auto(lock, gateway, suffix, started, seen).await;
            }
            Err(_) => {
                let tasks = running().await.unwrap_or_default();
                let active = tasks.iter().any(|task| !task.ports.is_empty());
                if active {
                    seen = true;
                }
                if (seen && !active) || (!seen && started.elapsed() >= START_GRACE) {
                    let _ = lock.set_len(0);
                    return Ok(());
                }
                tokio::time::sleep(POLL).await;
                config = auto_config();
            }
        }
    }
}

async fn run_auto(
    lock: File,
    gateway: Gateway,
    suffix: String,
    started: Instant,
    mut seen: bool,
) -> Result<()> {
    let routes = gateway.routes();
    let mut server = tokio::spawn(gateway.serve());
    let mut discovery = Discovery::default();
    let mut idle_since = None;
    let mut result = Ok(());
    loop {
        let tasks = running().await.unwrap_or_default();
        let active = tasks.iter().any(|task| !task.ports.is_empty());
        if active {
            seen = true;
            idle_since = None;
        } else if seen && idle_since.is_none() {
            idle_since = Some(Instant::now());
        }
        match discovery.routes(&tasks, &[]).await {
            Ok(targets) => {
                if let Err(error) = update(&routes, targets, &suffix, None) {
                    result = Err(error);
                    break;
                }
            }
            Err(error) => {
                result = Err(error.into());
                break;
            }
        }
        if !active {
            if !seen && started.elapsed() >= START_GRACE {
                break;
            }
            if idle_since.is_some_and(|since| since.elapsed() >= IDLE_GRACE) {
                break;
            }
        }
        tokio::select! {
            joined = &mut server => {
                if let Ok(Err(error)) = joined {
                    result = Err(error.into());
                }
                break;
            }
            _ = tokio::time::sleep(POLL) => {}
        }
    }
    server.abort();
    let _ = lock.set_len(0);
    result
}

#[cfg(not(feature = "guest"))]
pub(crate) struct MdnsSession {
    server: tokio::task::JoinHandle<()>,
    watcher: tokio::task::JoinHandle<()>,
    lock: File,
}

#[cfg(not(feature = "guest"))]
impl MdnsSession {
    pub(crate) async fn stop(self) {
        self.watcher.abort();
        self.server.abort();
        let _ = self.watcher.await;
        let _ = self.server.await;
        let _ = self.lock.set_len(0);
    }
}

#[cfg(not(feature = "guest"))]
pub(crate) async fn start_mdns(
    ip: Option<Ipv4Addr>,
    targets: Vec<(String, String)>,
) -> Result<MdnsSession> {
    let ip = match ip {
        Some(ip) => ip,
        None => lan_address()?,
    };
    stop_auto()?;
    let lock = acquire_lock()?.ok_or("portless gateway is already running")?;
    write_pid(&lock)?;
    let mut config = auto_config();
    config.lan = Some(Lan::new(ip));
    let secure = config.https.is_some();
    let gateway = Gateway::bind(config).await?;
    let suffix = if secure {
        ".test".to_string()
    } else {
        format!(".localhost:{}", gateway.http_addr()?.port())
    };
    let lan_port = gateway.lan_https_addr().map(|addr| addr.port());
    if let Some(cert) = gateway.certificate() {
        eprintln!(
            "Scan to install the CA certificate on your device:\n{}\n",
            cert.qr_code()?
        );
    }
    let routes = gateway.routes();
    let server = tokio::spawn(async move {
        let _ = gateway.serve().await;
    });
    let selections: Vec<Selection> = targets
        .iter()
        .map(|(container, _)| Selection {
            name: container.clone(),
            target: None,
        })
        .collect();
    let host_names: BTreeMap<String, String> = targets
        .into_iter()
        .map(|(container, host)| (mdns_name(&container), mdns_name(&host)))
        .collect();
    let watcher = tokio::spawn(async move {
        let mut discovery = Discovery::default();
        loop {
            let tasks = running().await.unwrap_or_default();
            match discovery.routes(&tasks, &selections).await {
                Ok(routes_found) => {
                    let mut mapped = BTreeMap::new();
                    for (container, port) in routes_found {
                        let host = host_names.get(&container).cloned().unwrap_or(container);
                        if mapped.insert(host.clone(), port).is_some() {
                            eprintln!("roka: multiple containers map to {host}.local");
                            return;
                        }
                    }
                    if let Err(error) = update(&routes, mapped, &suffix, lan_port) {
                        eprintln!("roka: {error}");
                        return;
                    }
                }
                Err(error) => {
                    eprintln!("roka: {error}");
                    return;
                }
            }
            tokio::time::sleep(POLL).await;
        }
    });
    Ok(MdnsSession {
        server,
        watcher,
        lock,
    })
}

#[cfg(not(feature = "guest"))]
fn mdns_name(value: &str) -> String {
    value.to_ascii_lowercase().replace('_', "-")
}

#[cfg(not(feature = "guest"))]
fn lan_address() -> Result<Ipv4Addr> {
    // Ask the OS which interface it would use. No packet is sent.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect((Ipv4Addr::new(1, 1, 1, 1), 53))?;
    match socket.local_addr()?.ip() {
        IpAddr::V4(ip) if ip.is_private() || ip.is_link_local() => Ok(ip),
        _ => Err("specify a private interface with --mdns=IP".into()),
    }
}

async fn running() -> Result<Vec<TaskSummary>> {
    #[cfg(target_os = "macos")]
    return crate::machine::host::running().await;
    #[cfg(target_os = "linux")]
    Ok(roka_oci::client::ps(false).await?)
}

fn update(
    routes: &Routes,
    targets: BTreeMap<String, u16>,
    suffix: &str,
    lan: Option<u16>,
) -> Result<()> {
    let current = routes.list();
    for (name, old) in &current {
        if targets.get(name) != Some(&old.port) {
            routes.remove(name)?;
        }
    }
    for (name, port) in targets {
        if let Some(route) = current.get(&name)
            && route.port == port
        {
            if let Some(tls) = lan
                && !route.shared
            {
                routes.share(&name)?;
                eprintln!("Container is running at https://{name}.local:{tls}");
            }
            continue;
        }
        routes.add(&name, port)?;
        if let Some(tls) = lan {
            routes.share(&name)?;
            eprintln!("Container is running at https://{name}.local:{tls}");
        } else {
            let scheme = if suffix == ".test" { "https" } else { "http" };
            eprintln!("{scheme}://{name}{suffix} -> 127.0.0.1:{port}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn task(name: &str, ports: Vec<(u16, u16)>) -> TaskSummary {
        let mut summary = TaskSummary::new("id", name, "running", "app");
        summary.ports = ports;
        summary.udp_ports = vec![(9000, 80)];
        summary
    }

    #[test]
    fn portless_installs_and_uninstalls() {
        assert!(crate::Cli::try_parse_from(["roka", "portless"]).is_ok());
        assert!(crate::Cli::try_parse_from(["roka", "portless", "--dry-run"]).is_ok());
        assert!(crate::Cli::try_parse_from(["roka", "portless", "--uninstall"]).is_ok());
        assert!(crate::Cli::try_parse_from(["roka", "portless", "serve"]).is_err());
        assert!(crate::Cli::try_parse_from(["roka", "portless", "--mdns"]).is_err());
        assert!(crate::Cli::try_parse_from(["roka", "portless", "--remove"]).is_err());
        assert!(crate::Cli::try_parse_from(["roka", "run", "--mdns", "img"]).is_ok());
        assert!(crate::Cli::try_parse_from(["roka", "run", "--mdns=192.168.1.2", "img"]).is_ok());
        assert!(crate::Cli::try_parse_from(["roka", "run", "--mdns", "-d", "img"]).is_err());
        assert!(crate::Cli::try_parse_from(["roka", "compose", "up", "--mdns"]).is_ok());
        assert!(crate::Cli::try_parse_from(["roka", "compose", "up", "--mdns", "-d"]).is_err());
    }

    #[test]
    fn gateway_lock_holds_owner_pid_until_released() {
        let tmp = tempfile::tempdir().unwrap();
        let file = lock_file(tmp.path()).unwrap();
        assert!(try_lock(&file).unwrap());
        write_pid(&file).unwrap();
        assert_eq!(read_pid(&file).unwrap(), Some(std::process::id() as i32));
        let second = lock_file(tmp.path()).unwrap();
        assert!(!try_lock(&second).unwrap());
        drop(file);
        assert!(try_lock(&second).unwrap());
        assert_eq!(read_pid(&second).unwrap(), Some(std::process::id() as i32));
    }

    #[tokio::test]
    async fn discovery_uses_published_tcp_and_respects_selection() {
        let tasks = [
            task("shop_web-1", vec![(5001, 3000), (5002, 80)]),
            task("db", vec![(5433, 5432)]),
        ];
        assert_eq!(
            Discovery::default().routes(&tasks, &[]).await.unwrap(),
            BTreeMap::from([("shop-web-1".into(), 5002)])
        );
        assert_eq!(
            Discovery::default()
                .routes(&tasks, &["shop_web-1:3000".parse().unwrap()])
                .await
                .unwrap(),
            BTreeMap::from([("shop-web-1".into(), 5001)])
        );
        assert!(
            Discovery::default()
                .routes(&tasks, &["shop_web-1".parse().unwrap()])
                .await
                .is_err()
        );
        assert!(
            Discovery::default()
                .routes(&tasks, &["db:80".parse().unwrap()])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn localhost_forwards_http_and_tracks_changes_without_installation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut config = Config::new("roka", tmp.path().join("unused"));
        config.http_port = 0;
        let gateway = Gateway::bind(config).await?;
        assert!(gateway.certificate().is_none() && gateway.https_addr().is_none());
        let addr = gateway.http_addr()?;
        let routes = gateway.routes();
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = backend.local_addr()?.port();
        let set = |port| {
            update(
                &routes,
                BTreeMap::from([("roka".into(), port)]),
                ".localhost:8088",
                None,
            )
        };
        set(port)?;
        let server = tokio::spawn(gateway.serve());
        let responder = tokio::spawn(async move {
            let (mut stream, _) = backend.accept().await.unwrap();
            let mut buf = [0; 1024];
            assert!(stream.read(&mut buf).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: roka.localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut reply = String::new();
            client.read_to_string(&mut reply).await.unwrap();
            assert!(reply.ends_with("ok"), "{reply}");
            responder.await.unwrap();
        })
        .await?;
        set(1234)?;
        assert_eq!(routes.list()["roka"].port, 1234);
        update(&routes, BTreeMap::new(), ".localhost:8088", None)?;
        assert!(routes.list().is_empty());
        server.abort();
        assert!(!tmp.path().join("unused").exists());
        Ok(())
    }
}
