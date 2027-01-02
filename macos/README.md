# Roka on Apple Silicon

Runs a Linux VM via Virtualization.framework on macOS 15+, sharing the rootless engine and builder. Install from the [main README](../README.md#install); keep `roka`, `roka-vm` and `guest/` together. Published ports bind `127.0.0.1`.

## Machine lifecycle

- `roka machine status|start|stop|reclaim`. Container records are boot-local; an empty machine shuts down after five minutes.
- The VM uses up to 4 vCPUs by default and has 2 GiB of RAM. Images and cache live on a 32 GiB sparse ext4 disk at `~/.roka/data.img`. The OS disk resets at boot. See `~/.roka/machine.log` for logs and [macOS benchmarks](../benchmarks/README.md#macos) for measured startup and memory use.
- Runs ARM64 images natively. Request `linux/amd64` for emulated x86-64 images. Builds share the selected project read-only over VirtioFS; trust that directory. Use `roka save`/`roka load` for host-side archives. Direct build exports, custom stores and `run --job` require Linux. The VM has its own registry settings and uses a private socket/vsock with no SSH or network control endpoint.
- Use `roka run -v "$PWD:/src:ro"` or Compose directory binds to see live edits. The default is read-write. Share only trusted paths outside `~/.roka`. Bind shares stay available to the VM until it stops, including after a detached task exits. Build-only shares are read-only and end with the command.
- Upgrade: back up persistent data, stop containers and the machine, then switch bundles as a unit. The data disk persists; restoring old app data needs a backup.

## Local development

Directory binds forward macOS file events to Linux inotify, including on read-only shares. The guest module ships with the VM. The bridge opens paths without following symlinks and leaves file contents and times alone. Events are best effort. Renames appear as removal and creation, and macOS may coalesce rapid changes.

To let containers connect to a service on Mac loopback, keep `roka machine host-access 5432 9000/udp` running. Use `host.docker.internal:5432` for TCP or `host.docker.internal:9000` for UDP. These ports are available to **all containers with external network access** in that VM until the command exits. No ports are forwarded by default. The guest listener uses the same port number and needs an available unprivileged port.

Embedders can use `roka_oci::host::HostPort::forward` and `HostAccess::serve` over their own private VM transport. `roka_oci::bind_events` provides the Mac watcher and Linux guest event delivery.

## AMD64 images

The guest uses Debian's static QEMU user-mode interpreter for x86-64 Linux programs. A kernel binfmt registration keeps it available in a scratch root filesystem. Image contents are unchanged. Use `platform: linux/amd64` on a Compose service or select it from the CLI.

```sh
roka run --rm --platform linux/amd64 alpine uname -m
roka build --platform linux/amd64 -t demo .
```

Pulls default to ARM64. An explicit platform also checks cached tags. If you need to keep both architectures of a local build, use distinct tags. Emulation can be slower and software relying on specific CPU instructions or kernel features may require a native machine.

## Reclaim unused disk blocks

`roka machine reclaim` starts the VM if needed and requests a filesystem trim of the existing data disk. This is safe with live workloads. It leaves images, containers, volumes and disk capacity intact. The number reported by the guest is eligible free space, and the amount actually returned to the Mac depends on the storage backend and snapshots. If the virtual disk lacks discard support the command reports an error.

## Optional Docker CLI context

Run `roka machine docker` in a terminal to start the VM and listen on a private Unix socket. In another terminal, create the context once and select it per command.

```sh
docker context create roka --docker "host=unix://$HOME/.roka/docker.sock"
docker --context roka ps
```

The [Docker API adapter](../crates/roka-docker/README.md) starts on demand. Ctrl+C closes the Mac socket. Running containers remain in the VM. Use named volumes through Docker and the native Roka CLI for Mac directory binds. The adapter supports loopback TCP publishing on ports 1024 and above. The Mac updates listeners asynchronously and reports any port conflicts in the terminal running `roka machine docker`.
