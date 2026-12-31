# Benchmarks

Compare medians within each row. Lower is better. [Linux](#linux) and [macOS](#macos) use different hosts and memory measurements.

## Linux

| Measurement | Roka | Podman | Docker |
| --- | ---: | ---: | ---: |
| Startup (ms) | 6.3 | 88.3 | 143.6 |
| `run --rm` (ms) | 11.5 | 119.2 | 239.3 |
| `exec` (ms) | 4.2 | 109.1 | 46.4 |
| Cached build (ms) | 17.2 | 373.6 | 227.7 |
| Uncached build (ms) | 78.7 | 734.9 | 688.0 |
| 8,192-file build, uncached (ms) | 852.9 | 3,807.9 | 3,666.1 |
| Engine PSS, 1 container (MiB) | 8.4 | 17.4 | 145.6 |
| Engine PSS, 10 containers (MiB) | 8.6 | 164.5 | 186.7 |
| Engine PSS, 50 containers (MiB) | 9.2 | 815.7 | 341.8 |

The [Linux run at `0a63689`](https://github.com/tako-sh/roka/actions/runs/52959653057) used GitHub-hosted Ubuntu 26.04 x86-64 VMs. Roka and Podman 5.7.0 ran rootless. Docker 29.4.2 ran as root. The runners included both Intel and AMD CPUs. [OrbStack requires a Mac host](https://orbstack.dev/download), so its Linux VM appears under macOS.

- **Startup** measures time from CLI launch to the first clock reading in the container. Each engine ran the same local probe image for 24 measured trials on each of three VMs. `run --rm` includes container removal. `exec` runs the probe in an existing container.
- **Builds** run offline. The cached and uncached tests copy a 4 MiB file and compute its SHA-256 checksum. Each engine ran 30 measured trials per test. The 8,192-file build uses `--no-cache` and five `RUN` steps across nine measured trials per engine. The [benchmark](compare.py) checks each workload’s output.
- **Memory** sums the proportional set size (PSS) of engine processes, excluding applications. Each engine had three dedicated VMs. The result is the median of the three VM medians, each based on five readings.

### Refresh the GitHub-hosted Linux results

Start [Linux benchmarks](https://github.com/tako-sh/roka/actions/workflows/benchmarks.yml) manually on the revision to measure. All Linux comparison measurements run on GitHub-hosted Ubuntu VMs. Choose `all` for the README. The `timing` and `memory` suites can run separately for investigation.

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

Review the medians in the job summary. Update the Linux rows above, the run links and the [saved summary](results/linux-amd64-0a63689.json). Keep the full artifact for the per-VM versions and raw samples. The following command saves the chart inputs without those samples.

```sh
jq 'del(.machines)' "$report" > "benchmarks/results/linux-amd64-$(jq -r '.commit[:7]' "$report").json"
```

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

| Measurement | Roka | OrbStack |
| --- | ---: | ---: |
| First output (ms) | 7.7 | 87.6 |
| `run --rm` (ms) | 27.7 | 116.1 |
| `exec` (ms) | 6.8 | 20.9 |
| Four parallel runs (ms) | 37.9 | 230.1 |
| Guest memory, 1 container (MiB) | 150.5 | 514.9 |
| Guest memory, 10 containers (MiB) | 157.0 | 560.3 |
| Guest memory, 50 containers (MiB) | 186.1 | 615.1 |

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
