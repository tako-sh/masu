![Roka](assets/readme-banner.webp)

[![CI](https://github.com/tako-sh/roka/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/tako-sh/roka/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/roka.svg)](https://crates.io/crates/roka)

Build OCI images and run rootless Linux containers from the CLI or a Rust application. Runs natively on Linux and in a lightweight Linux VM on Apple Silicon.

## Install

```sh
curl -fsSL https://github.com/tako-sh/roka/releases/latest/download/install.sh | sh

# Or using mise
mise use -g github:tako-sh/roka
```

On Linux, the install script runs `roka system install` to set up the per-user systemd services. With mise, run it once yourself.

## Quick start

```sh
roka run --rm alpine:latest echo hello
roka build . -t app
roka run --rm -p 8080:80 app
```

## Features

|                              |    Roka    |       Docker        |   Podman   |  OrbStack   |
| ---------------------------- | :--------: | :-----------------: | :--------: | :---------: |
| Native Linux                 |     ✅     |         ✅          |     ✅     |     ❌      |
| Rust embedding               |     ✅     |         ❌          |     ❌     |     ❌      |
| Apple Silicon macOS          |     ✅     |         ✅          |     ✅     |     ✅      |
| Rootless on Linux            |     ✅     |      Optional       |     ✅     |      —      |
| Dockerfile builds            |   Mostly   |         ✅          |     ✅     |     ✅      |
| Multi-platform images        | Push only  |         ✅          |     ✅     |     ✅      |
| Compose                      |     ❌     |         ✅          |     ✅     |     ✅      |
| Kubernetes                   |     ❌     |       Desktop       |  Partial   |     ✅      |
| GUI                          |     ❌     |       Desktop       |  Desktop   |     ✅      |
| Bind mounts                  | Linux only |         ✅          |     ✅     |     ✅      |
| Named networks and volumes   |     ✅     |         ✅          |     ✅     |     ✅      |
| OCI export and registry push |     ✅     |         ✅          |     ✅     |     ✅      |
| License                      |    MIT     | Apache-2.0 (Engine) | Apache-2.0 | Proprietary |

## Performance

### Linux

Median latency in milliseconds for warm startup, `run --rm` and `exec` across 72 samples and 3 Linux VMs. Lower is better; ratios are vs Roka.

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-speed-mobile.svg">
  <img src="assets/benchmark-speed.svg" alt="Warm startup, run --rm and exec latency for Roka, Podman and Docker" width="100%">
</picture>

Engine memory (PSS) in MiB with 1, 10 and 50 sleeping containers across 3 Linux VMs, excluding applications. Lower is better; ratios are vs Roka.

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-memory-mobile.svg">
  <img src="assets/benchmark-memory.svg" alt="Engine memory with 1, 10 and 50 sleeping containers, excluding applications" width="100%">
</picture>

Rootless Roka and Podman compared with rootful Docker. [Methodology](benchmarks) · [Run at `63a7cd9`](https://github.com/tako-sh/roka/actions/runs/52786483945)

### macOS

Median latency in milliseconds over 20 samples on Apple M1 for warm startup, `run --rm`, `exec` and four parallel runs. Lower is better; ratios are vs Roka.

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-macos-speed-mobile.svg">
  <img src="assets/benchmark-macos-speed.svg" alt="Warm startup, run --rm, exec and four parallel runs latency for Roka and OrbStack on Apple M1" width="100%">
</picture>

[Setup and results](benchmarks/README.md#m1-results) · [Run it yourself](benchmarks/README.md#compare-with-orbstack)

## License

[MIT](LICENSE)
