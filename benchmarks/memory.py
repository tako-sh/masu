"""Measure engine processes on one disposable VM dedicated to one engine."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from collections import Counter
from pathlib import Path
import statistics
import subprocess
import sys
import time

IMAGE = "localhost/masu-probe:test"
COUNTS = (0, 1, 10, 50)
# Check executable paths as well as services. Network and pause helpers can
# outlive their parents or run in independent transient systemd units.
HELPERS = {
    "masu", "masu-run", "masu-runtime", "dockerd", "docker-proxy", "containerd",
    "containerd-shim-runc-v2", "runc", "nerdctl", "podman", "conmon", "crun",
    "catatonit", "pause", "rootlessport", "rootlesskit", "pasta", "passt",
    "pasta.avx2", "passt.avx2", "slirp4netns", "aardvark-dns", "netavark",
    "fuse-overlayfs", "fuse-overlayfs.static", "gvproxy", "gvisor-tap-vsock",
}
UNITS = ("/masu-runtime", "/docker.service", "/containerd.service",
         "/libpod-", "/podman-", "/docker-", "/nerdctl-")


def snapshot():
    """Only this read-only collector needs access to other users' smaps."""
    groups = {}
    others = Counter()
    for proc in Path("/proc").glob("[0-9]*"):
        try:
            exe = (proc / "exe").readlink().name.removesuffix(" (deleted)")
            cgroup = (proc / "cgroup").read_text()
            if exe != "probe" and exe not in HELPERS and not any(u in cgroup for u in UNITS):
                others[exe] += 1
                continue
            fields = (proc / "smaps_rollup").read_text().splitlines()
            kb = int(next(s.split()[1] for s in fields if s.startswith("Pss:")))
            mem = groups.setdefault(exe, {"processes": 0, "pss_kib": 0})
            mem["processes"] += 1
            mem["pss_kib"] += kb
        except (FileNotFoundError, ProcessLookupError):
            continue  # process exited during enumeration
    print(json.dumps([groups, others]))


def main():
    engine = os.environ["MEMORY_ENGINE"]
    replica = int(os.environ["REPLICA"])
    cli = ["sudo", "-n", "nerdctl"] if engine == "nerdctl" else [engine]

    def run(*args):
        return subprocess.check_output([*cli, *args], timeout=60).strip()

    def collect():
        return json.loads(subprocess.check_output(
            ["sudo", "-n", sys.executable, __file__, "snapshot"], timeout=20))

    _, before = collect()
    # Include the network and any persistent helpers created by the first run.
    if not run("run", "--rm", IMAGE, "/probe").isdigit():
        raise RuntimeError("Warmup failed")
    running = 0
    summary = ["| Containers | Engine PSS (MiB) | Probe PSS (MiB) |", "|---:|---:|---:|"]
    with open("results/memory.jsonl", "w", buffering=1) as f:
        for count in (*COUNTS, "after-burst"):
            n = count
            if count == "after-burst":
                n = COUNTS[-1]
                with ThreadPoolExecutor(max_workers=4) as pool:
                    jobs = [pool.submit(run, "run", "--rm", IMAGE, "/probe") for _ in range(4)]
                    if not all(job.result().isdigit() for job in jobs):
                        raise RuntimeError("Burst probe failed")
            while running < n:
                run("run", "-d", "--name", f"bench-{running}", IMAGE, "/probe", "hold")
                running += 1
            time.sleep(5)
            footprint, payload = [], []
            for trial in range(5):
                if trial:
                    time.sleep(1)
                groups, others = collect()
                app = groups.pop("probe", {"processes": 0, "pss_kib": 0})
                if app["processes"] != n:
                    raise RuntimeError(f"Expected {n} running probes, found {app}")
                for name in {"docker": ["dockerd", "containerd"], "nerdctl": ["containerd"],
                             "masu": ["masu-runtime", "slirp4netns"], "podman": []}[engine]:
                    if name not in groups:
                        raise RuntimeError(f"Missing {name} from {groups}")
                if engine in ("docker", "nerdctl", "podman"):
                    helper = "conmon" if engine == "podman" else "containerd-shim-runc-v2"
                    if groups.get(helper, {}).get("processes", 0) != n:
                        raise RuntimeError(f"Expected {n} instances of {helper} in {groups}")
                total = sum(group["pss_kib"] for group in groups.values())
                record = dict(engine=engine, replica=replica, containers=n, phase=str(count), trial=trial,
                              engine_kib=total, app_kib=app["pss_kib"], groups=groups,
                              extra_processes=Counter(others) - Counter(before))
                print(json.dumps(record), file=f)
                print("MEMORY", json.dumps(record))
                footprint.append(total / 1024)
                payload.append(app["pss_kib"] / 1024)
            summary.append(f"| {count} | {statistics.median(footprint):.3f} | {statistics.median(payload):.3f} |")
    Path(os.environ["GITHUB_STEP_SUMMARY"]).write_text("\n".join(summary) + "\n")


if __name__ == "__main__":
    if sys.argv[1:] == ["snapshot"]:
        snapshot()
    elif os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted":
        main()
    else:
        sys.exit("Use a fresh GitHub-hosted VM")
