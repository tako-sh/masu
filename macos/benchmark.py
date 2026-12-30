"""Measure the Apple Silicon preview from the host. Run in the unpacked bundle."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from math import ceil
import os
from pathlib import Path
import platform
from select import select
import shutil
import socket
import struct
from statistics import median
import subprocess
import sys
import tempfile
from time import perf_counter_ns, sleep


def summary(values):
    return dict(median=median(values), p95=sorted(values)[ceil(.95 * len(values)) - 1],
                samples=values)


def measure_copy_tree(project, run, rounds=20):
    # Hold the byte count small to expose directory walks over VirtioFS.
    src = project / "src"
    src.mkdir(parents=True)
    (project / "Dockerfile").write_text("FROM scratch\nCOPY src/ /src/\n")
    (project / ".dockerignore").write_text("src/ignored\n")
    for folder in range(64):
        sub = src / str(folder)
        sub.mkdir()
        for index in range(64):
            (sub / str(index)).write_bytes(b"00000000")
    target = src / "32" / "0"
    ignored = src / "ignored"
    ignored.write_text("initial")
    build = ("build", str(project), "-t", "tree-bench")
    current = run(*build)
    for trial in range(1, rounds + 1):
        ignored.write_text(str(trial))
        if run(*build, metric="cached_copy_4096_files") != current:
            raise ValueError("An ignored edit changed the image ID")
        # A same-size change must still invalidate a cached tree, including
        # when a file sync tool preserves timestamps.
        info = target.stat()
        target.write_bytes(f"{trial:08d}".encode())
        os.utime(target, ns=(info.st_atime_ns, info.st_mtime_ns))
        edited = run(*build, metric="edited_copy_4096_files")
        if edited == current:
            raise ValueError("A source edit reused the previous image ID")
        current = edited
    if run(*build, "--no-cache") != current:
        raise ValueError("Cached and uncached image IDs differ")


def processes():
    table = subprocess.check_output(["ps", "-axo", "pid=,rss=,comm="], text=True)
    result = {}
    for line in table.splitlines():
        fields = line.split(None, 2)
        if len(fields) == 3:
            pid, rss, path = fields
            result[int(pid)] = (int(rss), Path(path).name)
    return result


def sample_memory(home, baseline, expected):
    # Use only this run's controller PIDs. Other user VMs can be running.
    with socket.socket(socket.AF_UNIX) as ctl:
        ctl.settimeout(10)
        ctl.connect(str(home / ".masu/control.sock"))
        ctl.sendall(b"\x03")
        with ctl.makefile("rb") as wire:
            size, = struct.unpack(">I", wire.read(4))
            if not 0 < size <= 4096:
                raise ValueError("Invalid memory report")
            controller, helper, guest, count = json.loads(wire.read(size))
    if count != expected:
        raise ValueError(f"Expected {expected} containers, found {count}")
    total, available = guest["total_kib"], guest["available_kib"]
    if not 0 < available <= total:
        raise ValueError("Invalid guest memory reading")
    table = processes()
    data = {"guest_used": (total - available) / 1024,
            "guest_total": total / 1024,
            "masu_host_rss": (table[controller][0] + table[helper][0]) / 1024}
    # Virtualization.framework may account VM pages to a separate XPC service.
    # Its RSS can overlap the guest. Never add these measurements together.
    candidates = [(pid, rss) for pid, (rss, name) in table.items()
                  if name == "com.apple.Virtualization.VirtualMachine" and pid not in baseline]
    if len(candidates) == 1:
        data["vm_service_rss"] = candidates[0][1] / 1024
    return data


def measure(home, suite):
    binary = str(Path.cwd() / "masu")
    env = dict(os.environ, HOME=str(home))
    samples = {}

    def record(name, start):
        samples.setdefault(name, []).append((perf_counter_ns() - start) / 1e6)

    def run(*args, metric=None, expected=None):
        start = perf_counter_ns()
        data = subprocess.check_output([binary, *args], env=env, timeout=180)
        if metric:
            record(metric, start)
        if expected is not None and data.strip() != expected:
            raise ValueError(f"Unexpected {args[0]} output: {data!r}")
        return data.strip()

    image = "alpine:3.22"
    probe = ("run", "--rm", image, "echo", "ready")
    project = home / "project"
    project.mkdir()
    (project / "Dockerfile").write_text('FROM scratch\nCOPY data /data\n')
    (project / "data").write_bytes(bytes(range(256)) * 16384)
    build = ("build", str(project), "-t", "copy-bench")
    timings = suite != "memory"
    ram = {}
    baseline = processes()
    run("machine", "start", metric="first_boot")
    run("pull", image)
    if timings:
        for _ in range(3):
            run("machine", "stop")
            baseline = processes()
            run("machine", "start", metric="boot")
        run(*build)
    run(*probe, expected=b"ready")

    def sample(phase, count):
        sleep(5)
        readings = []
        for i in range(5):
            if i:
                sleep(1)
            readings.append(sample_memory(home, baseline, count))
        ram[phase] = {key: summary([r[key] for r in readings])
                      for key in sorted(set.intersection(*(set(r) for r in readings)))}

    def remove(name):
        run("stop", "-t", "1", name)
        run("rm", name)

    if suite != "timing":
        running = []
        try:
            for count in (0, 1, 10, 50):
                while len(running) < count:
                    name = f"bench-{len(running)}"
                    run("run", "-d", "--name", name, image, "sleep", "3600")
                    running.append(name)
                sample(str(count), count)
            with ThreadPoolExecutor(max_workers=4) as pool:
                jobs = [pool.submit(run, *probe, expected=b"ready") for _ in range(4)]
                for job in jobs:
                    job.result()
            sample("after-burst", 50)
        finally:
            with ThreadPoolExecutor(max_workers=4) as pool:
                list(pool.map(remove, running))
        sleep(40)
        sample("idle-after-reclaim", 0)

    if timings:
        run(*probe, expected=b"ready")
        run("run", "-d", "--name", "idle", image, "sleep", "600")
        try:
            with ThreadPoolExecutor(max_workers=4) as pool:
                for _ in range(20):
                    # All clocks stay on the Mac. The guest has its own timebase.
                    start = perf_counter_ns()
                    with subprocess.Popen([binary, *probe], env=env, stdout=subprocess.PIPE, bufsize=0) as proc:
                        try:
                            if not select([proc.stdout], [], [], 30)[0]:
                                raise TimeoutError("No container output")
                            data = proc.stdout.read(1)
                            record("first_byte", start)
                            data += proc.communicate(timeout=30)[0]
                            record("run_rm", start)
                            if proc.returncode or data.strip() != b"ready":
                                raise ValueError(f"Probe failed: {data!r}")
                        finally:
                            if proc.poll() is None:
                                proc.kill()
                    run("exec", "idle", "echo", "ready", metric="exec", expected=b"ready")
                    start = perf_counter_ns()
                    jobs = [pool.submit(run, *probe, expected=b"ready") for _ in range(4)]
                    for job in jobs:
                        job.result()
                    record("burst_4", start)
                    run(*build, metric="cached_copy_4mib")
        finally:
            remove("idle")
        measure_copy_tree(home / "tree", run)
    return {"timing_ms": {k: summary(v) for k, v in samples.items()} if timings else {},
            "memory_mib": ram}


if __name__ == "__main__":
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        sys.exit("Requires an Apple Silicon Mac")
    if not subprocess.check_output(["./masu-vm", "--check"]).strip().endswith(b"true"):
        sys.exit("Hardware virtualization unavailable")
    parser = argparse.ArgumentParser()
    parser.add_argument("--suite", choices=["all", "timing", "memory"], default="all")
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix="masu-bench.", dir="/tmp"))
    try:
        result = measure(root, args.suite)
    finally:
        # Leave evidence and the data disk intact if shutdown fails.
        stopped = subprocess.run(["./masu", "machine", "stop"], env=dict(os.environ, HOME=str(root)),
                                 stdout=subprocess.DEVNULL, timeout=60)
        if stopped.returncode:
            sys.exit(f"Unable to stop benchmark VM. See {root}/.masu/machine.log")
        shutil.rmtree(root)
    commit = Path("revision")
    print(json.dumps({"platform": "macos-arm64", "macos": platform.mac_ver()[0],
                      "commit": commit.read_text().strip() if commit.exists() else None,
                      "suite": args.suite, **result}, indent=2))
