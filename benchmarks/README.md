# Benchmarks

## Bencher COPY

After CI passes on master, [run Bencher COPY](https://github.com/tako-sh/roka/actions/workflows/bencher.yml) manually or use `gh workflow run bencher.yml --ref master`. GitHub packages that commit’s tested Linux binary and authenticates with the `BENCHER_API_KEY` project key in the `benchmarks` environment. Rerun CI if the artifact has expired. The workflow finishes at submission. Follow the report link in the job summary for queue status and results.

[Bencher](https://bencher.dev/perf/roka) runs the offline COPY trials on its x86-64 hardware. It tracks median latency and peak RSS over 11 trials after two warmups for each case (warm and edited, 8,192 files and one 4 MiB file). A median latency increase over 20% from the previous run flags a regression for review.

## Linux comparison

Choose a branch or tag in [Run workflow](https://github.com/tako-sh/roka/actions/workflows/benchmarks.yml) and select `timing`, `memory` or `all`. The workflow builds that exact revision once in release mode. It never runs on a push or PR.

```sh
gh workflow run benchmarks.yml --ref master -f suite=all
gh run list -w benchmarks.yml
gh run download RUN_ID -n benchmarks -D target/bench
python3 benchmarks/readme.py target/bench/benchmarks.json
```

The job summary shows medians. The last command refreshes the README charts from an `all` run. Update the run link when committing the charts. `benchmarks.json` includes the commit, versions, per-VM samples, `timing_ms` and `engine_pss_mib`. The setup script installs system software on disposable GitHub-hosted runners.

## Linux timing

Three Ubuntu x86-64 VMs each preload the same local static probe. Roka and Podman run rootless. The Docker daemon runs as root. Each round shuffles engine order. The first two trials are warmups, with trial -2 also reported separately for startup and run-rm. Warm medians and nearest-rank p95 pool the remaining samples across machines.

- Startup measures CLI spawn to the first monotonic clock read inside the container. Run-rm includes the foreground CLI returning after exit. Engine startup and image loading are excluded. Roka service startup is measured separately.
- HTTP checks a unique loopback response from a new container. Burst runs four concurrent run-rm calls. Exec runs inside an existing container.
- Cached and rebuild time a tagged build with a BusyBox SHA-256 step over 4 MiB of deterministic input. Rebuild uses `--no-cache`. Each block ends by verifying the digest. The tree test builds 8,192 files and five uncached steps that edit, remove, link and move files. It verifies the final output.

After measuring, the first VM runs concurrent short commands twice with the same names and checks each exit code, stdout and stderr. It also checks isolation, DNS, port forwarding across a supervisor restart and immediate port reuse. A final test holds a network namespace open past removal, verifies that its link is down and checks that Linux reclaims the pair when the holder exits. These checks are outside the timed samples.

## Linux memory

Each engine gets three separate VMs. After a warmup, measure at 0, 1, 10 and 50 sleeping containers. Wait five seconds at each count, then collect five readings one second apart. Report the median of the three per-VM medians. Sum proportional resident memory from Linux smaps_rollup for daemons, shims and helpers. Record application probes separately. Kernel allocations and unmapped filesystem cache are excluded.

The containers start sequentially. A separate after-burst measurement keeps all 50 alive while four additional containers start and exit, then measures engine RAM again after five seconds. Concurrent starts and removals can keep up to four launch workers resident. These steady-state readings also exclude peak memory during builds.

## Quick Linux cache hit

After `mise run build`, use Hyperfine to measure a warm local COPY without a daemon or registry. Two warmups populate the private store and export directory. The timed runs include the CLI and reuse both directories.

```sh
mkdir -p target/bench/context
cp target/release/roka target/bench/context/roka
printf 'FROM scratch\nCOPY roka /roka\n' > target/bench/context/Dockerfile
mise exec hyperfine@2.0.0 -- hyperfine -N --warmup 2 --runs 25 \
  'target/release/roka build target/bench/context --store target/bench/store --oci target/bench/oci'
```

## Paired Linux COPY

Use Python 3.9+, a C compiler and one or more release binaries. Set `TMPDIR` to a directory on the filesystem you want to measure. A memory-backed `/tmp` can report zero disk output. Leave room for the exported layers from each edit and run outside other builds.

```sh
mkdir -p target/bench
TMPDIR="$PWD/target/bench" python3 benchmarks/builder.py /path/to/before/roka target/release/roka \
  --rounds 11 --files 8192 --mib 4 > target/bench/copy.json
jq '.tree.medians, .file.medians' target/bench/copy.json
```

The script builds a tree of small files and a single seeded file from scratch. Each binary gets a private store and OCI destination. Two warmups precede each block of unchanged builds and eight-byte edits. Binary order is shuffled every round. After each command the script verifies the exported manifest, config and layers. It rejects divergent outputs, missed edits and unstable warm builds.

- `ms` covers CLI startup through exit, including export and cache maintenance. Fixture creation and descriptor checks are outside the timer.
- `rss_mib` records Linux `wait4` peak RSS for a build. It measures the largest process, so simultaneous worker peaks are not additive. `disk_mib` converts the kernel's block output count to MiB.
- The same OCI destination is reused across trials. Roka verifies existing layers and compares the config, manifest, layout marker and index byte for byte. A matching export can skip rewriting and syncing these files. A fresh destination still needs the full export.
- Try `--files 16384 --mib 64` for large inputs. A single local COPY into an empty stage can stream directly into compression. Merges that require a seekable tar spill to disk above 8 MiB. A warm local directory COPY hashes the normalized stream and keeps up to 128 KiB of tar data while checking for edits. On a hit it can skip both decompression and compression. On a miss it can recover an unchanged prefix from the previous layer and verify its SHA-256. Compare edited and unchanged medians separately.
- Roka keeps prefix hints for up to 16 recent revisions per destination, with a 64 KiB budget for checkpoint values. Very old revisions may start compression before the final lookup. A missing or mismatched prefix, or an edit beyond the first 1 GiB of tar data, can require a second checked walk.
- Add `--revisit` to alternate between the last two directory edits. The script checks that each restored revision produces its original manifest. Compare these timings with the unchanged builds to catch unnecessary compression on cache hits.
- Add `--multi` to measure `COPY --link src/* /app/` with a marker file alongside each fixture. The marker makes the wildcard match multiple sources even for the single large file. Use the same flags and filesystem for both binaries.
- Use `--held --seed-steps 10000` to compare `warm` and `held` hits in a populated store. The second block holds an empty build lease to simulate a peer waiting for its first download. This isolates the cost of cache maintenance from network traffic and CPU contention.
- Add `--seed-steps 10000` to populate each private store with synthetic empty step receipts. A clean sweep lets repeated builds skip the ownership scan for up to 60 seconds, including while a second build waits on a registry. Published layers and step records consume the space left before the eviction threshold. An unclaimed layer, overlapping publications, changed budget or low disk space forces a new sweep. Every build still checks active leases and cleans scratch space.

## macOS

The [Apple Silicon benchmark](../macos#measure-on-your-mac) records host-side latency in milliseconds and guest memory and host process RSS in MiB. Results are separate from Linux engine PSS. Run it locally with `python3 benchmark.py > benchmarks-macos.json` in the extracted bundle, or select the optional hardware job in the macOS workflow. Both support an [optional OrbStack comparison](../macos#compare-with-orbstack).
