"""Exercise the same guest vsock endpoint used by Virtualization.framework."""
import http.client
import json
import socket
import struct
import sys
import time
from concurrent.futures import ThreadPoolExecutor


def connect(request):
    stream = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    stream.settimeout(35)
    stream.connect((73, 4050))
    data = json.dumps(request).encode()
    stream.sendall(struct.pack(">I", len(data)) + data)
    return stream


def payload(reader):
    size, = struct.unpack(">I", reader.read(4))
    if size > 1024 * 1024:
        raise ValueError("Invalid frame size")
    data = reader.read(size)
    if len(data) != size:
        raise EOFError("Guest disconnected")
    return data


def command(args, expected_ports=None):
    out, err = bytearray(), bytearray()
    with connect({"Execute": args}) as sock, sock.makefile("rb") as reader:
        while True:
            kind = reader.read(1)
            if kind == b"\x01":
                out += payload(reader)
            elif kind == b"\x02":
                err += payload(reader)
            elif kind == b"\x03":
                if payload(reader) != b"\0":
                    raise RuntimeError(err.decode())
                if expected_ports is not None:
                    sock.sendall(b"\x04")
                    assert json.loads(payload(reader))["ports"] == expected_ports
                return out
            else:
                raise RuntimeError(f"Guest stream ended early: {err!r}")


with connect("State") as sock, sock.makefile("rb") as reader:
    assert json.loads(payload(reader)) == {"containers": 0, "ports": []}
# The first Docker request starts the guest adapter, then switches from
# framed messages to raw HTTP. Closing a connection must allow a new one.
for _ in range(2):
    with connect("Docker") as sock, sock.makefile("rb") as reader:
        assert json.loads(payload(reader)) == {"Ok": None}
        sock.sendall(b"GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        response = reader.read()
        assert response.startswith(b"HTTP/1.1 200 ") and response.endswith(b"OK"), response
for host_config in (
    {"Binds": ["/tmp:/data"]},
    {"Mounts": [{"Type": "bind", "Source": "/tmp", "Target": "/data"}]},
    {"PortBindings": {"53/udp": [{"HostPort": "18081"}]}},
    {"PortBindings": {"80/tcp": [{"HostPort": "80"}]}},
):
    with connect("Docker") as sock, sock.makefile("rb") as reader:
        assert json.loads(payload(reader)) == {"Ok": None}
        body = json.dumps({"Image": "probe", "HostConfig": host_config}).encode()
        sock.sendall(b"POST /containers/create HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
                     b"Content-Type: application/json\r\nContent-Length: %d\r\n\r\n" % len(body) + body)
        response = reader.read()
        assert response.startswith(b"HTTP/1.1 501 "), response
with connect("Reclaim") as sock, sock.makefile("rb") as reader:
    reclaimed = json.loads(payload(reader))
    assert reclaimed.get("Ok", "").startswith("/home:"), reclaimed
with connect("Memory") as sock, sock.makefile("rb") as reader:
    mem, count = json.loads(payload(reader))
    assert count == 0
    assert 0 < mem["available_kib"] <= mem["total_kib"]
assert b"PORTS" in command({"Ps": {"all": False}})
assert json.loads(command({"Ps": {"all": True, "json": True}})) == []
assert command({"Save": {"image": "probe"}})[257:262] == b"ustar"
run = {
    "detach": False, "rm": True, "name": None, "publish": [], "env": [],
    "user": None, "memory": None, "cpus": None, "read_only": False,
    "image": "probe", "command": [],
}
assert command({"Run": run}).strip().isdigit()
# Share the agent and launch workers across simultaneous foreground clients.
with ThreadPoolExecutor(max_workers=4) as pool:
    stamps = list(pool.map(command, [{"Run": run}] * 8))
    assert all(stamp.strip().isdigit() for stamp in stamps)
with connect("State") as sock, sock.makefile("rb") as reader:
    assert json.loads(payload(reader)) == {"containers": 0, "ports": []}
# A bad lookup must reach stderr, with a nonzero exit code.
try:
    command({"Inspect": {"container": "no-such-container"}})
except RuntimeError as error:
    if "no such container" not in str(error):
        raise
else:
    sys.exit("Expected missing container to fail")
# A slow first frame cannot block other clients of the long-lived agent.
with socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM) as slow:
    slow.connect((73, 4050))
    slow.sendall(b"\0")
    with ThreadPoolExecutor(max_workers=6) as pool:
        replies = list(pool.map(command, [{"Ps": {"all": False}}] * 12))
        assert all(b"PORTS" in reply for reply in replies)

# A guest container reaches only a port explicitly offered by the host.
with connect({"Host": {"Listen": {"port": 19080, "protocol": "tcp"}}}) as control, \
        control.makefile("rb") as reader, ThreadPoolExecutor(max_workers=1) as pool:
    assert reader.read(2) == bytes(2)
    request = dict(run, image="registry-probe", command=[
        "/bin/busybox", "wget", "-T", "10", "-qO-", "http://host.docker.internal:19080/"
    ])
    result = pool.submit(command, {"Run": request})
    token, = struct.unpack(">Q", reader.read(8))
    with connect({"Host": {"Connect": token}}) as connection:
        assert connection.recv(4096).startswith(b"GET ")
        connection.sendall(b"HTTP/1.0 200 OK\r\nContent-Length: 4\r\n\r\nhost")
        assert result.result(timeout=15) == b"host"

# Test a live port end-to-end, including removal of the forwarding lease.
web = dict(run, detach=True, rm=False, name="web", publish=[[18081, 8080]],
           command=["/probe", "ready"])
web_id = command({"Run": web}, [18081]).strip().decode()
assert len(web_id) == 64
with connect("Docker") as sock, sock.makefile("rb") as reader:
    assert json.loads(payload(reader)) == {"Ok": None}
    sock.sendall(b"GET /containers/web/json HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    with http.client.HTTPResponse(sock) as response:
        response.begin()
        assert response.status == 200
        info = json.load(response)
        assert info["Id"] == web_id and info["Config"]["Image"] == "probe"
        assert info["NetworkSettings"]["Ports"]["8080/tcp"][0]["HostPort"] == "18081"
assert json.loads(command({"Health": {"container": "web"}}))["id"] == web_id
stats = json.loads(command({"Stats": {"containers": ["web"]}}))[web_id]
assert stats["memory_bytes"] > 0 and stats["cpu_usage_micros"] is not None
assert command({"Exec": {"container": "web", "command": ["/probe"]}}).strip().isdigit()
assert command({"Exec": {"container": "web", "command": ["/probe"], "stream": True}}).strip().isdigit()
with connect("State") as sock, sock.makefile("rb") as reader:
    assert json.loads(payload(reader)) == {"containers": 1, "ports": [18081]}
with connect({"Forward": 18081}) as sock, sock.makefile("rb") as reader:
    sock.sendall(b"GET / HTTP/1.0\r\n\r\n")
    assert reader.read().endswith(b"ready")
command({"Stop": {"container": "web", "time": 1}})
command({"Rm": {"container": "web"}}, [])
with connect("State") as sock, sock.makefile("rb") as reader:
    assert json.loads(payload(reader)) == {"containers": 0, "ports": []}
with connect({"Forward": 18081}) as sock:
    try:
        assert sock.recv(1) == b""
    except ConnectionResetError:
        pass


def wait_for_count(count):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        with connect("State") as sock, sock.makefile("rb") as reader:
            if json.loads(payload(reader))["containers"] == count:
                return
        time.sleep(.1)
    sys.exit(f"Expected {count} containers after foreground connection change")


# A disconnected client must still get the cleanup promised by --rm.
hold = dict(run, command=["/probe", "hold"])
with connect({"Execute": {"Run": hold}}):
    wait_for_count(1)
wait_for_count(0)
print("Guest bridge verified")
