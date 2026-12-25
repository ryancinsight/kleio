use super::{data_type_to_value, profile_admission, Connection};
use crate::api::types::{DataSet, Row};
use crate::core::common::OxidbError;
use crate::core::query::executor::{
    decimal_catalog::{validate_observed_catalog, CATALOG_KEY},
    profile_rows::{collect_profile_schemas_flags, decode_profile_row},
};
use crate::core::storage::engine::implementations::file_storage::{
    checkpoint::{CHECKPOINT_FILE, MAX_CHECKPOINT_BYTES},
    ObservedWal, MAX_OBSERVER_WAL_BYTES,
};

use moirai_crypto::{constant_time_eq_32, hmac_sha256, sha256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};

const RECEIPT_LIMIT: usize = 16 * 1024;
const PATH_LIMIT: usize = 4096;
const VISIBLE_LIMIT: usize = 10_000;
const TABLE_LIMIT: usize = 256;
const COLUMN_LIMIT: usize = 64;

fn rejected(reason: &str) -> OxidbError {
    OxidbError::Storage(format!("Committed snapshot: {reason}"))
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ProfileVersion {
    V1,
    V2,
    V3,
    V4,
}

impl ProfileVersion {
    fn manifest(self) -> &'static [u8] {
        match self {
            Self::V1 => b"KLEIO_SQL_TX_V1\n",
            Self::V2 => b"KLEIO_SQL_TX_V2_DECIMAL\n",
            Self::V3 => b"KLEIO_SQL_TX_V3_DECIMAL_INDEX\n",
            Self::V4 => b"KLEIO_SQL_TX_V4_SQL\n",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIdentity {
    created_seconds: u64,
    created_nanos: u32,
    object: Option<[u64; 2]>,
}

impl FileIdentity {
    fn capture(meta: &Metadata) -> Result<Self, OxidbError> {
        let created = meta
            .created()?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| rejected("unsupported file creation time"))?;
        #[cfg(unix)]
        let object = {
            use std::os::unix::fs::MetadataExt;
            Some([meta.dev(), meta.ino()])
        };
        // Stable Windows MetadataExt does not expose volume serial/file ID.
        // The authenticated content digest and creation time still bind the
        // exact prefix, not an identical-byte adversarial replacement.
        #[cfg(not(unix))]
        let object = None;
        Ok(Self {
            created_seconds: created.as_secs(),
            created_nanos: created.subsec_nanos(),
            object,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    format: u8,
    version: ProfileVersion,
    profile: PathBuf,
    identity: FileIdentity,
    bytes: u64,
    latest_commit: u64,
    next_lsn: u64,
    sha256: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedReceipt {
    claim: Claim,
    mac: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointClaim {
    identity: FileIdentity,
    bytes: u64,
    sha256: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimV2 {
    format: u8,
    version: ProfileVersion,
    profile: PathBuf,
    checkpoint: CheckpointClaim,
    identity: FileIdentity,
    bytes: u64,
    latest_commit: u64,
    next_lsn: u64,
    sha256: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedReceiptV2 {
    claim: ClaimV2,
    mac: [u8; 32],
}

fn mac(claim: &Claim, key: &[u8; 32]) -> Result<[u8; 32], OxidbError> {
    // Claim struct field order and the explicit version define the receipt
    // format. The caller supplies a separate trusted IPC session key.
    Ok(hmac_sha256(key, &serde_json::to_vec(claim)?))
}

fn mac_v2(claim: &ClaimV2, key: &[u8; 32]) -> Result<[u8; 32], OxidbError> {
    Ok(hmac_sha256(key, &serde_json::to_vec(claim)?))
}

fn canonical_profile(path: &Path, version: ProfileVersion) -> Result<PathBuf, OxidbError> {
    profile_admission::reject_leased_profile_ancestor(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(rejected("requires an established real profile directory"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(rejected("profile directory reparse point"));
        }
    }
    let path = path.canonicalize()?;
    if path.to_str().is_none_or(|p| p.len() > PATH_LIMIT) {
        return Err(rejected("profile path outside receipt format"));
    }
    if !profile_admission::validate_profile_entries(&path, version.manifest())?
        || !path.join("writer.lock").is_file()
        || !path.join("indexes").is_dir()
    {
        return Err(rejected("incomplete profile directory"));
    }
    Ok(path)
}

struct Prefix {
    identity: FileIdentity,
    bytes: Vec<u8>,
}

fn regular_wal_entry(path: &Path) -> Result<Metadata, OxidbError> {
    let entry = fs::symlink_metadata(path)?;
    if !entry.is_file() || entry.file_type().is_symlink() {
        return Err(rejected("authoritative WAL is not a regular file"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if entry.file_attributes() & 0x400 != 0 {
            return Err(rejected("authoritative WAL reparse point"));
        }
    }
    Ok(entry)
}

fn capture_prefix(
    profile: &Path,
    boundary: Option<u64>,
    sync_writer: impl FnOnce(&File) -> Result<(), OxidbError>,
) -> Result<Prefix, OxidbError> {
    let path = profile.join("rows.db.wal");
    let entry = regular_wal_entry(&path)?;
    // One read-only handle, one bounded immutable capture. Appended bytes
    // beyond the signed boundary are neither read nor replayed.
    let mut file = if boundary.is_none() {
        fs::OpenOptions::new().read(true).write(true).open(&path)?
    } else {
        File::open(&path)?
    };
    let meta = file.metadata()?;
    if !meta.is_file() || FileIdentity::capture(&entry)? != FileIdentity::capture(&meta)? {
        return Err(rejected("WAL changed during admission"));
    }
    let identity = FileIdentity::capture(&meta)?;
    let len = boundary.unwrap_or(meta.len());
    if len > MAX_OBSERVER_WAL_BYTES as u64 || meta.len() < len {
        return Err(rejected("WAL truncated or exceeds 16 MiB receipt bound"));
    }
    let len = usize::try_from(len).map_err(|_| rejected("unsupported prefix length"))?;
    sync_writer(&file)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| rejected("prefix allocation refused"))?;
    bytes.resize(len, 0);
    file.read_exact(&mut bytes)?;
    let after = file.metadata()?;
    if FileIdentity::capture(&after)? != identity
        || after.len() < len as u64
        || (boundary.is_none() && after.len() != len as u64)
        || FileIdentity::capture(&regular_wal_entry(&path)?)? != identity
    {
        return Err(rejected("WAL changed during prefix capture"));
    }
    Ok(Prefix { identity, bytes })
}

/// Immutable typed tables at a cooperative writer-acknowledged WAL boundary.
/// This is not a mutable connection, SQL server or arbitrary latest live view.
/// Tables are in lexical order, row cells in schema order, rows in signed PK order.
pub struct CommittedSnapshot {
    transaction: u64,
    tables: BTreeMap<String, DataSet>,
}

fn capture_checkpoint_file(profile: &Path) -> Result<Option<Prefix>, OxidbError> {
    let path = profile.join(CHECKPOINT_FILE);
    let entry = match fs::symlink_metadata(&path) {
        Ok(entry) => entry,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if !entry.is_file() || entry.file_type().is_symlink() {
        return Err(rejected("checkpoint is not a regular file"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if entry.file_attributes() & 0x400 != 0 {
            return Err(rejected("checkpoint reparse point"));
        }
    }
    let mut file = File::open(&path)?;
    let meta = file.metadata()?;
    let identity = FileIdentity::capture(&meta)?;
    if !meta.is_file() || FileIdentity::capture(&entry)? != identity {
        return Err(rejected("checkpoint changed during admission"));
    }
    if meta.len() > MAX_CHECKPOINT_BYTES as u64 {
        return Err(rejected("checkpoint exceeds byte limit"));
    }
    let len = usize::try_from(meta.len()).map_err(|_| rejected("unsupported checkpoint length"))?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| rejected("checkpoint allocation refused"))?;
    bytes.resize(len, 0);
    file.read_exact(&mut bytes)?;
    let after = file.metadata()?;
    if FileIdentity::capture(&after)? != identity || after.len() != meta.len() {
        return Err(rejected("checkpoint changed during capture"));
    }
    Ok(Some(Prefix { identity, bytes }))
}

impl CommittedSnapshot {
    /// Read the writer-issued authenticated receipt using the trusted shared
    /// session key. A later append is safe; an earlier receipt remains a
    /// historical view even if a subsequent writer operation is uncertain.
    /// No WAL, lease, checkpoint, or index writer is opened or created.
    pub fn open(
        profile: impl AsRef<Path>,
        receipt: &[u8],
        session_key: &[u8; 32],
    ) -> Result<Self, OxidbError> {
        if receipt.len() > RECEIPT_LIMIT {
            return Err(rejected("receipt exceeds format bound"));
        }
        let raw: serde_json::Value = serde_json::from_slice(receipt)?;
        let format = raw
            .get("claim")
            .and_then(|claim| claim.get("format"))
            .and_then(serde_json::Value::as_u64);
        if format == Some(2) {
            let receipt: SignedReceiptV2 = serde_json::from_slice(receipt)?;
            let claim = &receipt.claim;
            if claim.format != 2 || !constant_time_eq_32(&receipt.mac, &mac_v2(claim, session_key)?)
            {
                return Err(rejected("receipt authentication or format mismatch"));
            }
            let profile = canonical_profile(profile.as_ref(), claim.version)?;
            if profile != claim.profile {
                return Err(rejected("receipt belongs to another profile"));
            }
            let checkpoint = capture_checkpoint_file(&profile)?
                .ok_or_else(|| rejected("checkpoint required by receipt is missing"))?;
            if checkpoint.identity != claim.checkpoint.identity
                || checkpoint.bytes.len() as u64 != claim.checkpoint.bytes
                || sha256(&checkpoint.bytes) != claim.checkpoint.sha256
            {
                return Err(rejected("receipt checkpoint identity or digest mismatch"));
            }
            let prefix = capture_prefix(&profile, Some(claim.bytes), |_| Ok(()))?;
            if prefix.identity != claim.identity || sha256(&prefix.bytes) != claim.sha256 {
                return Err(rejected("receipt WAL identity or digest mismatch"));
            }
            let observed = ObservedWal::decode_with_checkpoint(&checkpoint.bytes, &prefix.bytes)?;
            drop(checkpoint);
            drop(prefix);
            if observed.latest_committed() != claim.latest_commit
                || observed.next_lsn() != claim.next_lsn
            {
                return Err(rejected("receipt disagrees with physical commit authority"));
            }
            let tables = typed_tables(&observed, claim.version)?;
            return Ok(Self { transaction: claim.latest_commit, tables });
        }
        let receipt: SignedReceipt = serde_json::from_slice(receipt)?;
        let claim = &receipt.claim;
        if claim.format != 1 || !constant_time_eq_32(&receipt.mac, &mac(claim, session_key)?) {
            return Err(rejected("receipt authentication or format mismatch"));
        }
        let profile = canonical_profile(profile.as_ref(), claim.version)?;
        if profile != claim.profile {
            return Err(rejected("receipt belongs to another profile"));
        }
        let prefix = capture_prefix(&profile, Some(claim.bytes), |_| Ok(()))?;
        if prefix.identity != claim.identity || sha256(&prefix.bytes) != claim.sha256 {
            return Err(rejected("receipt WAL identity or digest mismatch"));
        }
        let observed = ObservedWal::decode(&prefix.bytes)?;
        drop(prefix);
        if observed.latest_committed() != claim.latest_commit
            || observed.next_lsn() != claim.next_lsn
        {
            return Err(rejected("receipt disagrees with physical commit authority"));
        }
        let tables = typed_tables(&observed, claim.version)?;
        Ok(Self { transaction: claim.latest_commit, tables })
    }

    /// Last committed physical transaction acknowledged by this receipt.
    /// A recovered decision does not retroactively acknowledge an earlier call.
    #[must_use]
    pub const fn transaction(&self) -> u64 {
        self.transaction
    }

    /// Borrow the typed committed rows of a table by its exact name.
    #[must_use]
    pub fn table(&self, name: &str) -> Option<&DataSet> {
        self.tables.get(name)
    }

    /// Borrow table names and typed row sets without another row allocation.
    #[must_use]
    pub fn tables(&self) -> &BTreeMap<String, DataSet> {
        &self.tables
    }
}

fn visit_profile_rows<T>(
    observed: &ObservedWal,
    version: ProfileVersion,
    state: &mut T,
    mut schema_visitor: impl FnMut(&mut T, &str, &crate::core::types::Schema),
    mut row_visitor: impl FnMut(
        &mut T,
        &str,
        i64,
        Vec<crate::core::types::DataType>,
    ) -> Result<(), OxidbError>,
) -> Result<(), OxidbError> {
    let rows = observed.visible_rows();
    if rows.clone().count() > VISIBLE_LIMIT
        || rows.clone().filter(|(key, _)| key.starts_with(b"schema:")).count() > TABLE_LIMIT
    {
        return Err(rejected("visible row/schema limit exceeded"));
    }
    let schemas = collect_profile_schemas_flags(
        rows.clone(),
        version != ProfileVersion::V1,
        version == ProfileVersion::V4,
    )?;
    if schemas.values().any(|schema| schema.columns.len() > COLUMN_LIMIT) {
        return Err(rejected("column limit exceeded"));
    }
    if version == ProfileVersion::V3 {
        validate_observed_catalog(rows.clone())?;
    }
    for (name, schema) in &schemas {
        schema_visitor(state, name, schema);
    }
    for (key, bytes) in rows {
        if key.starts_with(b"schema:") || (version == ProfileVersion::V3 && key == CATALOG_KEY) {
            continue;
        }
        let (table, pk, values) = decode_profile_row(key, bytes, &schemas)?;
        row_visitor(state, table, pk, values)?;
    }
    // Every visible key is unique in the recovered cache. Strict canonical
    // table/PK validation proves duplicate logical primary keys impossible.
    Ok(())
}

fn typed_tables(
    observed: &ObservedWal,
    version: ProfileVersion,
) -> Result<BTreeMap<String, DataSet>, OxidbError> {
    struct Scratch {
        columns: Vec<String>,
        rows: Vec<(i64, Row)>,
    }
    // Keep the decoded signed PK adjacent to each row until sorting; no
    // fallback value or conversion of typed Decimal cells participates.
    let mut tables = BTreeMap::<String, Scratch>::new();
    visit_profile_rows(
        observed,
        version,
        &mut tables,
        |tables, name, schema| {
            tables.insert(
                name.to_owned(),
                Scratch {
                    columns: schema.columns.iter().map(|col| col.name.clone()).collect(),
                    rows: Vec::new(),
                },
            );
        },
        |tables, name, pk, values| {
            tables
                .get_mut(name)
                .ok_or_else(|| rejected("unowned table"))?
                .rows
                .push((pk, Row { values: values.into_iter().map(data_type_to_value).collect() }));
            Ok(())
        },
    )?;
    Ok(tables
        .into_iter()
        .map(|(name, mut scratch)| {
            scratch.rows.sort_unstable_by_key(|(pk, _)| *pk);
            (
                name,
                DataSet {
                    columns: scratch.columns,
                    rows: scratch.rows.into_iter().map(|(_, row)| row).collect(),
                },
            )
        })
        .collect())
}

impl Connection {
    /// Issue a cooperative snapshot receipt at a completed call boundary of
    /// this healthy leased writer. Pending rows are excluded. The exact WAL
    /// capture must agree with acknowledged physical decisions and visible
    /// writer rows before the receipt is authenticated. The key is supplied
    /// by the caller and must never be stored with the receipt.
    pub fn committed_snapshot_receipt(
        &self,
        session_key: &[u8; 32],
    ) -> Result<Vec<u8>, OxidbError> {
        if !self.executor.physical_authority || self.executor.poisoned {
            return Err(rejected("requires a healthy leased writer"));
        }
        let version = if self.executor.sql_parity_profile {
            ProfileVersion::V4
        } else if self.executor.decimal_catalog_mode {
            ProfileVersion::V3
        } else if self.executor.decimal_profile {
            ProfileVersion::V2
        } else {
            ProfileVersion::V1
        };
        let store =
            self.executor.store.read().map_err(|_| rejected("writer store guard unavailable"))?;
        let profile = canonical_profile(store.observer_profile_path()?, version)?;
        let checkpoint = capture_checkpoint_file(&profile)?;
        let prefix = capture_prefix(&profile, None, |file| store.sync_receipt_wal(file))?;
        let observed = match &checkpoint {
            Some(ckpt) => ObservedWal::decode_with_checkpoint(&ckpt.bytes, &prefix.bytes)?,
            None => ObservedWal::decode(&prefix.bytes)?,
        };
        store.verify_observed_wal(&observed)?;
        let latest_commit = self.executor.transaction_manager.latest_committed_tx_id();
        if observed.latest_committed() != latest_commit {
            return Err(rejected("WAL decision exceeds acknowledged transaction manager state"));
        }
        // Validate every admitted committed table and v3 descriptor; issuance
        // never signs a profile that the observer cannot safely decode.
        visit_profile_rows(&observed, version, &mut (), |_, _, _| {}, |_, _, _, _| Ok(()))?;
        let receipt = match checkpoint {
            Some(ckpt) => {
                let claim = ClaimV2 {
                    format: 2,
                    version,
                    profile,
                    checkpoint: CheckpointClaim {
                        identity: ckpt.identity,
                        bytes: ckpt.bytes.len() as u64,
                        sha256: sha256(&ckpt.bytes),
                    },
                    identity: prefix.identity,
                    bytes: prefix.bytes.len() as u64,
                    latest_commit,
                    next_lsn: observed.next_lsn(),
                    sha256: sha256(&prefix.bytes),
                };
                let mac = mac_v2(&claim, session_key)?;
                serde_json::to_vec(&SignedReceiptV2 { claim, mac })?
            }
            None => {
                let claim = Claim {
                    format: 1,
                    version,
                    profile,
                    identity: prefix.identity,
                    bytes: prefix.bytes.len() as u64,
                    latest_commit,
                    next_lsn: observed.next_lsn(),
                    sha256: sha256(&prefix.bytes),
                };
                let mac = mac(&claim, session_key)?;
                serde_json::to_vec(&SignedReceipt { claim, mac })?
            }
        };
        if receipt.len() > RECEIPT_LIMIT {
            return Err(rejected("receipt exceeds format bound"));
        }
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [42; 32];

    #[test]
    fn receipt_format_and_mac_match_independent_fixture() {
        // Frozen format-1 claim and SHA-256/HMAC values computed independently
        // with Python hashlib/hmac; this guards compatibility across providers.
        let payload = b"kleio independent receipt fixture";
        let expected_digest = [
            0xd1, 0x3a, 0x1e, 0xe8, 0xc3, 0x69, 0x91, 0x9d, 0xee, 0x76, 0xd9, 0xc3, 0xd8, 0xd6,
            0xec, 0x25, 0xf2, 0xc0, 0x87, 0x2d, 0xfa, 0x07, 0xe1, 0xec, 0xa8, 0xbf, 0x9d, 0xa0,
            0x8d, 0xaa, 0xa7, 0xff,
        ];
        let expected_mac = [
            0xb4, 0xfc, 0x3d, 0xb4, 0x2e, 0xb3, 0x66, 0xe9, 0x7a, 0x48, 0xf9, 0x6c, 0x92, 0xa1,
            0xe3, 0xfe, 0xce, 0xaf, 0xbc, 0x9a, 0x51, 0xac, 0x7a, 0xf9, 0x59, 0xba, 0xfc, 0xa0,
            0x6a, 0x8e, 0x43, 0xef,
        ];
        let mut claim = Claim {
            format: 1,
            version: ProfileVersion::V3,
            profile: PathBuf::from("fixture"),
            identity: FileIdentity {
                created_seconds: 123,
                created_nanos: 456,
                object: Some([7, 11]),
            },
            bytes: payload.len() as u64,
            latest_commit: 19,
            next_lsn: 23,
            sha256: expected_digest,
        };
        assert_eq!(sha256(payload), expected_digest);
        assert_eq!(serde_json::to_vec(&claim).unwrap(), br#"{"format":1,"version":"V3","profile":"fixture","identity":{"created_seconds":123,"created_nanos":456,"object":[7,11]},"bytes":33,"latest_commit":19,"next_lsn":23,"sha256":[209,58,30,232,195,105,145,157,238,118,217,195,216,214,236,37,242,192,135,45,250,7,225,236,168,191,157,160,141,170,167,255]}"#);
        assert_eq!(mac(&claim, &KEY).unwrap(), expected_mac);
        // Windows-style escaped path and absent object identity are also
        // part of the signed representation; this fixture does no filesystem I/O.
        claim.profile = PathBuf::from(r"C:\fixture\quote");
        claim.identity.object = None;
        assert_eq!(serde_json::to_vec(&claim).unwrap(), br#"{"format":1,"version":"V3","profile":"C:\\fixture\\quote","identity":{"created_seconds":123,"created_nanos":456,"object":null},"bytes":33,"latest_commit":19,"next_lsn":23,"sha256":[209,58,30,232,195,105,145,157,238,118,217,195,216,214,236,37,242,192,135,45,250,7,225,236,168,191,157,160,141,170,167,255]}"#);
        assert_eq!(
            mac(&claim, &KEY).unwrap(),
            [
                0x14, 0x02, 0x30, 0x5e, 0x7c, 0xbe, 0xa2, 0x1e, 0x3f, 0x12, 0x5d, 0xf1, 0xf9, 0xcd,
                0x9d, 0xc0, 0x8f, 0x90, 0x96, 0xa9, 0x38, 0xf8, 0x89, 0xc9, 0xd9, 0x0c, 0xcb, 0x30,
                0x06, 0xe7, 0xf3, 0x91
            ]
        );
    }

    fn setup() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile");
        let mut db = Connection::open_indexed_decimal_transactional(path).unwrap();
        db.execute("CREATE TABLE sample (id INTEGER PRIMARY KEY, memo TEXT)").unwrap();
        db.execute("INSERT INTO sample VALUES (1,'seed')").unwrap();
        (dir, db)
    }

    fn memo(snapshot: &CommittedSnapshot) -> &str {
        match &snapshot.table("sample").unwrap().rows[0].values[1] {
            crate::Value::Text(text) => text,
            _ => "",
        }
    }

    #[test]
    fn complete_marker_before_failed_sync_cannot_issue_receipt() {
        let (dir, mut db) = setup();
        let profile = dir.path().join("profile");
        let prior = db.committed_snapshot_receipt(&KEY).unwrap();
        db.begin_transaction().unwrap();
        db.execute("UPDATE sample SET memo='uncertain' WHERE id=1").unwrap();
        let active = db.committed_snapshot_receipt(&KEY).unwrap();
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &active, &KEY).unwrap()), "seed");
        db.executor.store.read().unwrap().fail_next_wal_sync_for_test();
        assert!(db.commit().is_err());
        assert!(db.executor.poisoned);
        assert!(db.committed_snapshot_receipt(&KEY).is_err());
        let wal = profile.join("rows.db.wal");
        let physical = std::fs::read(&wal).unwrap();
        let parsed = ObservedWal::decode(&physical).unwrap();
        let data = typed_tables(&parsed, ProfileVersion::V3).unwrap();
        assert_eq!(data["sample"].rows[0].values[1], crate::Value::Text("uncertain".into()));
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &prior, &KEY).unwrap()), "seed");
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &active, &KEY).unwrap()), "seed");
        assert_eq!(physical, std::fs::read(&wal).unwrap());
        drop(db);
        let reopened = Connection::open_indexed_decimal_transactional(&profile).unwrap();
        let receipt = reopened.committed_snapshot_receipt(&KEY).unwrap();
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &receipt, &KEY).unwrap()), "uncertain");
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &prior, &KEY).unwrap()), "seed");
    }

    #[test]
    fn receipt_authentication_identity_and_strict_bounds_fail_closed() {
        let (dir, db) = setup();
        let profile = dir.path().join("profile");
        let receipt = db.committed_snapshot_receipt(&KEY).unwrap();
        let wal = profile.join("rows.db.wal");
        let bytes = fs::read(&wal).unwrap();
        assert!(CommittedSnapshot::open(&profile, &receipt, &[0; 32]).is_err());
        assert!(CommittedSnapshot::open(&profile, &vec![0; RECEIPT_LIMIT + 1], &KEY).is_err());
        for field in ["bytes", "latest_commit", "next_lsn", "sha256"] {
            let mut json: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
            json["claim"][field] = serde_json::json!(0);
            assert!(CommittedSnapshot::open(&profile, &serde_json::to_vec(&json).unwrap(), &KEY)
                .is_err());
        }
        let other = tempfile::tempdir().unwrap();
        let _otherdb =
            Connection::open_indexed_decimal_transactional(other.path().join("profile")).unwrap();
        assert!(CommittedSnapshot::open(other.path().join("profile"), &receipt, &KEY).is_err());
        // Incorrect, but authenticated, claims must still fail physical validation.
        for change in [0, 1, 2] {
            let mut signed: SignedReceipt = serde_json::from_slice(&receipt).unwrap();
            match change {
                0 => signed.claim.latest_commit += 1,
                1 => signed.claim.next_lsn += 1,
                _ => signed.claim.bytes = MAX_OBSERVER_WAL_BYTES as u64 + 1,
            }
            signed.mac = mac(&signed.claim, &KEY).unwrap();
            assert!(CommittedSnapshot::open(&profile, &serde_json::to_vec(&signed).unwrap(), &KEY)
                .is_err());
        }
        assert_eq!(fs::read(&wal).unwrap(), bytes);
        drop(db);
        fs::write(profile.join("foreign"), b"do not alter").unwrap();
        assert!(CommittedSnapshot::open(&profile, &receipt, &KEY).is_err());
        assert_eq!(fs::read(profile.join("foreign")).unwrap(), b"do not alter");
        fs::remove_file(profile.join("foreign")).unwrap();
        fs::write(&wal, &bytes[..bytes.len() - 1]).unwrap();
        assert!(CommittedSnapshot::open(&profile, &receipt, &KEY).is_err());
        assert_eq!(fs::read(&wal).unwrap(), &bytes[..bytes.len() - 1]);
        fs::write(&wal, &bytes).unwrap();
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &receipt, &KEY).unwrap()), "seed");
        for tail in [
            vec![0xff],
            vec![3, 0, 1],
            vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 16, 0, 1],
        ] {
            let mut corrupt = bytes.clone();
            corrupt.extend(tail);
            fs::write(&wal, &corrupt).unwrap();
            let mut signed: SignedReceipt = serde_json::from_slice(&receipt).unwrap();
            signed.claim.bytes = corrupt.len() as u64;
            signed.claim.sha256 = sha256(&corrupt);
            signed.mac = mac(&signed.claim, &KEY).unwrap();
            assert!(CommittedSnapshot::open(&profile, &serde_json::to_vec(&signed).unwrap(), &KEY)
                .is_err());
            assert_eq!(fs::read(&wal).unwrap(), corrupt);
            // A valid earlier authenticated boundary does not read any suffix.
            assert_eq!(memo(&CommittedSnapshot::open(&profile, &receipt, &KEY).unwrap()), "seed");
        }
    }
    #[test]
    fn strict_observer_caps_and_unacknowledged_external_bytes() {
        use crate::core::common::traits::DataSerializer;
        use crate::core::storage::engine::wal::WalEntry;
        let mut huge = Vec::new();
        <WalEntry as DataSerializer<WalEntry>>::serialize(
            &WalEntry::Put {
                lsn: 0,
                transaction_id: 1,
                key: b"k".to_vec(),
                value: vec![0; 1024 * 1024 + 1],
            },
            &mut huge,
        )
        .unwrap();
        assert!(ObservedWal::decode(&huge).is_err());
        assert!(ObservedWal::decode(&vec![0; MAX_OBSERVER_WAL_BYTES + 1]).is_err());
        let mut records = Vec::new();
        for id in 1..=100_001_u64 {
            <WalEntry as DataSerializer<WalEntry>>::serialize(
                &WalEntry::TransactionRollback { lsn: id - 1, transaction_id: id },
                &mut records,
            )
            .unwrap();
        }
        assert!(ObservedWal::decode(&records).err().unwrap().to_string().contains("record limit"));
        let mut rows = Vec::new();
        for id in 0..=VISIBLE_LIMIT as u64 {
            <WalEntry as DataSerializer<WalEntry>>::serialize(
                &WalEntry::Put {
                    lsn: id,
                    transaction_id: 1,
                    key: id.to_be_bytes().to_vec(),
                    value: Vec::new(),
                },
                &mut rows,
            )
            .unwrap();
        }
        <WalEntry as DataSerializer<WalEntry>>::serialize(
            &WalEntry::TransactionCommit { lsn: VISIBLE_LIMIT as u64 + 1, transaction_id: 1 },
            &mut rows,
        )
        .unwrap();
        let observed = ObservedWal::decode(&rows).unwrap();
        assert!(typed_tables(&observed, ProfileVersion::V3)
            .err()
            .unwrap()
            .to_string()
            .contains("visible row/schema limit"));

        let (dir, db) = setup();
        let profile = dir.path().join("profile");
        let receipt = db.committed_snapshot_receipt(&KEY).unwrap();
        let signed: SignedReceipt = serde_json::from_slice(&receipt).unwrap();
        let wal = profile.join("rows.db.wal");
        let before = fs::read(&wal).unwrap();
        let mut injected = before.clone();
        <WalEntry as DataSerializer<WalEntry>>::serialize(
            &WalEntry::TransactionCommit {
                lsn: signed.claim.next_lsn,
                transaction_id: signed.claim.latest_commit + 1,
            },
            &mut injected,
        )
        .unwrap();
        // This deliberately bypasses the writer on an owned synthetic file.
        // Even a valid monotonic complete external COMMIT cannot be signed.
        fs::write(&wal, &injected).unwrap();
        assert!(db.committed_snapshot_receipt(&KEY).is_err());
        assert_eq!(fs::read(&wal).unwrap(), injected);
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &receipt, &KEY).unwrap()), "seed");
        // Restore only the synthetic fixture to the known prior prefix.
        fs::write(&wal, &before).unwrap();
        drop(db);
        let mut corrupt = before.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        fs::write(&wal, &corrupt).unwrap();
        let mut signed: SignedReceipt = serde_json::from_slice(&receipt).unwrap();
        signed.claim.sha256 = sha256(&corrupt);
        signed.mac = mac(&signed.claim, &KEY).unwrap();
        assert!(
            CommittedSnapshot::open(&profile, &serde_json::to_vec(&signed).unwrap(), &KEY).is_err()
        );
        assert_eq!(fs::read(&wal).unwrap(), corrupt);
    }

    #[test]
    fn healthy_wal_growth_bounds_new_receipts_not_prior_observers_or_writers() {
        use crate::{QueryResult, Value};

        let (dir, mut db) = setup();
        let profile = dir.path().join("profile");
        let wal = profile.join("rows.db.wal");
        let prior = db.committed_snapshot_receipt(&KEY).unwrap();
        let initial = CommittedSnapshot::open(&profile, &prior, &KEY).unwrap();
        assert_eq!(memo(&initial), "seed");

        db.begin_transaction().unwrap();
        db.execute("UPDATE sample SET memo='pending' WHERE id=1").unwrap();
        let pending = db.committed_snapshot_receipt(&KEY).unwrap();
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &pending, &KEY).unwrap()), "seed");
        db.commit().unwrap();
        let later = db.committed_snapshot_receipt(&KEY).unwrap();
        let later_snapshot = CommittedSnapshot::open(&profile, &later, &KEY).unwrap();
        assert_eq!(memo(&later_snapshot), "pending");
        assert!(later_snapshot.transaction() > initial.transaction());

        // Grow only through acknowledged SQL writes to one synthetic row.
        // Each individual value remains far below the observer's record cap.
        let filler = "x".repeat(256 * 1024);
        let mut updates = 0;
        let bound = MAX_OBSERVER_WAL_BYTES as u64;
        while fs::metadata(&wal).unwrap().len() <= bound {
            assert!(updates < 70, "healthy SQL writes did not grow the WAL as expected");
            let value = Value::Text(format!("{updates}:{filler}"));
            db.execute_with_params("UPDATE sample SET memo=? WHERE id=1", &[value]).unwrap();
            updates += 1;
        }
        let large_len = fs::metadata(&wal).unwrap().len();
        assert!(large_len > bound);
        let digest = sha256(&fs::read(&wal).unwrap());
        let refused = db.committed_snapshot_receipt(&KEY).unwrap_err();
        assert!(refused.to_string().contains("exceeds 16 MiB receipt bound"));
        assert_eq!(sha256(&fs::read(&wal).unwrap()), digest);
        assert!(!db.executor.poisoned);
        for (receipt, expected, tx) in [
            (&prior, "seed", initial.transaction()),
            (&pending, "seed", initial.transaction()),
            (&later, "pending", later_snapshot.transaction()),
        ] {
            let old = CommittedSnapshot::open(&profile, receipt, &KEY).unwrap();
            assert_eq!(memo(&old), expected);
            assert_eq!(old.transaction(), tx);
        }
        assert_eq!(sha256(&fs::read(&wal).unwrap()), digest);

        // Refusing a new observation is not refusal of a later write.
        db.execute("UPDATE sample SET memo='latest' WHERE id=1").unwrap();
        let expected = vec![Value::Integer(1), Value::Text("latest".into())];
        let assert_current = |db: &mut Connection| {
            let QueryResult::Data(data) =
                db.query("SELECT id,memo FROM sample WHERE id=1").unwrap()
            else {
                panic!("expected one committed row");
            };
            assert_eq!(data.rows.len(), 1);
            assert_eq!(data.rows[0].values, expected);
        };
        assert_current(&mut db);
        drop(db);
        let mut reopened = Connection::open_indexed_decimal_transactional(&profile).unwrap();
        assert_current(&mut reopened);
        assert!(reopened
            .committed_snapshot_receipt(&KEY)
            .unwrap_err()
            .to_string()
            .contains("exceeds 16 MiB receipt bound"));
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &prior, &KEY).unwrap()), "seed");
        assert!(fs::metadata(&wal).unwrap().len() > large_len);
    }

    #[test]
    fn replacement_and_version_mismatch_and_empty_v3() {
        let (dir, db) = setup();
        let profile = dir.path().join("profile");
        let receipt = db.committed_snapshot_receipt(&KEY).unwrap();
        drop(db);
        let wal = profile.join("rows.db.wal");
        let held = dir.path().join("held");
        let bytes = fs::read(&wal).unwrap();
        fs::rename(&wal, &held).unwrap();
        let mut other = bytes.clone();
        let last = other.len() - 1;
        other[last] ^= 1;
        fs::write(&wal, &other).unwrap();
        assert!(CommittedSnapshot::open(&profile, &receipt, &KEY).is_err());
        assert_eq!(fs::read(&wal).unwrap(), other);
        #[cfg(unix)]
        {
            fs::write(&wal, &bytes).unwrap();
            assert!(CommittedSnapshot::open(&profile, &receipt, &KEY).is_err());
        }
        fs::remove_file(&wal).unwrap();
        fs::rename(&held, &wal).unwrap();
        fs::write(profile.join("manifest"), ProfileVersion::V2.manifest()).unwrap();
        assert!(CommittedSnapshot::open(&profile, &receipt, &KEY).is_err());
        assert_eq!(fs::read(profile.join("manifest")).unwrap(), ProfileVersion::V2.manifest());
        fs::write(profile.join("manifest"), ProfileVersion::V3.manifest()).unwrap();
        assert_eq!(memo(&CommittedSnapshot::open(&profile, &receipt, &KEY).unwrap()), "seed");
        let empty_path = dir.path().join("empty");
        let empty = Connection::open_indexed_decimal_transactional(&empty_path).unwrap();
        let receipt = empty.committed_snapshot_receipt(&KEY).unwrap();
        let snapshot = CommittedSnapshot::open(&empty_path, &receipt, &KEY).unwrap();
        assert_eq!(snapshot.transaction(), 0);
        assert!(snapshot.tables().is_empty());
    }
}
