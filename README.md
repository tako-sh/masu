![Roka](assets/readme-banner.webp)

[![CI](https://github.com/tako-sh/roka/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/tako-sh/roka/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/roka.svg)](https://crates.io/crates/roka)

Roka builds OCI images and runs rootless Linux containers from the CLI or a Rust library. It runs natively on Linux, and inside a small Linux VM on Apple Silicon.

## Install

```sh
curl -fsSL https://github.com/tako-sh/roka/releases/latest/download/install.sh | sh

# Or using mise
mise use -g packslip:tako-sh/roka
```

On Linux, the install script runs `roka system install` to set up the per-user systemd services. If you install with mise, run that once yourself.

## Quick start

```sh
roka run --rm alpine:latest echo hello
roka build . -t app
roka run --rm -p 8080:80 app
```

Preview a Compose change with `roka compose plan`, then apply it with `roka compose up -d --build --wait`. Need to catch up on output? `roka compose logs --since 10m --timestamps` prints the recent lines. The [Compose guide and Rust API](crates/roka-compose/README.md) lists supported settings and examples.

Already have images or volumes elsewhere? [Import them](docs/import.md) from Docker or OrbStack, or [point the Docker CLI at Roka](crates/roka-docker/README.md).

On [Linux](systemd/README.md#published-ports-and-host-access), publish UDP ports with `-p 5353:53/udp` and configure `host.docker.internal` with `ROKA_HOST_GATEWAY`. On [Apple Silicon](macos/README.md), `roka machine host-access 5432` lets containers reach a Mac database, and `--platform linux/amd64` runs x86-64 images under emulation.

## Local domains

Published web containers get a local URL automatically: `http://<container>.localhost:8088` while you use the CLI or Docker adapter. Compose service `api` in project `shop` becomes `http://api.shop.localhost:8088`. Roka checks common web ports first and probes other candidates with an HTTP HEAD request. The gateway shuts down when no published containers are left. Rust libraries (`roka-oci` and `roka-compose`) do not start it on their own.

Run `roka portless` once (it asks for sudo) to install a local CA, `.test` DNS and port forwarding for trusted `https://<container>.test` URLs. The automatic gateway switches to `.test` once that is in place. `--dry-run` prints the setup script, and `--uninstall` removes it. Use the `dev.roka.port` and `dev.roka.domain` labels to pick a port, skip discovery or add names.

Need to show something to another device? `roka run --mdns` and `roka compose up --mdns` share the published HTTP services from that attached session over mDNS at `https://<name>.local:8443`. Add `--mdns=192.168.1.20` to choose a private interface. Roka prints the LAN CA QR code while attached and stops sharing when you exit.

## Embed in Rust

Use [roka-compose](https://docs.rs/roka-compose) to read Compose files, [roka-builder](https://docs.rs/roka-builder) to build images, and [roka-oci](https://docs.rs/roka-oci) to run and monitor containers. None of them need the Roka CLI.

To start a project and wait until it is ready on Linux, add `roka-compose = "0.3"` and Tokio with the `full` feature. The local Roka supervisor must be running.

```rust
use roka_compose::{Project, UpOptions};

#[tokio::main]
async fn main() -> roka_compose::Result<()> {
    let project = Project::load("compose.yaml")?;
    let plan = project.plan()?;
    let options = UpOptions { wait: true, ..Default::default() };
    for container in plan.up(options).await? {
        println!("{} is {}", container.name, container.state);
    }
    Ok(())
}
```

## Features

|                              |    Roka    |       Docker        |   Podman   |  OrbStack   |
| ---------------------------- | :--------: | :-----------------: | :--------: | :---------: |
| Native Linux                 |     ✅     |         ✅          |     ✅     |     ❌      |
| Rust embedding               |     ✅     |         ❌          |     ❌     |     ❌      |
| Apple Silicon macOS          |     ✅     |         ✅          |     ✅     |     ✅      |
| Rootless on Linux            |     ✅     |      Optional       |     ✅     |      —      |
| Dockerfile builds            |     ✅     |         ✅          |     ✅     |     ✅      |
| Multi-platform images        | Push only  |         ✅          |     ✅     |     ✅      |
| Compose                      |  [Partial](crates/roka-compose/README.md#compatibility)  |         ✅          |     ✅     |     ✅      |
| Docker Engine API            | [Partial](crates/roka-docker/README.md) | ✅ | Partial | ✅ |
| Kubernetes                   |     ❌     |       Desktop       |  Partial   |     ✅      |
| GUI                          |     ❌     |       Desktop       |  Desktop   |     ✅      |
| Bind mounts                  | Directories |        ✅          |     ✅     |     ✅      |
| Named networks and volumes   |     ✅     |         ✅          |     ✅     |     ✅      |
| OCI export and registry push |     ✅     |         ✅          |     ✅     |     ✅      |
| License                      |    MIT     | Apache-2.0 (Engine) | Apache-2.0 | Proprietary |

## Performance

Tables show medians. Lower is better.

### Linux

Warm startup, `run --rm`, and `exec` take milliseconds. Each figure comes from 72 samples per engine across three GitHub-hosted Ubuntu VMs. HTTP readiness, parallel runs, throughput, storage, and container density were measured in the same run.

| Measurement | Roka | Podman | Docker |
| --- | ---: | ---: | ---: |
| Startup (ms) | 6.8 | 85.8 | 139.8 |
| `run --rm` (ms) | 8.6 | 110.5 | 216.0 |
| `exec` (ms) | 4.7 | 102.4 | 50.9 |
| HTTP ready (ms) | 8.5 | 91.1 | 163.9 |
| Four parallel runs (ms) | 18.9 | 276.0 | 463.5 |
| 200 MiB stdout (ms) | 751.1 | 1,193.9 | 8,941.5 |
| Start 20 containers (ms) | 128.2 | 1,868.0 | 2,923.4 |

Build times are in milliseconds. The first two builds copy and checksum a 4 MiB file. The third copies 8,192 small files and runs five filesystem steps with the build cache disabled.

| Measurement | Roka | Podman | Docker |
| --- | ---: | ---: | ---: |
| Cached build (ms) | 18.2 | 355.7 | 201.8 |
| Uncached build (ms) | 63.4 | 672.8 | 514.8 |
| 8,192-file build, uncached (ms) | 793.9 | 3,413.0 | 3,570.9 |

Named-volume timings are in milliseconds. Writes use `dd conv=fsync`, so host storage writeback latency can show up in the result.

| Measurement | Roka | Podman | Docker |
| --- | ---: | ---: | ---: |
| 512 MiB volume write (ms) | 2,035.5 | 2,520.2 | 2,230.7 |
| 512 MiB volume read (ms) | 41.0 | 146.1 | 257.9 |

Engine memory (PSS) in MiB with 1, 10, and 50 sleeping containers, across three VMs per engine. Application memory is not counted.

| Measurement | Roka | Podman | Docker |
| --- | ---: | ---: | ---: |
| Engine PSS, 1 container (MiB) | 13.8 | 17.4 | 159.3 |
| Engine PSS, 10 containers (MiB) | 14.0 | 164.5 | 185.0 |
| Engine PSS, 50 containers (MiB) | 14.7 | 815.7 | 340.6 |

Roka and Podman ran rootless. Docker ran as root.

[Methodology](benchmarks/README.md#linux) · [GitHub Actions run](https://github.com/tako-sh/roka/actions/runs/53230351592) · [Results at `e1e8a66`](benchmarks/results/linux-amd64-e1e8a66.json)

### macOS

Roka, OrbStack, and Docker Desktop shared the same Apple M1 Pro. Timing figures use 20 samples with the VM already running and the image pulled, except warm pull (5 samples), bulk stdout, storage, and container density (one warmup and three measured trials). The Roka VM took a median of 2.83 s to start.

| Measurement | Roka | OrbStack | Docker Desktop |
| --- | ---: | ---: | ---: |
| First output (ms) | 7.5 | 92.8 | 83.5 |
| `run --rm` (ms) | 8.4 | 123.3 | 146.0 |
| `exec` (ms) | 6.7 | 25.1 | 54.9 |
| Four parallel runs (ms) | 13.6 | 231.1 | 286.5 |
| Warm pull (ms) | 6.0 | 1,177.6 | 623.3 |
| 200 MiB stdout (ms) | 815.8 | 2,436.6 | 1,419.2 |
| Start 20 containers (ms) | 264.6 | 1,939.6 | 1,992.8 |

Build times are in milliseconds for a cached 4 MiB file, a cached directory of 4,096 files, and a rebuild after editing one file. Editing changed both the contents and the timestamp.

| Measurement | Roka | OrbStack | Docker Desktop |
| --- | ---: | ---: | ---: |
| Cached 4 MiB build (ms) | 11.9 | 190.7 | 139.0 |
| Cached 4,096-file build (ms) | 253.9 | 252.2 | 209.5 |
| One file edited out of 4,096 (ms) | 551.7 | 480.3 | 465.2 |

Named-volume timings are in milliseconds. Writes use `dd conv=fsync` and can pick up host storage writeback latency.

| Measurement | Roka | OrbStack | Docker Desktop |
| --- | ---: | ---: | ---: |
| 512 MiB volume write (ms) | 5,316.3 | 408.8 | 937.0 |
| 512 MiB volume read (ms) | 34.8 | 139.3 | 184.6 |

Linux guest memory in MiB with 1, 10, and 50 sleeping containers. These readings cover all guest activity. The VMs had different memory limits, and macOS host memory is not included.

| Measurement | Roka | OrbStack | Docker Desktop |
| --- | ---: | ---: | ---: |
| Guest memory, 1 container (MiB) | 150.0 | 204.0 | 366.3 |
| Guest memory, 10 containers (MiB) | 156.8 | 216.6 | 478.2 |
| Guest memory, 50 containers (MiB) | 186.7 | 273.1 | 862.7 |

[Methodology](benchmarks/README.md#m1-results) · [Run it yourself](benchmarks/README.md#measure-on-your-mac) · [Raw results at `12ef945`](benchmarks/results/macos-m1-12ef945.json)

## License

[MIT](LICENSE)