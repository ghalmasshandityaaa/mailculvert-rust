//! Local servers and other helpers.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::encoding::random_id;
use crate::{Account, Error, ErrorCode, Event, EventKind, Mailculvert, MemoryStore, Message, Options, Security};

/// A directory of the package that goes away with the value.
pub struct Directory(PathBuf);

pub fn directory() -> Directory {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".scratch/tests").join(random_id());
    fs::create_dir_all(&path).unwrap();
    Directory(path)
}

impl std::ops::Deref for Directory {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn wait_until(what: &str, is_so: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !is_so() {
        assert!(Instant::now() < end, "never: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

pub fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

// Certificates ----------------------------------------------------------------------------------

pub struct Certificate {
    pub der: CertificateDer<'static>,
    config: Arc<ServerConfig>,
}

pub fn certificate(names: &[&str]) -> Certificate {
    let names: Vec<_> = names.iter().map(|name| name.to_string()).collect();
    let made = rcgen::generate_simple_self_signed(names).unwrap();
    let der = made.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key.into())
        .unwrap();
    Certificate { der, config: Arc::new(config) }
}

pub static LOCALHOST: LazyLock<Certificate> = LazyLock::new(|| certificate(&["localhost", "127.0.0.1"]));
/// The client trusts it, but it is for another host.
pub static STRANGER: LazyLock<Certificate> = LazyLock::new(|| certificate(&["other.example"]));

/// What the client trusts in tests besides the usual ones.
pub fn trusted() -> [CertificateDer<'static>; 2] {
    [LOCALHOST.der.clone(), STRANGER.der.clone()]
}

trait Wire: Read + Write + Send {}
impl<T: Read + Write + Send> Wire for T {}

fn secured(tcp: TcpStream, certificate: &Certificate) -> Box<dyn Wire> {
    let tls = ServerConnection::new(certificate.config.clone()).unwrap();
    Box::new(StreamOwned::new(tls, tcp))
}

/// Up to and with `end`, byte by byte, so that nothing behind it is lost.
fn read_to(wire: &mut dyn Wire, end: &[u8]) -> io::Result<String> {
    let mut bytes = Vec::new();
    while !bytes.ends_with(end) {
        let mut byte = [0];
        wire.read_exact(&mut byte)?;
        bytes.push(byte[0]);
    }
    bytes.truncate(bytes.len() - end.len());
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn listen(serve: impl Fn(TcpStream) + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let serve = Arc::new(serve);
    thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let serve = Arc::clone(&serve);
            thread::spawn(move || serve(tcp));
        }
    });
    port
}

/// Keeps a connection open and says nothing.
fn hang() {
    thread::sleep(Duration::from_secs(120));
}

// HTTP ------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    /// The request line and the fields, as they came.
    pub head: String,
    pub body: String,
}

/// What becomes of a request.
#[derive(Clone)]
pub enum Do {
    /// Status, fields and body.
    Answer(u16, &'static str, String),
    /// Exactly this, and then the end of the connection.
    Raw(String),
    Lose,
    Hang,
}

pub fn answer(status: u16, body: &str) -> Do {
    Do::Answer(status, "", body.to_owned())
}

pub fn brevo_ok() -> Do {
    answer(201, r#"{"messageId":"<1@relay>"}"#)
}

pub struct Vendor {
    pub port: u16,
    requests: Arc<Mutex<Vec<Seen>>>,
}

impl Vendor {
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> Vec<Seen> {
        self.requests.lock().unwrap().clone()
    }

    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

/// The number of the request counts from zero.
pub fn vendor(what: impl Fn(&Seen, usize) -> Do + Send + Sync + 'static) -> Vendor {
    vendor_with(None, what)
}

pub fn vendor_with(
    certificate: Option<&'static Certificate>,
    what: impl Fn(&Seen, usize) -> Do + Send + Sync + 'static,
) -> Vendor {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let serve = move |tcp: TcpStream| -> io::Result<()> {
        let mut wire: Box<dyn Wire> = match certificate {
            Some(certificate) => secured(tcp, certificate),
            None => Box::new(tcp),
        };
        let head = read_to(&mut *wire, b"\r\n\r\n")?;
        let length = head.split("\r\n").find_map(|line| line.strip_prefix("content-length: "));
        let mut body = vec![0; length.map_or(0, |length| length.parse().unwrap())];
        if body.len() > 1_000_000 {
            // Longer than a client may wait before it looks for an early answer.
            thread::sleep(Duration::from_millis(400));
        }
        wire.read_exact(&mut body)?;
        let request = Seen { head, body: String::from_utf8(body).unwrap() };
        let index = {
            let mut all = seen.lock().unwrap();
            all.push(request.clone());
            all.len() - 1
        };
        match what(&request, index) {
            Do::Answer(status, headers, body) => {
                let length = body.len();
                write!(wire, "HTTP/1.1 {status} X\r\ncontent-length: {length}\r\n{headers}\r\n{body}")
            }
            Do::Raw(text) => wire.write_all(text.as_bytes()),
            Do::Lose => Ok(()),
            Do::Hang => {
                hang();
                Ok(())
            }
        }
    };
    let port = listen(move |tcp| {
        if let Err(error) = serve(tcp) {
            super::probe::say(&format!("the vendor stopped: {error:?}"));
        }
    });
    Vendor { port, requests }
}

/// Refuses after the head of a request, and neither reads the rest nor closes.
pub fn hasty_vendor(certificate: Option<&'static Certificate>) -> u16 {
    let serve = move |tcp: TcpStream| -> io::Result<()> {
        let mut wire: Box<dyn Wire> = match certificate {
            Some(certificate) => secured(tcp, certificate),
            None => Box::new(tcp),
        };
        read_to(&mut *wire, b"\r\n\r\n")?;
        wire.write_all(b"HTTP/1.1 401 X\r\ncontent-length: 2\r\n\r\n")?;
        thread::sleep(Duration::from_millis(400));
        wire.write_all(b"{}")?;
        hang();
        Ok(())
    };
    listen(move |tcp| drop(serve(tcp)))
}

// SMTP ------------------------------------------------------------------------------------------

/// What the server does instead of the usual reply.
#[derive(Clone)]
pub enum Say {
    Text(String),
    Close,
    Hang,
}

pub fn say(text: &str) -> Say {
    Say::Text(text.to_owned())
}

type Script = dyn Fn(&str) -> Option<Say> + Send + Sync;

pub struct MailServer {
    pub port: u16,
    commands: Arc<Mutex<Vec<String>>>,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl MailServer {
    /// Commands of all connections; `DOT` for the end of a message.
    pub fn commands(&self) -> Vec<String> {
        self.commands.lock().unwrap().clone()
    }

    /// Messages as they came, with stuffed dots.
    pub fn bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }

    /// Nobody waits for the goodbye, so it can come after the result.
    pub fn wait_for_quit(&self) {
        wait_until("QUIT", || self.commands().iter().any(|one| one == "QUIT"));
    }
}

pub struct Plan {
    pub security: Security,
    pub certificate: &'static Certificate,
    pub extensions: Vec<&'static str>,
    /// Decides on `GREETING`, each command and `DOT`.
    pub script: Box<Script>,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            security: Security::None,
            certificate: &LOCALHOST,
            extensions: vec!["SIZE 1000000", "AUTH PLAIN LOGIN"],
            script: Box::new(|_| None),
        }
    }
}

impl Plan {
    /// Repeats `what` for commands that begin like this.
    pub fn when(start: &'static str, what: Say) -> Self {
        Self { script: Box::new(move |command| command.starts_with(start).then(|| what.clone())), ..Self::default() }
    }
}

pub fn mail_server(plan: Plan) -> MailServer {
    let commands = Arc::new(Mutex::new(Vec::new()));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = (Arc::clone(&commands), Arc::clone(&bodies));
    let port = listen(move |tcp| drop(converse(&plan, tcp, &seen.0, &seen.1)));
    MailServer { port, commands, bodies }
}

fn converse(plan: &Plan, tcp: TcpStream, commands: &Mutex<Vec<String>>, bodies: &Mutex<Vec<String>>) -> io::Result<()> {
    let mut is_secure = plan.security == Security::Tls;
    let spare = tcp.try_clone()?;
    let mut wire: Box<dyn Wire> = if is_secure { secured(tcp, plan.certificate) } else { Box::new(tcp) };
    let mut command = "GREETING".to_owned();
    let mut login_steps = 0;
    loop {
        let mut usual = match command.split([' ', ':']).next().unwrap() {
            "GREETING" => "220 ready".to_owned(),
            "EHLO" => {
                let mut lines = vec!["hello"];
                lines.extend(&plan.extensions);
                if plan.security == Security::Starttls && !is_secure {
                    lines.push("STARTTLS");
                }
                let last = lines.len() - 1;
                let line = |(i, line): (usize, &&str)| format!("250{}{line}", if i < last { '-' } else { ' ' });
                lines.iter().enumerate().map(line).collect::<Vec<_>>().join("\r\n")
            }
            "STARTTLS" => "220 go".to_owned(),
            "AUTH" if command == "AUTH LOGIN" => "334 VXNlcm5hbWU6".to_owned(),
            "AUTH" => "235 2.7.0 welcome".to_owned(),
            "DATA" => "354 go".to_owned(),
            "QUIT" => "221 bye".to_owned(),
            _ => "250 2.0.0 OK".to_owned(),
        };
        if login_steps > 0 {
            login_steps -= 1;
            usual = if login_steps == 1 { "334 UGFzc3dvcmQ6" } else { "235 2.7.0 welcome" }.to_owned();
        }
        if command == "AUTH LOGIN" {
            login_steps = 2;
        }
        let text = match (plan.script)(&command) {
            None => usual,
            Some(Say::Text(text)) => text,
            Some(Say::Close) => return Ok(()),
            Some(Say::Hang) => {
                hang();
                return Ok(());
            }
        };
        wire.write_all(format!("{text}\r\n").as_bytes())?;
        if command == "QUIT" {
            return Ok(());
        }
        if command == "STARTTLS" && text.starts_with("220") {
            wire = secured(spare.try_clone()?, plan.certificate);
            is_secure = true;
        }
        if command == "DATA" && text.starts_with("354") {
            let body = read_to(&mut *wire, b"\r\n.\r\n")?;
            bodies.lock().unwrap().push(format!("{body}\r\n"));
            command = "DOT".to_owned();
        } else {
            command = read_to(&mut *wire, b"\r\n")?;
        }
        commands.lock().unwrap().push(command.clone());
    }
}

// The library -----------------------------------------------------------------------------------

pub fn brevo(url: &str) -> Account {
    Account::brevo("xkeysib-Canary123", "Shop <shop@example.com>").base_url(url)
}

pub fn smtp(port: u16) -> Account {
    Account::smtp("127.0.0.1", port, "Shop <shop@example.com>")
        .security(Security::None)
        .credentials("user", "canary-password")
}

pub fn message() -> Message {
    Message::new("b@example.net", "Hello").text("canary-body")
}

pub fn in_memory(accounts: impl IntoIterator<Item = Account>) -> Options {
    Options::new(accounts).store(MemoryStore::default())
}

pub fn start(options: impl Into<Options>) -> Mailculvert {
    Mailculvert::new(options).unwrap()
}

#[derive(Clone, Default)]
pub struct Recorder(Arc<Mutex<Vec<Event>>>);

impl Recorder {
    pub fn listen(&self, options: Options) -> Options {
        let events = Arc::clone(&self.0);
        options.on_event(move |event| events.lock().unwrap().push(event.clone()))
    }

    pub fn events(&self) -> Vec<Event> {
        self.0.lock().unwrap().clone()
    }

    pub fn kinds(&self) -> Vec<EventKind> {
        self.events().iter().map(|event| event.kind).collect()
    }
}

/// `account outcome` of each attempt.
pub fn outcomes(attempts: &[crate::Attempt]) -> Vec<String> {
    attempts.iter().map(|one| format!("{} {}", one.account, one.outcome)).collect()
}

#[track_caller]
pub fn fails<T: std::fmt::Debug>(result: Result<T, Error>, code: ErrorCode) -> Error {
    let error = result.expect_err("it should fail");
    assert_eq!(error.code(), code, "{error}");
    error
}
