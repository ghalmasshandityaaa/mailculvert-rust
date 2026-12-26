use std::borrow::Cow;
use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::time::{Duration, Instant};

use crate::account::Security;
use crate::encoding::base64;
use crate::net::{LAST_WORD, Stream, left};
use crate::providers::Reply;
use crate::{Outcome, Provider, Rejected};

/// For each reply before the message is handed over. After that only the time of the whole call counts.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const QUIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Eight times what RFC 5321 allows.
const MAX_LINE: usize = 4096;
const MAX_REPLY: usize = 64 * 1024;

pub(crate) struct Server {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub credentials: Option<(String, String)>,
}

pub(crate) struct Envelope<'a> {
    pub from: &'a str,
    pub recipients: &'a [String],
    /// ASCII with CRLF line ends, also the last.
    pub mime: &'a str,
}

// Classes of replies ----------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Stage {
    /// The greeting, EHLO and STARTTLS.
    Connection,
    Auth,
    /// MAIL, DATA and the final dot.
    Message,
    Recipient,
}

#[derive(Debug)]
pub(crate) struct SmtpReply {
    pub code: u16,
    /// Such as `5.7.1`, or empty.
    pub enhanced: String,
    /// Lines are separated by `\n`. An empty one at the begin stays, because EHLO counts them.
    pub text: String,
}

impl SmtpReply {
    /// RFC 5321 section 4.5.3.1.10: too many recipients for one message.
    fn is_too_many(&self) -> bool {
        self.enhanced == "5.5.3" || (self.code == 552 && self.enhanced.is_empty())
    }
}

impl fmt::Display for SmtpReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.code, self.enhanced, self.text)
    }
}

/// What a refusal (400 and above) means. The text counts for Gmail only, which documents its texts.
pub(crate) fn classify(provider: Provider, stage: Stage, reply: &SmtpReply) -> Outcome {
    let SmtpReply { code, enhanced, .. } = reply;
    let enhanced = enhanced.as_str();
    if stage == Stage::Recipient && reply.is_too_many() {
        return Outcome::Unsuitable;
    }
    if provider == Provider::Gmail {
        if let Some(outcome) = classify_gmail(reply) {
            return outcome;
        }
    }
    match (code, stage) {
        // Servers that lost the sign-in answer with these at any stage.
        (525 | 530 | 534 | 535 | 538, _) => Outcome::Auth,
        (432, _) | (454, Stage::Message) => Outcome::Throttled,
        (..=499, _) if matches!(enhanced, "4.3.2" | "4.4.5" | "4.7.28") => Outcome::Throttled,
        // With 421 the server closes the connection, whatever it was asked.
        (400..=420 | 422..=499, Stage::Recipient) => Outcome::Deferred,
        (..=499, _) | (_, Stage::Connection) => Outcome::Transient,
        (_, Stage::Auth) => Outcome::Auth,
        _ if enhanced == "5.4.5" => Outcome::Quota,
        // Some servers refuse a sender only when they see the first recipient.
        (_, Stage::Recipient) if !enhanced.starts_with("5.7.") && !matches!(enhanced, "5.1.7" | "5.1.8") => {
            Outcome::Rejected
        }
        _ => Outcome::Unsuitable,
    }
}

/// <https://knowledge.workspace.google.com/admin/support/troubleshooting/gmail-smtp-errors-and-codes>
fn classify_gmail(reply: &SmtpReply) -> Option<Outcome> {
    let says = |words: &[&str]| words.iter().any(|word| reply.text.contains(word));
    Some(match (reply.code, reply.enhanced.as_str()) {
        (450, "4.2.1") | (454, "4.7.0") => Outcome::Throttled,
        (550, "5.7.1") if says(&["Daily SMTP relay", "has been rate limited"]) => Outcome::Quota,
        (550, "5.7.1") if says(&["relay", "IP you're using", "IPv6"]) => Outcome::Unsuitable,
        (550, "5.7.1") => Outcome::Rejected,
        (550, "5.7.0") if says(&["suspended"]) => Outcome::Auth,
        (550, "5.7.0") | (552, "5.3.4") => Outcome::Unsuitable,
        (552, "5.7.0") | (554, "5.6.0") => Outcome::Rejected,
        // The conversation went wrong, not the message.
        (501 | 502 | 503 | 504 | 523 | 555, _) => Outcome::Unsuitable,
        _ => return None,
    })
}

// One session -----------------------------------------------------------------------------------

/// Why a session cannot go on.
#[derive(Debug)]
pub(crate) enum Trouble {
    /// The server said so.
    Refused(Outcome, String),
    /// The server does not do what this client needs. The connection is good for a goodbye.
    Unfit(String),
    /// Nothing more can be said on this connection.
    Broken(io::Error),
}

impl From<io::Error> for Trouble {
    fn from(error: io::Error) -> Self {
        Self::Broken(error)
    }
}

impl Trouble {
    fn into_reply(self) -> Reply {
        match self {
            Self::Refused(outcome, reason) => Reply::refused(outcome, reason),
            Self::Unfit(reason) => Reply::refused(Outcome::Transient, reason),
            Self::Broken(error) => Reply::refused(Outcome::Transient, error.to_string()),
        }
    }
}

fn unexpected(reply: &SmtpReply) -> Trouble {
    Trouble::Unfit(format!("unexpected reply: {reply}"))
}

pub(crate) struct Session {
    provider: Provider,
    stream: BufReader<Stream>,
    /// Of the whole call.
    pub(crate) deadline: Instant,
    /// Keywords of the last EHLO in upper case, with their parameters.
    extensions: Vec<(String, String)>,
}

impl Session {
    pub(crate) fn open(provider: Provider, server: &Server, deadline: Instant) -> Result<Self, Trouble> {
        let is_tls = server.security == Security::Tls;
        let stream = Stream::connect(&server.host, server.port, is_tls, None, deadline)?;
        let mut session = Self { provider, stream: BufReader::new(stream), deadline, extensions: Vec::new() };
        let ready = session.prepare(server);
        session.end_after(ready).map(|()| session)
    }

    fn prepare(&mut self, server: &Server) -> Result<(), Trouble> {
        let greeting = self.reply(REPLY_TIMEOUT)?;
        self.check(Stage::Connection, greeting, 220)?;
        self.hello()?;
        if server.security == Security::Starttls {
            self.start_tls(&server.host)?;
        }
        match &server.credentials {
            Some((username, password)) => self.sign_in(username, password),
            None => Ok(()),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.get_mut().write_all(bytes)
    }

    fn limit(&mut self, timeout: Duration) {
        let deadline = self.deadline.min(Instant::now() + timeout);
        self.stream.get_mut().set_deadline(deadline);
    }

    /// The next complete reply.
    fn reply(&mut self, timeout: Duration) -> io::Result<SmtpReply> {
        self.limit(timeout);
        let reply = read_reply(&mut self.stream);
        self.stream.get_mut().set_deadline(self.deadline);
        reply
    }

    fn ask(&mut self, command: &str, timeout: Duration) -> io::Result<SmtpReply> {
        if !self.stream.buffer().is_empty() {
            return Err(no_smtp("the server sent a reply that nobody asked for"));
        }
        self.write(format!("{command}\r\n").as_bytes())?;
        self.reply(timeout)
    }

    /// A command that goes on only with this code.
    fn expect(&mut self, stage: Stage, command: &str, code: u16) -> Result<SmtpReply, Trouble> {
        let reply = self.ask(command, REPLY_TIMEOUT)?;
        self.check(stage, reply, code)
    }

    fn check(&self, stage: Stage, reply: SmtpReply, code: u16) -> Result<SmtpReply, Trouble> {
        match reply.code {
            given if given == code => Ok(reply),
            ..=399 => Err(unexpected(&reply)),
            _ => Err(Trouble::Refused(classify(self.provider, stage, &reply), reply.to_string())),
        }
    }

    fn hello(&mut self) -> Result<(), Trouble> {
        // The address literal gives the name of this machine to nobody.
        let reply = self.expect(Stage::Connection, "EHLO [127.0.0.1]", 250)?;
        let lines = reply.text.split('\n').skip(1);
        self.extensions = lines
            .map(|line| {
                let line = line.trim().to_ascii_uppercase();
                let (keyword, parameters) = line.split_once([' ', '=']).unwrap_or((&line, ""));
                (keyword.to_owned(), parameters.to_owned())
            })
            .collect();
        Ok(())
    }

    fn extension(&self, keyword: &str) -> Option<&str> {
        let found = self.extensions.iter().find(|(other, _)| other == keyword);
        found.map(|(_, parameters)| parameters.as_str())
    }

    fn start_tls(&mut self, host: &str) -> Result<(), Trouble> {
        if self.extension("STARTTLS").is_none() {
            return Err(Trouble::Unfit("the server does not offer STARTTLS".into()));
        }
        self.expect(Stage::Connection, "STARTTLS", 220)?;
        // What follows in plain text would be read as if it came from inside TLS.
        if !self.stream.buffer().is_empty() {
            return Err(no_smtp("the server sent text after STARTTLS").into());
        }
        self.limit(REPLY_TIMEOUT);
        self.stream.get_mut().start_tls(host, None)?;
        self.hello()
    }

    fn sign_in(&mut self, username: &str, password: &str) -> Result<(), Trouble> {
        let offers = |method: &str| {
            let offered = self.extension("AUTH").unwrap_or("");
            offered.split([' ', '=']).any(|one| one == method)
        };
        if offers("PLAIN") {
            let secret = base64(format!("\0{username}\0{password}"));
            self.expect(Stage::Auth, &format!("AUTH PLAIN {secret}"), 235)?;
        } else if offers("LOGIN") {
            self.expect(Stage::Auth, "AUTH LOGIN", 334)?;
            self.expect(Stage::Auth, &base64(username), 334)?;
            self.expect(Stage::Auth, &base64(password), 235)?;
        } else {
            let reason = "the server offers neither AUTH PLAIN nor AUTH LOGIN";
            return Err(Trouble::Refused(Outcome::Auth, reason.into()));
        }
        Ok(())
    }

    /// Whether the server has said something, or is gone, while nothing was asked.
    fn is_disturbed(&mut self) -> bool {
        self.limit(Duration::from_millis(1));
        let is_silent = matches!(self.stream.fill_buf(), Err(error) if error.kind() == ErrorKind::TimedOut);
        self.stream.get_mut().set_deadline(self.deadline);
        !is_silent
    }

    /// Says goodbye and does not wait for the answer, which changes nothing.
    fn quit(&mut self) {
        // The time of the call may be over.
        self.stream.get_mut().set_deadline(Instant::now() + QUIT_TIMEOUT);
        let _ = self.write(b"QUIT\r\n");
    }

    fn end_after<T>(&mut self, result: Result<T, Trouble>) -> Result<T, Trouble> {
        if let Err(Trouble::Refused(..) | Trouble::Unfit(_)) = result {
            self.quit();
        }
        result
    }

    /// Everything up to the reply to DATA. Gives the recipients that were refused while others were taken.
    fn announce(&mut self, envelope: &Envelope<'_>) -> Result<Vec<Rejected>, Trouble> {
        let size = envelope.mime.len();
        let largest = self.extension("SIZE").map(|size| size.parse().unwrap_or(0_usize));
        let mut mail = format!("MAIL FROM:<{}>", envelope.from);
        if let Some(largest) = largest {
            if largest > 0 && size > largest {
                let reason = format!("the message is larger than the {largest} bytes that the server takes");
                return Err(Trouble::Refused(Outcome::Unsuitable, reason));
            }
            mail += &format!(" SIZE={size}");
        }
        self.expect(Stage::Message, &mail, 250)?;
        let refused = self.name_recipients(envelope.recipients)?;
        self.expect(Stage::Message, "DATA", 354)?;
        Ok(refused)
    }

    fn name_recipients(&mut self, all: &[String]) -> Result<Vec<Rejected>, Trouble> {
        let mut refused = Vec::new();
        // Why nobody gets the message, if so.
        let mut reasons: Vec<(Outcome, String)> = Vec::new();
        for address in all {
            let reply = self.ask(&format!("RCPT TO:<{address}>"), REPLY_TIMEOUT)?;
            match reply.code {
                ..=299 => continue,
                300..=399 => return Err(unexpected(&reply)),
                _ => {}
            }
            let outcome = classify(self.provider, Stage::Recipient, &reply);
            let reason = reply.to_string();
            let is_about_one = matches!(outcome, Outcome::Rejected | Outcome::Unsuitable | Outcome::Deferred);
            if !is_about_one || reply.is_too_many() {
                return Err(self.reset(outcome, reason));
            }
            reasons.push((outcome, reason.clone()));
            refused.push(Rejected { address: address.clone(), reason });
        }
        let is_nobody = refused.len() == all.len();
        let why = [Outcome::Unsuitable, Outcome::Deferred, Outcome::Rejected]
            .into_iter()
            // One who is refused for now may get the message elsewhere, and then all must get it there.
            .filter(|outcome| is_nobody || *outcome == Outcome::Deferred)
            .find_map(|outcome| reasons.iter().find(|(other, _)| *other == outcome));
        match why {
            Some((outcome, reason)) => Err(self.reset(*outcome, reason.clone())),
            None => Ok(refused),
        }
    }

    fn reset(&mut self, outcome: Outcome, reason: String) -> Trouble {
        let _ = self.ask("RSET", QUIT_TIMEOUT);
        Trouble::Refused(outcome, reason)
    }

    /// The message with its final dot. After an error the server has certainly not got the dot.
    pub(crate) fn write_message(&mut self, mime: &str) -> Result<(), Trouble> {
        let is_quiet = self.stream.buffer().is_empty();
        let written = if is_quiet { self.write(stuffed(mime).as_bytes()) } else { Ok(()) };
        // A server that gave up is found out here, while it is still certain that it has not taken the message.
        if written.is_err() || self.is_disturbed() {
            return Err(self.why_not(written));
        }
        // Without time the dot is not written, and that must not look like a lost answer.
        left(self.deadline)?;
        // The buffers of the system can have taken the whole message from a server that reads nothing, but not the dot.
        self.write(b".\r\n").map_err(|error| self.why_not(Err(error)))
    }

    /// What the server said before it had the whole message, or else why that could not be written.
    fn why_not(&mut self, written: io::Result<()>) -> Trouble {
        // The time of the call may be over, but what the server has said is here already.
        self.deadline = self.deadline.max(Instant::now() + LAST_WORD);
        match (self.reply(REPLY_TIMEOUT), written) {
            (Ok(reply), _) if reply.code >= 400 => {
                Trouble::Refused(classify(self.provider, Stage::Message, &reply), reply.to_string())
            }
            (Ok(reply), _) => unexpected(&reply),
            (Err(_), Err(error)) | (Err(error), Ok(())) => error.into(),
        }
    }
}

/// RFC 5321 section 4.5.2: a dot at the begin of a line is doubled.
fn stuffed(mime: &str) -> Cow<'_, str> {
    if !mime.starts_with('.') && !mime.contains("\r\n.") {
        return Cow::Borrowed(mime);
    }
    let first = if mime.starts_with('.') { "." } else { "" };
    Cow::Owned(format!("{first}{}", mime.replace("\r\n.", "\r\n..")))
}

fn no_smtp(text: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, text)
}

pub(crate) fn read_reply(from: &mut impl BufRead) -> io::Result<SmtpReply> {
    let mut reply = SmtpReply { code: 0, enhanced: String::new(), text: String::new() };
    let mut size = 0;
    loop {
        let mut line = Vec::new();
        from.by_ref().take(MAX_LINE as u64).read_until(b'\n', &mut line)?;
        size += line.len();
        if line.pop() != Some(b'\n') {
            return Err(if line.len() + 1 >= MAX_LINE {
                no_smtp("the server sent too long a line")
            } else {
                io::Error::new(ErrorKind::UnexpectedEof, "the connection was closed")
            });
        }
        let line = String::from_utf8_lossy(&line);
        let line = line.trim_end_matches('\r');
        let code = line
            .get(..3)
            .filter(|code| code.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|code| code.parse().ok())
            .filter(|code| (200..600).contains(code) && (reply.code == 0 || reply.code == *code));
        let (Some(code), true) = (code, size <= MAX_REPLY) else {
            return Err(no_smtp("the server does not speak SMTP"));
        };
        let (is_last, text) = match line.as_bytes().get(3) {
            None | Some(b' ') => (true, line.get(4..).unwrap_or("")),
            Some(b'-') => (false, &line[4..]),
            Some(_) => return Err(no_smtp("the server does not speak SMTP")),
        };
        if reply.code != 0 {
            reply.text.push('\n');
        }
        reply.code = code;
        let (status, text) = split_status(code, text);
        if reply.enhanced.is_empty() {
            reply.enhanced.push_str(status);
        }
        reply.text.push_str(text);
        if is_last {
            return Ok(reply);
        }
    }
}

/// The enhanced status code at the begin of a text, if there is one of the same class, and the rest.
fn split_status(code: u16, text: &str) -> (&str, &str) {
    let (word, rest) = text.split_once(' ').unwrap_or((text, ""));
    let mut parts = word.split('.');
    let is_class = parts.next() == Some(&code.to_string()[..1]) && matches!(code / 100, 2 | 4 | 5);
    let is_number = |part: Option<&str>| {
        part.is_some_and(|part| (1..=3).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit()))
    };
    if is_class && is_number(parts.next()) && is_number(parts.next()) && parts.next().is_none() {
        (word, rest.trim_start_matches(' '))
    } else {
        ("", text)
    }
}

pub(crate) fn send(provider: Provider, server: &Server, envelope: &Envelope<'_>, deadline: Instant) -> Reply {
    let mut session = match Session::open(provider, server, deadline) {
        Ok(session) => session,
        Err(trouble) => return trouble.into_reply(),
    };
    let announced = session.announce(envelope);
    let refused = match session.end_after(announced) {
        Ok(refused) => refused,
        Err(trouble) => return trouble.into_reply(),
    };
    // From here on there is no goodbye before the reply: it would be a line of the message.
    if let Err(trouble) = session.write_message(envelope.mime) {
        return trouble.into_reply();
    }
    let reply = match read_reply(&mut session.stream) {
        Ok(reply) => reply,
        Err(error) => return Reply::refused(Outcome::Unclear, error.to_string()),
    };
    session.quit();
    match reply.code {
        ..=299 => Reply { rejected: refused, ..Reply::accepted(None) },
        300..=399 => Reply::refused(Outcome::Unclear, format!("unexpected reply: {reply}")),
        _ => Reply::refused(classify(provider, Stage::Message, &reply), reply.to_string()),
    }
}

/// Signs in and sends nothing.
pub(crate) fn verify(provider: Provider, server: &Server, deadline: Instant) -> Result<String, String> {
    let mut session = Session::open(provider, server, deadline).map_err(|trouble| trouble.into_reply().reason)?;
    session.quit();
    Ok(String::new())
}
