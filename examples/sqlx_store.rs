//! Keeps the state in the PostgreSQL database of a web application, through the `sqlx` pool that it has already.
//!
//! ```sh
//! cargo run --example sqlx_store --features tokio -- postgres://user:password@localhost/app RESEND_KEY FROM TO
//! ```

use mailculvert::{Account, Document, Mailculvert, Message, Options, Store, StoreError};
use sqlx::PgPool;
use tokio::runtime::Handle;

struct SqlxStore {
    pool: PgPool,
    runtime: Handle,
}

impl SqlxStore {
    /// Must be called in the runtime of the pool. In your application the table belongs into a migration.
    async fn new(pool: PgPool) -> sqlx::Result<Self> {
        let table = "CREATE TABLE IF NOT EXISTS mailculvert_state \
                     (id VARCHAR(255) PRIMARY KEY, version BIGINT NOT NULL, value TEXT NOT NULL)";
        sqlx::query(table).execute(&pool).await?;
        Ok(Self { pool, runtime: Handle::current() })
    }
}

/// The library calls these on threads outside of the runtime, so `block_on` is allowed.
impl Store for SqlxStore {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        let query = sqlx::query_as("SELECT value, version FROM mailculvert_state WHERE id = $1").bind(key);
        let row: Option<(String, i64)> = self.runtime.block_on(query.fetch_optional(&self.pool))?;
        Ok(row.map(|(value, version)| Document { value, version }))
    }

    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        let query = if expected_version == 0 {
            sqlx::query("INSERT INTO mailculvert_state (id, version, value) VALUES ($1, 1, $2) ON CONFLICT DO NOTHING")
                .bind(key)
                .bind(value)
        } else {
            sqlx::query("UPDATE mailculvert_state SET version = version + 1, value = $2 WHERE id = $1 AND version = $3")
                .bind(key)
                .bind(value)
                .bind(expected_version)
        };
        match self.runtime.block_on(query.execute(&self.pool)) {
            // Where transactions are serializable, this says that somebody else was faster.
            Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("40001") => Ok(false),
            done => Ok(done?.rows_affected() == 1),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let [database_url, resend_key, from, to] = arguments.as_slice() else {
        return Err("give the URL of a database, a key of Resend, a sender and a recipient".into());
    };
    let store = SqlxStore::new(PgPool::connect(database_url).await?).await?;
    let account = Account::resend(resend_key, from.as_str());
    let mailculvert = Mailculvert::new(Options::new([account]).store(store))?;

    let message = Message::new(to.as_str(), "Hello").text("Hi there");
    let receipt = mailculvert.send_async(message).await?;
    println!("sent as {}", receipt.id);
    Ok(())
}

/// Needs `POSTGRES_URL`.
#[cfg(test)]
#[tokio::test]
async fn it_does_what_a_store_promises() -> Result<(), Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("POSTGRES_URL") else {
        eprintln!("skipped: POSTGRES_URL is not set");
        return Ok(());
    };
    let store = std::sync::Arc::new(SqlxStore::new(PgPool::connect(&url).await?).await?);
    let key = format!("sqlx/{}", std::process::id());
    sqlx::query("DELETE FROM mailculvert_state WHERE id = $1").bind(&key).execute(&store.pool).await?;

    let race = |version: i64| {
        let (store, key) = (store.clone(), key.clone());
        tokio::task::spawn_blocking(move || {
            std::thread::scope(|scope| {
                let save = || store.save(&key, "{}", version).expect("the database works");
                let all: Vec<_> = (0..8).map(|_| scope.spawn(save)).collect();
                all.into_iter().map(|one| one.join().unwrap()).filter(|won| *won).count()
            })
        })
    };
    assert_eq!(race(1).await?, 0, "there is nothing to replace");
    for version in 0..3 {
        assert_eq!(race(version).await?, 1, "one of all is the fastest");
    }
    assert_eq!(race(1).await?, 0, "the version is old");

    // Through the library, on a runtime with one thread: a store that needs the runtime must not stop it.
    let account = Account::brevo("key", "a@example.com").name(&key).base_url("http://127.0.0.1:1");
    let options = Options::new([account]).store(store.clone()).timeout(std::time::Duration::from_secs(4));
    let mailculvert = Mailculvert::new(options)?;
    assert_eq!(mailculvert.usage_async().await?[0].limits[0].used, 0);
    let message = Message::new("b@example.net", "Hello").text("Hi");
    let error = mailculvert.send_async(message).await.expect_err("nobody listens there");
    assert_eq!(error.code(), mailculvert::ErrorCode::Unavailable);
    let blocked = mailculvert.usage_async().await?.remove(0);
    assert!(blocked.blocked_until.is_some(), "it was written down");
    Ok(())
}
