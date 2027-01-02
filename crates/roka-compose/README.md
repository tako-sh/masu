# Compose with Roka

From a directory containing a Compose file, run:

```sh
roka compose config --quiet
roka compose up -d --build --wait
roka compose ps
roka compose logs -f
roka compose down
```

Roka builds the images and launches services with its own engine, natively on Linux or inside the Apple Silicon VM. `config` doesn't need either engine. Docker, OrbStack, and Roka each keep separate image stores and volumes, so switching engines means starting with fresh data.

## Try a stack

Save this as `compose.yaml`. The web service waits for Redis to pass its health check. Roka gives the web service a free loopback port.

```yaml
services:
  web:
    image: nginx:alpine
    ports: ["80"]
    depends_on:
      cache:
        condition: service_healthy
  cache:
    image: redis:7-alpine
    command: [redis-server, --appendonly, "yes"]
    volumes: [data:/data]
    healthcheck:
      test: [CMD, redis-cli, ping]
      interval: 2s
      timeout: 2s
      retries: 10
volumes:
  data:
```

```sh
roka compose up --wait
curl "http://$(roka compose port web 80)"
roka compose exec -T cache redis-cli INCR visits
roka compose down
roka compose up --wait
roka compose exec -T cache redis-cli GET visits
roka compose down
```

The second `GET visits` should return `1` on a fresh project. `down` leaves named volumes alone. **`down -v` permanently deletes the project's declared volumes.**

## Using existing files

Roka looks in the current directory and its parents for `compose.yaml`, `compose.yml`, `docker-compose.yaml`, or `docker-compose.yml`, plus an optional override file. Repeated `-f` flags win over `COMPOSE_FILE` in the shell, which wins over `COMPOSE_FILE` in the invocation's `.env` or explicit `--env-file` files. If that picks a different project directory, its `.env` supplies lower-priority defaults unless you passed `--env-file`. Use `-f -` to read from stdin.

```sh
roka compose -f compose.yaml -f compose.dev.yaml -p checkout1 up -d
roka compose --env-file staging.env --profile debug config --services
roka compose up --build --wait --wait-timeout 60 web
roka compose up -d --scale worker=3 worker
roka compose plan --format json --scale worker=3 worker
roka compose logs --tail 50 --since 10m --timestamps web
roka compose ps -a --format json
```

- Relative paths start from the first file's directory. Override that with `--project-directory`. Use a unique `-p` for separate checkouts; otherwise the project name comes from `COMPOSE_PROJECT_NAME`, top-level `name`, or the directory name.
- The CLI loads the project `.env` or explicit `--env-file` files, with shell variables taking precedence. Interpolation runs on values before merging. Use `$$` for a literal dollar sign. Service `env_file` entries are read in order, so later files can reference earlier ones. Service `environment` overrides `env_file`. Treat `config` output as sensitive: it can contain expanded values.
- `up` follows logs until exit or Ctrl+C. `-d` detaches. `--wait` implies detach and waits for running or healthy services plus successful completion of required jobs. Roka watches the whole group until it can confirm the same replicas are ready together. A lost watch, removal, or restart during that check fails the wait. Naming a service includes its dependencies unless you add `--no-deps`. Use `--profile` or `COMPOSE_PROFILES` for optional services.
- With `depends_on` and `required: false`, Roka warns and starts the consumer when a dependency is missing, scaled to zero, unhealthy, or exited with failure. Losing contact with the supervisor still fails startup. An explicit `--wait` checks every selected service independently.
- `build` builds local contexts. `pull` refreshes registry-only services. On Linux, `up` reuses available images by default. On macOS, it sends local builds through the VM's build cache. For a service with both `image` and `build`, `pull_policy: always` pulls even with `--no-build`. Use `--build` to override the policy and rebuild. Without an explicit pull, `--no-build` needs an existing local build. Both platforms skip image preparation for services scaled to zero.
- Repeating `up` keeps matching containers and replaces services that changed. `--force-recreate` replaces every selected container. `--remove-orphans` on `up` or `down` removes services deleted from the file. A failed startup can leave containers around for inspection; use `ps -a` and `logs` to see what happened.
- `stop`, `start`, and `restart` act on existing containers. `exec` runs a noninteractive command. Use `roka exec -it NAME sh` when you want a terminal.

## Preview and logs

`roka compose plan` and `Plan::preview(UpOptions)` compare selected replicas with the running supervisor and report create, keep, start, recreate, and remove decisions. A pending decision needs an image build or pull, but preview does neither. `up` checks again when it runs.

`roka logs` and `roka compose logs` accept `--since` as a duration or an RFC 3339 instant. `--timestamps` prints the UTC time Roka received the first bytes of each line. The bounded index holds the latest 32,768 write batches per stream. Older unindexed lines show `unknown` and get skipped by `--since`. In Rust, use `roka_oci::client::LogOptions` with `copy_logs` for the same behavior.

## Building and replacing services

`build.dockerfile_inline` supplies a Dockerfile directly. `build.additional_contexts` accepts local directories and `service:NAME` references. Roka builds those inputs in dependency order, even when you select only the consuming service. An image reference in this list doesn't add a runtime dependency.

```yaml
services:
  web:
    image: registry.example.com/shop/web:1
    build:
      context: .
      additional_contexts: {assets: ./public}
      platforms: [linux/amd64, linux/arm64]
      secrets: [{source: registry_token, target: token}]
      dockerfile_inline: |
        FROM alpine
        RUN --mount=type=secret,id=token,required test -s /run/secrets/token
        COPY --from=assets . /srv
    deploy:
      update_config: {order: start-first, monitor: 5s}
secrets:
  registry_token: {environment: REGISTRY_TOKEN}
```

`roka compose build` tags the local service platform. `roka compose build --push` builds the listed platforms and publishes an image or index for services with explicit image names. Foreign-platform `RUN` steps need a compatible builder or emulation. File and environment secrets are mounted only for the requested build step. Keep secret files out of copy contexts, and don't log their contents.

A `service_completed_successfully` dependency keeps its successful exit result on the next `up`. A failed job, changed request, changed image, or `--force-recreate` makes it run again. Removing the container clears that history too.

`deploy.update_config` replaces local replicas one at a time. The default is `stop-first` with a five-second monitor when the section is present. `start-first` keeps the old replica running during readiness checks and needs dynamic or unpublished host ports. Both modes require generated names. If a check fails, Roka removes the candidate and restarts any predecessor it stopped. An ambiguous launch result needs reconciliation. Give `--wait-timeout` enough room for every replica. Both generations can show up in service DNS during the overlap, so use an external traffic switch when readiness has to gate traffic.

## Browser URLs

Published web containers get automatic local routes at `http://<container>.localhost:8088` while you use Roka's CLI or Docker adapter. Run `roka portless` once to install trusted `.test` HTTPS, or `roka portless --uninstall` to remove it. For LAN sharing, `roka compose up --mdns` in attached mode exposes the project's published HTTP services over mDNS at `https://<name>.local:8443`. Single-replica services use the service name (for example `web.local`); scaled or custom-named containers use their container names. Roka checks common published web ports and sends an HTTP HEAD request to other candidates. Use the `dev.roka.port` label to choose a container port, or `off` to skip automatic discovery. Set `dev.roka.domain` to comma-separated names such as `store,api.shop` without a suffix. Those labels work with `roka run --label` too.

Rust callers can pass task summaries to `roka_oci::domains::Discovery::routes`. A non-empty selection limits results to those container names.

## Container names and DNS

On the same machine, services on a shared Compose network can reach each other by service name and container port, like `cache:6379`. Roka creates a private default network for each project, so this traffic never needs a host port.

Use Compose `hostname` for the name a process sees inside its container. Use `networks.<network>.aliases` for extra DNS names peers on that network can use.

```yaml
services:
  cache:
    image: redis:7-alpine
    hostname: cache-1
    networks:
      default:
        aliases: [sessions]
```

Roka accepts the same settings from the command line. Compose overrides apply to this `up` invocation. If a service joins more than one network, name the network key, for example `--network-alias cache@backend=sessions`.

```sh
roka compose up -d --hostname cache=cache-1 --network-alias cache=sessions cache
roka run -d --name cache --hostname cache-1 --network apps --network-alias sessions redis:7-alpine
```

These names stay inside container networks. They do not register a host domain or route traffic between machines.

## Compatibility

Roka covers a subset of the Compose specification: local Dockerfile contexts, build args and targets, image references, environment files, short and long port and mount forms, service DNS and aliases, bridge networks, named volumes, tmpfs, secrets and configs, health checks, dependency conditions, replica counts, restart policies, and common resource limits. YAML anchors, mapping merges, command replacement, mount replacement by target, `!override`, and list resets are supported.

Compose health checks, Dockerfile `HEALTHCHECK`, and the supervisor all accept the same nonnegative duration syntax, including `1.5s`, `500µs`, and `2m1.25s`.

Published ports bind IPv4 loopback. Linux handles TCP and UDP, including using the same host port number on both. For UDP, write `ports: ["5353:53/udp"]`, or `ports: ["53/udp"]` to get a dynamic host port. Find it with `roka compose port --protocol udp dns 53`. The macOS VM forwards TCP only.

Linux bind mounts need existing directories and [runtime grants](https://github.com/tako-sh/roka/blob/master/systemd/README.md#host-access-for-embedded-services). The Mac VM shares local build contexts read-only and supports named volumes. On macOS, existing host directories can be mounted read-only or read-write through VirtioFS and stay shared until the VM stops. The VM runs ARM64 images natively and emulates x86-64 Linux programs with `platform: linux/amd64`.

Unsupported settings include privileged containers, host networking, external resources, anonymous volumes, remote build contexts, `include`, `extends`, Swarm placement and cluster rollout policies, and interactive service settings. Unknown runtime fields fail validation. Extension fields stay available to callers but don't affect the engine.

## Rust API

### Read metadata in your application

Turn off default features when you only need an in-process parser, with no engine, builder, daemon, or CLI dependency. For example, from a sibling checkout:

```toml
[dependencies]
roka-compose = { version = "0.3", default-features = false }
serde = { version = "1", features = ["derive"] }
```

`ComposeFile` keeps the original text and a parsed view with YAML anchors expanded. Reading metadata doesn't resolve variables or touch referenced files, so each application can define its own schema.

```rust
use roka_compose::{ComposeFile, Result};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Routing {
    host: String,
}

fn routes() -> Result<()> {
    let file = ComposeFile::read("compose.yaml")?;
    let metadata = file.metadata();
    let routes = metadata.service_extensions::<Routing>("x-routing")?;
    for (service, route) in routes {
        println!("{service} -> {}", route.host);
    }
    let owner: Option<&str> = metadata.at("/x-owner")?;
    Ok(())
}
```

The map contains only services that declare the key. Use `service_extensions::<Option<Routing>>` if you want an explicit `x-routing: null` kept as a present entry with value `None`. Malformed entries report the failing field without printing its value.

Use `metadata.deserialize::<MyStack>()` for the whole document, or `metadata.service::<MyService>("web")` for one service. Serde's `#[serde(flatten)]` can collect extra fields into a map. `metadata.at::<T>(pointer)` reads any nested field by JSON Pointer. If you already have a parsed JSON model, start with `Metadata::new(&model)`.

### Inspect raw values and resolve a project

For one file with default settings, call `Project::load("compose.yaml")?`. Use `file.source()` for the original YAML, `file.value()` to borrow the parsed document, or `file.into_value()` to take ownership. `project.metadata()` exposes the same typed API after merging, interpolation, profile selection, and any edits. Resolution works with default features disabled too.

```rust
use roka_compose::{ComposeFile, Options, extensions};

let file = ComposeFile::read("compose.yaml")?;
let original = file.source();
let top_level = file.value();
if let Some(web) = file.service("web") {
    for (key, value) in extensions(web) {
        // The value is a serde_json::Value, including nested objects or null.
    }
}

let mut options = Options::new(".");
options.name = Some("preview".into());
options.environment.insert("TAG".into(), "dev".into());
let project = options.resolve(&[file])?;
let host: Option<&str> = project.metadata().at("/services/web/x-routing/host")?;
```

`Options::resolve` accepts multiple files and uses only the variables you give it. It reads referenced service environment files. When different machines provide different files, call `options.resolve_deferred(&files)?` with the engine enabled. That keeps `env_file` references until `plan` or `plan_for` and reads files only for selected services. Treat resolved values as sensitive.

### Assign services to machines

Say `web` needs `migrate` to exit successfully, and `migrate` needs `db` to be healthy. A scheduler can inspect both dependencies even on a machine assigned only `web`. The graph includes every active service, even ones with no dependencies, and carries no environment values, images, or mounted file contents.

```rust
use roka_compose::Selection;

let graph = project.dependency_graph()?;
let local = graph.select(&["web"], Selection::Exact)?;
for (consumer, target, edge) in graph.external_dependencies(local) {
    println!("{consumer} needs {target} to satisfy {:?}", edge.condition);
}
let migration_inputs = graph.dependencies("migrate").unwrap();
```

This also works without the engine. Use `DependencyGraph::from_model(&model)` when your application already has a JSON model; it reads the supplied services directly, before further interpolation or profile filtering.

With the engine enabled, `project.plan_for(&["web"], Selection::Exact)?` compiles just the assigned services and skips mounted secrets and configs for the others. `Selection::WithDependencies` brings in transitive dependencies. The scoped methods `plan_for`, `Plan::select`, and `operation_plan` reject empty assignments. Use `project.plan()?` to launch the whole project.

Both `plan_for` and `Plan::select` keep the original graph. Read each service's dependency conditions and flags from `plan.dependency_graph().dependencies("web")`. The caller handles `plan.external_dependencies()` before calling `up`. Roka enforces dependency order and readiness among selected services. On the CLI, the equivalent exact assignment is `roka compose up -d --no-deps web`.

For cross-machine connections, the embedding application supplies a reachable endpoint and route. A Linux controller with a running DNS and traffic relay can attach `roka_oci::service::Network::native(name, id)` to each selected service's `request.networks` alongside its project bridge. Roka forwards DNS through the gateway and keeps local aliases on the project bridge. The controller owns remote service discovery, access policy, and forwarding. A dependency declaration alone does not create a network route.

### Run a project

Enable the default `engine` feature for `project.plan()`. You can edit `project.model` before planning. Planning resolves mounted secret and config content and validates the supported runtime subset. Remember that the serializable plan contains sensitive values. Extension metadata is not included.

Linux applications can call the async methods directly with a Tokio runtime and a running Roka supervisor.

```rust
use roka_compose::{Plan, UpOptions};

async fn start(plan: &Plan) -> roka_compose::Result<()> {
    let tasks = plan.up(UpOptions { wait: true, ..Default::default() }).await?;
    for task in tasks {
        println!("{} {:?}", task.name, task.ports);
    }
    Ok(())
}
```

Use `plan.up_with_warnings(options, |warning| eprintln!("{warning}")).await?` to surface skipped optional dependencies.

For inspection, image operations, and existing containers, `project.full_operation_plan()?` validates the entire project without reading mounted secret or config contents. Use `project.operation_plan(&["web"])?` for one service. An operation plan rejects `up`. The CLI uses this for `config`, `ps`, `stop`, and `down`. It still needs the Compose files and project-level interpolation inputs.

Call `plan.down(DownOptions::default()).await?` to remove selected containers and keep volumes. Set `remove_volumes: true` only on a full plan. The optional timeout overrides the service stop grace period and rounds up to whole seconds.

Use `plan.service_mut("web")` to customize a selected request before launch. The plan also has `build`, `pull`, `ps`, `stop`, `start`, `restart`, and `down`. The CLI handles Mac VM transport. Parsing, resolution, and plan inspection work on both platforms.

## Building a controller in Rust

On Linux, `plan.build_for(name, platform)` builds one architecture without a supervisor. `plan.build_images(name)` returns every declared platform. `plan.prepare_images(mode)` resolves local image IDs without touching containers. On the destination, import the image and call `plan.service_mut(name).unwrap().pin_image(id)?` to avoid registry lookups and rebuilds.

For application-controlled rollouts, `plan.replica_request(name, number, id)` produces a pinned launch request. Give it a unique name, launch it through `roka_oci::client::Instance`, wait for readiness, switch traffic, and retire the old ID. Use the same instance for observation and mutations; your controller decides how to recover from a lost reply.

A controller can keep one `roka_oci::network::RouteTable` per network. Its gateway DNS handler calls `resolve` for private names and applies its upstream policy on a miss. For each accepted TCP connection, call `forward_tcp` or use `target` with an existing tunnel. `replace` atomically swaps names and destinations for new lookups and connections. The controller supplies the DNS server, listener sockets, and transport.

For offline volume migration, remove every container that references the volume, stopped ones included. Use `plan.volume_name("data")` with `roka_oci::client::backup_volume` and `restore_volume` on the two machines. The archive contains the volume's files, directories, and symbolic links under `_data`. Restoring needs a new volume name. For standalone volumes, use `roka volume backup data -o data.tar` and `roka volume restore copy -i data.tar`.