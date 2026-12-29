"""Run the same release test in two disposable checkouts with separate targets."""
import json
import os
from pathlib import Path
import re
import shutil
from statistics import median
import subprocess
import sys


def build(root, target="savepoint_cost_205"):
    print(root.name, subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=root, text=True).strip(), flush=True)
    result = subprocess.run([
        "cargo", "test", "--locked", "--release", "--test", target,
        "--target-dir", str(root / "target"), "--no-run", "--message-format=json"
    ], cwd=root, text=True, stdout=subprocess.PIPE, check=True)
    for line in result.stdout.splitlines():
        event = json.loads(line)
        if event.get("executable") and event["target"]["name"] == target:
            return event["executable"]
    raise RuntimeError(f"missing binary for {target}")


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


SIZES = (0, 1, 64, 256, 512)


def profile(executable, reverse):
    env = os.environ.copy()
    env.pop("KLEIO_REVERSE", None)
    if reverse:
        env["KLEIO_REVERSE"] = "1"
    run = subprocess.run([executable, "--ignored", "--exact", "rollback_profile", "--nocapture"],
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env, text=True)
    print(run.stdout, flush=True)
    run.check_returncode()
    rows = {}
    for line in run.stdout.splitlines():
        if "window delta=" in line:
            row = {k: int(v) for k, v in re.findall(r"(\w+)=(\d+)", line)}
            if row["samples"] < 3 or row["elapsed_ns"] < 500_000_000:
                raise RuntimeError(f"incomplete window: {line}")
            rows[row["delta"]] = row
    if set(rows) != set(SIZES):
        raise RuntimeError("missing rollback window")
    return rows


def check_pairs(samples):
    failures = []
    for delta in SIZES:
        for key in ("create_ns", "undo_ns"):
            pairs = [(a[delta][key], b[delta][key]) for a, b in zip(*samples, strict=True)]
            if len(pairs) != 10 or any(min(a, b) <= 0 for a, b in pairs):
                raise RuntimeError("incomplete or zero timing")
            ratio = median(b / a for a, b in pairs)
            slower = sum(b > a for a, b in pairs)
            print(f"paired delta={delta} {key} ratio={ratio:.4f} slower={slower}/10")
            # Require both a material change and consistent direction.
            if ratio > 1.05 and slower >= 8:
                failures.append((delta, key))
    return failures


def heap(executable):
    run = subprocess.run([executable, "--nocapture", "--test-threads=1"],
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    print(run.stdout, flush=True)
    run.check_returncode()
    rows = {}
    for line in run.stdout.splitlines():
        match = re.search(r"(marker delta|heap delta|frame size)=(\d+)", line)
        if match:
            rows[match.groups()] = {k: int(v) for k, v in re.findall(r"(\w+)=(-?\d+)", line)}
    expected = {(label, str(d)) for label in ("marker delta", "heap delta") for d in SIZES}
    expected.update(("frame size", str(size)) for size in (0, 48, 65536))
    if set(rows) != expected:
        raise RuntimeError("incomplete heap results")
    return rows


def compare_heap(control, candidate):
    name = "savepoint_heap_211"
    test = f"tests/{name}.rs"
    shutil.copyfile(candidate / test, control / test)
    base, new = [heap(build(root, name)) for root in (control, candidate)]
    for case, row in base.items():
        if case[0] == "marker delta" and any(new[case][k] for k in ("calls", "bytes", "peak", "net")):
            raise RuntimeError(f"{case} expected an allocation-free marker: {new[case]}")
        for key in ("calls", "bytes", "peak", "net"):
            if new[case][key] > row[key]:
                raise RuntimeError(f"{case} {key} increased: {row[key]} -> {new[case][key]}")


def history(original, control, candidate):
    # Optional reproduction of the original #210 result on the same machine.
    # Report that old transition separately from the candidate's merge gates.
    test = "tests/savepoint_cost_205.rs"
    shutil.copyfile(candidate / test, original / test)
    builds = [build(original), build(control)]
    for trial in range(10):
        for side in ([0, 1] if trial % 2 == 0 else [1, 0]):
            print(f"history trial={trial} side={side}", flush=True)
            measure(builds[side])


def compare_windows(control, candidate):
    name = "savepoint_profile_211"
    test = f"tests/{name}.rs"
    shutil.copyfile(candidate / test, control / test)
    builds = [build(root, name) for root in (control, candidate)]
    samples = [[], []]
    for trial in range(10):
        for side in ([0, 1] if trial % 2 == 0 else [1, 0]):
            print(f"window trial={trial} side={side}", flush=True)
            # Match size order inside each pair. Rotate separately from side order.
            samples[side].append(profile(builds[side], trial % 4 in (1, 2)))
    failures = check_pairs(samples)
    if failures:
        raise RuntimeError(f"paired savepoint regressions: {failures}")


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
    paths = [Path(arg).resolve() for arg in sys.argv[1:]]
    compare(*paths)
    compare_windows(*paths)
    compare_heap(*paths)
    if os.environ.get("KLEIO_COMPARE_HISTORY") == "true":
        history(Path("pre-210").resolve(), *paths)
