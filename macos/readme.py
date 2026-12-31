"""Refresh macOS README charts from a benchmark.py comparison."""
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "benchmarks"))
from charts import chart

ENGINES = {"roka": "Roka", "orbstack": "OrbStack", "docker": "Docker"}
ASSETS = Path(__file__).resolve().parent.parent / "assets"


def refresh(data):
    if data.get("platform") != "macos-arm64" or data.get("suite") != "all":
        raise ValueError("Expected a complete macOS benchmark comparison")
    times = data["comparison"]["timing_ms"]
    memory = data["comparison"]["container_visible_used_mib"]
    keys = [key for key in ENGINES if key == "roka" or key in data]
    if len(keys) < 2:
        raise ValueError("Missing comparison engines")
    names = [ENGINES[key] for key in keys]

    def column(table, key):
        return [table[key]["median"][engine] for engine in keys]

    speed = [
        ("First output", column(times, "first_byte")),
        ("run --rm", column(times, "run_rm")),
        ("exec", column(times, "exec")),
        ("Four parallel runs", column(times, "burst_4")),
    ]
    builds = [
        ("4 MiB cached", column(times, "cached_copy_4mib")),
        ("4,096 files cached", column(times, "cached_copy_4096_files_fresh_mtime")),
        ("One file edited", column(times, "edited_copy_4096_files_fresh_mtime")),
    ]
    ram = [
        (f"{count} container" + ("" if count == "1" else "s"), column(memory, count))
        for count in ("1", "10", "50")
    ]
    for name, columns in [
        ("speed", speed),
        ("build", builds),
        ("memory", ram),
    ]:
        for suffix, mobile in (("", False), ("-mobile", True)):
            (ASSETS / f"benchmark-macos-{name}{suffix}.svg").write_text(
                chart(columns, names, "MiB" if name == "memory" else "ms", mobile))


if __name__ == "__main__":
    refresh(json.loads(Path(sys.argv[1]).read_text()))
