# Compose with Roka

From a directory containing a Compose file, run

```sh
roka compose config --quiet
roka compose up -d --build --wait
roka compose ps
roka compose logs -f
roka compose down
```

Roka builds images and launches services with its own engine on Linux and in the Apple Silicon VM. You can run `config` without starting either engine. Docker, OrbStack and Roka have separate image stores and volumes. Switching engines starts with independent data.

## Try a stack

Save this as `compose.yaml`. The web service waits until Redis answers a health check. Roka assigns a free loopback port to the web service.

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

The second command against Redis should return `1` on a fresh project. `down` keeps named volumes. **`down -v` permanently deletes the project's declared volumes.**

## Using existing files

Roka searches the current directory and its parents for `compose.yaml`, `compose.yml`, `docker-compose.yaml` or `docker-compose.yml` and an optional override file. Repeated `-f` flags take precedence over `COMPOSE_FILE` in the shell, then `COMPOSE_FILE` in the invocation's `.env` or explicit `--env-file` files. If this selects another project directory, its `.env` supplies lower-priority defaults unless `--env-file` was given. Use `-f -` to read stdin.

```sh
roka compose -f compose.yaml -f compose.dev.yaml -p checkout1 up -d
roka compose --env-file staging.env --profile debug config --services
roka compose up --build --wait --wait-timeout 60 web
roka compose up -d --scale worker=3 worker
roka compose plan --format json --scale worker=3 worker
roka compose logs --tail 50 --since 10m --timestamps web
roka compose ps -a --format json
```

- The first file's directory is the base for relative paths. Override it with `--project-directory`. Set a unique `-p` for separate checkouts. Otherwise the project name comes from `COMPOSE_PROJECT_NAME`, top-level `name` or the directory name.
- The CLI loads the project `.env` or explicit `--env-file` files. Shell variables take precedence. Interpolation applies to values before merging. Use `$$` for a literal dollar. Service `env_file` entries are read in order so later files can reference earlier entries. Service `environment` overrides `env_file`. Treat `config` output as sensitive because it can include expanded values.
- `up` follows logs until exit or Ctrl+C. `-d` detaches. `--wait` implies detach and waits for running or healthy services and successful completion of required jobs. Roka watches the whole group until it can confirm the same replicas are ready together. A lost watch, removal or restart during this check fails the wait. Naming a service includes its dependencies unless you use `--no-deps`. Use `--profile` or `COMPOSE_PROFILES` for optional services.
- With `depends_on` and `required: false`, Roka warns and starts the consumer if its dependency is missing, scaled to zero, unhealthy or exits unsuccessfully. Losing contact with the supervisor still fails startup. An explicit `--wait` independently checks every selected service.
- `build` builds local contexts. `pull` refreshes registry-only services. On Linux, `up` reuses available images by default. On macOS it submits local builds through the VM's build cache. For services with both `image` and `build`, `pull_policy: always` pulls even with `--no-build`. Use `--build` to override the policy and rebuild. Without an explicit pull, `--no-build` requires an existing local build. Both platforms skip image preparation during `up` for services scaled to zero.
- Repeating `up` preserves matching containers and replaces changed services. Use `--force-recreate` to replace all selected containers. `--remove-orphans` on `up` or `down` removes services deleted from the file. Failed startup can leave containers available for inspection. Use `ps -a` and `logs` to diagnose them.
- `stop`, `start` and `restart` operate on existing containers. `exec` runs a noninteractive command. Use `roka exec -it NAME sh` for a terminal.

## Preview and logs

`roka compose plan` and `Plan::preview(UpOptions)` compare selected replicas with the running supervisor. They report create, keep, start, recreate and remove decisions. A pending decision needs an image build or pull. Preview performs neither operation. `up` checks again when it runs.

`roka logs` and `roka compose logs` accept `--since` with a duration or an RFC 3339 instant. `--timestamps` prints the UTC time Roka received each line's first bytes. The bounded index keeps the latest 32,768 write batches per stream. Older unindexed lines show `unknown` and are omitted by `--since`. Use `roka_oci::client::LogOptions` with `copy_logs` for the same behavior in Rust.

## Building and replacing services

`build.dockerfile_inline` supplies a Dockerfile directly. `build.additional_contexts` accepts local directories and `service:NAME` references. Roka builds those inputs in dependency order even when you select just the consuming service. An image reference in this list does not add a runtime dependency.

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

`roka compose build` tags the local service platform. `roka compose build --push` builds the listed platforms and publishes an image or index for services with explicit image names. Foreign-platform `RUN` steps need a compatible builder or emulation. File and environment secrets are mounted only for the requested build step. Keep secret files out of copy contexts and avoid logging their contents.

For an unchanged `service_completed_successfully` dependency, a subsequent `up` reuses the successful exit. A failed job, changed request, changed image or `--force-recreate` runs the job again. Removing the container also removes that history.

`deploy.update_config` replaces local replicas one at a time. The default order is `stop-first` with a five-second monitor when the section is present. `start-first` keeps the old replica running during readiness checks and requires dynamic or unpublished host ports. Both modes require generated names. After a failed check Roka removes the candidate and restarts a predecessor it stopped. An ambiguous launch result requires reconciliation. Allow enough time for all replicas with `--wait-timeout`. Both generations can appear in service DNS during overlap. Use an external traffic switch when readiness must gate traffic.

## Browser URLs

Run `roka domain serve` to print local URLs for published web services. Roka recognizes common published web ports and tries HTTP HEAD on other candidates. Use the `dev.roka.port` label for a specific container port or `off` to skip automatic discovery. Set `dev.roka.domain` to comma-separated names such as `store,api.shop` without a suffix. These labels also work with `roka run --label`. For explicit selection, only the selected container names appear.

Rust callers can use `roka_oci::domains::Discovery::routes` with task summaries. For LAN sharing, [Minato](https://docs.rs/minato) exposes the CA download link through `Gateway::certificate()`. When it returns `Some(cert)`, use `cert.qr_code()?` for the terminal or `cert.qr_svg()?.into_bytes()` for SVG bytes.

## Container names and DNS

On the same machine, services sharing a Compose network can use the service name and container port, such as `cache:6379`. Roka creates a private default network for each project. No host port is required for this traffic.

Use Compose `hostname` for the name a process sees inside its container. Use `networks.<network>.aliases` for additional DNS names that peers on that network can use.

```yaml
services:
  cache:
    image: redis:7-alpine
    hostname: cache-1
    networks:
      default:
        aliases: [sessions]
```

Roka also accepts these settings on the command line. Compose overrides apply to this invocation of `up`. If a service joins several networks, specify the network key, for example `--network-alias cache@backend=sessions`.

```sh
roka compose up -d --hostname cache=cache-1 --network-alias cache=sessions cache
roka run -d --name cache --hostname cache-1 --network apps --network-alias sessions redis:7-alpine
```

These names are private to the container networks. They do not register a domain on the host or route traffic between machines.

## Compatibility

This is a subset of the Compose specification. Roka supports local Dockerfile contexts, build args and targets, image references, environment files, short and long port and mount forms, service DNS and aliases, bridge networks, named volumes, tmpfs, secrets and configs, health checks, dependency conditions, replica counts, restart policies and common resource limits. YAML anchors, mapping merges, command replacement, mount replacement by target, `!override` and list resets are supported.

Compose health checks, Dockerfile `HEALTHCHECK` and the supervisor accept the same nonnegative duration syntax, including `1.5s`, `500µs` and `2m1.25s`.

Published ports bind IPv4 loopback. Linux supports TCP and UDP, including the same host port number on both protocols. For UDP, use `ports: ["5353:53/udp"]` or `ports: ["53/udp"]` for a dynamically assigned host port. Find the address with `roka compose port --protocol udp dns 53`. The macOS VM forwards TCP only.

Linux bind mounts require existing directories and [runtime grants](https://github.com/tako-sh/roka/blob/master/systemd/README.md#host-access-for-embedded-services). The Mac VM shares local build contexts read-only and supports named volumes. On macOS, existing host directories can be mounted read-only or read-write through VirtioFS and stay shared until the VM stops. The VM runs ARM64 images natively and emulates x86-64 Linux programs with `platform: linux/amd64`.

Unsupported settings include privileged containers, host networking, external resources, anonymous volumes, remote build contexts, `include`, `extends`, Swarm placement and cluster rollout policies and interactive service settings. Unknown runtime fields fail validation. Extension fields are available to callers and carry no engine behavior.

## Rust API

### Read metadata in your application

Disable default features for an in-process parser with no engine, builder, daemon or CLI dependency. For example, from a sibling checkout use

```toml
[dependencies]
roka-compose = { version = "0.3", default-features = false }
serde = { version = "1", features = ["derive"] }
```

`ComposeFile` keeps the original text and a parsed view with YAML anchors expanded. Reading metadata does not resolve variables or access referenced files. Each application can define its own schema.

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

The map includes only services that declare the key. Use `service_extensions::<Option<Routing>>` to keep an explicit `x-routing: null` as a present entry with value `None`. Malformed entries report the failing field without printing its value.

Use `metadata.deserialize::<MyStack>()` for the whole document or `metadata.service::<MyService>("web")` for a single service. Serde's `#[serde(flatten)]` can capture additional fields in a map. `metadata.at::<T>(pointer)` reads any nested field by JSON Pointer. For a previously parsed JSON model, start with `Metadata::new(&model)`.

### Inspect raw values and resolve a project

For a single file with default settings, use `Project::load("compose.yaml")?`. Use `file.source()` for the original YAML, `file.value()` to borrow the parsed document or `file.into_value()` to take ownership. `project.metadata()` exposes the same typed API after merging, interpolation, profile selection and any edits. Resolution also works with default features disabled.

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

`Options::resolve` accepts multiple files and uses only explicitly supplied variables. It reads referenced service environment files. When different machines provide different files, call `options.resolve_deferred(&files)?` with the engine enabled. This preserves `env_file` references until `plan` or `plan_for` and reads only the selected services’ files. Treat resolved values as sensitive.

### Assign services to machines

Consider `web` requiring `migrate` to complete successfully and `migrate` requiring `db` to be healthy. A scheduler can inspect both dependencies even on a machine assigned only `web`. The graph includes every active service, including services with no dependencies. It contains no environment values, images or mounted file contents.

```rust
use roka_compose::Selection;

let graph = project.dependency_graph()?;
let local = graph.select(&["web"], Selection::Exact)?;
for (consumer, target, edge) in graph.external_dependencies(local) {
    println!("{consumer} needs {target} to satisfy {:?}", edge.condition);
}
let migration_inputs = graph.dependencies("migrate").unwrap();
```

This also works without the engine. Use `DependencyGraph::from_model(&model)` if your application already has a JSON model. That method reads the supplied services directly, before any further interpolation or profile filtering.

With the engine enabled, `project.plan_for(&["web"], Selection::Exact)?` compiles just the assigned services. It skips mounted secrets and configs for other services. Use `Selection::WithDependencies` to include transitive dependencies. The scoped methods `plan_for`, `Plan::select` and `operation_plan` reject empty assignments. Use `project.plan()?` to launch the entire project.

Both `plan_for` and `Plan::select` retain the original graph. Read each service's dependency conditions and flags from `plan.dependency_graph().dependencies("web")`. The caller handles `plan.external_dependencies()` before calling `up`. Roka enforces dependency order and readiness between selected services. The CLI equivalent for an exact assignment is `roka compose up -d --no-deps web`.

For cross-machine connections the embedding application supplies a reachable endpoint and a route. A Linux controller with a running DNS and traffic relay can attach `roka_oci::service::Network::native(name, id)` to each selected service's `request.networks` alongside its project bridge. Roka forwards DNS through the gateway and keeps local aliases on the project bridge. The controller manages remote service discovery, access policy and forwarding. A dependency declaration alone does not create a network route.

### Run a project

Enable the default `engine` feature for `project.plan()`. You can edit `project.model` before planning. Planning resolves mounted secret and config content and validates the supported runtime subset. The serializable plan contains sensitive values. It omits extension metadata.

Linux applications can use the asynchronous methods directly with a Tokio runtime and a running Roka supervisor.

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

Use `plan.up_with_warnings(options, |warning| eprintln!("{warning}")).await?` to report skipped optional dependencies.

For inspection, image operations and existing containers, `project.full_operation_plan()?` validates the entire project without reading mounted secret or config contents. Use `project.operation_plan(&["web"])?` for a specific service. An operation plan rejects `up`. The CLI uses this mode for `config`, `ps`, `stop` and `down`. It still needs the Compose files and project-level interpolation inputs.

Call `plan.down(DownOptions::default()).await?` to remove the selected containers and keep volumes. Set `remove_volumes: true` only on a full plan. The optional timeout overrides the service stop grace period and rounds up to whole seconds.

Use `plan.service_mut("web")` to customize a selected request before launch. The plan also provides `build`, `pull`, `ps`, `stop`, `start`, `restart` and `down`. The CLI handles Mac VM transport. Parsing, resolution and plan inspection work on both platforms.

## Building a controller in Rust

On Linux, `plan.build_for(name, platform)` builds a single architecture without a supervisor. `plan.build_images(name)` returns every declared platform. `plan.prepare_images(mode)` resolves local image IDs without changing containers. On the destination, import the image and use `plan.service_mut(name).unwrap().pin_image(id)?` to prevent registry lookups or rebuilds.

For application-controlled rollouts, `plan.replica_request(name, number, id)` produces a pinned launch request. Assign a unique name, launch it through `roka_oci::client::Instance`, wait for readiness, switch traffic and retire the old ID. Use the same instance for observation and mutations. A controller decides how to recover from a lost reply.

A controller can keep one `roka_oci::network::RouteTable` per network. Its gateway DNS handler calls `resolve` for private names and applies its upstream policy on a miss. For each accepted TCP connection, call `forward_tcp` or use `target` with an existing tunnel. `replace` atomically changes the names and destinations for new lookups and connections. The controller supplies the DNS server, listener sockets and transport.

For offline volume migration, remove all referencing containers, including stopped ones. Use `plan.volume_name("data")` with `roka_oci::client::backup_volume` and `restore_volume` on the respective machines. The archive contains the volume's files, directories and symbolic links under `_data`. Restoration requires a new volume name. For standalone volumes use `roka volume backup data -o data.tar` and `roka volume restore copy -i data.tar`.
