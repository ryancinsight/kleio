"""Shared native Cargo identity helpers. Workload policy is an explicit frozen descriptor."""
from dataclasses import dataclass
from pathlib import Path, PurePosixPath, PureWindowsPath
from urllib.parse import quote_from_bytes
import json
import os
import re
import stat
from evidence import file_proof

HOSTS = ("x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-msvc")
PROFILE = {"debug_assertions": False, "debuginfo": 0, "opt_level": "3",
           "overflow_checks": False, "test": True}


def require(condition, message):
    if not condition:
        raise ValueError(message)


@dataclass(frozen=True, slots=True)
class TestDescriptor:
    package: str
    version: str
    target: str
    harness: str
    case: str
    filtered: int
    manifest: str = "Cargo.toml"
    edition: str = "2021"
    features: tuple[str, ...] = ()
    profile: tuple = tuple(PROFILE.items())

    def __post_init__(self):
        for value in (self.package, self.target):
            require(re.fullmatch(r"[A-Za-z0-9_-]+", value), "invalid workload name")
        require(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", self.version), "invalid package version")
        for relative in (self.harness, self.manifest):
            path = PurePosixPath(relative)
            require(not path.is_absolute() and str(path) == relative and
                    all(re.fullmatch(r"[A-Za-z0-9_.-]+", p) and p not in (".", "..")
                        for p in path.parts), "invalid workload path")
        require(self.harness.endswith(".rs") and self.manifest == "Cargo.toml",
                "invalid workload source")
        require(re.fullmatch(r"[A-Za-z0-9_:]+", self.case) and
                type(self.filtered) is int and self.filtered >= 0, "invalid libtest identity")
        require(self.edition in ("2018", "2021", "2024") and
                type(self.features) is tuple and self.features == tuple(sorted(set(self.features))) and
                all(re.fullmatch(r"[A-Za-z0-9_+-]+", f) for f in self.features),
                "invalid feature identity")
        # The current consumers require the same release test profile, not
        # configurable caller-supplied compiler settings.
        require(type(self.profile) is tuple and self.profile == tuple(PROFILE.items()) and
                all(type(v) is type(PROFILE[k]) for k, v in self.profile),
                "unexpected release test profile")

    def command(self):
        command = ["cargo", "test", "--locked", "--offline", "--release",
                   "-p", self.package, "--test", self.target, "--no-default-features"]
        if self.features:
            command.extend(("--features", ",".join(self.features)))
        command.extend(("--no-run", "--message-format=json"))
        return command

    def invocation(self, executable):
        return [str(executable), "--exact", self.case, "--ignored", "--nocapture", "--color", "never"]

    def check_libtest(self, stdout):
        require(re.fullmatch(r"\nrunning 1 test\ntest " + re.escape(self.case) +
                r" \.\.\. ok\n\ntest result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; " +
                str(self.filtered) + r" filtered out; finished in [0-9]+\.[0-9]{2}s\n\n", stdout),
                "selected benchmark did not complete exactly")


def validate_toolchain(command, output, host):
    require(host in HOSTS and command in ("cargo", "rustc"), "unknown native toolchain")
    lines = output.splitlines()
    require(bool(lines) and re.fullmatch(command + r" 1\.97\.0 \([0-9a-f]+ [0-9]{4}-[0-9]{2}-[0-9]{2}\)", lines[0]),
            "wrong tool version")
    require([line for line in lines if line.startswith("host: ")] == ["host: " + host]
            and [line for line in lines if line.startswith("release: ")] == ["release: 1.97.0"],
            "wrong native host or compiler release")


def binary_host(stream, host):
    # Check the native binary's format and declared machine, not its filename alone.
    head = stream.read(64)
    if host == HOSTS[0]:
        return head[:6] == b"\x7fELF\x02\x01" and head[18:20] == b"\x3e\x00"
    if host == HOSTS[1]:
        return head[:8] == b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01"
    if host == HOSTS[2] and head[:2] == b"MZ" and len(head) == 64:
        offset = int.from_bytes(head[60:64], "little")
        if not 64 <= offset <= 1024 * 1024:
            return False
        stream.seek(offset)
        return stream.read(6) == b"PE\x00\x00\x64\x86"
    return False


def binary_proof(executable, host, strict, root=None):
    # Anchor ancestor handles at the private run root, not a mutable output parent.
    root = executable.parent if root is None else Path(root)
    require(executable.is_absolute() and executable.is_relative_to(root)
            and executable.resolve(strict=True) == executable, "artifact path alias")
    require(host == HOSTS[2] or os.access(executable, os.X_OK),
            "artifact is not executable")

    def check_header(stream):
        require(binary_host(stream, host), "artifact machine does not match declared native target")

    return file_proof(strict, root, executable, validate=check_header)[0]


def strict_json(line):
    def pairs(items):
        result = {}
        for key, value in items:
            require(key not in result, "duplicate Cargo JSON key")
            result[key] = value
        return result

    def bad_constant(value):
        raise ValueError("nonfinite Cargo JSON: " + value)

    return json.loads(line, object_pairs_hook=pairs, parse_constant=bad_constant)


def source_uri(source, host):
    # Cargo uses file URLs for absolute local source paths. Restrict Windows
    # replay to ordinary drive roots (the verified hosted runner contract).
    if host == HOSTS[2]:
        require(re.fullmatch(r"[A-Za-z]:", source.drive), "unsupported Windows root")
        return "file:///" + source.drive + quote_from_bytes(
            source.as_posix()[2:].encode("utf-8"), safe="/")
    return "file://" + quote_from_bytes(os.fsencode(str(source)), safe="/")


def compiler_artifact(lines, source, intermediate, host, test):
    """Validate compiler records and lexical paths, without claiming file I/O.

    Allows an independent replay on a different OS. The live caller must
    additionally use artifact() and binary_proof() before each execution.
    """
    require(host in HOSTS and type(test) is TestDescriptor, "unexpected workload or host")
    path_type = PureWindowsPath if host == HOSTS[2] else PurePosixPath
    source, intermediate = path_type(source), path_type(intermediate)
    require(source.is_absolute() and intermediate.is_absolute(), "nonabsolute role paths")
    selected = []
    finished = False
    for line in lines.splitlines():
        if not line.strip():
            continue
        record = strict_json(line)
        require(not finished, "output follows Cargo build-finished")
        if record.get("reason") == "build-finished":
            require(record.get("success") is True, "Cargo build did not finish successfully")
            finished = True
        if (record.get("reason") == "compiler-artifact" and record.get("executable")
                and record["target"]["name"] == test.target):
            selected.append(record)
    require(finished and len(selected) == 1, "missing/duplicate artifact or incomplete Cargo output")
    record = selected[0]
    target = record["target"]
    profile = dict(test.profile)
    require(record["fresh"] is False and record["profile"] == profile
            and all(type(record["profile"][key]) is type(value) for key, value in profile.items())
            and record["features"] == list(test.features) and target["kind"] == ["test"]
            and target["crate_types"] == ["bin"] and target["edition"] == test.edition
            and target["doc"] is False and target["doctest"] is False and target["test"] is True,
            "unexpected executable profile/freshness")
    # Exact textual comparison also avoids Windows casefold aliases.
    require(record["package_id"] == f"path+{source_uri(source, host)}#{test.package}@{test.version}"
            and str(path_type(record["manifest_path"])) == str(source / test.manifest)
            and str(path_type(target["src_path"])) == str(source / test.harness),
            "artifact source mismatch")
    executable = path_type(record["executable"])
    suffix = r"\.exe" if host == HOSTS[2] else ""
    require(re.fullmatch(re.escape(test.target) + r"-[0-9a-f]{16}" + suffix,
                         executable.name) is not None
            and str(executable.parent) == str(intermediate / "release" / "deps"),
            "artifact output path mismatch")
    return executable, record


def artifact(lines, source, env, host, test):
    path, record = compiler_artifact(lines, source, env["CARGO_BUILD_BUILD_DIR"], host, test)
    executable = Path(path)
    require(executable.resolve(strict=True) == executable, "artifact output path alias")
    info = executable.lstat()
    require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and not executable.is_symlink()
            and not (getattr(info, "st_file_attributes", 0) & 0x400)
            and (host == HOSTS[2] or os.access(executable, os.X_OK)),
            "artifact is not an ordinary native executable")
    return executable, record
