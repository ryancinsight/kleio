"""Retained native evidence bound to ordinary files under a private run root."""
from pathlib import Path
import hashlib
import json
import os


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def snapshot(strict, info, *, windows):
    value = list(strict._snapshot_identity(info))
    if windows:
        value.extend((info.st_file_attributes, info.st_reparse_tag))
    return value


def same_open_file(strict, path, info, opened, *, windows):
    if not strict._ordinary(info, False) or not strict._ordinary(opened, False) or not os.path.samestat(info, opened):
        return False
    expected = snapshot(strict, info, windows=windows)
    actual = snapshot(strict, opened, windows=windows)
    if expected == actual:
        return True
    # CPython 3.11.9 win32_xstat adds 0111 only from the executable
    # pathname suffix; its _Py_fstat_noraise sees the same Win32 file
    # attributes but no name. Accept exactly that directional discrepancy.
    if (windows and path.name.lower().endswith((".exe", ".bat", ".cmd", ".com"))
            and expected[2] & 0o111 == 0o111 and actual[2] & 0o111 == 0):
        expected[2] &= ~0o111
        return expected == actual
    return False


def file_proof(strict, root, path, *, read=False, validate=None):
    # Reuse the immutable provider's ancestor handles and no-follow snapshots.
    root, path = Path(root), Path(path)
    require(root.is_absolute() and path.is_absolute() and path.is_relative_to(root)
            and path.resolve(strict=True) == path, "evidence path alias")
    info = path.lstat()
    require(strict._ordinary(info, False), "evidence is not a regular single-link file")
    windows = os.name == "nt"
    identity = snapshot(strict, info, windows=windows)
    with strict._safe_file(root, path.relative_to(root).as_posix()) as stream:
        opened = os.fstat(stream.fileno())
        require(same_open_file(strict, path, info, opened, windows=windows),
                "evidence identity changed before read")
        opened_identity = snapshot(strict, opened, windows=windows)
        if validate is not None:
            validate(stream)
            stream.seek(0)
        if read:
            require(info.st_size <= 32 * 1024 * 1024, "retained evidence exceeds read budget")
            data = stream.read(info.st_size + 1)
            require(len(data) == info.st_size, "retained evidence size changed")
            digest = hashlib.sha256(data).hexdigest()
        else:
            data = None
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        require(snapshot(strict, os.fstat(stream.fileno()), windows=windows) == opened_identity,
                "evidence changed during read")
    require(snapshot(strict, path.lstat(), windows=windows) == identity,
            "evidence changed after read")
    return {"file_identity": identity, "sha256": digest}, data


class Evidence:
    def __init__(self, strict, root):
        self.strict = strict
        self.root = Path(root)
        self.identities = {}
        self.root_identity = self.directory_identity()
        require(self.root.resolve(strict=True) == self.root, "run directory alias")

    def directory_identity(self):
        info = self.root.lstat()
        require(self.strict._ordinary(info, True), "run directory is not ordinary")
        # Creating evidence changes directory timestamps, not its stable identity.
        return (info.st_dev, info.st_ino, info.st_mode)

    def check_root(self):
        require(self.root.resolve(strict=True) == self.root
                and self.directory_identity() == self.root_identity,
                "run directory identity changed")

    def write(self, path, data):
        self.check_root()
        path = Path(path)
        require(path.is_absolute() and path.is_relative_to(self.root)
                and path not in self.identities and not os.path.lexists(path),
                "retained evidence path already exists or is foreign")
        expected = hashlib.sha256(data).hexdigest()
        parts = path.relative_to(self.root).parts
        require(parts and all(part not in ("", ".", "..") for part in parts)
                and path.parent.resolve(strict=True) == path.parent, "unsafe retained evidence relative path")
        with self.strict._safe_directory(self.root, parts[:-1]) as parent:
            if os.name == "nt":
                with (parent / parts[-1]).open("xb") as stream:
                    stream.write(data)
            else:
                flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
                fd = os.open(parts[-1], flags, 0o600, dir_fd=parent)
                with os.fdopen(fd, "wb") as stream:
                    stream.write(data)
        self.check_root()
        proof, actual = file_proof(self.strict, self.root, path, read=True)
        require(proof["sha256"] == expected and actual == data, "new retained evidence differs")
        require(all(p["file_identity"][:2] != proof["file_identity"][:2]
                    for p in self.identities.values()), "retained evidence filesystem identity reused")
        self.identities[path] = proof
        return proof

    def write_json(self, path, data):
        return self.write(path, (json.dumps(data, sort_keys=True, indent=2) + "\n").encode())

    def obtain(self, path, *, read):
        self.check_root()
        path = Path(path)
        require(path in self.identities, "unknown retained evidence path")
        proof, data = file_proof(self.strict, self.root, path, read=read)
        require(proof == self.identities[path], "retained evidence identity or bytes changed")
        self.check_root()
        return proof, data

    def proof(self, path):
        return self.obtain(path, read=False)[0]

    def read(self, path):
        return self.obtain(path, read=True)[1]

    def read_json(self, path):
        return json.loads(self.read(path))

    def verify_all(self):
        for path in self.identities:
            self.proof(path)
