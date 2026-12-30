"""Measure the Apple Silicon preview from the host. Run in the unpacked bundle."""
from concurrent.futures import ThreadPoolExecutor
import json
from math import ceil
import os
from pathlib import Path
import platform
from select import select
import shutil
from statistics import median
import subprocess
import sys
import tempfile
from time import perf_counter_ns


def measure(home):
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

    image = "alpine:3.22"
    probe = ("run", "--rm", image, "echo", "ready")
    project = home / "project"
    project.mkdir()
    (project / "Dockerfile").write_text('FROM scratch\nCOPY data /data\n')
    (project / "data").write_bytes(bytes(range(256)) * 16384)
    build = ("build", str(project), "-t", "copy-bench")
    run("machine", "start", metric="first_boot")
    run("pull", image)
    for _ in range(3):
        run("machine", "stop")
        run("machine", "start", metric="boot")
    run(*build)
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
        run("stop", "-t", "1", "idle")
        run("rm", "idle")
    return {k: dict(median=median(v), p95=sorted(v)[ceil(.95 * len(v)) - 1], samples=v)
            for k, v in samples.items()}


if __name__ == "__main__":
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        sys.exit("Requires an Apple Silicon Mac")
    if not subprocess.check_output(["./masu-vm", "--check"]).strip().endswith(b"true"):
        sys.exit("Hardware virtualization unavailable")
    root = Path(tempfile.mkdtemp(prefix="masu-bench.", dir="/tmp"))
    try:
        result = measure(root)
    finally:
        # Leave evidence and the data disk intact if shutdown fails.
        stopped = subprocess.run(["./masu", "machine", "stop"], env=dict(os.environ, HOME=str(root)),
                                 stdout=subprocess.DEVNULL, timeout=60)
        if stopped.returncode:
            sys.exit(f"Unable to stop benchmark VM. See {root}/.masu/machine.log")
        shutil.rmtree(root)
    print(json.dumps({"macos": platform.mac_ver()[0], "timing_ms": result}, indent=2))
