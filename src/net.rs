//! Blocking connections that end in time, with and without TLS.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore};

/// For the name, TCP and TLS together. A port that a host blocks must leave time for the next account.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// After this long without progress in writing it looks whether the other side has said something.
const STALL: Duration = Duration::from_millis(100);

/// Windows goes on with a call that has timed out: its bytes are sent all the same, and once more when it is repeated.
/// So the time limits of the system are not used there.
const IS_POLLED: bool = cfg!(windows);

/// For an answer that has arrived when the time is over.
pub(crate) const LAST_WORD: Duration = Duration::from_millis(100);

pub(crate) fn is_loopback(host: &str) -> bool {
    match host.parse() {
        Ok(IpAddr::V4(address)) => address.is_loopback(),
        Ok(IpAddr::V6(address)) => address.is_loopback(),
        Err(_) => host == "localhost",
    }
}

fn too_late() -> io::Error {
    io::Error::new(ErrorKind::TimedOut, "no answer in time")
}

pub(crate) fn left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() { Err(too_late()) } else { Ok(left) }
}

/// Runs `work` on a thread of its own and waits for it until `deadline`. For calls that cannot be told
/// when to end; one that is late goes on by itself, and nobody hears of its result.
pub(crate) fn within<T: Send + 'static>(deadline: Instant, work: impl FnOnce() -> T + Send + 'static) -> io::Result<T> {
    left(deadline)?;
    let (give, take) = sync_channel(1);
    thread::Builder::new().name("mailculvert".to_owned()).spawn(move || give.send(work()))?;
    take.recv_timeout(left(deadline)?).map_err(|error| match error {
        RecvTimeoutError::Timeout => too_late(),
        RecvTimeoutError::Disconnected => io::Error::other("it panicked"),
    })
}

/// A connection on which every operation ends at `deadline`.
pub(crate) struct Stream {
    tcp: Timed,
    tls: Option<Box<ClientConnection>>,
}

impl Stream {
    /// Opens a new connection. With TLS the certificate has been checked. `alpn` is the protocol inside of TLS.
    pub fn connect(host: &str, port: u16, tls: bool, alpn: Option<&[u8]>, deadline: Instant) -> io::Result<Self> {
        let soon = deadline.min(Instant::now() + CONNECT_TIMEOUT);
        let name = host.to_owned();
        let addresses: Vec<_> = within(soon, move || (name, port).to_socket_addrs())??.collect();
        let tcp = connect_first(&addresses, soon)?;
        // The final dot of a message follows it by itself and must not wait for the other side to confirm that.
        tcp.set_nodelay(true)?;
        let mut stream = Self { tcp: Timed { tcp, deadline: soon }, tls: None };
        if tls {
            stream.start_tls(host, alpn)?;
        }
        stream.set_deadline(deadline);
        Ok(stream)
    }

    pub fn set_deadline(&mut self, deadline: Instant) {
        self.tcp.deadline = deadline;
    }

    /// Goes on with TLS on an open connection.
    pub fn start_tls(&mut self, host: &str, alpn: Option<&[u8]>) -> io::Result<()> {
        let name = ServerName::try_from(host.to_owned()).map_err(io::Error::other)?;
        let alpn = alpn.map(<[u8]>::to_vec).into_iter().collect();
        let mut tls = ClientConnection::new_with_alpn(config(), name, alpn).map_err(io::Error::other)?;
        tls.complete_io(&mut self.tcp)?;
        self.tls = Some(Box::new(tls));
        Ok(())
    }

    /// Ends early with an error when the other side takes no more and has said something already: who refuses a
    /// large message at its begin need not read the rest, and the time is needed for the next account.
    pub fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let deadline = self.tcp.deadline;
        let written = self.write_until(deadline, bytes);
        self.tcp.deadline = deadline;
        written
    }

    fn write_until(&mut self, deadline: Instant, mut bytes: &[u8]) -> io::Result<()> {
        loop {
            self.tcp.deadline = deadline.min(Instant::now() + STALL);
            match self.write_some(&mut bytes) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(error) => {
                    let is_slow = error.kind() == ErrorKind::TimedOut && Instant::now() < deadline;
                    if !is_slow || self.has_arrived() {
                        return Err(error);
                    }
                }
            }
        }
    }

    /// One step. `false` when nothing was left to write.
    fn write_some(&mut self, bytes: &mut &[u8]) -> io::Result<bool> {
        let written = match &mut self.tls {
            None if bytes.is_empty() => return Ok(false),
            None => {
                let written = self.tcp.write(bytes)?;
                *bytes = &bytes[written..];
                written
            }
            Some(tls) => {
                // What a step could not write waits in `tls`.
                if !tls.wants_write() {
                    if bytes.is_empty() {
                        return Ok(false);
                    }
                    let taken = tls.writer().write(bytes)?;
                    *bytes = &bytes[taken..];
                }
                tls.write_tls(&mut self.tcp)?
            }
        };
        if written == 0 { Err(ErrorKind::WriteZero.into()) } else { Ok(true) }
    }

    /// Whether there is something to read, or nothing will come anymore. Changes the deadline.
    fn has_arrived(&mut self) -> bool {
        self.tcp.deadline = Instant::now() + Duration::from_millis(10);
        let is_silent = |error: io::Error| error.kind() == ErrorKind::TimedOut;
        let Some(tls) = &mut self.tls else {
            let seen = self.tcp.run(TcpStream::set_read_timeout, |tcp| tcp.peek(&mut [0]));
            return !seen.is_err_and(is_silent);
        };
        // TLS has messages of its own, such as tickets, which are no answer.
        loop {
            match tls.read_tls(&mut self.tcp) {
                Ok(1..) => {}
                Ok(0) => return true,
                Err(error) => return !is_silent(error),
            }
            match tls.process_new_packets() {
                Ok(state) if state.plaintext_bytes_to_read() == 0 && !state.peer_has_closed() => {}
                _ => return true,
            }
        }
    }
}

/// Each address gets its share of the time, so that a dead one leaves some for the others.
fn connect_first(addresses: &[SocketAddr], deadline: Instant) -> io::Result<TcpStream> {
    let mut last = io::Error::new(ErrorKind::NotFound, "the host has no address");
    for (i, address) in addresses.iter().enumerate() {
        let share = left(deadline)? / (addresses.len() - i) as u32;
        match TcpStream::connect_timeout(address, share.max(Duration::from_millis(1))) {
            Ok(tcp) => {
                tcp.set_nonblocking(IS_POLLED)?;
                return Ok(tcp);
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let make = || {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[cfg(test)]
        roots.add_parsable_certificates(crate::tests::support::trusted());
        // It is deprecated because it has no key exchange against quantum computers. The provider that has one needs
        // more than a C compiler.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring supports TLS 1.2 and 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(config)
    };
    CONFIG.get_or_init(make).clone()
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(tls) = &mut self.tls else {
            return self.tcp.read(buffer);
        };
        loop {
            match tls.reader().read(buffer) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                done => return done,
            }
            // It must not write what is left of a message: nobody may take it anymore.
            tls.read_tls(&mut self.tcp)?;
            tls.process_new_packets().map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
        }
    }
}

struct Timed {
    tcp: TcpStream,
    deadline: Instant,
}

impl Timed {
    fn run(
        &mut self,
        limit: fn(&TcpStream, Option<Duration>) -> io::Result<()>,
        mut work: impl FnMut(&mut TcpStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        let begin = Instant::now();
        loop {
            let left = left(self.deadline)?;
            if !IS_POLLED {
                limit(&self.tcp, Some(left))?;
            }
            match work(&mut self.tcp) {
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                // Which of the two it is depends on the system. The loop sees that the time is over.
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if IS_POLLED {
                        // Makes a wait longer by a tenth at most, or by a millisecond.
                        let pause = begin.elapsed() / 10;
                        thread::sleep(pause.clamp(Duration::from_millis(1), Duration::from_millis(20)).min(left));
                    }
                }
                done => return done,
            }
        }
    }
}

impl Read for Timed {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.run(TcpStream::set_read_timeout, |tcp| tcp.read(buffer))
    }
}

impl Write for Timed {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.run(TcpStream::set_write_timeout, |tcp| tcp.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
