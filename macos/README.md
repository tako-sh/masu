# Apple Silicon preview

Masu on macOS 15+ uses Apple’s Virtualization.framework to boot a Linux VM on demand. It runs the same rootless engine and Dockerfile builder as Linux. No Docker Desktop or Podman installation is needed.

## Try it

Download the `masu-macos-arm64` artifact from a successful [macOS preview run](https://github.com/tako-sh/masu/actions/workflows/macos.yml). These are temporary CI builds with an ad hoc signature. The regular release and Cargo install still target Linux.

```sh
gh run download RUN_ID --repo tako-sh/masu -n masu-macos-arm64
shasum -a 256 -c masu-macos-arm64.tar.gz.sha256
tar xzf masu-macos-arm64.tar.gz
cd masu-macos-arm64
./masu-vm --check
./masu run --rm alpine:latest echo hello
export PATH="$PWD:$PATH"
```

Keep `masu`, `masu-vm` and `guest/` together. From your project, try `masu build . -t demo` and `masu run --rm demo`. Ports published with `-p 8080:80` bind to `127.0.0.1`.

## Machine lifecycle

- `masu machine status` checks the controller without starting it. `masu machine start` boots it ahead of time.
- `masu machine stop` asks Linux to shut down. Remove stopped containers first. Their records are boot-local, so Masu keeps the VM alive while any container or command exists. An empty machine shuts down after five minutes.
- The VM has up to four CPUs and 2 GiB of RAM. Images and build cache live on a 32 GiB sparse ext4 disk at `~/.masu/data.img`. The OS disk is replaced at boot. Stop the machine before upgrading the bundle. Check `~/.masu/machine.log` for boot errors.

The preview runs ARM64 images. Builds share the selected project folder read-only over VirtioFS while the command runs. Choose a project directory that contains only files you trust the guest to read. Use a Dockerfile inside it. Host-side archive exports and custom store paths are unavailable. The VM has its own registry settings. Commands use a private socket and vsock, with no SSH server or network control endpoint.

One guest agent handles concurrent commands and forwarded ports. Builds use a separate process. The runtime forwards connections only to live containers with a matching published port.

## Validation

The [manual workflow](https://github.com/tako-sh/masu/actions/workflows/macos.yml) builds both halves. The Mac job runs the host tests, cross-compiles both executables for ARM64 with the Apple SDK and checks their ad hoc signatures. The ARM64 job boots Debian under QEMU and builds and runs a probe from a read-only shared directory. On runners with vhost-vsock it also checks concurrent launches, `exec`, port forwarding and cleanup after disconnection. GitHub’s hosted Mac runner lacks nested virtualization, so an actual Apple Silicon boot still needs hardware validation.

On a supported Mac, run `bash smoke.sh` from the extracted bundle. The test uses a disposable home directory, pulls Alpine, builds a local image, checks persistence across a reboot, serves a file on localhost:18081, and verifies shutdown protection. Linux benchmarks exclude VM overhead.

## Measure on your Mac

From the extracted bundle, run `python3 benchmark.py > mac.json`. The benchmark sets up a separate VM in a temporary home, pulls Alpine and measures first boot, three subsequent boots and 20 warm trials per command. It removes the VM after shutdown. Each result includes the raw samples, median and p95 in milliseconds.

The Mac clock measures CLI launch to the first byte of output and to exit after cleanup. This includes the VM bridge and log delivery. Linux measures startup inside the container, so compare Mac runs on the same machine. The four-container burst, `exec` and cached 4 MiB `COPY` also use the Mac clock. Pull time is excluded.
