//! Sends email through your own free accounts. It counts what each account has sent, stays below its limits, and goes
//! on with the next account when one is full or fails.
//!
//! ```no_run
//! use mailculvert::{Account, Mailculvert, Message};
//!
//! # let (gmail_user, gmail_app_password, resend_key) = ("", "", "");
//! let mailculvert = Mailculvert::new([
//!     Account::gmail(gmail_user, gmail_app_password, "My App <me@gmail.com>"),
//!     Account::resend(resend_key, "My App <hi@example.com>"),
//! ])?;
//!
//! mailculvert.send(&Message::new("ann@example.net", "Hello").text("Hi Ann"))?;
//! # Ok::<(), mailculvert::Error>(())
//! ```
//!
//! [`Mailculvert`] says how it is used, [`ErrorCode`] what can go wrong, and [`Store`] where the counts are kept.
//!
//! # Features
//!
//! All are off by default.
//!
//! - `tokio`: `Mailculvert::send_async`, `usage_async` and `verify_async`
//! - `sqlite`, `postgres`, `mysql`: `SqliteStore`, `PostgresStore`, `MysqlStore`
//! - `sqlite-bundled`: `sqlite`, and compiles SQLite in

#![cfg_attr(docsrs, feature(doc_cfg))]

mod account;
mod address;
mod client;
mod encoding;
mod error;
mod http;
mod message;
mod mime;
mod net;
mod options;
mod providers;
mod quota;
mod smtp;
mod stores;
#[cfg(test)]
mod tests;
mod time;

/// Compiles the examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

pub use account::{Account, Region, Security};
pub use address::Address;
pub use error::{Attempt, Error, ErrorCode, Outcome};
pub use message::{Attachment, Message};
pub use options::{Event, EventKind, Options};
pub use providers::Provider;
pub use quota::{Count, Limit, Per, Strategy};
#[cfg(feature = "mysql")]
pub use stores::MysqlStore;
#[cfg(feature = "postgres")]
pub use stores::PostgresStore;
#[cfg(feature = "sqlite")]
pub use stores::SqliteStore;
pub use stores::{Document, FileStore, MemoryStore, Store, StoreError};

/// Sends messages through a list of accounts.
///
/// Make one and share it: it can be used from many threads at once, and a clone is the same one.
#[derive(Clone)]
pub struct Mailculvert(Arc<client::Core>);

impl Mailculvert {
    /// From a list of accounts, or from [`Options`]. Checks everything, and neither connects nor writes.
    pub fn new(options: impl Into<Options>) -> Result<Self, Error> {
        client::Core::new(options.into()).map(|core| Self(Arc::new(core)))
    }

    /// Sends one message through the first account that can, and waits until it is accepted.
    ///
    /// It takes as long as [`Options::timeout`] at most, and a little more for the store. In async code use
    /// `send_async` of the feature `tokio`.
    pub fn send(&self, message: &Message) -> Result<Receipt, Error> {
        self.0.send(message)
    }

    /// What each account has used and has left. Changes nothing.
    pub fn usage(&self) -> Result<Vec<AccountUsage>, Error> {
        self.0.usage()
    }

    /// Signs in to each account and sends nothing.
    pub fn verify(&self) -> Vec<Verification> {
        self.0.verify()
    }
}

#[cfg(feature = "tokio")]
impl Mailculvert {
    /// [`send`](Self::send) on a thread for blocking work.
    ///
    /// **Dropping the future does not stop the message.** The call goes on until its end: it is sent and counted, and
    /// its idempotency key is kept. Only the result is lost, and [`Options::on_event`] still hears of it. So a
    /// `timeout` around this future says nothing about the message; use [`Options::timeout`].
    ///
    /// # Panics
    ///
    /// Outside of a tokio runtime, and when the runtime is shut down before the call begins.
    pub async fn send_async(&self, message: Message) -> Result<Receipt, Error> {
        self.blocking(move |this| this.send(&message)).await
    }

    /// [`usage`](Self::usage) on a thread for blocking work.
    ///
    /// # Panics
    ///
    /// Outside of a tokio runtime, and when the runtime is shut down before the call begins.
    pub async fn usage_async(&self) -> Result<Vec<AccountUsage>, Error> {
        self.blocking(Self::usage).await
    }

    /// [`verify`](Self::verify) on a thread for blocking work.
    ///
    /// # Panics
    ///
    /// Outside of a tokio runtime, and when the runtime is shut down before the call begins.
    pub async fn verify_async(&self) -> Vec<Verification> {
        self.blocking(Self::verify).await
    }

    async fn blocking<T: Send + 'static>(&self, work: impl FnOnce(&Self) -> T + Send + 'static) -> T {
        let this = self.clone();
        let result = tokio::task::spawn_blocking(move || work(&this)).await;
        result.unwrap_or_else(|error| match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => panic!("the tokio runtime was shut down before the call began, so nothing was done"),
        })
    }
}

/// Only the names of the accounts.
impl fmt::Debug for Mailculvert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<_> = self.0.names().collect();
        f.debug_struct("Mailculvert").field("accounts", &names).finish_non_exhaustive()
    }
}

/// An accepted message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Receipt {
    /// Our ID of the message, also in its `Message-ID` where the provider lets us set it.
    pub id: String,
    /// The name of the account that sent it.
    pub account: String,
    /// The provider of the account.
    pub provider: Provider,
    /// The provider's own ID of the message, if it told one.
    pub message_id: Option<String>,
    /// Addresses that the provider accepted.
    pub accepted: Vec<String>,
    /// Addresses that the provider refused while it took the others.
    pub rejected: Vec<Rejected>,
    /// Every attempt, in order. The last one is the accepted one.
    pub attempts: Vec<Attempt>,
    /// The message was sent earlier with the same idempotency key, and this is the receipt of then.
    pub duplicate: bool,
}

/// A recipient who does not get a message that others get.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Rejected {
    /// The address.
    pub address: String,
    /// What the provider said about it.
    pub reason: String,
}

/// What an account has sent.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct AccountUsage {
    /// The name of the account.
    pub account: String,
    /// Its provider.
    pub provider: Provider,
    /// Each of its limits.
    pub limits: Vec<LimitUsage>,
    /// Until when it is left alone, if it is.
    pub blocked_until: Option<SystemTime>,
    /// Why it is left alone. Empty if it is not.
    pub blocked_reason: String,
}

/// How much of a limit is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LimitUsage {
    /// The limit.
    pub limit: Limit,
    /// How much counts now.
    pub used: u64,
    /// How much is left.
    pub remaining: u64,
    /// When capacity next comes back. `None` when nothing is used.
    pub resets_at: Option<SystemTime>,
}

/// Whether an account can sign in.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Verification {
    /// The name of the account.
    pub account: String,
    /// Whether its credentials are good.
    pub ok: bool,
    /// What is wrong, or what could not be found out although they are good. Can be empty.
    pub reason: String,
}
