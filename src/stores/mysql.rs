use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use mysql::prelude::Queryable;
use mysql::{Pool, PooledConn, TxOpts};

use super::{Document, Store, StoreError, TABLE, check_table};
use crate::Error;

/// A table in MySQL or MariaDB, for any number of machines.
///
/// The table is created if it is missing; a user who may not do that can find it there already.
///
/// ```no_run
/// use mailculvert::MysqlStore;
///
/// # let database_url = "";
/// let store = MysqlStore::new(mysql::Pool::new(database_url)?);
/// # Ok::<(), mysql::Error>(())
/// ```
pub struct MysqlStore {
    pool: Pool,
    table: String,
    is_open: AtomicBool,
}

impl MysqlStore {
    /// Uses the table `mailculvert_state`.
    pub fn new(pool: Pool) -> Self {
        Self { pool, table: TABLE.to_owned(), is_open: AtomicBool::new(false) }
    }

    /// Uses another table. Its name has letters, digits and `_`.
    pub fn with_table(pool: Pool, table: &str) -> Result<Self, Error> {
        let table = check_table(table)?.to_owned();
        Ok(Self { table, ..Self::new(pool) })
    }

    fn connection(&self) -> mysql::Result<PooledConn> {
        let mut connection = self.pool.get_conn()?;
        if self.is_open.load(Ordering::Relaxed) {
            return Ok(connection);
        }
        let table = &self.table;
        if connection.query_drop(format!("SELECT 1 FROM `{table}` LIMIT 0")).is_err() {
            // The usual collations take `a` and `A` for one key.
            connection.query_drop(format!(
                "CREATE TABLE IF NOT EXISTS `{table}` \
                 (id VARCHAR(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin PRIMARY KEY, \
                 version BIGINT NOT NULL, value LONGTEXT CHARACTER SET utf8mb4 NOT NULL)"
            ))?;
        }
        self.is_open.store(true, Ordering::Relaxed);
        Ok(connection)
    }
}

impl Store for MysqlStore {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        let sql = format!("SELECT value, version FROM `{}` WHERE id = ?", self.table);
        let row: Option<(String, i64)> = self.connection()?.exec_first(sql, (key,))?;
        Ok(row.map(|(value, version)| Document { value, version }))
    }

    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        let table = &self.table;
        let mut connection = self.connection()?;
        let mut save = || -> mysql::Result<bool> {
            // Where `autocommit` is off, a statement alone would be lost.
            let mut transaction = connection.start_transaction(TxOpts::default())?;
            if expected_version == 0 {
                let sql = format!("INSERT IGNORE INTO `{table}` (id, version, value) VALUES (?, 1, ?)");
                transaction.exec_drop(sql, (key, value))?;
            } else {
                let sql = format!("UPDATE `{table}` SET version = version + 1, value = ? WHERE id = ? AND version = ?");
                transaction.exec_drop(sql, (value, key, expected_version))?;
            }
            let is_saved = transaction.affected_rows() == 1;
            transaction.commit()?;
            Ok(is_saved)
        };
        match save() {
            // Another transaction won, and this one was rolled back. A cluster can say so at the commit.
            Err(mysql::Error::MySqlError(error)) if error.state == "40001" => Ok(false),
            done => Ok(done?),
        }
    }
}

impl fmt::Debug for MysqlStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MysqlStore").field("table", &self.table).finish_non_exhaustive()
    }
}
