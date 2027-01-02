//! A foreground CLI lease owns the optional per-user Docker endpoint. HTTP
//! (including keep-alive connections and upgrades) crosses as raw bytes.
use super::*;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};

struct Endpoint {
    path: PathBuf,
    listener: UnixListener,
    ino: u64,
    _lock: File,
}

impl Endpoint {
    async fn bind(dir: &Path) -> io::Result<Self> {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("docker.lock"))?;
        lock.try_lock()
            .map_err(|_| Error::other("Docker endpoint is already active"))?;
        let path = dir.join("docker.sock");
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
                return Err(Error::other("unexpected file at the Docker socket path"));
            }
            match UnixStream::connect(&path).await {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(&path)?,
                Err(e) => return Err(e),
                Ok(_) => return Err(Error::other("Docker socket already in use")),
            }
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            ino: fs::symlink_metadata(&path)?.ino(),
            path,
            listener,
            _lock: lock,
        })
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && m.ino() == self.ino)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

async fn open() -> io::Result<Channel> {
    timeout(Duration::from_secs(20), async {
        let mut guest = channel(()).await?;
        send(&mut guest.stream, &Request::Docker).await?;
        receive::<Result<(), String>>(&mut guest.stream)
            .await?
            .map_err(Error::other)?;
        Ok(guest)
    })
    .await?
}

// The guest owns HTTP semantics. Reconcile loopback listeners during long
// connections and after short requests without parsing the HTTP stream.
async fn refresh(
    ports: &Mutex<Ports>,
    snapshot: impl Future<Output = io::Result<State>>,
) -> io::Result<()> {
    let mut ports = ports.lock().await;
    let status = snapshot.await?;
    ports.reconcile(&status).await;
    let mut failed = None;
    for port in status.ports {
        if !ports.active.contains_key(&port)
            && let Err(error) = ports.bind_all(&[port]).await
        {
            failed = Some(error);
        }
    }
    failed.map_or(Ok(()), Err)
}

pub(super) async fn serve(mut owner: UnixStream, ports: Arc<Mutex<Ports>>) {
    let result = async {
        let endpoint = Endpoint::bind(&directory()?).await?;
        // Report readiness only after the guest adapter has started.
        drop(open().await?);
        Ok::<_, io::Error>(endpoint)
    }
    .await;
    let endpoint = match result {
        Ok(endpoint) => endpoint,
        Err(e) => {
            let _ = send(&mut owner, &e.to_string()).await;
            return;
        }
    };
    if send(&mut owner, &"").await.is_err() {
        return;
    }
    let mut peers = JoinSet::new();
    let mut tick = tokio::time::interval(Duration::from_millis(400));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut previous = None;
    loop {
        tokio::select! {
            _ = owner.read_u8() => return,
            accepted = endpoint.listener.accept(), if peers.len() < 64 => {
                let Ok((mut client,_)) = accepted else {return};
                peers.spawn(async move {
                    let mut guest = open().await?;
                    tokio::io::copy_bidirectional(&mut client,&mut guest.stream).await
                });
                continue;
            }
            _ = tick.tick(), if !peers.is_empty() => {}
            Some(_) = peers.join_next(), if !peers.is_empty() => {}
        }
        let warning = refresh(&ports, state()).await.err().map(|e| e.to_string());
        if !ports.lock().await.active.is_empty() {
            let _ = crate::domain::ensure_auto();
        }
        if warning != previous
            && let Some(message) = &warning
            && send(&mut owner, message).await.is_err()
        {
            return;
        }
        previous = warning;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn optional_endpoint_is_private_and_never_replaces_local_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("docker.sock");
        fs::write(&path, "keep").unwrap();
        assert!(Endpoint::bind(dir).await.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep");
        fs::remove_file(&path).unwrap();
        let other = UnixListener::bind(&path).unwrap();
        assert!(Endpoint::bind(dir).await.is_err());
        assert!(path.exists());
        drop(other);
        let socket = Endpoint::bind(dir).await.unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert!(Endpoint::bind(dir).await.is_err());
        assert!(UnixStream::connect(&path).await.is_ok());
        drop(socket);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn refresh_forwards_available_ports_and_releases_removed_ones() {
        let ports = Mutex::new(Ports::default());
        let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let occupied = busy.local_addr().unwrap().port();
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let status = State {
            ports: vec![occupied, port],
            ..State::default()
        };
        let error = refresh(&ports, async { Ok(status) }).await.unwrap_err();
        assert!(error.to_string().contains(&format!("localhost:{occupied}")));
        assert!(ports.lock().await.active.contains_key(&port));
        refresh(&ports, async { Ok(State::default()) })
            .await
            .unwrap();
        assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.is_ok());
    }
}
