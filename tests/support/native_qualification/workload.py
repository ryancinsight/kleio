"""One source-bound build/capture loop; workload adapters own SQL/pool verdicts."""
from pathlib import Path
import json
import sys
import time
from types import ModuleType

from evidence import file_proof
from inputs import (PROVIDERS, cargo_inputs, validate_cargo_configs, sha)
from native import artifact, binary_proof, require, validate_toolchain
from receipts import ReceiptRoster, SourceBinding

RUNTIME_PINS = {**{Path(path).name: digest for path, digest in PROVIDERS.items()},
                "output_epoch.py": "e185b16719dcda9c8169d8f3457e75732af5508abafa465786e6678da4d02e8e",
                "windows_env.py": "92754f310ce14f8ed687f3ef88f378e1fc5d75b6491936463a01dc97ca0e37cd"}


class RuntimeProviders:
    """Recheck pinned imported provider copies and retained file identities.

    This detects source drift between trusted qualification operations. It is
    not a sandbox against hostile Python or native processes.
    """

    def __init__(self, strict, process, epoch_provider, windows_env, run):
        self.strict = strict
        self.modules = self.live_modules(strict, process, epoch_provider, windows_env)
        self.run = Path(run)
        self.directory = self.run / "providers"
        self.directory_identity = self.checked_directory()
        self.proofs = self.inventory()

    @staticmethod
    def live_modules(strict, process, epoch_provider, windows_env):
        modules = {"strict_checkout": strict, "process_tree": process,
                   "output_epoch": epoch_provider, "windows_env": windows_env,
                   "darwin_process": getattr(process, "darwin_process", None),
                   "windows_process": getattr(process, "windows_process", None)}
        require(all(isinstance(module, ModuleType) and sys.modules.get(name) is module
                    and module.__name__ == name for name, module in modules.items()),
                "runtime provider live module identity mismatch")
        return modules

    def checked_directory(self):
        info = self.directory.lstat()
        require(self.directory.resolve(strict=True) == self.directory
                and self.strict._ordinary(info, True), "runtime provider directory alias")
        return info.st_dev, info.st_ino, info.st_mode

    def inventory(self):
        require(self.checked_directory() == self.directory_identity,
                "runtime provider directory identity changed")
        require({item.name for item in self.directory.iterdir()} == set(RUNTIME_PINS),
                "runtime provider inventory changed")
        proofs = {}
        for name, expected in RUNTIME_PINS.items():
            path = self.directory / name
            proof = file_proof(self.strict, self.run, path)[0]
            require(proof["sha256"] == expected, "runtime provider source changed: " + name)
            module = self.modules[path.stem]
            require(sys.modules.get(path.stem) is module and Path(module.__file__) == path,
                    "runtime provider import alias")
            proofs[name] = proof
        return proofs

    def verify(self, strict, process, epoch_provider, windows_env):
        current = self.live_modules(strict, process, epoch_provider, windows_env)
        require(all(current[name] is saved for name, saved in self.modules.items()),
                "runtime provider object changed")
        require(self.inventory() == self.proofs, "runtime provider file identity changed")


def compile_controls(env, windows_env):
    return {key: sha(env[key].encode()) for key in
            ("PATH", "LIB", "LIBPATH", "INCLUDE", "VCToolsInstallDir",
             "WindowsSdkDir", "WindowsSDKVersion", "UniversalCRTSdkDir",
             "UCRTVersion", "CARGO_HOME", "RUSTUP_HOME", windows_env.LINKER_KEY) if key in env}


def role_directory(run, role, target, tests):
    # Preserve the existing one-test receipt/log layout. Multiple tests use
    # separate fresh output epochs, no reuse of cached test executables.
    return run / role if len(tests) == 1 else run / role / target


def capture_label(sequence, role, target, tests):
    return f"{sequence}-{role}" if len(tests) == 1 else f"{sequence}-{role}-{target}"


class WorkloadRun:
    """Shared process and evidence mechanics, with reviewed adapter callbacks.

    Bindings must be admitted before Cargo's only network-capable command.
    A callback reobtains actual source identity; another verifies the pinned
    private launcher. The parser/postflight/summarizer are workload-specific.
    Native host acquisition, external scope and release policy remain outside.
    """

    def __init__(self, evidence, strict, process, epoch_provider, windows_env,
                 run, run_identity, host, roles, tests, bindings, capture_order,
                 verify_source, verify_launch, *, budget_seconds):
        self.evidence, self.strict, self.process = evidence, strict, process
        self.epoch_provider, self.windows_env = epoch_provider, windows_env
        self.run, self.run_identity, self.host = Path(run), run_identity, host
        self.roles, self.tests, self.order = roles, tests, capture_order
        self.verify_source, self.verify_launch = verify_source, verify_launch
        require(type(budget_seconds) is int and budget_seconds > 0,
                "explicit qualification deadline required")
        require(callable(verify_source) and callable(verify_launch), "required verification callbacks")
        require(type(bindings) is tuple and all(type(b) is SourceBinding for b in bindings),
                "source identity roster required")
        self.bindings = {(b.role, b.target): b for b in bindings}
        self.descriptors = {test.target: test for test in tests}
        self.deadline = time.monotonic() + budget_seconds
        self.runtime = RuntimeProviders(strict, process, epoch_provider, windows_env, self.run)
        self.evidence.write_json(self.run / "runtime-providers.json", self.runtime.proofs)
        self.envs, self.configs, self.preflight, self.executable = {}, {}, {}, {}
        self.roster = ReceiptRoster(evidence, strict, self.run, run_identity, host,
                                    roles, tests, bindings, capture_order, self.verify_inputs)

    def directory(self, key):
        return role_directory(self.run, *key, self.tests)

    def verify_configs(self):
        require(self.verify_launch() is True, "private launch revalidation did not succeed")
        self.runtime.verify(self.strict, self.process, self.epoch_provider, self.windows_env)
        require(self.evidence.read_json(self.run / "runtime-providers.json") == self.runtime.proofs,
                "retained runtime provider proofs changed")
        require(self.evidence.read_json(self.run / "run.json") == self.run_identity,
                "run identity drift")
        for key, (home, expected) in self.configs.items():
            validate_cargo_configs(self.bindings[key].root, home, expected, self.strict)

    def source_check(self, key):
        binding = self.bindings[key]
        actual = self.verify_source(binding)
        require(actual == binding.identity(), "role source changed")

    def execute(self, command, root, env, limit, log):
        self.evidence.verify_all()
        self.verify_configs()
        remaining = self.deadline - time.monotonic()
        require(remaining > 0, "qualification deadline reached")
        result = self.process.run(command, cwd=root, env=env, timeout=min(remaining, limit),
                                  stdout_limit=32 * 1024 * 1024, stderr_limit=16 * 1024 * 1024)
        self.evidence.verify_all()
        self.verify_configs()
        self.evidence.write(log, result.stdout)
        self.evidence.write(log.with_suffix(log.suffix + ".stderr"), result.stderr)
        require(result.returncode == 0, f"qualification command failed: {log.name}")
        return result

    def verify_inputs(self, role, test, root, env, receipt):
        self.verify_configs()
        key = (role, test.target)
        require(test == self.descriptors[test.target] and root == self.bindings[key].root
                and env == self.envs[key], "foreign role/test input")
        self.epoch_provider.verify_epoch(self.directory(key), env, root, self.strict,
                                         receipt["output_epoch"])
        self.source_check(key)
        require(receipt["configs"] == self.configs[key][1], "role config identity differs")
        require(receipt["compile_control_sha256"] == compile_controls(env, self.windows_env),
                "native compile inputs changed")
        for saved in receipt["toolchain_files"].values():
            real = Path(saved["path"])
            require(file_proof(self.strict, real.parent, real)[0] == saved["proof"],
                    "native toolchain changed")
        return True

    def prepare(self):
        # Bind every role/test inventory before any toolchain or Cargo command.
        for role in self.roles:
            for test in self.tests:
                key = (role, test.target)
                self.source_check(key)
                directory = self.directory(key)
                directory.mkdir(parents=True)
                root = self.bindings[key].root
                env, configs = cargo_inputs(root, directory, self.strict, self.windows_env)
                self.configs[key] = (Path(env["CARGO_HOME"]), configs)
                self.preflight[key] = self.epoch_provider.before_metadata(directory, env, root, self.strict)
                self.envs[key] = env
        self.verify_configs()

    def build(self):
        self.prepare()
        for role in self.roles:
            for test in self.tests:
                self.build_one(role, test)

    def build_one(self, role, test):
        key = (role, test.target)
        binding = self.bindings[key]
        directory, env, root = self.directory(key), self.envs[key], binding.root
        versions, toolchain_files = {}, {}
        for command in ("cargo", "rustc"):
            output = self.execute([command, "-Vv"], root, env, 15, directory / (command + ".txt"))
            versions[command] = output.stdout.decode()
            validate_toolchain(command, versions[command], self.host)
            location = self.execute(["rustup", "which", command], root, env, 15,
                                    directory / (command + "-path.txt"))
            real = Path(location.stdout.decode().strip())
            require(real.is_absolute() and real.resolve(strict=True) == real and real.is_file(),
                    "toolchain binary path alias")
            toolchain_files[command] = {"path": str(real), "proof": file_proof(self.strict, real.parent, real)[0]}
        if self.windows_env.LINKER_KEY in env:
            real = Path(env[self.windows_env.LINKER_KEY])
            toolchain_files["linker"] = {"path": str(real), "proof": file_proof(self.strict, real.parent, real)[0]}
        # Only the exact admitted registry-only lock may reach the fetch call.
        self.source_check(key)
        self.execute(["cargo", "fetch", "--locked"], root, {**env, "CARGO_NET_OFFLINE": "false"},
                     300, directory / "fetch.log")
        epoch = self.epoch_provider.rotate_after_metadata(directory, env, root, self.strict, self.preflight[key])
        command = test.command()
        log = directory / "build.jsonl"
        result = self.execute(command, root, env, 1200, log)
        path, record = artifact(result.stdout.decode(), root, env, self.host, test)
        self.executable[key] = path
        proof = binary_proof(path, self.host, self.strict, self.run)
        receipt = {"run": self.run_identity, "identity": binding.identity(),
                   "command": command, "versions": versions, "configs": self.configs[key][1],
                   "compile_control_sha256": compile_controls(env, self.windows_env),
                   "toolchain_files": toolchain_files,
                   "output": {k: env[k] for k in ("CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR")},
                   "output_epoch": epoch, "artifact": str(path), "artifact_proof": proof,
                   "artifact_sha256": proof["sha256"], "compiler_record": record,
                   "build_proof": self.evidence.proof(log),
                   "build_stderr_proof": self.evidence.proof(log.with_suffix(".jsonl.stderr"))}
        self.roster.add(role, test, root, env, log, directory / "receipt.json", receipt)

    def measure(self, parse_capture, summarize, postflight, *, failure_message):
        rows, captures = [], []
        for sequence, (role, target) in enumerate(self.order):
            key = (role, target)
            test = self.descriptors[target]
            self.roster.verify_all()
            invocation = test.invocation(self.executable[key])
            label = capture_label(sequence, role, target, self.tests)
            log = self.run / f"{label}.stdout"
            result = self.execute(invocation, self.bindings[key].root, self.envs[key], 90, log)
            capture = self.roster.record_capture(sequence, role, test, invocation, log,
                        log.with_suffix(".stdout.stderr"), self.run / f"capture-{label}.json")
            captures.append(capture)
            rows.extend(parse_capture(capture, result.stdout, result.stderr))

        def replay_retained():
            replay = []
            for capture, stdout, stderr in self.roster.replay_captures():
                replay.extend(parse_capture(capture, stdout, stderr))
            require(replay == rows, "retained observations differ from measured records")
            return replay

        replay = replay_retained()
        output = summarize(replay)
        self.evidence.write_json(self.run / "captures.json", captures)
        self.evidence.write_json(self.run / "rows.json", replay)
        self.evidence.write_json(self.run / "summary.json", output)
        print(json.dumps(output, indent=2, sort_keys=True))
        self.roster.verify_all()
        require(postflight(self) is True, "mandatory workload postflight did not succeed")
        require(replay_retained() == self.evidence.read_json(self.run / "rows.json")
                and self.evidence.read_json(self.run / "captures.json") == captures
                and self.evidence.read_json(self.run / "summary.json") == output,
                "final retained evidence differs after mandatory postflight")
        require(output["passed"] is True, failure_message)
        return output
