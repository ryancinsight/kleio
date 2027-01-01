use kleio::{Connection, QueryResult, Value};
use std::path::Path;

// Independent physical-wire oracle: IEEE CRC32 bit recurrence, not the WAL codec.
fn boundary_crc(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0xedb8_8320 };
        }
    }
    !crc
}

pub(super) fn boundary_terminal(op: u8, lsn: u64, tx: u64) -> [u8; 21] {
    let mut bytes = [0; 21];
    bytes[0] = op;
    bytes[1..9].copy_from_slice(&lsn.to_le_bytes());
    bytes[9..17].copy_from_slice(&tx.to_le_bytes());
    let crc = boundary_crc(&bytes[..17]);
    bytes[17..].copy_from_slice(&crc.to_le_bytes());
    bytes
}

pub(super) fn append_boundary(wal: &Path, terminal: &[u8; 21]) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(wal).unwrap();
    file.write_all(terminal).unwrap();
    file.sync_all().unwrap();
}

// The suffix must have exactly one admitted Put and exactly one terminal.
// No extra data record, wrapped LSN, or torn tail is permitted.
pub(super) fn assert_final_boundary(log: &[u8], prefix: &[u8], key: &[u8], commit: bool) {
    let suffix = log.strip_prefix(prefix).expect("previous physical WAL bytes changed");
    assert!(suffix.len() > 17 + 8 + 8 + 4 + 21);
    let put = &suffix[..suffix.len() - 21];
    assert_eq!(put[0], 1);
    assert_eq!(&put[1..9], &(u64::MAX - 2).to_le_bytes());
    assert_eq!(&put[9..17], &81u64.to_le_bytes());
    let length =
        |bytes: &[u8]| usize::try_from(u64::from_be_bytes(bytes.try_into().unwrap())).unwrap();
    let key_len = length(&put[17..25]);
    assert_eq!(key_len, key.len());
    assert_eq!(&put[25..25 + key_len], key);
    let offset = 25 + key_len;
    let value_len = length(&put[offset..offset + 8]);
    assert!(value_len > 0);
    let crc_start = offset + 8 + value_len;
    assert_eq!(put.len(), crc_start + 4);
    assert_eq!(&put[crc_start..], &boundary_crc(&put[..crc_start]).to_le_bytes());
    assert_eq!(
        &suffix[put.len()..],
        &boundary_terminal(if commit { 3 } else { 4 }, u64::MAX - 1, 81)
    );
}

pub(super) fn boundary_expected(mode: &str) -> Vec<Vec<Value>> {
    if mode == "named-index" {
        use kleio::core::common::types::Decimal;
        return vec![
            vec![
                Value::Integer(1),
                Value::Text("seed".into()),
                Value::Decimal(Decimal::parse_literal("123.45").unwrap()),
            ],
            vec![Value::Integer(2), Value::Text("null".into()), Value::Null],
        ];
    }
    let mut rows = vec![vec![Value::Integer(1), Value::Text("seed".into()), Value::Null]];
    if mode == "commit" {
        rows.push(vec![
            Value::Integer(2),
            Value::Text("last".into()),
            Value::Integer(9_007_199_254_740_993),
        ]);
    }
    rows
}

pub(super) fn assert_boundary_rows(data: &kleio::api::types::DataSet, expected: &[Vec<Value>]) {
    assert_eq!(data.columns, ["id", "name", "amount"]);
    assert_eq!(data.rows.len(), expected.len(), "cardinality before sorting");
    let mut actual: Vec<_> = data.rows.iter().map(|row| &row.values).collect();
    actual.sort_unstable_by_key(|row| match row.first() {
        Some(Value::Integer(id)) => *id,
        _ => panic!("not a typed primary key"),
    });
    for (actual, expected) in actual.into_iter().zip(expected) {
        assert_eq!(actual, expected);
        if let Value::Decimal(expected) = expected[2] {
            let Value::Decimal(actual) = actual[2] else { panic!("Decimal type lost") };
            assert_eq!(
                (actual.coefficient(), actual.scale()),
                (expected.coefficient(), expected.scale())
            );
        }
    }
}

pub(super) fn assert_boundary_query(db: &mut Connection, sql: &str, expected: &[Vec<Value>]) {
    let QueryResult::Data(data) = db.query(sql).unwrap() else { panic!("expected tabular result") };
    assert_boundary_rows(&data, expected);
}
