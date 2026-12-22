//! Legacy connections must not interpret or modify an established leased SQL profile.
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
        return Err(OxidbError::Storage("Ambiguous legacy directory manifest".into()));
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
            "Legacy SQL cannot open inside a leased transactional profile".into(),
        ));
    }
    Ok(())
}

/// Check lexical ancestors and the actual directory reached through existing
/// path components. Missing descendants cannot hide a containing profile.
/// This is admission for an established profile, not a race-free sandbox
/// against concurrent directory changes or externally created hard links.
pub(super) fn reject_legacy_profile_directory(directory: &Path) -> Result<(), OxidbError> {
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
