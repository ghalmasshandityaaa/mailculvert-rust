use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use rusqlite::{Connection, OptionalExtension, params};

use super::{Document, Store, StoreError, TABLE, check_table};
use crate::Error;

/// A table in SQLite, for all processes of one machine.
///
/// The table is created if it is missing. `rusqlite` waits 5 seconds for another process that is writing, if the
/// connection was not told otherwise.
pub struct SqliteStore {
    connection: Mutex<Connection>,
    table: String,
    is_open: AtomicBool,
}

impl SqliteStore {
    /// Uses the table `mailculvert_state`.
    pub fn new(connection: Connection) -> Self {
        Self { connection: Mutex::new(connection), table: TABLE.to_owned(), is_open: AtomicBool::new(false) }
    }

    /// Uses another table. Its name has letters, digits and `_`.
    pub fn with_table(connection: Connection, table: &str) -> Result<Self, Error> {
        let table = check_table(table)?.to_owned();
        Ok(Self { table, ..Self::new(connection) })
    }

    fn run<T>(&self, work: impl FnOnce(&Connection, &str) -> rusqlite::Result<T>) -> Result<T, StoreError> {
        let connection = self.connection.lock().unwrap_or_else(PoisonError::into_inner);
        let table = &self.table;
        if !self.is_open.load(Ordering::Relaxed) {
            connection.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS \"{table}\" \
                 (id VARCHAR(255) PRIMARY KEY, version BIGINT NOT NULL, value TEXT NOT NULL)"
            ))?;
            self.is_open.store(true, Ordering::Relaxed);
        }
        Ok(work(&connection, table)?)
    }
}

impl Store for SqliteStore {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        self.run(|connection, table| {
            let sql = format!("SELECT value, version FROM \"{table}\" WHERE id = ?");
            let document = |row: &rusqlite::Row<'_>| Ok(Document { value: row.get(0)?, version: row.get(1)? });
            connection.query_row(&sql, [key], document).optional()
        })
    }

    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        self.run(|connection, table| {
            let changed = if expected_version == 0 {
                let sql =
                    format!("INSERT INTO \"{table}\" (id, version, value) VALUES (?, 1, ?) ON CONFLICT DO NOTHING");
                connection.execute(&sql, [key, value])?
            } else {
                let sql =
                    format!("UPDATE \"{table}\" SET version = version + 1, value = ? WHERE id = ? AND version = ?");
                connection.execute(&sql, params![value, key, expected_version])?
            };
            Ok(changed == 1)
        })
    }
}

impl fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteStore").field("table", &self.table).finish_non_exhaustive()
    }
}
