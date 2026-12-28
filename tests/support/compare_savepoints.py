"""Run the same release test in two disposable checkouts with separate targets."""
import json
from pathlib import Path
import re
import shutil
from statistics import median
import subprocess
import sys


def build(root):
    print(root.name, subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=root, text=True).strip(), flush=True)
    result = subprocess.run([
        "cargo", "test", "--locked", "--release", "--test", "savepoint_cost_205",
        "--target-dir", str(root / "target"), "--no-run", "--message-format=json"
    ], cwd=root, text=True, stdout=subprocess.PIPE, check=True)
    for line in result.stdout.splitlines():
        event = json.loads(line)
        if event.get("executable") and event["target"]["name"] == "savepoint_cost_205":
            return event["executable"]
    raise RuntimeError("missing cost test binary")


def measure(executable):
    run = subprocess.run([executable, "--exact", "delta_cost", "--nocapture"],
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    print(run.stdout, flush=True)
    run.check_returncode()
    rows = {}
    for line in run.stdout.splitlines():
        if "delta=" in line:
            row = {k: int(v) for k, v in re.findall(r"(\w+)=(\d+)", line)}
            rows[row["delta"]] = row
    if set(rows) != {0, 1, 64, 256}:
        raise RuntimeError("incomplete benchmark output")
    return rows


def compare(control, candidate):
    if control == candidate:
        raise ValueError("separate checkouts required")
    test = "tests/savepoint_cost_205.rs"
    shutil.copyfile(candidate / test, control / test)
    builds = [build(control), build(candidate)]
    samples = [[], []]
    for trial in range(10):
        for side in ([0, 1] if trial % 2 == 0 else [1, 0]):
            print(f"trial={trial} side={side}", flush=True)
            samples[side].append(measure(builds[side]))
    failures = []
    for delta in (0, 1, 64, 256):
        for key in ("create_ns", "create_bytes", "create_calls", "undo_ns", "undo_bytes", "undo_calls"):
            old, new = [median(run[delta][key] for run in group) for group in samples]
            print(f"median delta={delta} {key} base={old} candidate={new}")
            if key.endswith("_ns"):
                # Compare mixed-workload marker latency. Rollback scaling has
                # its own in-process check in the Rust harness.
                if delta >= 64 and key == "create_ns" and new > old * 1.05:
                    failures.append((delta, key))
            elif new > old:
                failures.append((delta, key))
    if failures:
        raise RuntimeError(f"savepoint regressions: {failures}")


if __name__ == "__main__":
    compare(*(Path(arg).resolve() for arg in sys.argv[1:]))
