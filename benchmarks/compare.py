"""Run on the disposable VM prepared by setup.sh. No registry, no CLI shell wrappers."""
import asyncio
import hashlib
import json
import os
from pathlib import Path
import random
import secrets
import shutil
import socket
import subprocess
import sys
import time

PROBE = "localhost/masu-probe:test"
BUILT = "localhost/masu-build:test"
ENGINES = {
    "Masu": ["masu"],
    "Podman": ["podman"],
    "Docker": ["docker"],
    "nerdctl": ["nerdctl"],
}
ROUNDS = {"run": 24, "http": 12, "burst": 8, "exec": 24, "cached": 10, "rebuild": 10, "tree": 3}
BUILD_MODES = ("cached", "rebuild", "tree")
clock = time.monotonic_ns


def finish(proc, timeout=30):
    try:
        stdout, stderr = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
        raise
    if proc.returncode:
        raise RuntimeError(f"{proc.args}: {proc.returncode}\n{stderr.decode()}\n{stdout.decode()}")
    return stdout.strip()


def spawn(command):
    return subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def run_probe(cli, mode):
    if mode == "exec":
        command = [*cli, "exec", "bench-hold", "/probe"]
    else:
        command = [*cli, "run", "--rm", PROBE, "/probe"]
    start = clock()
    children = [spawn(command) for _ in range(4 if mode == "burst" else 1)]
    stamps = [int(finish(child)) for child in children]
    end = clock()
    if not all(start <= stamp <= end for stamp in stamps):
        raise ValueError(f"Unexpected probe clock {start}, {stamps}, {end}")
    if mode == "run":
        return {"startup": stamps[0] - start, "run-rm": end - start}
    return {mode: end - start}


async def request(port, nonce, ready):
    # A proxy may accept connections before the process starts listening.
    # A stalled connection must not block subsequent probes.
    try:
        async with asyncio.timeout(2):
            reader, writer = await asyncio.open_connection("127.0.0.1", port)
            try:
                writer.write(b"GET / HTTP/1.0\r\n\r\n")
                await writer.drain()
                header = await reader.readuntil(b"\r\n\r\n")
                data = await reader.readexactly(len(nonce))
                if header.startswith(b"HTTP/1.0 200 ") and data == nonce and not ready.done():
                    ready.set_result(clock())
            finally:
                writer.close()
    except (OSError, asyncio.IncompleteReadError):
        pass


async def http_ready(engine, cli):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    mapping = f"{port}:8080"
    if engine != "Masu":  # Masu always binds loopback
        mapping = "127.0.0.1:" + mapping
    nonce = secrets.token_hex(8)
    command = [*cli, "run", "--rm", "-p", mapping, PROBE, "/probe", nonce]
    ready = asyncio.get_running_loop().create_future()
    pending = set()
    start = clock()
    proc = spawn(command)
    try:
        async with asyncio.timeout(15):
            while not ready.done():
                task = asyncio.create_task(request(port, nonce.encode(), ready))
                pending.add(task)
                task.add_done_callback(pending.discard)
                await asyncio.wait([ready], timeout=0.002)
                if proc.poll() is not None and not ready.done():
                    await asyncio.wait_for(ready, timeout=1)
        return {"http": ready.result() - start}
    finally:
        for task in pending:
            task.cancel()
        await asyncio.gather(*pending, return_exceptions=True)
        finish(proc)


def build(cli, mode):
    flags = [] if mode == "cached" else ["--no-cache"]
    context = "tree" if mode == "tree" else "context"
    command = [*cli, "build", *flags, "--network", "none", "-t", BUILT, context]
    start = clock()
    finish(spawn(command), timeout=90)
    return {mode: clock() - start}


def measure(engine, mode):
    cli = ENGINES[engine]
    if mode == "http":
        return asyncio.run(http_ready(engine, cli))
    if mode in BUILD_MODES:
        return build(cli, mode)
    return run_probe(cli, mode)


def invoke(engine, mode):
    # nerdctl needs root. Launch its measurement worker outside the timed region.
    if engine == "nerdctl":
        return json.loads(subprocess.check_output(["sudo", "-n", sys.executable, __file__, mode]))
    return measure(engine, mode)


def control(engine, *args):
    prefix = ["sudo", "-n"] if engine == "nerdctl" else []
    return finish(spawn([*prefix, *ENGINES[engine], *args]))


def prepare_context():
    # Fixed 4 MiB of incompressible data. The RUN result is checked after each block.
    root = Path("context")
    root.mkdir()
    data = random.Random(307).randbytes(4 * 1024 * 1024)
    (root / "data").write_bytes(data)
    shutil.copy(shutil.which("busybox"), root / "busybox")
    (root / "Dockerfile").write_text(
        'FROM scratch\n'
        'COPY busybox /bin/busybox\n'
        'COPY data /data\n'
        'RUN ["/bin/busybox","sh","-c","/bin/busybox sha256sum /data > /result"]\n'
        'CMD ["/bin/busybox","cat","/result"]\n'
    )
    # Exercise successive filesystem changes with a large, mostly unchanged tree.
    tree = Path("tree")
    source = tree / "src"
    source.mkdir(parents=True)
    shutil.copy(root / "busybox", tree / "busybox")
    for i in range(8192):
        (source / str(i)).write_text(f"file-{i}\n")
    steps = ["echo first > /result", "/bin/busybox rm /src/1",
             "/bin/busybox ln /src/8191 /link", "/bin/busybox mv /src/2 /renamed",
             "test ! -e /src/1 && test -f /renamed && /bin/busybox cat /link >> /result"]
    (tree / "Dockerfile").write_text(
        "FROM scratch\nCOPY busybox /bin/busybox\nCOPY src/ /src/\n" +
        "".join("RUN " + json.dumps(["/bin/busybox", "sh", "-c", s]) + "\n" for s in steps))
    return hashlib.sha256(data).hexdigest().encode()


def main():
    expected = prepare_context()
    rng = random.Random(int(os.environ.get("RUNNER_INDEX", 1)))
    with open("results/samples.jsonl", "w", buffering=1) as f:
        for mode, count in ROUNDS.items():
            engines = list(ENGINES)
            if mode in BUILD_MODES:
                # Docker covers BuildKit. Standalone containerd has no builder.
                engines.remove("nerdctl")
            if mode == "exec":
                for engine in engines:
                    control(engine, "run", "-d", "--name", "bench-hold", PROBE, "/probe", "hold")
            print(f"Measuring {mode}")
            for i in range(-2, count):
                rng.shuffle(engines)
                for engine in engines:
                    if i == -2:
                        print(f"  {engine}", flush=True)
                    metrics = invoke(engine, mode)
                    sample = dict(engine=engine, trial=i, mode=mode, ns=metrics)
                    print(json.dumps(sample), file=f)
                    print("MEASUREMENT", json.dumps(sample))
            if mode == "exec":
                for engine in engines:
                    control(engine, "stop", "-t", "2", "bench-hold")
                    control(engine, "rm", "bench-hold")
            if mode in BUILD_MODES:
                for engine in engines:
                    output = control(engine, "run", "--rm", BUILT, "/bin/busybox", "cat", "/result")
                    valid = output == b"first\nfile-8191" if mode == "tree" else output.split()[0] == expected
                    if not valid:
                        raise ValueError(f"Incorrect result from {engine}: {output}")


if __name__ == "__main__":
    if len(sys.argv) == 2:
        print(json.dumps(measure("nerdctl", sys.argv[1])))
    else:
        main()
