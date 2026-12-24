# Bounded exact SQL DECIMAL groundwork (#70)

This increment qualifies a **value and transport preflight**, not SQL
DECIMAL support or a database importer. Existing Kleio Value, DataType,
ColumnType, SQL parser behavior and on-disk catalog formats are unchanged.
The current leased transaction profile still rejects DECIMAL schema and row
admission. No destination database is opened by this increment.

## Numeric contract

- A DecimalType descriptor records checked precision 1..=38 and scale
  0..=precision. A Decimal value stores a signed i128 coefficient with an
  explicit nonnegative scale, representing coefficient × 10^-scale. Every
  38-digit coefficient fits; no binary float is involved.
- The source transport grammar is bounded ASCII fixed-point decimal with
  optional sign, integer digits and optional point followed by digits; no
  exponents, whitespace, special values or more than 41 input bytes.
  parse_exact requires exactly the declared scale. parse_rescaled_exact is
  an explicit choice: zero-pad or discard only trailing zeroes, reject
  nonzero discarded digits and precision overflow. Negative zero is
  normalized numerically, with the declared scale retained.
- Numeric equality, ordering and hashing are consistent across scales.
  Comparison divides the higher-scale coefficient and checks its remainder;
  multiplying both values into a common potentially overflowing scale is
  not required. Display retains the stored scale and exact trailing zeroes.
- The JSON descriptor carries precision/scale; the value wire carries a
  canonical signed coefficient **string** and its scale. Numeric JSON
  coefficients, duplicate/unknown fields, noncanonical coefficient strings,
  invalid scales and overflowing coefficients are rejected. A reader validates
  the value against the declared descriptor before admission. This is a new
  wire shape, not a replacement for old Value/DataType/ColumnType tags.
  A future streamed importer must bound the outer JSON frame before decoding;
  serde's JSON string buffering is not made bounded by the numeric parser.
- preflight_exact_into validates up to 1024 nullable decimal transport cells
  before updating the caller's typed scratch. It performs two pure passes
  over immutable input rather than allocating a temporary batch, and rejects
  malformed/overflow/scale/length errors with scratch unchanged. Nullability
  is a separate schema constraint; this helper is deliberately nullable,
  and does not itself establish source-column nullability or database
  mutation atomicity.

No vendor-specific rounding, arithmetic, special NUMERIC values, exponent
syntax, unbounded precision, cross integer/float conversion or full vendor
range is asserted.

## Independent verification

The hand-written logical-migration fixture under tests/fixtures/logical-
migration/v1/expected.json is the #68 source-side oracle. The Decimal test
preserves all five DECIMAL(20,4) transport cells and verifies that
9999999999999999.9998 and 9999999999999999.9999 remain adjacent exact
coefficients separated by one unit at scale four, with signed values and
zero preserved. An independent bounded common-denominator integer oracle
checks 86,436 signed/cross-scale comparisons. The stdlib Python Decimal
generator in tests/fixtures/decimal-v1 additionally supplies 152 independent
extreme signed, cross-scale, equal and adjacent order pairs at 100 digits
of working precision. Regenerate with its --check option to verify the
deterministic artifact.

Native Rust allocator instrumentation on Aurora Windows x64, debug build,
observed no heap allocations or allocated bytes across 10,000 iterations
of exact parse, compare, and explicit rescale plus one 1024-cell preflight.
On that target DecimalType occupies 2 bytes and Decimal/Option<Decimal>
32 bytes each; the checked nonzero scaled-metadata niche avoids the 48-byte nullable representation measured in an earlier draft of this new type (not a previous legacy type). Scratch is caller-owned; JSON strings
and serialized output may allocate. These are operation allocation and
layout observations, not peak-memory, throughput or portable ABI claims.

Ownership audit: the fetched Eunomia default source ref 4485fb9
(Cargo workspace 0.13.0) has no matching fixed-decimal primitive in the
numeric datatype search. Aequitas ref 732d61a (0.12.0) decimal unit scales
are binary64 conversions for physical dimensions. Leto search exposed only
decimal benchmark bookkeeping. The Atlas compatibility roadmap assigns
SQL decimal/collation/null/index semantics locally. This slice uses Rust
checked integer operations and existing serde only; no new numerical
dependency or duplicate general-purpose decimal arithmetic is introduced.

## Integration gates remaining

1. Add a versioned declared DECIMAL descriptor to the catalog and append an
   exact decimal value variant to legacy-facing adapters without changing
   existing serialized tags or FLOAT behavior. Audit all exhaustive matches
   and any compact/zero-copy value layouts.
2. Preserve numeric lexemes through schema-directed binding/translation;
   the current AST retains number strings but generic translation may use
   binary floats. Never re-interpret existing generic FLOAT literals without
   a declared decimal target. Establish decimal parameter and literal
   admission/coercion rules explicitly.
3. Implement typed query/filter/order/index equality and ordering; use
   canonical declared-scale encodings compatible with numeric normalization.
   Qualify independently against adjacent high-end, sign, zero and NULL
   regressions. Mixed numeric types and SQL arithmetic require explicit
   policy and tests rather than accidental coercion.
4. Extend #64 durable admission, canonical row codecs, rollback, checkpoint
   and index reconstruction to this type. Verify committed close/reopen
   and abrupt exit with real SQL query results, not textual echoes.
5. Extend #68 logical importer to validate the entire source descriptor and
   unsupported-object inventory before opening a staging destination. Use
   bounded typed batches, nullable/nonnullable constraints and exact reopened
   rows, then publish only after schema and row verification. The current
   reviewed-legacy snapshot migration does not support DECIMAL. Reject it
   before creating a destination until these gates pass.

The remaining catalog, query, durability and importer work is required
for #70 acceptance; this value/preflight increment alone does not close it.
## Explicit leased v2 typed payload slice

The separate open_decimal_transactional API uses manifest
"KLEIO_SQL_TX_V2_DECIMAL"; it does not upgrade or reinterpret v1. Opening a
v1 directory with v2, a v2 directory with v1, or using legacy Connection::open
on the reserved leased rows.db path fails before row/WAL mutation.
The low-level raw storage API remains separate and is not an SQL admission path.

In v2 only, DECIMAL(p,s) or NUMERIC(p,s) may declare a non-primary, nonunique
payload column with the checked bounded descriptor. The primary key remains
a non-null INTEGER. V2 retains numeric lexemes and resolves DECIMAL column
schema before ordinary translation. Explicit signed fixed-point literals
allow exact zero-padding or removal of only insignificant zeroes; typed
Decimal bound parameters require the declared scale and precision, with
explicit exact rescaling available to the caller. Bound floats/text/integers
do not become Decimal implicitly. Old parser modes and old SQL profiles
continue rejecting DECIMAL DDL/admission.

The appended Decimal adapter preserves the old JSON tags and old binary
tags 0..6. New binary tag 7 uses a signed i128 little-endian coefficient
and one checked scale byte; the row JSON stores the exact coefficient
string plus scale and the catalog descriptor stores precision/scale.
Query retrieval exposes Value::Decimal, and ValueView provides an exact
scalar accessor; inferred type metadata uses the bounded maximum precision,
not a substitute for the declared catalog precision.

The native v2 tests cover actual SQL inserts/updates, the five #68 synthetic
vendor rows as typed bound SQL, exact high-end adjacent coefficients after
clean reopen, independent process-exit commit/rollback/abandon recovery,
index lookup on the existing integer key, transactional DDL rollback and
nullable Decimal payloads. V2 simple WHERE predicates on one Decimal
payload column support =, !=, <, <=, >, >= and IS [NOT] NULL for SELECT,
UPDATE and DELETE. Numeric literal thresholds retain their exact scale;
typed Decimal parameters also need not fit the column write descriptor.
For example, 9999999999999999.99985 is strictly between adjacent scale-4
values. Comparisons are exact, never routed through binary float. WHERE
keeps only TRUE; ordinary comparisons involving NULL are UNKNOWN and
exclude the row. IS NULL and IS NOT NULL require literal NULL syntax.
Other primary-key predicates retain the existing admission contract.
Compound and mixed-type comparisons, column-to-column comparisons,
decimal PK/UNIQUE/index, rounded numeric coercion, and arbitrary
vendor import remain rejected or unimplemented. Predicate filtering uses
the shared existing row scan and filter; no decimal index is introduced.

### Bounded projected ordering

V2 supports ORDER BY on one projected Decimal column, optionally followed
by a projected integer primary key as a tie-breaker. ASC is default;
nullable values are last in ASC and first in DESC, following the
[PostgreSQL 19 ordering defaults](https://www.postgresql.org/docs/19/queries-order.html).
Each of the two directions is independent. Equal keys retain input order
with no explicit tie-breaker, but the input scan's order is unspecified and
is not guaranteed across reopen. Add the primary key to obtain a uniquely
determined order. Existing result column names, order, and typed values
are preserved; no hidden sort columns are read or copied into the result.

Sorting materializes at most 100,000 result rows and uses Rust's stable
slice sort with exact Decimal ordering and bounded auxiliary storage.
This does not bound the existing underlying storage scan or the byte size
of text payloads, and it does not implement an external sort. Unsupported
nonprojected keys, additional expressions, explicit NULLS placement,
LIMIT, compound query clauses and decimal indexes remain fail-closed.
This does not close #70: versioned source import, decimal index semantics
and hosted qualification are still required.
### Fixed-scale index-key provider qualification

The lower-level DecimalIndexKeyCodec encodes a validated declared-scale
coefficient into sixteen sign-flipped big-endian bytes, whose lexicographic
ordering matches signed coefficient order. Exact decode rejects foreign
lengths/precision; NULL produces no ordinary comparison key. All six
ordinary comparison operators translate to zero, one or two disjoint
inclusive ranges. Negative off-grid thresholds use mathematical floor,
not truncation toward zero; thresholds outside the declared coefficient
domain are resolved before scaling can overflow. No index is created by
the codec and no row/metadata format is changed.

The synthetic tests drive the existing Blink tree provider across splits,
duplicate nonunique keys, equality/range lookup and persisted reopen. This
is not a SQL secondary-index implementation: no catalog ownership,
authoritative rebuild/rollback integration, unique constraint or raw
foreign index admission is added. The SQL profile still rejects Decimal
index and uniqueness DDL; an empty ordinary comparison cannot select NULL
through this codec. SQL index eligibility requires compatible authoritative
locator and transaction lifecycle changes.

### Ephemeral committed secondary snapshot

The experimental callback-scoped snapshot reads one idle, healthy leased
v2 connection's committed canonical rows. It preflights at most 100,000
visible entries and 64 MiB of borrowed key/value bytes before schema
decoding or snapshot materialization; the existing storage cache and WAL
are not included in those bounds. It admits at most 1,024 owning rows,
including NULLs, to keep the experimental immutable snapshot
bounded and allow near-cap native qualification. Scratch keys reserve
incrementally up to that limit. Only nonnull values create lookup keys.

The callback uses the already validated sorted Decimal-key/PK scratch as
its immutable index: each nonnull row needs one 16-byte key and one i64
locator. Standard slice binary partition points resolve inclusive ranges
and a single exact reservation gathers results. No hidden posting-list
copy, generic tree implementation, temporary file or per-page fsync is
needed. The separate persistent-provider qualification remains valid for
Blink, but building a file-backed tree only for this bounded callback is
unnecessary. The callback cannot retain the snapshot or mutate the
borrowed connection. A future callback rebuilds rather than reusing
stale state.
Optional uniqueness validation rejects duplicate nonnull keys before any
snapshot is exposed, while multiple NULLs do not conflict.
This validates one snapshot only; it does not establish a SQL constraint
on future writes. Ordinary NULL predicates return no lookup keys. Lookups
return ordered integer PKs using the checked fixed-scale key range; canonical locator
admission rejects malformed or duplicate locators. This v2 callback
does not install a SQL index; the separate v3 catalog below adds
authoritative ownership, bounded DDL and committed secondary-index
access for eligible SELECT and implicit UPDATE/DELETE predicates.

### Reviewed vendor logical projection import v1

The experimental one-table importer accepts separate reviewed JSON
manifest and typed TSV bytes (or bounded, regular source files). The
manifest carries format version 1, supplied PostgreSQL/MariaDB engine and
version, source namespace, a complete caller-reviewed object inventory,
exact target/table and column names, column declarations and expected
row count. This is a reviewed logical projection, not a SQL dump
interpreter, physical reader, general schema converter or a server
connection. Source provenance is reported as supplied, not independently
verified by the importer itself. The current source oracle CI builds
fresh disposable PostgreSQL 17 and MariaDB 11.4 fixtures, verifies
exported projection rows against the independent oracle and invokes the
same native import example; actual execution requires a hosted receipt.

Only a single table with the existing leased identifier and nonnullable
INTEGER primary-key contract is admitted. Types are signed int64, exact
DECIMAL(p,s) with declared scale retained, and UTF8 text. The fixture's
VARCHAR(64) is represented by its reviewed logical UTF8 projection; its
source length/collation/dialect constraints are not migrated. The
manifest must declare exactly the one table; unsupported object kinds
such as trigger or event are rejected, and an omitted object in a false
inventory cannot be detected without an upstream catalog audit.

Numeric fields are canonical decimal text (no leading zeros, signs
without values, exponents, floating conversion or rounding), text is
T-prefixed uppercase UTF8 hex, actual NULL is N, empty text is T, and
literal "NULL" is T4E554C4C. Newline-delimited TSV rows have exactly
declared arity and PKs are unique. The strict manifest and complete
projection preflight allow at most 64 KiB manifest, 16 MiB projection,
10,000 rows, 32 columns and 64 KiB decoded text per cell. These are input
bounds, not a claim about total peak memory; expected rows and typed
reopen verification also allocate.

A new absent, exclusively owned destination root is created only after
full read-only validation. The shared staged import writes one SQL
transaction under explicit Decimal v2 authority, commits, closes and
reopens, then compares every typed cell (Decimal coefficient AND scale),
schema and primary-key result before renaming staging to profile. An
ordinary write error rolls back; a failed/uncertain write, commit,
verification or rename does not publish and may retain staging evidence.
An abrupt uncommitted write reopens without its partial schema or rows.
Caller retains ownership of the absent destination and its children;
concurrent external modifications are unsupported. Input bytes/files are
never altered. No existing destination is overwritten.

Example: cargo run --locked --example vendor_logical_import -- MANIFEST.json PROJECTION.tsv ABSENT_DESTINATION

The static projection.expected.tsv is independently derived from the
hand-written #68 oracle, not an observed server export. The hosted source
fixture supplies real vendor-generated TSV separately; neither path
claims complete PostgreSQL/MariaDB schema or SQL compatibility.

### Explicit v3 named Decimal catalog

`Connection::open_indexed_decimal_transactional` selects
`KLEIO_SQL_TX_V3_DECIMAL_INDEX`, not a transparent v2 upgrade.
Existing v1 and v2 profile bytes and admission checks remain unchanged.
V3 uses the same single-writer lease, physical WAL and typed canonical
rows; its sole optional descriptor is a strict version-one JSON record
under the reserved `catalog:decimal-index:v1` key in that same WAL.
The catalog names the index, owner table and one existing Decimal column,
declared precision/scale and nonnull uniqueness flag. Identifiers are
exact alphanumeric names (at most 128 characters); descriptor cap 1 KiB.
Unknown/malformed or schema-mismatched records fail closed, as do
unexpected files. Fresh v3 creates even an empty WAL; losing that WAL cannot be treated
as an empty database. Existing incomplete v3 directories require explicit
reviewed recovery rather than silently recreating administrative or WAL paths.

`create_named_decimal_index(name, table, column, unique)` and
`drop_named_decimal_index(name)` and SQL
`CREATE [UNIQUE] INDEX name ON table(column)` /
`DROP INDEX name` share one executor lifecycle. They are idle-only
operations and reject an active explicit transaction without changing the
WAL or aborting that transaction. The SQL grammar preserves INDEX and
UNIQUE as contextual identifiers outside its index DDL clause. Exactly
one bare owner column and one index name are supported; compound keys,
expressions, WHERE, INCLUDE, USING, order modifiers, conditional DDL,
concurrent DDL, trailing statements and parameterized identifiers reject
before mutation. Bound execution with zero arguments is supported.
Both creation and removal write one ordinary physical transaction, with duplicate/owner
admission preflight before creation and derived validation before the
COMMIT marker. V3 does not persist index keys or posting sidecars.
For an installed index each commit builds a tentative exact sorted
owner-key set from transaction-visible borrowed rows. This cost is paid
once per commit (including unrelated writes in the initial implementation),
not per lookup. After a durable decision the executor replaces the
committed cache; on validation failure it aborts the entire transaction,
keeping the previous cache. Thus uniqueness is deferred to COMMIT for
explicit transactions; implicit write transactions reject duplicates
before reporting success. Multiple NULLs are accepted. After rollback
or abandonment the prior committed rows/catalog are authoritative;
recovery derives the cache from them anew. Uncertain marker outcomes
poison the connection and require reopen, not a guessed rollback.

`with_named_decimal_index(name, callback)` borrows the committed cache
only when idle and healthy. It supplies numeric comparison ranges,
exact sorted PKs for IS NULL and IS NOT NULL, and SQL UNKNOWN for
ordinary comparisons with NULL. A callback cannot retain a borrowed
index across a transaction. The same key codec and bounded compact RAM
implementation are shared with v2's callback snapshot. Limits are
1,024 owner rows including NULL, 100,000 visible row/schema entries and
64 MiB borrowed logical row bytes, plus the bounded descriptor. These
bound the derived build, not the whole WAL replay, primary-index rebuild,
SQL materialization or total peak memory.

The v3 committed-access planner automatically selects the named
index only for a healthy, idle profile and an exact owner table/column
with one admitted Decimal comparison or NULL predicate. Active
transactions, absent/inapplicable indexes and other admitted SELECT
shapes use the previous scan/primary-index planner. Unsupported shapes
still reject before execution. It uses a borrowed point read under one
store guard, verifies each canonical locator and the original shared SQL
predicate, and projects rows using the same helper as the scan operator.
The exact numeric key windows from the shared codec also supply candidate
cardinality without allocating primary keys. The planner uses an index
only when the candidate count is at most 75% of the owning rows
(including NULL), otherwise falling back to the existing scan before
materializing any candidates. This conservative threshold is based on
same-runner 1,024-row synthetic selectivity measurements (crossover around
86%); it is a heuristic, not a guarantee of optimal choice for every workload.
Indexed SQL streams the chosen borrowed locators directly, with no
intermediate PK vector. Projection is validated even for no matches. Optional supported ORDER BY
uses the same stable Decimal/NULL/PK sort; without an explicit tie-breaker
SQL does not guarantee equal-key row order. A memory-only committed epoch
revision, per-leased-instance owner token and exact catalog identity
check reject stale or foreign caches before even zero-hit or broad-scan
decisions. The producing stamp and snapshot are one immutable capsule,
not independently mutable fields. Missing or mismatched selected rows
are errors, not silently discarded rows. The index returns at most 1,024 row locators, not a
bound on total result bytes. An eligible implicit UPDATE or DELETE
prevalidates the complete matching set of canonical, unprojected rows
under that same committed guard before beginning its physical writer.
Only the existing UPDATE key-validation and DELETE before-image paths
apply changes, followed by the same commit-time index rebuild,
uniqueness validation and poison/rollback lifecycle. Explicit active
transactions and broad/inapplicable predicates retain the ordinary
scan/primary path. Mutations use the same conservative selection
threshold, not a guarantee of their optimal cost. Inline UNIQUE, general index catalog,
arbitrary SQL DDL, concurrent writer or arbitrary vendor parity is not claimed.

Leased opens and staged import destination roots reject established
enclosing profiles of all versions before creating any child directory.
The shared admission check inspects lexical ancestors and canonical
existing parents, including a final alias or missing descendants.
Existing exact-version reopening and unrelated parent metadata remain
valid. This is pre-creation admission for caller-owned paths, not a
race-free sandbox against concurrent path mutation, externally supplied
hard links or an adversarial concurrent first initialization.
