# Benchmarks

## Linux comparison

[benchmarks.yml](../.github/workflows/benchmarks.yml) builds one revision and runs `timing`, `memory` or `all`:

```sh
gh workflow run benchmarks.yml --ref master -f suite=all
gh run list -w benchmarks.yml
gh run download RUN_ID -n benchmarks -D target/bench
python3 benchmarks/readme.py target/bench/benchmarks.json
```

The last command refreshes the README charts from an `all` run; update the run link when committing charts. The job summary has medians. `benchmarks.json` contains commit, versions, per-VM samples, `timing_ms` and `engine_pss_mib`; setup is in `benchmarks/setup.sh`, workloads in `benchmarks/compare.py` and `benchmarks/memory.py`.

[bencher.yml](../.github/workflows/bencher.yml) submits offline COPY trials to [Bencher](https://bencher.dev/perf/roka) after CI and needs `BENCHER_API_KEY` in the `benchmarks` environment. COPY comparison code is `benchmarks/builder.py`.

## Local COPY benchmarks

Quick warm cache hit after `mise run build`:

```sh
mkdir -p target/bench/context
cp target/release/roka target/bench/context/roka
printf 'FROM scratch\nCOPY roka /roka\n' > target/bench/context/Dockerfile
mise exec hyperfine@2.0.0 -- hyperfine -N --warmup 2 --runs 25 \
  'target/release/roka build target/bench/context --store target/bench/store --oci target/bench/oci'
```

Paired comparison (Python 3.9+, C compiler, release binaries; set `TMPDIR` to real disk, not tmpfs, and run outside other builds):

```sh
mkdir -p target/bench
TMPDIR="$PWD/target/bench" python3 benchmarks/builder.py /path/to/before/roka target/release/roka \
  --rounds 11 --files 8192 --mib 4 > target/bench/copy.json
jq '.tree.medians, .file.medians' target/bench/copy.json
```

`builder.py` verifies exported manifests/configs/layers and rejects divergent or missed-edit output. See its CLI flags for `--revisit`, `--multi`, `--held`, `--seed-steps`; metrics are `ms`, `rss_mib` and `disk_mib`.

## macOS

### Measure on your Mac

In the unpacked bundle, `python3 benchmark.py > benchmarks-macos.json` (use `--suite timing` or `--suite memory`; creates/removes a disposable VM). Workloads and metrics are defined in `macos/benchmark.py`. For CI, run the manual macOS workflow on `master` with a dedicated Apple Silicon runner labelled `roka-bench`; download the `benchmarks-macos` artifact.

#### Compare with OrbStack

Start OrbStack with Docker CLI, Buildx and the `orbstack` context, and close other workloads. Run in the bundle or select `orbstack` in the manual workflow:

```sh
python3 benchmark.py --compare orbstack > benchmarks-macos.json
```

It resolves one Alpine ARM64 digest for both engines, measures Roka then OrbStack, cleans up its containers/tags and leaves the active context/VM alone. JSON keeps Roka at top level plus `orbstack` and `comparison`; `--suite timing` also tests preserve-mtime vs changed-mtime builds, and `--suite memory` compares container-visible memory.

#### M1 results

[README timings](../README.md#macos) are from one Apple M1 on macOS 27.2.1 with host/guest built from [`b84d6fb`](https://github.com/tako-sh/roka/commit/b84d6fb4faae5bef44a77e3a58862ab4fd376ad3). OrbStack reported Docker Engine 29.10.2; both used the same Alpine 3.22 ARM64 image (`sha256:e233f2058b0628266762f745a2c17e623b418e0090f47d223909d1f9a7d4367e`). With preserved timestamps OrbStack loaded stale bytes on 4,096-file builds, so that pair was excluded.

Container-visible memory in MiB with 1, 10 and 50 sleeping containers on Apple M1 (median of five readings). Lower is better; ratios are vs Roka.

<picture>
  <source media="(max-width: 700px)" srcset="../assets/benchmark-macos-memory-mobile.svg">
  <img src="../assets/benchmark-macos-memory.svg" alt="Visible container memory for Roka and OrbStack with 1, 10 and 50 sleeping containers on Apple M1" width="100%">
</picture>

Includes apps and other VM activity, not macOS physical memory or engine overhead alone. Refresh with `python3 macos/readme.py benchmarks-macos.json`.
