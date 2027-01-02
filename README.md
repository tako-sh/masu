![Roka](assets/readme-banner.webp)

[![CI](https://github.com/tako-sh/roka/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/tako-sh/roka/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/roka.svg)](https://crates.io/crates/roka)

Build OCI images and run rootless Linux containers from the CLI or a Rust application. Runs natively on Linux and in a lightweight Linux VM on Apple Silicon.

## Install

```sh
curl -fsSL https://github.com/tako-sh/roka/releases/latest/download/install.sh | sh

# Or using mise
mise use -g packslip:tako-sh/roka
```

On Linux, the install script runs `roka system install` to set up the per-user systemd services. With mise, run it once yourself.

## Quick start

```sh
roka run --rm alpine:latest echo hello
roka build . -t app
roka run --rm -p 8080:80 app
```

Preview changes with `roka compose plan`, then run `roka compose up -d --build --wait`. Read recent output with `roka compose logs --since 10m --timestamps`. See the [Compose guide and Rust API](crates/roka-compose/README.md) for supported settings and examples.

You can [import images and volumes](docs/import.md) from Docker or OrbStack, or [point the Docker CLI at Roka](crates/roka-docker/README.md). Run `roka desktop` to manage containers in a window with Python 3 and Tk.

On [Linux](systemd/README.md#published-ports-and-host-access), publish UDP ports with `-p 5353:53/udp` and configure `host.docker.internal` with `ROKA_HOST_GATEWAY`. On [Apple Silicon](macos/README.md), use `roka machine host-access 5432` to reach a Mac database from containers and `--platform linux/amd64` for emulation.

## Local domains

Run `roka domain serve` and open [roka.localhost:8088](http://roka.localhost:8088) for links to published web services. The Compose service `api` in project `shop` gets `http://api.shop.localhost:8088`. Select a container and its internal port with `roka domain serve web:80`. Add `--mdns` to share named containers on the LAN at `https://web.local:8443` and show the certificate QR code.

For `https://web.test`, stop the gateway, run `roka domain setup` once (uses sudo), then restart it. This installs a local CA, a `.test` resolver and port forwarding. Use `--dry-run` to preview or `--remove` to uninstall.

## Embed in Rust

Use [roka-compose](https://docs.rs/roka-compose) to read Compose files, [roka-builder](https://docs.rs/roka-builder) to build images, and [roka-oci](https://docs.rs/roka-oci) to run and monitor containers. The libraries work without the Roka CLI.

To start a project and wait for readiness on Linux, add `roka-compose = "0.2"` and Tokio with the `full` feature. The local Roka supervisor must be running.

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
| GUI                          |  Optional  |       Desktop       |  Desktop   |     ✅      |
| Bind mounts                  | Directories |        ✅          |     ✅     |     ✅      |
| Named networks and volumes   |     ✅     |         ✅          |     ✅     |     ✅      |
| OCI export and registry push |     ✅     |         ✅          |     ✅     |     ✅      |
| License                      |    MIT     | Apache-2.0 (Engine) | Apache-2.0 | Proprietary |

## Performance

Tables show medians. Lower is better.

### Linux

Warm startup, `run --rm` and `exec` in milliseconds across 72 samples per engine on three GitHub-hosted Ubuntu VMs.

| Measurement | Roka | Podman | Docker |
| --- | ---: | ---: | ---: |
| Startup (ms) | 6.3 | 88.3 | 143.6 |
| `run --rm` (ms) | 11.5 | 119.2 | 239.3 |
| `exec` (ms) | 4.2 | 109.1 | 46.4 |

Build time in milliseconds. The first two builds copy and checksum a 4 MiB file. The third copies 8,192 small files and runs five filesystem steps with the build cache disabled.

| Measurement | Roka | Podman | Docker |
| --- | ---: | ---: | ---: |
| Cached build (ms) | 17.2 | 373.6 | 227.7 |
| Uncached build (ms) | 78.7 | 734.9 | 688.0 |
| 8,192-file build, uncached (ms) | 852.9 | 3,807.9 | 3,666.1 |

Engine memory (PSS) in MiB with 1, 10 and 50 sleeping containers on three VMs per engine. These readings exclude application memory.

| Measurement | Roka | Podman | Docker |
| --- | ---: | ---: | ---: |
| Engine PSS, 1 container (MiB) | 8.4 | 17.4 | 145.6 |
| Engine PSS, 10 containers (MiB) | 8.6 | 164.5 | 186.7 |
| Engine PSS, 50 containers (MiB) | 9.2 | 815.7 | 341.8 |

Roka and Podman ran rootless. Docker ran as root.

[Methodology](benchmarks/README.md#linux) · [GitHub Actions run](https://github.com/tako-sh/roka/actions/runs/52959653057) · [Results at `0a63689`](benchmarks/results/linux-amd64-0a63689.json)

### macOS

Roka, OrbStack and Docker Desktop ran on the same Apple M1 Pro. Each timing uses 20 samples with the VM running and the image already pulled, except warm pull (5 samples), bulk stdout, storage, and container density (one warmup and three measured trials). The Roka VM itself took a median of 2.83 s to start.

| Measurement | Roka | OrbStack | Docker Desktop |
| --- | ---: | ---: | ---: |
| First output (ms) | 7.5 | 92.8 | 83.5 |
| `run --rm` (ms) | 8.4 | 123.3 | 146.0 |
| `exec` (ms) | 6.7 | 25.1 | 54.9 |
| Four parallel runs (ms) | 13.6 | 231.1 | 286.5 |
| Warm pull (ms) | 6.0 | 1,177.6 | 623.3 |
| 200 MiB stdout (ms) | 815.8 | 2,436.6 | 1,419.2 |
| Start 20 containers (ms) | 264.6 | 1,939.6 | 1,992.8 |

Build time in milliseconds for a cached 4 MiB file, a cached directory of 4,096 files and a rebuild after editing one file. The edit changed the file’s contents and timestamp.

| Measurement | Roka | OrbStack | Docker Desktop |
| --- | ---: | ---: | ---: |
| Cached 4 MiB build (ms) | 11.9 | 190.7 | 139.0 |
| Cached 4,096-file build (ms) | 253.9 | 252.2 | 209.5 |
| One file edited out of 4,096 (ms) | 551.7 | 480.3 | 465.2 |

Named-volume storage in milliseconds. Writes use `dd conv=fsync` and can be dominated by host storage writeback latency.

| Measurement | Roka | OrbStack | Docker Desktop |
| --- | ---: | ---: | ---: |
| 512 MiB volume write (ms) | 5,316.3 | 408.8 | 937.0 |
| 512 MiB volume read (ms) | 34.8 | 139.3 | 184.6 |

Linux guest memory in MiB with 1, 10 and 50 sleeping containers. These readings include all guest activity. The VMs had different memory limits, and the test excludes macOS host memory.

| Measurement | Roka | OrbStack | Docker Desktop |
| --- | ---: | ---: | ---: |
| Guest memory, 1 container (MiB) | 150.0 | 204.0 | 366.3 |
| Guest memory, 10 containers (MiB) | 156.8 | 216.6 | 478.2 |
| Guest memory, 50 containers (MiB) | 186.7 | 273.1 | 862.7 |

[Methodology](benchmarks/README.md#m1-results) · [Run it yourself](benchmarks/README.md#measure-on-your-mac) · [Raw results at `12ef945`](benchmarks/results/macos-m1-12ef945.json)

## License

[MIT](LICENSE)
