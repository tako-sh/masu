"""Run with xvfb-run -a python3 tests/desktop.py."""

import importlib.util
import json
import time
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "manager", Path(__file__).parents[1] / "src/desktop.py"
)
manager = importlib.util.module_from_spec(spec)
spec.loader.exec_module(manager)
window = manager.tk.Tk()
log = []
task = {
    "id": "a" * 64,
    "name": "app",
    "state": "running",
    "image": "web",
    "ports": [[4567, 80]],
    "udp_ports": [[1234, 53]],
}


def engine(*args):
    log.append(args)
    if args[0] == "ps":
        return json.dumps([task])
    if args[0] == "stop":
        task["state"] = "exited"
    return "booted"


def settle():
    end = time.monotonic() + 5
    while app.busy:
        assert time.monotonic() < end
        window.update()
        time.sleep(0.005)
    window.update()


app = manager.Desktop(window, engine)
settle()
app.table.selection_set(task["id"])
window.update()
assert "1234 → 53/udp" in app.table.item(task["id"], "values")[3]
app.buttons["Logs"].invoke()
settle()
assert "booted" in app.output.get("1.0", "end")
app.buttons["Stop"].invoke()
settle()
assert ("stop", task["id"]) in log
assert app.buttons["Start"].instate(["!disabled"])
app.query.set("nothing")
assert not app.table.get_children()
assert app.buttons["Start"].instate(["disabled"])
window.destroy()
app.worker.shutdown()
