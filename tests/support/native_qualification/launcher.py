"""Private, pinned native qualification launcher. Workloads supply policy only."""
import hashlib
import importlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
from typing import NamedTuple
import unittest

SHARED = "tests/support/native_qualification/"
LAUNCHER = SHARED + "launcher.py"
HANDOFF = SHARED + "candidate_handoff.py"
ENV_KEYS = ("GITHUB_EVENT_NAME", "GITHUB_EVENT_PATH", "GITHUB_REPOSITORY", "GITHUB_SHA",
            "GITHUB_WORKFLOW_SHA", "GITHUB_WORKFLOW_REF", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT",
            "EXPECTED_HEAD", "EXPECTED_BASE", "EXPECTED_TARGET", "RUNNER_OS")


class VerifierPolicy(NamedTuple):
    """Pin the independently qualified Atlas candidate-verifier adapter."""
    commit: str
    tree: str
    pins: tuple[tuple[str, str], ...]
    module: str
    workflow_path: str
    workflow_sha256: str


class LaunchPolicy(NamedTuple):
    repository: str
    base_ref: str
    historical: str
    provider_commit: str
    provider_tree: str
    adapter_prefix: str
    policy_path: str
    pins: tuple[tuple[str, str], ...]
    tests: tuple[str, ...]
    expected_tests: int
    adapter_module: str
    prefix: str
    verifier: VerifierPolicy | None = None

def require(condition, detail):
    if not condition:
        raise ValueError(detail)

def sha(data):
    return hashlib.sha256(data).hexdigest()

def git(root, *args):
    return subprocess.check_output(
        ["git", "--no-replace-objects", "-c", "core.hooksPath=/dev/null",
         "-C", str(root), *args], timeout=45,
        env={**os.environ, "GIT_NO_LAZY_FETCH": "1"},
    )

def revision(root, spec):
    return git(root, "rev-parse", spec).decode().strip()

def committed(root, head, path):
    entries = git(root, "ls-tree", "-rz", head, "--", path).split(b"\0")
    require(len(entries) == 2 and not entries[-1], "missing or ambiguous launcher source")
    meta, actual = entries[0].decode().split("\t", 1)
    mode, kind, oid = meta.split()
    require(mode == "100644" and kind == "blob" and actual == path
            and re.fullmatch(r"[0-9a-f]{40}", oid), "nonordinary launcher source")
    return git(root, "cat-file", "blob", oid)

def event_identity(env, event, policy):
    require(env["GITHUB_EVENT_NAME"] == "pull_request", "wrong qualification event")
    head, base = env["EXPECTED_HEAD"], env["EXPECTED_BASE"]
    pr = event["pull_request"]
    require(event["repository"]["full_name"] == env["GITHUB_REPOSITORY"] == policy.repository
            and pr["head"]["sha"] == head and pr["base"]["sha"] == base
            and pr["base"]["ref"] == policy.base_ref, "qualification event identity mismatch")
    for value in (head, base, env["GITHUB_SHA"], env["GITHUB_WORKFLOW_SHA"]):
        require(re.fullmatch(r"[0-9a-f]{40}", value), "invalid qualification Git identity")
    for value in (env["GITHUB_RUN_ID"], env["GITHUB_RUN_ATTEMPT"]):
        require(re.fullmatch(r"[1-9][0-9]*", value), "invalid qualification run identity")
    require(type(event["number"]) is int and event["number"] > 0,
            "invalid qualification PR identity")
    return {"head": head, "pr_base": base, "event": env["GITHUB_EVENT_NAME"],
            "repository": env["GITHUB_REPOSITORY"], "pr": event["number"],
            "run_id": env["GITHUB_RUN_ID"], "attempt": env["GITHUB_RUN_ATTEMPT"],
            "event_sha": env["GITHUB_SHA"], "workflow_sha": env["GITHUB_WORKFLOW_SHA"],
            "host": env["EXPECTED_TARGET"], "runner_os": env["RUNNER_OS"]}

def verify_source_identity(candidate, identity, policy):
    head, base = identity["head"], identity["pr_base"]
    require(revision(candidate, "HEAD") == head, "candidate revision mismatch")
    require(revision(candidate, base + "^{tree}") == policy.provider_tree
            and git(candidate, "merge-base", base, head).decode().strip() == base,
            "event base tree differs from reviewed provider-only tree")
    require(revision(candidate, policy.provider_commit + "^{tree}") == policy.provider_tree,
            "reviewed provider object changed")
    require(git(candidate, "merge-base", policy.historical, base).decode().strip()
            == policy.historical, "provider base diverged from historical control")
    return revision(candidate, "HEAD^{tree}")

def private_inventory(private, expected):
    directory = private.lstat()
    require(private.resolve(strict=True) == private and stat.S_ISDIR(directory.st_mode)
            and not (getattr(directory, "st_file_attributes", 0) & 0x400),
            "private source directory alias")
    require({p.name for p in private.iterdir()} == set(expected), "private source inventory drift")
    snapshot = {"": (directory.st_dev, directory.st_ino)}
    for name, digest in expected.items():
        item = private / name
        info = item.lstat()
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and not item.is_symlink()
                and not (getattr(info, "st_file_attributes", 0) & 0x400)
                and sha(item.read_bytes()) == digest, "private pinned source drift: " + name)
        after = item.lstat()
        require((info.st_dev, info.st_ino, info.st_mode, info.st_nlink, info.st_size,
                 info.st_mtime_ns, info.st_ctime_ns) ==
                (after.st_dev, after.st_ino, after.st_mode, after.st_nlink, after.st_size,
                 after.st_mtime_ns, after.st_ctime_ns), "private source changed during verification")
        snapshot[name] = (after.st_dev, after.st_ino, after.st_mode, after.st_nlink,
                          after.st_size, after.st_mtime_ns, after.st_ctime_ns)
    return snapshot

def validate_policy(policy, launcher_sha, policy_sha):
    require(type(policy) is LaunchPolicy, "invalid launcher policy")
    for value in (policy.historical, policy.provider_commit, policy.provider_tree):
        require(re.fullmatch(r"[0-9a-f]{40}", value), "invalid pinned Git object")
    require(re.fullmatch(r"tests/support/[A-Za-z0-9_]+/", policy.adapter_prefix)
            and policy.adapter_prefix != SHARED
            and policy.policy_path == policy.adapter_prefix + "launch.py",
            "invalid workload prefix or policy source")
    require(re.fullmatch(r"kleio[0-9]+-private-", policy.prefix), "invalid private prefix")
    require(type(policy.pins) is tuple and all(type(item) is tuple and len(item) == 2
                                               for item in policy.pins), "mutable source pins")
    pins = dict(policy.pins)
    require(len(pins) == len(policy.pins) and LAUNCHER not in pins
            and policy.policy_path not in pins, "duplicate launcher policy pins")
    pins.update({LAUNCHER: launcher_sha, policy.policy_path: policy_sha})
    require(all(re.fullmatch(r"[0-9a-f]{64}", digest) for digest in pins.values()),
            "invalid source digest")
    names = []
    for path in pins:
        prefix = SHARED if path.startswith(SHARED) else policy.adapter_prefix
        require(path.startswith(prefix) and re.fullmatch(r"[a-z][a-z0-9_]*\.py", path[len(prefix):]),
                "invalid private source path")
        names.append(Path(path).stem)
    require(len(names) == len(set(names)), "duplicate private import name")
    require(type(policy.tests) is tuple and policy.tests and len(set(policy.tests)) == len(policy.tests)
            and all(name.startswith("test_") and name in names for name in policy.tests)
            and type(policy.expected_tests) is int and policy.expected_tests > 0
            and policy.adapter_module in names and policy.adapter_module not in policy.tests,
            "invalid private workload control roster")
    require(all(SHARED + name + ".py" in pins
                for name in ("candidate_handoff", "evidence", "inputs", "native", "receipts", "workload")),
            "missing mandatory shared provider source")
    return pins

def verify_adapter_inventory(candidate, head, policy, pins):
    entries = git(candidate, "ls-tree", "-rz", head, "--", policy.adapter_prefix).split(b"\0")
    actual = set()
    for entry in entries:
        if entry:
            meta, name = entry.decode().split("\t", 1)
            require(meta.startswith("100644 blob ") and name not in actual,
                    "invalid adapter source inventory")
            actual.add(name)
    require(actual == {name for name in pins if name.startswith(policy.adapter_prefix)},
            "adapter source inventory differs from exact policy")

def stage(private, candidate, head, pins):
    expected = {}
    for relative, digest in pins.items():
        name = Path(relative).name
        require(name not in expected, "duplicate private import name")
        data = committed(candidate, head, relative)
        require(sha(data) == digest, "committed launcher source drift: " + relative)
        with (private / name).open("xb") as stream:
            stream.write(data)
        expected[name] = digest
    private_inventory(private, expected)
    return expected

def verify_imports(private, names, loaded):
    for name in names:
        if name not in sys.modules:
            require(name not in loaded, "private module disappeared: " + name)
            continue
        module = sys.modules[name]
        require(getattr(module, "__file__", None) == str(private / (name + ".py")),
                "foreign private module: " + name)
        require(name not in loaded or loaded[name] is module,
                "private module object changed: " + name)
        loaded[name] = module

def verify_candidate_proof(proof, identity, tree, verifier, env, event_sha256):
    """Compare an Atlas verifier's proof to this run; do not parse Git parents twice."""
    require(type(proof) is dict and type(verifier) is VerifierPolicy,
            "missing trusted candidate proof")
    workflow_ref = env["GITHUB_WORKFLOW_REF"]
    require(workflow_ref == (identity["repository"] + "/" + verifier.workflow_path
                             + "@refs/pull/" + str(identity["pr"]) + "/merge"),
            "workflow identity differs from exact PR merge qualifier")
    expected = {
        "repository": identity["repository"], "pr": identity["pr"], "event": identity["event"],
        "run_id": identity["run_id"], "attempt": identity["attempt"],
        "event_sha256": event_sha256, "head": identity["head"], "base": identity["pr_base"],
        "current_base": identity["pr_base"], "merge": identity["event_sha"],
        "parents": [identity["pr_base"], identity["head"]], "merge_tree": tree,
        "head_tree": tree, "workflow_sha": identity["workflow_sha"],
        "workflow_ref": workflow_ref, "workflow_sha256": verifier.workflow_sha256,
        "verifier_commit": verifier.commit, "verifier_tree": verifier.tree,
        "verifier_source_sha256": dict(verifier.pins),
        "strict_head_checkout": True, "strict_merge_checkout": True,
    }
    # bool is an int in Python; require exact strict success and integer PR.
    require(proof.keys() == expected.keys() and type(proof["pr"]) is int
            and proof["strict_head_checkout"] is True and proof["strict_merge_checkout"] is True
            and proof == expected, "trusted candidate proof does not bind exact event and source")
    return expected

def verify_trusted_environment(env, captured):
    require({key: env.get(key) for key in ENV_KEYS} == captured,
            "qualification trusted environment changed")

def verify_merge_identity(merge, identity, tree, verifier):
    require(revision(merge, "HEAD") == identity["event_sha"]
            and revision(merge, "HEAD^{tree}") == tree
            and revision(merge, identity["workflow_sha"] + "^{commit}") == identity["workflow_sha"],
            "event merge checkout, tree or workflow commit differs")
    require(sha(committed(merge, identity["workflow_sha"], verifier.workflow_path))
            == verifier.workflow_sha256, "workflow committed source differs from exact pin")

def acquire_candidate_proof(policy, identity, tree, event_sha256):
    verifier = policy.verifier
    require(type(verifier) is VerifierPolicy, "Atlas candidate verifier is not qualified or pinned")
    require(all(re.fullmatch(r"[0-9a-f]{40}", value) for value in (verifier.commit, verifier.tree))
            and re.fullmatch(r"\.github/workflows/[a-zA-Z0-9_-]+\.yml", verifier.workflow_path)
            and re.fullmatch(r"[0-9a-f]{64}", verifier.workflow_sha256),
            "invalid candidate-verifier policy")
    require(type(verifier.pins) is tuple and all(type(item) is tuple and len(item) == 2
                                                for item in verifier.pins),
            "mutable candidate-verifier source pins")
    pins = dict(verifier.pins)
    require(len(pins) == len(verifier.pins)
            and all(re.fullmatch(r"(?:[a-zA-Z0-9_.-]+/)*[a-z][a-z0-9_]*\.py", path)
                    and all(part not in (".", "..") for part in path.split("/"))
                    and re.fullmatch(r"[0-9a-f]{64}", digest) for path, digest in pins.items()),
            "invalid candidate-verifier source inventory")
    names = tuple(Path(path).stem for path in pins)
    require(len(names) == len(set(names)) and verifier.module in names
            and "atlas_guard_candidate" in names and "strict_checkout" in names,
            "missing required Atlas candidate or checkout provider")
    root = (Path.cwd() / "candidate-verifier").resolve(strict=True)
    require(revision(root, "HEAD") == verifier.commit
            and revision(root, "HEAD^{tree}") == verifier.tree, "Atlas candidate-verifier revision drift")
    candidate = (Path.cwd() / "candidate").resolve(strict=True)
    merge = (Path.cwd() / "event-candidate").resolve(strict=True)
    require(len({candidate, merge, root}) == 3, "candidate/verifier checkout alias")
    verify_merge_identity(merge, identity, tree, verifier)
    binding = {"verifier_commit": verifier.commit, "verifier_tree": verifier.tree,
               "verifier_source_sha256": pins}
    with tempfile.TemporaryDirectory(prefix="atlas-candidate-verifier-", dir=os.environ["RUNNER_TEMP"]) as temp:
        private = Path(temp).resolve(strict=True)
        inventory = stage(private, root, verifier.commit, pins)
        snapshot = private_inventory(private, inventory)
        require(not any(name in sys.modules for name in names), "Atlas verifier import shadow")
        loaded = {}
        sys.path.insert(0, str(private))
        try:
            adapter = importlib.import_module(verifier.module)
            verify_imports(private, names, loaded)
            proof = adapter.verify_candidate(candidate, merge, dict(identity), verifier.workflow_path,
                                              verifier.workflow_sha256, binding)
            verify_imports(private, names, loaded)
            require(all(name in loaded for name in names)
                    and private_inventory(private, inventory) == snapshot,
                    "Atlas verifier source or import inventory drift")
            verify_merge_identity(merge, identity, tree, verifier)
            return verify_candidate_proof(proof, identity, tree, verifier, os.environ, event_sha256)
        finally:
            sys.path.remove(str(private))
            for name, module in loaded.items():
                if sys.modules.get(name) is module:
                    del sys.modules[name]
def authorize_verifier(policy, trusted):
    require(type(trusted) is VerifierPolicy and type(policy.verifier) is VerifierPolicy
            and policy.verifier == trusted, "Atlas candidate verifier is not independently authorized")

def launch(policy, launcher_sha, policy_sha, trusted_verifier=None):
    require(sys.flags.isolated and sys.flags.no_site and sys.dont_write_bytecode,
            "private launcher requires Python -I -S -B")
    pins = validate_policy(policy, launcher_sha, policy_sha)
    env = os.environ
    with Path(env["GITHUB_EVENT_PATH"]).open("rb") as stream:
        event_bytes = stream.read(16 * 1024 * 1024 + 1)
    require(len(event_bytes) <= 16 * 1024 * 1024, "qualification event exceeds budget")
    event = json.loads(event_bytes)
    identity = event_identity(env, event, policy)
    candidate = (Path.cwd() / "candidate").resolve(strict=True)
    head = identity["head"]
    tree = verify_source_identity(candidate, identity, policy)
    authorize_verifier(policy, trusted_verifier)
    captured_env = {key: env[key] for key in ENV_KEYS}
    verify_adapter_inventory(candidate, head, policy, pins)
    for relative, digest in pins.items():
        if relative.startswith(SHARED):
            require(sha(committed(candidate, policy.provider_commit, relative)) == digest,
                    "candidate shared source differs from reviewed provider")
    handoff = committed(candidate, head, HANDOFF)
    require(sha(handoff) == pins[HANDOFF], "candidate handoff source differs")
    namespace = {"__name__": "pinned_candidate_handoff"}
    exec(compile(handoff, "pinned-candidate-handoff", "exec"), namespace)
    raw = committed(candidate, head, LAUNCHER)
    merge = (Path.cwd() / "event-candidate").resolve(strict=True)

    proof_identity = dict(identity)

    def proof_at_boundary():
        verify_merge_identity(merge, identity, tree, policy.verifier)
        proof = namespace["collect"](raw, launcher_sha, policy.verifier, proof_identity, tree, sha(event_bytes))
        verify_merge_identity(merge, identity, tree, policy.verifier)
        return verify_candidate_proof(proof, identity, tree, policy.verifier, env, sha(event_bytes))

    candidate_proof = proof_at_boundary()
    identity.update(tree=tree, provider=policy.provider_commit,
                    provider_tree=policy.provider_tree, historical=policy.historical,
                    launcher_sha256=launcher_sha, policy_sha256=policy_sha, source_sha256=pins,
                    candidate_proof=candidate_proof)
    with tempfile.TemporaryDirectory(prefix=policy.prefix, dir=env["RUNNER_TEMP"]) as temp:
        private = Path(temp).resolve(strict=True)
        expected = stage(private, candidate, head, pins)
        modules = tuple(Path(name).stem for name in expected)
        require(not any(name in sys.modules for name in modules), "private import shadow")
        loaded = {}
        private_identity = private_inventory(private, expected)

        def verify_launch():
            require(private_inventory(private, expected) == private_identity,
                    "private source identity changed")
            verify_imports(private, modules, loaded)
            require(revision(candidate, "HEAD") == head
                    and revision(candidate, "HEAD^{tree}") == tree,
                    "candidate launch identity drift")
            verify_trusted_environment(env, captured_env)
            with Path(env["GITHUB_EVENT_PATH"]).open("rb") as stream:
                current = stream.read(len(event_bytes) + 1)
            require(current == event_bytes, "qualification event bytes changed")
            verify_merge_identity(merge, identity, tree, policy.verifier)
            return True

        sys.path.insert(0, str(private))
        try:
            atlas = (Path.cwd() / "atlas-provider").resolve(strict=True)
            # Import only from the staged input provider, whose runtime pins
            # govern the strict checkout and process implementation.
            inputs = importlib.import_module("inputs")
            require(revision(atlas, "HEAD") == inputs.PIN, "Atlas test provider identity mismatch")
            os.environ["ATLAS_PROVIDER_TEST_PATH"] = str(
                atlas / ".github/actions/crate-release-identity/strict_checkout.py")
            suite = unittest.defaultTestLoader.loadTestsFromNames(policy.tests)
            verify_launch()
            result = unittest.TextTestRunner(verbosity=2).run(suite)
            require(result.wasSuccessful() and not result.skipped
                    and result.testsRun == policy.expected_tests,
                    "workload comparator controls failed or skipped")
            verify_launch()
            print(json.dumps(identity, sort_keys=True))
            adapter = importlib.import_module(policy.adapter_module)
            verify_launch()
            adapter.main(identity, verify_launch)
            verify_launch()
            require(proof_at_boundary() == candidate_proof, "live current-base admission changed")
            verify_launch()
        finally:
            sys.path.remove(str(private))
def bootstrap(policy_path, policy_sha, launcher_sha, trusted_verifier=None):
    candidate = (Path.cwd() / "candidate").resolve(strict=True)
    head = os.environ["EXPECTED_HEAD"]
    require(re.fullmatch(r"[0-9a-f]{40}", head) and revision(candidate, "HEAD") == head,
            "candidate bootstrap revision mismatch")
    require(re.fullmatch(r"tests/support/[a-z][a-z0-9_]*/launch\.py", policy_path)
            and re.fullmatch(r"[0-9a-f]{64}", policy_sha)
            and re.fullmatch(r"[0-9a-f]{64}", launcher_sha), "invalid bootstrap policy pin")
    raw = committed(candidate, head, policy_path)
    require(sha(raw) == policy_sha and sha(committed(candidate, head, LAUNCHER)) == launcher_sha,
            "bootstrap source digest mismatch")
    namespace = {"__name__": "pinned_policy"}
    exec(compile(raw, "pinned-workload-policy", "exec"), namespace)
    policy = namespace["define"](LaunchPolicy)
    require(type(policy) is LaunchPolicy and policy.policy_path == policy_path,
            "bootstrap policy source mismatch")
    launch(policy, launcher_sha, policy_sha, trusted_verifier)

if __name__ == "__main__":
    raise SystemExit("execute the workflow's pinned bootstrap")
