"""Refresh macOS README charts from a benchmark.py --compare orbstack JSON."""
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "benchmarks"))
from charts import chart

ENGINES = ("Roka", "OrbStack")
ASSETS = Path(__file__).resolve().parent.parent / "assets"


def pair(table, key):
    row = table[key]
    return [row["median"]["roka"], row["median"]["orbstack"]]


def refresh(data):
    if data.get("platform") != "macos-arm64" or data.get("suite") != "all":
        raise ValueError("Expected a complete macOS benchmark comparison")
    times = data["comparison"]["timing_ms"]
    memory = data["comparison"]["container_visible_used_mib"]
    speed = [
        ("First output", pair(times, "first_byte")),
        ("run --rm", pair(times, "run_rm")),
        ("exec", pair(times, "exec")),
        ("Four parallel runs", pair(times, "burst_4")),
    ]
    ram = [
        (f"{count} container" + ("" if count == "1" else "s"), pair(memory, count))
        for count in ("1", "10", "50")
    ]
    for name, columns in [
        ("speed", speed),
        ("memory", ram),
    ]:
        for suffix, mobile in (("", False), ("-mobile", True)):
            (ASSETS / f"benchmark-macos-{name}{suffix}.svg").write_text(
                chart(columns, ENGINES, "ms" if name == "speed" else "MiB", mobile))


if __name__ == "__main__":
    refresh(json.loads(Path(sys.argv[1]).read_text()))
