//! A local client whose control socket and task logs belong to one supervisor.
use super::{
    LaunchResult, Request, RuntimeInfo, TaskSummary, call_at, log_path_at, logs, protocol,
    runtime_info_at,
};
use crate::service::Service;
use std::{
    fmt, io,
    path::{Path, PathBuf},
};
use tokio::io::DuplexStream;

/// Failures from an explicitly selected supervisor. Match the variant rather
/// than relying on the diagnostic text returned by a particular version.
#[derive(Debug)]
#[non_exhaustive]
pub enum InstanceError {
    /// Local validation failed before sending a request.
    InvalidInput(String),
    /// The backend or protocol reported in the handshake is incompatible.
    Incompatible(RuntimeInfo),
    /// The supervisor returned a final error reply.
    Rejected(String),
    /// A task reached a terminal state for the requested readiness condition.
    ConditionFailed(String),
    /// A watch lost continuity, for instance because the task restarted.
    ObservationLost(&'static str),
    /// The requested image was absent when calling [Instance::run].
    MissingTag,
    /// The endpoint or log is unavailable, or an observation failed.
    Unavailable(io::Error),
    /// A mutation was sent but its result could not be established.
    /// Reconcile with the supervisor before attempting another mutation.
    OutcomeUnknown(io::Error),
}

impl InstanceError {
    pub(super) fn transport(mutation_sent: bool, error: io::Error) -> Self {
        if mutation_sent {
            Self::OutcomeUnknown(error)
        } else {
            Self::Unavailable(error)
        }
    }
}

impl fmt::Display for InstanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message)
            | Self::Rejected(message)
            | Self::ConditionFailed(message) => f.write_str(message),
            Self::ObservationLost(message) => f.write_str(message),
            Self::MissingTag => f.write_str("image not found"),
            Self::Incompatible(info) => write!(
                f,
                "Incompatible runtime {} (protocol {}, expected {} with roka-run). Upgrade the client and runtime together and restart the Roka services",
                info.version,
                info.protocol,
                protocol::VERSION
            ),
            Self::Unavailable(e) if e.kind() == io::ErrorKind::TimedOut => {
                f.write_str("Roka runtime timed out")
            }
            Self::Unavailable(e) => write!(f, "Roka runtime: {e}"),
            Self::OutcomeUnknown(e) => write!(
                f,
                "Roka runtime: reply lost ({e}). Outcome unknown. Check the supervisor state before retrying"
            ),
        }
    }
}

impl std::error::Error for InstanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unavailable(e) | Self::OutcomeUnknown(e) => Some(e),
            _ => None,
        }
    }
}

/// Completion reported by the supervisor, independent of client failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitStatus {
    /// Exit code, including 128 plus the signal number for a signaled task.
    Code(u8),
    /// The task finished but the supervisor could not recover its exit code.
    Unknown,
}

/// A checked local supervisor endpoint. Clones share no connection or mutable
/// process state. Each operation opens its own same-user Unix socket.
#[derive(Clone, Debug)]
pub struct Instance {
    pub(super) socket: PathBuf,
    data: PathBuf,
}

impl Instance {
    /// Check the backend and launch protocol. Pass the absolute control socket
    /// and the matching data directory containing `logs/`. The caller selects
    /// both paths, independent of HOME and XDG_RUNTIME_DIR.
    pub async fn connect(
        socket: impl Into<PathBuf>,
        data: impl Into<PathBuf>,
    ) -> Result<Self, InstanceError> {
        let instance = Self {
            socket: socket.into(),
            data: data.into(),
        };
        if !instance.socket.is_absolute() || !instance.data.is_absolute() {
            return Err(InstanceError::InvalidInput(
                "Runtime socket and data directory must be absolute paths".into(),
            ));
        }
        instance.runtime_info().await?;
        Ok(instance)
    }

    /// Repeat the compatibility check and read current quarantine status.
    pub async fn runtime_info(&self) -> Result<RuntimeInfo, InstanceError> {
        runtime_info_at(&self.socket).await
    }

    /// Import a local OCI layout pinned by manifest digest and image config ID.
    /// Keep the layout alive and immutable until this call completes.
    pub async fn import_layout(
        &self,
        path: &Path,
        manifest: &str,
        id: &str,
    ) -> Result<String, InstanceError> {
        let path = path
            .canonicalize()
            .map_err(|e| InstanceError::InvalidInput(e.to_string()))?;
        call_at(
            &self.socket,
            Request::ImportLayout(path, manifest.into(), id.into()),
        )
        .await
    }

    /// Import a tagless deployment archive pinned by image config ID.
    pub async fn import_archive(&self, path: &Path, id: &str) -> Result<String, InstanceError> {
        let path = path
            .canonicalize()
            .map_err(|e| InstanceError::InvalidInput(e.to_string()))?;
        call_at(&self.socket, Request::Import(path, id.into())).await
    }

    /// Reserve and start one task. Only [LaunchResult::MissingTag] establishes
    /// that a missing image prevented launch. A lost reply is never replayed.
    pub async fn launch(
        &self,
        service: Service,
        auto_remove: bool,
    ) -> Result<LaunchResult, InstanceError> {
        super::launch_at(&self.socket, service, auto_remove).await
    }

    /// Start a task from a local image and retain it until explicit removal.
    pub async fn run(&self, service: Service) -> Result<String, InstanceError> {
        match self.launch(service, false).await? {
            LaunchResult::Started(id) => Ok(id),
            LaunchResult::MissingTag => Err(InstanceError::MissingTag),
        }
    }

    /// Wait without a task deadline. A value of -1 means the exit code is unknown.
    pub async fn wait(&self, id: &str) -> Result<i32, InstanceError> {
        call_at(&self.socket, Request::Wait(id.into())).await
    }

    /// Wait for task completion, distinguishing a missing exit code from a
    /// failure to observe the task.
    pub async fn wait_status(&self, id: &str) -> Result<ExitStatus, InstanceError> {
        match self.wait(id).await? {
            -1 => Ok(ExitStatus::Unknown),
            code => u8::try_from(code).map(ExitStatus::Code).map_err(|_| {
                InstanceError::Unavailable(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid task exit status",
                ))
            }),
        }
    }

    /// List running tasks, including stopped tasks when `all` is true.
    pub async fn ps(&self, all: bool) -> Result<Vec<TaskSummary>, InstanceError> {
        call_at(&self.socket, Request::Ps { all }).await
    }

    /// Resolve an unambiguous task name or ID prefix on this supervisor.
    pub async fn resolve_task(&self, key: &str) -> Result<String, InstanceError> {
        call_at(&self.socket, Request::ResolveTask(key.into())).await
    }

    /// Start a retained container by exact ID, for example after a failed replacement.
    pub async fn start(&self, id: &str) -> Result<(), InstanceError> {
        call_at(&self.socket, Request::Start(id.into())).await
    }

    /// Request a graceful stop, allowing up to `grace` seconds before a kill.
    pub async fn stop(&self, id: &str, grace: u64) -> Result<(), InstanceError> {
        call_at(&self.socket, Request::Stop(id.into(), grace)).await
    }

    /// Inspect an exact task ID. An absent task returns JSON null.
    pub async fn inspect(&self, id: &str) -> Result<serde_json::Value, InstanceError> {
        call_at(&self.socket, Request::Inspect(id.into())).await
    }

    /// Remove a stopped task, refusing to tear down a running process.
    pub async fn remove_stopped(&self, id: &str) -> Result<(), InstanceError> {
        call_at(&self.socket, Request::RemoveStopped(id.into())).await
    }

    /// Force teardown of a managed task, including a still-running process.
    pub async fn remove(&self, id: &str) -> Result<(), InstanceError> {
        call_at(&self.socket, Request::Remove(id.into())).await
    }

    /// Copy a filtered snapshot or follow one stream until the caller signals completion.
    pub async fn copy_logs(
        &self,
        id: &str,
        stderr: bool,
        output: impl tokio::io::AsyncWrite + Unpin,
        done: tokio::sync::watch::Receiver<bool>,
        options: super::LogOptions,
    ) -> Result<(), InstanceError> {
        let path = log_path_at(&self.data, id, stderr).map_err(InstanceError::InvalidInput)?;
        logs::copy_options(&path, output, done, options)
            .await
            .map(|_| ())
            .map_err(InstanceError::Unavailable)
    }

    /// Read up to the most recent 64 KiB of stdout or stderr, optionally
    /// following later writes. Drop a follower when the application is done.
    pub async fn log_stream(
        &self,
        id: &str,
        stderr: bool,
        follow: bool,
    ) -> Result<DuplexStream, InstanceError> {
        let path = log_path_at(&self.data, id, stderr).map_err(InstanceError::InvalidInput)?;
        logs::stream(&path, follow)
            .await
            .map_err(InstanceError::Unavailable)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::protocol::Reply;
    use serde_json::{Value, json};
    use std::{fs, time::Duration};
    use tokio::{io::AsyncReadExt, net::UnixListener};

    fn info(version: u32) -> Value {
        json!({"backend":"roka-run", "version":"test", "protocol":version})
    }

    async fn answer(listener: &UnixListener, response: impl FnOnce(Request) -> Value) {
        let (mut client, _) = listener.accept().await.unwrap();
        let request = protocol::receive(&mut client).await.unwrap();
        protocol::send(&mut client, &Reply::Ok(response(request)))
            .await
            .unwrap();
    }

    // Both supervisors issue the same task ID. Its inspection and log data
    // must only come from the endpoint selected for this instance.
    async fn exercise(name: &str) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("state");
        let socket = temp.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let task = "a".repeat(64);
        let config = format!("sha256:{}", "b".repeat(64));
        let dir = root.join("logs").join(&task);
        fs::create_dir_all(&dir).unwrap();
        let log = logs::create(&dir.join("stdout.log"), 1024).unwrap();
        logs::append(&log, name.as_bytes()).unwrap();

        let serve = async {
            for step in 0..7 {
                answer(&listener, |request| match (step, request) {
                    (0, Request::RuntimeInfo) => info(protocol::VERSION),
                    (1, Request::ImportLayout(path, manifest, id)) => {
                        assert_eq!(
                            (path, manifest.as_str(), &id),
                            (root.clone(), name, &config)
                        );
                        json!(id)
                    }
                    (
                        2,
                        Request::Launch {
                            protocol,
                            service,
                            auto_remove: false,
                        },
                    ) => {
                        assert_eq!(protocol, protocol::VERSION);
                        assert_eq!(*service, Service::new(&config, Some(name)));
                        json!(LaunchResult::Started(task.clone()))
                    }
                    (3, Request::Inspect(id)) if id == task => json!({"name":name}),
                    (4, Request::Stop(id, 3)) if id == task => Value::Null,
                    (5, Request::Wait(id)) if id == task => json!(42),
                    (6, Request::RemoveStopped(id)) if id == task => Value::Null,
                    _ => panic!("unexpected request at step {step}"),
                })
                .await;
            }
        };
        let use_client = async {
            let client = Instance::connect(&socket, &root).await.unwrap();
            let id = client.import_layout(&root, name, &config).await.unwrap();
            let id = client.run(Service::new(&id, Some(name))).await.unwrap();
            assert_eq!(client.inspect(&id).await.unwrap()["name"], name);
            client.stop(&id, 3).await.unwrap();
            assert_eq!(client.wait(&id).await.unwrap(), 42);
            let mut text = String::new();
            client
                .log_stream(&id, false, false)
                .await
                .unwrap()
                .read_to_string(&mut text)
                .await
                .unwrap();
            assert_eq!(text, name);
            assert!(matches!(
                client.log_stream("../invalid", false, false).await,
                Err(InstanceError::InvalidInput(_))
            ));
            client.remove_stopped(&id).await.unwrap();
        };
        tokio::join!(serve, use_client);
    }

    #[tokio::test]
    async fn udp_launch_checks_for_a_downgraded_supervisor_before_mutating() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = async {
            for version in [protocol::VERSION, 3] {
                answer(&listener, |request| {
                    assert!(matches!(request, Request::RuntimeInfo));
                    info(version)
                })
                .await;
            }
        };
        let client = async {
            let instance = Instance::connect(&socket, dir.path()).await.unwrap();
            let mut service = Service::new("example", None);
            service.udp_ports.push(crate::service::PublishedPort {
                host: None,
                target: 9000,
            });
            let err = instance.run(service).await.unwrap_err();
            assert!(matches!(err, InstanceError::Incompatible(ref info) if info.protocol == 3));
            assert!(err.to_string().contains("Upgrade"));
        };
        tokio::join!(server, client);
    }

    #[tokio::test]
    async fn concurrent_instances_keep_requests_and_logs_separate() {
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(exercise("left"), exercise("right"));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn observations_and_stability_checks_use_the_selected_supervisor() {
        use crate::observe::{
            Condition, Event, EventKind, Health, ResourceStats, TaskHealth, TaskState,
        };
        use crate::probe::HttpProbe;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let status = TaskHealth {
            id: "web".into(),
            state: TaskState::Running,
            health: Health::Healthy,
            started_at: 42,
            restart_count: 0,
            exit_code: None,
        };
        let serve = async {
            answer(&listener, |_| info(protocol::VERSION)).await;
            for step in 0..4 {
                answer(&listener, |request| match (step, request) {
                    (0, Request::Health(id)) if id == "web" => json!(status),
                    (1, Request::Stats(ids)) if ids == ["web"] => {
                        json!({"web": ResourceStats { started_at: 42, ..Default::default() }})
                    }
                    (2, Request::ProbeTcp { id, host_port: 80 }) if id == "web" => json!(true),
                    (
                        3,
                        Request::ProbeHttp {
                            id, host_port: 80, ..
                        },
                    ) if id == "web" => json!(true),
                    _ => panic!("unexpected observation at step {step}"),
                })
                .await;
            }
            let (mut subscription, _) = listener.accept().await.unwrap();
            assert!(
                matches!(protocol::receive(&mut subscription).await.unwrap(),
                Request::Watch(id) if id == "web")
            );
            let snapshot = Event {
                kind: EventKind::Snapshot,
                status: status.clone(),
            };
            protocol::send(&mut subscription, &Reply::Ok(json!(snapshot)))
                .await
                .unwrap();
            // The stability window must end with a fresh read from this same socket.
            answer(&listener, |request| {
                assert!(matches!(request, Request::Health(id) if id == "web"));
                json!(status)
            })
            .await;
        };
        let observe = async {
            let client = Instance::connect(&socket, dir.path()).await.unwrap();
            assert_eq!(client.health("web").await.unwrap(), status);
            assert_eq!(client.stats(&["web"]).await.unwrap()["web"].started_at, 42);
            assert!(client.probe_tcp("web", 80).await.unwrap());
            assert!(
                client
                    .probe_http("web", 80, HttpProbe::default())
                    .await
                    .unwrap()
            );
            let ready = client
                .wait_ready(
                    "web",
                    Condition::Healthy,
                    Duration::from_millis(1),
                    Duration::from_secs(3),
                )
                .await
                .unwrap();
            assert_eq!(ready, status);
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, observe)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn incompatible_handshake_and_lost_launch_reply_are_final() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        assert!(matches!(
            Instance::connect("relative.sock", dir.path()).await,
            Err(InstanceError::InvalidInput(_))
        ));
        assert!(matches!(
            Instance::connect(&socket, "relative").await,
            Err(InstanceError::InvalidInput(_))
        ));
        let serve = async {
            answer(&listener, |_| info(protocol::VERSION + 1)).await;
            answer(&listener, |_| info(protocol::VERSION)).await;
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(matches!(
                protocol::receive(&mut stream).await.unwrap(),
                Request::Launch {
                    auto_remove: false,
                    ..
                }
            ));
            // Simulate a supervisor that accepted the launch but lost its reply.
            drop(stream);
            answer(&listener, |request| {
                assert!(matches!(request, Request::Ps { all: true }));
                json!([{"id":"abc", "name":"one", "state":"exited", "image":"image", "ports":[]}])
            })
            .await;
            answer(&listener, |request| {
                assert!(matches!(request, Request::ResolveTask(name) if name == "one"));
                json!("abc")
            })
            .await;
        };
        let use_client = async {
            let connect = || Instance::connect(&socket, dir.path());
            assert!(matches!(
                connect().await,
                Err(InstanceError::Incompatible(info)) if info.protocol == protocol::VERSION + 1
            ));
            let client = connect().await.unwrap();
            assert!(matches!(
                client.run(Service::new("image", Some("one"))).await,
                Err(InstanceError::OutcomeUnknown(_))
            ));
            let tasks = client.ps(true).await.unwrap();
            assert_eq!(tasks[0].name, "one");
            assert_eq!(client.resolve_task("one").await.unwrap(), tasks[0].id);
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, use_client);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn distinguish_rejection_disconnect_and_unknown_exit() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let serve = async {
            answer(&listener, |_| info(protocol::VERSION)).await;
            for code in [0, 137, -1] {
                answer(&listener, |request| {
                    assert!(matches!(request, Request::Wait(_)));
                    json!(code)
                })
                .await;
            }
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(matches!(
                protocol::receive(&mut stream).await.unwrap(),
                Request::RemoveStopped(_)
            ));
            protocol::send(&mut stream, &Reply::Err("Outcome unknown".into()))
                .await
                .unwrap();
            answer(&listener, |_| json!(LaunchResult::MissingTag)).await;
            // A malformed success is unsafe to replay, just like a lost reply.
            answer(&listener, |_| json!("unexpected result")).await;
            for mutation in [false, true] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request: Request = protocol::receive(&mut stream).await.unwrap();
                if mutation {
                    assert!(matches!(request, Request::Remove(_)));
                } else {
                    assert!(matches!(request, Request::ResolveTask(_)));
                }
            }
            drop(listener);
        };
        let use_client = async {
            let client = Instance::connect(&socket, dir.path()).await.unwrap();
            for status in [
                ExitStatus::Code(0),
                ExitStatus::Code(137),
                ExitStatus::Unknown,
            ] {
                assert_eq!(client.wait_status("id").await.unwrap(), status);
            }
            assert!(
                matches!(client.remove_stopped("id").await, Err(InstanceError::Rejected(message)) if message == "Outcome unknown")
            );
            assert!(matches!(
                client.run(Service::new("image", None)).await,
                Err(InstanceError::MissingTag)
            ));
            assert!(matches!(
                client.stop("id", 0).await,
                Err(InstanceError::OutcomeUnknown(_))
            ));
            assert!(matches!(
                client.resolve_task("name").await,
                Err(InstanceError::Unavailable(_))
            ));
            assert!(matches!(
                client.remove("id").await,
                Err(InstanceError::OutcomeUnknown(_))
            ));
            // The listener has gone away. This mutation was never sent.
            assert!(matches!(
                client.remove("id").await,
                Err(InstanceError::Unavailable(_))
            ));
            assert!(matches!(
                client
                    .import_archive(&dir.path().join("absent"), "id")
                    .await,
                Err(InstanceError::InvalidInput(_))
            ));
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, use_client);
        })
        .await
        .unwrap();
    }
}
