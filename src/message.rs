use std::collections::HashSet;
use std::fmt;

use ring::digest::{Context, SHA256};

use crate::address::{Address, Mailbox, same_mailbox};
use crate::encoding::hex;
use crate::{Error, ErrorCode};

const MAX_RECIPIENTS: usize = 50;
const MAX_ATTACHMENTS: usize = 25_000_000;
const MAX_FILENAME: usize = 255;

const REFUSED_HEADERS: [&str; 14] = [
    "from",
    "to",
    "cc",
    "bcc",
    "reply-to",
    "sender",
    "subject",
    "date",
    "message-id",
    "return-path",
    "received",
    "mime-version",
    "dkim-signature",
    "authentication-results",
];
/// From `x-smtpapi` on they would change how a vendor treats the message.
const REFUSED_PREFIXES: [&str; 16] = [
    "content-",
    "arc-",
    "x-smtpapi",
    "x-ses-",
    "x-mailgun-",
    "x-pm-",
    "x-mj-",
    "x-mailjet-",
    "x-mailin-",
    "x-sib-",
    "x-mailersend-",
    "x-smtp2go-",
    "x-msys-",
    "x-mc-",
    "resend-",
    "x-mailculvert-",
];

/// One email. It is checked by [`send`](crate::Mailculvert::send), before anything else happens.
///
/// It needs [`text`](Self::text) or [`html`](Self::html), and has at most 50 recipients.
///
/// ```
/// use mailculvert::{Attachment, Message};
///
/// let message = Message::new("Ann <ann@example.net>", "Your invoice")
///     .cc("books@example.net")
///     .text("Dear Ann, ...")
///     .html("<p>Dear Ann, ...</p>")
///     .attachment(Attachment::new("invoice.pdf", vec![0x25, 0x50]).content_type("application/pdf"))
///     .idempotency_key("invoice-4711");
/// ```
#[derive(Clone, Debug)]
#[must_use]
pub struct Message {
    pub(crate) from: Option<Address>,
    pub(crate) to: Vec<Address>,
    pub(crate) cc: Vec<Address>,
    pub(crate) bcc: Vec<Address>,
    pub(crate) reply_to: Option<Address>,
    pub(crate) subject: String,
    pub(crate) text: Option<String>,
    pub(crate) html: Option<String>,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) attachments: Vec<Attachment>,
    pub(crate) idempotency_key: Option<String>,
    pub(crate) accounts: Option<Vec<String>>,
}

impl Message {
    /// A message to one recipient, without content yet.
    pub fn new(to: impl Into<Address>, subject: impl Into<String>) -> Self {
        Self {
            from: None,
            to: vec![to.into()],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: None,
            subject: subject.into(),
            text: None,
            html: None,
            headers: Vec::new(),
            attachments: Vec::new(),
            idempotency_key: None,
            accounts: None,
        }
    }

    /// Adds a recipient.
    pub fn to(mut self, address: impl Into<Address>) -> Self {
        self.to.push(address.into());
        self
    }

    /// Adds a recipient of a copy.
    pub fn cc(mut self, address: impl Into<Address>) -> Self {
        self.cc.push(address.into());
        self
    }

    /// Adds a recipient of whom the others do not learn.
    pub fn bcc(mut self, address: impl Into<Address>) -> Self {
        self.bcc.push(address.into());
        self
    }

    /// Where answers go.
    pub fn reply_to(mut self, address: impl Into<Address>) -> Self {
        self.reply_to = Some(address.into());
        self
    }

    /// Uses only accounts that may send as this address. Without it, each account uses its own.
    pub fn from(mut self, address: impl Into<Address>) -> Self {
        self.from = Some(address.into());
        self
    }

    /// The content as plain text.
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    /// The content as HTML.
    pub fn html(mut self, html: impl Into<String>) -> Self {
        self.html = Some(html.into());
        self
    }

    /// Adds a header field. Those that a message has anyway, those that control a provider, and a second one with
    /// the same name are refused.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Adds a file. All of them together may have 25 MB.
    pub fn attachment(mut self, attachment: Attachment) -> Self {
        self.attachments.push(attachment);
        self
    }

    /// The same key is sent once within 24 hours; a second call gets the result of the first. It has 1
    /// to 256 visible ASCII characters.
    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// Uses only the accounts with these names.
    pub fn accounts<N: Into<String>>(mut self, names: impl IntoIterator<Item = N>) -> Self {
        self.accounts = Some(names.into_iter().map(Into::into).collect());
        self
    }
}

/// A file of a [`Message`].
#[derive(Clone)]
#[must_use]
pub struct Attachment {
    pub(crate) filename: String,
    pub(crate) content: Vec<u8>,
    pub(crate) content_type: String,
    pub(crate) content_id: Option<String>,
}

impl Attachment {
    /// A file of the type `application/octet-stream`.
    pub fn new(filename: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        Self {
            filename: filename.into(),
            content: content.into(),
            content_type: "application/octet-stream".to_owned(),
            content_id: None,
        }
    }

    /// Its media type, such as `image/png`.
    pub fn content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = content_type.into();
        self
    }

    /// Makes it an inline file, which the HTML shows with `<img src="cid:...">`.
    pub fn content_id(mut self, id: impl Into<String>) -> Self {
        self.content_id = Some(id.into());
        self
    }
}

impl fmt::Debug for Attachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Attachment")
            .field("filename", &self.filename)
            .field("content_type", &self.content_type)
            .field("content_id", &self.content_id)
            .field("size", &self.content.len())
            .finish()
    }
}

/// A checked message. A recipient is in it once.
#[derive(Debug)]
pub(crate) struct Mail<'a> {
    pub from: Option<Mailbox>,
    pub to: Vec<Mailbox>,
    pub cc: Vec<Mailbox>,
    pub bcc: Vec<Mailbox>,
    pub reply_to: Option<Mailbox>,
    pub subject: &'a str,
    pub text: Option<&'a str>,
    pub html: Option<&'a str>,
    pub headers: &'a [(String, String)],
    pub attachments: &'a [Attachment],
    pub idempotency_key: Option<&'a str>,
    pub accounts: Option<&'a [String]>,
}

/// A mail on its way through one account.
#[derive(Clone, Copy)]
pub(crate) struct Letter<'a> {
    pub mail: &'a Mail<'a>,
    pub from: &'a Mailbox,
    pub id: &'a str,
    /// Milliseconds since 1970.
    pub date: i64,
}

impl Message {
    pub(crate) fn check(&self) -> Result<Mail<'_>, Error> {
        self.read().map_err(|text| Error::new(ErrorCode::InvalidMessage, text))
    }

    fn read(&self) -> Result<Mail<'_>, String> {
        let mut seen = HashSet::new();
        let mut list = |field, addresses: &[Address]| {
            let mut mailboxes = Vec::with_capacity(addresses.len());
            for address in addresses {
                let mailbox = check_address(field, address)?;
                if seen.insert(same_mailbox(&mailbox.address)) {
                    mailboxes.push(mailbox);
                }
            }
            Ok::<_, String>(mailboxes)
        };
        let (to, cc, bcc) = (list("to", &self.to)?, list("cc", &self.cc)?, list("bcc", &self.bcc)?);
        if to.is_empty() {
            return Err("\"to\" needs at least one address".into());
        }
        if seen.len() > MAX_RECIPIENTS {
            return Err(format!("a message has at most {MAX_RECIPIENTS} recipients"));
        }
        if self.subject.contains(char::is_control) {
            return Err("\"subject\" contains a control character".into());
        }
        if self.text.is_none() && self.html.is_none() {
            return Err("\"text\" or \"html\" is missing".into());
        }
        for (i, (name, value)) in self.headers.iter().enumerate() {
            check_header(name, value)?;
            // Most providers take them as a JSON object, where only the last one would stay.
            if self.headers[..i].iter().any(|(other, _)| other.eq_ignore_ascii_case(name)) {
                return Err(format!("the header \"{name}\" is given twice"));
            }
        }
        self.attachments.iter().try_for_each(check_attachment)?;
        if self.attachments.iter().map(|file| file.content.len()).sum::<usize>() > MAX_ATTACHMENTS {
            return Err(format!("the attachments have more than {MAX_ATTACHMENTS} bytes"));
        }
        if let Some(key) = &self.idempotency_key {
            if !(1..=256).contains(&key.len()) || !is_visible(key) {
                return Err("\"idempotency_key\" is not 1 to 256 visible ASCII characters".into());
            }
        }
        if self.accounts.as_ref().is_some_and(Vec::is_empty) {
            return Err("\"accounts\" is an empty list".into());
        }
        let one = |field, address: &Option<Address>| {
            address.as_ref().map(|address| check_address(field, address)).transpose()
        };
        Ok(Mail {
            from: one("from", &self.from)?,
            to,
            cc,
            bcc,
            reply_to: one("reply_to", &self.reply_to)?,
            subject: &self.subject,
            text: self.text.as_deref(),
            html: self.html.as_deref(),
            headers: &self.headers,
            attachments: &self.attachments,
            idempotency_key: self.idempotency_key.as_deref(),
            accounts: self.accounts.as_deref(),
        })
    }
}

fn check_address(field: &str, address: &Address) -> Result<Mailbox, String> {
    address.check().map_err(|fault| format!("an address in \"{field}\" {fault}"))
}

pub(crate) fn is_visible(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_graphic())
}

fn check_header(name: &str, value: &str) -> Result<(), String> {
    let is_token = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&byte);
    if name.is_empty() || !name.bytes().all(is_token) {
        return Err("a header has a name that is not a token".into());
    }
    let lower = name.to_ascii_lowercase();
    if REFUSED_HEADERS.contains(&lower.as_str()) || REFUSED_PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
        return Err(format!("the header \"{name}\" cannot be set"));
    }
    if !value.bytes().all(|byte| matches!(byte, b' '..=b'~')) {
        return Err(format!("the header \"{name}\" has a character that is neither visible ASCII nor a space"));
    }
    Ok(())
}

fn check_attachment(file: &Attachment) -> Result<(), String> {
    let Attachment { filename, content_type, content_id, .. } = file;
    if !(1..=MAX_FILENAME).contains(&filename.len()) || filename.contains(char::is_control) {
        return Err(format!("\"filename\" is empty, longer than {MAX_FILENAME} bytes or has a control character"));
    }
    if !is_media_type(content_type) {
        return Err("\"content_type\" is not a media type that an attachment can have".into());
    }
    let is_id = |id: &str| (1..=255).contains(&id.len()) && is_visible(id) && !id.contains(['"', '<', '>']);
    if content_id.as_deref().is_some_and(|id| !is_id(id)) {
        return Err("\"content_id\" is not visible ASCII without quotes and angle brackets".into());
    }
    Ok(())
}

/// `type/subtype` with parameters. `multipart` and `message` may not be sent as base64 (RFC 2046 section 5).
fn is_media_type(text: &str) -> bool {
    let is_name = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte);
    // The name at the begin and what follows it.
    let split = |text: &'_ str, extra: &[u8]| {
        let end = text.bytes().position(|byte| !is_name(byte) && !extra.contains(&byte)).unwrap_or(text.len());
        (end > 0).then_some(end)
    };
    let after_type = || {
        let (kind, rest) = text.split_at_checked(split(text, b"")?)?;
        if ["multipart", "message"].iter().any(|refused| kind.eq_ignore_ascii_case(refused)) {
            return None;
        }
        let rest = rest.strip_prefix('/')?;
        rest.get(split(rest, b"")?..)
    };
    let after_parameter = |rest: &'_ str| -> Option<usize> {
        let start = rest.trim_start_matches(' ').strip_prefix(';')?.trim_start_matches(' ');
        let value = start.get(split(start, b"")?..)?.strip_prefix('=')?;
        let end = match value.strip_prefix('"') {
            Some(quoted) => {
                let end = quoted.find('"')?;
                let is_plain = |byte: u8| matches!(byte, b' '..=b'~') && byte != b'\\';
                quoted[..end].bytes().all(is_plain).then_some(end + 2)?
            }
            None => split(value, b":/")?,
        };
        Some(rest.len() - value.len() + end)
    };
    let Some(mut rest) = after_type() else {
        return false;
    };
    while !rest.is_empty() {
        let Some(end) = after_parameter(rest) else {
            return false;
        };
        rest = &rest[end..];
    }
    text.len() <= 255
}

impl Mail<'_> {
    pub fn recipients(&self) -> Vec<String> {
        let all = self.to.iter().chain(&self.cc).chain(&self.bcc);
        all.map(|mailbox| mailbox.address.clone()).collect()
    }

    /// A hash of everything but the key. The length in front of each part keeps two messages from giving one text.
    pub fn fingerprint(&self) -> String {
        let mut hash = Context::new(&SHA256);
        let mut add = |part: &[u8]| {
            hash.update(&(part.len() as u64).to_be_bytes());
            hash.update(part);
        };
        let mut add_list = |list: &[&[u8]]| {
            add(&list.len().to_string().into_bytes());
            list.iter().for_each(|part| add(part));
        };
        let from = self.from.as_ref();
        let reply_to = self.reply_to.as_ref();
        for list in [from.as_slice(), reply_to.as_slice()] {
            let parts = list.iter().flat_map(|one| [one.name.as_bytes(), one.address.as_bytes()]);
            add_list(&parts.collect::<Vec<_>>());
        }
        for list in [&self.to, &self.cc, &self.bcc] {
            let parts = list.iter().flat_map(|one| [one.name.as_bytes(), one.address.as_bytes()]);
            add_list(&parts.collect::<Vec<_>>());
        }
        add_list(&[self.subject.as_bytes()]);
        for text in [self.text, self.html] {
            add_list(text.map(str::as_bytes).as_slice());
        }
        let headers = self.headers.iter().flat_map(|(name, value)| [name.as_bytes(), value.as_bytes()]);
        add_list(&headers.collect::<Vec<_>>());
        let files = self.attachments.iter().flat_map(|file| {
            let id = file.content_id.as_deref().unwrap_or("");
            [file.filename.as_bytes(), file.content_type.as_bytes(), id.as_bytes(), &file.content]
        });
        add_list(&files.collect::<Vec<_>>());
        let accounts = self.accounts.unwrap_or_default().iter().map(String::as_bytes);
        add_list(&accounts.collect::<Vec<_>>());
        hex(hash.finish().as_ref())
    }
}
