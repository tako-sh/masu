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
}

impl Supervisor {
    fn handle(&mut self, home: &Path, message: Value) -> Value {
        if message == "RuntimeInfo" {
            return json!({"backend":"roka-run","version":"0.1.1","protocol":3});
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
            "Run" => {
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
                        "health":health,"labels":spec.labels,"ports":spec.network.ports
                    }),
                );
                write_log(
                    home,
                    &id,
                    "stdout.log",
                    1024,
                    format!("first\n{service} ready\n").as_bytes(),
                );
                write_log(home, &id, "stderr.log", 1024, b"");
                json!(id)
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
            "Watch" => {
                let task = &self.tasks[v.as_str().unwrap()];
                self.events
                    .push(format!("watch {}", task["name"].as_str().unwrap()));
                let health = if task["health"] == "" {
                    json!("unconfigured")
                } else {
                    task["health"].clone()
                };
                json!({"kind":"snapshot","status":{"id":v,"state":task["state"],"health":health,"exit_code":null,"started_at":10,"restart_count":0}})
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

    async fn run(&mut self, home: &Path, socket: &UnixListener, args: &[&str]) -> String {
        let mut cmd = cli(home);
        cmd.current_dir(home)
            .env_remove("COMPOSE_FILE")
            .env_remove("COMPOSE_PROJECT_NAME")
            .args(["compose", "-p", "test"])
            .args(args);
        let output=timeout(Duration::from_secs(20),async {
            let child=cmd.output();
            tokio::pin!(child);
            loop {
                tokio::select! {
                    output = &mut child => break output.unwrap(),
                    (mut stream,msg) = request(socket) => {
                        let result=if let Some(image)=msg["Image"].as_str() && !self.tags.contains_key(image) {
                            json!({"Err":"image not found"})
                        } else {json!({"Ok":self.handle(home,msg)})};
                        reply(&mut stream,result).await;
                    }
                }
            }
        }).await.unwrap();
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
