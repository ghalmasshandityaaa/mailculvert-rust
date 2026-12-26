use super::{
    Api, Draft, Header, Reply, accepted_as, as_object, bare_id, by_status, get, header_object, json_both, list,
    nameless, object, parse, post, probe_failed, seconds, text,
};
use crate::Outcome;
use crate::account::Checked;
use crate::encoding::base64;
use crate::http::Answer;
use crate::message::Letter;

/// Brevo refuses other files as a wrong parameter, which would end the message for every account.
const EXTENSIONS: [&str; 53] = [
    "xlsx", "xls", "ods", "docx", "docm", "doc", "csv", "pdf", "txt", "gif", "jpg", "jpeg", "png", "tif", "tiff",
    "rtf", "bmp", "cgm", "css", "shtml", "html", "htm", "zip", "xml", "ppt", "pptx", "tar", "ez", "ics", "mobi", "msg",
    "pub", "eps", "odt", "mp3", "m4a", "m4v", "wma", "ogg", "flac", "wav", "aif", "aifc", "aiff", "mp4", "mov", "avi",
    "mkv", "mpeg", "mpg", "wmv", "pkpass", "xlsm",
];
const MAX_NAME: usize = 70;

fn takes_file(filename: &str) -> bool {
    let Some((_, extension)) = filename.rsplit_once('.') else {
        return false;
    };
    EXTENSIONS.iter().any(|one| extension.eq_ignore_ascii_case(one))
}

pub(super) struct Brevo;

impl Api for Brevo {
    fn base(&self, _: &Checked) -> &'static str {
        "https://api.brevo.com"
    }

    fn sign_in(&self, account: &Checked) -> Header {
        ("api-key", account.api_key.clone())
    }

    fn draft(&self, letter: Letter<'_>, _: &Checked) -> Result<Draft, &'static str> {
        let mail = letter.mail;
        let mut named = [letter.from].into_iter().chain(&mail.to).chain(&mail.cc).chain(&mail.reply_to);
        if named.any(|mailbox| mailbox.name.chars().count() > MAX_NAME) {
            return Err("Brevo takes names of at most 70 characters");
        }
        if mail.attachments.iter().any(|file| file.content_id.is_some()) {
            return Err("Brevo takes no inline files");
        }
        if !mail.attachments.iter().all(|file| takes_file(&file.filename)) {
            return Err("Brevo does not take a file with this extension");
        }
        // They tell Brevo how to send.
        let is_reserved = |name: &str| ["sender.ip", "idempotencykey"].iter().any(|one| name.eq_ignore_ascii_case(one));
        if mail.headers.iter().any(|(name, _)| is_reserved(name)) {
            return Err("Brevo reserves a header of the message");
        }
        let body = object! {
            "sender": as_object(letter.from),
            "to": list(&mail.to, as_object),
            "cc": list(&mail.cc, as_object),
            "bcc": list(&nameless(&mail.bcc), as_object),
            "replyTo": mail.reply_to.as_ref().map(as_object),
            "subject": mail.subject,
            "textContent": mail.text,
            "htmlContent": mail.html,
            "attachment": list(mail.attachments, |file| object! {
                "name": file.filename.as_str(),
                "content": base64(&file.content),
            }),
            "headers": header_object(letter),
        };
        Ok(post("/v3/smtp/email", json_both(), &body))
    }

    /// <https://developers.brevo.com/docs/how-it-works>,
    /// <https://developers.brevo.com/reference/send-transac-email>
    fn answer(&self, answer: &Answer, _: &[String]) -> Reply {
        let body = parse(answer);
        let (code, message) = (text(&body["code"]), text(&body["message"]));
        if answer.status == 201 {
            return accepted_as(bare_id(text(&body["messageId"])), answer);
        }
        let said = |outcome| Reply::refused(outcome, format!("HTTP {} {code}: {message}", answer.status));
        if answer.status == 429 {
            return Reply { retry_after: seconds(answer.header("x-sib-ratelimit-reset")), ..said(Outcome::Throttled) };
        }
        if code.is_empty() || !(400..500).contains(&answer.status) {
            return by_status(answer);
        }
        said(match code {
            "unauthorized"
            | "api-key not found"
            | "Authentication failed"
            | "permission_denied"
            | "account_under_validation" => Outcome::Auth,
            "not_enough_credits" | "Insufficient credits" => Outcome::Quota,
            "duplicate_request" => Outcome::Throttled,
            // An earlier request may have been accepted.
            "Request already processed" => Outcome::Unclear,
            "invalid_parameter" | "missing_parameter" | "out_of_range" | "bad_request"
                if !message.to_ascii_lowercase().contains("sender") =>
            {
                Outcome::Rejected
            }
            _ => Outcome::Unsuitable,
        })
    }

    fn probe(&self, _: &Checked) -> Draft {
        get("/v3/account", json_both())
    }

    fn probed(&self, answer: &Answer) -> Result<String, String> {
        let body = parse(answer);
        if answer.status == 200 && body["plan"].is_array() {
            return Ok(String::new());
        }
        probe_failed(answer, text(&body["message"]))
    }
}
