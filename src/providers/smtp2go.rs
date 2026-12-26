use serde_json::Value;

use super::{
    Api, Draft, Header, Reply, as_text, by_status, contains_any, get, items, json_both, list, nameless, object, parse,
    post, probe_failed, text, unreadable,
};
use crate::account::Checked;
use crate::encoding::base64;
use crate::http::Answer;
use crate::message::Letter;
use crate::mime::header_mailbox;
use crate::{Attachment, Outcome};

/// The documented SMTP texts, which the API may repeat:
/// <https://support.smtp2go.com/hc/en-gb/articles/13990494697369>
fn class_of(text: &str, recipients: &[String]) -> Outcome {
    let text = text.to_ascii_lowercase();
    let says = |words: &[&str]| contains_any(&text, words);
    if says(&["monthly email allowance", "allowance is exhausted"]) {
        Outcome::Quota
    } else if says(&["exceeded the allowed sending", "rate limit", "ratelimit", "too many"]) {
        Outcome::Throttled
    } else if says(&["relay access denied", "not allowed to send", "ip allow list"]) {
        Outcome::Auth
    } else if says(&["not verified", "allowed list", "banned list", "allow list"]) {
        Outcome::Unsuitable
    } else if says(&["unroutable domain", "asked not to receive"]) && recipients.len() == 1 {
        // Which of several it is about, nobody says.
        Outcome::Rejected
    } else {
        Outcome::Unsuitable
    }
}

fn files(all: &[Attachment], is_inline: bool) -> Option<Vec<Value>> {
    let files: Vec<_> = all.iter().filter(|file| file.content_id.is_some() == is_inline).collect();
    list(&files, |file| {
        object! {
            // The HTML shows an inline file by its file name.
            "filename": file.content_id.as_deref().unwrap_or(&file.filename),
            "fileblob": base64(&file.content),
            "mimetype": file.content_type.as_str(),
        }
    })
}

pub(super) struct Smtp2go;

impl Api for Smtp2go {
    fn base(&self, _: &Checked) -> &'static str {
        "https://api.smtp2go.com"
    }

    fn sign_in(&self, account: &Checked) -> Header {
        ("x-smtp2go-api-key", account.api_key.clone())
    }

    fn draft(&self, letter: Letter<'_>, _: &Checked) -> Result<Draft, &'static str> {
        let mail = letter.mail;
        let reply_to = mail.reply_to.iter().map(|one| ("Reply-To", header_mailbox(one).replace("\r\n", "")));
        let others = mail.headers.iter().map(|(name, value)| (name.as_str(), value.clone()));
        let headers: Vec<_> = reply_to.chain(others).collect();
        let body = object! {
            "sender": as_text(letter.from),
            "to": list(&mail.to, as_text),
            "cc": list(&mail.cc, as_text),
            "bcc": list(&nameless(&mail.bcc), as_text),
            "subject": mail.subject,
            "text_body": mail.text,
            "html_body": mail.html,
            "custom_headers": list(&headers, |(name, value)| object! {
                "header": *name,
                "value": value.as_str(),
            }),
            "attachments": files(mail.attachments, false),
            "inlines": files(mail.attachments, true),
            // Otherwise the answer leaves out what failed.
            "fastaccept": false,
        };
        Ok(post("/v3/email/send", json_both(), &body))
    }

    /// <https://developers.smtp2go.com/docs/response-codes>. A 200 can report failures.
    fn answer(&self, answer: &Answer, recipients: &[String]) -> Reply {
        let body = parse(answer);
        // The documented errors come with and without `data` around them.
        let data = Some(&body["data"]).filter(|data| data.is_object()).unwrap_or(&body);
        if answer.status == 200 {
            let (Some(succeeded), Some(failed)) = (data["succeeded"].as_i64(), data["failed"].as_i64()) else {
                return unreadable(answer);
            };
            let failures = &data["failures"];
            let has_failed = failed > 0 || !items(failures).is_empty();
            return match (succeeded, has_failed) {
                (1.., false) => {
                    let id = text(&data["email_id"]);
                    Reply::accepted((!id.is_empty()).then(|| id.to_owned()))
                }
                (0, true) => {
                    let said = failures.to_string();
                    Reply::refused(class_of(&said, recipients), format!("HTTP 200 failed: {said}"))
                }
                _ => unreadable(answer),
            };
        }
        let code = text(&data["error_code"]).replace("E_ApiResponseCodes.", "");
        if matches!(answer.status, 401 | 429) || code.is_empty() || !(400..500).contains(&answer.status) {
            return by_status(answer);
        }
        let error = text(&data["error"]);
        let outcome = match code.as_str() {
            "ENDPOINT_PERMISSION_DENIED" => Outcome::Auth,
            "NON_VALIDATING_IN_PAYLOAD" => Outcome::Rejected,
            _ => class_of(error, recipients),
        };
        Reply::refused(outcome, format!("HTTP {} {code}: {error}", answer.status))
    }

    fn probe(&self, _: &Checked) -> Draft {
        Draft { method: "POST", body: Some("{}".to_owned()), ..get("/v3/api_keys/permissions", json_both()) }
    }

    fn probed(&self, answer: &Answer) -> Result<String, String> {
        let data = &parse(answer)["data"];
        if answer.status != 200 || !data.is_array() {
            return probe_failed(answer, text(&data["error"]));
        }
        if items(data).iter().any(|path| text(path).starts_with("/email/")) {
            Ok(String::new())
        } else {
            Err("the key may not send email".to_owned())
        }
    }
}
