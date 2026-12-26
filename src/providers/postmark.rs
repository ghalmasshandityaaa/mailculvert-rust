use super::{
    Api, Draft, Header, Reply, accepted_as, as_text, by_status, get, json_both, list, nameless, object, parse, post,
    probe_failed, text, unreadable,
};
use crate::Outcome;
use crate::account::Checked;
use crate::address::Mailbox;
use crate::encoding::base64;
use crate::http::Answer;
use crate::message::Letter;

const MAX_PART: usize = 5_000_000;
const MAX_SUBJECT: usize = 2000;

/// Whether the text about inactive recipients names this address.
fn names(text: &str, address: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || ",:;<>()'\"".contains(c))
        .any(|word| word.trim_end_matches('.').eq_ignore_ascii_case(address))
}

fn joined(all: &[Mailbox]) -> Option<String> {
    let texts: Vec<_> = all.iter().map(as_text).collect();
    (!texts.is_empty()).then(|| texts.iter().map(text).collect::<Vec<_>>().join(", "))
}

pub(super) struct Postmark;

impl Api for Postmark {
    fn base(&self, _: &Checked) -> &'static str {
        "https://api.postmarkapp.com"
    }

    fn sign_in(&self, account: &Checked) -> Header {
        ("x-postmark-server-token", account.api_key.clone())
    }

    fn draft(&self, letter: Letter<'_>, _: &Checked) -> Result<Draft, &'static str> {
        let mail = letter.mail;
        let is_long = |part: Option<&str>| part.is_some_and(|part| part.len() > MAX_PART);
        if mail.subject.chars().count() > MAX_SUBJECT || is_long(mail.text) || is_long(mail.html) {
            return Err("the subject or the text is too long for Postmark");
        }
        let body = object! {
            "From": as_text(letter.from),
            "To": joined(&mail.to),
            "Cc": joined(&mail.cc),
            "Bcc": joined(&nameless(&mail.bcc)),
            "ReplyTo": mail.reply_to.as_ref().map(as_text),
            "Subject": mail.subject,
            "TextBody": mail.text,
            "HtmlBody": mail.html,
            "Headers": list(mail.headers, |(name, value)| object! {
                "Name": name.as_str(),
                "Value": value.as_str(),
            }),
            "Attachments": list(mail.attachments, |file| object! {
                "Name": file.filename.as_str(),
                "Content": base64(&file.content),
                "ContentType": file.content_type.as_str(),
                "ContentID": file.content_id.as_ref().map(|id| format!("cid:{id}")),
            }),
            "MessageStream": "outbound",
        };
        Ok(post("/email", json_both(), &body))
    }

    /// <https://postmarkapp.com/developer/api/overview>
    fn answer(&self, answer: &Answer, recipients: &[String]) -> Reply {
        let body = parse(answer);
        let code = body["ErrorCode"].as_i64();
        let message = text(&body["Message"]);
        if answer.status == 200 && code == Some(0) {
            let id = text(&body["MessageID"]);
            if id.is_empty() || !message.contains("inactive addresses") {
                return accepted_as(id, answer);
            }
            let left: Vec<_> = recipients.iter().filter(|one| names(message, one)).cloned().collect();
            // Somebody is left out, and nobody can tell who.
            if left.is_empty() {
                return unreadable(answer);
            }
            return Reply::accepted_without(id, left, "inactive");
        }
        let (Some(code), false) = (code, matches!(answer.status, 413 | 415 | 429)) else {
            return by_status(answer);
        };
        let outcome = match code {
            10 | 422 | 1480 => Outcome::Auth,
            100 => Outcome::Transient,
            300 | 402 | 403 | 410 => Outcome::Rejected,
            // Nothing was sent to anybody. Without the inactive ones another account may send it.
            406 if recipients.len() == 1 || recipients.iter().all(|one| names(message, one)) => Outcome::Rejected,
            // Also a file type, an account that is not approved, a stream.
            406 | 411 | 412 | 413 | 1235 | 1236 => Outcome::Unsuitable,
            _ => return by_status(answer),
        };
        Reply::refused(outcome, format!("HTTP {} {code}: {message}", answer.status))
    }

    fn probe(&self, _: &Checked) -> Draft {
        get("/server", json_both())
    }

    fn probed(&self, answer: &Answer) -> Result<String, String> {
        let body = parse(answer);
        if answer.status != 200 || !body["SmtpApiActivated"].is_boolean() {
            return probe_failed(answer, text(&body["Message"]));
        }
        let is_sandbox = body["DeliveryType"] == "Sandbox";
        Ok(if is_sandbox { "this is a sandbox server, it delivers nothing" } else { "" }.to_owned())
    }
}
