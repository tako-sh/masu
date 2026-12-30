![Masu](assets/readme-banner.webp)

[![cargo: masu](https://img.shields.io/crates/v/masu?label=cargo%3A%20masu&color=9BC4B6)](https://crates.io/crates/masu)

Masu is a fast, lightweight container engine written in Rust. Build OCI images from Dockerfiles and run rootless containers without Docker or Podman.

Masu is experimental. Releases run on Linux (amd64 and arm64). There’s also an [Apple Silicon preview](macos). The builder supports a subset of Dockerfile instructions.

[Get started](#install) · [Runtime setup](systemd/README.md) · [Releases](https://github.com/tako-sh/masu/releases)

## Performance

### Linux

With the engine running and the image already local, Masu started its first container in **7.5 ms**. Docker took **155.8 ms**. Those are medians from three fresh Linux VMs.

After warmup, the app started in **6.4 ms**. The full `run --rm` took **10.0 ms**, including cleanup. Running `exec` in an existing container took **4.1 ms**.

<p>
  <picture>
    <source media="(max-width: 700px)" srcset="assets/benchmark-speed-mobile.svg">
    <img src="assets/benchmark-speed.svg" alt="Masu median startup, run --rm and exec times were 6.4, 10.0 and 4.1 ms." width="100%">
  </picture>
</p>

Masu used **7.4 MiB of RAM** with one sleeping container and **8.1 MiB** with 50. After four more containers launched and exited together, it settled at **9.7 MiB**. These numbers count the engine and its helpers, excluding the apps.

<p>
  <picture>
    <source media="(max-width: 700px)" srcset="assets/benchmark-memory-mobile.svg">
    <img src="assets/benchmark-memory.svg" alt="Masu used 7.4, 7.6 and 8.1 MiB with 1, 10 and 50 containers." width="100%">
  </picture>
</p>

Masu and Podman ran rootless. Docker and nerdctl ran as root. [How we measured it](benchmarks) · [Run at `1aacaf7`](https://github.com/tako-sh/masu/actions/runs/52674312055)

### macOS

The [Apple Silicon preview](macos#measure-on-your-mac) measures VM boot, command latency, builds and memory. Run `python3 benchmark.py > benchmarks-macos.json` from the unpacked bundle. To compare with a running [OrbStack installation](macos#compare-with-orbstack), add `--compare orbstack`. The Mac clock includes the trip through the VM.

## Install

Check the [Linux prerequisites](systemd/README.md#prerequisites), then install the signed release with [Packslip](https://packslip.dev/docs/install/).

```sh
sudo packslip install github.com/tako-sh/masu
cd "$(dirname "$(readlink -f /usr/local/bin/masu)")"
```

[Start the user services](systemd/README.md#start-the-services), then give it a spin.

```sh
masu doctor
masu run --rm alpine:latest echo hello
```

On Linux, `masu doctor` checks host tools, rootless ID mappings, cgroup delegation and the running supervisor. Upgrade all three binaries together and [restart the supervisor](systemd/README.md#start-the-services) before trying a new CLI.

## Build images

From a directory with a Dockerfile, build and run your image locally.

```sh
masu build . -t hello
masu run --rm hello
```

Just need the image? Export it without starting the runtime.

```sh
masu build . -t hello --oci ../hello-image
```

You can also use `--docker-tar FILE` or `--push REGISTRY/NAME:TAG`. Add `--load` to keep a local copy too.

Use UTF-8 filenames in the build context. A COPY walk reports an unsupported name with its raw bytes escaped. Keep inputs stable during the build. For a local directory COPY, Masu can rebuild an edited layer in one source pass by recovering the unchanged beginning of the tar from the previous layer. It verifies those bytes against the current input. If it needs a second read, both reads must agree.

### Push an image

For a file that can be installed independently of the base filesystem, use `COPY --link` with an explicit destination. For example, this Dockerfile adds a configuration file to an existing service image.

```dockerfile
FROM registry.example.com/team/base:v1
COPY --link config.toml /app/config.toml
```

```sh
masu build . --push registry.example.com/team/service:v2
```

Masu reads the base manifest and config and asks the registry to reuse each base layer. If a layer is missing in the destination repository, Masu tries a server-side mount within the same registry. For different registries or an unavailable mount, Masu verifies and uploads the missing layer. Use `--pull` to refresh a cached base tag.

`COPY --link` builds its destination in an empty layer. It creates parent directories and can replace symlinks. Use ordinary `COPY` to follow destination symlinks or detect existing directories. Instructions that need files from the base, including named `--chown` lookups, can trigger downloads. Adding `--load` or a local export requires a complete local image.

To publish an OCI index, supply both platforms in one push-only build.

```sh
masu build . --platform linux/amd64,linux/arm64 --push registry.example.com/team/service:v2
```

The base must support each target. For architecture-specific files, declare `ARG TARGETARCH` after `FROM` and copy the corresponding artifact. Any `RUN` commands must be executable on the build host. Masu updates the tag after both builds succeed and prints the published digest to stdout.

## Run containers

Masu pulls missing images on the first run. Ports bind to loopback. Try nginx on `localhost:8080`.

```sh
masu run -d --name web -p 8080:80 nginx:alpine
masu ps
masu logs web
masu exec web nginx -v
masu stop web
masu rm web
```

`masu pull IMAGE` refreshes a tag. Running containers keep their original image. See `masu --help` for the full command list.

Container records last for the current boot. After a reboot, Masu can reclaim a container's writable layer and logs. Keep important data elsewhere. Local images and the builder cache live separately. For short diagnostics, `masu exec` accepts non-interactive commands with a 15-second timeout and a 64 KiB limit per output stream. It displays output as UTF-8 text.

If a foreground client disconnects, a `--rm` command can still complete. The supervisor [collects the container after exit](systemd/README.md#start-the-services). If Masu reports an unknown outcome, check the command's effects before retrying.

## Development

Grab [mise](https://mise.jdx.dev/) and the [native build dependencies](systemd/README.md#prerequisites), then run the checks from the repo root.

```sh
mise install
mise run ci
```

`mise install` sets up Rust and the hk hooks. Use `mise run fmt` to format and `mise run build` for release binaries.

CI also checks that the optimized seccomp filter matches libseccomp for every input. To run it locally, install `z3` and run `cargo test -p masu-run --test filter_equivalence -- --ignored`.

[CLI](src) · [Builder](crates/masu-builder) · [OCI service and client](crates/masu-oci) · [Linux launcher](crates/masu-run)

<details>
<summary>Cut a release</summary>

All four crates share a version. Bump `workspace.package.version` and the two pinned Masu dependencies in `Cargo.toml`. Run `cargo check --workspace` to update `Cargo.lock`, then commit to `master`.

Run the [Release workflow](https://github.com/tako-sh/masu/actions/workflows/release.yml) manually to test both Linux archives. Push a matching stable tag (e.g. `v0.1.0`) to publish the crates and GitHub release. The `release` environment needs a `CARGO_REGISTRY_TOKEN` with publish access to all four crates. If publishing stops midway, rerun the failed jobs on the same tag.

</details>

[MIT license](LICENSE)
