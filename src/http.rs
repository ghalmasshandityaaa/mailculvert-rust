//! One HTTP/1.1 request on a connection of its own, without redirects and retries.

use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::time::Instant;

use crate::net::{LAST_WORD, Stream, is_loopback};

const MAX_HEAD: u64 = 64 * 1024;
const MAX_BODY: usize = 256 * 1024;

#[derive(Debug)]
pub(crate) struct Request {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Answer {
    pub status: u16,
    /// With names in lower case.
    pub headers: Vec<(String, String)>,
    /// `None` when it broke off or was too large.
    pub body: Option<String>,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(other, _)| other == name);
        found.map(|(_, value)| value.as_str())
    }
}

pub(crate) enum Failure {
    /// The vendor has certainly got nothing.
    NotSent(String),
    /// It may have got everything.
    NoAnswer(String),
}

/// The parts of a URL that this library makes: `https`, or `http` to this machine.
#[derive(Debug, PartialEq)]
pub(crate) struct Url<'a> {
    pub tls: bool,
    /// Host and port as they were written.
    pub authority: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub path: &'a str,
}

impl<'a> Url<'a> {
    pub fn parse(url: &'a str) -> Result<Self, &'static str> {
        let (tls, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
            (Some(rest), _) => (true, rest),
            (_, Some(rest)) => (false, rest),
            _ => return Err("must begin with https://"),
        };
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let is_plain = |byte: u8| byte.is_ascii_graphic() && !b"@\\#\"<>".contains(&byte);
        if !url.bytes().all(is_plain) {
            return Err("has more than a scheme, a host and a path");
        }
        let (host, port) = match authority.strip_prefix('[') {
            Some(rest) => rest.split_once(']').ok_or("has no valid host")?,
            None => authority.split_at(authority.find(':').unwrap_or(authority.len())),
        };
        let is_host = |byte: u8| byte.is_ascii_alphanumeric() || b".-_:".contains(&byte);
        if host.is_empty() || !host.bytes().all(is_host) {
            return Err("has no valid host");
        }
        let port = match port.strip_prefix(':') {
            Some(port) => port.parse().ok().filter(|port| *port > 0).ok_or("has no valid port")?,
            None if port.is_empty() => {
                if tls {
                    443
                } else {
                    80
                }
            }
            None => return Err("has no valid host"),
        };
        if !tls && !is_loopback(host) {
            return Err("must begin with https://");
        }
        Ok(Self { tls, authority, host, port, path })
    }
}

/// The connection is opened first, so that a failure says for certain whether the vendor can have got anything.
pub(crate) fn exchange(request: &Request, deadline: Instant) -> Result<Answer, Failure> {
    let not_sent = |error: io::Error| Failure::NotSent(error.to_string());
    let url = Url::parse(&request.url).map_err(|text| Failure::NotSent(text.to_owned()))?;
    let mut stream = Stream::connect(url.host, url.port, url.tls, Some(b"http/1.1"), deadline).map_err(not_sent)?;
    // Resend refuses requests without a user agent.
    let mut head = format!(
        "{} {} HTTP/1.1\r\nhost: {}\r\nuser-agent: mailculvert-rust\r\nconnection: close\r\n",
        request.method, url.path, url.authority
    );
    for (name, value) in &request.headers {
        head.extend([name, ": ", value, "\r\n"]);
    }
    let body = request.body.as_deref().unwrap_or("");
    if request.body.is_some() {
        head.extend(["content-length: ", &body.len().to_string(), "\r\n"]);
    }
    head.push_str("\r\n");
    let sent = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(body.as_bytes()));
    if sent.is_err() {
        stream.set_deadline(deadline.max(Instant::now() + LAST_WORD));
    }
    // A vendor can answer before it has read everything.
    read_answer(BufReader::new(stream)).map_err(|error| Failure::NoAnswer(sent.err().unwrap_or(error).to_string()))
}

/// An error when not even the status came.
pub(crate) fn read_answer(mut from: impl BufRead) -> io::Result<Answer> {
    let mut head = from.by_ref().take(MAX_HEAD);
    let (status, headers) = loop {
        let (status, headers) = read_head(&mut head)?;
        // 100 and the like come before the answer.
        if status >= 200 {
            break (status, headers);
        }
    };
    let mut answer = Answer { status, headers, body: None };
    answer.body = read_body(&answer, from).ok().map(|body| String::from_utf8_lossy(&body).into_owned());
    Ok(answer)
}

fn malformed() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "the answer is not HTTP")
}

/// Without its end. A line that breaks off is an error.
fn read_line(from: &mut impl BufRead) -> io::Result<String> {
    let mut line = Vec::new();
    from.read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(io::Error::new(ErrorKind::UnexpectedEof, "the answer broke off"));
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

fn read_head(from: &mut impl BufRead) -> io::Result<(u16, Vec<(String, String)>)> {
    let line = read_line(from)?;
    let mut words = line.splitn(3, ' ');
    let is_http = matches!(words.next(), Some("HTTP/1.1" | "HTTP/1.0"));
    let status = words
        .next()
        .filter(|word| is_http && word.len() == 3)
        .and_then(|word| word.parse().ok())
        .filter(|status| (100..600).contains(status))
        .ok_or_else(malformed)?;
    let mut headers = Vec::new();
    loop {
        let line = read_line(from)?;
        if line.is_empty() {
            return Ok((status, headers));
        }
        let (name, value) = line.split_once(':').ok_or_else(malformed)?;
        headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }
}

fn read_body(answer: &Answer, mut from: impl BufRead) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    if matches!(answer.status, 204 | 304) {
        return Ok(body);
    }
    if let Some(encoding) = answer.header("transfer-encoding") {
        if !encoding.eq_ignore_ascii_case("chunked") {
            return Err(malformed());
        }
        loop {
            let line = read_line(&mut from.by_ref().take(MAX_HEAD))?;
            let size = line.split(';').next().unwrap_or("").trim();
            match usize::from_str_radix(size, 16).map_err(|_| malformed())? {
                0 => return Ok(body),
                size => push_exactly(&mut body, size, &mut from)?,
            }
            if !read_line(&mut from.by_ref().take(2))?.is_empty() {
                return Err(malformed());
            }
        }
    }
    if let Some(length) = answer.header("content-length") {
        push_exactly(&mut body, length.parse().map_err(|_| malformed())?, &mut from)?;
        return Ok(body);
    }
    from.take(MAX_BODY as u64 + 1).read_to_end(&mut body)?;
    if body.len() > MAX_BODY { Err(malformed()) } else { Ok(body) }
}

fn push_exactly(body: &mut Vec<u8>, size: usize, from: &mut impl BufRead) -> io::Result<()> {
    if size > MAX_BODY - body.len() {
        return Err(malformed());
    }
    let start = body.len();
    body.resize(start + size, 0);
    from.read_exact(&mut body[start..])
}
