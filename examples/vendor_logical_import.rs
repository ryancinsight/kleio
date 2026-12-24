use kleio::Connection;
use std::{env, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).map(PathBuf::from).collect();
    let [manifest, projection, destination] = args.as_slice() else {
        return Err("Usage: cargo run --example vendor_logical_import -- MANIFEST.json PROJECTION.tsv ABSENT_DESTINATION".into());
    };
    let receipt = Connection::migrate_vendor_logical_files_v1(manifest, projection, destination)?;
    println!(
        "Verified {} rows from reviewed {} {} namespace={} into table {} at {}",
        receipt.rows,
        receipt.source_engine,
        receipt.source_version,
        receipt.source_namespace,
        receipt.table,
        receipt.profile_directory.display()
    );
    Ok(())
}
