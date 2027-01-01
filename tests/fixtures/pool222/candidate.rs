use super::Connection;
use kleio::core::{
    common::OxidbError,
    connection::{pool::ConnectionPool, ConnectionFactory, CreationRequest, PoolConfig},
};

pub(super) struct RejectFactory;
impl ConnectionFactory for RejectFactory {
    type Connection = Connection;
    fn create_connection(&self, _: CreationRequest<'_>) -> Result<Connection, OxidbError> {
        Err(OxidbError::Other("warm comparison unexpectedly called factory".into()))
    }
}

pub(super) type Pool = ConnectionPool<RejectFactory>;
pub(super) fn make() -> Pool {
    let pool = Pool::new(
        PoolConfig { min_connections: 0, max_connections: 2, ..PoolConfig::default() },
        RejectFactory,
    )
    .unwrap();
    for id in 1..=2 {
        pool.add_connection(Connection::new(id)).unwrap();
    }
    pool
}
