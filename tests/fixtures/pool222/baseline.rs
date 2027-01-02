// Historical API adapter, overlaid only in the exact baseline checkout.
// No factory benchmark is claimed for the predecessor, which could not create.
use super::Connection;
use kleio::core::connection::pool::{ConnectionPool, PoolConfig};

pub(super) type Pool = ConnectionPool<Connection>;
pub(super) fn make() -> Pool {
    let pool =
        Pool::new(PoolConfig { min_connections: 0, max_connections: 2, ..PoolConfig::default() });
    for id in 1..=2 {
        pool.add_connection(Connection::new(id)).unwrap();
    }
    pool
}
