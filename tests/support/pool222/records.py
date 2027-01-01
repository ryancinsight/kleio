"""Strict libtest/Cargo evidence and predeclared paired pool comparison."""
from pathlib import Path
import json
import hashlib
import os
import re
import stat
import statistics

HARNESS = "tests/connection_pool_contention_222.rs"
TEST = "connection_pool_contention_222"
CASE = "warm_four_worker_two_slot_contention"
ORDER = ("baseline", "candidate", "candidate", "baseline",
         "candidate", "baseline", "baseline", "candidate")
HOSTS = ("x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-msvc")
PROFILE = {"debug_assertions": False, "debuginfo": 0, "opt_level": "3",
           "overflow_checks": False, "test": True}
ROW = re.compile(
    r"pool222 sample=([0-9]+) workers=4 slots=2 ops=16384 ns=([1-9][0-9]*) calls=([0-9]+) bytes=([0-9]+)"
    + "".join(fr" w{i}=([0-9]+):([0-9]+)" for i in range(4))
)
LIBTEST = re.compile(
    r"\nrunning 1 test\ntest " + CASE + r" \.\.\. ok\n\n"
    r"test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; "
    r"finished in [0-9]+\.[0-9]{2}s\n\n"
)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def parse_samples(stderr, stdout):
    require(LIBTEST.fullmatch(stdout) is not None, "selected benchmark did not complete exactly")
    rows = []
    for position, line in enumerate(stderr.splitlines()):
        match = ROW.fullmatch(line)
        require(match is not None, "unexpected benchmark record: " + line)
        sample, ns, calls, count, *values = map(int, match.groups())
        require(sample == position, "duplicate or unordered samples")
        workers = [{"calls": values[i], "bytes": values[i + 1]} for i in range(0, 8, 2)]
        require(sum(w["calls"] for w in workers) == calls
                and sum(w["bytes"] for w in workers) == count, "worker totals mismatch")
        rows.append({"sample": sample, "ns": ns, "calls": calls, "bytes": count, "workers": workers})
    require(len(rows) == 8, "benchmark sample count changed")
    return rows


def summarize(rows):
    require(len(rows) == len(ORDER) * 8, "incomplete paired observations")
    by_key = {}
    for sequence, role in enumerate(ORDER):
        subset = [row for row in rows if row["sequence"] == sequence]
        require(len(subset) == 8 and all(row["role"] == role for row in subset)
                and {row["sample"] for row in subset} == set(range(8)),
                "paired role or sample identity mismatch")
        for row in subset:
            workers = row["workers"]
            require(len(workers) == 4 and type(row["ns"]) is int and row["ns"] > 0,
                    "worker count or runtime changed")
            require(all(set(w) == {"calls", "bytes"} and
                        all(type(v) is int and v >= 0 for v in w.values()) for w in workers)
                    and all(sum(w[k] for w in workers) == row[k] for k in ("calls", "bytes")),
                    "worker totals mismatch")
            by_key[sequence, row["sample"]] = row

    def median(metric, role, sequence=None):
        return statistics.median(
            row[metric] for row in rows if row["role"] == role
            and (sequence is None or row["sequence"] == sequence)
        )

    medians = {role: {key: median(key, role) for key in ("ns", "calls", "bytes")}
               for role in ("baseline", "candidate")}
    ratio = medians["candidate"]["ns"] / medians["baseline"]["ns"]
    adjacent = ((0, 1), (3, 2), (5, 4), (6, 7))
    pairs = [median("ns", "candidate", c) / median("ns", "baseline", b)
             for b, c in adjacent]
    pair_ratio = statistics.median(pairs)
    allocation_regressions = []
    for baseline, candidate in adjacent:
        for sample in range(8):
            old, new = by_key[baseline, sample], by_key[candidate, sample]
            for metric in ("calls", "bytes"):
                # Worker IDs are scheduling labels, not matched CPU affinities.
                # Rankwise comparison retains every worker's requested cost.
                old_workers = sorted(w[metric] for w in old["workers"])
                new_workers = sorted(w[metric] for w in new["workers"])
                if new[metric] > old[metric] or any(n > o for n, o in zip(new_workers, old_workers)):
                    allocation_regressions.append({"baseline": baseline, "candidate": candidate,
                                                   "sample": sample, "metric": metric,
                                                   "old_workers": old_workers, "new_workers": new_workers})
    accepted = (ratio <= 1.10 and pair_ratio <= 1.10 and not allocation_regressions
                and all(medians["candidate"][key] <= medians["baseline"][key]
                        for key in ("calls", "bytes")))
    return {"medians": medians, "runtime_ratio": ratio,
            "paired_ratios": pairs, "paired_median": pair_ratio, "passed": accepted,
            "allocation_regressions": allocation_regressions,
            "operations_per_second": {role: 16384e9 / m["ns"] for role, m in medians.items()}}


def validate_toolchain(command, output, host):
    require(host in HOSTS and command in ("cargo", "rustc"), "unknown native toolchain")
    lines = output.splitlines()
    require(bool(lines) and re.fullmatch(command + r" 1\.97\.0 \([0-9a-f]+ [0-9]{4}-[0-9]{2}-[0-9]{2}\)", lines[0]),
            "wrong tool version")
    require([line for line in lines if line.startswith("host: ")] == ["host: " + host]
            and [line for line in lines if line.startswith("release: ")] == ["release: 1.97.0"],
            "wrong native host or compiler release")


def binary_host(stream, host):
    # Check the native binary's format and declared machine, not its filename alone.
    head = stream.read(64)
    if host == HOSTS[0]:
        return head[:6] == b"\x7fELF\x02\x01" and head[18:20] == b"\x3e\x00"
    if host == HOSTS[1]:
        return head[:8] == b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01"
    if host == HOSTS[2] and head[:2] == b"MZ" and len(head) == 64:
        offset = int.from_bytes(head[60:64], "little")
        if not 64 <= offset <= 1024 * 1024:
            return False
        stream.seek(offset)
        return stream.read(6) == b"PE\x00\x00\x64\x86"
    return False


def binary_proof(executable, host, strict, root=None):
    # Anchor ancestor handles at the private run root, not a mutable output parent.
    root = executable.parent if root is None else Path(root)
    require(executable.is_absolute() and executable.is_relative_to(root)
            and executable.resolve(strict=True) == executable, "artifact path alias")
    info = executable.lstat()
    require(strict._ordinary(info, False)
            and (host == HOSTS[2] or os.access(executable, os.X_OK)),
            "artifact is not an ordinary executable")
    identity = list(strict._snapshot_identity(info))
    with strict._safe_file(root, executable.relative_to(root).as_posix()) as stream:
        opened = os.fstat(stream.fileno())
        require(strict._ordinary(opened, False) and os.path.samestat(info, opened)
                and list(strict._snapshot_identity(opened)) == identity,
                "artifact identity changed before hashing")
        require(binary_host(stream, host), "artifact machine does not match declared native target")
        stream.seek(0)
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
        require(list(strict._snapshot_identity(os.fstat(stream.fileno()))) == identity,
                "artifact changed during hashing")
    require(list(strict._snapshot_identity(executable.lstat())) == identity,
            "artifact changed after hashing")
    return {"file_identity": identity, "sha256": digest}


def strict_json(line):
    def pairs(items):
        result = {}
        for key, value in items:
            require(key not in result, "duplicate Cargo JSON key")
            result[key] = value
        return result

    def bad_constant(value):
        raise ValueError("nonfinite Cargo JSON: " + value)

    return json.loads(line, object_pairs_hook=pairs, parse_constant=bad_constant)


def artifact(lines, source, env, host):
    selected = []
    finished = False
    for line in lines.splitlines():
        if not line.strip():
            continue
        record = strict_json(line)
        require(not finished, "output follows Cargo build-finished")
        if record.get("reason") == "build-finished":
            require(record.get("success") is True, "Cargo build did not finish successfully")
            finished = True
        if (record.get("reason") == "compiler-artifact" and record.get("executable")
                and record["target"]["name"] == TEST):
            selected.append(record)
    require(finished and len(selected) == 1, "missing/duplicate artifact or incomplete Cargo output")
    record = selected[0]
    target = record["target"]
    require(record["fresh"] is False and record["profile"] == PROFILE
            and all(type(record["profile"][key]) is type(value) for key, value in PROFILE.items())
            and record["features"] == [] and target["kind"] == ["test"]
            and target["crate_types"] == ["bin"] and target["edition"] == "2021"
            and target["doc"] is False and target["doctest"] is False and target["test"] is True,
            "unexpected executable profile/freshness")
    require(record["package_id"] == "path+" + source.as_uri() + "#kleio-db@0.1.0"
            and str(Path(record["manifest_path"])) == str(source / "Cargo.toml")
            and str(Path(target["src_path"])) == str(source / HARNESS), "artifact source mismatch")
    executable = Path(record["executable"])
    suffix = r"\.exe" if host == HOSTS[2] else ""
    require(re.fullmatch(TEST + r"-[0-9a-f]{16}" + suffix, executable.name) is not None
            and executable.resolve(strict=True) == executable
            and executable.parent == Path(env["CARGO_BUILD_BUILD_DIR"]) / "release" / "deps",
            "artifact output path mismatch")
    info = executable.lstat()
    require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and not executable.is_symlink()
            and not (getattr(info, "st_file_attributes", 0) & 0x400)
            and (host == HOSTS[2] or os.access(executable, os.X_OK)),
            "artifact is not an ordinary native executable")
    return executable, record

WARM_CASE = "cold_factory_grant_and_warm_checkout_have_no_calling_thread_allocations"
SHRINK_CASE = "thread_alloc::nested_shrink_charges_the_full_target_once"
WARM_LINE = r"test " + WARM_CASE + r" \.\.\. initial metadata lock: \([0-9]+, [0-9]+\)\nok\n"
SHRINK_LINE = r"test " + SHRINK_CASE + r" \.\.\. ok\n"
WARM_OUTPUT = re.compile(
    r"\nrunning 2 tests\n(?:" + WARM_LINE + SHRINK_LINE + "|" + SHRINK_LINE + WARM_LINE
    + r")\ntest result: ok\. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; "
    r"finished in [0-9]+\.[0-9]{2}s\n\n"
)


def parse_warm(stdout):
    require(WARM_OUTPUT.fullmatch(stdout) is not None,
            "expected two exact warm/cold allocation tests and no other result")
