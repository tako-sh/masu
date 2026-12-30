//! Control operations never invoke a shell or expose environment values on argv.
pub use crate::protocol::{LaunchResult, PrunableImage, RuntimeInfo, TaskSummary};
use crate::{
    protocol::{self, Reply, Request},
    run_dir,
};
use serde_json::Value;
use std::{io, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    net::UnixStream,
};

fn error(e: std::io::Error) -> String {
    format!("Roka runtime: {e}")
}

async fn connect(request: &Request) -> io::Result<UnixStream> {
    let mut socket = UnixStream::connect(run_dir().join("control.sock")).await?;
    protocol::check_peer(&socket)?;
    protocol::send(&mut socket, request).await?;
    Ok(socket)
}

async fn call<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, String> {
    let timeout = match &request {
        Request::Pull(..) => 1800,
        Request::Import(..)
        | Request::ImportLayout(..)
        | Request::Gc(..)
        | Request::PruneImages { .. }
        | Request::GcInstalls(..) => 600,
        Request::Stop(_, grace) => grace.saturating_add(30),
        Request::CheckRuntimeWithTcp | Request::RuntimeInfo | Request::ProbeTcp { .. } => 5,
        _ => 60,
    };
    let operation = async {
        let mut socket = connect(&request).await.map_err(error)?;
        let response = protocol::receive::<Reply>(&mut socket).await.map_err(|e| {
            if matches!(request, Request::Launch { .. }) {
                format!("Roka runtime: launch reply lost ({e}). Outcome unknown. Check roka ps -a and the runtime version before retrying")
            } else {
                error(e)
            }
        })??;
        serde_json::from_value(response).map_err(|_| "Unexpected runtime reply".into())
    };
    tokio::time::timeout(Duration::from_secs(timeout), operation)
        .await
        .map_err(|_| {
            if matches!(request, Request::Launch { .. }) {
                "Roka runtime timed out. Outcome unknown. Check roka ps -a before retrying"
            } else {
                "Roka runtime timed out"
            }
        })?
}

pub async fn check_runtime() -> Result<(), String> {
    runtime_backend().await.map(|_| ())
}

pub async fn runtime_backend() -> Result<String, String> {
    runtime_info().await.map(|info| info.backend)
}

/// Require the CLI launch protocol, even when the package version is unchanged.
pub async fn runtime_info() -> Result<RuntimeInfo, String> {
    let info: RuntimeInfo = call(Request::RuntimeInfo).await.map_err(|e| {
        format!("{e}. Check that roka-runtime.service is running and matches this installation")
    })?;
    if info.protocol != protocol::VERSION || info.backend != "roka-run" {
        return Err(format!(
            "Incompatible runtime {} (protocol {}, expected {} with roka-run). Upgrade the binaries together and restart roka-runtime.service",
            info.version,
            info.protocol,
            protocol::VERSION
        ));
    }
    Ok(info)
}
pub async fn create(service: crate::service::Service) -> Result<String, String> {
    call(Request::Create(Box::new(service))).await
}
/// Reserve and launch in a single mutation. Never retry a lost reply.
pub async fn run(service: crate::service::Service) -> Result<String, String> {
    call(Request::Run(Box::new(service))).await
}
/// Only MissingTag permits pulling and trying again with a pinned digest.
pub async fn launch(
    service: crate::service::Service,
    auto_remove: bool,
) -> Result<LaunchResult, String> {
    call(Request::Launch {
        protocol: protocol::VERSION,
        service: Box::new(service),
        auto_remove,
    })
    .await
}
pub async fn start(id: &str) -> Result<(), String> {
    call(Request::Start(id.into())).await
}
pub async fn wait(id: &str) -> Result<i32, String> {
    use io::ErrorKind;
    // A runtime restart drops outstanding sockets. Reconnect only the
    // read-only observer. A daemon reply, including an error, is final.
    let request = Request::Wait(id.into());
    let mut backoff = Duration::from_millis(25);
    let mut first_failure = None;
    loop {
        let attempt = async {
            let mut socket = connect(&request).await?;
            protocol::receive::<Result<i32, String>>(&mut socket).await
        };
        let failure = match attempt.await {
            Ok(reply) => return reply,
            Err(failure) => failure,
        };
        if !matches!(
            failure.kind(),
            ErrorKind::NotFound
                | ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
                | ErrorKind::Interrupted
        ) || first_failure
            .get_or_insert_with(tokio::time::Instant::now)
            .elapsed()
            >= Duration::from_secs(60)
        {
            return Err(error(failure));
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(1));
    }
}
pub async fn terminate(id: &str) -> Result<(), String> {
    call(Request::Terminate(id.into())).await
}
pub async fn stop(id: &str, grace: u64) -> Result<(), String> {
    call(Request::Stop(id.into(), grace)).await
}
/// Force teardown of a managed service, including a still-running process.
pub async fn remove(id: &str) -> Result<(), String> {
    call(Request::Remove(id.into())).await
}
/// Check the stopped precondition in the same critical section as deletion.
pub async fn remove_stopped(id: &str) -> Result<(), String> {
    call(Request::RemoveStopped(id.into())).await
}
pub async fn inspect(id: &str) -> Result<Value, String> {
    call(Request::Inspect(id.into())).await
}
/// Ask the runtime to connect to the container behind a published listener.
pub async fn probe_tcp(id: &str, host_port: u16) -> Result<bool, String> {
    call(Request::ProbeTcp {
        id: id.into(),
        host_port,
    })
    .await
}

pub async fn list(labels: &[String]) -> Result<Vec<Value>, String> {
    call(Request::List(labels.to_vec())).await
}

/// Compact CLI view. The label-filtered list API retains full inspection data.
pub async fn ps(all: bool) -> Result<Vec<TaskSummary>, String> {
    call(Request::Ps { all }).await
}

/// Resolve an unambiguous container name or ID prefix without inspecting every task.
pub async fn resolve_task(key: &str) -> Result<String, String> {
    call(Request::ResolveTask(key.into())).await
}

/// Minimal state for the VM controller. Never serialize the task inventory.
pub async fn machine_state() -> Result<(usize, Vec<u16>), String> {
    call(Request::MachineState).await
}

/// Open a stream to a published loopback port through its current lease.
pub async fn forward_port(port: u16) -> Result<UnixStream, String> {
    let mut socket = connect(&Request::ForwardPort(port)).await.map_err(error)?;
    protocol::receive::<Reply>(&mut socket)
        .await
        .map_err(error)??;
    Ok(socket)
}

pub async fn inspect_image(reference: &str) -> Result<Value, String> {
    call(Request::Image(reference.into())).await
}
pub async fn pull(reference: &str, platform: Option<&str>) -> Result<String, String> {
    call(Request::Pull(reference.into(), platform.map(Into::into))).await
}
pub(crate) const TAG_PREFIX: &str = "tag:";

/// Namespace mutable user tags separately from immutable deployment references.
pub fn local_tag(reference: &str) -> String {
    format!("{TAG_PREFIX}{reference}")
}

pub async fn image_tag(source: &str, alias: &str) -> Result<(), String> {
    call(Request::Tag(source.into(), alias.into())).await
}
pub async fn reuse_image(id: &str, tag: Option<&str>) -> Result<bool, String> {
    call(Request::ReuseImage(id.into(), tag.map(String::from))).await
}

pub async fn import_layout(path: &Path, manifest: &str, id: &str) -> Result<String, String> {
    call(Request::ImportLayout(
        path.canonicalize().map_err(error)?,
        manifest.into(),
        id.into(),
    ))
    .await
}
pub async fn import_archive(path: &Path, id: &str) -> Result<String, String> {
    call(Request::Import(
        path.canonicalize().map_err(error)?,
        id.into(),
    ))
    .await
}
pub async fn remove_image(reference: &str) -> Result<(), String> {
    call(Request::Evict(reference.into())).await
}
pub async fn gc(pins: &[String]) -> Result<(), String> {
    call(Request::Gc(pins.to_vec())).await
}

/// Preview or remove unused runtime roots. Retains all aliases. Supply full
/// config IDs for external deployment pins that are unknown to the daemon.
pub async fn prune_images(keep: &[String], apply: bool) -> Result<Vec<PrunableImage>, String> {
    call(Request::PruneImages {
        keep: keep.to_vec(),
        apply,
    })
    .await
}

/// Publish a successful job's writes as a read-only layer keyed by its task ID.
pub async fn commit_install(id: &str) -> Result<(), String> {
    call(Request::CommitInstall(id.into())).await
}
pub async fn has_install(key: &str, image: &str, scope: &str) -> Result<bool, String> {
    call(Request::HasInstall {
        key: key.into(),
        image: image.into(),
        scope: scope.into(),
    })
    .await
}
pub async fn gc_installs(pins: &[String]) -> Result<(), String> {
    call(Request::GcInstalls(pins.to_vec())).await
}
pub async fn exec(id: &str, args: &[String], input: Vec<u8>) -> Result<Value, String> {
    call(Request::Exec(id.into(), args.to_vec(), input)).await
}

/// CLI lookup accepts names and unambiguous ID prefixes. Keep the service
/// API above restricted to the exact task ID, including when feeding stdin.
pub async fn exec_container(key: String, args: Vec<String>) -> Result<Value, String> {
    call(Request::ExecContainer(key, args)).await
}

pub async fn copy_assets(image: &str, source: &str) -> Result<std::fs::File, String> {
    let mut socket = connect(&Request::Assets(image.into(), source.into()))
        .await
        .map_err(error)?;
    let reply = protocol::receive::<Reply>(&mut socket)
        .await
        .map_err(error)??;
    let size = reply
        .as_u64()
        .filter(|n| *n <= 1 << 30)
        .ok_or("Invalid public asset size")?;
    let mut file = tokio::fs::File::from_std(tempfile::tempfile().map_err(error)?);
    if tokio::io::copy(&mut socket.take(size), &mut file)
        .await
        .map_err(error)?
        != size
    {
        return Err("Truncated public asset archive".into());
    }
    file.flush().await.map_err(error)?;
    Ok(file.into_std().await)
}

pub(crate) mod logs;

fn log_path(id: &str, stderr: bool) -> Result<std::path::PathBuf, String> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("Invalid task ID".into());
    }
    let path = crate::data_dir().join("logs").join(id).join(if stderr {
        "stderr.log"
    } else {
        "stdout.log"
    });
    Ok(path)
}

pub async fn log_stream(id: &str, stderr: bool, follow: bool) -> Result<DuplexStream, String> {
    logs::stream(&log_path(id, stderr)?, follow)
        .await
        .map_err(error)
}

/// Copy retained output, including the last writes flushed before wait completed.
pub async fn copy_log(
    id: &str,
    stderr: bool,
    output: impl tokio::io::AsyncWrite + Unpin,
    done: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    logs::copy_until(&log_path(id, stderr)?, output, done)
        .await
        .map_err(error)
}
