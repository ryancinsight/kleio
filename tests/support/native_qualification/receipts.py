"""Exact per-role/per-test and capture bindings; no workload verdict policy."""
from dataclasses import dataclass
from pathlib import Path
import json
import re

from native import artifact, binary_proof, require, TestDescriptor


def frozen_json(value):
    return json.dumps(value, sort_keys=True, allow_nan=False)


@dataclass(frozen=True, slots=True)
class SourceBinding:
    """Reviewed identity, never established from compiler records or receipts."""
    role: str
    target: str
    root: Path
    commit: str
    production: str
    tree: str
    lock: str
    allocator: str
    toolchain: str
    harness: str
    adapter: str | None = None

    def __post_init__(self):
        require(type(self.root) is type(Path()) and self.root.is_absolute()
                and ".." not in self.root.parts, "invalid expected source root")
        require(all(re.fullmatch(r"[A-Za-z0-9_-]+", name) for name in
                    (self.role, self.target)), "invalid expected source identity")
        require(all(re.fullmatch(r"[0-9a-f]{40}", sha) for sha in
                    (self.commit, self.production, self.tree)), "invalid expected Git identity")
        require(all(re.fullmatch(r"[0-9a-f]{64}", sha) for sha in
                    (self.lock, self.allocator, self.toolchain, self.harness)),
                "invalid expected input digest")
        require(self.adapter is None or re.fullmatch(r"[0-9a-f]{64}", self.adapter),
                "invalid expected adapter digest")

    def identity(self):
        fields = ("role", "commit", "production", "tree", "lock",
                  "allocator", "toolchain", "harness")
        result = {key: getattr(self, key) for key in fields}
        if self.adapter is not None:
            result["adapter"] = self.adapter
        return result


def canonical_capture_order(roles, tests):
    """Fixed ABBA/BAAB role order crossed with reviewed test descriptor order."""
    require(roles == ("baseline", "candidate") and type(tests) is tuple
            and 1 <= len(tests) <= 2 and all(type(t) is TestDescriptor for t in tests)
            and len({t.target for t in tests}) == len(tests),
            "unsupported paired workload roster")
    a, b = roles
    return tuple((role, test.target) for role in (a, b, b, a, b, a, a, b)
                 for test in tests)


class ReceiptRoster:
    """Write once and reverify all exact declared compiler receipts.

    Source bindings are trusted, immutable inputs. The mandatory callback
    revalidates actual source/epoch/config/toolchain inputs and returns True
    only after successful verification. This provider is not a launch policy.
    """

    def __init__(self, evidence, strict, run, run_identity, host, roles, tests, sources,
                 capture_order, verify_inputs):
        self.evidence, self.strict = evidence, strict
        self.run, self.host = Path(run), host
        self.run_identity = frozen_json(run_identity)
        require(type(tests) is tuple and all(type(t) is TestDescriptor for t in tests),
                "immutable workload roster required")
        require(len({t.target for t in tests}) == len(tests) and tests,
                "duplicate or empty test roster")
        self.tests = {t.target: t for t in tests}
        require(type(roles) is tuple and roles and len(set(roles)) == len(roles)
                and all(re.fullmatch(r"[A-Za-z0-9_-]+", r) for r in roles),
                "invalid role roster")
        self.roles = roles
        self.keys = {(r, t.target) for r in self.roles for t in tests}
        require(type(sources) is tuple and all(type(s) is SourceBinding for s in sources),
                "immutable expected source roster required")
        self.sources = {(s.role, s.target): s for s in sources}
        require(set(self.sources) == self.keys and len(sources) == len(self.keys),
                "incomplete or duplicate expected source roster")
        self.validate_source_roster()
        require(type(capture_order) is tuple
                and capture_order == canonical_capture_order(roles, tests),
                "invalid exact paired capture schedule")
        self.capture_order = capture_order
        require(callable(verify_inputs), "mandatory input revalidation callback")
        self.records = {}
        self.captures = {}
        self.verify_inputs = verify_inputs

    def validate_source_roster(self):
        first = next(iter(self.sources.values()))
        for source in self.sources.values():
            require(all(getattr(source, field) == getattr(first, field) for field in
                        ("lock", "allocator", "toolchain")), "cross-role common input drift")
        roots = set()
        for role in self.roles:
            current = [self.sources[role, t] for t in self.tests]
            require(all(all(getattr(s, field) == getattr(current[0], field)
                        for field in ("root", "commit", "production", "tree")) for s in current),
                    "same-role source identity differs")
            require(current[0].root not in roots, "role source root alias")
            roots.add(current[0].root)
        for test in self.tests.values():
            bindings = [self.sources[role, test.target] for role in self.roles]
            require(all(s.harness == bindings[0].harness for s in bindings),
                    "cross-role harness mismatch")

    def add(self, role, test, root, env, log, receipt_path, receipt):
        key = (role, test.target)
        require(key in self.keys and key not in self.records
                and self.tests[test.target] == test, "foreign or repeated test receipt")
        # Bind identity to exact immutable bytes, not a mutable caller dict.
        snapshot = frozen_json(receipt)
        binding = (test, Path(root), dict(env), Path(log), Path(receipt_path), snapshot)
        verified = self._verify(key, binding, written=False)
        self.check_alias(verified)
        self.evidence.write_json(receipt_path, verified)
        self.records[key] = binding

    def check_alias(self, verified):
        for prior in self.records.values():
            saved = json.loads(prior[-1])
            require(saved["artifact_sha256"] != verified["artifact_sha256"]
                    and saved["artifact_proof"]["file_identity"][:2] !=
                    verified["artifact_proof"]["file_identity"][:2],
                    "role/test executable alias")

    def _verify(self, key, binding, *, written=True):
        role, _ = key
        test, root, env, log, receipt_path, snapshot = binding
        receipt = json.loads(snapshot)
        expected = self.sources[key]
        require(str(root) == str(expected.root) and receipt["identity"] == expected.identity()
                and receipt["run"] == json.loads(self.run_identity)
                and receipt["command"] == test.command(),
                "receipt source, role or test command mismatch")
        require(receipt["output"] == {k: env[k] for k in
                ("CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR")}, "receipt output drift")

        def native_identity():
            require(receipt["build_proof"] == self.evidence.proof(log)
                    and receipt["build_stderr_proof"] ==
                    self.evidence.proof(log.with_suffix(log.suffix + ".stderr")),
                    "retained build changed")
            path, record = artifact(self.evidence.read(log).decode(), root, env, self.host, test)
            proof = binary_proof(path, self.host, self.strict, self.run)
            require(str(path) == receipt["artifact"] and record == receipt["compiler_record"]
                    and proof == receipt["artifact_proof"] and proof["sha256"] == receipt["artifact_sha256"],
                    "role/test executable changed")
            return proof

        first_proof = native_identity()
        # Separate mutable callback arguments from the retained binding.
        callback_env = dict(env)
        callback_receipt = json.loads(snapshot)
        require(self.verify_inputs(role, test, root, callback_env, callback_receipt) is True,
                "input revalidation did not explicitly succeed")
        require(callback_env == env and frozen_json(callback_receipt) == snapshot,
                "input revalidation mutated its arguments")
        self.evidence.verify_all()
        require(native_identity() == first_proof, "input revalidation changed native identity")
        if written:
            require(self.evidence.read_json(receipt_path) == receipt, "role/test receipt changed")
        return receipt

    def verify_all(self):
        require(set(self.records) == self.keys, "incomplete role/test receipt roster")
        self.evidence.verify_all()
        self.validate_source_roster()
        receipts = {key: self._verify(key, binding) for key, binding in self.records.items()}
        first = next(iter(receipts.values()))
        for receipt in receipts.values():
            require(all(receipt[field] == first[field] for field in
                        ("versions", "toolchain_files", "compile_control_sha256")),
                    "toolchains or compile environments differ")
        for test in self.tests.values():
            same_test = [receipts[role, test.target]["compiler_record"] for role in self.roles]
            require(all(row[field] == same_test[0][field] for row in same_test
                        for field in ("profile", "features")), "compiler profile/input differs")
        return receipts

    def capture_binding(self, sequence, role, test, invocation, stdout_path, stderr_path):
        receipts = self.verify_all()
        key = (role, test.target)
        require(type(sequence) is int and 0 <= sequence < len(self.capture_order)
                and self.capture_order[sequence] == key and self.tests[test.target] == test,
                "foreign capture sequence or workload")
        receipt = receipts[key]
        require(invocation == test.invocation(receipt["artifact"]), "capture invocation mismatch")
        stdout_path, stderr_path = Path(stdout_path), Path(stderr_path)
        require(stdout_path != stderr_path and stdout_path.is_relative_to(self.run)
                and stderr_path.is_relative_to(self.run), "invalid raw capture paths")
        build_paths = set()
        for binding in self.records.values():
            build_paths.update((binding[3], binding[3].with_suffix(binding[3].suffix + ".stderr"), binding[4]))
        require(stdout_path not in build_paths and stderr_path not in build_paths,
                "capture aliases retained build")
        test.check_libtest(self.evidence.read(stdout_path).decode())
        return {"run": json.loads(self.run_identity), "sequence": sequence,
                "role": role, "test": test.target, "case": test.case, "filtered": test.filtered,
                "source": receipt["identity"], "invocation": list(invocation),
                "artifact": receipt["artifact"], "artifact_proof": receipt["artifact_proof"],
                "receipt_proof": self.evidence.proof(self.records[key][-2]),
                "stdout": str(stdout_path), "stderr": str(stderr_path),
                "stdout_proof": self.evidence.proof(stdout_path),
                "stderr_proof": self.evidence.proof(stderr_path)}

    def record_capture(self, sequence, role, test, invocation, stdout_path, stderr_path, receipt_path):
        require(sequence == len(self.captures) and sequence not in self.captures,
                "unordered or repeated capture")
        capture = self.capture_binding(sequence, role, test, invocation, stdout_path, stderr_path)
        log_paths = {capture["stdout"], capture["stderr"]}
        for previous in self.captures.values():
            old = json.loads(previous[1])
            require(log_paths.isdisjoint((old["stdout"], old["stderr"])), "raw capture path reused")
        receipt_path = Path(receipt_path)
        self.evidence.write_json(receipt_path, capture)
        self.captures[sequence] = (receipt_path, frozen_json(capture))
        return capture

    def replay_captures(self):
        require(len(self.captures) == len(self.capture_order), "incomplete capture roster")
        replay = []
        for sequence, (role, target) in enumerate(self.capture_order):
            path, snapshot = self.captures[sequence]
            saved = json.loads(snapshot)
            require(self.evidence.read_json(path) == saved, "capture receipt changed")
            actual = self.capture_binding(sequence, role, self.tests[target], saved["invocation"],
                                          saved["stdout"], saved["stderr"])
            require(frozen_json(actual) == snapshot, "replayed capture binding differs")
            replay.append((actual, self.evidence.read(Path(actual["stdout"])),
                           self.evidence.read(Path(actual["stderr"]))))
        self.evidence.verify_all()
        return replay
