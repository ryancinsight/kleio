# Kleio

Kleio is an experimental embedded relational database in Rust, the
continuation of OxiDB. The Cargo package is `kleio-db` and the Rust import is
`kleio`. Public type names and data formats still carry the old name.

- [Transition plan](docs/kleio-transition.md): scope of the relational engine
  and what Atlas has admitted
- [Compatibility](docs/kleio-compatibility.md): what Kleio owns, and the
  versioned profiles
- [Transactional profile v1](docs/transactional-profile-v1.md): the durable
  profile, `Connection::open_transactional`, and its limits
- [SQL support](docs/sql_support.md)

Outside the transactional profile, the engine is a legacy prototype. Its SQL
coverage, durability and performance are not qualified for production or for
PostgreSQL compatibility.

## Configuration

Oxidb can be configured via an `Oxidb.toml` file placed in the root of your project. If this file is not present, or if specific settings are omitted within the file, Oxidb will use sensible default values.

The primary configurable options currently include:

*   `database_file_path`: Specifies the path to the main database file (e.g., `"my_data.db"`).
*   `index_base_path`: Defines the base directory where index files will be stored (e.g., `"my_indexes/"`).

Additionally, the following options are placeholders for future enhancements and will use their default values:

*   `wal_enabled`: (Default: `true`) Controls the Write-Ahead Log.
*   `cache_size_mb`: (Default: `64`) Approximate maximum size of the in-memory cache in MB.
*   `default_isolation_level`: (Default: `"Serializable"`) Default transaction isolation level.

See [examples/Oxidb.toml](examples/Oxidb.toml) for a sample.

### Instantiating Oxidb

You can create an Oxidb instance in several ways:

*   `Oxidb::new(db_path)`: The simplest method if you only need to specify the database file path. Other settings will use defaults. The `index_base_path` will default to `"oxidb_indexes/"` created in the same directory as the `db_path`'s parent if possible, or in the current working directory.
*   `Oxidb::new_from_config_file(config_file_path)`: Loads configuration from the specified TOML file.
*   `Oxidb::new_with_config(config_struct)`: Allows for programmatic configuration by passing a `Config` struct.

## Development

`rust-toolchain.toml` pins the compiler. CI runs these checks on Linux, macOS
and Windows:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo nextest run --locked --workspace --all-features --profile ci
cargo test --locked --doc -p kleio-db
```

The library compiles for `wasm32-unknown-unknown`, but it cannot open a
database in a browser yet, because every store keeps its log in files.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

The texts in `shakespeare_texts/`, which an example reads, are not under these
licenses. They come from Project Gutenberg, under
[its own terms](https://www.gutenberg.org/policy/license.html).
