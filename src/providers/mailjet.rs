use serde_json::Value;

use super::{
    Api, Draft, Header, Reply, accepted_as, by_status, get, header_object, items, json_type, list, nameless, object,
    parse, post, probe_failed, some, text, unreadable,
};
use crate::account::Checked;
use crate::address::Mailbox;
use crate::encoding::base64;
use crate::http::Answer;
use crate::message::Letter;
use crate::{Attachment, Outcome};

fn mailbox(Mailbox { name, address }: &Mailbox) -> Value {
    object! { "Email": address.as_str(), "Name": some(name) }
}

fn files(all: &[Attachment], is_inline: bool) -> Option<Vec<Value>> {
    let files: Vec<_> = all.iter().filter(|file| file.content_id.is_some() == is_inline).collect();
    list(&files, |file| {
        object! {
            "ContentType": file.content_type.as_str(),
            "Filename": file.filename.as_str(),
            "Base64Content": base64(&file.content),
            "ContentID": file.content_id.as_deref(),
        }
    })
}

/// <https://dev.mailjet.com/docs/email-api/send-api-v31/send-api-errors>
fn class_of(status: u16, code: &str) -> Outcome {
    match code {
        "mj-0001" | "mj-0015" => Outcome::Auth,
        "send-0006" | "send-0007" | "send-0008" => Outcome::Unsuitable,
        "mj-0002" | "mj-0003" | "mj-0004" | "mj-0005" | "mj-0007" | "mj-0012" | "mj-0013" | "send-0003"
        | "send-0004" | "send-0010" | "send-0012" | "send-0016" => Outcome::Rejected,
        _ if matches!(status, 401 | 403) => Outcome::Auth,
        _ => Outcome::Unsuitable,
    }
}

/// A whole number of 64 bits, or a text.
fn id_of(value: &Value) -> String {
    value.as_u64().map_or_else(|| text(value).to_owned(), |id| id.to_string())
}

pub(super) struct Mailjet;

impl Api for Mailjet {
    fn base(&self, _: &Checked) -> &'static str {
        "https://api.mailjet.com"
    }

    fn sign_in(&self, account: &Checked) -> Header {
        let pair = format!("{}:{}", account.api_key, account.secret_key);
        ("authorization", format!("Basic {}", base64(pair)))
    }

    fn draft(&self, letter: Letter<'_>, _: &Checked) -> Result<Draft, &'static str> {
        let mail = letter.mail;
        let message = object! {
            "From": mailbox(letter.from),
            "To": list(&mail.to, mailbox),
            "Cc": list(&mail.cc, mailbox),
            "Bcc": list(&nameless(&mail.bcc), mailbox),
            "ReplyTo": mail.reply_to.as_ref().map(mailbox),
            "Subject": mail.subject,
            "TextPart": mail.text,
            "HTMLPart": mail.html,
            "Headers": header_object(letter),
            "InlinedAttachments": files(mail.attachments, true),
            "Attachments": files(mail.attachments, false),
        };
        Ok(post("/v3.1/send", vec![json_type()], &object! { "Messages": vec![message] }))
    }

    /// Every entry is read, whatever the status: an error can hold messages that were sent.
    fn answer(&self, answer: &Answer, recipients: &[String]) -> Reply {
        let body = parse(answer);
        let all = items(&body["Messages"]);
        let sent: Vec<_> = all.iter().filter(|one| one["Status"] == "success").collect();
        // An error of the whole request has its fields at the top.
        let errors = all.iter().flat_map(|one| items(&one["Errors"])).chain([&body]);
        let errors: Vec<_> = errors
            .filter(|error| !text(&error["ErrorCode"]).is_empty())
            .map(|error| {
                let code = text(&error["ErrorCode"]);
                let reason = format!("HTTP {} {code}: {}", answer.status, text(&error["ErrorMessage"]));
                (class_of(answer.status, code), reason)
            })
            .collect();
        // A reason that does not end the message wins over one that does.
        let why = errors.iter().find(|(outcome, _)| *outcome != Outcome::Rejected).or(errors.first());
        if !sent.is_empty() {
            let listed: Vec<_> =
                sent.iter().flat_map(|one| ["To", "Cc", "Bcc"].map(|field| items(&one[field]))).flatten().collect();
            let ids = listed.iter().map(|one| id_of(&one["MessageID"]));
            let id = ids.into_iter().find(|id| !id.is_empty()).unwrap_or_default();
            if answer.status == 200 && sent.len() == all.len() {
                return accepted_as(&id, answer);
            }
            let is_listed =
                |address: &&String| listed.iter().any(|one| text(&one["Email"]).eq_ignore_ascii_case(address));
            let left: Vec<_> = recipients.iter().filter(|one| !is_listed(one)).cloned().collect();
            // It says "sent" and names nobody whom we know.
            if left.len() == recipients.len() {
                return unreadable(answer);
            }
            return Reply::accepted_without(&id, left, why.map_or("not sent", |(_, reason)| reason));
        }
        match (answer.status, why) {
            (429, _) => {
                let reason = format!("HTTP 429 {}", text(&body["ErrorMessage"]));
                Reply::refused(Outcome::Throttled, reason)
            }
            (200 | 400..=499, Some((outcome, reason))) => Reply::refused(*outcome, reason.clone()),
            _ => by_status(answer),
        }
    }

    fn probe(&self, _: &Checked) -> Draft {
        get("/v3/REST/sender", vec![json_type()])
    }

    fn probed(&self, answer: &Answer) -> Result<String, String> {
        let body = parse(answer);
        if answer.status == 200 && body["Data"].is_array() {
            return Ok(String::new());
        }
        probe_failed(answer, text(&body["ErrorMessage"]))
    }
}
