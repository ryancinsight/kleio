# Experimental transactional profile v1

`Connection::open_transactional(directory)` is an opt-in, append-only physical
WAL profile for synthetic/local qualification. It is not an automatic upgrade
of `Connection::open`, an Atlas admission, a PostgreSQL/MariaDB compatibility
claim, or approval for clinical or production data. Existing legacy database
files remain outside this profile; the explicit reviewed-snapshot migration below creates a separate leased profile.

- A version marker and an exclusive OS file lease identify one writer. Unknown
  directories, foreign files, symbolic links and unsupported versions are
  rejected before admission. Recovery does not write over a legacy snapshot.
- The physical WAL alone supplies durable decisions. All writes in implicit or
  explicit SQL transactions use nonzero transaction IDs. The in-memory
  transaction manager publishes a decision only after the WAL append/sync
  succeeds; uncertainty poisons the connection.
- The full WAL is retained even after clean close and explicit persist. This
  preserves transaction/LSN high watermarks and prevents abandoned transactions
  from publishing on close. Corrupt/truncated or contradictory WAL histories
  are rejected without truncation. No power-loss or disk-full guarantee beyond
  the sync contract is asserted.
- Supported initial SQL subset: simple alphanumeric identifiers, one integer
  primary key, integer/text payloads, typed INSERT (including multi-row batch
  validation), CREATE TABLE, SELECT of all rows or primary-key equality,
  non-primary-key UPDATE by equality, DELETE by primary-key equality, and
  BEGIN/COMMIT/ROLLBACK. Text primary keys, generated keys, unique secondary
  columns, complex predicates, ordering, limits, DROP, VACUUM, and similarity
  search are outside the profile. Preflight rejections do not mutate an active
  transaction. Execution failure aborts the transaction when the physical
  decision can be durably recorded.
- Primary indexes are derived rather than authoritative, rebuilt from canonical
  typed rows on reopen/rollback, with no persisted index output. Read-only
  implicit queries do not append WAL records. No general throughput, bounded
  memory, or storage-space claim: replay and full index reconstruction still
  scale with retained data and history; future work needs bounded checkpoint
  format/retirement, shared Atlas allocation/scheduling infrastructure and
  same-runner benchmarks.

Native qualification uses `tests/sql_durable_subprocess_oracle.rs` with
separate writer/reader processes. Tests compare independently specified row
sets including abrupt process termination, normal close, explicit decisions,
abandonment, index reconstruction, deletion, competing writer exclusion,
unknown files, torn WAL and ordered transaction/LSN recovery. Hosted Linux and
macOS qualification, migration, independent final review, and legacy engine
defects remain separate gates. The default legacy API is not promoted by this
profile.

## Explicit migration from a reviewed legacy snapshot

Use the legacy application only to select and close the intended source. Its
main snapshot does not prove historical transaction correctness. Copy that
reviewed immutable main file into an isolated directory without its physical
or logical WAL, temporary state, or old index files. Do not use this procedure
to recover a live or interrupted legacy database.

`Connection::migrate_reviewed_legacy_snapshot(source, destination_root)`
read-only preflights the standalone snapshot (64 MiB initial limit) and
rejects malformed lengths, duplicate keys/fields, unknown schema metadata,
unsupported types and ambiguous locators. The destination root must not exist.
It imports all supported rows in one transaction in the separate staging
profile, closes and independently reopens it, compares declared schema
constraints/types, typed table scans and exact primary-key query results, then
publishes the verified child directory as `destination_root/profile`. Any
staging failure remains unpublished for inspection. The source file and legacy
indexes are never opened for writing or moved. This assumes exclusive control
of the destination root and a detached, immutable reviewed source; legacy
writers do not honor the new profile's file lease. This is not automatic WAL
recovery, live migration, or a reconstruction of historical transaction intent.

The native migration fixture creates actual legacy SQL output with two
schemas, a non-first integer primary key, a value above 2^53, NULL, signed values
and Unicode text. It verifies preservation and subsequent unique insertion in
a reopened migrated profile. Malformed/foreign inputs must not create a
destination root.
## Legacy explicit transactions

The transitional default API preserves the legacy zero-transaction
autocommit records and snapshot format. Explicit nonzero DML writes and
decisions now share the physical WAL; rollback restores the preceding rows
and derived index entries. Explicit legacy CREATE/DROP and persistent index
writes during an active transaction are rejected rather than producing an
unrecoverable partial change. This is not a general legacy recovery upgrade:
the default API has no enforced exclusive writer lease, and historical
autocommit/secondary-index persistence is not proven to be authoritative.
Use the detached reviewed-snapshot migration for the narrowly qualified
leased profile. Do not read a concurrently written legacy database.