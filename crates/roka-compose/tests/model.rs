#![cfg(feature = "engine")]

use roka_compose::{ComposeFile, Condition, Options, Plan, Result, Selection, extensions};
use roka_oci::service::Mount;
use serde_json::json;

fn plan(s: &str) -> Result<Plan> {
    Options::new("/example")
        .resolve(&[ComposeFile::parse(s)?])?
        .plan()
}

#[test]
fn source_and_resolution_are_separate_from_execution() -> Result<()> {
    let source = r#"# Preserve this comment
x-meta: {enabled: true, items: [1, two, null]}
x-base: &base
  image: app
  x-host:
    routes: ["${HOST:-example.org}"]
services:
  web:
    <<: *base
    x-marker:
    build: {context: ., x-extra: [one, two]}
    ports: ['8080:80']
    environment: [USER, "ENV=${COMPOSE_PROJECT_NAME}"]
volumes:
  store:
    x-label: persistent
"#;
    let file = ComposeFile::parse(source)?;
    assert_eq!(file.source(), source);
    assert_eq!(
        file.service("web").unwrap()["x-host"]["routes"][0],
        "${HOST:-example.org}"
    );
    assert_eq!(extensions(file.value()).count(), 2);
    assert_eq!(extensions(file.service("web").unwrap()).count(), 2);
    let mut options = Options::new("/example");
    options.name = Some("my_project".into());
    options
        .environment
        .insert("HOST".into(), "local.test".into());
    let mut project = options.resolve(&[file])?;
    assert_eq!(project.model["x-meta"]["items"], json!([1, "two", null]));
    let web = project.service("web").unwrap();
    assert_eq!(web["x-host"]["routes"][0], "local.test");
    assert_eq!(web.get("x-marker"), Some(&json!(null)));
    assert_eq!(web["build"]["x-extra"][1], "two");
    assert_eq!(project.model["volumes"]["store"]["x-label"], "persistent");
    project.model["services"]["web"]["ports"][0]["published"] = json!("0");
    let plan = project.plan()?;
    let req = &plan.services[0].request;
    assert_eq!(req.ports[0].host, None);
    assert_eq!(req.env, vec![("ENV".into(), "my_project".into())]);
    assert!(!serde_json::to_string(&plan).unwrap().contains("local.test"));
    Ok(())
}

#[test]
fn file_inspection_needs_neither_local_files_nor_runtime_support() -> Result<()> {
    let file = ComposeFile::parse(
        "services: {app: {env_file: absent, image: '${IMAGE:?}', future_option: true, x-user: [42]}}",
    )?;
    assert_eq!(file.service("app").unwrap()["x-user"][0], 42);
    assert!(Options::new("/app").resolve(&[file]).is_err());
    let file = ComposeFile::parse("services: {app: {image: demo, future_option: true}}")?;
    let project = Options::new("/app").resolve(&[file])?;
    assert_eq!(project.service("app").unwrap()["future_option"], true);
    assert!(
        project
            .plan()
            .err()
            .unwrap()
            .to_string()
            .contains("future_option")
    );
    Ok(())
}

#[test]
fn overlay_replaces_commands_and_merges_environment_and_unique_mount_targets() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("app.env"),
        "FIRST=from-file\nESC='${X}'\nLITERAL=\"x\\ny\"\n",
    )
    .unwrap();
    let base = ComposeFile::parse(
        r#"
services:
  web:
    image: example
    command: ["old"]
    ports: ["8080:80"]
    environment: [FIRST=from-base, NAME=app]
    env_file: [app.env, {path: missing, required: false}]
    volumes: [store:/data, tmp:/tmp]
    x-owner: {a: 1}
volumes: {store: {}, tmp: {}}
"#,
    )?;
    let extra = ComposeFile::parse(
        r#"
services:
  web:
    command: echo 'hello world'
    environment: {FIRST: override}
    ports: !override ["127.0.0.1:9000:80"]
    volumes: ["store:/data:ro"]
    x-owner: {b: 2}
"#,
    )?;
    let p = Options::new(dir.path()).resolve(&[base, extra])?;
    let web = p.service("web").unwrap();
    assert_eq!(
        web["environment"],
        json!({"FIRST":"override","NAME":"app","ESC":"${X}","LITERAL":"x\ny"})
    );
    assert_eq!(web["x-owner"], json!({"a":1,"b":2}));
    let plan = p.plan()?;
    let req = &plan.services[0].request;
    assert_eq!(req.program.command, ["echo", "hello world"]);
    assert_eq!(req.ports.len(), 1);
    assert_eq!(req.ports[0].host, Some(9000));
    assert_eq!(req.mounts.len(), 2);
    assert!(matches!(
        req.mounts[0],
        Mount::Volume {
            read_only: true,
            ..
        }
    ));
    Ok(())
}

#[test]
fn health_gated_dependencies_networks_jobs_and_volume_ownership() -> Result<()> {
    let mut p = plan(
        r#"
name: my_project
services:
  api:
    image: my-api
    depends_on:
      db: {condition: service_healthy}
      migrate: {condition: service_completed_successfully}
    networks: [backend]
    deploy: {replicas: 2, resources: {limits: {cpus: 0.5, memory: 128m}}}
    ports: [8000]
  migrate:
    image: my-api
    command: migrate
    networks: [backend]
    depends_on: [db]
  db:
    image: database
    networks: {backend: {aliases: [primary]}}
    volumes: [state:/data]
    healthcheck:
      test: [CMD-SHELL, "check $$PORT"]
      interval: 100ms
  unrelated: {image: example}
  dev: {image: dev, profiles: [debug]}
volumes: {state: null}
networks: {backend: {internal: true}}
"#,
    )?;
    assert_eq!(p.services.len(), 4);
    p.select(&["api"], Selection::WithDependencies)?;
    assert_eq!(
        p.services
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["db", "migrate", "api"]
    );
    let db = &p.services[0].request;
    assert_eq!(db.networks[0].aliases, ["db", "primary"]);
    assert!(db.networks[0].internal);
    assert!(db.volume_project.as_ref().is_some_and(|v| !v.contains('_')));
    assert!(matches!(&db.mounts[0],Mount::Volume{source,..} if source==&p.volumes[0]));
    assert_eq!(
        db.health.command.as_ref().unwrap(),
        &["/bin/sh", "-c", "check $PORT"]
    );
    assert!(p.services[1].completion_required);
    assert_eq!(p.services[1].request.job, cfg!(target_os = "linux"));
    let api = &p.services[2];
    assert_eq!(
        p.dependency_graph().dependencies("api").unwrap()["db"].condition,
        Condition::Healthy
    );
    assert_eq!(api.replicas, 2);
    assert_eq!(api.request.limits.cpus.as_deref(), Some("0.5"));
    assert_eq!(api.request.ports[0].host, None);
    assert_eq!(api.request.networks[0].name, db.networks[0].name);
    #[cfg(target_os = "linux")]
    for service in p.services {
        let mut request = service.request;
        request.name = Some(service.name);
        roka_oci::spec::Spec::try_from(request)?;
    }
    Ok(())
}

#[test]
fn secrets_are_resolved_only_when_planning() -> Result<()> {
    let mut options = Options::new("/test");
    options
        .environment
        .insert("PASSWORD".into(), "secret-value".into());
    let project = options.resolve(&[ComposeFile::parse(
        r#"
services:
  app:
    image: example
    secrets: [db]
    configs: [{source: settings, target: /etc/app.conf, mode: "0440"}]
secrets: {db: {environment: PASSWORD}}
configs: {settings: {content: value}}
"#,
    )?])?;
    assert!(!project.yaml()?.contains("secret-value"));
    let p = project.plan()?;
    let request = &p.services[0].request;
    assert_eq!(request.secrets[0].target, "/run/secrets/db");
    assert_eq!(request.secrets[0].value, "secret-value");
    assert_eq!(request.secrets[1].mode, 0o440);
    assert!(!format!("{request:?}").contains("secret-value"));
    Ok(())
}

#[test]
fn invalid_or_unsafe_definitions_fail_closed() {
    for attr in [
        "privileged: true",
        "network_mode: host",
        "labels: {com.docker.compose.project: another}",
        "ports: ['8123:53/sctp']",
        "ports: ['0.0.0.0:80:80']",
        "volumes: [missing:/data]",
        "depends_on: [missing]",
        "depends_on: [web]",
        "networks: [absent]",
        "healthcheck: {test: [BAD, check]}",
        "healthcheck: {interval: two}",
        "deploy: {replicas: 2}, ports: ['8080:80']",
        "build: {context: ., ssh: default}",
    ] {
        assert!(
            plan(&format!("services: {{web: {{image: example, {attr}}}}}")).is_err(),
            "accepted {attr}"
        );
    }
    assert!(
        plan("services: {db: {image: a, depends_on: [web]}, web: {image: b, depends_on: [db]}}")
            .is_err()
    );
    assert!(ComposeFile::parse("services: {}\nservices: {}").is_err());
}

#[test]
fn partial_plans_keep_remote_edges_and_jobs_without_remote_payloads() -> Result<()> {
    let mut project = Options::new("/test").resolve(&[ComposeFile::parse(
        r#"
services:
  api:
    image: web
    depends_on:
      migrate: {condition: service_completed_successfully}
      cache: {condition: service_healthy}
  cache: {image: redis}
  migrate:
    image: tool
    depends_on: {db: {condition: service_healthy}}
  db:
    image: database
    environment: {PASSWORD: private-db-value}
  unrelated: {image: private-image}
"#,
    )?])?;
    let graph = project.dependency_graph()?;
    let local = ["api", "cache"];
    let mut plan = project.plan()?;
    plan.select(&local, Selection::Exact)?;
    let wire = serde_json::to_string(&plan).unwrap();
    assert!(!wire.contains("private-db-value"));
    assert!(!wire.contains("private-image"));
    let plan: Plan = serde_json::from_str(&wire).unwrap();
    assert_eq!(plan.dependency_graph(), &graph);
    assert_eq!(plan.services.len(), 2);
    assert_eq!(
        plan.dependency_graph().dependencies("api").unwrap()["migrate"].condition,
        Condition::Completed
    );
    assert_eq!(
        plan.dependency_graph().dependencies("api").unwrap()["cache"].condition,
        Condition::Healthy
    );
    assert_eq!(
        plan.dependency_graph().dependencies("migrate").unwrap()["db"].condition,
        Condition::Healthy
    );
    let external = plan.external_dependencies().collect::<Vec<_>>();
    assert_eq!(external.len(), 1);
    assert_eq!(
        (external[0].0, external[0].1, external[0].2.condition),
        ("api", "migrate", Condition::Completed)
    );
    let job = project.plan_for(&["migrate"], Selection::Exact)?;
    assert!(job.services[0].completion_required);
    assert_eq!(job.dependency_graph(), &graph);
    let closure = project.plan_for(&["api"], Selection::WithDependencies)?;
    assert_eq!(closure.services.len(), 4);
    assert_eq!(closure.external_dependencies().count(), 0);

    project.model["secrets"] = json!({"password":{"environment":"NO_LOCAL_PASSWORD"}});
    project.model["services"]["db"]["secrets"] = json!([{"source":"password"}]);
    assert!(project.plan().is_err());
    let compiled = project.plan_for(&local, Selection::Exact)?;
    assert_eq!(compiled.dependency_graph(), &graph);
    assert_eq!(serde_json::to_string(&compiled).unwrap(), wire);
    Ok(())
}

#[test]
fn network_aliases_stay_on_one_bridge_and_preserve_service_names() -> Result<()> {
    let mut p = plan(
        r#"
services:
  api:
    image: web
    hostname: app-1.example
    networks:
      front: {}
      back: {aliases: [app]}
networks: {front: {}, back: {}}
"#,
    )?;
    assert!(p.add_network_alias("api", None, "public").is_err());
    assert!(
        p.add_network_alias("api", Some("missing"), "public")
            .is_err()
    );
    for _ in 0..2 {
        p.add_network_alias("api", Some("back"), "app.internal")?;
    }
    let request = &p.services[0].request;
    assert_eq!(request.hostname.as_deref(), Some("app-1.example"));
    for network in &request.networks {
        if network.name.ends_with("_back") {
            assert_eq!(network.aliases, ["api", "app", "app.internal"]);
        } else {
            assert_eq!(network.aliases, ["api"]);
        }
    }
    Ok(())
}

#[test]
fn deferred_env_keeps_the_graph_and_reads_only_selected_inputs() -> Result<()> {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("first.env"),
        "HOST_NAME=api.internal\nTAG=first\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("second.env"),
        "URL=http://$HOST_NAME:8080\nCOPY=$TAG\n",
    )
    .unwrap();
    let mut options = Options::new(root.path());
    options.environment.insert("TAG".into(), "shell".into());
    let project = options.resolve_deferred(&[ComposeFile::parse(
        r#"
services:
  web: {image: app, env_file: [first.env, second.env], depends_on: [db]}
  db: {image: postgres, env_file: unavailable.env}
"#,
    )?])?;
    let names = ["web"];
    let plan = project.plan_for(&names, Selection::Exact)?;
    assert_eq!(plan.dependency_graph().order(), ["db", "web"]);
    let vars = &plan.services[0].request.env;
    assert!(vars.contains(&("URL".into(), "http://api.internal:8080".into())));
    assert!(vars.contains(&("COPY".into(), "shell".into())));
    assert_eq!(plan.external_dependencies().count(), 1);
    assert!(
        project
            .plan_for(&names, Selection::WithDependencies)
            .is_err()
    );
    assert!(project.plan().is_err());
    assert!(
        project
            .full_operation_plan()?
            .services
            .iter()
            .all(|s| s.request.env.is_empty())
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_serialized_operation_plan_cannot_bypass_missing_launch_inputs() -> Result<()> {
    let project = Options::new("/example").resolve(&[ComposeFile::parse(
        "services: {web: {image: demo, secrets: [token]}}\nsecrets: {token: {environment: TOKEN}}",
    )?])?;
    assert!(project.plan().is_err());
    let wire = serde_json::to_vec(&project.full_operation_plan()?).unwrap();
    let plan: Plan = serde_json::from_slice(&wire).unwrap();
    assert!(plan.services[0].request.secrets.is_empty());
    let error = plan.up(Default::default()).await.unwrap_err();
    assert!(error.to_string().contains("operation plan"), "{error}");
    Ok(())
}

#[test]
fn port_override_replaces_the_same_binding_and_preserves_distinct_ports() -> Result<()> {
    let base = ComposeFile::parse("services: {web: {image: app, ports: ['8080:80', '9090:80']}}")?;
    let overlay = ComposeFile::parse(
        "services: {web: {ports: [{name: http, target: 80, published: '8080'}]}}",
    )?;
    let project = Options::new("/test").resolve(&[base, overlay])?;
    let ports = &project.service("web").unwrap()["ports"];
    assert_eq!(ports[0]["name"], "http");
    assert_eq!(ports[1]["published"], "9090");
    assert_eq!(project.plan()?.services[0].request.ports.len(), 2);
    Ok(())
}

#[test]
fn reset_command_and_entrypoint_restores_image_defaults() -> Result<()> {
    let base = ComposeFile::parse(
        "services: {web: {image: app, entrypoint: [sh], command: [sleep, '100']}}",
    )?;
    let overlay =
        ComposeFile::parse("services: {web: {entrypoint: !reset [], command: !reset []}}")?;
    let project = Options::new("/test").resolve(&[base, overlay])?;
    let web = project.service("web").unwrap();
    assert!(web["entrypoint"].is_null() && web["command"].is_null());
    let program = &project.plan()?.services[0].request.program;
    assert!(program.entrypoint.is_none() && program.command.is_empty());
    assert!(plan("services: {web: {image: app, command: []}}").is_err());
    Ok(())
}

#[test]
fn inactive_anonymous_volume_is_ignored_but_an_active_one_is_rejected() -> Result<()> {
    let files = [ComposeFile::parse(
        "services: {web: {image: web}, debug: {image: dev, profiles: [dev], volumes: ['/var/run']}}",
    )?];
    let mut options = Options::new("/test");
    assert_eq!(options.resolve(&files)?.plan()?.services.len(), 1);
    options.profiles.push("dev".into());
    let err = options.resolve(&files)?.plan().err().unwrap();
    assert!(err.to_string().contains("anonymous volumes"), "{err}");
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn partial_teardown_rejects_project_volume_deletion_before_contacting_the_engine()
-> Result<()> {
    let project = Options::new("/example").resolve(&[ComposeFile::parse(
        "services: {web: {image: web}, db: {image: pg, volumes: ['data:/db']}}\nvolumes: {data: {}}",
    )?])?;
    let web = ["web"];
    let mut selected = project.plan()?;
    selected.select(&web, Selection::Exact)?;
    for plan in [
        selected,
        project.plan_for(&web, Selection::Exact)?,
        project.operation_plan(&web)?,
    ] {
        let error = plan
            .down(roka_compose::DownOptions {
                remove_volumes: true,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("full Compose plan"), "{error}");
    }
    Ok(())
}

#[test]
fn empty_assignments_cannot_target_the_whole_project() -> Result<()> {
    let project = Options::new("/example").resolve(&[ComposeFile::parse(
        "services: {web: {image: demo}, db: {image: postgres}}",
    )?])?;
    let empty = Vec::<String>::new();
    for deps in [Selection::Exact, Selection::WithDependencies] {
        assert!(project.plan_for(&empty, deps).is_err());
        assert!(project.plan()?.select(&empty, deps).is_err());
    }
    assert!(project.operation_plan(&empty).is_err());
    assert_eq!(project.full_operation_plan()?.services.len(), 2);
    assert_eq!(project.operation_plan(&["web"])?.services.len(), 1);
    Ok(())
}

#[test]
fn optional_edges_have_one_source_after_round_trip_and_selection() -> Result<()> {
    let source = r#"
services:
  web:
    image: web
    depends_on:
      cache: {condition: service_healthy, required: false}
  cache: {image: cache, scale: 0}
"#;
    let full = plan(source)?;
    let wire = serde_json::to_value(&full).unwrap();
    assert!(wire["services"][1].get("dependencies").is_none());
    let mut selected: Plan = serde_json::from_value(wire).unwrap();
    selected.select(&["web"], Selection::Exact)?;
    let (_, name, edge) = selected.external_dependencies().next().unwrap();
    assert_eq!(name, "cache");
    assert!(!edge.required);
    assert_eq!(edge.condition, Condition::Healthy);
    assert!(plan(&source.replace("required: false", "required: true")).is_err());
    Ok(())
}

#[test]
fn image_preparation_respects_scale_build_flags_and_explicit_policies() -> Result<()> {
    use roka_compose::{BuildMode::*, ImageAction::*};
    let mut p = plan("services: {web: {image: web, build: .}}")?;
    let web = &mut p.services[0];
    assert_eq!(web.image_action(Missing), LocalOrBuild);
    assert_eq!(web.image_action(Never), LocalOnly);
    web.pull_policy = "always".into();
    assert_eq!(web.image_action(Missing), Pull);
    assert_eq!(web.image_action(Never), Pull);
    assert_eq!(web.image_action(Always), Build);
    web.replicas = 0;
    assert_eq!(web.image_action(Always), Skip);
    web.replicas = 1;
    web.pull_policy = "build".into();
    assert_eq!(web.image_action(Missing), Build);
    assert_eq!(web.image_action(Never), LocalOnly);
    web.build = None;
    web.pull_policy = "missing".into();
    assert_eq!(web.image_action(Always), LocalOrPull);
    web.pull_policy = "never".into();
    assert_eq!(web.image_action(Missing), LocalOnly);
    web.pull_policy = "always".into();
    web.request.image = format!("sha256:{}", "f".repeat(64));
    assert_eq!(web.image_action(Missing), LocalOnly);
    Ok(())
}

#[test]
fn load_and_customize_the_selected_service_by_name()
-> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("compose.yaml");
    std::fs::write(root.path().join("web.env"), "PORT=8080")?;
    std::fs::write(
        &path,
        "name: example
services:
  web: {image: web, env_file: web.env, depends_on: [db]}
  db: {image: postgres}
",
    )?;
    let project = roka_compose::Project::load(path)?;
    let assigned = vec![String::from("web")];
    let mut local = project.plan_for(&assigned, Selection::Exact)?;
    assert!(local.service("db").is_none());
    let web = local.service_mut("web").unwrap();
    web.request.set_hostname("frontend".into())?;
    assert_eq!(
        local.service("web").unwrap().request.hostname.as_deref(),
        Some("frontend")
    );
    assert_eq!(local.external_dependencies().next().unwrap().1, "db");
    let all = project.plan_for(&["web"], Selection::WithDependencies)?;
    assert!(all.service("db").is_some());
    assert!(
        all.service("web")
            .unwrap()
            .request
            .env
            .contains(&("PORT".into(), "8080".into()))
    );
    Ok(())
}

#[test]
fn selected_builds_keep_image_inputs_separate_from_runtime_dependencies() -> Result<()> {
    let mut options = Options::new("/example");
    options
        .environment
        .insert("TOKEN".into(), "private-value".into());
    let project = options.resolve(&[ComposeFile::parse(
        r#"
services:
  api:
    platform: linux/amd64
    depends_on: [db]
    build:
      dockerfile_inline: FROM toolchain
      additional_contexts: [toolchain=service:base, docs=./docs]
      secrets: [{source: key, target: token}, local]
      platforms: [linux/amd64, linux/arm64]
      labels: [org.example.tag=v1]
  base: {build: ./base}
  db: {image: postgres}
secrets:
  key: {environment: TOKEN}
  local: {file: ./key}
"#,
    )?])?;
    let plan = project.plan_for(&["api"], Selection::Exact)?;
    assert_eq!(plan.build_order(["api"])?, ["base", "api"]);
    assert!(plan.service("base").is_none());
    assert_eq!(plan.external_dependencies().next().unwrap().1, "db");
    let spec = plan.build_spec("api").unwrap();
    assert_eq!(spec.dockerfile_inline.as_deref(), Some("FROM toolchain"));
    assert_eq!(
        spec.additional_contexts["docs"],
        std::path::Path::new("/example/docs")
    );
    assert_eq!(spec.labels["org.example.tag"], "v1");
    assert_eq!(spec.secrets["token"].read()?, b"private-value");
    let encoded = serde_json::to_string(&plan).unwrap();
    assert!(!encoded.contains("private-value"));
    let decoded: Plan = serde_json::from_str(&encoded).unwrap();
    assert!(
        decoded.build_spec("api").unwrap().secrets["token"]
            .read()
            .is_err()
    );
    Ok(())
}

#[test]
fn invalid_build_inputs_and_impossible_replacements_are_rejected() {
    for spec in [
        "build: {dockerfile: Dockerfile, dockerfile_inline: FROM scratch}",
        "build: {additional_contexts: {base: 'service:app'}}",
        "build: {additional_contexts: {base: 'service:missing'}}",
        "build: {secrets: [undefined]}",
        "build: {platforms: [linux/amd64, linux/x86_64]}",
        "platform: linux/amd64, build: {platforms: [linux/arm64]}",
        "image: app, deploy: {update_config: {order: invalid}}",
        "image: app, deploy: {update_config: {monitor: forever}}",
        "image: app, ports: ['8000:80'], deploy: {update_config: {order: start-first}}",
    ] {
        assert!(
            plan(&format!("services: {{app: {{{spec}}}}}")).is_err(),
            "{spec}"
        );
    }
}

#[test]
fn pinned_images_staged_replicas_and_qualified_volume_names() -> Result<()> {
    use roka_compose::{BuildMode, ImageAction, UpdateOrder};
    let mut p = plan(
        "services: {app: {build: ., volumes: ['data:/data'], deploy: {update_config: {order: start-first, monitor: 1.5s}}}}\nvolumes: {data: {}}",
    )?;
    assert_eq!(p.volume_name("data"), Some(p.volumes[0].as_str()));
    assert!(p.volume_name("other").is_none());
    let app = p.service_mut("app").unwrap();
    let update = app.update_config.unwrap();
    assert_eq!(update.order, UpdateOrder::StartFirst);
    assert_eq!(update.monitor.as_millis(), 1500);
    assert!(app.pin_image("app:latest").is_err());
    let id = "1".repeat(64);
    app.pin_image(&id)?;
    assert_eq!(app.image_action(BuildMode::Always), ImageAction::LocalOnly);
    #[cfg(target_os = "linux")]
    {
        let request = p.replica_request("app", 1, &id)?;
        assert_eq!(request.image, format!("sha256:{id}"));
        assert_eq!(request.name.as_deref(), Some("example-app-1"));
        assert!(p.replica_request("app", 0, &id).is_err());
        assert!(p.replica_request("app", 1, "app:latest").is_err());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn builds_inline_multi_platform_images_with_service_and_directory_inputs() -> Result<()> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("docs")).unwrap();
    std::fs::write(root.join("docs/greeting"), "hello").unwrap();
    let project = Options::new(root).resolve(&[ComposeFile::parse(
        r#"
name: test
services:
  base:
    build:
      dockerfile_inline: |
        FROM scratch
        ENV BASE=ok
        COPY docs/greeting /greeting
  web:
    build:
      platforms: [linux/amd64, linux/arm64]
      additional_contexts: {parent: 'service:base', docs: ./docs}
      labels: {build: test}
      dockerfile_inline: |
        FROM parent
        COPY --from=docs greeting /docs
"#,
    )?])?;
    let p = project.plan_for(&["web"], Selection::Exact)?;
    let images = p.build_images("web").await?;
    assert_eq!(images.len(), 2);
    assert_ne!(images[0].config_id, images[1].config_id);
    for (i, image) in images.iter().enumerate() {
        assert!(
            image.config["config"]["Env"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "BASE=ok")
        );
        assert_eq!(image.config["config"]["Labels"]["build"], "test");
        let output = root.join(format!("result-{i}"));
        image.materialize_rootfs(&output).unwrap();
        assert_eq!(std::fs::read(output.join("docs")).unwrap(), b"hello");
        assert_eq!(std::fs::read(output.join("greeting")).unwrap(), b"hello");
    }
    Ok(())
}

#[test]
fn udp_ports_are_distinct_from_tcp_and_participate_in_replacement_checks() -> Result<()> {
    let p = plan(
        "services: {dns: {image: dns, ports: ['5353:53', '5353:53/udp', {target: 80, protocol: udp}]}}",
    )?;
    let req = &p.service("dns").unwrap().request;
    assert_eq!(req.ports.len(), 1);
    assert_eq!(req.udp_ports.len(), 2);
    assert_eq!(req.udp_ports[0].host, Some(5353));
    assert_eq!(req.udp_ports[0].target, 53);
    assert_eq!(req.udp_ports[1].host, None);
    assert!(plan("services: {a: {image: dns, ports: ['5353:53/udp']}, b: {image: x, ports: ['5353:35/udp']}}").is_err());
    assert!(plan("services: {a: {image: dns, ports: ['5353:53/udp'], deploy: {update_config: {order: start-first}}}}").is_err());
    assert!(plan("services: {a: {image: dns, ports: ['0.0.0.0:5353:53/udp']}}").is_err());
    Ok(())
}
