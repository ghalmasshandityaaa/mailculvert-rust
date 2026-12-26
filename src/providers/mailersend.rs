use serde_json::Value;

use super::{
    Api, Draft, Header, Reply, as_object, by_status, disposition, get, header_list, items, json_type, list, nameless,
    object, parse, post, probe_failed, text, unreadable,
};
use crate::Outcome;
use crate::account::Checked;
use crate::encoding::base64;
use crate::http::Answer;
use crate::message::Letter;

/// <https://developers.mailersend.com/general>. The code is at the end of a text, as `#MS42207`.
fn class_of(text: &str) -> Outcome {
    let code = text.find("MS4").map_or("", |at| {
        let code = &text[at..];
        let digits = code[2..].bytes().take_while(u8::is_ascii_digit).count();
        &code[..2 + digits]
    });
    match code {
        "MS42903" => Outcome::Throttled,
        "MS42901" | "MS42204" | "MS42222" | "MS42242" => Outcome::Quota,
        "MS40301" | "MS40302" | "MS40303" | "MS40304" | "MS40305" => Outcome::Auth,
        "MS42201" | "MS42202" | "MS42208" | "MS42209" | "MS42211" | "MS42215" | "MS42227" | "MS42228" => {
            Outcome::Rejected
        }
        _ => Outcome::Unsuitable,
    }
}

pub(super) struct Mailersend;

impl Api for Mailersend {
    fn base(&self, _: &Checked) -> &'static str {
        "https://api.mailersend.com"
    }

    fn sign_in(&self, account: &Checked) -> Header {
        ("authorization", format!("Bearer {}", account.api_key))
    }

    fn draft(&self, letter: Letter<'_>, _: &Checked) -> Result<Draft, &'static str> {
        let mail = letter.mail;
        if mail.subject.is_empty() {
            return Err("MailerSend needs a subject");
        }
        let body = object! {
            "from": as_object(letter.from),
            "to": list(&mail.to, as_object),
            "cc": list(&mail.cc, as_object),
            "bcc": list(&nameless(&mail.bcc), as_object),
            "reply_to": mail.reply_to.as_ref().map(as_object),
            "subject": mail.subject,
            "text": mail.text,
            "html": mail.html,
            "attachments": list(mail.attachments, |file| object! {
                "filename": file.filename.as_str(),
                "content": base64(&file.content),
                "disposition": disposition(file),
                "id": file.content_id.as_deref(),
            }),
            "headers": header_list(letter),
        };
        Ok(post("/v1/email", vec![json_type()], &body))
    }

    /// <https://developers.mailersend.com/api/v1/email>. A 202 can mean that nobody gets the message.
    fn answer(&self, answer: &Answer, recipients: &[String]) -> Reply {
        let body = parse(answer);
        if answer.status == 202 {
            let warnings = items(&body["warnings"]);
            if warnings.iter().any(|one| one["type"] == "ALL_SUPPRESSED") {
                let reason = "HTTP 202 ALL_SUPPRESSED: every recipient is on the suppression list";
                return Reply::refused(Outcome::Rejected, reason.to_owned());
            }
            let id = answer.header("x-message-id").unwrap_or("");
            if id.is_empty() {
                return unreadable(answer);
            }
            let suppressed: Vec<_> = warnings
                .iter()
                .filter(|one| one["type"] == "SOME_SUPPRESSED")
                .flat_map(|one| items(&one["recipients"]))
                .map(|one| text(&one["email"]))
                .collect();
            let is_left = |address: &&String| suppressed.iter().any(|one| one.eq_ignore_ascii_case(address));
            let left = recipients.iter().filter(is_left).cloned().collect();
            return Reply::accepted_without(id, left, "SOME_SUPPRESSED");
        }
        let fields: Vec<&Value> = match &body["errors"] {
            Value::Object(fields) => fields.values().collect(),
            _ => Vec::new(),
        };
        let mut errors: Vec<_> = fields.into_iter().flat_map(items).filter_map(Value::as_str).collect();
        let message = text(&body["message"]);
        if errors.is_empty() && message.contains("MS4") {
            errors.push(message);
        }
        let classes: Vec<_> = errors.into_iter().map(|error| (class_of(error), error)).collect();
        let why = classes.iter().find(|(outcome, _)| *outcome != Outcome::Rejected).or(classes.first());
        match why {
            Some((outcome, error)) => Reply::refused(*outcome, format!("HTTP {} {error}", answer.status)),
            // Maintenance.
            None if answer.status == 421 => Reply::refused(Outcome::Transient, "HTTP 421".to_owned()),
            None => by_status(answer),
        }
    }

    fn probe(&self, _: &Checked) -> Draft {
        get("/v1/api-quota", vec![json_type()])
    }

    fn probed(&self, answer: &Answer) -> Result<String, String> {
        let body = parse(answer);
        let message = text(&body["message"]);
        match answer.status {
            200 if body["remaining"].is_i64() && body["quota"].is_i64() => Ok(String::new()),
            403 if message.contains("MS40301") => {
                Ok("the token may not read the quota, so it was not confirmed that it may send".to_owned())
            }
            _ => probe_failed(answer, message),
        }
    }
}
