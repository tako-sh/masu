"""Exercise the same guest vsock endpoint used by Virtualization.framework."""
import json
import socket
import struct
import sys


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


def command(args):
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
                return out
            else:
                raise RuntimeError(f"Guest stream ended early: {err!r}")


with connect("State") as sock, sock.makefile("rb") as reader:
    assert json.loads(payload(reader)) == {"containers": 0, "ports": []}
assert b"PORTS" in command({"Ps": {"all": False}})
run = dict(detach=False, rm=True, name=None, publish=[], env=[], user=None, memory=None,
           cpus=None, read_only=False, image="probe", command=[])
assert command({"Run": run}).strip().isdigit()
# A bad lookup must reach stderr, with a nonzero exit code.
try:
    command({"Inspect": {"container": "no-such-container"}})
except RuntimeError as error:
    if "no such container" not in str(error):
        raise
else:
    sys.exit("Expected missing container to fail")
print("Guest bridge verified")
