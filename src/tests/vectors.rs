//! Runs every file of `conformance/`, whose README says what each field means.

use std::fmt;
use std::io::Cursor;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, MapAccess, Visitor};
use serde_json::{Value, json};

use super::support::{Plan, Say, mail_server};
use crate::account::{Checked, Security};
use crate::error::clean;
use crate::http::{Answer, Request};
use crate::message::Letter;
use crate::mime::push_mime;
use crate::providers::{Api, read_answer, request_to};
use crate::quota::{self, Reservation, State};
use crate::smtp::{self, Envelope, Server, SmtpReply, Stage, classify, read_reply};
use crate::{Account, Address, Attachment, ErrorCode, Limit, Message, Outcome, Provider, Strategy};

fn vectors<T: DeserializeOwned>(name: &str) -> T {
    let path = format!("{}/conformance/{name}.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// All cases, with every failure told.
fn each<T>(cases: Vec<T>, check: impl Fn(&T) -> Result<(), String>) {
    assert!(!cases.is_empty());
    let count = cases.len();
    let failed: Vec<_> = cases.iter().filter_map(|case| check(case).err()).collect();
    println!("{count} cases");
    assert!(failed.is_empty(), "{} of {count} failed:\n{}", failed.len(), failed.join("\n"));
}

fn same<T: PartialEq + fmt::Debug>(name: &str, found: T, expected: T) -> Result<(), String> {
    if found == expected {
        return Ok(());
    }
    Err(format!("{name}:\n  found    {found:?}\n  expected {expected:?}"))
}

// Shapes ----------------------------------------------------------------------------------------

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VectorMessage {
    from: Option<Address>,
    to: Vec<Address>,
    #[serde(default)]
    cc: Vec<Address>,
    #[serde(default)]
    bcc: Vec<Address>,
    reply_to: Option<Address>,
    subject: String,
    text: Option<String>,
    html: Option<String>,
    #[serde(default, deserialize_with = "in_order")]
    headers: Vec<(String, String)>,
    #[serde(default)]
    attachments: Vec<VectorFile>,
    idempotency_key: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VectorFile {
    filename: String,
    content_type: Option<String>,
    content_id: Option<String>,
    content: Content,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Content {
    Text(String),
    Base64(String),
    Size(usize),
}

/// The fields of an object in the order of the file.
fn in_order<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<(String, String)>, D::Error> {
    struct Fields;
    impl<'de> Visitor<'de> for Fields {
        type Value = Vec<(String, String)>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut fields = Vec::new();
            while let Some(field) = map.next_entry()? {
                fields.push(field);
            }
            Ok(fields)
        }
    }
    from.deserialize_map(Fields)
}

fn from_base64(text: &str) -> Vec<u8> {
    let value = |byte: u8| match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' => 62,
        _ => 63,
    };
    let mut bytes = Vec::new();
    for chunk in text.trim_end_matches('=').as_bytes().chunks(4) {
        let bits = chunk.iter().fold(0_u32, |bits, byte| bits << 6 | u32::from(value(*byte)));
        let all = (bits << (6 * (4 - chunk.len()))).to_be_bytes();
        bytes.extend(&all[1..chunk.len()]);
    }
    bytes
}

impl From<VectorMessage> for Message {
    fn from(vector: VectorMessage) -> Self {
        let attachment = |file: VectorFile| Attachment {
            filename: file.filename,
            content: match file.content {
                Content::Text(text) => text.into_bytes(),
                Content::Base64(text) => from_base64(&text),
                Content::Size(size) => vec![0; size],
            },
            content_type: file.content_type.unwrap_or_else(|| "application/octet-stream".to_owned()),
            content_id: file.content_id,
        };
        Self {
            from: vector.from,
            to: vector.to,
            cc: vector.cc,
            bcc: vector.bcc,
            reply_to: vector.reply_to,
            subject: vector.subject,
            text: vector.text,
            html: vector.html,
            headers: vector.headers,
            attachments: vector.attachments.into_iter().map(attachment).collect(),
            idempotency_key: vector.idempotency_key,
            accounts: None,
        }
    }
}

fn message_of(vector: &Value) -> Message {
    // Through text, because a `Value` does not keep the order of fields.
    VectorMessage::deserialize(vector).unwrap().into()
}

/// Typed, because a `Value` does not keep the order of the headers.
#[derive(Clone, Deserialize)]
struct Sending {
    name: String,
    #[serde(default)]
    account: Value,
    id: String,
    now: i64,
    message: VectorMessage,
    expect: Value,
}

/// The fields have the names of JavaScript there.
fn account_of(vector: &Value) -> Checked {
    let snake = |name: &str| {
        name.chars().fold(String::new(), |mut snake, c| {
            if c.is_uppercase() {
                snake.push('_');
            }
            snake.push(c.to_ascii_lowercase());
            snake
        })
    };
    let fields = vector.as_object().unwrap().iter();
    let fields: Value = fields.map(|(name, value)| (snake(name), value.clone())).collect();
    Account::deserialize(fields).unwrap().check(1).unwrap()
}

fn api_of(provider: Provider) -> &'static dyn Api {
    provider.facts().api.unwrap()
}

fn answer_of(case: &Value) -> Answer {
    let headers = case["headers"].as_object().unwrap().iter();
    Answer {
        status: case["status"].as_u64().unwrap() as u16,
        headers: headers.map(|(name, value)| (name.clone(), value.as_str().unwrap().to_owned())).collect(),
        body: case["body"].as_str().map(str::to_owned),
    }
}

fn name_of(case: &Value) -> &str {
    case["name"].as_str().unwrap()
}

// Files -----------------------------------------------------------------------------------------

#[test]
fn addresses() {
    each(vectors::<Vec<Value>>("addresses"), |case| {
        let name = case["input"].to_string();
        // What serde refuses has no address at all.
        let found = Address::deserialize(&case["input"]).map_err(|error| error.to_string());
        let found = found.and_then(|address| address.check().map_err(str::to_owned));
        if let (Some(word), Err(error)) = (case["errorMentions"].as_str(), &found) {
            assert!(error.contains(word), "{name}: {error}");
        }
        let found = found.map_or(Value::Null, |one| json!({ "name": one.name, "address": one.address }));
        same(&name, &found, &case["expect"])
    });
}

#[test]
fn messages() {
    each(vectors::<Vec<Value>>("messages"), |case| {
        let message = message_of(&case["message"]);
        let mail = message.check();
        if let Err(error) = &mail {
            assert_eq!(error.code(), ErrorCode::InvalidMessage);
        }
        same(name_of(case), mail.is_ok(), case["valid"].as_bool().unwrap())?;
        match (mail, &case["recipients"]) {
            (Ok(mail), expected @ Value::Array(_)) => same(name_of(case), &json!(mail.recipients()), expected),
            _ => Ok(()),
        }
    });
}

#[test]
fn mime() {
    for case in vectors::<Vec<Sending>>("mime") {
        let message: Message = case.message.into();
        let mail = message.check().unwrap();
        let mut found = String::new();
        let from = mail.from.as_ref().unwrap();
        push_mime(&mut found, Letter { mail: &mail, from, id: &case.id, date: case.now });
        assert_eq!(found, case.expect.as_str().unwrap(), "{}", case.name);
    }
}

fn without(headers: &[(&str, String)], left_out: &str) -> Value {
    let headers = headers.iter().filter(|(name, _)| *name != left_out);
    headers.map(|(name, value)| ((*name).to_owned(), Value::from(value.as_str()))).collect()
}

fn shown(Request { method, url, headers, body }: &Request) -> Value {
    let mut shown = json!({ "method": method, "url": url, "headers": without(headers, "") });
    let kind = headers.iter().find(|(name, _)| *name == "content-type").map_or("", |(_, value)| value);
    if let Some(boundary) = kind.strip_prefix("multipart/form-data; boundary=") {
        shown["headers"] = without(headers, "content-type");
        shown["multipart"] = parts_of(body.as_deref().unwrap(), boundary);
    } else if let Some(body) = body {
        shown["json"] = serde_json::from_str(body).unwrap();
    }
    shown
}

fn parts_of(body: &str, boundary: &str) -> Value {
    let body = format!("\r\n{body}");
    let mut parts: Vec<_> = body.split(&format!("\r\n--{boundary}")).collect();
    assert_eq!((parts.remove(0), parts.pop()), ("", Some("--\r\n")));
    let part = |part: &str| {
        let (head, value) = part.strip_prefix("\r\n").unwrap().split_once("\r\n\r\n").unwrap();
        let mut lines = head.split("\r\n");
        let disposition = lines.next().unwrap().strip_prefix("Content-Disposition: form-data; ").unwrap();
        let mut found = json!({ "value": value });
        for parameter in disposition.split("; ") {
            let (name, value) = parameter.split_once('=').unwrap();
            found[name] = value.trim_matches('"').into();
        }
        if let Some(line) = lines.next() {
            found["contentType"] = line.strip_prefix("Content-Type: ").unwrap().into();
        }
        found
    };
    parts.into_iter().map(part).collect()
}

#[test]
fn requests() {
    each(vectors::<Vec<Sending>>("requests"), |case| {
        let account = account_of(&case.account);
        let api = api_of(account.provider);
        let message: Message = case.message.clone().into();
        let mail = message.check().unwrap();
        let letter =
            Letter { mail: &mail, from: mail.from.as_ref().unwrap_or(&account.from), id: &case.id, date: case.now };
        let found = match api.draft(letter, &account) {
            Ok(draft) => shown(&request_to(&account, api, draft)),
            Err(_) => json!({ "unsuitable": true }),
        };
        same(&case.name, &found, &case.expect)
    });
}

#[test]
fn answers() {
    each(vectors::<Vec<Value>>("answers"), |case| {
        let provider = Provider::deserialize(&case["provider"]).unwrap();
        let recipients = Vec::deserialize(&case["recipients"]).unwrap();
        let reply = read_answer(api_of(provider), &answer_of(case), &recipients);
        let found = json!({
            "outcome": reply.outcome,
            "messageId": reply.message_id,
            "retryAfter": reply.retry_after,
            "rejected": reply.rejected.iter().map(|one| &one.address).collect::<Vec<_>>(),
        });
        same(name_of(case), &found, &case["expect"])
    });
}

#[test]
fn a_field_of_a_wrong_type_is_no_success() {
    let cases = [
        (Provider::Resend, 200, r#"{"id":1}"#),
        (Provider::Brevo, 201, r#"{"messageId":["<1@relay>"]}"#),
        (Provider::Mailgun, 200, r#"{"id":{"a":"b"}}"#),
        (Provider::Mailjet, 200, r#"{"Messages":[{"Status":"success","To":[{"Email":"b@x.test","MessageID":1.5}]}]}"#),
        (Provider::Mailjet, 200, r#"{"Messages":[{"Status":true,"To":[{"Email":"b@x.test","MessageID":1}]}]}"#),
        (Provider::Postmark, 200, r#"{"ErrorCode":"0","MessageID":"x"}"#),
        (Provider::Postmark, 200, r#"{"ErrorCode":0,"MessageID":7}"#),
        (Provider::Smtp2go, 200, r#"{"data":{"succeeded":1,"failed":"0"}}"#),
        (Provider::Smtp2go, 200, r#"{"data":{"succeeded":true,"failed":0}}"#),
    ];
    for (provider, status, body) in cases {
        let answer = Answer { status, headers: Vec::new(), body: Some(body.to_owned()) };
        let reply = read_answer(api_of(provider), &answer, &["b@x.test".to_owned()]);
        assert_eq!(reply.outcome, Outcome::Unclear, "{provider} {body}");
    }
}

#[test]
fn probes() {
    let all: Value = vectors("probes");
    each(all["requests"].as_array().unwrap().clone(), |case| {
        let account = account_of(&case["account"]);
        let api = api_of(account.provider);
        same(name_of(case), &shown(&request_to(&account, api, api.probe(&account))), &case["expect"])
    });
    each(all["answers"].as_array().unwrap().clone(), |case| {
        let provider = Provider::deserialize(&case["provider"]).unwrap();
        let is_ok = api_of(provider).probed(&answer_of(case)).is_ok();
        same(name_of(case), &json!({ "ok": is_ok }), &case["expect"])
    });
}

fn smtp_reply(case: &Value) -> SmtpReply {
    SmtpReply {
        code: case["code"].as_u64().unwrap() as u16,
        enhanced: case["enhanced"].as_str().unwrap().to_owned(),
        text: case["text"].as_str().unwrap().to_owned(),
    }
}

#[test]
fn smtp_refusals() {
    each(vectors::<Vec<Value>>("smtp"), |case| {
        let stage = match case["stage"].as_str().unwrap() {
            "connection" => Stage::Connection,
            "auth" => Stage::Auth,
            "message" => Stage::Message,
            "recipient" => Stage::Recipient,
            other => panic!("the stage {other}"),
        };
        let provider = Provider::deserialize(&case["provider"]).unwrap();
        let found = classify(provider, stage, &smtp_reply(case));
        same(name_of(case), found.as_str(), case["expect"].as_str().unwrap())
    });
}

#[test]
fn smtp_replies() {
    each(vectors::<Vec<Value>>("replies"), |case| {
        let lines: Vec<String> = Vec::deserialize(&case["lines"]).unwrap();
        for end in ["\r\n", "\n"] {
            let text: String = lines.iter().map(|line| format!("{line}{end}")).collect();
            let found = read_reply(&mut Cursor::new(text)).map_or(
                Value::Null,
                |reply| json!({ "code": reply.code, "enhanced": reply.enhanced, "text": reply.text.trim() }),
            );
            same(name_of(case), &found, &case["expect"])?;
        }
        Ok(())
    });
}

#[test]
fn smtp_recipients() {
    each(vectors::<Vec<Value>>("recipients"), |case| {
        let replies: Vec<_> = case["replies"].as_array().unwrap().iter().map(smtp_reply).collect();
        let count = replies.len();
        let script = move |command: &str| {
            let place: usize = command.strip_prefix("RCPT TO:<r")?.split_once('@')?.0.parse().ok()?;
            Some(Say::Text(replies[place].to_string().replace("  ", " ")))
        };
        let server = mail_server(Plan { script: Box::new(script), ..Plan::default() });
        let recipients: Vec<_> = (0..count).map(|i| format!("r{i}@example.net")).collect();
        let envelope = Envelope { from: "a@example.com", recipients: &recipients, mime: "\r\nx\r\n" };
        let to =
            Server { host: "127.0.0.1".to_owned(), port: server.port, security: Security::None, credentials: None };
        let provider = Provider::deserialize(&case["provider"]).unwrap();
        let reply = smtp::send(provider, &to, &envelope, Instant::now() + Duration::from_secs(20));
        server.wait_for_quit();
        let commands = server.commands();
        let is_accepted = reply.outcome == Outcome::Accepted;
        assert_eq!(commands.iter().any(|one| one == "RSET"), !is_accepted, "{commands:?}");
        assert_eq!(server.bodies().len(), usize::from(is_accepted));
        let said = |i: &usize| smtp_reply(&case["replies"][*i]).to_string();
        let found = json!({
            "outcome": (!is_accepted).then_some(reply.outcome),
            "asked": commands.iter().filter(|one| one.starts_with("RCPT")).count(),
            "by": (0..count).find(|i| !is_accepted && said(i) == reply.reason),
            "refused": (0..count)
                .filter(|i| reply.rejected.iter().any(|one| one.address == recipients[*i]))
                .collect::<Vec<_>>(),
        });
        same(name_of(case), &found, &case["expect"])
    });
}

#[test]
fn masking() {
    each(vectors::<Vec<Value>>("masking"), |case| {
        let account = account_of(&case["account"]);
        let found = clean(case["text"].as_str().unwrap(), &account.secrets);
        same(name_of(case), found.as_str(), case["expect"].as_str().unwrap())
    });
}

fn state_of(vector: &Value) -> State {
    Option::deserialize(vector).unwrap().unwrap_or_default()
}

#[test]
fn quota() {
    let all: Value = vectors("quota");
    let list = |name: &str| all[name].as_array().unwrap().clone();
    let number = |case: &Value, name: &str| case[name].as_i64().unwrap();
    let limits = |case: &Value| Vec::<Limit>::deserialize(&case["limits"]).unwrap();
    each(list("reserve"), |case| {
        let recipients = number(case, "recipients") as u64;
        let turn = quota::reserve(&limits(case), state_of(&case["state"]), number(case, "now"), recipients);
        let found = match turn {
            Reservation::Reserved(state) => json!({ "result": "reserved", "state": state }),
            Reservation::Blocked { retry_at, .. } => json!({ "result": "blocked", "retryAt": retry_at }),
            Reservation::Full { retry_at, .. } => json!({ "result": "limit", "retryAt": retry_at }),
            Reservation::Unsuitable(_) => json!({ "result": "unsuitable" }),
        };
        same(name_of(case), &found, &case["expect"])
    });
    each(list("release"), |case| {
        let (now, at) = (number(case, "now"), number(case, "reservedAt"));
        let state = quota::release(state_of(&case["state"]), now, at, number(case, "recipients") as u64);
        same(name_of(case), &json!({ "state": state }), &case["expect"])
    });
    each(list("usage"), |case| {
        let state = state_of(&case["state"]);
        let usage = |limit: Limit| quota::usage(limit, &state, number(case, "now"));
        let found = limits(case)
            .into_iter()
            .map(usage)
            .map(|one| json!({ "used": one.used, "remaining": one.remaining, "resetsAt": one.resets_at }));
        same(name_of(case), &found.collect(), &case["expect"])
    });
    each(list("blocks"), |case| {
        let outcome = Outcome::deserialize(&case["outcome"]).unwrap();
        let failures = number(case, "failures") as u32;
        let found = quota::block_for(outcome, failures, case["retryAfter"].as_u64());
        same(&case.to_string(), found, number(case, "expect"))
    });
    each(list("failures"), |case| {
        let state = quota::block(
            state_of(&case["state"]),
            number(case, "now"),
            number(case, "reservedAt"),
            number(case, "recipients") as u64,
            Outcome::deserialize(&case["outcome"]).unwrap(),
            case["retryAfter"].as_u64(),
            case["reason"].as_str().unwrap(),
        );
        let is_quota = quota::is_quota(&state.blocked_reason);
        same(name_of(case), &json!({ "state": state, "isQuota": is_quota }), &case["expect"])
    });
}

#[test]
fn strategy() {
    each(vectors::<Vec<Value>>("strategy"), |case| {
        let strategy = Strategy::deserialize(&case["strategy"]).unwrap();
        let now = case["now"].as_i64().unwrap();
        let mut ranked: Vec<_> = case["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|account| {
                let limits = Vec::<Limit>::deserialize(&account["limits"]).unwrap();
                let weight = account["weight"].as_u64().unwrap() as u32;
                (quota::rank(strategy, &limits, weight, &state_of(&account["state"]), now), account["name"].clone())
            })
            .collect();
        ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
        same(name_of(case), &ranked.into_iter().map(|(_, name)| name).collect(), &case["expect"])
    });
}
