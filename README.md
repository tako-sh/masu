![Masu](assets/readme-banner.webp)

[![cargo: masu](https://img.shields.io/crates/v/masu?label=cargo%3A%20masu&color=9BC4B6)](https://crates.io/crates/masu)

Masu is a fast, lightweight container engine written in Rust. Build OCI images from Dockerfiles and run rootless containers without Docker or Podman.

Masu is experimental. Releases run on Linux (amd64 and arm64). There’s also an [Apple Silicon preview](macos). The builder supports a subset of Dockerfile instructions.

[Get started](#install) · [Runtime setup](systemd/README.md) · [Releases](https://github.com/tako-sh/masu/releases)

## Performance

After warmup, Masu 0.1.0 had a median startup time of **26.4 ms**, about a quarter of Docker's. Docker won the first launch (113 ms vs. 442 ms). Both used the same local image.

<p>
  <picture>
    <source media="(max-width: 700px)" srcset="assets/benchmark-speed-mobile.webp">
    <img src="assets/benchmark-speed.webp" alt="Median startup, run --rm and exec times after warmup. Masu took 26.4, 64.4 and 4.2 ms respectively." width="100%">
  </picture>
</p>

Masu used **10.5 MiB of RAM** with one sleeping container and **11.6 MiB** with 50. Podman was lightest at idle (0.6 MiB). On these machines, it started a separate `pasta` network helper for each container.

<p>
  <picture>
    <source media="(max-width: 700px)" srcset="assets/benchmark-memory-mobile.webp">
    <img src="assets/benchmark-memory.webp" alt="With 50 containers, engine memory was 11.6 MiB for Masu, 815.8 for Podman, 341.5 for Docker and 629.9 for nerdctl." width="100%">
  </picture>
</p>

RAM covers the engine and its helpers, excluding the apps. Masu and Podman ran rootless. Docker and nerdctl ran as root. [How we measured it](https://github.com/tako-sh/masu/tree/0b968cdc999790b94618b186bfeb2586c45bc88e/benchmarks)

## Install

Check the [Linux prerequisites](systemd/README.md#prerequisites), then install the signed release with [Packslip](https://packslip.dev/docs/install/).

```sh
sudo packslip install github.com/tako-sh/masu
cd "$(dirname "$(readlink -f /usr/local/bin/masu)")"
```

[Start the user services](systemd/README.md#start-the-services), then give it a spin.

```sh
masu run --rm alpine:latest echo hello
```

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

## Development

Grab [mise](https://mise.jdx.dev/) and the [native build dependencies](systemd/README.md#prerequisites), then run the checks from the repo root.

```sh
mise install
mise run ci
```

`mise install` sets up Rust and the hk hooks. Use `mise run fmt` to format and `mise run build` for release binaries.

[CLI](src) · [Builder](crates/masu-builder) · [OCI service and client](crates/masu-oci) · [Linux launcher](crates/masu-run)

<details>
<summary>Cut a release</summary>

All four crates share a version. Bump `workspace.package.version` and the two pinned Masu dependencies in `Cargo.toml`. Run `cargo check --workspace` to update `Cargo.lock`, then commit to `master`.

Run the [Release workflow](https://github.com/tako-sh/masu/actions/workflows/release.yml) manually to test both Linux archives. Push a matching stable tag (e.g. `v0.1.0`) to publish the crates and GitHub release. The `release` environment needs a `CARGO_REGISTRY_TOKEN` with publish access to all four crates. If publishing stops midway, rerun the failed jobs on the same tag.

</details>

[MIT license](LICENSE)
