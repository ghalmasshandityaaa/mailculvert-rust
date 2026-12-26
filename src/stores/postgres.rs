use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use postgres::Client;
use postgres::error::SqlState;
use postgres::types::Type;

use super::{Document, Store, StoreError, TABLE, check_table};
use crate::Error;

const CHECK: Duration = Duration::from_secs(5);

type Connect = dyn Fn() -> Result<Client, postgres::Error> + Send + Sync;

/// A table in PostgreSQL, for any number of machines.
///
/// It takes a function that connects, because a connection does not outlive a restart of the database. One connection
/// is kept open. The table is created if it is missing; a user who may not do that can find it there already.
///
/// ```no_run
/// use mailculvert::PostgresStore;
/// use postgres::{Client, NoTls};
///
/// # let database_url = String::new();
/// let store = PostgresStore::new(move || Client::connect(&database_url, NoTls));
/// ```
///
/// A connection that breaks without a word in the middle of a statement stops the store until the system gives it
/// up, which can take many minutes. `?connect_timeout=5&tcp_user_timeout=10000` in the URL (seconds and
/// milliseconds) makes that short.
pub struct PostgresStore {
    connect: Box<Connect>,
    /// With a table in it.
    client: Mutex<Option<Client>>,
    table: String,
}

impl PostgresStore {
    /// Uses the table `mailculvert_state`. Connects when it is first used.
    pub fn new(connect: impl Fn() -> Result<Client, postgres::Error> + Send + Sync + 'static) -> Self {
        Self { connect: Box::new(connect), client: Mutex::new(None), table: TABLE.to_owned() }
    }

    /// Uses another table. Its name has letters, digits and `_`.
    pub fn with_table(
        connect: impl Fn() -> Result<Client, postgres::Error> + Send + Sync + 'static,
        table: &str,
    ) -> Result<Self, Error> {
        let mut store = Self::new(connect);
        check_table(table)?.clone_into(&mut store.table);
        Ok(store)
    }

    fn run<T>(&self, work: impl FnOnce(&mut Client, &str) -> Result<T, postgres::Error>) -> Result<T, StoreError> {
        let mut place = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        // The database can have been restarted since the last call.
        let mut last = place.take();
        let is_good = last.as_mut().is_some_and(|client| client.is_valid(CHECK).is_ok());
        let client = match last {
            Some(client) if is_good => client,
            last => {
                discard(last);
                self.open()?
            }
        };
        Ok(work(place.insert(client), &self.table)?)
    }

    fn open(&self) -> Result<Client, postgres::Error> {
        let mut client = (self.connect)()?;
        let table = &self.table;
        let exists = format!("SELECT 1 FROM \"{table}\" LIMIT 0");
        if client.batch_execute(&exists).is_err() {
            let created = client.batch_execute(&format!(
                "CREATE TABLE IF NOT EXISTS \"{table}\" \
                 (id VARCHAR(255) PRIMARY KEY, version BIGINT NOT NULL, value TEXT NOT NULL)"
            ));
            // Two processes can create it at once, and one of them gets an error although the table is there.
            if created.is_err() && client.batch_execute(&exists).is_err() {
                created?;
            }
        }
        Ok(client)
    }
}

impl Store for PostgresStore {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        self.run(|client, table| {
            let sql = format!("SELECT value, version FROM \"{table}\" WHERE id = $1");
            let row = client.query_typed_opt(&sql, &[(&key, Type::TEXT)])?;
            row.map(|row| Ok(Document { value: row.try_get(0)?, version: row.try_get(1)? })).transpose()
        })
    }

    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        self.run(|client, table| {
            // Statements with a name do not work behind a pooler that gives each transaction another connection.
            let changed = if expected_version == 0 {
                let sql =
                    format!("INSERT INTO \"{table}\" (id, version, value) VALUES ($1, 1, $2) ON CONFLICT DO NOTHING");
                client.execute_typed(&sql, &[(&key, Type::TEXT), (&value, Type::TEXT)])
            } else {
                let sql =
                    format!("UPDATE \"{table}\" SET version = version + 1, value = $1 WHERE id = $2 AND version = $3");
                let values: [(&(dyn postgres::types::ToSql + Sync), Type); 3] =
                    [(&value, Type::TEXT), (&key, Type::TEXT), (&expected_version, Type::INT8)];
                client.execute_typed(&sql, &values)
            };
            match changed {
                // Where transactions are serializable, this says that somebody else was faster.
                Err(error) if error.code() == Some(&SqlState::T_R_SERIALIZATION_FAILURE) => Ok(false),
                changed => Ok(changed? == 1),
            }
        })
    }
}

/// A `Client` that is dropped waits for a dead connection, and panics on a thread of an async runtime.
fn discard(client: Option<Client>) {
    if client.is_some() {
        let _ = thread::Builder::new().spawn(move || drop(client));
    }
}

impl Drop for PostgresStore {
    fn drop(&mut self) {
        discard(self.client.get_mut().unwrap_or_else(PoisonError::into_inner).take());
    }
}

impl fmt::Debug for PostgresStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresStore").field("table", &self.table).finish_non_exhaustive()
    }
}
