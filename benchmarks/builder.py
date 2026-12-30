"""Paired Linux COPY trials using private stores and standalone OCI exports."""
import argparse
import fcntl
import hashlib
import json
import random
import statistics
import subprocess
import tempfile
from contextlib import ExitStack
from pathlib import Path


def verify(layout, config):
    def read(desc):
        algorithm, digest = desc["digest"].split(":")
        data = (layout / "blobs" / algorithm / digest).read_bytes()
        if (algorithm != "sha256" or len(data) != desc["size"]
                or hashlib.sha256(data).hexdigest() != digest):
            raise ValueError(f"Invalid descriptor {desc}")
        return data

    desc, = json.loads((layout / "index.json").read_bytes())["manifests"]
    manifest = json.loads(read(desc))
    if config != manifest["config"]["digest"]:
        raise ValueError("Build ID differs from exported config")
    read(manifest["config"])
    for layer in manifest["layers"]:
        read(layer)
    return desc["digest"]


def fixture(root, files, mib, multi):
    project = root / "project"
    src = project / "src"
    src.mkdir(parents=True)
    if files:
        instruction = "COPY src/ /app/"
        for i in range(files):
            (src / str(i)).write_text(f"file-{i:08d}\n")
        target = src / str(files // 2)
    else:
        instruction = "COPY src/data /data"
        target = src / "data"
        rng = random.Random(307)
        with target.open("wb") as output:
            for _ in range(mib):
                output.write(rng.randbytes(1024 ** 2))
    if multi:
        # Make even a one-file fixture expand into multiple sources.
        (src / "marker").write_text("marker\n")
        instruction = "COPY --link src/* /app/"
    (project / "Dockerfile").write_text(f"FROM scratch\n{instruction}\n")
    return project, target


def trials(root, count, rounds, mode):
    with ExitStack() as leases:
        if mode == "held":
            # Model a build waiting on its first download. Lock an empty lease
            # after warming the store, without adding CPU or network traffic.
            for index in range(count):
                path = root / str(index) / "store" / "leases" / "peer"
                lease = leases.enter_context(path.open("xb"))
                fcntl.flock(lease, fcntl.LOCK_SH)
        yield from range(-2, rounds)


def measure(root, timer, binaries, args, files):
    project, target = fixture(root, files, args.mib, args.multi)
    order = list(range(len(binaries)))
    for index in order:
        steps = root / str(index) / "store" / "steps"
        steps.mkdir(parents=True)
        for seed in range(args.seed_steps):
            key = hashlib.sha256(str(seed).encode()).hexdigest()
            (steps / f"{key}.json").write_text('{"kind":"Application","layer":null}')
    rng = random.Random(124)
    previous = None
    samples = []
    modes = ["warm", "edited"]
    if args.held:
        modes.insert(1, "held")
    if files and args.revisit:
        modes.append("revisit")
    recent = []
    for mode in modes:
        unchanged = mode in ("warm", "held")
        for trial in trials(root, len(binaries), args.rounds, mode):
            if not unchanged:
                # The edit warmups guarantee two versions even for one round.
                revision = recent[trial % 2][0] if mode == "revisit" else trial + 3
                with target.open("r+b") as f:
                    f.write(revision.to_bytes(8, "little"))
            rng.shuffle(order)
            expected = None
            for index in order:
                base = root / str(index)
                layout = base / "oci"
                command = [timer, binaries[index], "build", project,
                           "--store", base / "store", "--oci", layout]
                result = subprocess.run(command, capture_output=True, text=True, check=False)
                if result.returncode:
                    raise RuntimeError(result.stderr)
                config, ms, rss, blocks = result.stdout.split()
                digest = verify(layout, config)
                if expected is not None and digest != expected:
                    raise ValueError(f"Compared binaries differ on {mode} trial {trial}")
                expected = digest
                if trial >= 0:
                    samples.append({
                        "mode": mode, "trial": trial, "binary": index, "ms": float(ms),
                        "rss_mib": int(rss) / 1024, "disk_mib": int(blocks) / 2048, "manifest": digest,
                    })
            if previous is not None and (previous == expected) != unchanged:
                raise ValueError(f"Unexpected cache result on {mode} trial {trial}")
            if mode == "edited":
                recent = recent[-1:] + [(revision, expected)]
            elif mode == "revisit" and expected != recent[trial % 2][1]:
                raise ValueError(f"Restoring revision {revision} changed its manifest")
            previous = expected
    medians = []
    for index in sorted(order):
        for mode in modes:
            group = [s for s in samples if s["mode"] == mode and s["binary"] == index]
            stats = {k: statistics.median(s[k] for s in group)
                     for k in ("ms", "rss_mib", "disk_mib")}
            medians.append(dict(mode=mode, binary=index, **stats))
    return {"medians": medians, "samples": samples}


def bencher(output):
    """BMF v1 uses nanoseconds for latency and bytes for peak memory."""
    results = {}
    for name, size in (("tree", "files"), ("file", "mib")):
        results[f"copy-{name}"] = [{
            "parameters": {size: output[size], "mode": row["mode"], "multi": output["multi"],
                           "seed_steps": output["seed_steps"]},
            "measures": {
                "latency": {"median": round(row["ms"] * 1_000_000)},
                "peak-memory": {"median": round(row["rss_mib"] * 1024 ** 2)},
            },
        } for row in output[name]["medians"]]
    return results


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="+", type=Path)
    parser.add_argument("--files", type=int, default=8192)
    parser.add_argument("--mib", type=int, default=4)
    parser.add_argument("--multi", action="store_true",
                        help="use COPY --link src/* with multiple matching files")
    parser.add_argument("--rounds", type=int, default=11)
    parser.add_argument("--seed-steps", type=int, default=0)
    parser.add_argument("--held", action="store_true",
                        help="also measure warm hits with a second build lease held")
    parser.add_argument("--revisit", action="store_true",
                        help="also alternate between the last two directory revisions")
    parser.add_argument("--timer", help="precompiled build-time.c for hosts without a compiler")
    parser.add_argument("--bencher", action="store_true", help="emit BMF v1 for a single binary")
    args = parser.parse_args()
    if args.bencher and len(args.binaries) != 1:
        parser.error("--bencher requires exactly one binary")
    if min(args.files, args.mib, args.rounds) < 1 or args.seed_steps < 0:
        parser.error("Use positive sizes and rounds, and a nonnegative step count")
    binaries = [str(p.resolve(strict=True)) for p in args.binaries]
    output = dict(vars(args), binaries=binaries)
    with tempfile.TemporaryDirectory(prefix="roka-copy-") as scratch:
        directory = Path(scratch)
        timer = args.timer or directory / "timer"
        if not args.timer:
            subprocess.run(["cc", "-O2", Path(__file__).with_name("build-time.c"), "-o", timer],
                           check=True)
        output["tree"] = measure(directory / "tree", timer, binaries, args, args.files)
        output["file"] = measure(directory / "file", timer, binaries, args, 0)
    print(json.dumps(bencher(output) if args.bencher else output, indent=2))
