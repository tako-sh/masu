# Benchmarks

Compare medians within each row. Lower is better. [Linux](#linux) and [macOS](#macos) use different hosts and memory measurements.

## Linux

| Measurement | Roka | Podman | Docker |
| --- | ---: | ---: | ---: |
| Startup (ms) | 6.8 | 85.8 | 139.8 |
| `run --rm` (ms) | 8.6 | 110.5 | 216.0 |
| `exec` (ms) | 4.7 | 102.4 | 50.9 |
| HTTP ready (ms) | 8.5 | 91.1 | 163.9 |
| Four parallel runs (ms) | 18.9 | 276.0 | 463.5 |
| 200 MiB stdout (ms) | 751.1 | 1,193.9 | 8,941.5 |
| Start 20 containers (ms) | 128.2 | 1,868.0 | 2,923.4 |
| Cached build (ms) | 18.2 | 355.7 | 201.8 |
| Uncached build (ms) | 63.4 | 672.8 | 514.8 |
| 8,192-file build, uncached (ms) | 793.9 | 3,413.0 | 3,570.9 |
| 512 MiB volume write (ms) | 2,035.5 | 2,520.2 | 2,230.7 |
| 512 MiB volume read (ms) | 41.0 | 146.1 | 257.9 |
| Engine PSS, 1 container (MiB) | 13.8 | 17.4 | 159.3 |
| Engine PSS, 10 containers (MiB) | 14.0 | 164.5 | 185.0 |
| Engine PSS, 50 containers (MiB) | 14.7 | 815.7 | 340.6 |

The [Linux run at `e1e8a66`](https://github.com/tako-sh/roka/actions/runs/53230351592) used GitHub-hosted Ubuntu 26.04 x86-64 VMs. Roka and Podman 5.7.0 ran rootless. Docker 29.4.2 ran as root. The runners included both Intel and AMD CPUs. [OrbStack requires a Mac host](https://orbstack.dev/download), so its Linux VM appears under macOS.

- **Startup** measures time from CLI launch to the first clock reading in the container. Each engine ran the same local probe image for 24 measured trials on each of three VMs. `run --rm` includes container removal. `exec` runs the probe in an existing container. **HTTP ready** measures a published port becoming reachable; **four parallel runs** and **20-container density** are fixed-workload timings.
- **Builds** run offline. The cached and uncached tests copy a 4 MiB file and compute its SHA-256 checksum. Each engine ran 30 measured trials per test. The 8,192-file build uses `--no-cache` and five `RUN` steps across nine measured trials per engine. The [benchmark](compare.py) checks each workload’s output.
- **Memory** sums the proportional set size (PSS) of engine processes, excluding applications. Each engine had three dedicated VMs. The result is the median of the three VM medians, each based on five readings.
- **Storage** creates a named volume, writes 512 MiB with `dd conv=fsync` and reads it back in fresh `--rm` containers. **Bulk stdout** streams 200 MiB from `busybox head -c ... /dev/zero`; the host counts the bytes. **Density** starts 20 sleeping containers sequentially, verifies they started, then removes them.

### Refresh the GitHub-hosted Linux results

Start [Linux benchmarks](https://github.com/tako-sh/roka/actions/workflows/benchmarks.yml) manually on the revision to measure. All Linux comparison measurements run on GitHub-hosted Ubuntu VMs. Choose `all` for the README. The `timing` and `memory` suites can run separately for investigation.

```sh
gh workflow run benchmarks.yml --ref master -f suite=all
gh run list -w benchmarks.yml
```

After the run succeeds, replace `RUN_ID` with its ID. Check the revision before updating the tables.

```sh
gh run download RUN_ID -n benchmarks -D target/bench/RUN_ID
report=target/bench/RUN_ID/benchmarks.json
jq '{commit, run_id, suite}' "$report"
```

The timing suite is offline and uses local fixture images. Warm image pull is measured in the macOS suite, where the image is pulled from a registry.

### Network suite (optional)

The network suite is separate because it needs host `iperf3` and registry access for `networkstatic/iperf3` and `nginx:alpine`. It measures single- and four-stream iperf3 throughput and 200 sequential HTTP connections per sample across Roka, Podman and Docker:

```sh
gh workflow run benchmarks.yml --ref master -f suite=network
```

`benchmarks/setup.sh` installs `iperf3`; `benchmarks/network.py` pulls the images through each engine, runs one warmup plus three measured trials per metric in randomized engine order, and writes `results/network.jsonl`. The report includes a `network` section with median throughput/request rate per engine.

Review the medians in the job summary. Update the Linux rows above, the run links and the [saved summary](results/linux-amd64-e1e8a66.json). Keep the full artifact for the per-VM versions and raw samples. The following command saves the summary without those samples.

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

| Measurement | Roka | OrbStack | Docker Desktop |
| --- | ---: | ---: | ---: |
| First output (ms) | 7.5 | 92.8 | 83.5 |
| `run --rm` (ms) | 8.4 | 123.3 | 146.0 |
| `exec` (ms) | 6.7 | 25.1 | 54.9 |
| Four parallel runs (ms) | 13.6 | 231.1 | 286.5 |
| Warm pull (ms) | 6.0 | 1,177.6 | 623.3 |
| 200 MiB stdout (ms) | 815.8 | 2,436.6 | 1,419.2 |
| Start 20 containers (ms) | 264.6 | 1,939.6 | 1,992.8 |
| Cached 4 MiB build (ms) | 11.9 | 190.7 | 139.0 |
| Cached 4,096-file build (ms) | 253.9 | 252.2 | 209.5 |
| One file edited out of 4,096 (ms) | 551.7 | 480.3 | 465.2 |
| 512 MiB volume write (ms) | 5,316.3 | 408.8 | 937.0 |
| 512 MiB volume read (ms) | 34.8 | 139.3 | 184.6 |
| Guest memory, 1 container (MiB) | 150.0 | 204.0 | 366.3 |
| Guest memory, 10 containers (MiB) | 156.8 | 216.6 | 478.2 |
| Guest memory, 50 containers (MiB) | 186.7 | 273.1 | 862.7 |

The [macOS results](../README.md#macos) use [measurements from an Apple M1 Pro](results/macos-m1-12ef945.json) with 16 GiB of RAM on macOS 27.2.1. The Roka package at `12ef945` ran first, followed by OrbStack and Docker Desktop. All three used the same Alpine 3.22 ARM64 image digest. The two Docker contexts each reported zero running containers before the test.

| Engine | vCPUs | Memory visible to Linux |
| --- | ---: | ---: |
| Roka | 4 | 1,972 MiB |
| OrbStack (Docker Engine 29.10.2) | 10 | 8,034 MiB |
| Docker Desktop (Docker Engine 29.10.2) | 10 | 1,968 MiB |

- **Startup** measures CLI launch to the first byte of output from a new container. The VM was already running and the image was local. The separate Roka VM startup test took a median of 2.83 s across three starts.
- **Builds** measure the time to build and load a local image. The first test copies a 4 MiB file. The other two use a 4,096-file directory with an ignored edit or a change to one included file. Each timing median uses 20 trials.
- **Build validation** checks the edited file inside the loaded image. The table uses edits that update the file timestamp. In a separate test that preserved timestamps, OrbStack and Docker Desktop both loaded the previous contents. The report records those failures under `validation_errors` and excludes those trials from the comparison.
- **Memory** is `MemTotal - MemAvailable` from `/proc/meminfo` inside one sleeping container. The median of five readings at each container count includes applications and other VM activity. The readings exclude macOS host memory.
- **Timing additions** measure warm image pull (5 trials), 200 MiB bulk stdout, 512 MiB named-volume write/read with `conv=fsync`, and starting 20 sleeping containers. IO metrics use one warmup and three measured trials; all output byte counts are validated. Volume write uses `conv=fsync` and can be dominated by host storage writeback latency.

### Measure on your Mac

Run [the benchmark](../macos/benchmark.py) in the unpacked Apple Silicon bundle with other workloads closed. For the three-engine comparison, start OrbStack and Docker Desktop. Check that the Docker CLI and Buildx can access the local `orbstack` and `desktop-linux` contexts.

```sh
python3 benchmark.py --compare all > benchmarks-macos.json
```

Use `--compare orbstack` or `--compare docker` to include just one other engine. Omit `--compare` to measure Roka alone. Use `--suite timing` or `--suite memory` to run a single suite. `--suite network` is opt-in: it requires `iperf3` on `PATH` and registry access to pull `networkstatic/iperf3` and `nginx:alpine`; it measures single- and four-stream throughput (5 s streams) and 200 sequential HTTP connections, one warmup plus three measured samples per metric. It is not part of `all` so the default benchmark stays runnable without those extra images. The script pins one image digest for the comparison, measures Roka in a disposable VM, then shuts it down before measuring the next engine. It removes its own containers and tags and leaves the active Docker context unchanged.

The [manual macOS workflow](../.github/workflows/macos.yml) runs on a dedicated Apple Silicon runner labelled `roka-bench`. Select both `orbstack` and `docker` for the three-engine comparison and download the `benchmarks-macos` artifact.

For a new run, update the macOS tables, hardware details, image descriptions and report links together.
