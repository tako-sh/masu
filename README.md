![Masu](assets/readme-banner.webp)

[![cargo: masu](https://img.shields.io/crates/v/masu?label=cargo%3A%20masu&color=9BC4B6)](https://crates.io/crates/masu)

Masu is a fast, lightweight container engine written in Rust. Build OCI images from Dockerfiles and run rootless containers without Docker or Podman.

Masu currently runs on Linux (amd64 and arm64). It's experimental and supports a subset of Dockerfile instructions.

## Install

Install the signed release with [Packslip](https://packslip.dev/docs/install/). It verifies the release and links all three executables into `/usr/local/bin`.

```sh
sudo packslip install github.com/tako-sh/masu
```

Follow the [runtime setup](systemd/README.md) to install dependencies and start the user services. It also covers [release archives](https://github.com/tako-sh/masu/releases) and source builds. Then try:

```sh
masu run --rm alpine:latest echo hello
```

## Build images

For rootless builds, enable user namespaces and install util-linux, `newuidmap` and `newgidmap` with subordinate UID and GID ranges for your account. Run this from a directory containing a Dockerfile.

```sh
masu build . -t hello --oci ../hello-image
```

Exporting an image works without a running service. Choose `--oci DIR`, `--docker-tar FILE` or `--push REGISTRY/NAME:TAG`. Add `--load` to also load it locally. Without an output flag, Masu loads the image into the local runtime.

## Run containers

Masu pulls missing images on first use. Published ports listen on loopback.

```sh
masu run -d --name web -p 8080:80 nginx:alpine
masu ps
masu logs web
masu exec web nginx -v
masu stop web
masu rm web
```

Run `masu --help` for all commands. Use `masu pull IMAGE` to refresh a local tag. Running containers keep their original image.

## Development

Install the [native build dependencies](systemd/README.md#prerequisites) and [mise](https://mise.jdx.dev/). From a trusted checkout, install the pinned Rust toolchain and hk hooks.

```sh
mise install
mise run ci
```

Use `mise run fmt` to format sources and `mise run build` for release binaries. The hooks check Conventional Commits, scan staged files for conflicts and private keys, and run lint and tests for Rust changes.

The workspace contains the [builder](crates/masu-builder), [OCI service and client](crates/masu-oci), and [Linux launcher](crates/masu-run). Building the launcher requires the libseccomp development package.

## Releases

All four crates share one version. Update `workspace.package.version` and the two exact Masu dependency versions in `Cargo.toml`, regenerate `Cargo.lock` with `cargo check --workspace`, and commit to `master`. Run the [Release workflow](https://github.com/tako-sh/masu/actions/workflows/release.yml) manually to test both Linux archives without publishing.

Push a matching stable tag such as `v0.1.0` on that commit to publish the crates and create a GitHub release. The `release` environment needs a `CARGO_REGISTRY_TOKEN` with permission to publish all four crates. If a publish is interrupted, rerun the failed jobs on the same tag.

[MIT license](LICENSE)
