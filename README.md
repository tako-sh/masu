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

For a project with a Compose file, run `roka compose up -d --build --wait`. See the [Compose guide and Rust API](crates/roka-compose/README.md) for supported settings and examples.

## Health, events and resources

```sh
roka health web         # current task state, health, start time and restart count
roka events web         # initial snapshot and live changes as JSON lines
roka stats web worker   # one JSON sample keyed by task ID
roka stats              # sample all running tasks
```

The [Rust client](crates/roka-oci/src/observe.rs) uses the supervisor socket directly.
Use a full task ID to keep tracking the same container when names are reused.
`client::health` reads the command health check. `client::probe_tcp` and
`client::probe_http` test the target behind a published port once. HTTP probes
support HEAD or GET, status policies and an optional echoed request header.
Roka keeps these requests out of task records and events.

`client::watch` returns the snapshot and a bounded stream of changes. Removal
ends the stream. A lost connection or a slow consumer can cause a gap. Subscribe
again for a fresh snapshot. `wait_for` can require a stable interval and fails
on a gap or restart. `Ready` accepts running tasks without checks, `Healthy`
requires a passing check, and `Completed` requires a zero exit code.

`client::stats` reports cumulative CPU time, block I/O, network bytes and OOM
kills, plus current memory, its limit and process count. Sample twice and use
`cpu_millis_since` to get average CPU use in millicores. One core is 1000.
Unavailable counters and unbounded memory limits are null. Stopped or missing
tasks are omitted. Use the matching client and supervisor together (protocol 3).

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
| Kubernetes                   |     ❌     |       Desktop       |  Partial   |     ✅      |
| GUI                          |     ❌     |       Desktop       |  Desktop   |     ✅      |
| Bind mounts                  | Linux only |         ✅          |     ✅     |     ✅      |
| Named networks and volumes   |     ✅     |         ✅          |     ✅     |     ✅      |
| OCI export and registry push |     ✅     |         ✅          |     ✅     |     ✅      |
| License                      |    MIT     | Apache-2.0 (Engine) | Apache-2.0 | Proprietary |

## Performance

The charts show medians with Roka as the 1× baseline. Lower is better.

### Linux

Warm startup, `run --rm` and `exec` in milliseconds across 72 samples per engine on three GitHub-hosted Ubuntu VMs.

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-speed-mobile.svg">
  <img src="assets/benchmark-speed.svg" alt="Warm startup, run --rm and exec latency for Roka, Podman and Docker" width="100%">
</picture>

Build time in milliseconds. The first two builds copy and checksum a 4 MiB file. The third copies 8,192 small files and runs five filesystem steps with the build cache disabled.

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-build-mobile.svg">
  <img src="assets/benchmark-build.svg" alt="The 8,192-file build took 852.9 ms with Roka, 3,807.9 ms with Podman and 3,666.1 ms with Docker." width="100%">
</picture>

Engine memory (PSS) in MiB with 1, 10 and 50 sleeping containers on three VMs per engine. These readings exclude application memory.

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-memory-mobile.svg">
  <img src="assets/benchmark-memory.svg" alt="Engine memory with 1, 10 and 50 sleeping containers, excluding applications" width="100%">
</picture>

Roka and Podman ran rootless. Docker ran as root.

[Methodology](benchmarks/README.md#linux) · [GitHub Actions run](https://github.com/tako-sh/roka/actions/runs/52959653057) · [Results at `0a63689`](benchmarks/results/linux-amd64-0a63689.json)

### macOS

Roka, OrbStack and Docker Desktop ran on the same Apple M1 Pro. Each timing uses 20 samples with the VM running and the image already pulled. The Roka VM itself took a median of 2.51 s to start.

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-macos-speed-mobile.svg">
  <img src="assets/benchmark-macos-speed.svg" alt="Median time to first output was 7.8 ms for Roka, 97.4 ms for OrbStack and 84.3 ms for Docker Desktop." width="100%">
</picture>

Build time in milliseconds for a cached 4 MiB file, a cached directory of 4,096 files and a rebuild after editing one file. The edit changed the file’s contents and timestamp.

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-macos-build-mobile.svg">
  <img src="assets/benchmark-macos-build.svg" alt="Rebuilding after one edit took 597.9 ms for Roka, 553.4 ms for OrbStack and 475.9 ms for Docker Desktop." width="100%">
</picture>

Linux guest memory in MiB with 1, 10 and 50 sleeping containers. These readings include all guest activity. The VMs had different memory limits, and the test excludes macOS host memory.

<picture>
  <source media="(max-width: 700px)" srcset="assets/benchmark-macos-memory-mobile.svg">
  <img src="assets/benchmark-macos-memory.svg" alt="With 50 containers, Roka reported 183.9 MiB, OrbStack 527.4 MiB and Docker Desktop 840.6 MiB of guest memory." width="100%">
</picture>

[Methodology](benchmarks/README.md#m1-results) · [Run it yourself](benchmarks/README.md#measure-on-your-mac) · [Raw results at `0a63689`](benchmarks/results/macos-m1-0a63689.json)

## License

[MIT](LICENSE)
