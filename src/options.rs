use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer};

use crate::{Account, Outcome, Provider, Store, Strategy};

/// What a [`Mailculvert`](crate::Mailculvert) is made of.
///
/// A list of accounts is enough for [`Mailculvert::new`](crate::Mailculvert::new); this is for more.
///
/// ```
/// use std::time::Duration;
/// use mailculvert::{Account, MemoryStore, Options, Strategy};
///
/// let options = Options::new([Account::resend("re_123", "hi@example.com")])
///     .strategy(Strategy::LeastUsed)
///     .timeout(Duration::from_secs(20))
///     .on_event(|event| println!("{event:?}"))
///     .store(MemoryStore::default());
/// ```
///
/// With serde it has the fields `accounts`, `strategy` and `timeout_ms`; an unknown field is an error.
///
/// ```
/// let options: mailculvert::Options = serde_json::from_str(r#"{
///     "strategy": "round_robin",
///     "timeout_ms": 20000,
///     "accounts": [
///         { "provider": "gmail", "username": "me@gmail.com", "password": "abcd efgh ijkl mnop",
///           "from": "My App <me@gmail.com>" },
///         { "provider": "resend", "api_key": "re_123", "from": "My App <hi@example.com>",
///           "limits": [{ "max": 50, "per": "24h" }] }
///     ]
/// }"#)?;
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[must_use]
pub struct Options {
    pub(crate) accounts: Vec<Account>,
    #[serde(default)]
    pub(crate) strategy: Strategy,
    #[serde(default = "minute", rename = "timeout_ms", deserialize_with = "millis")]
    pub(crate) timeout: Duration,
    #[serde(skip)]
    pub(crate) store: Option<Arc<dyn Store>>,
    #[serde(skip)]
    pub(crate) on_event: Option<Arc<EventHandler>>,
}

pub(crate) type EventHandler = dyn Fn(&Event) + Send + Sync;

fn minute() -> Duration {
    Duration::from_secs(60)
}

fn millis<'de, D: Deserializer<'de>>(from: D) -> Result<Duration, D::Error> {
    u64::deserialize(from).map(Duration::from_millis)
}

impl Options {
    /// Accounts in the order of preference.
    pub fn new(accounts: impl IntoIterator<Item = Account>) -> Self {
        Self {
            accounts: accounts.into_iter().collect(),
            strategy: Strategy::default(),
            timeout: minute(),
            store: None,
            on_event: None,
        }
    }

    /// Which account is tried first. [`Strategy::Priority`] without it.
    pub fn strategy(mut self, strategy: Strategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Where the counts are kept. Without it a [`FileStore`](crate::FileStore) in `.mailculvert` below the
    /// working directory.
    pub fn store(mut self, store: impl Store + 'static) -> Self {
        self.store = Some(Arc::new(store));
        self
    }

    /// The time for a whole `send`, in which it also waits for an account that is blocked for a short time.
    /// 60 seconds without it.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Is called with what happens, on the thread that sends. If it panics, the result of the call stays the same.
    pub fn on_event(mut self, handler: impl Fn(&Event) + Send + Sync + 'static) -> Self {
        self.on_event = Some(Arc::new(handler));
        self
    }
}

impl<const N: usize> From<[Account; N]> for Options {
    fn from(accounts: [Account; N]) -> Self {
        Self::new(accounts)
    }
}

impl From<Vec<Account>> for Options {
    fn from(accounts: Vec<Account>) -> Self {
        Self::new(accounts)
    }
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("accounts", &self.accounts)
            .field("strategy", &self.strategy)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// The kind of an [`Event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EventKind {
    /// An account accepted the message.
    Sent,
    /// An account did not accept it. Another one may follow.
    AttemptFailed,
    /// An account is left alone for a while.
    AccountBlocked,
    /// The call ended with an error.
    Failed,
    /// The store failed after the message had been handed over, so a count or a key may be wrong.
    StoreError,
}

/// Something that happened to a message or an account. Holds no recipients, content or credentials.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Event {
    /// What happened.
    pub kind: EventKind,
    /// The ID of the message, as in its [`Receipt`](crate::Receipt).
    pub id: String,
    /// The name of the account, if it is about one.
    pub account: Option<String>,
    /// The provider of the account.
    pub provider: Option<Provider>,
    /// What became of the attempt.
    pub outcome: Option<Outcome>,
    /// For people. Empty if there is nothing to say.
    pub reason: String,
    /// When it happened.
    pub at: SystemTime,
}
