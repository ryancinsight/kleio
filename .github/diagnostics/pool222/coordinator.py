# Generated from verified R3 compare.py; diagnostic only.
# Launched only from a private, hash-verified script bundle by launch.py.
import stat
import sys
from pathlib import Path

if not sys.flags.isolated or not sys.flags.no_site or not sys.dont_write_bytecode:
    raise RuntimeError("diagnostic coordinator requires Python -I -S -B")
local = Path(__file__).resolve(strict=True).parent
if local != Path.cwd().resolve() / "scripts":
    raise RuntimeError("coordinator is outside its private input root")
sys.path.insert(0, str(local))

from compare import (
    BASE, PIN, TEST, CASE, Evidence, artifact, binary_proof, cargo_inputs,
    file_proof, provider_modules, require, sha, source_identity, validate_cargo_configs,
    validate_toolchain, Path, json, os, re, sys, time, uuid,
)
from diagnostic_prepare import FINAL, prepare_roles
from overlay import ROLES as ROLE_REVISIONS
from diagnostics_records import (
    BLOCKS, ORDER, ROLES, parse_diagnostic, summarize_diagnostic, verify_schedule,
    verify_receipt_roles,
)

def launch_receipt(here):
    def ordinary_source(path):
        info = path.lstat()
        require(path.resolve(strict=True) == path and stat.S_ISREG(info.st_mode)
                and info.st_nlink == 1 and not (getattr(info, "st_file_attributes", 0) & 0x400),
                "diagnostic launch source alias")

    path = here / "launch.json"
    ordinary_source(path)
    data = path.read_bytes()
    digest = os.environ["VERIFIED_LAUNCH_RECEIPT_SHA256"]
    require(re.fullmatch("[0-9a-f]{64}", digest) and sha(data) == digest,
            "verified launch receipt changed")
    receipt = json.loads(data.decode())
    role_revisions = {**ROLE_REVISIONS, "exact-gate": FINAL}
    github = {"repository": os.environ["GITHUB_REPOSITORY"],
              "event": os.environ["GITHUB_EVENT_NAME"], "run_id": os.environ["GITHUB_RUN_ID"],
              "attempt": os.environ["GITHUB_RUN_ATTEMPT"],
              "runner_environment": os.environ["RUNNER_ENVIRONMENT"]}
    require(receipt["head"] == FINAL and receipt["base"] == BASE
            and receipt["diagnostic_head"] == os.environ["DIAGNOSTIC_PR_HEAD"]
            and receipt["github"] == github and receipt["role_revisions"] == role_revisions
            and receipt["root"] == str(here)
            and receipt["atlas"] == os.environ["VERIFIED_ATLAS_CHECKOUT"]
            and re.fullmatch("[0-9a-f]{40}", receipt["diagnostic_tree"]),
            "diagnostic launch provenance drift")
    bundle = here / "scripts"
    expected = receipt["script_digests"]
    require(set(expected) == {"coordinator.py", "diagnostic_prepare.py", "diagnostics_records.py",
                             "overlay.py", "compare.py", "records.py", "evidence.py", "windows_env.py"}
            and {p.name for p in bundle.iterdir()} == set(expected),
            "diagnostic bundle inventory drift")
    for name, expected_hash in expected.items():
        p = bundle / name
        ordinary_source(p)
        require(re.fullmatch("[0-9a-f]{64}", expected_hash)
                and sha(p.read_bytes()) == expected_hash, "diagnostic script byte drift")
    inventory = receipt["source_digests"]
    diagnostic_scripts = {"coordinator.py", "diagnostic_prepare.py", "diagnostics_records.py", "overlay.py"}
    prefix = ".github/diagnostics/pool222/"
    required_sources = {prefix + name for name in diagnostic_scripts | {"launch.py"}} | {
        ".github/workflows/pool-history-diagnostic.yml"
    }
    require(set(inventory) == required_sources and
            all(re.fullmatch("[0-9a-f]{64}", h) for h in inventory.values()) and
            all(inventory[prefix + name] == expected[name] for name in diagnostic_scripts),
            "diagnostic source inventory drift")
    return receipt, data, digest


def main():
    require(sys.dont_write_bytecode, "invoke with Python -B")
    require(os.environ["EXPECTED_BASE"] == BASE, "historical baseline changed: review required")
    head = os.environ["EXPECTED_HEAD"]
    require(head == FINAL, "diagnostic exact head changed")
    verify_schedule(BLOCKS)
    host = os.environ["EXPECTED_TARGET"]
    require(re.fullmatch("[0-9a-f]{40}", head), "invalid candidate identity")
    require({"Linux": "x86_64-unknown-linux-gnu", "macOS": "aarch64-apple-darwin",
             "Windows": "x86_64-pc-windows-msvc"}.get(os.environ.get("RUNNER_OS")) == host,
            "declared native host does not match runner OS")
    here = Path.cwd().resolve()
    source = {role: here / role for role in ROLES}
    gate = here / "exact-gate"
    launch, launch_bytes, launch_sha = launch_receipt(here)
    run = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True) / "kleio222-diagnostic"
    run.mkdir()
    run_identity = {"nonce": uuid.uuid4().hex, "root": str(run), "base": BASE,
                    "head": head, "atlas_provider": PIN, "native_target": host,
                    "diagnostic_schedule": list(ORDER), "kind": "TLS source call diagnostic",
                    "diagnostic_head": launch["diagnostic_head"],
                    "diagnostic_tree": launch["diagnostic_tree"], "github": launch["github"],
                    "script_digests": launch["script_digests"], "source_digests": launch["source_digests"],
                    "role_revisions": launch["role_revisions"], "launch_receipt_sha256": launch_sha}
    strict, process, epoch_provider, windows_env = provider_modules(Path(os.environ["VERIFIED_ATLAS_CHECKOUT"]), gate, run)
    evidence = Evidence(strict, run)
    evidence.write(run / "launch.json", launch_bytes)
    evidence.write_json(run / "run.json", run_identity)
    identities = prepare_roles(strict, source, gate)
    deadline = time.monotonic() + 70 * 60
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
    # Bind all four role inventories before any toolchain or Cargo command starts.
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
    verify_receipt_roles(receipts, identities, run_identity)

    def verify_roles():
        evidence.verify_all()
        verify_configs()
        require(evidence.read_json(run / "run.json") == run_identity
                and launch_receipt(here) == (launch, launch_bytes, launch_sha)
                and evidence.read(run / "launch.json") == launch_bytes
                and sha(evidence.read(run / "launch.json")) == run_identity["launch_receipt_sha256"],
                "run or launch receipt identity drift")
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
        for row in parse_diagnostic(result.stderr.decode(), result.stdout.decode(), role):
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
                          for row in parse_diagnostic(evidence.read(err).decode(), evidence.read(log).decode(), role))
        require(len(captures) == len(ORDER) and replay == rows,
            "retained diagnostic observations differ from measured records")
        return replay

    replay = replay_retained()
    output = summarize_diagnostic(replay)
    evidence.write_json(run / "captures.json", captures)
    evidence.write_json(run / "rows.json", replay)
    evidence.write_json(run / "summary.json", output)
    require(replay_retained() == evidence.read_json(run / "rows.json")
            and evidence.read_json(run / "captures.json") == captures
            and evidence.read_json(run / "summary.json") == output,
            "final retained diagnostic evidence changed")
    print(json.dumps(output, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
