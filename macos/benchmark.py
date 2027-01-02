"""Measure the Apple Silicon bundle from the host. Run in the unpacked bundle."""
import argparse
import http.client
import io
import json
import os
import platform
import re
import shutil
import socket
import struct
import subprocess
import sys
import tarfile
import tempfile
import uuid
from concurrent.futures import ThreadPoolExecutor
from math import ceil
from pathlib import Path
from select import select
from statistics import median
from time import perf_counter_ns, sleep

STDOUT_MIB = 200
VOLUME_MIB = 512
DENSITY = 20
IO_RUNS = 3
PULL_RUNS = 5
NETWORK_SECONDS = 5
NETWORK_RUNS = 3
HTTP_REQUESTS = 200
IPERF_IMAGE = "networkstatic/iperf3"
HTTP_IMAGE = "nginx:alpine"


def summary(values):
    return {
        "median": median(values),
        "p95": sorted(values)[ceil(.95 * len(values)) - 1],
        "samples": values,
    }


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def stream_run(command, env, expected, timeout=180):
    """Measure a command that must emit exactly expected bytes."""
    start = perf_counter_ns()
    result = subprocess.run(command, env=env, check=False, capture_output=True, timeout=timeout)
    elapsed = perf_counter_ns() - start
    if result.returncode or len(result.stdout) != expected:
        raise ValueError(f"Unexpected stream result: exit {result.returncode}, {len(result.stdout)} of {expected} bytes")
    return elapsed


def dd_bytes(output):
    match = re.search(rb"(\d+) bytes", output)
    return int(match.group(1)) if match else None


def iperf_gbps(output):
    data = json.loads(output)
    value = data["end"]["sum_received"]["bits_per_second"] / 1e9
    if not value > 0:
        raise ValueError(f"Invalid iperf rate: {value}")
    return value


def wait_tcp(port, timeout=15):
    deadline = perf_counter_ns() + timeout * 1_000_000_000
    while True:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=1):
                return
        except OSError:
            if perf_counter_ns() >= deadline:
                raise TimeoutError(f"TCP port {port} did not open")
            sleep(0.05)


def wait_http(port, timeout=15):
    deadline = perf_counter_ns() + timeout * 1_000_000_000
    while True:
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
        try:
            connection.request("GET", "/")
            response = connection.getresponse()
            response.read()
            if response.status == 200:
                return
        except (OSError, http.client.HTTPException):
            pass
        finally:
            connection.close()
        if perf_counter_ns() >= deadline:
            raise TimeoutError(f"HTTP port {port} did not become ready")
        sleep(0.05)


def http_requests(port, count):
    for _ in range(count):
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        try:
            connection.request("GET", "/")
            response = connection.getresponse()
            response.read()
            if response.status != 200:
                raise RuntimeError(f"HTTP {response.status}")
        finally:
            connection.close()


def measure_copy_tree(project, run, rounds=20, preserve_time=True, marker=None):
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
    # BuildKit caches persist across runs. Give all engines the
    # same unique tree so an edit can't hit a previous benchmark's layer.
    if marker:
        (src / "0" / "0").write_bytes(marker)
    target = src / "32" / "0"
    # Distinct revisions keep the two edit workloads out of each other's cache.
    base = 0 if preserve_time else 10000000
    if base:
        target.write_bytes(f"{base:08d}".encode())
    ignored = src / "ignored"
    ignored.write_text("initial")
    build = ("build", str(project), "-t", "tree-bench")
    suffix = "" if preserve_time else "_fresh_mtime"
    current = run(*build)
    for trial in range(1, rounds + 1):
        ignored.write_text(str(trial))
        if run(*build, metric="cached_copy_4096_files" + suffix) != current:
            raise ValueError("An ignored edit changed the image ID")
        # A same-size change must still invalidate a cached tree, including
        # when a file sync tool preserves timestamps.
        info = target.stat()
        target.write_bytes(f"{base + trial:08d}".encode())
        modified = info.st_mtime_ns if preserve_time else info.st_mtime_ns + 1_000_000_000
        os.utime(target, ns=(info.st_atime_ns, modified))
        edited = run(*build, metric="edited_copy_4096_files" + suffix)
        if edited == current:
            raise StaleCopy("A source edit reused the previous image ID")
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
        ctl.connect(str(home / ".roka/control.sock"))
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
            "roka_host_rss": (table[controller][0] + table[helper][0]) / 1024}
    # Virtualization.framework may account VM pages to a separate XPC service.
    # Its RSS can overlap the guest. Never add these measurements together.
    candidates = [(pid, rss) for pid, (rss, name) in table.items()
                  if name == "com.apple.Virtualization.VirtualMachine" and pid not in baseline]
    if len(candidates) == 1:
        data["vm_service_rss"] = candidates[0][1] / 1024
    return data


def arm_image(index):
    for manifest in index["manifests"]:
        target = manifest.get("platform", {})
        if (target.get("os") == "linux" and target.get("architecture") == "arm64"
                and target.get("variant", "v8") == "v8"
                and re.fullmatch("sha256:[0-9a-f]{64}", manifest["digest"])):
            return "docker.io/library/alpine@" + manifest["digest"]
    raise ValueError("Alpine index has no Linux ARM64 image")


class DockerEngine:
    """Restrict each comparison to its own local engine and integrated builder."""

    def __init__(self, key):
        self.display, self.context, socket_path = {
            "orbstack": ("OrbStack", "orbstack", ".orbstack/run/docker.sock"),
            "docker": ("Docker Desktop", "desktop-linux", ".docker/run/docker.sock"),
        }[key]
        self.command = ["docker", "--context", self.context]
        self.env = os.environ.copy()
        for var in ("DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_DEFAULT_PLATFORM",
                    "BUILDX_BUILDER", "BUILDKIT_HOST", "DOCKER_BUILDKIT"):
            self.env.pop(var, None)
        self.name = "roka-bench-" + uuid.uuid4().hex
        self.label = "dev.roka.benchmark=" + self.name
        self.tags = []
        endpoint = self.call("context", "inspect", self.context, "--format",
                             "{{.Endpoints.docker.Host}}").decode()
        local = Path.home() / socket_path
        if not endpoint.startswith("unix://") or Path(endpoint[7:]).resolve() != local.resolve():
            raise ValueError(f"Expected the local {self.display} socket at {local}")
        info = json.loads(self.call("info", "--format", "{{json .}}"))
        if info["OSType"] != "linux" or info["Architecture"] not in ("arm64", "aarch64"):
            raise ValueError(f"Expected the Linux ARM64 {self.display} engine")
        if info["OperatingSystem"] != self.display:
            raise ValueError(f"Context {self.context} does not point to {self.display}")
        self.metadata = {
            "context": self.context,
            "docker_server": info["ServerVersion"],
            "kernel": info["KernelVersion"],
            "cpus": info["NCPU"],
            "running_at_start": info["ContainersRunning"],
        }
        index = self.call("buildx", "imagetools", "inspect", "--builder", self.context,
                          "--raw", "docker.io/library/alpine:3.22")
        self.image = arm_image(json.loads(index))

    def call(self, *args):
        return subprocess.check_output([*self.command, *args], env=self.env, timeout=180).strip()

    def build(self, project, *args):
        # A separate tag for each load lets cleanup remove old versions
        # without pruning any pre-existing images or the user's build cache.
        tag = f"{self.name}:build-{len(self.tags)}"
        self.tags.append(tag)
        flags = ["--no-cache"] if "--no-cache" in args else []
        return ["buildx", "build", "--builder", self.context, "--load", "--quiet",
                "--platform", "linux/arm64", "--provenance=false", "-t", tag, *flags, project]

    def tree_value(self, project):
        # BuildKit image IDs can include creation time and attestations.
        # Check the loaded files outside the timer without starting an image.
        container = self.call("create", "--platform", "linux/arm64", "--label", self.label,
                              self.tags[-1], "/unused").decode()
        try:
            archive = subprocess.check_output([*self.command, "cp", container + ":/src", "-"],
                                              env=self.env, timeout=60)
        finally:
            self.call("rm", container)
        with tarfile.open(fileobj=io.BytesIO(archive)) as tree:
            names = {Path(item.name): item for item in tree if item.isfile()}
            target = Path("src/32/0")
            if len(names) != 4096 or target not in names or Path("src/ignored") in names:
                raise ValueError(f"Unexpected COPY contents in {self.display} image")
            value = tree.extractfile(names[target]).read()
        if value != (Path(project) / target).read_bytes():
            raise StaleCopy(f"{self.display} loaded stale bytes after a source edit")
        return value

    def cleanup(self):
        # Also catch a timed-out client that never received its container ID.
        ids = self.call("ps", "-aq", "--filter", "label=" + self.label).decode().split()
        if ids:
            self.call("rm", "-f", *ids)
        if self.tags:
            existing = set(self.call("image", "ls", "--format", "{{.Repository}}:{{.Tag}}",
                                     self.name).decode().split())
            tags = sorted(existing.intersection(self.tags))
            if tags:
                self.call("image", "rm", "--no-prune", *tags)


class StaleCopy(ValueError):
    pass


def visible_memory(data):
    fields = {}
    for line in data.splitlines():
        if line.startswith((b"MemTotal:", b"MemAvailable:")):
            name, value, unit = line.split()
            if unit != b"kB":
                raise ValueError("Unexpected /proc/meminfo units")
            fields[name] = int(value)
    total, available = fields.get(b"MemTotal:", 0), fields.get(b"MemAvailable:", 0)
    if not 0 < available <= total:
        raise ValueError("Invalid container memory reading")
    return {"visible_used": (total - available) / 1024, "visible_total": total / 1024}


def comparison(roka, peers):
    engines = {"roka": roka, **peers}

    def shared(section, key=None):
        rows = {}
        for name in roka.get(section, {}):
            if not all(name in data.get(section, {}) for data in peers.values()):
                continue
            stats = {engine: data[section][name] for engine, data in engines.items()}
            if key:
                stats = {engine: values[key] for engine, values in stats.items()}
            rows[name] = {stat: {engine: values[stat] for engine, values in stats.items()}
                          for stat in ("median", "p95")}
        return rows

    result = {"timing_ms": shared("timing_ms"),
              "container_visible_used_mib": shared("memory_mib", "visible_used")}
    if "network" in roka:
        result["network"] = shared("network")
    return result


def measure(home, suite, *, image="alpine:3.22", comparison_id=None, peer=None):
    command = peer.command if peer else [str(Path.cwd() / "roka")]
    env = peer.env if peer else dict(os.environ, HOME=str(home))

    def progress(message):
        print(f"[{peer.display if peer else 'Roka'}] {message}", file=sys.stderr, flush=True)

    prefix = peer.name + "-" if peer else ""
    errors = {}
    samples = {}

    def record(name, start):
        samples.setdefault(name, []).append((perf_counter_ns() - start) / 1e6)

    def run(*args, metric=None, expected=None):
        build = peer and args[0] == "build"
        actual = peer.build(*args[1:]) if build else args
        start = perf_counter_ns()
        data = subprocess.check_output([*command, *actual], env=env, timeout=180)
        if metric:
            record(metric, start)
        if expected is not None and data.strip() != expected:
            raise ValueError(f"Unexpected {args[0]} output: {data!r}")
        if build and "tree-bench" in args:
            return peer.tree_value(args[1])
        return data.strip()

    launch = ("run", "--label", peer.label) if peer else ("run",)
    probe = (*launch, "--rm", image, "echo", "ready")
    project = home / "project"
    project.mkdir()
    (project / "Dockerfile").write_text('FROM scratch\nCOPY data /data\n')
    (project / "data").write_bytes(bytes(range(256)) * 16384)
    build = ("build", str(project), "-t", "copy-bench")
    timings = suite in ("all", "timing")
    memories = suite in ("all", "memory")
    network_suite = suite == "network"
    ram = {}
    net = {}
    if not network_suite:
        if not peer:
            baseline = processes()
            run("machine", "start", metric="first_boot" if timings else None)
        progress("Pulling Alpine")
        run("pull", image)
        if timings:
            if not peer:
                for _ in range(3):
                    run("machine", "stop")
                    baseline = processes()
                    run("machine", "start", metric="boot")
            run(*build)
        run(*probe, expected=b"ready")

    def sample(phase, count):
        progress(f"Sampling memory with {count} containers" if phase.isdigit()
                 else f"Sampling memory {phase.replace('-', ' ')}")
        sleep(5)
        readings = []
        for i in range(5):
            if i:
                sleep(1)
            reading = {} if peer else sample_memory(home, baseline, count)
            if comparison_id and count:
                reading.update(visible_memory(run("exec", running[0], "cat", "/proc/meminfo")))
            readings.append(reading)
        ram[phase] = {key: summary([r[key] for r in readings])
                      for key in sorted(set.intersection(*(set(r) for r in readings)))}

    def remove(name):
        run("stop", "-t", "1", name)
        run("rm", name)

    if memories:
        running = []
        try:
            if not peer:
                sample("0", 0)
            for count in (1, 10, 50):
                while len(running) < count:
                    name = f"{prefix}bench-{len(running)}"
                    run(*launch, "-d", "--name", name, image, "sleep", "3600")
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
        if not peer:
            progress("Waiting 40 seconds to measure idle memory")
            sleep(40)
            # Retain the historical key for comparisons with older bundles.
            sample("idle-after-reclaim", 0)

    if timings:
        progress("Running 20 startup, exec, burst and cached build trials")
        run(*probe, expected=b"ready")
        idle = prefix + "idle"
        run(*launch, "-d", "--name", idle, image, "sleep", "600")
        try:
            with ThreadPoolExecutor(max_workers=4) as pool:
                for _ in range(20):
                    # All clocks stay on the Mac. The guest has its own timebase.
                    start = perf_counter_ns()
                    with subprocess.Popen([*command, *probe], env=env, stdout=subprocess.PIPE, bufsize=0) as proc:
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
                    run("exec", idle, "echo", "ready", metric="exec", expected=b"ready")
                    start = perf_counter_ns()
                    jobs = [pool.submit(run, *probe, expected=b"ready") for _ in range(4)]
                    for job in jobs:
                        job.result()
                    record("burst_4", start)
                    run(*build, metric="cached_copy_4mib")
        finally:
            remove(idle)
        progress("Measuring warm pull latency")
        for _ in range(PULL_RUNS):
            run("pull", image, metric="pull_warm")
        progress(f"Measuring bulk stdout ({STDOUT_MIB} MiB)")
        stream_size = STDOUT_MIB * 1024 * 1024
        stream = (*launch, "--rm", image, "head", "-c", str(stream_size), "/dev/zero")
        for trial in range(-1, IO_RUNS):
            elapsed = stream_run([*command, *stream], env, stream_size)
            if trial >= 0:
                samples.setdefault(f"stdout_{STDOUT_MIB}mib", []).append(elapsed / 1e6)
        progress(f"Measuring volume write and read ({VOLUME_MIB} MiB)")
        volume = f"roka-bench-{uuid.uuid4().hex}"
        volume_size = VOLUME_MIB * 1024 * 1024
        write_key = f"volume_write_{VOLUME_MIB}mib"
        read_key = f"volume_read_{VOLUME_MIB}mib"

        def dd(args, expected):
            result = subprocess.run([*command, *args], env=env, check=False, capture_output=True, timeout=180)
            if result.returncode or dd_bytes(result.stderr + result.stdout) != expected:
                raise ValueError(f"Unexpected dd result {result.returncode}: {result.stderr[:200]!r}")

        try:
            for trial in range(-1, IO_RUNS):
                start = perf_counter_ns()
                dd((*launch, "--rm", "-v", f"{volume}:/d", image, "dd", "if=/dev/zero",
                    "of=/d/f", "bs=1M", f"count={VOLUME_MIB}", "conv=fsync"), volume_size)
                elapsed = perf_counter_ns() - start
                if trial >= 0:
                    samples.setdefault(write_key, []).append(elapsed / 1e6)
            for trial in range(-1, IO_RUNS):
                start = perf_counter_ns()
                dd((*launch, "--rm", "-v", f"{volume}:/d", image, "dd", "if=/d/f",
                    "of=/dev/null", "bs=1M"), volume_size)
                elapsed = perf_counter_ns() - start
                if trial >= 0:
                    samples.setdefault(read_key, []).append(elapsed / 1e6)
        finally:
            try:
                run("volume", "rm", volume)
            except (OSError, subprocess.SubprocessError):
                pass
        progress(f"Measuring density with {DENSITY} containers")
        for trial in range(-1, IO_RUNS):
            names = [f"{prefix}density-{i}" for i in range(DENSITY)]
            started = []
            try:
                start = perf_counter_ns()
                for name in names:
                    run(*launch, "-d", "--name", name, image, "sleep", "3600")
                    started.append(name)
                elapsed = perf_counter_ns() - start
            finally:
                with ThreadPoolExecutor(max_workers=4) as pool:
                    list(pool.map(remove, started))
            if trial >= 0:
                samples.setdefault(f"density_{DENSITY}", []).append(elapsed / 1e6)
        progress("Testing cached and edited builds with 4,096 files")
        try:
            measure_copy_tree(home / "tree", run, marker=comparison_id)
        except StaleCopy as error:
            if not peer:
                raise
            # Never turn a stale BuildKit cache hit into a speedup.
            for key in ("cached_copy_4096_files", "edited_copy_4096_files"):
                samples.pop(key, None)
            errors["preserved_mtime"] = str(error)
        if comparison_id:
            progress("Repeating the tree test with updated timestamps")
            measure_copy_tree(home / "fresh", run, preserve_time=False, marker=comparison_id)
    if network_suite:
        progress("Pulling network benchmark images")
        run("pull", IPERF_IMAGE)
        run("pull", HTTP_IMAGE)
        progress("Measuring iperf3 and HTTP connection throughput")
        port = free_port()
        mapping = f"{port}:5201" if not peer else f"127.0.0.1:{port}:5201"
        server = f"{prefix}iperf"
        run(*launch, "-d", "--name", server, "-p", mapping, IPERF_IMAGE, "-s")
        try:
            wait_tcp(port)
            for name, parallel in (("iperf_single_gbps", 1), ("iperf_parallel_gbps", 4)):
                for trial in range(-1, NETWORK_RUNS):
                    args = ["iperf3", "-c", "127.0.0.1", "-p", str(port),
                            "-t", str(NETWORK_SECONDS), "-J"]
                    if parallel > 1:
                        args += ["-P", str(parallel)]
                    result = subprocess.run(args, check=False, capture_output=True, timeout=NETWORK_SECONDS + 30)
                    if result.returncode:
                        raise RuntimeError(f"iperf3 failed: {result.stderr.decode('utf-8', 'replace')[:300]}")
                    value = iperf_gbps(result.stdout)
                    if trial >= 0:
                        net.setdefault(name, []).append(value)
        finally:
            remove(server)
        port = free_port()
        mapping = f"{port}:80" if not peer else f"127.0.0.1:{port}:80"
        server = f"{prefix}http"
        run(*launch, "-d", "--name", server, "-p", mapping, HTTP_IMAGE)
        try:
            wait_http(port)
            for trial in range(-1, NETWORK_RUNS):
                start = perf_counter_ns()
                http_requests(port, HTTP_REQUESTS)
                elapsed = (perf_counter_ns() - start) / 1e9
                if trial >= 0:
                    net.setdefault("http_connections_s", []).append(HTTP_REQUESTS / elapsed)
        finally:
            remove(server)
    result = {"timing_ms": {k: summary(v) for k, v in samples.items()} if timings else {},
              "memory_mib": ram}
    if network_suite:
        result["network"] = {k: summary(v) for k, v in net.items()}
    if errors:
        result["validation_errors"] = errors
    return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--suite", choices=["all", "timing", "memory", "network"], default="all")
    parser.add_argument("--compare", choices=["orbstack", "docker", "all"],
                        help="also measure OrbStack, Docker Desktop or both local engines")
    args = parser.parse_args()
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        sys.exit("Requires an Apple Silicon Mac")
    if args.suite == "network" and not shutil.which("iperf3"):
        sys.exit("The network suite requires iperf3 on PATH")
    if not subprocess.check_output(["./roka-vm", "--check"]).strip().endswith(b"true"):
        sys.exit("Hardware virtualization unavailable")
    keys = ("orbstack", "docker") if args.compare == "all" else ([args.compare] if args.compare else [])
    engines = {}
    for key in keys:
        try:
            engines[key] = DockerEngine(key)
        except (OSError, subprocess.SubprocessError, ValueError) as error:
            sys.exit(f"{key} setup failed. Check the Docker context, Buildx and Docker Hub access.\n{error}")
    shared = {}
    if engines:
        images = {engine.image for engine in engines.values()}
        if len(images) != 1:
            sys.exit("Selected engines resolved different Alpine digests")
        shared = {"image": images.pop(), "comparison_id": uuid.uuid4().hex[:8].encode()}
    root = Path(tempfile.mkdtemp(prefix="roka-bench.", dir="/tmp"))
    try:
        result = measure(root, args.suite, **shared)
    finally:
        # Leave evidence and the data disk intact if shutdown fails.
        stopped = subprocess.run(["./roka", "machine", "stop"], env=dict(os.environ, HOME=str(root)),
                                 stdout=subprocess.DEVNULL, timeout=60, check=False)
        if stopped.returncode:
            sys.exit(f"Unable to stop benchmark VM. See {root}/.roka/machine.log")
        shutil.rmtree(root)
    peers = {}
    for key, engine in engines.items():
        with tempfile.TemporaryDirectory(prefix=f"roka-{key}.", dir="/tmp") as other:
            try:
                readings = measure(Path(other), args.suite, peer=engine, **shared)
            finally:
                engine.cleanup()
        peers[key] = {**engine.metadata, **readings}
    if peers:
        result.update(image=shared["image"], comparison=comparison(result, peers), **peers)
    commit = Path("revision")
    print(json.dumps({"platform": "macos-arm64", "macos": platform.mac_ver()[0],
                      "commit": commit.read_text().strip() if commit.exists() else None,
                      "suite": args.suite, **result}, indent=2))


if __name__ == "__main__":
    main()
