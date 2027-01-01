"""Exact, two-role warm pool comparison for the pre-factory #222 baseline."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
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
from records import (
    CASE, HARNESS, TEST, ORDER, artifact, binary_proof, parse_samples, parse_warm,
    summarize, validate_toolchain,
)
from evidence import Evidence, file_proof

ADAPTER = "tests/fixtures/pool222/candidate.rs"
BASE_ADAPTER = "tests/fixtures/pool222/baseline.rs"
ALLOCATOR = "tests/support/thread_alloc.rs"


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def sha(data):
    return hashlib.sha256(data).hexdigest()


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
    windows = blob(candidate, BASE, "tests/support/paired225/windows_env.py")
    require(sha(windows) == "92754f310ce14f8ed687f3ef88f378e1fc5d75b6491936463a01dc97ca0e37cd",
            "native Windows provider drift")
    (directory / "windows_env.py").write_bytes(windows)
    sys.path.insert(0, str(directory))
    import strict_checkout
    import process_tree
    import output_epoch
    import windows_env
    require(Path(strict_checkout.__file__).parent == directory, "strict provider import alias")
    require(Path(process_tree.__file__).parent == directory, "process provider import alias")
    require(Path(output_epoch.__file__).parent == directory, "epoch provider import alias")
    require(Path(windows_env.__file__).parent == directory, "Windows provider import alias")
    return strict_checkout, process_tree, output_epoch, windows_env


def source_identity(strict, root, commit, production, role):
    strict.strict_checkout(root, commit, required=("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"))
    lock = blob(root, commit, "Cargo.lock")
    require(sha(lock) == LOCK, "Cargo lock drift")
    require(sha(blob(root, commit, "rust-toolchain.toml")) == TOOLCHAIN, "toolchain drift")
    for package in tomllib.loads(lock.decode())["package"]:
        require(not package["name"].lower().startswith("apollo"), "held provider in lock")
        if "source" in package:
            require(package["source"] == "registry+https://github.com/rust-lang/crates.io-index"
                    and re.fullmatch("[0-9a-f]{64}", package.get("checksum", "")),
                    "nonregistry lock entry")
    return {"role": role, "commit": commit, "production": production,
            "tree": revision(root, "HEAD^{tree}"), "lock": LOCK,
            "harness": sha(blob(root, commit, HARNESS)), "adapter": sha(blob(root, commit, ADAPTER)),
            "allocator": sha(blob(root, commit, ALLOCATOR)), "toolchain": TOOLCHAIN}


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
        require(not os.path.lexists(target_path), "historical overlay path already exists")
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


def cargo_configs(root, home, strict):
    # Cargo searches the checkout and each ancestor, plus its effective home.
    # Inventory both names, including dangling entries, and bind their bytes
    # and ordinary file identity; absent directories/entries are meaningful.
    require(home.is_absolute() and home.resolve(strict=True) == home and home.is_dir(),
            "Cargo home alias")
    directories = {parent / ".cargo" for parent in (root, *root.parents)} | {home}
    configs = {}
    for directory in sorted(directories):
        if not os.path.lexists(directory):
            continue
        require(directory.resolve(strict=True) == directory and not directory.is_symlink()
                and strict._ordinary(directory.lstat(), True), "aliased Cargo config directory")
        for name in ("config", "config.toml"):
            config = directory / name
            if not os.path.lexists(config):
                continue
            require(config.resolve(strict=True) == config and not config.is_symlink()
                    and config.is_file(), "aliased Cargo config")
            proof, raw = file_proof(strict, directory, config, read=True)
            data = tomllib.loads(raw.decode())
            require(not any(key in data for key in ("source", "patch", "replace", "registries",
                                                    "build", "target", "profile", "env", "include")),
                    "Cargo config changes build identity")
            configs[str(config)] = proof
    return configs


def validate_cargo_configs(root, home, expected, strict):
    require(cargo_configs(root, home, strict) == expected, "Cargo config inventory or identity changed")


def ensure_cargo_home(home, strict):
    require(home.is_absolute(), "relative Cargo home")
    if not os.path.lexists(home):
        require(home.parent.resolve(strict=True) == home.parent
                and strict._ordinary(home.parent.lstat(), True), "aliased Cargo home parent")
        home.mkdir()
    require(home.resolve(strict=True) == home and strict._ordinary(home.lstat(), True), "Cargo home alias")
    return home


def cargo_inputs(root, role_dir, strict, windows_env):
    # A normal hosted native toolchain, no compiler overrides or shared outputs.
    forbidden = ("CARGO_PROFILE_", "CARGO_TARGET_", "CARGO_BUILD_", "CARGO_ENCODED_",
                 "CARGO_SOURCE_", "CARGO_REGISTRIES_", "RUSTFLAGS", "RUSTC", "RUSTDOC",
                 "RUSTUP_TOOLCHAIN", "CC_", "CXX_", "CFLAGS", "CXXFLAGS", "LDFLAGS", "AR_")
    require(not any(key.upper().startswith(forbidden) or key.upper() in ("CC", "CXX", "AR", "LD")
                    for key in os.environ), "unexpected inherited compiler/registry override")
    home = ensure_cargo_home(Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")), strict)
    configs = cargo_configs(root, home, strict)
    env = dict(os.environ)
    env["CARGO_HOME"] = str(home)
    env.update(windows_env.compile_environment(env))
    for key, name in (("CARGO_TARGET_DIR", "target"), ("CARGO_BUILD_BUILD_DIR", "intermediate")):
        output = role_dir / name
        output.mkdir()
        strict.external_directory(root, output)
        require(not any(output.iterdir()), "output directory not fresh")
        env[key] = str(output)
    env.update(CARGO_INCREMENTAL="0", CARGO_TERM_COLOR="never",
               CARGO_NET_OFFLINE="true", GIT_NO_LAZY_FETCH="1")
    return env, configs


def main():
    require(sys.dont_write_bytecode, "invoke with Python -B")
    require(os.environ["EXPECTED_BASE"] == BASE, "historical baseline changed: review required")
    head = os.environ["EXPECTED_HEAD"]
    host = os.environ["EXPECTED_TARGET"]
    require(re.fullmatch("[0-9a-f]{40}", head), "invalid candidate identity")
    require({"Linux": "x86_64-unknown-linux-gnu", "macOS": "aarch64-apple-darwin",
             "Windows": "x86_64-pc-windows-msvc"}.get(os.environ.get("RUNNER_OS")) == host,
            "declared native host does not match runner OS")
    here = Path.cwd().resolve()
    source = {"baseline": here / "control", "candidate": here / "candidate"}
    run = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True) / "kleio222-evidence"
    run.mkdir()
    run_identity = {"nonce": uuid.uuid4().hex, "root": str(run), "base": BASE,
                    "head": head, "atlas_provider": PIN, "native_target": host}
    strict, process, epoch_provider, windows_env = provider_modules(here / "atlas-provider", source["candidate"], run)
    evidence = Evidence(strict, run)
    evidence.write_json(run / "run.json", run_identity)
    identities = prepare(strict, source["baseline"], source["candidate"], head)
    deadline = time.monotonic() + 35 * 60
    config_expectations = {}

    def verify_configs():
        for root, (home, expected) in config_expectations.items():
            validate_cargo_configs(root, home, expected, strict)

    def execute(command, root, env, limit, log):
        evidence.verify_all()
        verify_configs()
        remaining = deadline - time.monotonic()
        require(remaining > 0, "qualification deadline reached")
        result = process.run(command, cwd=root, env=env, timeout=min(remaining, limit),
                             stdout_limit=32 * 1024 * 1024, stderr_limit=16 * 1024 * 1024)
        evidence.verify_all()
        verify_configs()
        evidence.write(log, result.stdout)
        evidence.write(log.with_suffix(log.suffix + ".stderr"), result.stderr)
        require(result.returncode == 0, f"qualification command failed: {log.name}")
        return result

    executable, envs, receipts, preflight = {}, {}, {}, {}
    # Bind both role inventories before any toolchain or Cargo command starts.
    for role, root in source.items():
        directory = run / role
        directory.mkdir()
        env, configs = cargo_inputs(root, directory, strict, windows_env)
        config_expectations[root] = (Path(env["CARGO_HOME"]), configs)
        preflight[role] = epoch_provider.before_metadata(directory, env, root, strict)
        envs[role] = env
    verify_configs()
    for role, root in source.items():
        directory = run / role
        env = envs[role]
        configs = config_expectations[root][1]
        initial_outputs = preflight[role]
        versions = {}
        toolchain_files = {}
        for command in ("cargo", "rustc"):
            output = execute([command, "-Vv"], root, env, 15, directory / (command + ".txt"))
            versions[command] = output.stdout.decode()
            validate_toolchain(command, versions[command], host)
            location = execute(["rustup", "which", command], root, env, 15,
                               directory / (command + "-path.txt"))
            real = Path(location.stdout.decode().strip())
            require(real.is_absolute() and real.resolve(strict=True) == real and real.is_file(),
                    "toolchain binary path alias")
            toolchain_files[command] = {"path": str(real), "proof": file_proof(strict, real.parent, real)[0]}
        if windows_env.LINKER_KEY in env:
            real = Path(env[windows_env.LINKER_KEY])
            toolchain_files["linker"] = {"path": str(real), "proof": file_proof(strict, real.parent, real)[0]}
        # Check lock before this sole network-capable step. Compilation is locked/offline.
        execute(["cargo", "fetch", "--locked"], root, {**env, "CARGO_NET_OFFLINE": "false"},
                300, directory / "fetch.log")
        epoch = epoch_provider.rotate_after_metadata(directory, env, root, strict, initial_outputs)
        command = ["cargo", "test", "--locked", "--offline", "--release",
                   "-p", "kleio-db", "--test", TEST, "--no-default-features", "--no-run",
                   "--message-format=json"]
        log = directory / "build.jsonl"
        result = execute(command, root, env, 1200, log)
        path, record = artifact(result.stdout.decode(), root, env, host)
        executable[role] = path
        proof = binary_proof(path, host, strict, run)
        controls = {key: sha(env[key].encode()) for key in
                    ("PATH", "LIB", "LIBPATH", "INCLUDE", "VCToolsInstallDir",
                     "WindowsSdkDir", "WindowsSDKVersion", "UniversalCRTSdkDir",
                     "UCRTVersion", "CARGO_HOME", "RUSTUP_HOME", windows_env.LINKER_KEY) if key in env}
        receipt = {"run": run_identity, "identity": identities[role], "command": command, "versions": versions,
                   "configs": configs, "compile_control_sha256": controls, "toolchain_files": toolchain_files, "output": {k: env[k] for k in
                   ("CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR")},
                   "output_epoch": epoch, "artifact": str(path), "artifact_proof": proof,
                   "artifact_sha256": proof["sha256"],
                   "compiler_record": record, "build_proof": evidence.proof(log),
                   "build_stderr_proof": evidence.proof(log.with_suffix(".jsonl.stderr"))}
        epoch_provider.verify_epoch(directory, env, root, strict, epoch)
        receipts[role] = receipt
        evidence.write_json(directory / "receipt.json", receipt)
        require(source_identity(strict, root, identities[role]["commit"],
                                identities[role]["production"], role) == identities[role],
                "source changed during compilation")
    require(receipts["baseline"]["versions"] == receipts["candidate"]["versions"]
            and receipts["baseline"]["toolchain_files"] == receipts["candidate"]["toolchain_files"],
            "toolchains differ")
    require(receipts["baseline"]["compile_control_sha256"] ==
            receipts["candidate"]["compile_control_sha256"], "compile environment differs")
    for field in ("features", "profile"):
        require(receipts["baseline"]["compiler_record"][field] ==
                receipts["candidate"]["compiler_record"][field], "compiler profile/input differs")
    require(receipts["baseline"]["artifact_sha256"] != receipts["candidate"]["artifact_sha256"],
            "baseline/candidate binary alias")
    require(receipts["baseline"]["artifact_proof"]["file_identity"][:2] !=
            receipts["candidate"]["artifact_proof"]["file_identity"][:2], "binary inode alias")

    def verify_roles():
        evidence.verify_all()
        verify_configs()
        require(evidence.read_json(run / "run.json") == run_identity, "run identity drift")
        for role, root in source.items():
            receipt = receipts[role]
            require(evidence.read_json(run / role / "receipt.json") == receipt, "role receipt changed")
            build = run / role / "build.jsonl"
            require(evidence.proof(build) == receipt["build_proof"]
                    and evidence.proof(build.with_suffix(".jsonl.stderr")) ==
                    receipt["build_stderr_proof"], "role build changed")
            path, record = artifact(evidence.read(build).decode(), root, envs[role], host)
            require(path == executable[role] and record == receipt["compiler_record"]
                    and binary_proof(path, host, strict, run) == receipt["artifact_proof"],
                    "role executable or build identity changed")
            epoch_provider.verify_epoch(run / role, envs[role], root, strict, receipt["output_epoch"])
            require(source_identity(strict, root, identities[role]["commit"],
                                    identities[role]["production"], role) == identities[role],
                    "role source changed")
            for saved in receipt["toolchain_files"].values():
                real = Path(saved["path"])
                require(file_proof(strict, real.parent, real)[0] == saved["proof"],
                        "native toolchain changed")

    rows = []
    captures = []
    for sequence, role in enumerate(ORDER):
        verify_roles()
        path = executable[role]
        log = run / f"{sequence}-{role}.stdout"
        result = execute([str(path), "--exact", CASE, "--ignored", "--nocapture", "--color", "never"],
                         source[role], envs[role], 90, log)
        verify_roles()
        for row in parse_samples(result.stderr.decode(), result.stdout.decode()):
            rows.append({**row, "sequence": sequence, "role": role})
        captures.append({"run": run_identity, "sequence": sequence, "role": role,
                         "receipt_proof": evidence.proof(run / role / "receipt.json"),
                         "artifact_proof": receipts[role]["artifact_proof"],
                         "stdout_proof": evidence.proof(log),
                         "stderr_proof": evidence.proof(log.with_suffix(".stdout.stderr"))})

    def replay_retained():
        verify_roles()
        replay = []
        for sequence, capture in enumerate(captures):
            role = ORDER[sequence]
            require((capture["run"], capture["sequence"], capture["role"]) ==
                    (run_identity, sequence, role), "capture role/run drift")
            receipt = run / role / "receipt.json"
            log = run / f"{sequence}-{role}.stdout"
            err = log.with_suffix(".stdout.stderr")
            require(evidence.proof(receipt) == capture["receipt_proof"]
                    and capture["artifact_proof"] == receipts[role]["artifact_proof"]
                    and evidence.proof(log) == capture["stdout_proof"]
                    and evidence.proof(err) == capture["stderr_proof"], "retained receipt/log drift")
            replay.extend({**row, "sequence": sequence, "role": role}
                          for row in parse_samples(evidence.read(err).decode(), evidence.read(log).decode()))
        require(replay == rows, "retained observations differ from measured records")
        return replay

    replay = replay_retained()
    output = summarize(replay)
    evidence.write_json(run / "captures.json", captures)
    evidence.write_json(run / "rows.json", replay)
    evidence.write_json(run / "summary.json", output)
    print(json.dumps(output, indent=2, sort_keys=True))
    verify_roles()
    execute(["cargo", "test", "--locked", "--offline", "--release", "-p", "kleio-db",
             "--no-default-features", "--test", "connection_pool_allocation", "--",
             "--nocapture", "--test-threads=1", "--color", "never"],
            source["candidate"], envs["candidate"], 300, run / "warm-allocation.stdout")
    parse_warm(evidence.read(run / "warm-allocation.stdout").decode())
    require(replay_retained() == evidence.read_json(run / "rows.json")
            and evidence.read_json(run / "captures.json") == captures
            and evidence.read_json(run / "summary.json") == output,
            "final retained evidence differs after mandatory warm check")
    require(output["passed"], "warm runtime or allocation regression")


if __name__ == "__main__":
    main()
