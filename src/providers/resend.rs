use super::{
    Api, Draft, Header, Reply, accepted_as, as_text, by_status, get, header_object, json_type, list, nameless, object,
    parse, post, probe_failed, text,
};
use crate::Outcome;
use crate::account::Checked;
use crate::encoding::base64;
use crate::http::Answer;
use crate::message::Letter;

pub(super) struct Resend;

impl Api for Resend {
    fn base(&self, _: &Checked) -> &'static str {
        "https://api.resend.com"
    }

    fn sign_in(&self, account: &Checked) -> Header {
        ("authorization", format!("Bearer {}", account.api_key))
    }

    fn draft(&self, letter: Letter<'_>, _: &Checked) -> Result<Draft, &'static str> {
        let mail = letter.mail;
        let body = object! {
            "from": as_text(letter.from),
            "to": list(&mail.to, as_text),
            "cc": list(&mail.cc, as_text),
            "bcc": list(&nameless(&mail.bcc), as_text),
            "reply_to": list(mail.reply_to.as_slice(), as_text),
            "subject": mail.subject,
            "text": mail.text,
            "html": mail.html,
            "headers": header_object(letter),
            "attachments": list(mail.attachments, |file| object! {
                "filename": file.filename.as_str(),
                "content": base64(&file.content),
                "content_type": file.content_type.as_str(),
                "content_id": file.content_id.as_deref(),
            }),
        };
        let headers = vec![json_type(), ("idempotency-key", letter.id.to_owned())];
        Ok(post("/emails", headers, &body))
    }

    /// <https://resend.com/docs/api-reference/errors>
    fn answer(&self, answer: &Answer, _: &[String]) -> Reply {
        let body = parse(answer);
        if answer.status == 200 {
            return accepted_as(text(&body["id"]), answer);
        }
        let (name, message) = (text(&body["name"]), text(&body["message"]));
        let outcome = match (answer.status, name) {
            (429, "daily_quota_exceeded" | "monthly_quota_exceeded") => Outcome::Quota,
            (429, "rate_limit_exceeded") => Outcome::Throttled,
            (400, "validation_error") if message.contains("API key is invalid") => Outcome::Auth,
            (400, "validation_error" | "invalid_idempotency_key") => Outcome::Rejected,
            (401, "validation_error") => Outcome::Auth,
            (401 | 403, "missing_api_key" | "restricted_api_key" | "suspended_api_key" | "invalid_permission") => {
                Outcome::Auth
            }
            // The domain is not verified, or the account may write to its owner only.
            (403, "validation_error") | (422, "invalid_attachment") => Outcome::Unsuitable,
            (409, "concurrent_idempotent_requests") => Outcome::Transient,
            // An earlier request had this key and may have been accepted.
            (409, "invalid_idempotent_request") => Outcome::Unclear,
            (
                422,
                "validation_error" | "invalid_parameter" | "missing_required_field" | "missing_required_parameter",
            ) => Outcome::Rejected,
            _ => return by_status(answer),
        };
        Reply::refused(outcome, format!("HTTP {} {name}: {message}", answer.status))
    }

    fn probe(&self, _: &Checked) -> Draft {
        get("/domains?limit=1", vec![json_type()])
    }

    fn probed(&self, answer: &Answer) -> Result<String, String> {
        let body = parse(answer);
        match (answer.status, text(&body["name"])) {
            (200, _) => Ok(String::new()),
            (401, "restricted_api_key") => Ok("the key may only send, so nothing more was confirmed".to_owned()),
            _ => probe_failed(answer, text(&body["message"])),
        }
    }
}
