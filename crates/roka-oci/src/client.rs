//! Control operations never invoke a shell or expose environment values on argv.
mod observe;
pub use crate::protocol::{ImageSummary, LaunchResult, PrunableImage, RuntimeInfo, TaskSummary};
use crate::{
    protocol::{self, Reply, Request},
    run_dir,
};
pub use observe::{Watch, health, probe_http, probe_tcp, stats, wait_ready, watch};
use serde_json::Value;
use std::{io, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    net::UnixStream,
    time::Instant,
};

fn error(e: std::io::Error) -> String {
    format!("Roka runtime: {e}")
}

async fn connect(request: &Request) -> io::Result<UnixStream> {
    connect_at(&run_dir().join("control.sock"), request).await
}

async fn connect_at(path: &Path, request: &Request) -> io::Result<UnixStream> {
    let mut socket = UnixStream::connect(path).await?;
    protocol::check_peer(&socket)?;
    protocol::send(&mut socket, request).await?;
    Ok(socket)
}

// A Wait may outlive several supervisor restarts. A connection that has
// stayed up for a full backoff interval marks a new outage if it later drops.
// Rapid accept/disconnect loops still share one deadline.
#[derive(Default)]
struct Recovery {
    first_failure: Option<Instant>,
    backoff: Duration,
}

impl Recovery {
    fn delay(
        &mut self,
        request: &Request,
        failure: io::ErrorKind,
        connected: Duration,
    ) -> Option<Duration> {
        use io::ErrorKind;
        const MAX_BACKOFF: Duration = Duration::from_secs(1);
        if !matches!(
            failure,
            ErrorKind::NotFound
                | ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
                | ErrorKind::Interrupted
        ) {
            return None;
        }
        let budget = match request {
            Request::Wait(_) => {
                if connected >= MAX_BACKOFF {
                    *self = Self::default();
                }
                Duration::from_secs(60)
            }
            // The service manager restarts the supervisor after one second.
            // Fail fast on a missing installation. Allow the socket to vanish
            // during a reconnect while the new supervisor binds its listener.
            Request::RuntimeInfo
            | Request::CheckRuntimeWithTcp
            | Request::MachineState
            | Request::Ps { .. }
            | Request::List(_)
            | Request::Health(_)
            | Request::Stats(_)
            | Request::Inspect(_)
            | Request::Volumes
            | Request::Images
            | Request::Image(_) => {
                if failure == ErrorKind::NotFound && self.first_failure.is_none() {
                    return None;
                }
                Duration::from_secs(3)
            }
            // Never replay mutations, probes, or name lookups that may
            // select a different target for a subsequent mutation.
            _ => return None,
        };
        let elapsed = self
            .first_failure
            .get_or_insert_with(Instant::now)
            .elapsed();
        if elapsed >= budget {
            return None;
        }
        self.backoff = (self.backoff * 2).clamp(Duration::from_millis(25), MAX_BACKOFF);
        Some(self.backoff.min(budget - elapsed))
    }
}

async fn exchange<T: serde::de::DeserializeOwned>(
    path: &Path,
    request: &Request,
    mutation_sent: &mut bool,
) -> Result<T, InstanceError> {
    let mut recovery = Recovery::default();
    loop {
        let (failure, connected) = match connect_at(path, request).await {
            Ok(mut socket) => {
                // The supervisor only acts on a complete frame. Mark this before
                // awaiting the reply so a deadline can distinguish the two phases.
                // Treat new operations conservatively until classified.
                *mutation_sent = !matches!(
                    request,
                    Request::CheckRuntimeWithTcp
                        | Request::RuntimeInfo
                        | Request::Wait(_)
                        | Request::Inspect(_)
                        | Request::Health(_)
                        | Request::Watch(_)
                        | Request::Stats(_)
                        | Request::ProbeHttp { .. }
                        | Request::ProbeTcp { .. }
                        | Request::List(_)
                        | Request::Ps { .. }
                        | Request::ResolveTask(_)
                        | Request::MachineState
                        | Request::Volumes
                        | Request::Images
                        | Request::Image(_)
                        | Request::HasInstall { .. }
                        | Request::PruneImages { apply: false, .. }
                );
                let started = Instant::now();
                match protocol::receive::<Reply>(&mut socket).await {
                    // A daemon reply, including an error, is always final.
                    Ok(reply) => {
                        let value = reply.map_err(InstanceError::Rejected)?;
                        return serde_json::from_value(value).map_err(|_| {
                            InstanceError::transport(
                                *mutation_sent,
                                io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "Unexpected runtime reply",
                                ),
                            )
                        });
                    }
                    Err(e) if *mutation_sent => return Err(InstanceError::OutcomeUnknown(e)),
                    Err(e) => (e, started.elapsed()),
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData
                ) =>
            {
                return Err(InstanceError::InvalidInput(e.to_string()));
            }
            Err(e) => (e, Duration::ZERO),
        };
        let Some(delay) = recovery.delay(request, failure.kind(), connected) else {
            return Err(InstanceError::Unavailable(failure));
        };
        tokio::time::sleep(delay).await;
    }
}

async fn call<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, String> {
    call_at(&run_dir().join("control.sock"), request)
        .await
        .map_err(|e| e.to_string())
}

async fn call_at<T: serde::de::DeserializeOwned>(
    path: &Path,
    request: Request,
) -> Result<T, InstanceError> {
    let mut mutation_sent = false;
    let operation = exchange(path, &request, &mut mutation_sent);
    let timeout = match &request {
        Request::Wait(_) => return operation.await,
        Request::Pull(..) | Request::Push(..) => 1800,
        Request::Load(_)
        | Request::Import(..)
        | Request::ImportLayout(..)
        | Request::Gc(..)
        | Request::PruneImages { .. }
        | Request::GcInstalls(..) => 600,
        Request::Stop(_, grace) => grace.saturating_add(30),
        Request::CheckRuntimeWithTcp
        | Request::RuntimeInfo
        | Request::ProbeTcp { .. }
        | Request::ProbeHttp { .. }
        | Request::Health(_) => 5,
        _ => 60,
    };
    tokio::time::timeout(Duration::from_secs(timeout), operation)
        .await
        .map_err(|_| InstanceError::transport(mutation_sent, io::ErrorKind::TimedOut.into()))?
}

pub async fn check_runtime() -> Result<(), String> {
    runtime_backend().await.map(|_| ())
}

pub async fn runtime_backend() -> Result<String, String> {
    runtime_info().await.map(|info| info.backend)
}

/// Require the CLI launch protocol, even when the package version is unchanged.
pub async fn runtime_info() -> Result<RuntimeInfo, String> {
    runtime_info_at(&run_dir().join("control.sock"))
        .await
        .map_err(|e| match e {
            InstanceError::Incompatible(_) => e.to_string(),
            _ => format!(
                "{e}. Check that roka-runtime.service is running and matches this installation"
            ),
        })
}

async fn runtime_info_at(path: &Path) -> Result<RuntimeInfo, InstanceError> {
    let info: RuntimeInfo = call_at(path, Request::RuntimeInfo).await?;
    if info.protocol != protocol::VERSION || info.backend != "roka-run" {
        return Err(InstanceError::Incompatible(info));
    }
    Ok(info)
}
pub async fn create(service: crate::service::Service) -> Result<String, String> {
    check_runtime().await?;
    call(Request::Create {
        protocol: protocol::VERSION,
        service: Box::new(service),
    })
    .await
}

async fn launch_at(
    path: &Path,
    service: crate::service::Service,
    auto_remove: bool,
) -> Result<LaunchResult, InstanceError> {
    // A protocol 3 supervisor rejects the new UDP field during decoding,
    // before it can report the protocol mismatch. Check before sending it.
    if !service.udp_ports.is_empty() {
        runtime_info_at(path).await?;
    }
    call_at(
        path,
        Request::Launch {
            protocol: protocol::VERSION,
            service: Box::new(service),
            auto_remove,
        },
    )
    .await
}

/// Launch once and distinguish a definitive rejection from a lost reply.
pub async fn run_checked(service: crate::service::Service) -> Result<String, InstanceError> {
    match launch_at(&run_dir().join("control.sock"), service, false).await? {
        LaunchResult::Started(id) => Ok(id),
        LaunchResult::MissingTag => Err(InstanceError::MissingTag),
    }
}

pub async fn run(service: crate::service::Service) -> Result<String, String> {
    run_checked(service).await.map_err(|e| e.to_string())
}
/// Only MissingTag permits pulling and trying again with a pinned digest.
pub async fn launch(
    service: crate::service::Service,
    auto_remove: bool,
) -> Result<LaunchResult, String> {
    launch_at(&run_dir().join("control.sock"), service, auto_remove)
        .await
        .map_err(|e| e.to_string())
}
pub async fn start(id: &str) -> Result<(), String> {
    call(Request::Start(id.into())).await
}
/// Wait without a task deadline. After each supervisor disconnect, allow up
/// to one minute for the runtime to recover the task and accept observers.
pub async fn wait(id: &str) -> Result<i32, String> {
    call(Request::Wait(id.into())).await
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

/// Hand an accepted connection to the supervisor for a direct relay to the
/// published port. The descriptor is duplicated to the supervisor; the
/// caller must not use the stream afterwards.
#[cfg(target_os = "linux")]
pub async fn forward_socket(
    port: u16,
    stream: std::os::unix::net::UnixStream,
) -> Result<(), String> {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    use std::os::fd::AsFd;
    let control = tokio::net::UnixStream::connect(run_dir().join("forward.sock"))
        .await
        .map_err(|e| e.to_string())?;
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut buffer = SendAncillaryBuffer::new(&mut space);
    let fds = [stream.as_fd()];
    if !buffer.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err("forward descriptor buffer".into());
    }
    let header = port.to_be_bytes();
    let count = sendmsg(
        control.as_fd(),
        &[std::io::IoSlice::new(&header)],
        &mut buffer,
        SendFlags::NOSIGNAL,
    )
    .map_err(|e| e.to_string())?;
    if count != header.len() {
        return Err("short forward descriptor write".into());
    }
    Ok(())
}

/// List qualified named volumes in this supervisor's data directory.
pub async fn volumes() -> Result<Vec<String>, String> {
    call(Request::Volumes).await
}

/// Explicitly remove a project-qualified volume not in use by any task.
pub async fn remove_volume(name: &str) -> Result<(), String> {
    call(Request::RemoveVolume(name.into())).await
}

/// List local images including their canonical user-visible tags.
pub async fn images() -> Result<Vec<ImageSummary>, String> {
    call(Request::Images).await
}

/// Push a stored image by config ID or local alias, returning the manifest digest.
pub async fn push(reference: &str, destination: &str) -> Result<String, String> {
    call(Request::Push(reference.into(), destination.into())).await
}

/// Admit an archive as an untagged image, returning its verified config ID.
/// For an independently pinned deployment use `import_archive` instead.
pub async fn load_archive(path: &Path) -> Result<String, String> {
    call(Request::Load(path.canonicalize().map_err(error)?)).await
}

/// Stream a single-image OCI archive without buffering it in client memory.
pub async fn save_image(
    reference: &str,
    output: impl tokio::io::AsyncWrite + Unpin,
) -> Result<(), String> {
    download(Request::Save(reference.into()), output).await
}

/// Stream an offline, qualified named volume as a tar archive. Remove tasks
/// referencing the volume first, including stopped tasks.
pub async fn backup_volume(
    name: &str,
    output: impl tokio::io::AsyncWrite + Unpin,
) -> Result<(), String> {
    download(Request::BackupVolume(name.into()), output).await
}

/// Restore a volume archive under a new qualified name without overwriting data.
pub async fn restore_volume(name: &str, archive: &Path) -> Result<(), String> {
    let file = tokio::fs::File::open(archive).await.map_err(error)?;
    let meta = file.metadata().await.map_err(error)?;
    if !meta.is_file() || meta.len() == 0 {
        return Err("expected a volume archive".into());
    }
    let mut socket = connect(&Request::RestoreVolume(name.into(), meta.len()))
        .await
        .map_err(error)?;
    protocol::receive::<Reply>(&mut socket)
        .await
        .map_err(error)??;
    if tokio::io::copy(&mut file.take(meta.len()), &mut socket)
        .await
        .map_err(error)?
        != meta.len()
    {
        return Err("truncated volume archive".into());
    }
    protocol::receive::<Reply>(&mut socket)
        .await
        .map_err(error)??;
    Ok(())
}

async fn download(
    request: Request,
    mut output: impl tokio::io::AsyncWrite + Unpin,
) -> Result<(), String> {
    let mut socket = connect(&request).await.map_err(error)?;
    let size = protocol::receive::<Reply>(&mut socket)
        .await
        .map_err(error)??
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or("Invalid archive size")?;
    if tokio::io::copy(&mut socket.take(size), &mut output)
        .await
        .map_err(error)?
        != size
    {
        return Err("Truncated archive".into());
    }
    output.flush().await.map_err(error)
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
pub async fn prestage(path: &Path, pin: String, cwd: &str, clean: bool) -> Result<(), String> {
    call(Request::Prestage(
        path.canonicalize().map_err(error)?,
        pin,
        cwd.to_owned(),
        clean,
    ))
    .await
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

/// Private transport for the matching CLI and guest relay.
#[doc(hidden)]
pub async fn exec_stream(
    key: String,
    args: Vec<String>,
    tty: Option<(u16, u16)>,
) -> io::Result<UnixStream> {
    connect(&Request::ExecStream { key, args, tty }).await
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

mod instance;
pub use instance::{ExitStatus, Instance, InstanceError};
pub(crate) mod logs;
pub use logs::{LogOptions, parse_since};

fn log_path(id: &str, stderr: bool) -> Result<std::path::PathBuf, String> {
    log_path_at(&crate::data_dir(), id, stderr)
}

fn log_path_at(data: &Path, id: &str, stderr: bool) -> Result<std::path::PathBuf, String> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("Invalid task ID".into());
    }
    let path = data
        .join("logs")
        .join(id)
        .join(if stderr { "stderr.log" } else { "stdout.log" });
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
    copy_run_output(id, stderr, output, done).await.map(|_| ())
}

/// Copy one foreground stream from byte zero, returning how many unread
/// bytes were overwritten before the client could copy them.
#[doc(hidden)]
pub async fn copy_run_output(
    id: &str,
    stderr: bool,
    output: impl tokio::io::AsyncWrite + Unpin,
    done: tokio::sync::watch::Receiver<bool>,
) -> Result<u64, String> {
    logs::copy_until(&log_path(id, stderr)?, output, done, None)
        .await
        .map_err(error)
}

/// Copy one stream using recorded ingestion times. Pass a receiver initialized
/// to true for a snapshot or signal true after the task finishes to follow it.
pub async fn copy_logs(
    id: &str,
    stderr: bool,
    output: impl tokio::io::AsyncWrite + Unpin,
    done: tokio::sync::watch::Receiver<bool>,
    options: LogOptions,
) -> Result<(), String> {
    logs::copy_options(&log_path(id, stderr)?, output, done, options)
        .await
        .map(|_| ())
        .map_err(error)
}

/// Copy the last N retained lines of one byte stream and follow until done.
/// Pass zero for new writes only, or None for the entire retained ring.
pub async fn copy_log_tail(
    id: &str,
    stderr: bool,
    output: impl tokio::io::AsyncWrite + Unpin,
    done: tokio::sync::watch::Receiver<bool>,
    tail: Option<usize>,
) -> Result<(), String> {
    logs::copy_until(&log_path(id, stderr)?, output, done, tail)
        .await
        .map(|_| ())
        .map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use io::ErrorKind::{ConnectionRefused, NotFound, Other, PermissionDenied, UnexpectedEof};
    use tokio::net::UnixListener;

    #[test]
    fn wait_recovers_again_after_a_long_running_observer_disconnects() {
        let wait = Request::Wait("task".into());
        let mut recovery = Recovery::default();
        let initial = Some(Duration::from_millis(25));
        assert_eq!(
            recovery.delay(&wait, UnexpectedEof, Duration::ZERO),
            initial
        );
        assert_eq!(
            recovery.delay(&wait, NotFound, Duration::ZERO),
            Some(Duration::from_millis(50))
        );
        recovery.first_failure = Some(Instant::now() - Duration::from_secs(61));
        assert_eq!(
            recovery.delay(&wait, ConnectionRefused, Duration::ZERO),
            None
        );
        // A rapid EOF must not extend the outage indefinitely.
        assert_eq!(
            recovery.delay(&wait, UnexpectedEof, Duration::from_millis(10)),
            None
        );
        assert_eq!(
            recovery.delay(&wait, UnexpectedEof, Duration::from_secs(60)),
            initial
        );
    }

    #[test]
    fn only_transient_observer_failures_are_retryable() {
        let mut recovery = Recovery::default();
        for request in [
            Request::ExecContainer("web".into(), vec!["touch".into()]),
            Request::ResolveTask("web".into()),
            Request::RemoveStopped("task".into()),
            Request::Stop("task".into(), 0),
            Request::Start("task".into()),
            Request::PruneImages {
                keep: Vec::new(),
                apply: true,
            },
        ] {
            assert_eq!(
                recovery.delay(&request, UnexpectedEof, Duration::ZERO),
                None
            );
        }
        let inspect = Request::Inspect("task".into());
        for failure in [NotFound, Other, PermissionDenied] {
            assert_eq!(recovery.delay(&inspect, failure, Duration::ZERO), None);
        }
        assert!(
            recovery
                .delay(&inspect, ConnectionRefused, Duration::ZERO)
                .is_some()
        );
        assert!(recovery.delay(&inspect, NotFound, Duration::ZERO).is_some());
        recovery.first_failure = Some(Instant::now() - Duration::from_secs(4));
        assert_eq!(
            recovery.delay(&inspect, UnexpectedEof, Duration::from_secs(4)),
            None
        );
    }

    #[tokio::test]
    async fn status_recovers_from_a_truncated_reply_across_listener_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        let old = UnixListener::bind(&path).unwrap();
        let serve = async {
            let (mut client, _) = old.accept().await.unwrap();
            assert!(matches!(
                protocol::receive(&mut client).await.unwrap(),
                Request::Ps { all: true }
            ));
            client.write_u32(10).await.unwrap();
            client.write_all(b"{").await.unwrap();
            drop(old);
            std::fs::remove_file(&path).unwrap();
            drop(client);
            tokio::time::sleep(Duration::from_millis(40)).await;
            let new = UnixListener::bind(&path).unwrap();
            let (mut client, _) = new.accept().await.unwrap();
            assert!(matches!(
                protocol::receive(&mut client).await.unwrap(),
                Request::Ps { all: true }
            ));
            protocol::send(&mut client, &Reply::Ok(serde_json::json!([])))
                .await
                .unwrap();
        };
        let request = Request::Ps { all: true };
        let status = call_at::<Vec<TaskSummary>>(&path, request);
        let ((), rows) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, status)
        })
        .await
        .unwrap();
        assert!(rows.unwrap().is_empty());
    }
}
