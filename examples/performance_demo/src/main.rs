//! Performance Monitoring Demonstration for Kleio
//!
//! Measures supported SQL operations on disposable synthetic data. Unsupported
//! SQL is reported separately; client-side reference calculations are not SQL
//! benchmarks.

use kleio::core::performance::PerformanceContext;
use kleio::{Connection, OxidbError, Row, Value};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("🚀 Kleio Performance Monitoring Demonstration");
    println!("============================================");

    // Open an isolated ephemeral file-backed database.
    let mut conn = Connection::open_in_memory()?;

    // Create a sample table
    println!("\n📊 Setting up sample data...");
    conn.execute(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT, age INTEGER)",
    )?;
    conn.execute(
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, product TEXT, amount FLOAT)",
    )?;

    // Insert sample data to simulate various workloads
    println!("📝 Inserting sample data...");

    // Simulate a batch insert workload
    conn.begin_transaction()?;
    for i in 1..=100 {
        let params = [
            Value::Integer(i),
            Value::Text(format!("User{}", i)),
            Value::Text(format!("user{}@example.com", i)),
            Value::Integer(20 + (i % 50)),
        ];
        conn.execute_with_params(
            "INSERT INTO users (id, name, email, age) VALUES (?, ?, ?, ?)",
            &params,
        )?;
    }
    conn.commit()?;

    // Simulate various query patterns
    println!("🔍 Executing various query patterns...");

    // Simple SELECT queries
    for _ in 0..10 {
        conn.execute("SELECT * FROM users WHERE age > 30")?;
    }

    // Populate a second table for independent read workloads (not a JOIN).
    for i in 1..=50 {
        let params = [
            Value::Integer(i),
            Value::Integer((i % 100) + 1),
            Value::Text(format!("Product{}", i % 10)),
            Value::Float(19.99 + (i as f64 * 0.5)),
        ];
        conn.execute_with_params(
            "INSERT INTO orders (id, user_id, product, amount) VALUES (?, ?, ?, ?)",
            &params,
        )?;
    }

    // Simulate some UPDATE operations
    for i in 1..=10 {
        let params = [Value::Integer(i + 30), Value::Integer(i)];
        conn.execute_with_params("UPDATE users SET age = ? WHERE id = ?", &params)?;
    }

    // Simulate some DELETE operations
    conn.execute("DELETE FROM users WHERE age > 65")?;

    // Independent expected state derived from fixture generation and mutations.
    let expected = (1_i64..=100)
        .map(|id| (id, if id <= 10 { id + 30 } else { 20 + id % 50 }))
        .filter(|(_, age)| *age <= 65)
        .collect::<Vec<_>>();
    assert_eq!(expected.len(), 92);

    let metrics = PerformanceContext::new();
    println!("\nSupported SQL read timings (explicitly measured):");
    let rows = measure(&mut conn, &metrics, "SELECT id, age FROM users")?;
    let actual = integer_pairs(rows)?;
    assert_eq!(actual, expected);

    let rows = measure(&mut conn, &metrics, "SELECT id, age FROM users WHERE age >= 25")?;
    let lower_bound = integer_pairs(rows)?;
    let expected_lower = expected.iter().copied().filter(|(_, age)| *age >= 25).collect::<Vec<_>>();
    assert_eq!(lower_bound, expected_lower);

    let rows = measure(&mut conn, &metrics, "SELECT name, email FROM users")?;
    let mut names = rows
        .into_iter()
        .map(|row| match row.values.as_slice() {
            [Value::Text(name), Value::Text(email)] => Ok((name.clone(), email.clone())),
            _ => Err("Unexpected name/email row"),
        })
        .collect::<Result<Vec<_>, _>>()?;
    names.sort_unstable();
    let mut expected_names = expected
        .iter()
        .map(|(id, _)| (format!("User{id}"), format!("user{id}@example.com")))
        .collect::<Vec<_>>();
    expected_names.sort_unstable();
    assert_eq!(names, expected_names);

    let rows = measure(&mut conn, &metrics, "SELECT id, amount FROM orders WHERE amount > 50.0")?;
    assert!(rows.is_empty());
    let rows = measure(&mut conn, &metrics, "SELECT id, amount FROM orders WHERE amount > 30.0")?;
    validate_positive_orders(rows)?;

    // Demonstrate the intended calculations without calling them SQL execution.
    let range_count = lower_bound.iter().filter(|(_, age)| *age <= 35).count();
    let expected_range = expected.iter().filter(|(_, age)| (25..=35).contains(age)).count();
    assert_eq!(range_count, expected_range);
    let average = actual.iter().map(|(_, age)| age).sum::<i64>() as f64 / actual.len() as f64;
    println!("Client-side reference: count={}, age range 25–35={}, average={average:.3}, names sorted={}", actual.len(), range_count, names.len());

    println!("\nSQL features not implemented end to end:");
    for sql in [
        "SELECT COUNT(*) FROM users",
        "SELECT * FROM users WHERE age BETWEEN 25 AND 35",
        "SELECT name, email FROM users ORDER BY name",
        "SELECT AVG(age) FROM users",
    ] {
        match conn.query(sql) {
            Err(error @ (OxidbError::NotImplemented { .. } | OxidbError::SqlParsing(_))) => {
                println!("  Unsupported: {sql}: {error}")
            }
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(format!("Unsupported SQL unexpectedly succeeded: {sql}").into()),
        }
    }

    // Use the shared measured query analysis, not its default unmeasured
    // transaction/storage/throughput fields or overall recommendations.
    let measured = metrics.generate_report()?.query_analysis;
    assert_eq!(measured.total_queries, 5);
    assert!(measured.fastest_query_time <= measured.average_execution_time);
    assert!(measured.average_execution_time <= measured.slowest_query_time);
    println!(
        "\nExplicit read timing summary (synthetic rows, not automatic connection profiling):"
    );
    println!("  Measured queries: {}", measured.total_queries);
    println!("  Minimum: {:?}", measured.fastest_query_time);
    println!("  Maximum: {:?}", measured.slowest_query_time);
    println!("  Average: {:?}", measured.average_execution_time);
    println!("Storage, transactions and throughput are not measured by this example.");
    Ok(())
}

fn measure(
    conn: &mut Connection,
    metrics: &PerformanceContext,
    sql: &str,
) -> Result<Vec<Row>, Box<dyn std::error::Error>> {
    let start = std::time::Instant::now();
    let rows = conn.query_all(sql)?;
    let elapsed = start.elapsed();
    metrics.record_query(sql, elapsed, rows.len() as u64)?;
    println!("  {sql}: {} rows in {elapsed:?}", rows.len());
    Ok(rows)
}

fn validate_positive_orders(rows: Vec<Row>) -> Result<(), Box<dyn std::error::Error>> {
    let mut orders = rows
        .into_iter()
        .map(|row| match row.values.as_slice() {
            [Value::Integer(id), Value::Float(amount)] if amount.is_finite() => Ok((*id, *amount)),
            _ => Err("Unexpected order row"),
        })
        .collect::<Result<Vec<_>, _>>()?;
    orders.sort_unstable_by_key(|(id, _)| *id);
    let expected_ids = (21..=50).collect::<Vec<_>>();
    if orders.iter().map(|(id, _)| *id).ne(expected_ids) {
        return Err("Unexpected order IDs in positive amount query".into());
    }
    for (id, actual) in orders {
        let expected = 19.99 + id as f64 * 0.5;
        // Permit only a few binary64 rounding units for JSON numeric round trips,
        // far below one cent in this fixture.
        let tolerance = 8.0 * f64::EPSILON * expected.abs();
        if (actual - expected).abs() > tolerance {
            return Err(format!("Order {id}: expected {expected}, got {actual}").into());
        }
    }
    Ok(())
}

fn integer_pairs(rows: Vec<Row>) -> Result<Vec<(i64, i64)>, Box<dyn std::error::Error>> {
    let mut result = rows
        .into_iter()
        .map(|row| match row.values.as_slice() {
            [Value::Integer(id), Value::Integer(age)] => Ok((*id, *age)),
            _ => Err("Unexpected id/age row"),
        })
        .collect::<Result<Vec<_>, _>>()?;
    result.sort_unstable();
    Ok(result)
}

#[cfg(test)]
mod tests {
    #[test]
    fn order_oracle_rejects_wrong_amount_with_correct_id_and_threshold() {
        use super::{validate_positive_orders, Row, Value};
        let rows = (21_i64..=50)
            .map(|id| Row {
                values: vec![Value::Integer(id), Value::Float(19.99 + id as f64 * 0.5)],
            })
            .collect::<Vec<_>>();
        assert!(validate_positive_orders(rows.clone()).is_ok());
        let mut wrong = rows;
        // Still above 30 and ID unchanged; the old oracle accepted this mutation.
        wrong[0].values[1] = Value::Float(42.0);
        assert!(validate_positive_orders(wrong).is_err());
    }

    #[test]
    fn synthetic_demo_checks_supported_workloads_and_rejects_unimplemented_sql() {
        super::main().unwrap();
    }
}
