use serde_json::Value;

use super::{
    Api, Draft, Header, Reply, accepted_as, as_object, by_status, contains_any, disposition, get, header_object, items,
    json_both, list, nameless, object, parse, post, probe_failed, some, text,
};
use crate::Outcome;
use crate::account::{Checked, Region};
use crate::address::domain_of;
use crate::encoding::base64;
use crate::http::Answer;
use crate::message::Letter;

fn errors_of(body: &Value) -> String {
    let texts = items(&body["errors"]).iter().map(|error| text(&error["message"]));
    texts.filter(|text| !text.is_empty()).collect::<Vec<_>>().join("; ")
}

pub(super) struct Sendgrid;

impl Api for Sendgrid {
    fn base(&self, account: &Checked) -> &'static str {
        match account.region {
            Some(Region::Eu) => "https://api.eu.sendgrid.com",
            _ => "https://api.sendgrid.com",
        }
    }

    fn sign_in(&self, account: &Checked) -> Header {
        ("authorization", format!("Bearer {}", account.api_key))
    }

    fn draft(&self, letter: Letter<'_>, _: &Checked) -> Result<Draft, &'static str> {
        let mail = letter.mail;
        if mail.subject.is_empty() {
            return Err("SendGrid needs a subject");
        }
        // The plain text comes first.
        let texts: Vec<_> = [("text/plain", mail.text), ("text/html", mail.html)]
            .into_iter()
            .filter_map(|(kind, content)| Some(object! { "type": kind, "value": some(content?)? }))
            .collect();
        if texts.is_empty() {
            return Err("SendGrid needs a text");
        }
        let is_reserved = |name: &str| ["x-sg-id", "x-sg-eid"].iter().any(|one| name.eq_ignore_ascii_case(one));
        if mail.headers.iter().any(|(name, _)| is_reserved(name)) {
            return Err("SendGrid reserves a header of the message");
        }
        if mail.attachments.iter().any(|file| file.content.is_empty() || file.filename.contains([';', ','])) {
            return Err("SendGrid takes no empty files and no ; or , in their names");
        }
        let mut headers = header_object(letter).unwrap_or_default();
        let message_id = format!("<{}@{}>", letter.id, domain_of(&letter.from.address));
        headers.insert("Message-ID".to_owned(), message_id.into());
        let body = object! {
            "personalizations": vec![object! {
                "to": list(&mail.to, as_object),
                "cc": list(&mail.cc, as_object),
                "bcc": list(&nameless(&mail.bcc), as_object),
            }],
            "from": as_object(letter.from),
            "reply_to": mail.reply_to.as_ref().map(as_object),
            "subject": mail.subject,
            "content": texts,
            "headers": headers,
            "attachments": list(mail.attachments, |file| object! {
                "content": base64(&file.content),
                "type": file.content_type.as_str(),
                "filename": file.filename.as_str(),
                "disposition": disposition(file),
                "content_id": file.content_id.as_deref(),
            }),
        };
        Ok(post("/v3/mail/send", json_both(), &body))
    }

    /// <https://support.sendgrid.com/hc/en-us/articles/18322114821403>
    fn answer(&self, answer: &Answer, _: &[String]) -> Reply {
        if answer.status == 202 {
            return accepted_as(answer.header("x-message-id").unwrap_or(""), answer);
        }
        let said = errors_of(&parse(answer));
        if said.is_empty() {
            return by_status(answer);
        }
        let lower = said.to_ascii_lowercase();
        let outcome = match answer.status {
            400 | 406 => Outcome::Rejected,
            401 if lower.contains("maximum credits exceeded") => Outcome::Quota,
            403 if lower.contains("verified sender identity") => Outcome::Unsuitable,
            403 if contains_any(&lower, &["temporar", "too many bad requests"]) => Outcome::Throttled,
            401 | 403 => Outcome::Auth,
            413 | 451 => Outcome::Unsuitable,
            429 => Outcome::Throttled,
            _ => return by_status(answer),
        };
        Reply::refused(outcome, format!("HTTP {} {said}", answer.status))
    }

    fn probe(&self, _: &Checked) -> Draft {
        get("/v3/scopes", json_both())
    }

    fn probed(&self, answer: &Answer) -> Result<String, String> {
        let body = parse(answer);
        if answer.status != 200 || !body["scopes"].is_array() {
            return probe_failed(answer, &errors_of(&body));
        }
        if items(&body["scopes"]).iter().any(|scope| scope == "mail.send") {
            Ok(String::new())
        } else {
            Err("the key lacks the scope mail.send".to_owned())
        }
    }
}
