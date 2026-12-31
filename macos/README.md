# Roka on Apple Silicon

Roka on macOS 15+ uses Apple’s Virtualization.framework to boot a Linux VM on demand. It runs the same rootless engine and Dockerfile builder as Linux. No Docker Desktop or Podman installation is needed.

## Try it

Download and verify the [Roka v0.1.0 Apple Silicon bundle](https://github.com/tako-sh/roka/releases/tag/v0.1.0). Both executables are signed with Developer ID and notarized by Apple. Allow internet access on first launch so Gatekeeper can check the ticket.

```sh
release=https://github.com/tako-sh/roka/releases/download/v0.1.0
bundle=roka-v0.1.0-macos-arm64
curl -fLO "$release/$bundle.tar.gz" &&
curl -fLO "$release/$bundle.tar.gz.sha256" &&
shasum -a 256 -c "$bundle.tar.gz.sha256" &&
tar -xzf "$bundle.tar.gz" &&
cd "$bundle"
```

To verify the GitHub attestation for the entire archive, including the Linux guest, run `gh attestation verify ../roka-v0.1.0-macos-arm64.tar.gz --repo tako-sh/roka` from the extracted directory.

Check that virtualization is supported, run a container and add Roka to your current shell.

```sh
./roka-vm --check
./roka run --rm alpine:latest echo hello
export PATH="$PWD:$PATH"
```

Keep `roka`, `roka-vm` and `guest/` together. From your project, try `roka build . -t demo` and `roka run --rm demo`. Ports published with `-p 8080:80` bind to `127.0.0.1`.

## Machine lifecycle

- `roka machine status` checks the controller without starting it. `roka machine start` boots it ahead of time.
- `roka machine stop` asks Linux to shut down. Remove stopped containers first. Their records are boot-local, so Roka keeps the VM alive while any container or command exists. An empty machine shuts down after five minutes.
- The VM has up to four CPUs and a 2 GiB memory target. After 30 idle seconds with no containers and less than 512 MiB in use, Roka asks the guest to return 1 GiB to macOS. The next command restores the full target. Images and build cache live on a 32 GiB sparse ext4 disk at `~/.roka/data.img`. The OS disk is replaced at boot. Stop the machine before upgrading the bundle. Check `~/.roka/machine.log` for boot errors.

The VM runs ARM64 images. Builds share the selected project folder read-only over VirtioFS while the command runs. Choose a project directory that contains only files you trust the guest to read. Use a Dockerfile inside it. Use `roka save IMAGE -o image.tar` for a host-side OCI archive. Use `roka load -i image.tar -t NAME` to import one. Only a temporary copy of the archive is shared with the guest during import. Direct build exports, host bind mounts, custom store paths and `run --job` require Linux. The VM has its own registry settings. Commands use a private socket and vsock, with no SSH server or network control endpoint.

One guest agent handles concurrent commands and forwarded ports. Builds use a separate process. The runtime forwards connections only to live containers with a matching published port.

## Validation

CI builds the host and guest in parallel. The Mac job runs the host tests on Intel, cross-compiles both executables for Apple Silicon and checks their architecture and ad hoc signatures. The ARM64 job boots Debian under QEMU and checks that the first build can fetch Alpine from Docker Hub, copy a file from a read-only share and read it back in a container. It also builds and runs a local probe. It boots a fresh OS disk with the same data disk and checks the boot ID, stored image, task inventory and ownership of a file in a named volume. On runners with vhost-vsock it also checks concurrent launches, `exec`, port forwarding and cleanup after disconnection. GitHub’s hosted Mac runner lacks nested virtualization. Use an Apple Silicon Mac to test the full bundle.

On a supported Mac with Python 3, run `bash smoke.sh` from the extracted bundle. The test uses a disposable home directory, pulls Alpine, builds a local image, checks archive transfer and binary exec, and verifies that the image and a named volume survive a VM restart. It disconnects a foreground client, reuses localhost:18081 after guest cleanup, checks that repeating `start` preserves a download in progress and verifies shutdown protection. Linux benchmarks exclude VM overhead.

### Test an upgrade and rollback

Verify two trusted archives and extract them into separate directories. Both revisions need named volumes and `image inspect`. From the **new** bundle, pass the directory of the previous bundle.

```sh
bash smoke.sh --previous ../previous/roka-macos-arm64
```

The script checks for distinct revisions and uses one disposable VM home. The previous bundle creates an image and writes a file to a named volume. After shutdown, the new bundle reads both, builds a different image and adds a second file. It restarts and runs the smoke test, then switches back to the previous bundle and checks both images and both files. The script stops the VM between bundles. If it cannot confirm shutdown, it reports the retained home directory for inspection.

For an actual upgrade, back up persistent data and keep the earlier bundle. Stop and remove containers, run `roka machine stop`, then switch to the new bundle as a unit. Returning to the previous bundle uses the same sequence. Switching bundles preserves writes to the data disk. Restoring old application data requires a backup.

## Measure on your Mac

Run `python3 benchmark.py > benchmarks-macos.json` inside the unpacked bundle. Use `--suite timing` or `--suite memory` for a shorter run. The benchmark creates a disposable VM, pulls Alpine, and removes the VM after shutdown.

- `timing_ms` includes first boot, three subsequent boots and 20 warm trials of first output, full run and cleanup, four concurrent runs, exec and a cached 4 MiB copy. All clocks run on the Mac. First output includes the VM bridge and log delivery. Linux startup uses the first clock read in the container.
- `cached_copy_4096_files` and `edited_copy_4096_files` measure a shared VirtioFS tree with 64 directories of 64 files each. Each pair changes an ignored file, then changes eight bytes in a selected file while keeping the timestamp. Both measurements include building and loading the image. The benchmark checks the image ID after each edit and compares the final result with an uncached build. Fixture creation and the final check are outside the timings.
- `memory_mib` samples 0, 1, 10 and 50 sleeping containers, a four-command burst with 50 still running, and the empty VM after the idle reclaim window. Each phase reports five readings, the median and p95. Guest usage is Linux MemTotal minus MemAvailable, including apps. Host RSS covers the controller and helper. The separate VM service RSS is reported only when one new service is identifiable. These figures overlap and should never be added together.

For automated measurements, opt in on the manual macOS workflow on master. The benchmark job runs the packaged smoke test before collecting measurements. It needs a dedicated Apple Silicon runner labelled `roka-bench` with hardware virtualization. Use a disposable runner restricted to trusted workflows. Download `benchmarks-macos` for the JSON. Regular CI builds need no dedicated runner.

### Compare with OrbStack

Start OrbStack and make sure the Docker CLI, Buildx and the local [`orbstack` context](https://docs.orbstack.dev/docker/#docker-context-socket) are available. Close other workloads for a quiet baseline. Run this in the unpacked bundle, or select `orbstack` on the manual workflow with the same setup on the runner.

```sh
python3 benchmark.py --compare orbstack > benchmarks-macos.json
```

The benchmark resolves one Linux ARM64 Alpine 3.22 digest for both engines. It measures Roka first, shuts down its disposable VM, then measures OrbStack. It leaves the active Docker context and OrbStack VM alone. It removes containers and image tags created for the run. The Alpine image and BuildKit cache remain available.

The JSON keeps Roka’s measurements at the top level. `orbstack` includes engine details and samples. `comparison` pairs medians and p95 values for shared workloads.

- `--suite timing` compares first output, complete `run --rm`, `exec`, four concurrent runs and builds including local image loading. The 4,096-file test runs with preserved timestamps and again with changed timestamps (`_fresh_mtime`). After each OrbStack tree build the benchmark reads the edited file from the loaded image outside the timer. If a preserved timestamp leads to stale bytes, `orbstack.validation_errors` reports it and the comparison omits that pair of metrics.
- `--suite memory` compares `MemTotal - MemAvailable` from `/proc/meminfo` inside a sleeping container at 1, 10 and 50 containers and after the burst. This includes other activity visible to the container. It cannot isolate engine overhead or macOS physical memory. Boot, idle VM readings and host RSS remain Roka-only.

### M1 results

The [README timings](../README.md#macos) are from one Apple M1 on macOS 27.2.1. The test used the host and guest built from [`b84d6fb`](https://github.com/tako-sh/roka/commit/b84d6fb4faae5bef44a77e3a58862ab4fd376ad3). OrbStack reported Docker Engine 29.10.2 with no running containers at the start. Both used the same Alpine 3.22 ARM64 image (`sha256:e233f2058b0628266762f745a2c17e623b418e0090f47d223909d1f9a7d4367e`).

The guest waited for its resolver before the untimed image pull, with no fixed pause. The 4,096-file comparison uses edits that changed the timestamp. With timestamps preserved, the image loaded by OrbStack contained stale bytes, so that pair was excluded.

<picture>
  <source media="(max-width: 700px)" srcset="../assets/benchmark-macos-memory-mobile.svg">
  <img src="../assets/benchmark-macos-memory.svg" alt="Visible container memory for Roka and OrbStack with 1, 10 and 50 sleeping containers on Apple M1" width="100%">
</picture>

These are medians of five readings of Linux memory visible inside a container. They include the apps and other VM activity. They don’t measure macOS physical memory or engine overhead alone. Refresh the committed charts from a saved comparison with `python3 macos/readme.py benchmarks-macos.json`.
