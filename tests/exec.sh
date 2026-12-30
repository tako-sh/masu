#!/usr/bin/env bash
# Exercise the installed CLI, supervisor and launcher against the static
# BusyBox image built in tests/runtime.sh on a dedicated runner.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]

python3 -u - <<'PY'
from pathlib import Path
import json
import os
import pty
import select
import signal
import subprocess
import termios
import time

name = "exec-fixture"
box = "/bin/busybox"

def roka(*args, code=0, data=b""):
    result = subprocess.run(["roka", *args], input=data, capture_output=True, timeout=20)
    assert result.returncode == code, (args, result.returncode, result.stderr[:1000])
    return result

def until(fd, expected):
    deadline = time.monotonic() + 10
    output = b""
    while expected not in output:
        remaining = deadline - time.monotonic()
        assert remaining > 0 and select.select([fd], [], [], remaining)[0], (expected, output)
        chunk = os.read(fd, 4096)
        assert chunk, (expected, output)
        output += chunk

def terminal():
    master, slave = pty.openpty()
    termios.tcsetwinsize(slave, (33, 97))
    original = termios.tcgetattr(slave)
    # Opening /dev/tty verifies that the child has a controlling terminal.
    command = """
        /bin/busybox stty size </dev/tty || exit 2
        while [ "$(/bin/busybox stty size </dev/tty)" != '41 117' ]; do
            /bin/busybox sleep 0.05
        done
        echo resized
        read -r line
        echo "got-$line"
        exit 29
    """
    child = subprocess.Popen(["roka", "exec", "-it", name, box, "sh", "-c", command],
                             stdin=slave, stdout=slave, stderr=slave)
    try:
        until(master, b"33 97")
        termios.tcsetwinsize(slave, (41, 117))
        child.send_signal(signal.SIGWINCH)
        until(master, b"resized")
        os.write(master, b"answer\n")
        until(master, b"got-answer")
        assert child.wait(timeout=10) == 29
        assert termios.tcgetattr(slave) == original, "terminal settings were not restored"
    finally:
        if child.poll() is None:
            child.kill()
            child.wait(timeout=5)
        os.close(master)
        os.close(slave)

def session():
    # Leave a descendant so killing the helper alone cannot pass the test.
    script = "/bin/busybox sleep 120 & echo ready; wait"
    child = subprocess.Popen(["roka", "exec", "--stream", name, box, "sh", "-c", script],
                             stdout=subprocess.PIPE)
    until(child.stdout.fileno(), b"ready")
    return child

def leaves(count):
    deadline = time.monotonic() + 10
    while True:
        found = set(group.glob(".exec-*"))
        if len(found) == count:
            return found
        assert time.monotonic() < deadline, (count, found)
        time.sleep(.05)

task = roka("run", "-d", "--name", name, "localhost/roka-build:test",
            box, "sleep", "300").stdout.decode().strip()
pid = json.loads(roka("inspect", name).stdout)["pid"]
parent = subprocess.check_output(["systemctl", "--user", "show", "roka-runtime-anchor.service",
                                  "-p", "ControlGroup", "--value"], text=True).strip()
group = Path("/sys/fs/cgroup") / parent.lstrip("/") / f"roka-{task}.scope"
assert group.is_dir()

# Diagnostics keep their cap. Both streaming modes can exceed it. Binary
# duplex input must never enter the stderr stream or be transformed as text.
big = [name, box, "head", "-c", "131072", "/dev/zero"]
assert b"64 KiB" in roka("exec", *big, code=1).stderr
assert roka("exec", "--stream", *big).stdout == bytes(131072)
data = bytes(range(256)) * 4096
transfer = roka("exec", "-i", name, box, "sh", "-c",
                "/bin/busybox cat; printf separate >&2; exit 42", code=42, data=data)
assert transfer.stdout == data and transfer.stderr == b"separate"
terminal()

# One dropped connection must reclaim exactly its own command tree. A live
# session must allow both a bounded diagnostic and a concurrent task stop.
survivor = session()
first = leaves(1)
cancelled = session()
leaves(2)
cancelled.kill()
assert cancelled.wait(timeout=5) == -signal.SIGKILL
assert leaves(1) == first
assert survivor.poll() is None
assert json.loads(roka("inspect", name).stdout)["pid"] == pid
assert roka("exec", name, box, "echo", "alive").stdout == b"alive\n"
roka("stop", "-t", "1", name)
assert survivor.wait(timeout=10) == 137
leaves(0)
roka("rm", name)
assert not group.exists()
print("Streaming exec, terminal resize, disconnect cleanup and concurrent stop passed")
PY
