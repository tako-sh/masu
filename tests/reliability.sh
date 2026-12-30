#!/usr/bin/env bash
# Dedicated VMs only. The recovery tests stop the supervisor and inject a
# malformed record. Both modes use the packaged engine and tests/runtime.sh images.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
[[ $# == 0 || ( $# == 1 && $1 == --recovery-only ) ]]
if [[ $# == 0 ]]; then
    bash tests/disk-pressure.sh
fi

python3 -u - "$@" <<'PY'
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import http.client
import json
import os
import secrets
import select
import signal
import subprocess
import sys
import time

probe = "localhost/roka-probe:test"
busybox = "localhost/roka-build:test"
runtime = Path(os.environ["XDG_RUNTIME_DIR"]) / "roka-oci"
data = Path.home() / ".local/share/roka-runtime"
supervisor = "roka-runtime.service"
anchor = "roka-runtime-anchor.service"
network = "roka-runtime-network.service"

def run(*args, code=0):
    result = subprocess.run(args, capture_output=True, text=True, timeout=75)
    assert result.returncode == code, result
    return result

def roka(*args):
    return run("roka", *args).stdout.strip()

def inspect(name):
    return json.loads(roka("inspect", name))

def manager(*args):
    return run("systemctl", "--user", *args).stdout.strip()

def pid(unit):
    return int(manager("show", unit, "--property=MainPID", "--value"))

def eventually(condition, description):
    deadline = time.monotonic() + 15
    while not condition():
        if time.monotonic() >= deadline:
            raise RuntimeError("Timed out waiting for " + description)
        time.sleep(.1)

def recover():
    # Wait for real foreground output before killing the supervisor. The CLI
    # waiter must reconnect without submitting a second launch.
    manager("reset-failed", supervisor)
    command = """trap 'exit 42' USR1
echo once
while :; do /bin/busybox sleep 0.1; done"""
    cli = subprocess.Popen(["roka", "run", "--job", "--name", "oneshot", busybox,
                            "/bin/busybox", "sh", "-c", command], stdout=subprocess.PIPE)
    assert select.select([cli.stdout], [], [], 30)[0], "no job output"
    assert cli.stdout.readline() == b"once\n"
    before = inspect("oneshot")
    job_fd = os.pidfd_open(before["pid"])
    bundle = runtime / "tasks" / before["id"]
    claim = (bundle / "job.claim").read_bytes()
    old = pid(supervisor)
    manager("kill", "--kill-whom=main", "-s", "SIGKILL", supervisor)
    eventually(lambda: pid(supervisor) not in (0, old)
               and manager("show", supervisor, "-p", "ActiveState", "--value") == "active",
               "supervisor recovery")
    assert inspect("oneshot")["pid"] == before["pid"]

    # Exit both tasks during a complete outage. The job's independent
    # recorder can prove the result. The ordinary task has no surviving waiter.
    roka("run", "-d", "--name", "unobserved", probe, "/probe", "hold")
    ordinary_fd = os.pidfd_open(inspect("unobserved")["pid"])
    manager("stop", supervisor)
    signal.pidfd_send_signal(job_fd, signal.SIGUSR1)
    signal.pidfd_send_signal(ordinary_fd, signal.SIGKILL)
    eventually((bundle / "job.result").is_file, "independent job receipt")
    assert select.select([ordinary_fd], [], [], 10)[0], "ordinary task did not exit"
    os.close(job_fd)
    os.close(ordinary_fd)

    # A single bad bundle must be visible and suspend cleanup without
    # preventing recovery of other tasks.
    bad = runtime / "tasks" / secrets.token_hex(32)
    bad.mkdir(mode=0o700)
    (bad / "record.json").write_text("{")
    manager("start", supervisor)
    assert cli.wait(timeout=30) == 42
    assert cli.stdout.read() == b""
    assert inspect("oneshot")["exit_code"] == 42
    assert inspect("unobserved")["exit_code"] == -1
    assert bad.name in run("roka", "doctor", code=1).stdout
    assert "suspended" in run("roka", "image", "prune", code=1).stderr
    (bad / "record.json").unlink()
    bad.rmdir()
    manager("restart", supervisor)
    roka("doctor")
    roka("start", "oneshot")
    assert (bundle / "job.claim").read_bytes() == claim
    assert inspect("oneshot")["exit_code"] == 42
    assert roka("logs", "oneshot") == "once"
    assert inspect("unobserved")["exit_code"] == -1
    roka("rm", "oneshot")
    roka("rm", "unobserved")
    manager("reset-failed", supervisor)
    print("Job recovery, unknown exit, replay prevention and quarantine passed")

def request(port, token):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
    try:
        conn.request("GET", "/")
        response = conn.getresponse()
        assert response.status == 200 and response.read().decode() == token, token
    except (ConnectionError, http.client.RemoteDisconnected):
        return False
    finally:
        conn.close()
    return True

def cycle(slot, index):
    # Reuse the same eight names and ports across different workload types.
    name = f"cycle-{slot}"
    token = f"{name}-{index}"
    kind = (index + slot) % 10
    if kind == 0:
        roka("run", "-d", "--name", name, probe, "/probe", "hold")
        assert roka("exec", name, "/probe").isdigit()
        roka("stop", "-t", "1", name)
        roka("start", name)
        assert roka("exec", name, "/probe").isdigit()
        roka("stop", "-t", "1", name)
        roka("rm", name)
    elif kind == 1:
        port = 18100 + slot
        roka("run", "-d", "--name", name, "-p", f"{port}:8080", probe, "/probe", token)
        eventually(lambda: request(port, token), token)
        eventually(lambda: not inspect(name)["running"], token + " exit")
        assert inspect(name)["exit_code"] == 0, token
        roka("rm", name)
    else:
        code = (0, 1, 42, 255)[kind % 4]
        result = run("roka", "run", "--rm", "--name", name, busybox, "/bin/busybox", "sh",
                     "-c", 'printf "out-$1"; printf "err-$1" >&2; exit "$2"', "sh", token,
                     str(code), code=code)
        assert result.stdout == "out-" + token and result.stderr == "err-" + token, result

def resident_children(pids, groups):
    # Include reparented descendants in the service cgroups. The supervisor
    # can lazily grow its idle launcher pool to four even after warm-up.
    fixed = set()
    launchers = set()
    for unit, group in groups.items():
        members = {int(p) for file in group.rglob("cgroup.procs")
                   for p in file.read_text().split()}
        assert pids[unit] in members, (unit, members)
        for child in members - {pids[unit]}:
            args = (Path("/proc") / str(child) / "cmdline").read_bytes().split(b"\0")
            if (unit == supervisor and os.path.basename(args[0]) == b"roka-run"
                    and args[1:] == [b"serve-tasks", b""]):
                launchers.add(child)
            else:
                fixed.add((unit, child, os.path.basename(args[0])))
    assert len(launchers) <= 4, ("leaked launchers", launchers)
    # cgroup.procs omits zombies. Restrict ps to children of these processes.
    parents = set(pids.values()) | launchers | {p for _, p, _ in fixed}
    # Select the main processes as well so ps succeeds with zero children.
    rows = run("ps", "-p", ",".join(map(str, pids.values())), "--ppid",
               ",".join(map(str, parents)), "-o", "pid=,ppid=,stat=").stdout
    zombies = [line for line in rows.splitlines() if line.split()[2].startswith("Z")]
    assert not zombies, ("unreaped children", zombies)
    return fixed

def resources(pids, groups, expected_children):
    assert all(pid(unit) == expected for unit, expected in pids.items()), "service restarted"
    assert json.loads(roka("ps", "-a", "--json")) == []
    for directory in [runtime / "tasks", runtime / "networks", data / "logs", data / "writable"]:
        remaining = list(directory.iterdir())
        assert not remaining, remaining[:10]
    assert not list(groups[anchor].glob("roka-*.scope")), "leaked task cgroup"
    children = resident_children(pids, groups)
    assert children == expected_children, ("changed service children", children ^ expected_children)
    # Inspect the shared runtime mount namespace, including deleted bind
    # targets and overlay upperdirs, without counting unrelated host mounts.
    mounts = run("sudo", "-n", "cat", f"/proc/{pids[anchor]}/mountinfo").stdout
    roots = [f"{path}/" for path in [runtime / "tasks", runtime / "networks", data / "writable"]]
    leaked = [line.split()[4] for line in mounts.splitlines() if any(p in line for p in roots)]
    assert not leaked, ("leaked task mounts", leaked[:10])
    links = run("sudo", "-n", "nsenter", "--target", str(pids[anchor]), "--net",
                "ip", "-j", "link", "show", "type", "veth").stdout
    assert not json.loads(links), links
    stats = {}
    for unit, process in pids.items():
        proc = Path("/proc") / str(process)
        fds = run("sudo", "-n", "ls", "-1", str(proc / "fd")).stdout.splitlines()
        rss = next(line for line in (proc / "status").read_text().splitlines()
                   if line.startswith("VmRSS:"))
        stats[unit] = (len(fds), int(rss.split()[1]))
    return stats

def stress():
    pids = {unit: pid(unit) for unit in [supervisor, anchor, network]}
    groups = {unit: Path("/sys/fs/cgroup") / manager("show", unit, "-p", "ControlGroup",
                                                    "--value").lstrip("/") for unit in pids}
    assert all(group.name == unit and group.is_dir() for unit, group in groups.items())
    assert all(value > 1 for value in pids.values())
    expected_children = resident_children(pids, groups)
    with ThreadPoolExecutor(max_workers=8) as pool:
        def wave(first, count):
            def worker(slot):
                for index in range(first, first + count):
                    cycle(slot, index)
            list(pool.map(worker, range(8)))

        wave(-10, 10)  # Populate the bounded launcher pool before measuring.
        baseline = resources(pids, groups, expected_children)
        print("Baseline (open descriptors, RSS KiB)", baseline)
        for batch in range(10):
            wave(batch * 125, 125)
            current = resources(pids, groups, expected_children)
            print(f"{(batch + 1) * 1000}/10000 cycles", current)
            for unit, (fds, rss) in current.items():
                initial_fds, initial_rss = baseline[unit]
                # Allow lazy worker allocation and allocator high-water marks.
                assert fds <= initial_fds + 16, (unit, "descriptor growth")
                assert rss <= initial_rss + 65536, (unit, "RSS growth over 64 MiB")
    roka("doctor")

if len(sys.argv) == 2:
    recover()
else:
    stress()
PY
