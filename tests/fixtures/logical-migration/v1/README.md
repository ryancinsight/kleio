# Logical migration corpus v1

Disposable source databases only: PostgreSQL 17 and MariaDB 11.4 (InnoDB, strict SQL mode, UTF-8). Execute common source setup and the engine-specific projection separately in each fresh, empty database. The projection emits stable, ordered TSV, with actual source NULL explicitly tagged; text is encoded as uppercase UTF-8 hex so blank, whitespace, and literal NULL are unambiguous. Run verify.py after exporting one source projection using the engine's no-header, tab-delimited batch mode. No server binaries were available for the first static validation. Do not label the corpus an executed differential check until both engines have produced output.

expected.json is a hand-written oracle, not an exporter output. Decimal strings preserve exact scale; bigint strings preserve all bits across JSON implementations. diagnostics.json is an explicit preflight contract: deterministic stable error codes, reject unsupported objects rather than stripping them, and no destination mutation. The unsupported inventory is synthetic and states object classes; it is not a claim that either source or Kleio has executed the probes. No production data, credentials, executable migration or physical format readers.

Hosted CI targets the rolling PostgreSQL 17 and MariaDB 11.4 lines in disposable containers. It records each image digest and server version, exports the projection, and runs verify.py. A future Kleio import/export path must pass the same independent assertions. Use separate databases for unsupported-object catalog probes.

The importer fixture manifest and projection.expected.tsv are static
reviewed inputs generated from the hand-written expected rows. The hosted
vendor job now also supplies its freshly exported projection.tsv to the
bounded Kleio logical-v1 import example after verify.py. Its manifest uses
the actual fixture server version and the known one-table fixture
inventory; no arbitrary source schema or executable dump is accepted.
