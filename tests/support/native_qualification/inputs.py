"""Reviewed Cargo environment and immutable provider imports from the pool qualifier.

The role's lock/source identity must be admitted by the caller before any
network-capable action. This module makes no network calls.
"""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tomllib

from evidence import file_proof

PIN = "35f487503a971e26cd52f9bc3444d4a88eb20421"
PROVIDERS = {
    ".github/actions/crate-release-identity/strict_checkout.py":
        "b940c7f106d8b9cf576523eeea202eeb5410bbfc5deff30f705a937e06cb550e",
    "scripts/process_tree.py": "33e9ca32c2fc664885baf93833efd6e30aeace9b5be002f137ebd7d2a13fde2c",
    "scripts/darwin_process.py": "f0dd6b2036fa856e8734f82f0e2008f712fef9985196b788d25a227706811cd7",
    "scripts/windows_process.py": "1ef2482060413fa703c97b4c528ca6ce1241a8e0faccaae8627e092f147b8d07",
}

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


def provider_modules(atlas, candidate, run, base):
    require(revision(atlas) == PIN, "Atlas provider revision drift")
    directory = run / "providers"
    directory.mkdir()
    for relative, expected in PROVIDERS.items():
        data = blob(atlas, PIN, relative)
        require(sha(data) == expected, "Atlas provider content drift")
        (directory / Path(relative).name).write_bytes(data)
    # Reuse the already-qualified private preflight output rotation, not a copy.
    epoch_path = "tests/support/paired225/output_epoch.py"
    data = blob(candidate, base, epoch_path)
    require(sha(data) == "e185b16719dcda9c8169d8f3457e75732af5508abafa465786e6678da4d02e8e",
            "output epoch provider drift")
    (directory / "output_epoch.py").write_bytes(data)
    windows = blob(candidate, base, "tests/support/paired225/windows_env.py")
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
    forbidden = ("CARGO_PROFILE_", "CARGO_TARGET_", "CARGO_BUILD_", "CARGO_ENCODED_",
                 "CARGO_SOURCE_", "CARGO_REGISTRIES_", "RUSTFLAGS", "RUSTC", "RUSTDOC",
                 "RUSTUP_TOOLCHAIN", "CC_", "CXX_", "CFLAGS", "CXXFLAGS", "LDFLAGS", "AR_")
    require(not any(key.upper().startswith(forbidden) or key.upper() in ("CC", "CXX", "AR", "LD")
                    for key in os.environ), "unexpected inherited compiler/registry override")
    home = Path(os.environ["CARGO_HOME"]) if "CARGO_HOME" in os.environ else Path.home() / ".cargo"
    home = ensure_cargo_home(home, strict)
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
