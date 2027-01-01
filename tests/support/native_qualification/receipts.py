"""Exact per-role/per-test evidence bindings; no workload scheduling policy."""
from pathlib import Path
import json
import re

from native import artifact, binary_proof, require, TestDescriptor


class ReceiptRoster:
    """Write once and reverify all exact declared compiler receipts.

    Callers provide source/epoch/config/toolchain checks from their workload.
    Paths are supplied once per role and do not come from retained JSON.
    """

    def __init__(self, evidence, strict, run, run_identity, host, roles, tests, verify_inputs):
        self.evidence, self.strict = evidence, strict
        self.run, self.host = Path(run), host
        self.run_identity = json.dumps(run_identity, sort_keys=True, allow_nan=False)
        require(type(tests) is tuple and all(type(t) is TestDescriptor for t in tests),
                "immutable workload roster required")
        require(len({t.target for t in tests}) == len(tests) and tests,
                "duplicate or empty test roster")
        self.tests = {t.target: t for t in tests}
        self.roles = tuple(roles)
        require(self.roles and len(set(self.roles)) == len(self.roles)
                and all(re.fullmatch(r"[A-Za-z0-9_-]+", r) for r in self.roles),
                "invalid role roster")
        self.keys = {(r, t.target) for r in self.roles for t in tests}
        self.records = {}
        self.verify_inputs = verify_inputs

    def add(self, role, test, root, env, log, receipt_path, receipt):
        key = (role, test.target)
        require(key in self.keys and key not in self.records
                and self.tests[test.target] == test, "foreign or repeated test receipt")
        # Bind identity to the exact immutable bytes, not a mutable caller dict.
        snapshot = json.dumps(receipt, sort_keys=True, allow_nan=False)
        binding = (test, Path(root), dict(env), Path(log), Path(receipt_path), snapshot)
        verified = self._verify(key, binding, written=False)
        for prior in self.records.values():
            saved = json.loads(prior[-1])
            require(saved["artifact_sha256"] != verified["artifact_sha256"]
                    and saved["artifact_proof"]["file_identity"][:2] !=
                    verified["artifact_proof"]["file_identity"][:2],
                    "role/test executable alias")
        self.evidence.write_json(receipt_path, verified)
        self.records[key] = binding

    def _verify(self, key, binding, *, written=True):
        role, _ = key
        test, root, env, log, receipt_path, snapshot = binding
        receipt = json.loads(snapshot)
        require(receipt["run"] == json.loads(self.run_identity) and
                receipt["identity"]["role"] == role and receipt["command"] == test.command(),
                "receipt role or test command mismatch")
        require(receipt["output"] == {k: env[k] for k in
                ("CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR")}, "receipt output drift")
        require(receipt["build_proof"] == self.evidence.proof(log)
                and receipt["build_stderr_proof"] ==
                self.evidence.proof(log.with_suffix(log.suffix + ".stderr")),
                "retained build changed")
        path, record = artifact(self.evidence.read(log).decode(), root, env, self.host, test)
        proof = binary_proof(path, self.host, self.strict, self.run)
        require(str(path) == receipt["artifact"] and record == receipt["compiler_record"]
                and proof == receipt["artifact_proof"] and proof["sha256"] == receipt["artifact_sha256"],
                "role/test executable changed")
        self.verify_inputs(role, test, root, env, receipt)
        if written:
            require(self.evidence.read_json(receipt_path) == receipt, "role/test receipt changed")
        return receipt

    def verify_all(self):
        require(set(self.records) == self.keys, "incomplete role/test receipt roster")
        self.evidence.verify_all()
        receipts = {key: self._verify(key, binding) for key, binding in self.records.items()}
        first = next(iter(receipts.values()))
        for receipt in receipts.values():
            require(all(receipt[field] == first[field] for field in
                        ("versions", "toolchain_files", "compile_control_sha256")),
                    "toolchains or compile environments differ")
        for role in self.roles:
            identities = [receipts[role, test]["identity"] for test in self.tests]
            # Harness hashes are test-specific. Shared production identity is not.
            common = ("commit", "production", "tree", "lock", "allocator", "toolchain")
            require(all(identity[field] == identities[0][field] for identity in identities
                        for field in common), "same-role source identity differs")
        for test in self.tests.values():
            same_test = [receipts[role, test.target]["compiler_record"] for role in self.roles]
            require(all(row[field] == same_test[0][field] for row in same_test
                        for field in ("profile", "features")), "compiler profile/input differs")
        return receipts

    def capture_binding(self, role, test):
        receipts = self.verify_all()
        key = (role, test.target)
        require(key in self.keys and self.tests[test.target] == test,
                "foreign capture workload")
        receipt = receipts[key]
        return {"role": role, "test": test.target, "artifact": receipt["artifact"],
                "artifact_proof": receipt["artifact_proof"],
                "receipt_proof": self.evidence.proof(self.records[key][-2])}
