# Benchmarks

Compare medians within each row. Lower is better. A dash means we didn’t measure that combination. N/A means the engine is unavailable on that host.

| Platform | Measurement | Roka | Docker | Podman | OrbStack |
| --- | --- | ---: | ---: | ---: | ---: |
| Linux | Startup (ms) | 5.9 | 110.8 | 75.6 | N/A |
| Linux | `run --rm` (ms) | 9.8 | 184.1 | 99.3 | N/A |
| Linux | `exec` (ms) | 3.8 | 38.9 | 92.1 | N/A |
| Linux | Engine PSS, 1 container (MiB) | 8.3 | 148.1 | 17.4 | N/A |
| Linux | Engine PSS, 10 containers (MiB) | 8.5 | 184.3 | 164.5 | N/A |
| Linux | Engine PSS, 50 containers (MiB) | 9.1 | 340.4 | 815.8 | N/A |
| macOS | First output (ms) | 7.7 | — | — | 87.6 |
| macOS | `run --rm` (ms) | 27.7 | — | — | 116.1 |
| macOS | `exec` (ms) | 6.8 | — | — | 20.9 |
| macOS | Four parallel runs (ms) | 37.9 | — | — | 230.1 |
| macOS | Guest memory, 1 container (MiB) | 150.5 | — | — | 514.9 |
| macOS | Guest memory, 10 containers (MiB) | 157.0 | — | — | 560.3 |
| macOS | Guest memory, 50 containers (MiB) | 186.1 | — | — | 615.1 |

## Linux

The [Linux run at `5390832`](https://github.com/tako-sh/roka/actions/runs/52949960194) used GitHub-hosted Ubuntu 26.04 x86-64 VMs. Roka and Podman 5.7.0 ran rootless. Docker 29.4.2 ran as root. The runners included both Intel and AMD CPUs. [OrbStack requires a Mac host](https://orbstack.dev/download), so its Linux VM appears under macOS.

- **Startup** measures time from CLI launch to the first clock reading in the container. Each engine ran the same local probe image for 24 measured trials on each of three VMs. `run --rm` includes container removal. `exec` runs the probe in an existing container.
- **Memory** sums the proportional set size (PSS) of engine processes, excluding applications. Each engine had three dedicated VMs. The result is the median of the three VM medians, each based on five readings.

### Refresh the GitHub-hosted Linux results

Start [Linux benchmarks](../.github/workflows/benchmarks.yml) manually on the revision to measure. Choose `all` for the README. The `timing` and `memory` suites can run separately for investigation.

```sh
gh workflow run benchmarks.yml --ref master -f suite=all
gh run list -w benchmarks.yml
```

After the run succeeds, replace `RUN_ID` with its ID. Check the revision before updating the charts.

```sh
gh run download RUN_ID -n benchmarks -D target/bench/RUN_ID
report=target/bench/RUN_ID/benchmarks.json
jq '{commit, run_id, suite}' "$report"
python3 benchmarks/readme.py "$report"
```

Review the medians in the job summary. Update the Linux rows above, the run links and the [saved summary](results/linux-amd64-5390832.json). Keep the full artifact for the per-VM versions and raw samples. The following command saves the chart inputs without those samples.

```sh
jq 'del(.machines)' "$report" > "benchmarks/results/linux-amd64-$(jq -r '.commit[:7]' "$report").json"
```

### Run the Linux comparison on Bencher

[Bencher](../.github/workflows/bencher.yml) runs only on manual dispatch from `master`. Wait for CI to pass for that revision. The GitHub job packages the tested Linux binaries and queues an offline OCI image. [Bencher runs the image](https://bencher.dev/docs/concepts/images/) on its own hardware. For `check` and `all`, GitHub waits for each remote job and stops on failure. The separate `copy` job returns after submission. The job summary links to each report.

**Run `check` first.** The comparison needs an x86-64 Bencher microVM with cgroup v2, user namespaces, OverlayFS, TUN, veth and nftables with inet, FIB and masquerade support. The [default kernel in Bencher’s runner source](https://github.com/bencherdev/bencher/blob/3dbe11e8b974aa99e5565ef88dbfaf378b6d65ab/plus/bencher_runner/build.rs#L53) has [several of those nftables features disabled](https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/20261223-b7cee793f541-0/x86_64/vmlinux-6.1.188.config). If the check fails, request a compatible guest kernel from Bencher and select its [spec](https://bencher.dev/docs/concepts/testbeds/). A different OCI base image cannot change the guest kernel.

| Suite | Work on Bencher |
| --- | --- |
| `check` | Boot one VM, start all three engines and run the same probe in each. |
| `all` | Run three timing VMs and three memory VMs per engine. Each of the 12 jobs starts from a fresh image. |
| `resume` | Check a previously submitted job by UUID and show its output without starting another job. |
| `copy` (default) | Run the separate [offline COPY benchmark](builder.py) on the existing COPY testbed. |

Use **Actions → Bencher → Run workflow** with the same spec for `check` and `all`. The workflow needs the `BENCHER_API_KEY` secret in the `benchmarks` environment and a claimed project with artifact storage.

The [guest](bencher/boot.sh) starts systemd in a private PID namespace. It runs rootless Roka and Podman and rootful Docker. The [timing](compare.py) and [memory](memory.py) trials use local images. The first timing VM also runs the network checks with a local DNS fixture. The [reporter](bencher.py) records latency in nanoseconds and engine PSS in MiB. It saves the individual samples and package versions with each report.

To review a completed `all` run, download its 12 JSON artifacts into one empty directory. Keep the filenames, such as `timing-1.json` and `docker-3.json`. The collector rejects incomplete or mixed batches. Run the chart command only after reviewing the results.

```sh
python3 benchmarks/bencher.py collect target/bench/bencher > target/bench/benchmarks.json
jq '{commit, batch, spec, timing_ms, engine_pss_mib}' target/bench/benchmarks.json
python3 benchmarks/readme.py target/bench/benchmarks.json
```

Update the platform description, table, saved summary and source links together. No workflow edits or publishes the README.

## Local COPY benchmarks

Measure a warm cache hit after `mise run build`.

```sh
mkdir -p target/bench/context
cp target/release/roka target/bench/context/roka
printf 'FROM scratch\nCOPY roka /roka\n' > target/bench/context/Dockerfile
mise exec hyperfine@2.0.0 -- hyperfine -N --warmup 2 --runs 25 \
  'target/release/roka build target/bench/context --store target/bench/store --oci target/bench/oci'
```

For a paired comparison, use Python 3.9+, a C compiler and release binaries. Set `TMPDIR` to a disk-backed directory and pause other builds.

```sh
mkdir -p target/bench
TMPDIR="$PWD/target/bench" python3 benchmarks/builder.py /path/to/before/roka target/release/roka \
  --rounds 11 --files 8192 --mib 4 > target/bench/copy.json
jq '.tree.medians, .file.medians' target/bench/copy.json
```

`builder.py` verifies exported manifests/configs/layers and rejects divergent or missed-edit output. It reports `ms`, `rss_mib` and `disk_mib`. See `--help` for `--revisit`, `--multi`, `--held` and `--seed-steps`.

## macOS

### M1 results

The [macOS charts](../README.md#macos) use the [full benchmark report](results/macos-m1-5390832.json) from an Apple M1 Pro with 16 GiB of RAM on macOS 27.2.1. The run used a local build of Roka `5390832` and the same Alpine 3.22 ARM64 image on both engines. The report includes the image digest and individual samples. The default Docker context pointed to OrbStack, so Docker Desktop has no separate measurement.

| Engine | vCPUs | Memory visible to Linux |
| --- | ---: | ---: |
| Roka | 4 | 1,972 MiB |
| OrbStack (Docker Engine 29.10.2) | 10 | 8,034 MiB |

- **Startup** measures CLI launch to the first byte of output from a new container. The VM was already running and the image was local. The separate Roka VM startup test took a median of 2.49 s across three starts.
- **Memory** is `MemTotal - MemAvailable` from `/proc/meminfo` inside one sleeping container. The median of five readings at each container count includes applications and other VM activity. Host RAM use requires a separate measurement.
- **Build validation** checks the edited file in a 4,096-file image. The run excluded the preserved-timestamp comparison because the image loaded by OrbStack still contained the previous contents. The report records the failure under `validation_errors`.

### Measure on your Mac

Run [the benchmark](../macos/benchmark.py) in the unpacked Apple Silicon bundle with other workloads closed. To measure both engines, start OrbStack and make sure the Docker CLI, Buildx and the local `orbstack` context are available.

```sh
python3 benchmark.py --compare orbstack > benchmarks-macos.json
```

Omit `--compare orbstack` to measure Roka alone. Use `--suite timing` or `--suite memory` to run a single suite. The script pins one image digest for the comparison, measures Roka in a disposable VM, then shuts it down before measuring the next engine. It removes its own containers and tags and leaves the active Docker context unchanged.

The [manual macOS workflow](../.github/workflows/macos.yml) runs on a dedicated Apple Silicon runner labelled `roka-bench`. Select `orbstack` to include both engines and download the `benchmarks-macos` artifact.

Regenerate the macOS charts from the repository root. For a new run, update the macOS rows, hardware details, image descriptions and report links together.

```sh
python3 macos/readme.py benchmarks/results/macos-m1-5390832.json
```
