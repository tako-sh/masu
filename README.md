![Masu — Fast, lightweight containers](assets/readme-banner.webp)

A fast, rootless container engine written in Rust. Build OCI images from Dockerfiles and run them on Linux without Docker or Podman.

```sh
masu build -t hello .
masu run --rm hello
```

Masu is experimental. It supports a subset of Dockerfile instructions and runs native Linux images on amd64 and arm64.

## Build images

Use a recent stable Rust toolchain, a C/C++ build toolchain, CMake and pkg-config. For rootless builds, enable user namespaces and install util-linux, `newuidmap` and `newgidmap` with subordinate UID and GID ranges for your account.

```sh
cargo build --locked --release -p masu
./target/release/masu build . -t hello --oci ../hello-image
```

Exporting an image works without a running service. Choose `--oci DIR`, `--docker-tar FILE` or `--push REGISTRY/NAME:TAG`. Add `--load` to also load it locally. Without an output flag, Masu loads the image into the local runtime.

## Run containers

[Set up the rootless runtime](systemd/README.md) once for your Linux user. Masu pulls missing images on first use. Published ports listen on loopback.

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

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
```

The workspace contains the [builder](crates/masu-builder), [OCI service and client](crates/masu-oci), and [Linux launcher](crates/masu-run). Building the launcher requires the libseccomp development package.

[MIT license](LICENSE)
