//! A local client whose control socket and task logs belong to one supervisor.
use super::{
    LaunchResult, Request, RuntimeInfo, call_at, error, exchange, log_path_at, logs, protocol,
    runtime_info_at,
};
use crate::service::Service;
use std::path::{Path, PathBuf};
use tokio::io::DuplexStream;

/// A checked local supervisor endpoint. Clones share no connection or mutable
/// process state. Each operation opens its own same-user Unix socket.
#[derive(Clone, Debug)]
pub struct Instance {
    socket: PathBuf,
    data: PathBuf,
}

impl Instance {
    /// Check the backend and launch protocol. Pass the absolute control socket
    /// and the matching data directory containing `logs/`. The caller selects
    /// both paths, independent of HOME and XDG_RUNTIME_DIR.
    pub async fn connect(
        socket: impl Into<PathBuf>,
        data: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        let instance = Self {
            socket: socket.into(),
            data: data.into(),
        };
        if !instance.socket.is_absolute() || !instance.data.is_absolute() {
            return Err("Runtime socket and data directory must be absolute paths".into());
        }
        instance.runtime_info().await?;
        Ok(instance)
    }

    /// Repeat the compatibility check and read current quarantine status.
    pub async fn runtime_info(&self) -> Result<RuntimeInfo, String> {
        runtime_info_at(&self.socket).await
    }

    /// Import a local OCI layout pinned by manifest digest and image config ID.
    /// Keep the layout alive and immutable until this call completes.
    pub async fn import_layout(
        &self,
        path: &Path,
        manifest: &str,
        id: &str,
    ) -> Result<String, String> {
        let path = path.canonicalize().map_err(error)?;
        call_at(
            &self.socket,
            Request::ImportLayout(path, manifest.into(), id.into()),
        )
        .await
    }

    /// Import a tagless deployment archive pinned by image config ID.
    pub async fn import_archive(&self, path: &Path, id: &str) -> Result<String, String> {
        let path = path.canonicalize().map_err(error)?;
        call_at(&self.socket, Request::Import(path, id.into())).await
    }

    /// Reserve and start one task. Only [LaunchResult::MissingTag] establishes
    /// that a missing image prevented launch. A lost reply is never replayed.
    pub async fn launch(
        &self,
        service: Service,
        auto_remove: bool,
    ) -> Result<LaunchResult, String> {
        call_at(
            &self.socket,
            Request::Launch {
                protocol: protocol::VERSION,
                service: Box::new(service),
                auto_remove,
            },
        )
        .await
    }

    /// Start a task from a local image and retain it until explicit removal.
    pub async fn run(&self, service: Service) -> Result<String, String> {
        match self.launch(service, false).await? {
            LaunchResult::Started(id) => Ok(id),
            LaunchResult::MissingTag => Err("image not found".into()),
        }
    }

    /// Wait without a task deadline, allowing supervisor recovery on disconnect.
    pub async fn wait(&self, id: &str) -> Result<i32, String> {
        exchange(&self.socket, &Request::Wait(id.into())).await
    }

    /// Request a graceful stop, allowing up to `grace` seconds before a kill.
    pub async fn stop(&self, id: &str, grace: u64) -> Result<(), String> {
        call_at(&self.socket, Request::Stop(id.into(), grace)).await
    }

    /// Inspect an exact task ID. An absent task returns JSON null.
    pub async fn inspect(&self, id: &str) -> Result<serde_json::Value, String> {
        call_at(&self.socket, Request::Inspect(id.into())).await
    }

    /// Remove a stopped task, refusing to tear down a running process.
    pub async fn remove_stopped(&self, id: &str) -> Result<(), String> {
        call_at(&self.socket, Request::RemoveStopped(id.into())).await
    }

    /// Force teardown of a managed task, including a still-running process.
    pub async fn remove(&self, id: &str) -> Result<(), String> {
        call_at(&self.socket, Request::Remove(id.into())).await
    }

    /// Read up to the most recent 64 KiB of stdout or stderr, optionally
    /// following later writes. Drop a follower when the application is done.
    pub async fn log_stream(
        &self,
        id: &str,
        stderr: bool,
        follow: bool,
    ) -> Result<DuplexStream, String> {
        let path = log_path_at(&self.data, id, stderr)?;
        logs::stream(&path, follow).await.map_err(error)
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
            assert!(
                client
                    .log_stream("../invalid", false, false)
                    .await
                    .unwrap_err()
                    .contains("Invalid task ID")
            );
            client.remove_stopped(&id).await.unwrap();
        };
        tokio::join!(serve, use_client);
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
    async fn incompatible_handshake_and_lost_launch_reply_are_final() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        assert!(
            Instance::connect("relative.sock", dir.path())
                .await
                .is_err()
        );
        assert!(Instance::connect(&socket, "relative").await.is_err());
        let serve = async {
            answer(&listener, |_| info(protocol::VERSION + 1)).await;
            answer(&listener, |_| info(protocol::VERSION)).await;
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(matches!(
                protocol::receive(&mut stream).await.unwrap(),
                Request::Launch {
                    auto_remove: true,
                    ..
                }
            ));
            // Simulate a supervisor that accepted the launch but lost its reply.
        };
        let use_client = async {
            let connect = || Instance::connect(&socket, dir.path());
            assert!(
                connect()
                    .await
                    .unwrap_err()
                    .contains("Incompatible runtime")
            );
            let client = connect().await.unwrap();
            let err = client
                .launch(Service::new("image", Some("one")), true)
                .await
                .unwrap_err();
            assert!(err.contains("Outcome unknown"));
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, use_client);
        })
        .await
        .unwrap();
    }
}
