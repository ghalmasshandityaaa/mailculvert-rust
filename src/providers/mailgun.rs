use std::fmt::Write;

use super::{Api, Draft, Header, Reply, accepted_as, bare_id, by_status, contains_any, get, parse, probe_failed, text};
use crate::Outcome;
use crate::account::{Checked, Region};
use crate::encoding::base64;
use crate::http::Answer;
use crate::message::Letter;
use crate::mime::push_mime;

pub(super) struct Mailgun;

impl Api for Mailgun {
    fn base(&self, account: &Checked) -> &'static str {
        match account.region {
            Some(Region::Eu) => "https://api.eu.mailgun.net",
            _ => "https://api.mailgun.net",
        }
    }

    fn sign_in(&self, account: &Checked) -> Header {
        ("authorization", format!("Basic {}", base64(format!("api:{}", account.api_key))))
    }

    /// MIME, whose recipients are fields of their own: hidden ones are only there.
    fn draft(&self, letter: Letter<'_>, account: &Checked) -> Result<Draft, &'static str> {
        let boundary = format!("mailculvert-{}", letter.id);
        let mut body = String::new();
        for address in letter.mail.recipients() {
            let _ = write!(body, "--{boundary}\r\nContent-Disposition: form-data; name=\"to\"\r\n\r\n{address}\r\n");
        }
        let _ = write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"message\"; filename=\"message.mime\"\r\n\
             Content-Type: message/rfc822\r\n\r\n"
        );
        push_mime(&mut body, letter);
        let _ = write!(body, "\r\n--{boundary}--\r\n");
        Ok(Draft {
            method: "POST",
            path: format!("/v3/{}/messages.mime", account.domain),
            headers: vec![("content-type", format!("multipart/form-data; boundary={boundary}"))],
            body: Some(body),
        })
    }

    /// <https://documentation.mailgun.com/docs/mailgun/api-reference/send/mailgun>
    fn answer(&self, answer: &Answer, recipients: &[String]) -> Reply {
        let body = parse(answer);
        if answer.status == 200 {
            return accepted_as(bare_id(text(&body["id"])), answer);
        }
        // A 401 is text and not JSON.
        let message = body["message"].as_str();
        let said = message.or(answer.body.as_deref()).unwrap_or("");
        let is_closed = contains_any(said, &["authorized recipients", "not allowed to send"]);
        // The answer does not say which of several it is.
        let is_one_of_many = recipients.len() > 1 && said.contains("'to' parameter is not a valid address");
        let outcome = match answer.status {
            420 | 429 => Outcome::Throttled,
            400 | 403 if is_closed => Outcome::Unsuitable,
            401 | 403 => Outcome::Auth,
            400 if message.is_some() && !is_one_of_many => Outcome::Rejected,
            400 | 404 if message.is_some() => Outcome::Unsuitable,
            _ => return by_status(answer),
        };
        Reply::refused(outcome, format!("HTTP {} {said}", answer.status))
    }

    fn probe(&self, account: &Checked) -> Draft {
        get(format!("/v4/domains/{}", account.domain), Vec::new())
    }

    fn probed(&self, answer: &Answer) -> Result<String, String> {
        let body = parse(answer);
        match (answer.status, text(&body["domain"]["state"])) {
            (200, "active") => Ok(String::new()),
            (200, "unverified") => Ok("the domain is not verified".to_owned()),
            (200, "disabled") => Err("Mailgun has disabled the domain".to_owned()),
            (403, _) => Ok("the key may not read the domain, so nothing more was confirmed".to_owned()),
            _ => {
                let said = body["message"].as_str().or(answer.body.as_deref());
                probe_failed(answer, said.unwrap_or(""))
            }
        }
    }
}
