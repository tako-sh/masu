# Roka on Apple Silicon

Roka runs a Linux VM through Virtualization.framework on macOS 15 and newer, sharing the same rootless engine and builder as Linux. Install from the [main README](../README.md#install). Keep `roka`, `roka-vm`, and `guest/` together. Published ports bind `127.0.0.1`.

## Machine lifecycle

- `roka machine status|start|stop|reclaim`. Container records belong to the current boot, and an empty machine shuts itself down after five minutes.
- The VM defaults to 4 vCPUs and 2 GiB of RAM. Images and cache live on a sparse 32 GiB ext4 disk at `~/.roka/data.img`. The OS disk starts clean on each boot. Logs go to `~/.roka/machine.log`; measured startup and memory numbers are in the [macOS benchmarks](../benchmarks/README.md#macos).
- ARM64 images run natively. Ask for `linux/amd64` to emulate x86-64. Builds see the selected project read-only over VirtioFS; trust that directory. Use `roka save` and `roka load` for host-side archives. Direct build exports, custom stores, and `run --job` need Linux. The VM keeps its own registry settings and talks to the host over a private socket/vsock channel, with no SSH or network control endpoint.
- Use `roka run -v "$PWD:/src:ro"` or Compose directory binds to see live edits. Mounts are read-write by default, so only share paths outside `~/.roka` that you trust. Bind shares remain visible to the VM until it stops, even after a detached task exits. Build-only shares are read-only and go away with the command.
- Upgrades: back up persistent data, stop containers and the machine, then switch bundles as a unit. The data disk stays put. Restoring old app data is what backups are for.

## Local development

Directory binds pass macOS file events into Linux inotify, including on read-only shares. The guest module ships with the VM. The bridge opens paths without following symlinks and leaves file contents and timestamps alone. Events are best effort: a rename looks like a removal and a creation, and macOS may merge rapid changes.

To let containers reach a service on Mac loopback, keep `roka machine host-access 5432 9000/udp` running. Use `host.docker.internal:5432` for TCP or `host.docker.internal:9000` for UDP. Those ports are reachable by **all containers with external network access** in that VM until the command exits. Nothing is forwarded by default. The guest listener uses the same port number and needs an available unprivileged port.

Embedders can call `roka_oci::host::HostPort::forward` and `HostAccess::serve` over their own private VM transport. `roka_oci::bind_events` provides the Mac watcher and Linux guest event delivery.

## AMD64 images

The guest uses Debian's static QEMU user-mode interpreter for x86-64 Linux programs. A kernel binfmt registration keeps it available in a scratch root filesystem. Image contents don't change. Set `platform: linux/amd64` on a Compose service, or pick it from the CLI:

```sh
roka run --rm --platform linux/amd64 alpine uname -m
roka build --platform linux/amd64 -t demo .
```

Pulls default to ARM64, and an explicit platform also checks cached tags. If you need to keep both architectures of a local build, give them separate tags. Emulation is slower, and software that depends on specific CPU instructions or kernel features may need a native machine.

## Reclaim unused disk blocks

`roka machine reclaim` starts the VM if needed and asks the filesystem to trim the existing data disk. It is safe with live workloads and leaves images, containers, volumes, and disk capacity untouched. The guest reports eligible free space; how much actually returns to the Mac depends on the storage backend and snapshots. If the virtual disk lacks discard support, the command tells you.

## Optional Docker CLI context

Run `roka machine docker` in one terminal to start the VM and listen on a private Unix socket. From another terminal, create the context once and select it per command:

```sh
docker context create roka --docker "host=unix://$HOME/.roka/docker.sock"
docker --context roka ps
```

The [Docker API adapter](../crates/roka-docker/README.md) starts on demand. Ctrl+C closes the Mac socket; containers already running stay in the VM. Use named volumes through Docker and the native Roka CLI for Mac directory binds. The adapter publishes loopback TCP ports from 1024 upward. The Mac updates listeners asynchronously and reports port conflicts in the terminal running `roka machine docker`.