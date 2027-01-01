"""Bind the four instrumented source roles to exact historical trees."""
from pathlib import Path
import os
import subprocess
from compare import (BASE, ADAPTER, BASE_ADAPTER, ALLOCATOR, HARNESS, blob, git,
                     revision, require, sha, source_identity)
import overlay

FINAL = "727d03553e826df0dcbfe8701e2695727b9c050f"
R3_GATE = "8740208acb40cdbd86f60caa2b9a988e6c5d534d"
PATCHES = {
    "old": "e3778726b50f9bf24e433bbdb756189804b9ac5c06c4a3137c6f25ef72bcd787",
    "r1": "4b1ef826da44d2acdb9db7c6ef691eef4badcfcbe00a8db544ffd6d825569178",
    "r2": "fb61545785ee8a0cdb444773a321687cde7f2b291026b571b83f3573804fa153",
    "r3": "80822ddcafd324c0540ed050658986d5a7843853fcda34a06e2f43d617f1eb0b",
}


def prepare_roles(strict, roots, gate):
    strict.strict_checkout(gate, FINAL, required=("Cargo.toml", "Cargo.lock",
                                                   "rust-toolchain.toml"))
    require(revision(gate) == FINAL and git(gate, "merge-base", R3_GATE, FINAL).decode().strip() == R3_GATE,
            "diagnostic gate revision or reviewed parent changed")
    require(tuple(roots) == tuple(overlay.ROLES), "diagnostic role roots changed")
    for role, ref in overlay.ROLES.items():
        require(git(gate, "merge-base", BASE, ref).decode().strip() == BASE,
                "unrelated historical role")
    env = {**os.environ, "GIT_AUTHOR_NAME": "Kleio diagnostic fixture",
           "GIT_AUTHOR_EMAIL": "qualification@localhost",
           "GIT_COMMITTER_NAME": "Kleio diagnostic fixture",
           "GIT_COMMITTER_EMAIL": "qualification@localhost"}
    identities = {}
    common_harness = None
    for role, root in roots.items():
        ref = overlay.ROLES[role]
        strict.strict_checkout(root, ref, required=("Cargo.toml", "Cargo.lock",
                                                    "rust-toolchain.toml"))
        require(revision(root) == ref and root != gate, "wrong role source")
        # A private detached checkout is mandatory; never move a user's branch.
        result = subprocess.run(["git", "-C", str(root), "symbolic-ref", "-q", "HEAD"],
                                capture_output=True, timeout=10, check=False)
        require(result.returncode == 1 and not result.stdout and not result.stderr,
                "role checkout is not detached")
        files = overlay.overlay(gate, role)
        require(sha(overlay.patch(files).encode()) == PATCHES[role],
                "reviewed diagnostic source overlay changed")
        for name, (before, after) in files.items():
            path = root / name
            if before is None:
                require(not os.path.lexists(path), "new overlay path already exists")
                path.parent.mkdir(parents=True, exist_ok=True)
            else:
                require(path.read_bytes() == before.encode(), "role source preimage drift")
            path.write_bytes(after.encode())
            git(root, "add", "--", name)
        tree = git(root, "write-tree").decode().strip()
        commit = git(root, "commit-tree", tree, "-p", ref, "-m",
                     "Exact source-only diagnostic overlay", env=env).decode().strip()
        git(root, "update-ref", "HEAD", commit)
        expected = sorted(("A" if prev is None else "M") + "\t" + name
                          for name, (prev, _) in files.items())
        require(git(root, "diff", "--name-status", ref, commit).decode().splitlines() ==
                sorted(expected, key=lambda s: s.split("\t", 1)[1]),
                "unreviewed role source change")
        for name, (_, after) in files.items():
            require(blob(root, commit, name) == after.encode(), "role overlay bytes differ")
        identity = source_identity(strict, root, commit, ref, role)
        if common_harness is None:
            common_harness = identity["harness"]
        require(identity["harness"] == common_harness, "diagnostic workload drift")
        adapter = BASE_ADAPTER if role == "old" else ADAPTER
        require(identity["adapter"] == sha(blob(gate, FINAL, adapter)) and
                identity["allocator"] == sha(blob(gate, FINAL, ALLOCATOR)),
                "adapter or allocator drift")
        identities[role] = identity
    return identities
