use std::borrow::Cow;
use std::fmt::Write;

use crate::Attachment;
use crate::address::{Mailbox, domain_of};
use crate::encoding::{base64, push_base64};
use crate::message::Letter;
use crate::time::mail_date;

/// RFC 2047 section 2: no line with an encoded word is longer.
const LINE: usize = 76;
/// Bytes per encoded word, so that the first one also fits behind `Reply-To: `.
const WORD: usize = 39;
/// Bytes per line of a base64 body.
const BODY_LINE: usize = LINE / 4 * 3;

/// Appends the whole message in ASCII. `Bcc` is never in it.
pub(crate) fn push_mime(out: &mut String, letter: Letter<'_>) {
    let Letter { mail, from, id, date } = letter;
    let _ = write!(out, "Date: {}\r\nMessage-ID: <{id}@{}>\r\n", mail_date(date), domain_of(&from.address));
    let lists = [
        ("From", std::slice::from_ref(from)),
        ("Reply-To", mail.reply_to.as_slice()),
        ("To", &mail.to),
        ("Cc", &mail.cc),
    ];
    for (name, list) in lists.into_iter().filter(|(_, list)| !list.is_empty()) {
        let mailboxes: Vec<_> = list.iter().map(header_mailbox).collect();
        let _ = write!(out, "{name}: {}\r\n", mailboxes.join(",\r\n "));
    }
    if must_encode(mail.subject) {
        let _ = write!(out, "Subject: {}\r\n", encoded_words(mail.subject));
    } else {
        push_folded(out, "Subject", mail.subject);
    }
    for (name, value) in mail.headers {
        push_folded(out, name, value);
    }
    out.push_str("MIME-Version: 1.0\r\n");
    push_content(out, letter);
}

// Header ----------------------------------------------------------------------------------------

/// A mailbox as a header field has it.
pub(crate) fn header_mailbox(Mailbox { name, address }: &Mailbox) -> String {
    if name.is_empty() {
        address.clone()
    } else if must_encode(name) || name.len() > 60 {
        format!("{}\r\n <{address}>", encoded_words(name))
    } else {
        format!("{} <{address}>", quoted(name))
    }
}

pub(crate) fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Also what a reader would not give back as it was.
fn must_encode(text: &str) -> bool {
    !text.bytes().all(|byte| matches!(byte, b' '..=b'~'))
        || text.contains("=?")
        || text.starts_with(' ')
        || text.ends_with(' ')
}

fn encoded_words(text: &str) -> String {
    let mut words = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(WORD);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (word, others) = rest.split_at(end);
        if !words.is_empty() {
            words.push_str("\r\n ");
        }
        let _ = write!(words, "=?UTF-8?B?{}?=", base64(word));
        rest = others;
    }
    words
}

/// Breaks lines in front of a space, which stays.
fn push_folded(out: &mut String, name: &str, value: &str) {
    let mut line = name.len() + 1;
    let mut is_breakable = false;
    out.push_str(name);
    out.push(':');
    for word in value.split(' ') {
        if is_breakable && !word.is_empty() && line + 1 + word.len() > LINE {
            out.push_str("\r\n");
            line = 0;
            is_breakable = false;
        }
        out.push(' ');
        out.push_str(word);
        line += 1 + word.len();
        is_breakable |= !word.is_empty();
    }
    out.push_str("\r\n");
}

// Content ---------------------------------------------------------------------------------------

/// The header fields of the content, an empty line and the body.
fn push_content(out: &mut String, letter: Letter<'_>) {
    let mail = letter.mail;
    let (inline, others): (Vec<_>, Vec<_>) = mail.attachments.iter().partition(|file| file.content_id.is_some());
    let has_both = mail.text.is_some() && mail.html.is_some();
    let kinds = [("mixed", !others.is_empty()), ("related", !inline.is_empty()), ("alternative", has_both)];
    // Each multipart begins with the next one, or with the text.
    for (kind, _) in kinds.iter().filter(|(_, is_needed)| *is_needed) {
        let _ = write!(out, "Content-Type: multipart/{kind};\r\n ");
        if *kind == "related" {
            let root = match (has_both, mail.text) {
                (true, _) => "multipart/alternative",
                (false, Some(_)) => "text/plain",
                (false, None) => "text/html",
            };
            let _ = write!(out, "type=\"{root}\";\r\n ");
        }
        let _ = write!(out, "boundary=\"{kind}-{0}\"\r\n\r\n--{kind}-{0}\r\n", letter.id);
    }
    if let Some(text) = mail.text {
        push_text(out, "plain", text);
    }
    if has_both {
        push_boundary(out, "alternative", letter.id, "");
    }
    if let Some(html) = mail.html {
        push_text(out, "html", html);
    }
    if has_both {
        push_boundary(out, "alternative", letter.id, "--");
    }
    for (kind, files) in [("related", inline), ("mixed", others)] {
        for file in &files {
            push_boundary(out, kind, letter.id, "");
            push_file(out, file);
        }
        if !files.is_empty() {
            push_boundary(out, kind, letter.id, "--");
        }
    }
}

/// No part can contain it: every body is base64, which has no hyphen.
fn push_boundary(out: &mut String, kind: &str, id: &str, end: &str) {
    let _ = write!(out, "--{kind}-{id}{end}\r\n");
}

fn push_text(out: &mut String, kind: &str, text: &str) {
    let _ = write!(out, "Content-Type: text/{kind}; charset=utf-8\r\n");
    push_body(out, with_crlf(text).as_bytes());
}

/// RFC 2045 section 6.8: lines of text end with CRLF before they are encoded.
fn with_crlf(text: &str) -> Cow<'_, str> {
    if !text.contains(['\r', '\n']) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n"))
}

fn push_file(out: &mut String, file: &Attachment) {
    let kind = if file.content_id.is_some() { "inline" } else { "attachment" };
    let name = if file.filename.is_ascii() {
        format!("filename={}", quoted(&file.filename))
    } else {
        format!("filename*=UTF-8''{}", percent_encoded(&file.filename))
    };
    let _ = write!(out, "Content-Type: {}\r\nContent-Disposition: {kind};\r\n {name}\r\n", file.content_type);
    if let Some(id) = &file.content_id {
        let _ = write!(out, "Content-ID: <{id}>\r\n");
    }
    push_body(out, &file.content);
}

/// RFC 2231 section 7. Only letters, digits, `-`, `.` and `_` stay.
fn percent_encoded(text: &str) -> String {
    text.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"-._".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}

fn push_body(out: &mut String, bytes: &[u8]) {
    out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
    out.reserve(bytes.len().div_ceil(BODY_LINE) * (LINE + 2));
    for line in bytes.chunks(BODY_LINE) {
        push_base64(out, line);
        out.push_str("\r\n");
    }
}
