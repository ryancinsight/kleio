"""Exact, two-role warm pool comparison for the pre-factory #222 baseline."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import stat
import statistics
import subprocess
import sys
import time
import tomllib
import uuid

BASE = "7669c3ee305534de1f63faa80aaf825188e8b755"
PIN = "35f487503a971e26cd52f9bc3444d4a88eb20421"
LOCK = "ace3576019bccdadab39cf88b3366f9388ae6d856a50255f94fd268d47646986"
TOOLCHAIN = "404f81071062a23f245fc19302d4d0e68185bea2e4d31c520790ddd40d467fc0"
PROVIDERS = {
    ".github/actions/crate-release-identity/strict_checkout.py":
        "b940c7f106d8b9cf576523eeea202eeb5410bbfc5deff30f705a937e06cb550e",
    "scripts/process_tree.py": "33e9ca32c2fc664885baf93833efd6e30aeace9b5be002f137ebd7d2a13fde2c",
    "scripts/darwin_process.py": "f0dd6b2036fa856e8734f82f0e2008f712fef9985196b788d25a227706811cd7",
    "scripts/windows_process.py": "1ef2482060413fa703c97b4c528ca6ce1241a8e0faccaae8627e092f147b8d07",
}
HARNESS = "tests/connection_pool_contention_222.rs"
ADAPTER = "tests/fixtures/pool222/candidate.rs"
BASE_ADAPTER = "tests/fixtures/pool222/baseline.rs"
ALLOCATOR = "tests/support/thread_alloc.rs"
TEST = "connection_pool_contention_222"
CASE = "warm_four_worker_two_slot_contention"
ORDER = ("baseline", "candidate", "candidate", "baseline",
         "candidate", "baseline", "baseline", "candidate")
ROW = re.compile(
    r"pool222 sample=([0-9]+) workers=4 slots=2 ops=16384 ns=([1-9][0-9]*) calls=([0-9]+) bytes=([0-9]+)"
)


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def sha_file(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def git(root, *args, env=None):
    return subprocess.check_output(
        ["git", "--no-replace-objects", "-c", "core.hooksPath=/dev/null",
         "-C", str(root), *args],
        timeout=45, env={**(os.environ if env is None else env), "GIT_NO_LAZY_FETCH": "1"},
    )


def revision(root, spec="HEAD"):
    return git(root, "rev-parse", spec).decode().strip()


def blob(root, ref, path):
    return git(root, "show", ref + ":" + path)


def parse_samples(stderr, stdout):
    require("1 passed; 0 failed; 0 ignored" in stdout, "benchmark test did not execute")
    rows = []
    for position, line in enumerate(stderr.splitlines()):
        match = ROW.fullmatch(line)
        require(match is not None, "unexpected benchmark record: " + line)
        sample, ns, calls, count = map(int, match.groups())
        require(sample == position, "duplicate or unordered samples")
        rows.append({"sample": sample, "ns": ns, "calls": calls, "bytes": count})
    require(len(rows) == 8, "benchmark sample count changed")
    return rows


def summarize(rows):
    require(len(rows) == len(ORDER) * 8, "incomplete paired observations")
    for sequence, role in enumerate(ORDER):
        subset = [row for row in rows if row["sequence"] == sequence]
        require(len(subset) == 8 and all(row["role"] == role for row in subset)
                and {row["sample"] for row in subset} == set(range(8)),
                "paired role or sample identity mismatch")

    def median(metric, role, sequence=None):
        return statistics.median(
            row[metric] for row in rows if row["role"] == role
            and (sequence is None or row["sequence"] == sequence)
        )

    medians = {role: {key: median(key, role) for key in ("ns", "calls", "bytes")}
               for role in ("baseline", "candidate")}
    ratio = medians["candidate"]["ns"] / medians["baseline"]["ns"]
    pairs = [median("ns", "candidate", c) / median("ns", "baseline", b)
             for b, c in ((0, 1), (3, 2), (5, 4), (6, 7))]
    pair_ratio = statistics.median(pairs)
    accepted = (ratio <= 1.10 and pair_ratio <= 1.10
                and all(medians["candidate"][key] <= medians["baseline"][key]
                        for key in ("calls", "bytes")))
    return {"medians": medians, "runtime_ratio": ratio,
            "paired_ratios": pairs, "paired_median": pair_ratio, "passed": accepted,
            "operations_per_second": {role: 16384e9 / m["ns"] for role, m in medians.items()}}


def write_json(path, data):
    with path.open("x", encoding="utf-8") as stream:
        json.dump(data, stream, sort_keys=True, indent=2)
        stream.write("\n")


def provider_modules(atlas, candidate, run):
    require(revision(atlas) == PIN, "Atlas provider revision drift")
    directory = run / "providers"
    directory.mkdir()
    for relative, expected in PROVIDERS.items():
        data = blob(atlas, PIN, relative)
        require(sha(data) == expected, "Atlas provider content drift")
        (directory / Path(relative).name).write_bytes(data)
    # Reuse the already-qualified private preflight output rotation, not a copy.
    epoch_path = "tests/support/paired225/output_epoch.py"
    data = blob(candidate, BASE, epoch_path)
    require(sha(data) == "e185b16719dcda9c8169d8f3457e75732af5508abafa465786e6678da4d02e8e",
            "output epoch provider drift")
    (directory / "output_epoch.py").write_bytes(data)
    sys.path.insert(0, str(directory))
    import strict_checkout
    import process_tree
    import output_epoch
    require(Path(strict_checkout.__file__).parent == directory, "strict provider import alias")
    require(Path(process_tree.__file__).parent == directory, "process provider import alias")
    require(Path(output_epoch.__file__).parent == directory, "epoch provider import alias")
    return strict_checkout, process_tree, output_epoch


def source_identity(strict, root, commit, production, role):
    strict.strict_checkout(root, commit, required=("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"))
    require(sha_file(root / "Cargo.lock") == LOCK, "Cargo lock drift")
    require(sha_file(root / "rust-toolchain.toml") == TOOLCHAIN, "toolchain drift")
    for package in tomllib.loads((root / "Cargo.lock").read_text())["package"]:
        require(not package["name"].lower().startswith("apollo"), "held provider in lock")
        if "source" in package:
            require(package["source"] == "registry+https://github.com/rust-lang/crates.io-index"
                    and re.fullmatch("[0-9a-f]{64}", package.get("checksum", "")),
                    "nonregistry lock entry")
    return {"role": role, "commit": commit, "production": production,
            "tree": revision(root, "HEAD^{tree}"), "lock": LOCK,
            "harness": sha_file(root / HARNESS), "adapter": sha_file(root / ADAPTER),
            "allocator": sha_file(root / ALLOCATOR), "toolchain": TOOLCHAIN}


def prepare(strict, baseline, candidate, head):
    strict.strict_checkout(baseline, BASE, required=("Cargo.toml", "Cargo.lock"))
    candidate_identity = source_identity(strict, candidate, head, head, "candidate")
    require(revision(candidate, BASE) == BASE, "candidate has no historical base object")
    require(git(candidate, "merge-base", BASE, head).decode().strip() == BASE,
            "candidate ancestry changed")
    require(sha(blob(baseline, BASE, ALLOCATOR)) == candidate_identity["allocator"],
            "allocator measurement helper changed")
    for target, source in ((HARNESS, HARNESS), (ADAPTER, BASE_ADAPTER)):
        target_path = baseline / target
        require(not target_path.exists(), "historical overlay path already exists")
        target_path.parent.mkdir(parents=True, exist_ok=True)
        target_path.write_bytes(blob(candidate, head, source))
        git(baseline, "add", "--", target)
    tree = revision(baseline, "HEAD^{tree}")
    overlay_tree = git(baseline, "write-tree").decode().strip()
    require(tree != overlay_tree, "historical overlay is empty")
    env = {**os.environ, "GIT_AUTHOR_NAME": "Kleio measurement fixture",
           "GIT_AUTHOR_EMAIL": "qualification@localhost",
           "GIT_COMMITTER_NAME": "Kleio measurement fixture",
           "GIT_COMMITTER_EMAIL": "qualification@localhost"}
    overlay = git(baseline, "commit-tree", overlay_tree, "-p", BASE,
                  "-m", "Historical shared pool workload and API adapter", env=env).decode().strip()
    git(baseline, "update-ref", "HEAD", overlay)
    require(git(baseline, "diff", "--name-status", BASE, overlay).decode().splitlines()
            == sorted(["A\t" + HARNESS, "A\t" + ADAPTER]), "historical production changed")
    identity = source_identity(strict, baseline, overlay, BASE, "baseline")
    require(identity["harness"] == candidate_identity["harness"]
            and identity["adapter"] == sha(blob(candidate, head, BASE_ADAPTER)),
            "historical workload/adapter mismatch")
    return {"baseline": identity, "candidate": candidate_identity}


def cargo_inputs(root, role_dir, strict):
    # A normal hosted native toolchain, no compiler overrides or shared outputs.
    forbidden = ("CARGO_PROFILE_", "CARGO_TARGET_", "CARGO_BUILD_", "CARGO_ENCODED_",
                 "CARGO_SOURCE_", "CARGO_REGISTRIES_", "RUSTFLAGS", "RUSTC", "RUSTDOC",
                 "RUSTUP_TOOLCHAIN", "CC_", "CXX_", "CFLAGS", "CXXFLAGS", "LDFLAGS", "AR_")
    require(not any(key.startswith(forbidden) for key in os.environ),
            "unexpected inherited compiler/registry override")
    home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).resolve(strict=True)
    configs = {}
    for config in {p / ".cargo" / name for p in (root, *root.parents)
                   for name in ("config", "config.toml")} | {home / n for n in ("config", "config.toml")}:
        if config.exists():
            require(config.resolve(strict=True) == config and not config.is_symlink(),
                    "aliased Cargo config")
            data = tomllib.loads(config.read_text())
            require(not any(key in data for key in ("source", "patch", "replace", "registries",
                                                    "build", "target", "profile", "env")),
                    "Cargo config changes build identity")
            configs[str(config)] = sha_file(config)
    env = dict(os.environ)
    for key, name in (("CARGO_TARGET_DIR", "target"), ("CARGO_BUILD_BUILD_DIR", "intermediate")):
        output = role_dir / name
        output.mkdir()
        strict.external_directory(root, output)
        require(not any(output.iterdir()), "output directory not fresh")
        env[key] = str(output)
    env.update(CARGO_INCREMENTAL="0", CARGO_TERM_COLOR="never",
               CARGO_NET_OFFLINE="true", GIT_NO_LAZY_FETCH="1")
    return env, configs


def artifact(lines, source, env):
    selected = []
    for line in lines.splitlines():
        record = json.loads(line)
        if (record.get("reason") == "compiler-artifact" and record.get("executable")
                and record["target"]["name"] == TEST):
            selected.append(record)
    require(len(selected) == 1, "missing or duplicate executable")
    record = selected[0]
    require(record["fresh"] is False and record["profile"]["opt_level"] == "3"
            and record["profile"]["test"] is True and record["target"]["kind"] == ["test"],
            "unexpected executable profile/freshness")
    require(Path(record["manifest_path"]).resolve() == source / "Cargo.toml"
            and Path(record["target"]["src_path"]).resolve() == source / HARNESS,
            "artifact source mismatch")
    executable = Path(record["executable"])
    require(executable.resolve(strict=True) == executable
            and executable.parent == Path(env["CARGO_BUILD_BUILD_DIR"]) / "release" / "deps",
            "artifact output path mismatch")
    info = executable.lstat()
    require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and not executable.is_symlink()
            and not (getattr(info, "st_file_attributes", 0) & 0x400),
            "artifact is not an ordinary single-link file")
    return executable, record


def main():
    require(sys.dont_write_bytecode, "invoke with Python -B")
    require(os.environ["EXPECTED_BASE"] == BASE, "historical baseline changed: review required")
    head = os.environ["EXPECTED_HEAD"]
    require(re.fullmatch("[0-9a-f]{40}", head), "invalid candidate identity")
    here = Path.cwd().resolve()
    source = {"baseline": here / "control", "candidate": here / "candidate"}
    run = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True) / "kleio222-evidence"
    run.mkdir()
    run_identity = {"nonce": uuid.uuid4().hex, "root": str(run), "base": BASE,
                    "head": head, "atlas_provider": PIN}
    write_json(run / "run.json", run_identity)
    strict, process, epoch_provider = provider_modules(here / "atlas-provider", source["candidate"], run)
    identities = prepare(strict, source["baseline"], source["candidate"], head)
    deadline = time.monotonic() + 35 * 60

    def execute(command, root, env, limit, log):
        remaining = deadline - time.monotonic()
        require(remaining > 0, "qualification deadline reached")
        result = process.run(command, cwd=root, env=env, timeout=min(remaining, limit),
                             stdout_limit=32 * 1024 * 1024, stderr_limit=16 * 1024 * 1024)
        with log.open("xb") as stream:
            stream.write(result.stdout)
        with log.with_suffix(log.suffix + ".stderr").open("xb") as stream:
            stream.write(result.stderr)
        require(result.returncode == 0, f"qualification command failed: {log.name}")
        return result

    executable, envs, receipts = {}, {}, {}
    for role, root in source.items():
        directory = run / role
        directory.mkdir()
        env, configs = cargo_inputs(root, directory, strict)
        initial_outputs = epoch_provider.before_metadata(directory, env, root, strict)
        envs[role] = env
        versions = {}
        for command in ("cargo", "rustc"):
            output = execute([command, "-Vv"], root, env, 15, directory / (command + ".txt"))
            versions[command] = output.stdout.decode()
            require(re.match(command + r" 1\.97\.0 ", versions[command]), "toolchain mismatch")
        # Check lock before this sole network-capable step. Compilation is locked/offline.
        execute(["cargo", "fetch", "--locked"], root, {**env, "CARGO_NET_OFFLINE": "false"},
                300, directory / "fetch.log")
        epoch = epoch_provider.rotate_after_metadata(directory, env, root, strict, initial_outputs)
        command = ["cargo", "test", "--locked", "--offline", "--release",
                   "-p", "kleio-db", "--test", TEST, "--no-run", "--message-format=json"]
        log = directory / "build.jsonl"
        result = execute(command, root, env, 1200, log)
        path, record = artifact(result.stdout.decode(), root, env)
        executable[role] = path
        controls = {key: sha(env[key].encode()) for key in
                    ("PATH", "LIB", "LIBPATH", "INCLUDE", "VCToolsInstallDir",
                     "WindowsSdkDir", "WindowsSDKVersion", "UniversalCRTSdkDir",
                     "UCRTVersion", "CARGO_HOME", "RUSTUP_HOME") if key in env}
        receipt = {"run": run_identity, "identity": identities[role], "command": command, "versions": versions,
                   "configs": configs, "compile_control_sha256": controls, "output": {k: env[k] for k in
                   ("CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR")},
                   "output_epoch": epoch, "artifact": str(path), "artifact_sha256": sha_file(path),
                   "compiler_record": record, "build_sha256": sha_file(log),
                   "build_stderr_sha256": sha_file(log.with_suffix(".jsonl.stderr"))}
        epoch_provider.verify_epoch(directory, env, root, strict, epoch)
        receipts[role] = receipt
        write_json(directory / "receipt.json", receipt)
        require(source_identity(strict, root, identities[role]["commit"],
                                identities[role]["production"], role) == identities[role],
                "source changed during compilation")
    require(receipts["baseline"]["versions"] == receipts["candidate"]["versions"], "toolchains differ")
    require(receipts["baseline"]["compile_control_sha256"] ==
            receipts["candidate"]["compile_control_sha256"], "compile environment differs")
    for field in ("features", "profile"):
        require(receipts["baseline"]["compiler_record"][field] ==
                receipts["candidate"]["compiler_record"][field], "compiler profile/input differs")
    require(receipts["baseline"]["artifact_sha256"] != receipts["candidate"]["artifact_sha256"],
            "baseline/candidate binary alias")
    rows = []
    captures = []
    for sequence, role in enumerate(ORDER):
        path = executable[role]
        require(sha_file(path) == receipts[role]["artifact_sha256"], "artifact changed")
        log = run / f"{sequence}-{role}.stdout"
        result = execute([str(path), "--exact", CASE, "--ignored", "--nocapture"],
                         source[role], envs[role], 90, log)
        for row in parse_samples(result.stderr.decode(), result.stdout.decode()):
            rows.append({**row, "sequence": sequence, "role": role})
        captures.append({"run": run_identity, "sequence": sequence, "role": role,
                         "receipt_sha256": sha_file(run / role / "receipt.json"),
                         "artifact_sha256": sha_file(path), "stdout_sha256": sha_file(log),
                         "stderr_sha256": sha_file(log.with_suffix(".stdout.stderr"))})
        require(sha_file(path) == receipts[role]["artifact_sha256"], "artifact changed after run")
    for role, root in source.items():
        epoch_provider.verify_epoch(run / role, envs[role], root, strict, receipts[role]["output_epoch"])
        require(sha_file(executable[role]) == receipts[role]["artifact_sha256"], "final binary mismatch")
        require(source_identity(strict, root, identities[role]["commit"],
                                identities[role]["production"], role) == identities[role],
                "source changed during measurement")
    output = summarize(rows)
    write_json(run / "captures.json", captures)
    write_json(run / "rows.json", rows)
    write_json(run / "summary.json", output)
    print(json.dumps(output, indent=2, sort_keys=True))
    require(output["passed"], "warm runtime or allocation regression")


if __name__ == "__main__":
    main()
