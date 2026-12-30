![Roka](assets/readme-banner.webp)

[![CI](https://github.com/tako-sh/roka/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/tako-sh/roka/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/roka.svg)](https://crates.io/crates/roka)

Roka is a fast, lightweight container engine written in Rust. Build OCI images from Dockerfiles and run rootless containers without Docker or Podman.

Roka runs natively on Linux (amd64 and arm64). On [Apple Silicon](macos) it starts a Linux VM on demand. The builder supports a subset of Dockerfile instructions.

[Get started](#install) · [Runtime setup](systemd/README.md) · [Releases](https://github.com/tako-sh/roka/releases)

## Performance

### Linux

With the engine running and the image already local, Roka started its first container in **7.5 ms**. Docker took **155.8 ms**. Those are medians from three fresh Linux VMs.

After warmup, the app started in **6.4 ms**. The full `run --rm` took **10.0 ms**, including cleanup. Running `exec` in an existing container took **4.1 ms**.

<p>
  <picture>
    <source media="(max-width: 700px)" srcset="assets/benchmark-speed-mobile.svg">
    <img src="assets/benchmark-speed.svg" alt="Roka median startup, run --rm and exec times were 6.4, 10.0 and 4.1 ms." width="100%">
  </picture>
</p>

Roka used **7.4 MiB of RAM** with one sleeping container and **8.1 MiB** with 50. After four more containers launched and exited together, it settled at **9.7 MiB**. These numbers count the engine and its helpers, excluding the apps.

<p>
  <picture>
    <source media="(max-width: 700px)" srcset="assets/benchmark-memory-mobile.svg">
    <img src="assets/benchmark-memory.svg" alt="Roka used 7.4, 7.6 and 8.1 MiB with 1, 10 and 50 containers." width="100%">
  </picture>
</p>

Roka and Podman ran rootless. Docker and nerdctl ran as root. [How we measured it](benchmarks) · [Run at `1aacaf7`](https://github.com/tako-sh/roka/actions/runs/52674312055)

### macOS

The [Apple Silicon benchmark](macos#measure-on-your-mac) measures VM boot, command latency, builds and memory. Run `python3 benchmark.py > benchmarks-macos.json` from the unpacked bundle. To compare with a running [OrbStack installation](macos#compare-with-orbstack), add `--compare orbstack`. The Mac clock includes the trip through the VM.

## Install

Check the [Linux prerequisites](systemd/README.md#prerequisites), then build all three binaries from source.

```sh
git clone https://github.com/tako-sh/roka.git
cd roka
cargo build --workspace --release --locked
target/release/roka system install
export PATH="$HOME/.local/bin:$PATH"
```

The [installer](systemd/README.md#install) sets up the three commands and their systemd user services. From an extracted Linux package, run `./roka system install` without sudo.

```sh
roka doctor
roka run --rm alpine:latest echo hello
```

On Linux, `roka doctor` checks host tools, rootless ID mappings, cgroup delegation and the running supervisor. Repeat the install command to [upgrade all three binaries together](systemd/README.md#upgrade-and-rollback).

## Build images

See the [Dockerfile support matrix and runnable application tests](docs/compatibility.md).

From a directory with a Dockerfile, build and run your image locally.

```sh
roka build . -t hello
roka run --rm hello
```

Just need the image? Export it without starting the runtime.

```sh
roka build . -t hello --oci ../hello-image
```

Keep exports outside the build context or exclude them in `.dockerignore` so the next `COPY .` skips the previous image.

You can also use `--docker-tar FILE` or `--push REGISTRY/NAME:TAG`. Add `--load` to keep a local copy too.

Roka compresses new layers with zstd by default. For consumers that require gzip, use `--compression gzip` and choose a compatible base image. Roka preserves the original encoding of inherited layers. Both formats share the same uncompressed layer IDs and have separate cache entries.

Use UTF-8 filenames in the build context. A COPY walk reports an unsupported name with its raw bytes escaped. Keep inputs stable during the build. For a directory, wildcard or multiple local sources, Roka can rebuild an edited layer in one source pass by recovering the unchanged beginning of the tar from the previous layer. It verifies those bytes against the current input. If it needs a second read, both reads must agree.

### Dockerfile support

Roka supports multi-stage builds with `FROM`, `ARG`, `ENV`, `WORKDIR`, `RUN`, `COPY` and local `ADD`. It handles image configuration through `CMD`, `ENTRYPOINT`, `SHELL`, `USER`, `LABEL`, `EXPOSE`, `VOLUME`, `STOPSIGNAL`, `HEALTHCHECK` and `ONBUILD`. Each instruction supports a subset of Dockerfile options.

- Use one literal source for `COPY --from` or a `RUN` mount's `from=` option. To parameterize a base, expand an argument in `FROM`, name the stage and copy from that name.
- When several inputs write the same file in one instruction, the last source wins. This includes repeated inputs and local tar archives expanded by `ADD`.
- Use repeatable `--exclude` flags on `COPY` and local `ADD` to filter each source tree independently. For example, `COPY --exclude=**/*.log --exclude=tmp src/ /app/` skips logs and the top-level `tmp` under `src`. The flags apply only to that instruction. They cannot restore files excluded by `.dockerignore`.
- Remote `ADD`, SSH mounts and `COPY --parents` are unsupported. Inline sources and tar archives expanded by `ADD` cannot use `--exclude`.

### Registry credentials

For base images and pushes, the builder reads `$DOCKER_CONFIG/config.json` or `~/.docker/config.json`. It uses the registry's `credHelpers` entry if present, otherwise the default `credsStore`, with saved `auths` as a fallback. Install the corresponding `docker-credential-*` executable on the builder's `PATH`.

| Registry | Example image reference | Credential setup |
| --- | --- | --- |
| Amazon ECR | `123456789012.dkr.ecr.us-east-1.amazonaws.com/team/app:v1` | Configure the `ecr-login` helper for the account and region. |
| GitHub Container Registry | `ghcr.io/org/app:v1` | Use a login for `ghcr.io` with package access. |
| Docker Hub | `docker.io/team/app:v1` | A saved Docker Hub login works with the default registry and its legacy index URL. |
| Google Artifact Registry | `gcr.io/project/app:v1` | Configure the `gcloud` or `gcr` helper for the exact `gcr.io` or regional `*.pkg.dev` host. |

Roka shares authentication across parallel transfers for the same registry and repository permissions. A fresh authentication challenge can refresh expired credentials. The builder retries a transient read once and honors short `Retry-After` delays of up to five seconds.

### Push an image

For a file that can be installed independently of the base filesystem, use `COPY --link` with an explicit destination. For example, this Dockerfile adds a configuration file to an existing service image.

```dockerfile
FROM registry.example.com/team/base:v1
COPY --link config.toml /app/config.toml
```

```sh
roka build . --push registry.example.com/team/service:v2
```

Roka reads the base manifest and config and asks the registry to reuse each base layer. If a layer is missing in the destination repository, Roka tries a server-side mount within the same registry. For different registries or an unavailable mount, Roka verifies and uploads the missing layer. Use `--pull` to refresh a cached base tag.

`COPY --link` builds its destination in an empty layer. It creates parent directories and can replace symlinks. Use ordinary `COPY` to follow destination symlinks or detect existing directories. Instructions that need files from the base, including named `--chown` lookups, can trigger downloads. Adding `--load` or a local export requires a complete local image.

To prevent base layer downloads, add `--remote-only` to a push-only build.

```sh
roka build . --push registry.example.com/team/service:v2 --remote-only --compression gzip
```

Roka can still fetch manifests and image configs and upload new layers. The build fails if any stage needs to read a registry base filesystem or if the destination cannot reuse or mount a base layer. This applies even when the base is cached locally. You cannot combine `--remote-only` with `--load`, `--oci`, `--docker-tar` or `--bundle`.

To publish an OCI index, supply both platforms in one push-only build.

```sh
roka build . --platform linux/amd64,linux/arm64 --push registry.example.com/team/service:v2
```

The base must support each target. For architecture-specific files, declare `ARG TARGETARCH` after `FROM` and copy the corresponding artifact. Any `RUN` commands must be executable on the build host. Roka updates the tag after both builds succeed and prints the published digest to stdout.

### Build from Rust

The [embedding guide](docs/embedding.md) includes a [working example](examples/embedded.rs) that builds an image, imports it into a specific local supervisor and runs a job through the Rust client.

Use `roka-builder` to package a compiled binary, an asset tree and generated bytes without creating a Dockerfile or staging the bytes in a temporary file. This example starts from scratch and expects a statically linked Linux binary.

```rust
use roka_builder::{ImageBuilder, LayerBuilder, LayerCompression, Result, export_oci_layout};

#[tokio::main]
async fn main() -> Result<()> {
    let image = ImageBuilder::new()
        .layer(LayerBuilder::new()
            .file("bin/service", "/service", 0o755)
            .directory("public", "/app/public"))
        .layer(LayerBuilder::new().data("/app/config.json", br#"{"port":8080}"#, 0o644))
        .entrypoint(["/service"])
        .cmd(["--config", "/app/config.json"])
        .compression(LayerCompression::Gzip)
        .build().await?;
    export_oci_layout(&image, "out".as_ref(), "service:v1")
}
```

Each layer is independent. Later layers can replace files from earlier ones. Directory inputs include hidden files and skip `.dockerignore` filtering. For a registry base, use `.base(ImageRef::parse("registry.example.com/team/base:v1")?)`. To publish directly, finish with `.remote_only(true).push(&destination).await?` where `destination` is a tagged `ImageRef`.

## Run containers

Roka pulls missing images on the first run. Ports bind to loopback. Try nginx on `localhost:8080`.

```sh
roka run -d --name web -p 8080:80 nginx:alpine
roka ps
roka logs --tail 20 web
roka exec web nginx -v
roka exec -it web sh
roka stop web
roka rm web
```

Use `roka logs -f --tail 20 web` to follow output until the container exits. The line limit applies separately to stdout and stderr. Use `--tail 0` to watch new writes only.

`roka pull IMAGE` refreshes a tag. Running containers keep their original image. See `roka --help` for the full command list.

Use a named network for service discovery. Each container registers its name and any additional `--network-alias` values. Named volumes persist across container removal and reboot.

```sh
roka run -d --name db --network app -v db-data:/var/lib/postgresql/data \
  --env-file postgres.env --restart unless-stopped postgres:16-alpine
roka run --rm --network app postgres:16-alpine pg_isready -h db
roka ps -a --json
```

Set `POSTGRES_PASSWORD` in a private `postgres.env` file using literal `KEY=VALUE` lines. Later files and then `-e` take precedence. Allow time for the database to initialize. To mount a host directory on Linux, [grant access](systemd/README.md) first, then use `-v /absolute/source:/target:ro`. Writable mounts require a writable grant.

List named volumes with `roka volume ls`. Removing a container keeps its data. Use `roka volume rm db-data` to permanently delete the volume after removing all containers that use it, including stopped ones.

For one-shot Linux jobs, use `roka run --job --name migrate IMAGE COMMAND`. A separate systemd user unit records the result even if the supervisor restarts. Use `roka inspect migrate` to check it and `roka rm migrate` to discard it. Jobs exclude automatic removal and restarts.

Container records last for the current boot. After a reboot, Roka can reclaim a container's writable layer and logs. Store persistent data in a volume or a granted host directory. Local images and the builder cache live separately.
For short diagnostics, plain `roka exec` returns UTF-8 text with a 15-second timeout and a 64 KiB limit per stream. Use `roka exec --stream` for long-running commands and binary output, `-i` to pipe binary input, or `-it` for a shell with terminal resizing. Streaming commands return the process exit code. A terminal combines stdout and stderr. Closing the client ends its exec session.

To limit a service, use `--cpus 0.5 --pids-limit 64 --memory 256m`. Add `--memory-swap 256m` to set the total memory plus swap limit to the same value and disable swap.

If the supervisor restarts, a foreground wait can reconnect for up to a minute per outage. Interrupted status queries such as `roka ps` and `roka inspect` retry for up to three seconds. Roka never automatically repeats a command that changes container state after a lost reply.

If a foreground client disconnects, a `--rm` command can still complete. The supervisor [collects the container after exit](systemd/README.md#start-the-services). If Roka reports an unknown outcome, check the command's effects before retrying.

### Manage local images

```sh
roka images --json
roka image inspect hello
roka tag hello registry.example.org/team/hello:v1
roka push registry.example.org/team/hello:v1
roka save hello -o hello.tar
roka load -i hello.tar -t restored
roka image rm restored
```

`roka push IMAGE [DESTINATION]` publishes a stored image without a rebuild. Registry operations use the supervisor account's Skopeo credentials. On macOS this is the guest account. Roka retains compressed layers with the unpacked filesystem for export. Rebuild or pull older images once to add any missing layers.

`save` writes a single-image OCI archive to stdout or a new file. `load` accepts this format and Roka's Docker archives. It imports by verified config ID and only applies the tag you request. Removing a tag leaves its image available by ID. Use `roka image rm sha256:…` to remove an unused image after removing its aliases.

### Reclaim local image space

Use `roka system df` or `roka system df --json` to see allocated and reclaimable bytes for images and the default builder cache. The volume and container counts include stopped tasks. Their data, logs and writable layers are outside the byte totals.

`roka system prune` previews image cleanup. Add `--builder` to include unused build cache entries. Review the report and repeat the same command with `--apply` to delete eligible entries. Active build and export leases protect their inputs. Keep each external image pin on both commands. Neither command deletes named volumes.

Run `roka image prune` to list unused image IDs and their allocated image bytes, including retained layers. Add `--apply` to recheck eligibility and delete those that qualify. The estimate can differ from the space returned to the filesystem.

Roka keeps tagged images, other aliases, images held by running or stopped containers, active leases and images published in the last ten minutes. For a deployment or rollback that refers to an untagged image by ID, pass `--keep IMAGE` for each full config ID on **both** the preview and apply commands. Unknown pins abort the operation. Pruning leaves volumes, installations and the builder cache alone.

## Development

Read the [security policy](SECURITY.md) for private reporting and the isolation assumptions behind the runtime.

Install [mise](https://mise.jdx.dev/) and Python 3. Linux also needs the [native build dependencies](systemd/README.md#prerequisites). Run these commands from the repo root to install Rust and the Git hooks, then check the whole repo.

```sh
mise install
mise exec -- hk check --all
```

When you stage Rust or build changes, hk runs rustfmt, Clippy and Rust tests in order. Clippy and tests cover the full workspace on Linux and the native CLI on macOS. Changes to the macOS benchmark or its tests trigger the Python unit tests, which run without a VM.

Use `mise run fmt` to format the workspace. On Linux, `mise run build` builds release binaries and `mise run ci` runs the Rust checks and a crates.io dry run.

Run `cargo test --locked --test registries -- --ignored` on Linux to test public pulls from ECR Public, GHCR, Docker Hub and GCR. Each test uses an empty Docker config and a temporary store. These checks only read from the registries.

CI also checks that the optimized seccomp filter matches libseccomp for every input. To run it locally, install `z3` and run `cargo test -p roka-run --test filter_equivalence -- --ignored`.

[CLI](src) · [Builder](crates/roka-builder) · [OCI service and client](crates/roka-oci) · [Linux launcher](crates/roka-run)

<details>
<summary>Cut a release</summary>

All four crates share a version. Bump `workspace.package.version` and the two pinned Roka dependencies in `Cargo.toml`. Run `cargo check --workspace` to update `Cargo.lock`, then commit to `master`.

Wait for [CI](https://github.com/tako-sh/roka/actions/workflows/ci.yml) to pass on that commit. CI keeps the tested Linux packages, macOS host and Linux guest for 14 days. Run [Release](https://github.com/tako-sh/roka/actions/workflows/release.yml) manually on the same revision to verify the downloads, checksums and macOS packaging without signing or publishing. If any artifacts expire, rerun the original CI run for that commit.

Restrict the GitHub `release` environment to `v*` tags and add these secrets.

| Secret | Value |
| --- | --- |
| `CARGO_REGISTRY_TOKEN` | Publish access to all four crates |
| `APPLE_DEVELOPER_ID_P12_BASE64` | Base64 of a Developer ID Application certificate and its private key exported together as a P12 file |
| `APPLE_DEVELOPER_ID_P12_PASSWORD` | P12 export password |
| `APPLE_NOTARY_KEY_P8_BASE64` | Base64 of the App Store Connect team API key file (`.p8`) |
| `APPLE_NOTARY_KEY_ID` | API key ID |
| `APPLE_NOTARY_ISSUER_ID` | Team API issuer ID |

To rehearse signing without publishing, push a public tag of the form `vVERSION-check.COMMIT` with the first 12 lowercase hex digits of the tested commit. The workflow verifies both parts against the checkout, signs the Linux archives, signs and notarizes the Mac binaries, and uploads a `signing-check` Actions artifact for seven days. The crates.io and GitHub publication jobs require the exact version tag and are skipped for rehearsals.

Push a matching tag such as `v0.1.0` to publish. Release takes all four inputs from one successful `master` CI run for the tagged commit. It signs the Linux archives with Packslip, signs and notarizes both Mac executables, and attests the assembled Mac archive. It then publishes the crates and GitHub release. If publishing stops midway, rerun failed jobs on the same tag.

</details>

[MIT license](LICENSE)
