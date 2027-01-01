"""Fresh, private, source-only launch boundary for the historical pool diagnostic."""
from pathlib import Path
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import tempfile

HEAD = "727d03553e826df0dcbfe8701e2695727b9c050f"
BASE = "7669c3ee305534de1f63faa80aaf825188e8b755"
ATLAS = "35f487503a971e26cd52f9bc3444d4a88eb20421"
ROLES = {
    "old": BASE,
    "r1": "6c45749660104924329579b15a579c4308a120ca",
    "r2": "0a893d9223ad4a90109f892964e03275d6ae5159",
    "r3": "5182c222ee0cf0f9aa02323b562f4076d50b51cd",
    "exact-gate": HEAD,
}
DIAGNOSTIC = {
    "coordinator.py": "05596f5a981c4df571bbc5c08fb115024119c8602119fb0f2ee723964326144d",
    "diagnostic_prepare.py": "4a9cd52e2b2f68b1b0960315408a0d40e1260fec382194ae0584b7e000042d4a",
    "diagnostics_records.py": "ba310954310a56428191b41cc0259790a91ded9c607c034d9c0261b14d0c986d",
    "overlay.py": "02714f975035fabae954387650518a280c2cb81a321203c0324167f3c0ff6b6f",
}
GATE = {
    "compare.py": ("tests/support/pool222/compare.py",
                   "15fa4a035ec8d97c93617039abe5e21a36ed46986f26e816ab260445854e0c10"),
    "records.py": ("tests/support/pool222/records.py",
                   "e0fcd70e838305dc06476a74868667c7f3f2e8b719deca03c39ebb3eba8f688a"),
    "evidence.py": ("tests/support/pool222/evidence.py",
                    "2134208f66fd02008df96ef0ccc9cf08b62d25254679d254729450f507fef2a5"),
    "windows_env.py": ("tests/support/paired225/windows_env.py",
                       "92754f310ce14f8ed687f3ef88f378e1fc5d75b6491936463a01dc97ca0e37cd"),
}
SCRIPTS = DIAGNOSTIC | {name: value[1] for name, value in GATE.items()}
SOURCE_FOLDER = ".github/diagnostics/pool222"


def require(ok, detail):
    if not ok:
        raise ValueError(detail)


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def ordinary(path, directory=False):
    info = path.lstat()
    require(path.is_absolute() and path.resolve(strict=True) == path
            and not path.is_symlink() and not (getattr(info, "st_file_attributes", 0) & 0x400)
            and (stat.S_ISDIR(info.st_mode) if directory else
                 stat.S_ISREG(info.st_mode) and info.st_nlink == 1),
            "alias or nonordinary diagnostic path: " + str(path))
    return info


def checked_bytes(path, expected):
    before = ordinary(path)
    raw = path.read_bytes()
    after = ordinary(path)
    require((before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns) ==
            (after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns)
            and sha(raw) == expected, "diagnostic input digest mismatch: " + str(path))
    return raw


def verify_bundle(bundle):
    ordinary(bundle, True)
    require({p.name for p in bundle.iterdir()} == set(SCRIPTS),
            "diagnostic script bundle has cache, shadow, or missing source")
    for name, digest in SCRIPTS.items():
        checked_bytes(bundle / name, digest)


def git(root, *args):
    env = {key: value for key, value in os.environ.items() if not key.upper().startswith("GIT_")}
    env.update(GIT_NO_LAZY_FETCH="1", GIT_TERMINAL_PROMPT="0",
               GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
    return subprocess.check_output(["git", "--no-replace-objects", "-c",
                                    f"core.hooksPath={os.devnull}", "-c",
                                    "core.autocrlf=false", "-c", "submodule.recurse=false",
                                    "-C", str(root), *args], env=env, timeout=180)


def source_head(root, expected):
    ordinary(root, True)
    require(re.fullmatch("[0-9a-f]{40}", expected) and
            git(root, "rev-parse", "HEAD").decode().strip() == expected, "checkout identity drift")


def github_identity():
    run = os.environ["GITHUB_RUN_ID"]
    attempt = os.environ["GITHUB_RUN_ATTEMPT"]
    require(re.fullmatch("[1-9][0-9]*", run) and re.fullmatch("[1-9][0-9]*", attempt),
            "missing or malformed GitHub run identity")
    return {"repository": os.environ["GITHUB_REPOSITORY"],
            "event": os.environ["GITHUB_EVENT_NAME"], "run_id": run, "attempt": attempt,
            "runner_environment": os.environ["RUNNER_ENVIRONMENT"]}


def validate_event():
    require(os.environ["DIAGNOSTIC_PR_BASE"] == HEAD
            and os.environ["EXPECTED_BASE"] == BASE
            and os.environ["EXPECTED_HEAD"] == HEAD
            and os.environ["GITHUB_EVENT_NAME"] == "pull_request"
            and os.environ["GITHUB_REPOSITORY"] == "ryancinsight/kleio"
            and os.environ["RUNNER_ENVIRONMENT"] == "github-hosted"
            and re.fullmatch("[0-9a-f]{40}", os.environ["DIAGNOSTIC_PR_HEAD"]),
            "diagnostic event, current parent head, or native runner changed")
    return github_identity()


def source_inventory(source, diagnostic_head):
    source_head(source, diagnostic_head)
    require(git(source, "merge-base", HEAD, diagnostic_head).decode().strip() == HEAD,
            "diagnostic branch does not descend from reviewed parent")
    changed = git(source, "diff", "--name-status", "--no-renames", HEAD, diagnostic_head).decode().splitlines()
    allowed = {SOURCE_FOLDER + "/" + name for name in (*DIAGNOSTIC, "launch.py")} | {
        ".github/workflows/pool-history-diagnostic.yml"
    }
    require(len(changed) == len(allowed) and set(changed) == {"A\t" + x for x in allowed},
            "diagnostic branch changes production or omits reviewed infrastructure")
    inventory = {}
    for relative in sorted(allowed):
        raw = git(source, "show", diagnostic_head + ":" + relative)
        digest = sha(raw)
        checked_bytes(source / relative, digest)
        if relative.startswith(SOURCE_FOLDER + "/"):
            name = Path(relative).name
            require(digest == (DIAGNOSTIC[name] if name in DIAGNOSTIC
                               else sha(Path(__file__).read_bytes())),
                    "diagnostic launcher or script differs from reviewed source")
        inventory[relative] = digest
    tree = git(source, "rev-parse", diagnostic_head + "^{tree}").decode().strip()
    require(re.fullmatch("[0-9a-f]{40}", tree), "invalid diagnostic tree")
    return {"diagnostic_tree": tree, "source_digests": inventory}


def launch_manifest(root, source, atlas):
    identity = validate_event()
    head = os.environ["DIAGNOSTIC_PR_HEAD"]
    return {"head": HEAD, "base": BASE, "diagnostic_head": head,
            **source_inventory(source, head), "github": identity,
            "script_digests": dict(SCRIPTS), "role_revisions": ROLES,
            "source": str(source), "atlas": str(atlas), "root": str(root)}


def prepare(source, atlas, temp):
    validate_event()
    ordinary(temp, True)
    source_inventory(source, os.environ["DIAGNOSTIC_PR_HEAD"])
    source_head(atlas, ATLAS)
    # Only source bytes, never the staged checkout's import cache or executables.
    contents = {name: checked_bytes(source / SOURCE_FOLDER / name, digest)
                for name, digest in DIAGNOSTIC.items()}
    for name, (relative, digest) in GATE.items():
        data = git(source, "show", HEAD + ":" + relative)
        require(sha(data) == digest, "exact gate helper drift: " + relative)
        contents[name] = data
    root = Path(tempfile.mkdtemp(prefix="kleio222-private-", dir=temp))
    ordinary(root, True)
    scripts = root / "scripts"
    scripts.mkdir()
    for name, raw in contents.items():
        with (scripts / name).open("xb") as stream:
            stream.write(raw)
    verify_bundle(scripts)
    # Full independent role checkouts, no alternates, links, hooks, credentials,
    # submodule checkout, or remote fetch. All commits must already exist locally.
    for role, ref in ROLES.items():
        require(git(source, "rev-parse", ref + "^{commit}").decode().strip() == ref,
                "reviewed role missing: " + role)
        git(source, "clone", "--no-local", "--no-hardlinks", "--no-checkout", "--",
            str(source), str(root / role))
        git(root / role, "checkout", "--detach", ref)
        git(root / role, "remote", "remove", "origin")
        source_head(root / role, ref)
        require(not (root / role / ".git/objects/info/alternates").exists(),
                "role clone unexpectedly uses alternates")
    manifest = launch_manifest(root, source, atlas)
    with (root / "launch.json").open("x", encoding="utf-8") as stream:
        json.dump(manifest, stream, sort_keys=True)
    return root


def verify_root(root, temp):
    validate_event()
    ordinary(temp, True)
    ordinary(root, True)
    require(root.parent == temp and root.name.startswith("kleio222-private-"),
            "input root not fresh private runner path")
    require({p.name for p in root.iterdir()} == set(ROLES) | {"scripts", "launch.json"},
            "unexpected private root entry")
    manifest_path = root / "launch.json"
    ordinary(manifest_path)
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    atlas = Path(manifest["atlas"])
    source = Path(manifest["source"])
    require(manifest == launch_manifest(root, source, atlas), "private launch receipt drift")
    source_head(atlas, ATLAS)
    for role, revision in ROLES.items():
        source_head(root / role, revision)
    verify_bundle(root / "scripts")
    output = temp / "kleio222-diagnostic"
    require(not os.path.lexists(output), "diagnostic output root already exists")
    return atlas, sha(manifest_path.read_bytes())


def main():
    require(sys.flags.isolated and sys.flags.no_site and sys.dont_write_bytecode,
            "launch requires Python -I -S -B")
    mode, *arguments = sys.argv[1:]
    temp = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
    if mode == "prepare" and len(arguments) == 2:
        print(prepare(Path(arguments[0]).absolute(),
                      Path(arguments[1]).absolute(), temp))
    elif mode == "run" and len(arguments) == 1:
        root = Path(arguments[0])
        atlas, receipt_digest = verify_root(root, temp)
        env = {**os.environ, "VERIFIED_ATLAS_CHECKOUT": str(atlas),
               "VERIFIED_LAUNCH_RECEIPT_SHA256": receipt_digest}
        # The complete hash-checked bundle has no shadow or pycache entries.
        command = [sys.executable, "-I", "-S", "-B", str(root / "scripts/coordinator.py")]
        raise SystemExit(subprocess.call(command, cwd=root, env=env))
    else:
        raise ValueError("usage: launch.py prepare <source> <atlas> | run <private root>")


if __name__ == "__main__":
    main()
