"""Source-only shared loop and runtime-provider identity controls."""
from pathlib import Path
from types import SimpleNamespace, ModuleType
from unittest.mock import patch
import copy
import hashlib
import tempfile
import unittest

from native import TestDescriptor
from receipts import SourceBinding
from workload import WorkloadRun, RuntimeProviders, role_directory, capture_label

POOL = TestDescriptor("kleio-db", "0.1.0", "connection_pool_contention_222",
                      "tests/connection_pool_contention_222.rs",
                      "warm_four_worker_two_slot_contention", 1)
JOIN = TestDescriptor("kleio-db", "0.1.0", "json_join_cost_226",
                      "tests/json_join_cost_226.rs", "paired_join_cost", 0)
TRAVERSAL = TestDescriptor("kleio-db", "0.1.0", "json_structural_allocation",
                           "tests/json_structural_allocation.rs", "paired_json_traversal", 1)
ROLES = ("baseline", "candidate")
ORDER = ("baseline", "candidate", "candidate", "baseline",
         "candidate", "baseline", "baseline", "candidate")


def bindings(root, tests):
    return tuple(SourceBinding(role, t.target, root / role, c * 40, c * 40, c * 40,
                               "1" * 64, "2" * 64, "3" * 64, h * 64)
                 for role, c in zip(ROLES, "ab") for t, h in zip(tests, "45"))


class FakeEvidence:
    def __init__(self):
        self.data = {}

    def write_json(self, path, data):
        if path in self.data:
            raise ValueError("duplicate evidence")
        self.data[path] = copy.deepcopy(data)

    def read_json(self, path):
        return copy.deepcopy(self.data[path])


class Runtime(unittest.TestCase):
    def test_runtime_provider_bytes_inventory_identity_and_module_alias(self):
        names = ("strict_checkout", "process_tree", "output_epoch", "windows_env",
                 "darwin_process", "windows_process")
        with tempfile.TemporaryDirectory() as temp:
            run = Path(temp).resolve()
            directory = run / "providers"
            directory.mkdir()
            modules, pins = {}, {}
            for name in names:
                path = directory / (name + ".py")
                path.write_bytes(name.encode())
                pins[path.name] = hashlib.sha256(name.encode()).hexdigest()
                module = ModuleType(name)
                module.__file__ = str(path)
                modules[name] = module
            strict = modules["strict_checkout"]
            strict._ordinary = lambda *_: True
            process = modules["process_tree"]
            process.darwin_process = modules["darwin_process"]
            process.windows_process = modules["windows_process"]
            args = (strict, process, modules["output_epoch"], modules["windows_env"])

            def proof(_strict, _root, item):
                return {"sha256": hashlib.sha256(item.read_bytes()).hexdigest(),
                        "file_identity": [item.stat().st_ino, item.stat().st_mtime_ns]}, None

            with patch("workload.RUNTIME_PINS", pins), patch.dict("sys.modules", modules), \
                    patch("workload.file_proof", side_effect=proof):
                runtime = RuntimeProviders(*args, run)
                runtime.verify(*args)
                for name in names:
                    same_path = ModuleType(name)
                    same_path.__file__ = modules[name].__file__
                    with patch.dict("sys.modules", {name: same_path}):
                        with self.assertRaises(ValueError):
                            runtime.verify(*args)
                    with patch.dict("sys.modules"):
                        del __import__("sys").modules[name]
                        with self.assertRaises(ValueError):
                            runtime.verify(*args)
                same_path = ModuleType("process_tree")
                same_path.__file__ = process.__file__
                same_path.darwin_process = process.darwin_process
                same_path.windows_process = process.windows_process
                with self.assertRaises(ValueError):
                    runtime.verify(strict, same_path, *args[2:])
                with self.assertRaises(ValueError):
                    RuntimeProviders(strict, same_path, *args[2:], run)
                with patch.dict("sys.modules"):
                    del __import__("sys").modules["strict_checkout"]
                    with self.assertRaises(ValueError):
                        RuntimeProviders(*args, run)
                process.darwin_process = same_path
                with self.assertRaises(ValueError):
                    runtime.verify(*args)
                process.darwin_process = modules["darwin_process"]
                path = directory / "output_epoch.py"
                path.write_bytes(b"changed")
                with self.assertRaises(ValueError):
                    runtime.verify(*args)
                path.write_bytes(b"output_epoch")
                with self.assertRaises(ValueError):
                    with patch("workload.file_proof", return_value=({"sha256": pins[path.name], "file_identity": [-1]}, None)):
                        runtime.verify(*args)
                (directory / "extra.py").write_bytes(b"foreign")
                with self.assertRaises(ValueError):
                    runtime.verify(*args)


class SharedLoop(unittest.TestCase):
    def fixture(self, root, tests):
        run = root / "evidence"
        run.mkdir()
        expected = bindings(root, tests)
        evidence = FakeEvidence()
        identity = {"nonce": "synthetic"}
        evidence.write_json(run / "run.json", identity)
        with patch("workload.RuntimeProviders", return_value=SimpleNamespace(proofs={}, verify=lambda *args: None)):
            session = WorkloadRun(evidence, object(), object(), object(), object(), run, identity, "fixture",
                                  ROLES, tests, expected, tuple((r, t.target) for r in ORDER for t in tests),
                                  lambda b: b.identity(), lambda: True, budget_seconds=35 * 60)
        return session

    def test_one_or_two_workloads_use_fresh_distinct_role_targets(self):
        for tests in ((POOL,), (JOIN, TRAVERSAL)):
            with self.subTest(tests=tests), tempfile.TemporaryDirectory() as temp:
                session = self.fixture(Path(temp).resolve(), tests)
                calls = []
                def inputs(root, directory, strict, windows):
                    calls.append((root, directory))
                    target, build = directory / "target", directory / "intermediate"
                    target.mkdir()
                    build.mkdir()
                    return {"CARGO_HOME": str(directory), "CARGO_TARGET_DIR": str(target),
                            "CARGO_BUILD_BUILD_DIR": str(build)}, {}
                session.epoch_provider = SimpleNamespace(before_metadata=lambda *args: {})
                with patch("workload.cargo_inputs", side_effect=inputs), \
                        patch("workload.validate_cargo_configs", return_value=None):
                    session.prepare()
                self.assertEqual(len(calls), 2 * len(tests))
                self.assertEqual(len({directory for _, directory in calls}), len(calls))
                for role in ROLES:
                    for test in tests:
                        key = (role, test.target)
                        self.assertEqual(session.directory(key), role_directory(session.run, *key, tests))
                        self.assertTrue(Path(session.envs[key]["CARGO_TARGET_DIR"]).is_dir())
                self.assertEqual(len(session.order), 8 * len(tests))
                self.assertEqual(len({capture_label(i, *key, tests) for i, key in enumerate(session.order)}),
                                 len(session.order))

    def test_source_and_launch_callbacks_fail_closed(self):
        with tempfile.TemporaryDirectory() as temp:
            session = self.fixture(Path(temp).resolve(), (POOL,))
            session.verify_source = lambda binding: None
            with patch("workload.cargo_inputs") as mocked:
                with self.assertRaisesRegex(ValueError, "role source changed"):
                    session.prepare()
                mocked.assert_not_called()
            session.verify_launch = lambda: None
            with self.assertRaisesRegex(ValueError, "private launch"):
                session.verify_configs()

    def test_negative_verdict_and_postflight_never_pass(self):
        for allowed, footer in ((False, True), (True, False)):
            with self.subTest(allowed=allowed, footer=footer), tempfile.TemporaryDirectory() as temp:
                session = self.fixture(Path(temp).resolve(), (POOL,))
                raw = []
                session.envs = {key: {} for key in session.bindings}
                session.executable = {key: session.run / key[0] / key[1] for key in session.bindings}
                session.execute = lambda *args: SimpleNamespace(stdout=b"out", stderr=b"err")
                def record(sequence, role, test, invocation, out, err, receipt):
                    capture = {"sequence": sequence}
                    raw.append((capture, b"out", b"err"))
                    return capture
                session.roster = SimpleNamespace(verify_all=lambda: None, record_capture=record,
                                                 replay_captures=lambda: raw)
                with self.assertRaisesRegex(ValueError, "failed gate|postflight"):
                    session.measure(lambda capture, *_: [capture], lambda _: {"passed": allowed},
                                    lambda _: footer, failure_message="failed gate")
                self.assertEqual(session.evidence.read_json(session.run / "summary.json"), {"passed": allowed})

    def test_exact_capture_loop_with_both_schedules_and_postflight(self):
        for tests in ((POOL,), (JOIN, TRAVERSAL)):
            with self.subTest(tests=tests), tempfile.TemporaryDirectory() as temp:
                session = self.fixture(Path(temp).resolve(), tests)
                calls, raw, postflights = [], [], []
                session.envs = {key: {"fixture": str(key)} for key in session.bindings}
                session.executable = {key: session.run / key[0] / key[1] for key in session.bindings}
                def execute(argv, root, env, limit, log):
                    calls.append((argv, root, env, limit, log))
                    return SimpleNamespace(stdout=b"stdout", stderr=b"stderr")
                def record(sequence, role, test, invocation, out, err, receipt):
                    key = (role, test.target)
                    self.assertEqual(session.order[sequence], key)
                    self.assertEqual(invocation, test.invocation(session.executable[key]))
                    capture = {"sequence": sequence, "role": role, "test": test.target}
                    raw.append((capture, b"stdout", b"stderr"))
                    return capture
                session.execute = execute
                session.roster = SimpleNamespace(verify_all=lambda: None, record_capture=record,
                                                 replay_captures=lambda: raw)
                def parse(capture, stdout, stderr):
                    self.assertEqual((stdout, stderr), (b"stdout", b"stderr"))
                    return [capture]
                def postflight(_session):
                    postflights.append(True)
                    return True
                result = session.measure(parse, lambda rows: {"passed": len(rows) == len(session.order)},
                                         postflight, failure_message="fixture failure")
                self.assertTrue(result["passed"])
                self.assertEqual(len(calls), 8 * len(tests))
                self.assertEqual(postflights, [True])
                self.assertTrue(all(call[3] == 90 for call in calls))


if __name__ == "__main__":
    unittest.main()
