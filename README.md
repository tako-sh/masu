![Roka](assets/readme-banner.webp)

[![CI](https://github.com/tako-sh/roka/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/tako-sh/roka/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/roka.svg)](https://crates.io/crates/roka)

Build OCI images and run rootless Linux containers from the command line or a Rust application. Roka runs natively on Linux and starts a lightweight Linux VM on Apple Silicon.

## Install

[Linux amd64 and arm64](systemd/README.md) · [macOS 15+ on Apple Silicon](macos/README.md#try-it) · [Downloads](https://github.com/tako-sh/roka/releases/latest)

```sh
roka run --rm alpine:latest echo hello
roka build . -t app
roka run --rm -p 8080:80 app
```

[CLI guide](docs/cli.md) · [Dockerfile support](docs/compatibility.md) · [Security](SECURITY.md)

## Performance

### Linux

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-speed-mobile.svg">
  <img src="assets/benchmark-speed.svg" alt="Warm startup, run --rm and exec latency for Roka, Podman and Docker" width="100%">
</picture>

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-memory-mobile.svg">
  <img src="assets/benchmark-memory.svg" alt="Engine memory with 1, 10 and 50 sleeping containers, excluding applications" width="100%">
</picture>

Roka and Podman ran rootless. Docker ran as root. [Methodology](benchmarks) · [Run at `63a7cd9`](https://github.com/tako-sh/roka/actions/runs/52786483945)

### macOS

Apple M1 · 20 warm trials · median latency in milliseconds

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-macos-speed-mobile.svg">
  <img src="assets/benchmark-macos-speed.svg" alt="Warm startup, run --rm, exec and four parallel runs latency for Roka and OrbStack on Apple M1" width="100%">
</picture>

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-macos-copy-mobile.svg">
  <img src="assets/benchmark-macos-copy.svg" alt="Cached COPY and edited 4,096-file build latency for Roka and OrbStack on Apple M1" width="100%">
</picture>

Both engines used the same Alpine image. VM boot and image pulls are excluded. [Setup, memory and validation](macos/README.md#m1-results) · [Run it yourself](macos/README.md#compare-with-orbstack)

## Build from Rust

Use `roka-builder` to package a static Linux binary and `roka-oci` to run it as a recorded job. Pass a [connected supervisor](docs/embedding.md#select-a-supervisor) and a unique job name. No Dockerfile or registry is needed.

```rust
use roka_builder::{ImageBuilder, LayerBuilder};
use roka_oci::client::{ExitStatus, Instance};
use roka_oci::service::Service;

async fn report(runtime: &Instance, name: &str) -> Result<ExitStatus, Box<dyn std::error::Error>> {
    let image = ImageBuilder::new()
        .layer(LayerBuilder::new().file("bin/report", "/report", 0o755))
        .entrypoint(["/report"])
        .build().await?;
    let (layout, digest) = image.runtime_layout()?;
    let image_id = runtime.import_layout(layout.path(), &digest, &image.config_id).await?;
    let mut job = Service::new(&image_id, Some(name));
    job.job = true;
    let id = runtime.run(job).await?;
    let status = runtime.wait_status(&id).await?;
    runtime.remove_stopped(&id).await?;
    Ok(status)
}
```

[Embedding guide](docs/embedding.md) · [Builder](https://docs.rs/roka-builder) · [Runtime client](https://docs.rs/roka-oci) · [MIT license](LICENSE)
