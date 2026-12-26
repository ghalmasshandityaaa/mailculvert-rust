mod file;
#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "sqlite")]
mod sqlite;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

pub use file::FileStore;
#[cfg(feature = "mysql")]
pub use mysql::MysqlStore;
#[cfg(feature = "postgres")]
pub use postgres::PostgresStore;
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStore;

/// The error of a [`Store`]. Its text ends up in the [`Error`](crate::Error) of the call, without credentials
/// and addresses.
pub type StoreError = Box<dyn std::error::Error + Send + Sync>;

/// A document as a [`Store`] keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    /// JSON, up to some hundred kilobytes.
    pub value: String,
    /// 1 for a new document, and one more with every change.
    pub version: i64,
}

/// Keeps small JSON documents. A store of your own needs these two operations and nothing else.
///
/// Each call comes on a thread of its own that belongs to no async runtime, so an implementation may block, also
/// with `Handle::block_on` of tokio. A call that takes longer than the time that is left is given up: it goes on by
/// itself, and its result is lost. So give the driver a timeout as well.
pub trait Store: Send + Sync {
    /// `None` when there is no document with this key. A key has at most 255 characters.
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError>;

    /// Writes the version `expected_version + 1` if the stored version is `expected_version`; 0 means that there
    /// must be no document.
    ///
    /// `false` when somebody else was faster. It has to be one atomic step for all processes that use the store, and
    /// the document has to be durable when it returns `true`.
    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError>;
}

impl<S: Store + ?Sized> Store for Arc<S> {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        (**self).load(key)
    }

    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        (**self).save(key, value, expected_version)
    }
}

/// For tests: every restart forgets what was sent.
#[derive(Debug, Default)]
pub struct MemoryStore(Mutex<HashMap<String, Document>>);

impl Store for MemoryStore {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        let documents = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(documents.get(key).cloned())
    }

    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        let mut documents = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if documents.get(key).map_or(0, |document| document.version) != expected_version {
            return Ok(false);
        }
        let document = Document { value: value.to_owned(), version: expected_version + 1 };
        documents.insert(key.to_owned(), document);
        Ok(true)
    }
}

/// The name of a table without its quotes, which cannot hold SQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
fn check_table(name: &str) -> Result<&str, crate::Error> {
    let is_plain = name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if is_plain && (1..=63).contains(&name.len()) && !name.as_bytes()[0].is_ascii_digit() {
        return Ok(name);
    }
    let text = "the table is not a letter or _ followed by at most 62 letters, digits or _";
    Err(crate::Error::new(crate::ErrorCode::InvalidConfig, text))
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
const TABLE: &str = "mailculvert_state";
