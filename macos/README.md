# Roka on Apple Silicon

Runs a Linux VM via Virtualization.framework on macOS 15+, sharing the rootless engine and builder. Install from the [main README](../README.md#install); keep `roka`, `roka-vm` and `guest/` together. Published ports bind `127.0.0.1`.

## Machine lifecycle

- `roka machine status|start|stop`. Container records are boot-local; an empty machine shuts down after five minutes.
- The VM uses up to 4 vCPUs by default and has 2 GiB of RAM. Images and cache live on a 32 GiB sparse ext4 disk at `~/.roka/data.img`. The OS disk resets at boot. See `~/.roka/machine.log` for logs and [macOS benchmarks](../benchmarks/README.md#macos) for measured startup and memory use.
- Runs ARM64 images. Builds share the selected project read-only over VirtioFS; trust that directory. Use `roka save`/`roka load` for host-side archives. Direct build exports, custom stores and `run --job` require Linux. The VM has its own registry settings and uses a private socket/vsock with no SSH or network control endpoint.
- Use `roka run -v "$PWD:/src:ro"` or Compose directory binds to see live edits. The default is read-write. Share only trusted paths outside `~/.roka`. Bind shares stay available to the VM until it stops, including after a detached task exits. Build-only shares are read-only and end with the command.
- Upgrade: back up persistent data, stop containers and the machine, then switch bundles as a unit. The data disk persists; restoring old app data needs a backup.
