//! SQL connections and imports must not modify an enclosing leased profile.
use crate::core::common::OxidbError;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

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

fn reject_manifest(directory: &Path) -> Result<(), OxidbError> {
    let manifest = directory.join("manifest");
    let metadata = match fs::symlink_metadata(&manifest) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if ambiguous_manifest(&metadata) {
        return Err(OxidbError::Storage("Ambiguous SQL directory manifest".into()));
    }
    // Read only the version namespace, not the contents of arbitrary manifests.
    let mut file = fs::File::open(manifest)?;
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
        if filled < PROFILE_MAGIC.len() && PROFILE_MAGIC.starts_with(&magic[..filled]) {
            match fs::symlink_metadata(directory.join("writer.lock")) {
                Ok(_) => true,
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            }
        } else {
            false
        };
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
    let mut canonical_directory = None;
    for ancestor in absolute.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                if canonical_directory.is_none() {
                    canonical_directory = Some(ancestor.canonicalize()?);
                }
                reject_manifest(ancestor)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(canonical_directory) = canonical_directory {
        for ancestor in canonical_directory.ancestors() {
            reject_manifest(ancestor)?;
        }
    }
    Ok(())
}

/// Legacy connections must exclude the target directory itself as well as
/// all ancestors: no legacy sidecars can share the leased namespace.
pub(super) fn reject_legacy_profile_directory(directory: &Path) -> Result<(), OxidbError> {
    reject_containing_profile_directory(directory)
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
                for ancestor in parent.ancestors() {
                    reject_manifest(ancestor)?;
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
