"""Optional Linux network throughput suite. Run on a prepared benchmark VM."""
import http.client
import json
import os
import random
import shutil
import socket
import subprocess
import time
from pathlib import Path

from compare import ENGINES, finish, spawn

IPERF_IMAGE = "networkstatic/iperf3:latest"
HTTP_IMAGE = "nginx:alpine"
NETWORK_SECONDS = 5
PARALLEL = 4
HTTP_REQUESTS = 200
NETWORK_TRIALS = 3
NETWORK_METRICS = ("iperf-single", "iperf-parallel", "http-connections")
clock = time.monotonic_ns


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def mapping(engine, port, target):
    # Roka always binds published ports to loopback; Docker/Podman need it explicit.
    return f"{port}:{target}" if engine == "Roka" else f"127.0.0.1:{port}:{target}"


def wait_tcp(port, timeout=15):
    deadline = time.monotonic() + timeout
    while True:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=1):
                return
        except OSError:
            if time.monotonic() >= deadline:
                raise TimeoutError(f"TCP port {port} did not open")
            time.sleep(0.05)


def wait_http(port, timeout=15):
    deadline = time.monotonic() + timeout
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
        if time.monotonic() >= deadline:
            raise TimeoutError(f"HTTP port {port} did not become ready")
        time.sleep(0.05)


def iperf_gbps(output):
    data = json.loads(output)
    value = data["end"]["sum_received"]["bits_per_second"] / 1e9
    if not value > 0:
        raise ValueError(f"Invalid iperf rate: {value}")
    return value


def iperf(port, parallel):
    args = ["iperf3", "-c", "127.0.0.1", "-p", str(port), "-t", str(NETWORK_SECONDS), "-J"]
    if parallel > 1:
        args += ["-P", str(parallel)]
    result = subprocess.run(args, check=False, capture_output=True, timeout=NETWORK_SECONDS + 30)
    if result.returncode:
        raise RuntimeError(f"iperf3 failed: {result.stderr.decode('utf-8', 'replace')[:300]}")
    return iperf_gbps(result.stdout)


def http_throughput(port, count=HTTP_REQUESTS):
    start = clock()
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
    elapsed = (clock() - start) / 1e9
    return count / elapsed


def cleanup(engine, name):
    for args in (["stop", "-t", "0", name], ["rm", name]):
        subprocess.run([engine.lower(), *args], stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=60, check=False)


def measure_metric(engine, metric):
    if metric.startswith("iperf"):
        image, args, target = IPERF_IMAGE, ["-s"], 5201
    else:
        image, args, target = HTTP_IMAGE, [], 80
    port = free_port()
    name = f"bench-net-{metric}"
    finish(spawn([engine.lower(), "run", "-d", "--name", name, "-p",
                  mapping(engine, port, target), image, *args]), timeout=120)
    try:
        if metric.startswith("iperf"):
            wait_tcp(port)
            time.sleep(0.2)
            return iperf(port, PARALLEL if metric == "iperf-parallel" else 1)
        wait_http(port)
        return http_throughput(port)
    finally:
        cleanup(engine, name)


def main():
    if not shutil.which("iperf3"):
        raise SystemExit("The network suite requires iperf3 on PATH")
    Path("results").mkdir(exist_ok=True)
    for engine in ENGINES:
        print(f"Pulling images for {engine}", flush=True)
        for image in (IPERF_IMAGE, HTTP_IMAGE):
            finish(spawn([engine.lower(), "pull", image]), timeout=300)
    rng = random.Random(int(os.environ.get("REPLICA", "1")))
    with open("results/network.jsonl", "w", buffering=1) as f:
        for metric in NETWORK_METRICS:
            print(f"Measuring {metric}", flush=True)
            for trial in range(-1, NETWORK_TRIALS):
                engines = list(ENGINES)
                rng.shuffle(engines)
                for engine in engines:
                    value = measure_metric(engine, metric)
                    print(json.dumps({"engine": engine, "metric": metric,
                                      "trial": trial, "value": value}), file=f)


if __name__ == "__main__":
    main()
