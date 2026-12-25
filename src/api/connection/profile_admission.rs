//! SQL connections and imports must not modify an enclosing leased profile.
use crate::core::common::OxidbError;
use crate::core::storage::engine::implementations::file_storage::checkpoint::{
    CHECKPOINT_FILE, CHECKPOINT_TMP_FILE, WAL_NEXT_FILE,
};
use crate::core::storage::engine::lease::WriterLease;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

const PROFILE_MAGIC: &[u8] = b"KLEIO_SQL_TX_";

fn ambiguous_manifest(metadata: &fs::Metadata) -> bool {
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT also covers links other than ordinary symlinks.
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

// Reuse the path allocation within one traversal. Never cache metadata:
// the post-lock pass must observe markers created after preflight.
fn reject_manifest(directory: &Path, probe: &mut PathBuf) -> Result<(), OxidbError> {
    // A writer marker together with any WAL/checkpoint artifact reserves the
    // leased namespace, even when the manifest and active WAL are missing.
    // Do not probe the other markers on ordinary paths without a writer.
    let mut present = |name: &str| -> std::io::Result<bool> {
        probe.clear();
        probe.push(directory);
        probe.push(name);
        match fs::symlink_metadata(probe.as_path()) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    };
    let writer = present("writer.lock")?;
    if writer
        && (present("rows.db.wal")?
            || present(CHECKPOINT_FILE)?
            || present(CHECKPOINT_TMP_FILE)?
            || present(WAL_NEXT_FILE)?)
    {
        return Err(OxidbError::Storage("Reserved transactional profile markers".into()));
    }
    probe.clear();
    probe.push(directory);
    probe.push("manifest");
    let metadata = match fs::symlink_metadata(probe.as_path()) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if ambiguous_manifest(&metadata) {
        return Err(OxidbError::Storage("Ambiguous SQL directory manifest".into()));
    }
    // Read only the version namespace, not the contents of arbitrary manifests.
    let mut file = fs::File::open(probe.as_path())?;
    let mut magic = [0; PROFILE_MAGIC.len()];
    let mut filled = 0;
    while filled < magic.len() {
        let count = file.read(&mut magic[filled..])?;
        if count == 0 {
            break;
        }
        filled += count;
    }
    // The namespace identifies every known or future profile version. A short
    // prefix plus a writer marker suggests interrupted profile creation.
    let partial_with_writer =
        writer && filled < PROFILE_MAGIC.len() && PROFILE_MAGIC.starts_with(&magic[..filled]);
    if partial_with_writer
        || (filled >= PROFILE_MAGIC.len() - 1 && PROFILE_MAGIC.starts_with(&magic[..filled]))
    {
        return Err(OxidbError::Storage(
            "SQL cannot open inside a leased transactional profile".into(),
        ));
    }
    Ok(())
}

/// Check lexical ancestors and the actual directory reached through existing
/// path components. Missing descendants cannot hide a containing profile.
/// This is admission for an established profile, not a race-free sandbox
/// against concurrent directory changes or externally created hard links.
fn reject_containing_profile_directory(directory: &Path) -> Result<(), OxidbError> {
    let directory = if directory.as_os_str().is_empty() { Path::new(".") } else { directory };
    let absolute = std::path::absolute(directory)?;
    let mut probe = PathBuf::new();
    let mut canonical_directory = None;
    for ancestor in absolute.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                if canonical_directory.is_none() {
                    canonical_directory = Some(ancestor.canonicalize()?);
                }
                reject_manifest(ancestor, &mut probe)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(canonical_directory) = canonical_directory {
        for ancestor in canonical_directory.ancestors() {
            reject_manifest(ancestor, &mut probe)?;
        }
    }
    Ok(())
}

fn reject_canonical_profile_directory(directory: &Path) -> Result<(), OxidbError> {
    let mut probe = PathBuf::new();
    for ancestor in directory.ancestors() {
        reject_manifest(ancestor, &mut probe)?;
    }
    Ok(())
}

/// Legacy connections must exclude the target directory itself as well as
/// all ancestors: no legacy sidecars can share the leased namespace.
pub(super) fn reject_legacy_profile_directory(directory: &Path) -> Result<(), OxidbError> {
    reject_containing_profile_directory(directory)
}

/// Recheck an already canonical legacy directory after its lease is held.
/// The lexical and canonical alias traversal happened before the lock.
/// This pass protects against a marker appearing during admission while
/// avoiding duplicate metadata work on every successful open.
pub(super) fn reject_canonical_legacy_profile_directory(
    directory: &Path,
) -> Result<(), OxidbError> {
    reject_canonical_profile_directory(directory)
}

/// A leased profile or staged import root can open/create only outside
/// another leased profile. The requested directory itself is not rejected
/// here: its own exact version/entry checks are performed by its caller.
/// Check both lexical ancestors and the actual parent reached by aliases,
/// before creating even an otherwise empty child directory.
pub(super) fn reject_leased_profile_ancestor(directory: &Path) -> Result<(), OxidbError> {
    let absolute = std::path::absolute(directory)?;
    if let Some(parent) = absolute.parent() {
        reject_containing_profile_directory(parent)?;
    }
    // An existing last component might itself be an alias. The lexical
    // parent check cannot identify the target's real parent in that case.
    match fs::symlink_metadata(&absolute) {
        Ok(_) => {
            let actual = absolute.canonicalize()?;
            if let Some(parent) = actual.parent() {
                reject_canonical_profile_directory(parent)?;
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Shared writer and observer admission of the exact established profile files.
pub(super) fn validate_profile_entries(
    path: &Path,
    expected_manifest: &[u8],
) -> Result<bool, OxidbError> {
    let existing = path.join("manifest").exists();
    let mut has_wal = false;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        has_wal |= name == "rows.db.wal";
        let allowed = (name == "writer.lock" && kind.is_file())
            || (existing
                && ((name == "manifest"
                    || name == "rows.db.wal"
                    || name == CHECKPOINT_FILE
                    || name == CHECKPOINT_TMP_FILE
                    || name == WAL_NEXT_FILE)
                    && kind.is_file()
                    || name == "indexes" && kind.is_dir()));
        if !allowed || kind.is_symlink() {
            return Err(OxidbError::Storage(
                "Unknown file or symbolic link in transactional profile".into(),
            ));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if entry.metadata()?.file_attributes() & 0x400 != 0 {
                return Err(OxidbError::Storage("Reparse point in transactional profile".into()));
            }
        }
        if name == "indexes" && kind.is_dir() && std::fs::read_dir(entry.path())?.next().is_some() {
            return Err(OxidbError::Storage("Transactional index directory must be empty".into()));
        }
    }
    if existing && !has_wal {
        return Err(OxidbError::Storage(
            "Missing authoritative profile WAL. Restore the original before reopening".into(),
        ));
    }
    if existing {
        let manifest = path.join("manifest");
        let metadata = fs::symlink_metadata(&manifest)?;
        if ambiguous_manifest(&metadata) || metadata.len() != expected_manifest.len() as u64 {
            return Err(OxidbError::Storage("Unknown transactional profile version".into()));
        }
        let mut file = fs::File::open(manifest)?;
        let mut bytes = Vec::new();
        file.by_ref().take(expected_manifest.len() as u64 + 1).read_to_end(&mut bytes)?;
        if bytes != expected_manifest {
            return Err(OxidbError::Storage("Unknown transactional profile version".into()));
        }
    }
    Ok(existing)
}

/// Never unlink this file on release. Another process may have already
/// opened its inode. The OS releases the lock on close or process exit.
pub(super) fn lock_legacy_directory(
    directory: &Path,
    name: &std::ffi::OsStr,
) -> Result<WriterLease, OxidbError> {
    const MARKER: &str = ".kleio-legacy.lock";
    let reserved = Path::new(name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"))
        || name.eq_ignore_ascii_case("oxidb")
        || name.eq_ignore_ascii_case(MARKER)
        || name.eq_ignore_ascii_case("oxidb.wal")
        || name.eq_ignore_ascii_case("oxidb_indexes");
    #[cfg(windows)]
    let reserved = reserved || {
        // Win32 aliases names with trailing spaces or dots to the same entry.
        // Reject the raw caller spelling before it can address a sidecar.
        let normalized = name.to_string_lossy();
        let normalized = normalized.trim_end_matches([' ', '.']);
        Path::new(normalized).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"))
            || normalized.eq_ignore_ascii_case("oxidb")
            || normalized.eq_ignore_ascii_case(MARKER)
            || normalized.eq_ignore_ascii_case("oxidb.wal")
            || normalized.eq_ignore_ascii_case("oxidb_indexes")
    };
    if reserved {
        return Err(OxidbError::Storage("Reserved legacy sidecar filename".into()));
    }
    let path = directory.join(MARKER);
    match fs::symlink_metadata(&path) {
        Ok(meta) if ambiguous_manifest(&meta) || meta.len() != 0 => {
            return Err(OxidbError::Storage("Invalid legacy lock file".into()))
        }
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let file =
        fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    WriterLease::acquire(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_probe_reads_each_directory_and_observes_new_markers() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let child = parent.join("long-child-directory");
        fs::create_dir(&child).unwrap();
        let mut probe = PathBuf::new();
        reject_manifest(&child, &mut probe).unwrap();
        assert_eq!(probe, child.join("manifest"));
        #[cfg(unix)]
        let capacity = probe.capacity();
        reject_manifest(&parent, &mut probe).unwrap();
        assert_eq!(probe, parent.join("manifest"));
        #[cfg(unix)]
        assert_eq!(probe.capacity(), capacity);

        fs::write(parent.join("writer.lock"), []).unwrap();
        fs::write(parent.join("rows.db.wal"), []).unwrap();
        assert!(reject_manifest(&parent, &mut probe).is_err());
        assert_eq!(probe, parent.join("rows.db.wal"));
        reject_manifest(&child, &mut probe).unwrap();
        assert!(reject_canonical_legacy_profile_directory(&child).is_err());

        fs::remove_file(parent.join("rows.db.wal")).unwrap();
        fs::write(parent.join("manifest"), PROFILE_MAGIC).unwrap();
        assert!(reject_manifest(&parent, &mut probe).is_err());
        assert_eq!(probe, parent.join("manifest"));
    }
}
