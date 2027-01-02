//! Optional per-user Docker Engine API. The runtime retains ownership of all
//! task, image, volume and network operations, including host grant checks.
mod api;
mod containers;
mod create;
mod images;
mod resources;
mod streams;

use api::{Engine, handle};
use hyper::{server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path,
    sync::Arc,
};
use tokio::{net::UnixListener, sync::Semaphore};

#[cfg(not(feature = "guest"))]
fn spawn_portless_helper() -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    let lock_path = roka_oci::data_dir().join("domains").join("gateway.lock");
    if let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    {
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    let program = std::env::current_exe()
        .ok()
        .map(|path| path.with_file_name("roka"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("roka"));
    let mut command = std::process::Command::new(program);
    command
        .arg("__portless-auto")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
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

fn bind(path: &Path, uid: u32) -> io::Result<(File, UnixListener)> {
    let dir = path.parent().unwrap();
    let metadata = fs::symlink_metadata(dir)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "expected a private, user-owned Roka runtime directory",
        ));
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("docker.lock"))?;
    lock.try_lock()
        .map_err(|_| io::Error::other("roka-docker already running"))?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() || meta.uid() != uid {
            return Err(io::Error::other("unexpected Docker socket path"));
        }
        fs::remove_file(path)?;
    }
    let socket = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok((lock, socket))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = roka_oci::run_dir().join("docker.sock");
    match std::env::args().nth(1).as_deref() {
        Some("socket") => {
            println!("{}", path.display());
            return Ok(());
        }
        Some("serve") => {}
        _ => return Err("usage: roka-docker serve | socket".into()),
    }
    roka_oci::client::check_runtime().await?;
    #[cfg(not(feature = "guest"))]
    if std::env::var_os("ROKA_DISABLE_PORTLESS_AUTO").is_none() {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if let Ok(tasks) = roka_oci::client::ps(false).await
                    && tasks.iter().any(|task| !task.ports.is_empty())
                {
                    let _ = spawn_portless_helper();
                }
            }
        });
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let (_lock, listener) = bind(&path, uid)?;
    let engine = Arc::new(Engine::open()?);
    let permits = Arc::new(Semaphore::new(256));
    eprintln!("Listening on unix://{}", path.display());
    loop {
        let permit = permits.clone().acquire_owned().await?;
        let (stream, _) = listener.accept().await?;
        if stream.peer_cred()?.uid() != uid {
            continue;
        }
        let engine = engine.clone();
        tokio::spawn(async move {
            let _permit = permit;
            // Connection closure is normal for Docker's interruptible streams.
            let _ = http1::Builder::new()
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |req| handle(engine.clone(), req)),
                )
                .with_upgrades()
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn listener_uses_a_private_socket_and_never_replaces_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docker.sock");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let uid = fs::metadata(dir.path()).unwrap().uid();
        fs::write(&path, "original").unwrap();
        assert!(bind(&path, uid).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        fs::remove_file(&path).unwrap();
        let socket = bind(&path, uid).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert!(bind(&path, uid).is_err());
        drop(socket);
        assert!(bind(&path, uid).is_ok());
    }
}
