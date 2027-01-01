"""Retained native evidence bound to ordinary files under a private run root."""
from pathlib import Path
import hashlib
import json
import os


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def file_proof(strict, root, path, *, read=False):
    # Reuse the immutable provider's ancestor handles and no-follow snapshots.
    root, path = Path(root), Path(path)
    require(root.is_absolute() and path.is_absolute() and path.is_relative_to(root)
            and path.resolve(strict=True) == path, "evidence path alias")
    info = path.lstat()
    require(strict._ordinary(info, False), "evidence is not a regular single-link file")
    identity = list(strict._snapshot_identity(info))
    with strict._safe_file(root, path.relative_to(root).as_posix()) as stream:
        opened = os.fstat(stream.fileno())
        require(strict._ordinary(opened, False) and os.path.samestat(info, opened)
                and list(strict._snapshot_identity(opened)) == identity,
                "evidence identity changed before read")
        if read:
            require(info.st_size <= 32 * 1024 * 1024, "retained evidence exceeds read budget")
            data = stream.read(info.st_size + 1)
            require(len(data) == info.st_size, "retained evidence size changed")
            digest = hashlib.sha256(data).hexdigest()
        else:
            data = None
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        require(list(strict._snapshot_identity(os.fstat(stream.fileno()))) == identity,
                "evidence changed during read")
    require(list(strict._snapshot_identity(path.lstat())) == identity,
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
