"""Keep metadata preflight outputs separate from a fresh actual build epoch."""
import os
import stat
from pathlib import Path

OUTPUTS = {'CARGO_TARGET_DIR': 'target', 'CARGO_BUILD_BUILD_DIR': 'intermediate'}

def require(ok, message):
    if not ok:
        raise ValueError(message)

def identity(path):
    info = path.lstat()
    return [info.st_dev, info.st_ino]

def paths(role_root, env, source, strict):
    require(role_root.resolve(strict=True) == role_root, 'aliased role root')
    result = {}
    for key, name in OUTPUTS.items():
        path = Path(env[key])
        require(path == role_root / name, 'output differs from exact role path')
        strict.external_directory(source, path)
        result[name] = path
    require(len({tuple(identity(p)) for p in result.values()}) == 2, 'output directory identity alias')
    return result

def before_metadata(role_root, env, source, strict):
    result = paths(role_root, env, source, strict)
    for path in result.values():
        require(not any(path.iterdir()), 'preflight output must be empty before any Cargo input')
    return {name: identity(path) for name, path in result.items()}

def inventory(root, strict):
    # Enumerate all entries (including hidden), with no-follow ancestor handles
    # from the pinned provider. Do not read file contents. Refuse symlinks,
    # junctions, hardlinks, nonregular entries and unbounded nesting/inventory.
    pending = [()]
    found = {}
    while pending:
        parts = pending.pop()
        require(len(parts) <= 8, 'preflight output nesting exceeds bound')
        with strict._safe_directory(root, parts) as directory, os.scandir(directory) as listing:
            for entry in listing:
                relative = parts + (entry.name,)
                key = '/'.join(relative)
                require(len(found) < 256 and len(key) <= 1024, 'unexpected preflight inventory size')
                info = strict._entry_metadata(entry, root.joinpath(*relative), windows=os.name == 'nt')
                is_dir = stat.S_ISDIR(info.st_mode)
                require(strict._ordinary(info, is_dir), 'preflight entry is not regular/no-follow')
                found[key] = {'directory': is_dir, 'identity': list(strict._snapshot_identity(info))}
                if is_dir:
                    pending.append(relative)
    return found

def rotate_after_metadata(role_root, env, source, strict, initial):
    result = paths(role_root, env, source, strict)
    require(set(initial) == set(result), 'preflight output role inventory mismatch')
    old = {}
    for name, path in result.items():
        require(identity(path) == initial[name], 'metadata output directory replaced')
        archive = role_root / ('metadata-' + name)
        require(not os.path.lexists(archive), 'preflight evidence path already exists')
        old[name] = {'archive': str(archive), 'identity': initial[name], 'entries': inventory(path, strict)}
    # These are the role's own isolated directories, proven initially empty.
    # Preserve them wholesale rather than deleting known/unknown Cargo files.
    # The new directories have exactly the same metadata-proven path strings.
    for name, path in result.items():
        archive = Path(old[name]['archive'])
        path.rename(archive)
        strict.external_directory(source, archive)
        require(identity(archive) == old[name]['identity'], 'metadata archive identity changed')
        path.mkdir(exist_ok=False)
        strict.external_directory(source, path)
        require(not any(path.iterdir()), 'fresh build output directory is not empty')
        old[name]['build_identity'] = identity(path)
    verify_epoch(role_root, env, source, strict, old)
    return old

def verify_epoch(role_root, env, source, strict, epoch):
    result = paths(role_root, env, source, strict)
    require(set(epoch) == set(result), 'output epoch inventory mismatch')
    identities = []
    for name, path in result.items():
        record = epoch[name]
        archive = role_root / ('metadata-' + name)
        require(str(archive) == record['archive'], 'preflight archive path drift')
        strict.external_directory(source, archive)
        require(identity(archive) == record['identity'] and inventory(archive, strict) == record['entries'],
                'retired preflight output identity/inventory changed')
        require(identity(path) == record['build_identity'], 'actual build output directory replaced')
        identities.extend((tuple(record['identity']), tuple(record['build_identity'])))
    require(len(set(identities)) == 4, 'metadata/build output aliases')
