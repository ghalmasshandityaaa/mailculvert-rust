use std::fmt;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::Provider;
use crate::time::millis;

/// What went wrong, and whether something was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    /// A mistake in the options. Nothing was sent.
    InvalidConfig,
    /// A mistake in the message. Nothing was sent.
    InvalidMessage,
    /// Refused for good, by a provider or by every account. Nothing was sent.
    Rejected,
    /// Every usable account is at its limit. Nothing was sent. [`Error::retry_at`] says when one is free.
    QuotaExhausted,
    /// All accounts failed or are blocked for now. Nothing was sent. [`Error::retry_at`] says when to try again.
    Unavailable,
    /// The message was handed over and the answer was lost, so it **may have been sent**. The library
    /// never sends it again by itself.
    Unknown,
    /// Another call is sending a message with the same idempotency key now.
    InProgress,
    /// The idempotency key was used for other content. Nothing was sent.
    IdempotencyConflict,
    /// The store cannot be read or written. Nothing was sent.
    Store,
}

impl ErrorCode {
    /// The code as text, such as `quota_exhausted`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "invalid_config",
            Self::InvalidMessage => "invalid_message",
            Self::Rejected => "rejected",
            Self::QuotaExhausted => "quota_exhausted",
            Self::Unavailable => "unavailable",
            Self::Unknown => "unknown",
            Self::InProgress => "in_progress",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::Store => "store",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What became of one attempt to send through one account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Outcome {
    /// The provider took the message.
    Accepted,
    /// The provider says that the allowance is used up.
    Quota,
    /// Too many requests in a short time.
    Throttled,
    /// The credentials were refused.
    Auth,
    /// The message was certainly not taken, and a later attempt may work.
    Transient,
    /// The server refuses a recipient for now. The account itself is fine.
    Deferred,
    /// This account cannot send this message, another one may.
    Unsuitable,
    /// The message or its recipient is wrong for every account.
    Rejected,
    /// The answer was lost or makes no sense, so the message may have been sent.
    Unclear,
}

impl Outcome {
    /// The outcome as text, such as `throttled`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Quota => "quota",
            Self::Throttled => "throttled",
            Self::Auth => "auth",
            Self::Transient => "transient",
            Self::Deferred => "deferred",
            Self::Unsuitable => "unsuitable",
            Self::Rejected => "rejected",
            Self::Unclear => "unclear",
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One attempt to send through one account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Attempt {
    /// The name of the account.
    pub account: String,
    /// Its provider.
    pub provider: Provider,
    /// What became of it.
    pub outcome: Outcome,
    /// What the provider said, without credentials and addresses. Empty when it accepted.
    pub reason: String,
    /// When the answer came. Milliseconds since 1970 in serde.
    #[serde(with = "millis")]
    pub at: SystemTime,
}

/// Why a call failed. Its text holds no credentials and no addresses of recipients.
#[derive(Debug)]
pub struct Error(Box<Inner>);

#[derive(Debug)]
struct Inner {
    code: ErrorCode,
    message: String,
    retry_at: Option<SystemTime>,
    attempts: Vec<Attempt>,
}

impl Error {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self(Box::new(Inner { code, message: message.into(), retry_at: None, attempts: Vec::new() }))
    }

    pub(crate) fn after(mut self, attempts: Vec<Attempt>) -> Self {
        self.0.attempts = attempts;
        self
    }

    pub(crate) fn retry(mut self, at: SystemTime) -> Self {
        self.0.retry_at = Some(at);
        self
    }

    /// What went wrong, and whether something was sent.
    pub fn code(&self) -> ErrorCode {
        self.0.code
    }

    /// The earliest moment at which the same message could be sent.
    pub fn retry_at(&self) -> Option<SystemTime> {
        self.0.retry_at
    }

    /// Every attempt of this call, in order.
    pub fn attempts(&self) -> &[Attempt] {
        &self.0.attempts
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for Error {}

const MAX_TEXT: usize = 300;

/// With the texts of its causes, because some drivers say only there what is wrong.
pub(crate) fn whole_text(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut next = error.source();
    while let Some(cause) = next {
        let said = cause.to_string();
        if !text.contains(&said) {
            text = format!("{text}: {said}");
        }
        next = cause.source();
    }
    text
}

/// The text of a vendor or a server without credentials and addresses, on one line and short.
pub(crate) fn clean(text: &str, secrets: &[String]) -> String {
    const SEPARATORS: &str = "<>()[]{}\"',;:|";
    let text = without_secrets(text, secrets);
    let mut masked = String::with_capacity(text.len());
    for piece in text.split_inclusive(|c: char| c.is_whitespace() || SEPARATORS.contains(c)) {
        let word = piece.trim_end_matches(|c: char| c.is_whitespace() || SEPARATORS.contains(c));
        masked.push_str(if word.contains('@') || word.contains("%40") { "<address>" } else { word });
        masked.push_str(&piece[word.len()..]);
    }
    short(&masked.replace("<<address>>", "<address>"))
}

/// `secrets` begin with the longest, or a part of one that contains another would stay.
pub(crate) fn without_secrets(text: &str, secrets: &[String]) -> String {
    let mut hidden = text.to_owned();
    for secret in secrets {
        let mut from = 0;
        while let Some(at) = hidden.as_bytes()[from..]
            .windows(secret.len())
            .position(|part| part.eq_ignore_ascii_case(secret.as_bytes()))
        {
            hidden.replace_range(from + at..from + at + secret.len(), "***");
            from += at + 3;
        }
    }
    hidden
}

pub(crate) fn short(text: &str) -> String {
    let mut line = String::new();
    let words = text.split(|c: char| c.is_whitespace() || c.is_control());
    for word in words.filter(|word| !word.is_empty()) {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if let Some((end, _)) = line.char_indices().nth(MAX_TEXT) {
        line.truncate(end);
    }
    line
}
