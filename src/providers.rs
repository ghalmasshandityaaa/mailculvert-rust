//! What is particular to each vendor: limits, requests and the meaning of answers. No I/O.

mod brevo;
mod mailersend;
mod mailgun;
mod mailjet;
mod postmark;
mod resend;
mod sendgrid;
mod smtp2go;

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::account::{Checked, Region};
use crate::address::Mailbox;
use crate::http::{Answer, Request};
use crate::message::Letter;
use crate::mime::quoted;
use crate::{Attachment, Limit, Outcome, Per, Rejected};

/// Who sends the mail of an account. In serde and as text the name is in lower case, such as `mailersend`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Provider {
    /// Gmail over SMTP, with an app password.
    Gmail,
    /// <https://resend.com>
    Resend,
    /// <https://www.brevo.com>
    Brevo,
    /// <https://www.mailjet.com>
    Mailjet,
    /// <https://www.smtp2go.com>
    Smtp2go,
    /// <https://www.mailersend.com>
    Mailersend,
    /// <https://postmarkapp.com>
    Postmark,
    /// <https://www.mailgun.com>
    Mailgun,
    /// <https://sendgrid.com>
    Sendgrid,
    /// Any SMTP server.
    Smtp,
}

impl Provider {
    /// The name as text, such as `mailersend`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gmail => "gmail",
            Self::Resend => "resend",
            Self::Brevo => "brevo",
            Self::Mailjet => "mailjet",
            Self::Smtp2go => "smtp2go",
            Self::Mailersend => "mailersend",
            Self::Postmark => "postmark",
            Self::Mailgun => "mailgun",
            Self::Sendgrid => "sendgrid",
            Self::Smtp => "smtp",
        }
    }

    pub(crate) fn facts(self) -> Facts {
        const KEY: &[&str] = &["api_key"];
        const BASE: &[&str] = &["base_url"];
        const REGION: &[&str] = &["region", "base_url"];
        let day = |max| Limit::recipients(max, Per::Rolling24h);
        let month = |max| Limit::recipients(max, Per::Rolling31d);
        let api = |api: &'static dyn Api, max_size, limits| Facts {
            required: KEY,
            optional: BASE,
            regions: &[],
            limits,
            max_recipients: 50,
            max_size,
            api: Some(api),
        };
        let smtp = |required, optional, max_size, limits| Facts {
            required,
            optional,
            regions: &[],
            limits,
            max_recipients: 50,
            max_size,
            api: None,
        };
        // Windows roll where the vendor does not say when it counts anew: a rolling day is never more than
        // a calendar day.
        match self {
            Self::Gmail => smtp(&["username", "password"], &[], 35_882_577, vec![day(500)]),
            Self::Resend => {
                let limits = vec![Limit::recipients(100, Per::Day), Limit::recipients(3000, Per::Month)];
                api(&resend::Resend, 40_000_000, limits)
            }
            Self::Brevo => api(&brevo::Brevo, 20_000_000, vec![day(300)]),
            Self::Mailjet => Facts {
                required: &["api_key", "secret_key"],
                ..api(&mailjet::Mailjet, 15_000_000, vec![day(200), month(6000)])
            },
            Self::Smtp2go => api(&smtp2go::Smtp2go, 50_000_000, vec![day(200), month(1000)]),
            Self::Mailersend => {
                let limits = vec![Limit::messages(100, Per::Day), Limit::messages(500, Per::Month)];
                Facts { max_recipients: 10, ..api(&mailersend::Mailersend, 25_000_000, limits) }
            }
            Self::Postmark => api(&postmark::Postmark, 10_000_000, vec![month(100)]),
            Self::Mailgun => Facts {
                required: &["api_key", "domain"],
                optional: REGION,
                regions: &[Region::Us, Region::Eu],
                ..api(&mailgun::Mailgun, 25_000_000, vec![day(100)])
            },
            Self::Sendgrid => Facts {
                optional: REGION,
                regions: &[Region::Global, Region::Eu],
                ..api(&sendgrid::Sendgrid, 30_000_000, vec![day(100)])
            },
            Self::Smtp => smtp(&["host", "port"], &["username", "password", "security"], usize::MAX, vec![]),
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub(crate) struct Facts {
    pub required: &'static [&'static str],
    pub optional: &'static [&'static str],
    pub regions: &'static [Region],
    /// Of the free plan.
    pub limits: Vec<Limit>,
    pub max_recipients: usize,
    /// Bytes of texts and files. What is larger for sure is not even tried.
    pub max_size: usize,
    /// Without one it is SMTP.
    pub api: Option<&'static dyn Api>,
}

type Header = (&'static str, String);

/// The part of a request that differs from vendor to vendor.
pub(crate) struct Draft {
    pub method: &'static str,
    pub path: String,
    pub headers: Vec<Header>,
    pub body: Option<String>,
}

pub(crate) trait Api: Sync {
    fn base(&self, account: &Checked) -> &'static str;
    fn sign_in(&self, account: &Checked) -> Header;
    /// Or why this vendor cannot send the message.
    fn draft(&self, letter: Letter<'_>, account: &Checked) -> Result<Draft, &'static str>;
    fn answer(&self, answer: &Answer, recipients: &[String]) -> Reply;
    /// A request that proves the credentials and sends nothing.
    fn probe(&self, account: &Checked) -> Draft;
    /// What is worth knowing although the credentials are good, or what is wrong with them.
    fn probed(&self, answer: &Answer) -> Result<String, String>;
}

pub(crate) fn request_to(account: &Checked, api: &dyn Api, draft: Draft) -> Request {
    let base = account.base_url.as_deref().unwrap_or_else(|| api.base(account));
    let mut headers = draft.headers;
    headers.push(api.sign_in(account));
    Request { method: draft.method, url: format!("{base}{}", draft.path), headers, body: draft.body }
}

#[derive(Debug)]
pub(crate) struct Reply {
    pub outcome: Outcome,
    /// For people. May hold secrets and addresses until the core has cleaned it.
    pub reason: String,
    pub message_id: Option<String>,
    /// Recipients that an accepted message does not go to.
    pub rejected: Vec<Rejected>,
    /// Seconds.
    pub retry_after: Option<u64>,
}

impl Reply {
    pub fn accepted(message_id: Option<String>) -> Self {
        Self { message_id, ..Self::refused(Outcome::Accepted, String::new()) }
    }

    pub fn refused(outcome: Outcome, reason: String) -> Self {
        Self { outcome, reason, message_id: None, rejected: Vec::new(), retry_after: None }
    }

    /// Accepted for all but `left`.
    fn accepted_without(id: &str, left: Vec<String>, reason: &str) -> Self {
        let rejected = |address| Rejected { address, reason: reason.to_owned() };
        Self {
            rejected: left.into_iter().map(rejected).collect(),
            ..Self::accepted((!id.is_empty()).then(|| id.to_owned()))
        }
    }
}

// Shared by the vendors -------------------------------------------------------------------------

const DAY_IN_SECONDS: u64 = 86_400;

fn json_type() -> Header {
    ("content-type", "application/json".to_owned())
}

fn json_both() -> Vec<Header> {
    vec![json_type(), ("accept", "application/json".to_owned())]
}

fn post(path: &str, headers: Vec<Header>, body: &Value) -> Draft {
    Draft { method: "POST", path: path.to_owned(), headers, body: Some(body.to_string()) }
}

fn get(path: impl Into<String>, headers: Vec<Header>) -> Draft {
    Draft { method: "GET", path: path.into(), headers, body: None }
}

/// A JSON object without the fields that are null.
macro_rules! object {
    ($($name:literal: $value:expr),* $(,)?) => {
        crate::providers::object_of([$(($name, serde_json::Value::from($value))),*])
    };
}
use object;

fn object_of<const N: usize>(fields: [(&str, Value); N]) -> Value {
    let given = fields.into_iter().filter(|(_, value)| !value.is_null());
    Value::Object(given.map(|(name, value)| (name.to_owned(), value)).collect())
}

/// Nothing for an empty list.
fn list<T>(from: &[T], write: impl Fn(&T) -> Value) -> Option<Vec<Value>> {
    (!from.is_empty()).then(|| from.iter().map(write).collect())
}

fn header_object(letter: Letter<'_>) -> Option<Map<String, Value>> {
    let headers = letter.mail.headers;
    let fields = headers.iter().map(|(name, value)| (name.clone(), Value::from(value.as_str())));
    (!headers.is_empty()).then(|| fields.collect())
}

fn header_list(letter: Letter<'_>) -> Option<Vec<Value>> {
    list(letter.mail.headers, |(name, value)| {
        object! { "name": name.as_str(), "value": value.as_str() }
    })
}

/// `"Name" <a@b.c>`
fn as_text(Mailbox { name, address }: &Mailbox) -> Value {
    if name.is_empty() { address.as_str().into() } else { format!("{} <{address}>", quoted(name)).into() }
}

fn as_object(Mailbox { name, address }: &Mailbox) -> Value {
    object! { "email": address.as_str(), "name": some(name) }
}

fn some(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}

/// Names of hidden recipients are given to nobody.
fn nameless(list: &[Mailbox]) -> Vec<Mailbox> {
    let bare = |mailbox: &Mailbox| Mailbox { name: String::new(), address: mailbox.address.clone() };
    list.iter().map(bare).collect()
}

fn disposition(file: &Attachment) -> &'static str {
    if file.content_id.is_some() { "inline" } else { "attachment" }
}

/// The body as JSON; null when it is something else, so that every lookup finds nothing.
fn parse(answer: &Answer) -> Value {
    let body = answer.body.as_deref().unwrap_or("");
    serde_json::from_str(body).unwrap_or_default()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn unreadable(answer: &Answer) -> Reply {
    let reason = format!("HTTP {} with an answer that is not as documented", answer.status);
    Reply::refused(Outcome::Unclear, reason)
}

fn accepted_as(id: &str, answer: &Answer) -> Reply {
    if id.is_empty() { unreadable(answer) } else { Reply::accepted(Some(id.to_owned())) }
}

/// Without the angle brackets of a `Message-ID`.
fn bare_id(id: &str) -> &str {
    id.trim().trim_start_matches('<').trim_end_matches('>')
}

/// For an answer without anything that the vendor documents. Nothing here ends a message.
fn by_status(answer: &Answer) -> Reply {
    let outcome = match answer.status {
        401 | 403 => Outcome::Auth,
        429 => Outcome::Throttled,
        408 | 503 | 300..=399 => Outcome::Transient,
        400..=499 => Outcome::Unsuitable,
        _ => return unreadable(answer),
    };
    Reply::refused(outcome, format!("HTTP {}", answer.status))
}

/// Whole seconds, at most a day. Zero says nothing: the next request would come at once.
fn seconds(text: Option<&str>) -> Option<u64> {
    let value = text?.trim();
    let is_number = value.bytes().all(|byte| byte.is_ascii_digit());
    let seconds: u64 = value.parse().ok().filter(|_| is_number)?;
    (seconds > 0).then_some(seconds.min(DAY_IN_SECONDS))
}

/// What the answer to a message says.
pub(crate) fn read_answer(api: &dyn Api, answer: &Answer, recipients: &[String]) -> Reply {
    let mut reply = match answer.body {
        Some(_) => api.answer(answer, recipients),
        None => by_status(answer),
    };
    match (reply.outcome, answer.status) {
        (Outcome::Accepted, _) => {}
        // These can come after the message was taken, whatever the body says.
        (Outcome::Unclear, _) | (_, 500..=502 | 504..) => {
            return Reply::refused(Outcome::Unclear, reply.reason);
        }
        _ => {
            let general = || seconds(answer.header("retry-after"));
            reply.retry_after = reply.retry_after.or_else(general);
        }
    }
    reply
}

fn probe_failed(answer: &Answer, said: &str) -> Result<String, String> {
    Err(if answer.status == 200 {
        "the answer is not as documented".to_owned()
    } else {
        format!("HTTP {} {said}", answer.status)
    })
}

fn contains_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.contains(word))
}
