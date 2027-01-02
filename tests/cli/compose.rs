use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[tokio::test]
async fn config_discovers_parent_dotenv_and_override_without_a_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("child")).unwrap();
    fs::write(root.join(".env"), "TAG=from-file\n").unwrap();
    fs::write(
        root.join("docker-compose.yml"),
        r#"
services:
  web:
    image: "example:${TAG}"
    environment: ["VERSION=${TAG}"]
    x-platform:
      routes: [example.test]
    ports: ['8000:80']
  debug: {image: debug, profiles: [debug]}
"#,
    )
    .unwrap();
    fs::write(
        root.join("docker-compose.override.yml"),
        "services: {web: {ports: !reset []}}",
    )
    .unwrap();
    let output = cli(root)
        .env_clear()
        .current_dir(root.join("child"))
        .args(["compose", "-p", "sample", "config", "--format", "json"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["name"], "sample");
    let services = &value["services"];
    assert!(services.get("debug").is_none());
    assert_eq!(services["web"]["image"], "example:from-file");
    assert_eq!(services["web"]["x-platform"]["routes"][0], "example.test");
    assert_eq!(services["web"]["ports"], json!([]));
    let output = cli(root)
        .env_clear()
        .env("TAG", "shell")
        .current_dir(root)
        .args([
            "compose",
            "--profile",
            "debug",
            "config",
            "--format",
            "json",
        ])
        .output()
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["services"]["debug"]["image"], "debug");
    assert_eq!(value["services"]["web"]["environment"]["VERSION"], "shell");
}

#[derive(Clone, Copy, Debug)]
enum ReplicaChange {
    Exit,
    Unhealthy,
    Restart,
    Replace,
    Remove,
    Disconnect,
    HealthEvent,
}

// Exercise the native builder and CLI against a temporary supervisor protocol
// endpoint. Use the real spec parser to check each launch request.
#[derive(Default)]
struct Supervisor {
    tasks: BTreeMap<String, Value>,
    networks: BTreeMap<String, roka_oci::network::NetworkSpec>,
    tags: BTreeMap<String, String>,
    volumes: BTreeSet<String>,
    events: Vec<String>,
    unhealthy: bool,
    fail_watch: bool,
    restart_on_watch: bool,
    fail_job: bool,
    complete_job: bool,
    change: Option<ReplicaChange>,
}

impl Supervisor {
    fn handle(&mut self, home: &Path, message: Value) -> Value {
        if message == "RuntimeInfo" {
            return json!({"backend":"roka-run","version":"0.3.0","protocol":4});
        }
        if message == "Volumes" {
            return json!(self.volumes);
        }
        let (kind, v) = message.as_object().unwrap().iter().next().unwrap();
        match kind.as_str() {
            "Image" => {
                json!({"Id":self.tags[v.as_str().unwrap()].strip_prefix("sha256:").unwrap()})
            }
            "ReuseImage" => {
                assert!(v[0].as_str().unwrap().starts_with("sha256:"));
                json!(self.tags.values().any(|id| v[0] == *id))
            }
            "ImportLayout" => {
                let layout = Path::new(v[0].as_str().unwrap());
                assert!(layout.join("index.json").is_file());
                v[2].clone()
            }
            "Pull" => {
                assert_eq!(v[0], "docker.io/library/redis:7");
                json!(format!("sha256:{}", "f".repeat(64)))
            }
            "Tag" => {
                self.tags
                    .insert(v[1].as_str().unwrap().into(), v[0].as_str().unwrap().into());
                Value::Null
            }
            "Launch" => {
                assert_eq!(v["protocol"], 4);
                assert_eq!(v["auto_remove"], false);
                let v = &v["service"];
                let req: roka_oci::service::Service = serde_json::from_value(v.clone()).unwrap();
                let spec = roka_oci::spec::Spec::try_from(req).unwrap();
                let service = &spec.labels["com.docker.compose.service"];
                assert!(spec.image.starts_with("sha256:"));
                assert!(!v.to_string().contains("private-extension"));
                self.networks.insert(service.clone(), spec.network.clone());
                self.events.push(format!("run {service}"));
                let id = format!("{:064x}", self.events.len());
                for mount in &spec.mounts {
                    if mount.kind == "volume" {
                        self.volumes.insert(mount.source.clone());
                    }
                }
                let health = if service == "db" {
                    if self.unhealthy {
                        "unhealthy"
                    } else {
                        "healthy"
                    }
                } else {
                    ""
                };
                self.tasks.insert(
                    id.clone(),
                    json!({
                        "id":id,"name":spec.name,"state":"running","exit_code":0,
                        "health":health,"labels":spec.labels,"ports":spec.network.ports,
                        "started_at":10,"restart_count":0
                    }),
                );
                if self.complete_job && v["job"] == true {
                    self.tasks.get_mut(&id).unwrap()["state"] = json!("exited");
                }
                if self.fail_job && v["job"] == true {
                    let task = self.tasks.get_mut(&id).unwrap();
                    task["state"] = json!("exited");
                    task["exit_code"] = json!(23);
                }
                write_log(
                    home,
                    &id,
                    "stdout.log",
                    1024,
                    format!("first\n{service} ready\n").as_bytes(),
                );
                write_log(home, &id, "stderr.log", 1024, b"");
                json!({"Started":id})
            }
            "List" => {
                assert_eq!(v[0], "sh.roka.compose=true");
                let name = v[1]
                    .as_str()
                    .unwrap()
                    .strip_prefix("com.docker.compose.project=")
                    .unwrap();
                json!(
                    self.tasks
                        .values()
                        .filter(|v| v["labels"]["com.docker.compose.project"] == name)
                        .collect::<Vec<_>>()
                )
            }
            "Health" => {
                let task = &self.tasks[v.as_str().unwrap()];
                self.events.push("monitor".into());
                json!({"id":v,"state":task["state"],"health":task["health"],"started_at":10,"restart_count":0})
            }
            "Watch" => {
                let task = &self.tasks[v.as_str().unwrap()];
                self.events
                    .push(format!("watch {}", task["name"].as_str().unwrap()));
                let health = if task["health"] == "" {
                    json!("unconfigured")
                } else {
                    task["health"].clone()
                };
                let exit_code = (task["state"] == "exited").then_some(&task["exit_code"]);
                json!({"kind":"snapshot","status":{"id":v,"state":task["state"],"health":health,"exit_code":exit_code,"started_at":10,"restart_count":0}})
            }
            "Inspect" => {
                let task = &self.tasks[v.as_str().unwrap()];
                self.events
                    .push(format!("inspect {}", task["name"].as_str().unwrap()));
                task.clone()
            }
            "Stop" | "Start" => {
                let id = if kind == "Stop" {
                    v[0].as_str()
                } else {
                    v.as_str()
                }
                .unwrap();
                let task = self.tasks.get_mut(id).unwrap();
                self.events
                    .push(format!("{kind} {}", task["name"].as_str().unwrap()));
                task["state"] = if kind == "Stop" {
                    json!("exited")
                } else {
                    json!("running")
                };
                Value::Null
            }
            "Remove" => {
                let task = self.tasks.remove(v.as_str().unwrap()).unwrap();
                self.events
                    .push(format!("discard {}", task["name"].as_str().unwrap()));
                Value::Null
            }
            "RemoveStopped" => {
                let task = self.tasks.remove(v.as_str().unwrap()).unwrap();
                assert_eq!(task["state"], "exited");
                self.events
                    .push(format!("remove {}", task["name"].as_str().unwrap()));
                Value::Null
            }
            "RemoveVolume" => {
                assert!(self.volumes.remove(v.as_str().unwrap()));
                Value::Null
            }
            _ => panic!("unexpected Compose request {kind}"),
        }
    }

    async fn output(
        &mut self,
        home: &Path,
        socket: &UnixListener,
        args: &[&str],
    ) -> std::process::Output {
        let mut watches: Vec<(String, UnixStream)> = vec![];
        let mut cmd = cli(home);
        cmd.current_dir(home)
            .env_remove("COMPOSE_FILE")
            .env_remove("COMPOSE_PROJECT_NAME")
            .args(["compose", "-p", "test"])
            .args(args);
        timeout(Duration::from_secs(20), async {
            let child = cmd.output();
            tokio::pin!(child);
            loop {
                let (mut stream, msg) = tokio::select! {
                    output = &mut child => break output.unwrap(),
                    request = request(socket) => request,
                };
                let watch = msg["Watch"].as_str().map(str::to_owned);
                let mut result = if watch.is_some() && self.fail_watch {
                    json!({"Err":"supervisor watch failed"})
                } else if let Some(image) = msg["Image"].as_str()
                    && !self.tags.contains_key(image)
                {
                    json!({"Err":"image not found"})
                } else {
                    json!({"Ok":self.handle(home,msg)})
                };
                if watch.is_some() && self.restart_on_watch {
                    result["Ok"]["status"]["health"] = json!("starting");
                    reply(&mut stream, result.clone()).await;
                    result["Ok"]["kind"] = json!("started");
                    result["Ok"]["status"]["restart_count"] = json!(1);
                    result["Ok"]["status"]["health"] = json!("unhealthy");
                }
                if watch.is_some()
                    && watches.len() == 1
                    && let Some(change) = self.change.take()
                {
                    let (id, mut first) = watches.pop().unwrap();
                    // Change the earlier replica after its ready snapshot. The
                    // inventory cases deliberately delay notification until
                    // after handoff. Stream cases leave the second task pending.
                    let task = self.tasks.get_mut(&id).unwrap();
                    match change {
                        ReplicaChange::Exit => {
                            task["state"] = json!("exited");
                            task["exit_code"] = json!(42);
                        }
                        ReplicaChange::Unhealthy => task["health"] = json!("unhealthy"),
                        ReplicaChange::Restart => task["restart_count"] = json!(1),
                        ReplicaChange::Replace => task["id"] = json!("f".repeat(64)),
                        ReplicaChange::Remove => {
                            self.tasks.remove(&id);
                        }
                        ReplicaChange::Disconnect | ReplicaChange::HealthEvent => {
                            result["Ok"]["status"]["health"] = json!("starting");
                            reply(&mut stream, result).await;
                            watches.push((watch.unwrap(), stream));
                            if matches!(change, ReplicaChange::HealthEvent) {
                                let mut status =
                                    self.handle(home, json!({"Watch":id}))["status"].clone();
                                status["health"] = json!("unhealthy");
                                reply(
                                    &mut first,
                                    json!({"Ok":{"kind":"health_changed","status":status}}),
                                )
                                .await;
                                watches.push((id, first));
                            }
                            continue;
                        }
                    }
                    watches.push((id, first));
                }
                // A failed readiness check cancels the other subscriptions.
                // The client can close a concurrent watch before its snapshot.
                if let Err(error) = try_reply(&mut stream, result).await {
                    use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
                    if watch.is_some()
                        && !watches.is_empty()
                        && matches!(error.kind(), BrokenPipe | ConnectionReset)
                    {
                        continue;
                    }
                    panic!("unexpected supervisor reply failure: {error}");
                }
                if let Some(id) = watch {
                    watches.push((id, stream));
                }
            }
        })
        .await
        .unwrap()
    }

    async fn run(&mut self, home: &Path, socket: &UnixListener, args: &[&str]) -> String {
        let output = self.output(home, socket, args).await;
        if self.unhealthy {
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("db: task is unhealthy"),
                "{output:?}"
            );
        } else {
            assert!(output.status.success(), "{args:?}: {output:?}");
        }
        String::from_utf8(output.stdout).unwrap()
    }
}

const STACK: &str = r#"
services:
  api:
    build: ./app
    x-routing: private-extension
    ports: ["8080:80"]
    depends_on:
      db: {condition: service_healthy}
  db:
    image: redis:7
    healthcheck: {test: [CMD, redis-cli, ping]}
    volumes: [data:/data]
volumes: {data: {}}
"#;

#[tokio::test]
async fn native_build_health_order_reuse_and_project_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("roka-oci")).unwrap();
    fs::create_dir(home.join("app")).unwrap();
    fs::write(
        home.join("app/Dockerfile"),
        "FROM scratch\nCOPY message /message\nCMD [\"/message\"]\n",
    )
    .unwrap();
    fs::write(home.join("app/message"), "hello").unwrap();
    fs::write(home.join("compose.yaml"), STACK).unwrap();
    let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
    let mut engine = Supervisor::default();
    let up = &["up", "-d", "--build", "--wait"];
    engine.run(home, &socket, up).await;
    assert_eq!(
        &engine.events[..3],
        ["run db", "watch test-db-1", "run api"]
    );
    let original = engine.tasks.clone();
    assert_eq!(engine.volumes.len(), 1);
    let data = engine.volumes.clone();
    engine.run(home, &socket, &["up", "-d"]).await;
    assert_eq!(engine.tasks, original);
    let output = engine.run(home, &socket, &["ps", "--format", "json"]).await;
    assert_eq!(output.lines().count(), 2);
    assert_eq!(
        engine.run(home, &socket, &["port", "api", "80"]).await,
        "127.0.0.1:8080\n"
    );
    assert_eq!(
        engine
            .run(home, &socket, &["logs", "--tail", "1", "api"])
            .await,
        "api-1 | api ready\n"
    );
    engine.run(home, &socket, &["stop", "api"]).await;
    engine.run(home, &socket, &["start", "api"]).await;
    assert_eq!(engine.tasks, original);
    fs::write(home.join("app/message"), "updated").unwrap();
    engine.run(home, &socket, up).await;
    assert_eq!(engine.tasks.len(), 2);
    assert_eq!(engine.events.iter().filter(|s| *s == "run db").count(), 1);
    assert_eq!(engine.events.iter().filter(|s| *s == "run api").count(), 2);
    engine.run(home, &socket, &["down"]).await;
    assert!(engine.tasks.is_empty());
    assert_eq!(engine.volumes, data);
    engine.unhealthy = true;
    engine.run(home, &socket, &["up", "-d"]).await;
    assert_eq!(engine.tasks.len(), 1);
    engine.unhealthy = false;
    engine.volumes.insert("local_other".into());
    engine.run(home, &socket, &["down", "-v"]).await;
    assert!(engine.tasks.is_empty());
    assert_eq!(engine.volumes, BTreeSet::from(["local_other".into()]));
}

#[tokio::test]
async fn scale_and_orphan_removal_respect_service_and_profile_selection() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("roka-oci")).unwrap();
    let file = home.join("compose.yaml");
    fs::write(
        &file,
        r#"
services:
  worker: {image: 'redis:7', depends_on: [db]}
  db: {image: 'redis:7'}
  debug: {image: 'redis:7', profiles: [debug]}
"#,
    )
    .unwrap();
    let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
    let mut engine = Supervisor::default();
    engine
        .run(
            home,
            &socket,
            &["up", "-d", "--scale", "worker=2", "--no-deps", "worker"],
        )
        .await;
    assert_eq!(engine.events, ["run worker", "run worker"]);
    engine.run(home, &socket, &["up", "-d", "debug"]).await;
    engine
        .run(home, &socket, &["up", "-d", "--remove-orphans"])
        .await;
    assert_eq!(engine.tasks.len(), 3);
    assert!(
        engine
            .tasks
            .values()
            .any(|task| task["name"] == "test-debug-1")
    );
    fs::write(&file, "services: {db: {image: 'redis:7'}}").unwrap();
    engine
        .run(home, &socket, &["up", "-d", "--remove-orphans"])
        .await;
    assert_eq!(engine.tasks.len(), 1);
    assert!(
        engine
            .tasks
            .values()
            .all(|task| task["name"] == "test-db-1")
    );
}

#[tokio::test]
async fn split_host_up_waits_only_for_local_dependencies_and_scopes_aliases() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("roka-oci")).unwrap();
    fs::write(
        home.join("compose.yaml"),
        r#"
services:
  api:
    image: redis:7
    hostname: original
    networks: {front: {}, back: {aliases: [previous]}}
    depends_on:
      db: {condition: service_healthy}
      migrate: {condition: service_completed_successfully}
  db:
    image: redis:7
    networks: [back]
    healthcheck: {test: [CMD, redis-cli, ping]}
  migrate:
    image: remote-only
    depends_on: [storage]
  storage:
    image: remote-only
    secrets: [private]
secrets: {private: {file: unavailable-on-this-host}}
networks: {front: {}, back: {}}
"#,
    )
    .unwrap();
    let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
    let mut engine = Supervisor::default();
    engine
        .run(
            home,
            &socket,
            &[
                "up",
                "-d",
                "--no-deps",
                "--hostname",
                "api=web-1",
                "--network-alias",
                "api@back=web.internal",
                "--network-alias",
                "db=primary",
                "api",
                "db",
            ],
        )
        .await;
    assert_eq!(engine.events, ["run db", "watch test-db-1", "run api"]);
    let api = &engine.networks["api"];
    assert_eq!(api.hostname.as_deref(), Some("web-1"));
    assert_eq!(engine.networks["db"].networks[0].aliases, ["db", "primary"]);
    for net in &api.networks {
        if net.name.ends_with("_front") {
            assert_eq!(net.aliases, ["api"]);
        } else {
            assert_eq!(net.aliases, ["api", "previous", "web.internal"]);
        }
    }
}

#[tokio::test]
async fn malformed_or_ambiguous_names_fail_before_connecting_to_the_engine() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("compose.yaml"),
        "services: {api: {image: web, networks: [a, b]}}\nnetworks: {a: {}, b: {}}",
    )
    .unwrap();
    for (flag, value, expected) in [
        ("--hostname", "api=bad..name", "invalid container hostname"),
        ("--network-alias", "api=peer", "multiple networks"),
        (
            "--network-alias",
            "api@a=bad/alias",
            "invalid network alias",
        ),
        ("--network-alias", "unknown=peer", "not selected"),
    ] {
        let output = cli(temp.path())
            .current_dir(temp.path())
            .env_remove("COMPOSE_FILE")
            .args(["compose", "-p", "test", "up", "-d", flag, value])
            .output()
            .await
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{output:?}"
        );
    }
}

#[tokio::test]
async fn dotenv_selects_files_before_discovery_and_respects_precedence() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("project")).unwrap();
    fs::write(
        home.join(".env"),
        "COMPOSE_FILE=project/prod.yaml\nTAG=outer\n",
    )
    .unwrap();
    fs::write(
        home.join("project/.env"),
        "COMPOSE_FILE=missing.yaml\nTAG=inner\nDEFAULT=project\n",
    )
    .unwrap();
    fs::write(
        home.join("project/prod.yaml"),
        "services: {web: {image: 'prod:${TAG}', environment: [DEFAULT]}}",
    )
    .unwrap();
    fs::write(
        home.join("override.yaml"),
        "services: {web: {image: override}}",
    )
    .unwrap();
    fs::write(
        home.join("compose.yaml"),
        "services: {web: {image: default}}",
    )
    .unwrap();
    fs::write(home.join("shell.yaml"), "services: {web: {image: shell}}").unwrap();
    fs::write(home.join("cli.yaml"), "services: {web: {image: cli}}").unwrap();
    fs::write(
        home.join("files.env"),
        "COMPOSE_PATH_SEPARATOR=|\nCOMPOSE_FILE=project/prod.yaml|override.yaml\n",
    )
    .unwrap();
    for (args, shell_file, expected) in [
        (vec![], None, "prod:outer"),
        (vec![], Some("shell.yaml"), "shell"),
        (vec!["-f", "cli.yaml"], Some("shell.yaml"), "cli"),
        (vec!["--env-file", "files.env"], None, "override"),
    ] {
        let mut cmd = cli(home);
        cmd.current_dir(home).env_clear();
        if let Some(file) = shell_file {
            cmd.env("COMPOSE_FILE", file);
        }
        let out = cmd
            .args(["compose", "-p", "pick"])
            .args(args)
            .args(["config", "--format", "json"])
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let model: Value = serde_json::from_slice(&out.stdout).unwrap();
        let web = &model["services"]["web"];
        assert_eq!(web["image"], expected);
        if expected == "prod:outer" {
            assert_eq!(web["environment"]["DEFAULT"], "project");
        }
    }
}

#[tokio::test]
async fn missing_mounts_block_launch_but_never_inspection_or_shutdown() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("roka-oci")).unwrap();
    let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
    fs::write(
        home.join("compose.yaml"),
        "services: {web: {image: 'redis:7'}}",
    )
    .unwrap();
    let mut engine = Supervisor::default();
    engine.run(home, &socket, &["up", "-d"]).await;
    fs::write(
        home.join("compose.yaml"),
        r#"
services:
  web:
    image: redis:7
    secrets: [token]
    configs: [settings]
secrets: {token: {file: ./missing-token}}
configs: {settings: {file: ./missing-config}}
"#,
    )
    .unwrap();
    let config = engine
        .run(home, &socket, &["config", "--format", "json"])
        .await;
    assert!(config.contains("missing-token"));
    assert!(
        engine
            .run(home, &socket, &["ps"])
            .await
            .contains("test-web-1")
    );
    for path in ["missing-token", "missing-config"] {
        let out = engine.output(home, &socket, &["up", "-d"]).await;
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(path),
            "{out:?}"
        );
        if path == "missing-token" {
            fs::write(home.join(path), "synthetic").unwrap();
        }
    }
    engine.run(home, &socket, &["stop"]).await;
    assert_eq!(engine.tasks.values().next().unwrap()["state"], "exited");
    engine.run(home, &socket, &["down"]).await;
    assert!(engine.tasks.is_empty());
}

#[tokio::test]
async fn selected_startup_reads_env_files_only_for_local_services() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("roka-oci")).unwrap();
    let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
    fs::write(
        home.join("compose.yaml"),
        r#"
services:
  web: {image: 'redis:7', env_file: web.env, depends_on: [db]}
  db: {image: 'redis:7', env_file: remote.env}
"#,
    )
    .unwrap();
    let mut engine = Supervisor::default();
    let local = ["up", "-d", "--no-deps", "web"];
    let out = engine.output(home, &socket, &local).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("web.env"));
    fs::write(home.join("web.env"), "LOCAL=yes\n").unwrap();
    engine.run(home, &socket, &local).await;
    let out = engine.output(home, &socket, &["up", "-d", "web"]).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("remote.env"));
    assert_eq!(engine.events, ["run web"]);
    engine.run(home, &socket, &["down"]).await;
    assert!(engine.tasks.is_empty());
}

#[tokio::test]
async fn wait_checks_the_same_live_replicas_together_before_returning() {
    use ReplicaChange::*;
    for change in [
        Exit,
        Unhealthy,
        Restart,
        Replace,
        Remove,
        HealthEvent,
        Disconnect,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        fs::create_dir(home.join("roka-oci")).unwrap();
        let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
        fs::write(home.join("compose.yaml"),
            "services: {db: {image: 'redis:7', scale: 2, healthcheck: {test: [CMD, redis-cli, ping]}}}").unwrap();
        let mut engine = Supervisor {
            change: Some(change),
            ..Default::default()
        };
        let out = engine
            .output(home, &socket, &["up", "--wait", "--wait-timeout", "3"])
            .await;
        assert!(engine.change.is_none(), "missed {change:?}");
        assert!(!out.status.success(), "{change:?} was accepted");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("timed out"), "{change:?}: {stderr}");
        match change {
            HealthEvent => assert!(stderr.contains("unhealthy"), "{stderr}"),
            Disconnect => assert!(stderr.contains("db:"), "{stderr}"),
            Remove => assert!(stderr.contains("disappeared"), "{stderr}"),
            _ => assert!(stderr.contains("changed"), "{stderr}"),
        }
    }
}

#[tokio::test]
async fn unhealthy_replica_prevents_its_consumer_starting_even_without_wait() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("roka-oci")).unwrap();
    let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
    fs::write(
        home.join("compose.yaml"),
        r#"
services:
  db: {image: 'redis:7', scale: 2, healthcheck: {test: [CMD, redis-cli, ping]}}
  web: {image: 'redis:7', depends_on: {db: {condition: service_healthy}}}
"#,
    )
    .unwrap();
    let mut engine = Supervisor {
        change: Some(ReplicaChange::Unhealthy),
        ..Default::default()
    };
    let out = engine.output(home, &socket, &["up", "-d", "web"]).await;
    assert!(!out.status.success());
    assert!(engine.change.is_none());
    assert!(!engine.events.iter().any(|e| e == "run web"));
}

#[tokio::test]
async fn optional_dependency_failures_warn_but_watch_errors_and_required_failures_block() {
    for (kind, required, expected, warning) in [
        ("healthy", false, true, ""),
        ("unhealthy", false, true, "unhealthy"),
        ("unhealthy", true, false, ""),
        ("zero", false, true, "no replicas"),
        ("zero", true, false, ""),
        ("absent", false, true, "absent"),
        ("job", false, true, "code 23"),
        ("job", true, false, ""),
        ("disconnect", false, false, ""),
        ("restart", false, false, ""),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        fs::create_dir(home.join("roka-oci")).unwrap();
        let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
        let condition = if kind == "job" {
            "service_completed_successfully"
        } else {
            "service_healthy"
        };
        let db = match kind {
            "absent" => "",
            "zero" => "  db: {image: 'redis:7', scale: 0}",
            _ => "  db: {image: 'redis:7', healthcheck: {test: [CMD, check]}}",
        };
        let compose = format!(
            "services:
{db}
  web:
    image: redis:7
    depends_on:
      db: {{condition: {condition}, required: {required}}}
"
        );
        fs::write(home.join("compose.yaml"), compose).unwrap();
        let mut engine = Supervisor {
            unhealthy: kind == "unhealthy",
            fail_watch: kind == "disconnect",
            restart_on_watch: kind == "restart",
            fail_job: kind == "job",
            ..Default::default()
        };
        let result = engine.output(home, &socket, &["up", "-d", "web"]).await;
        let err = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.success(), expected, "{kind}: {err}");
        assert_eq!(
            engine.events.iter().any(|v| v == "run web"),
            expected,
            "{kind}: {err}"
        );
        assert_eq!(
            err.contains("optional dependency db"),
            !warning.is_empty(),
            "{kind}: {err}"
        );
        assert!(err.contains(warning), "{kind}: {err}");
        if kind == "healthy" {
            assert_eq!(engine.events, ["run db", "watch test-db-1", "run web"]);
        } else if kind == "disconnect" {
            assert!(err.contains("supervisor watch failed"), "{err}");
        } else if kind == "restart" {
            assert!(err.contains("task restarted"), "{err}");
        } else if kind == "unhealthy" && !required {
            // --wait independently requires every selected service to be ready.
            let all = engine.output(home, &socket, &["up", "--wait"]).await;
            assert!(!all.status.success());
            assert!(String::from_utf8_lossy(&all.stderr).contains("unhealthy"));
        }
    }
}

#[tokio::test]
async fn explicit_pull_wins_over_a_build_context_and_scale_zero_skips_preparation() {
    for args in [
        vec!["up", "-d"],
        vec!["up", "-d", "--no-build"],
        vec!["up", "-d", "--build", "--scale", "web=0"],
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        fs::create_dir(home.join("roka-oci")).unwrap();
        let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
        fs::write(
            home.join("compose.yaml"),
            "services: {web: {image: 'redis:7', build: ./missing, pull_policy: always}}",
        )
        .unwrap();
        let mut engine = Supervisor::default();
        engine.run(home, &socket, &args).await;
        let expected = usize::from(!args.contains(&"web=0"));
        assert_eq!(engine.tags.len(), expected);
        assert_eq!(engine.tasks.len(), expected);
    }
}

#[tokio::test]
async fn dockerfile_compose_and_supervisor_agree_on_duration_syntax_and_nanos() {
    use roka_compose::{ComposeFile, Options};
    use roka_oci::service::parse_duration;
    let temp = tempfile::tempdir().unwrap();
    let context = temp.path().join("ctx");
    fs::create_dir(&context).unwrap();
    for (value, nanos) in [
        ("1.5s", Some(1_500_000_000u64)),
        ("500µs", Some(500_000)),
        ("500us", Some(500_000)),
        ("2m1.25s", Some(121_250_000_000)),
        ("1ns", Some(1)),
        ("0", Some(0)),
        ("1.5", None),
        ("-1s", None),
        ("1sXYZ", None),
        ("9223372036854775808ns", None),
    ] {
        let file = ComposeFile::parse(format!(
            "services:
  web:
    image: web
    healthcheck: {{test: [CMD, check], interval: '{value}'}}"
        ))
        .unwrap();
        let plan = Options::new(&context).resolve(&[file]).unwrap().plan();
        fs::write(
            context.join("Dockerfile"),
            format!("FROM scratch\nHEALTHCHECK --interval={value} CMD [\"check\"]\n"),
        )
        .unwrap();
        let mut build = roka_builder::BuildOptions::new(&context);
        build.store = Some(temp.path().join("store"));
        let image = roka_builder::build(build).await;
        assert_eq!(
            parse_duration(value),
            nanos.map(Duration::from_nanos),
            "{value}"
        );
        if let Some(nanos) = nanos {
            let mut req = plan.unwrap().services.remove(0).request;
            req.name = Some("web".into());
            let spec = roka_oci::spec::Spec::try_from(req).unwrap();
            let actual = parse_duration(&spec.options["health-interval"]).unwrap();
            assert_eq!(actual, Duration::from_nanos(nanos), "{value}");
            assert_eq!(
                image.unwrap().config["config"]["Healthcheck"]["Interval"],
                nanos,
                "{value}"
            );
        } else {
            assert!(plan.is_err() && image.is_err(), "{value}");
        }
    }
}

#[tokio::test]
async fn unchanged_successful_jobs_are_reused_until_forced_or_failed() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("roka-oci")).unwrap();
    let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
    fs::write(
        home.join("compose.yaml"),
        r#"
services:
  init: {image: redis:7}
  api:
    image: redis:7
    depends_on: {init: {condition: service_completed_successfully}}
"#,
    )
    .unwrap();
    let mut engine = Supervisor {
        complete_job: true,
        ..Supervisor::default()
    };
    for _ in 0..2 {
        engine.run(home, &socket, &["up", "-d"]).await;
    }
    assert_eq!(engine.events.iter().filter(|e| *e == "run init").count(), 1);
    assert!(!engine.events.iter().any(|e| e.starts_with("Start ")));
    let job = engine
        .tasks
        .values_mut()
        .find(|t| t["name"] == "test-init-1")
        .unwrap();
    job["exit_code"] = json!(1);
    engine.run(home, &socket, &["up", "-d"]).await;
    engine
        .run(home, &socket, &["up", "-d", "--force-recreate"])
        .await;
    assert_eq!(engine.events.iter().filter(|e| *e == "run init").count(), 3);
}

#[tokio::test]
async fn monitored_update_orders_and_failed_candidate_rollback() {
    for order in ["start-first", "stop-first"] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        fs::create_dir(home.join("roka-oci")).unwrap();
        let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
        fs::write(home.join("compose.yaml"),format!("services: {{db: {{image: 'redis:7', deploy: {{update_config: {{order: {order}, monitor: 1ms}}}}}}}}")).unwrap();
        let mut engine = Supervisor::default();
        engine.run(home, &socket, &["up", "-d"]).await;
        let original = engine.tasks.keys().next().unwrap().clone();
        engine.unhealthy = true;
        let replace = ["up", "-d", "--force-recreate"];
        let out = engine.output(home, &socket, &replace).await;
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("unhealthy"),
            "{out:?}"
        );
        assert_eq!(engine.tasks.len(), 1);
        assert_eq!(engine.tasks[&original]["state"], "running");
        assert_eq!(
            engine.events.iter().any(|s| s.starts_with("Start ")),
            order == "stop-first"
        );
        engine.unhealthy = false;
        let offset = engine.events.len();
        engine.run(home, &socket, &replace).await;
        assert_eq!(engine.tasks.len(), 1);
        assert!(!engine.tasks.contains_key(&original));
        let pos = |prefix: &str| {
            engine.events[offset..]
                .iter()
                .position(|s| s.starts_with(prefix))
                .unwrap()
        };
        assert!(pos("monitor") < pos("remove "));
        assert_eq!(pos("monitor") < pos("Stop "), order == "start-first");
    }
}

#[tokio::test]
async fn preview_is_read_only_and_matches_up_for_selected_replicas() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    fs::create_dir(home.join("roka-oci")).unwrap();
    let socket = UnixListener::bind(home.join("roka-oci/control.sock")).unwrap();
    let mut engine = Supervisor::default();
    fs::write(
        home.join("compose.yaml"),
        "services: {api: {image: 'redis:7', environment: {TOKEN: hidden}}, db: {image: 'redis:7'}}",
    )
    .unwrap();
    let first = engine
        .run(home, &socket, &["plan", "--format", "json", "api"])
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&first).unwrap()[0]["action"],
        "create"
    );
    assert!(!first.contains("hidden"));
    assert!(engine.tasks.is_empty() && engine.tags.is_empty());
    engine.run(home, &socket, &["up", "-d"]).await;
    let original = engine.tasks.clone();
    let preview = engine
        .run(home, &socket, &["plan", "--no-deps", "api"])
        .await;
    assert!(
        preview.contains("keep") && !preview.contains("db"),
        "{preview}"
    );
    assert!(
        engine
            .run(home, &socket, &["plan", "--scale", "api=0"])
            .await
            .contains("remove")
    );
    assert!(
        engine
            .run(home, &socket, &["plan", "--force-recreate"])
            .await
            .contains("recreate")
    );
    assert_eq!(engine.tasks, original);
    engine.run(home, &socket, &["stop", "api"]).await;
    assert!(
        engine
            .run(home, &socket, &["plan", "api"])
            .await
            .contains("start")
    );
}
