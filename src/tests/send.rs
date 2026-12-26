use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use super::support::{
    Do, LOCALHOST, Recorder, STRANGER, answer, brevo, brevo_ok, certificate, closed_port, fails, hasty_vendor,
    in_memory, message, outcomes, start, vendor, vendor_with, wait_until,
};
use crate::{
    Account, Document, ErrorCode, EventKind, Limit, MemoryStore, Message, Options, Outcome, Per, Receipt, Store,
    StoreError, Strategy,
};

fn resend(url: &str) -> Account {
    Account::resend("re_Canary123", "Shop <shop@example.com>").base_url(url)
}

fn used(mailculvert: &crate::Mailculvert) -> u64 {
    mailculvert.usage().unwrap()[0].limits[0].used
}

#[test]
fn a_message_is_sent_and_the_receipt_says_how() {
    let server = vendor(|_, _| brevo_ok());
    let recorder = Recorder::default();
    let mailculvert = start(recorder.listen(in_memory([brevo(&server.url())])));
    let message = message().to("Cees <c@example.net>").to("b@EXAMPLE.net").bcc("B@example.net");
    let receipt = mailculvert.send(&message).unwrap();
    assert_eq!(receipt.id.len(), 36);
    assert_eq!(outcomes(&receipt.attempts), ["brevo accepted"]);
    assert_eq!(receipt.message_id.as_deref(), Some("1@relay"));
    assert_eq!(receipt.accepted, ["b@example.net", "c@example.net", "B@example.net"]);
    assert!(receipt.rejected.is_empty() && !receipt.duplicate);
    assert_eq!(recorder.kinds(), [EventKind::Sent]);
    assert_eq!(recorder.events()[0].id, receipt.id);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].head.contains("\r\nconnection: close\r\n"));
}

#[test]
fn the_next_account_takes_over() {
    let wrong_sender = r#"{"code":"invalid_parameter","message":"sender is not valid"}"#;
    let cases = [
        (answer(402, r#"{"code":"not_enough_credits"}"#), Outcome::Quota, true),
        (Do::Answer(429, "retry-after: 120\r\n", String::new()), Outcome::Throttled, true),
        (answer(401, ""), Outcome::Auth, true),
        (answer(503, ""), Outcome::Transient, true),
        (Do::Answer(307, "location: http://127.0.0.1:1/\r\n", String::new()), Outcome::Transient, true),
        (answer(400, wrong_sender), Outcome::Unsuitable, false),
    ];
    for (what, outcome, blocks) in cases {
        let first = vendor(move |_, _| what.clone());
        let second = vendor(|_, _| brevo_ok());
        let recorder = Recorder::default();
        let accounts = [brevo(&first.url()).name("first"), brevo(&second.url()).name("second")];
        let mailculvert = start(recorder.listen(in_memory(accounts)));
        let receipt = mailculvert.send(&message()).unwrap();
        assert_eq!(outcomes(&receipt.attempts), [format!("first {outcome}"), "second accepted".into()]);
        let blocked = blocks.then_some(EventKind::AccountBlocked);
        let expected: Vec<_> =
            [Some(EventKind::AttemptFailed), blocked, Some(EventKind::Sent)].into_iter().flatten().collect();
        assert_eq!(recorder.kinds(), expected);
        mailculvert.send(&message()).unwrap();
        assert_eq!(first.count(), if blocks { 1 } else { 2 }, "a blocked account is left alone");
        let usage = &mailculvert.usage().unwrap()[0];
        assert_eq!(usage.limits[0].used, 0, "the reservation was given back");
        assert_eq!(usage.blocked_until.is_some(), blocks);
        assert_eq!(usage.blocked_reason.starts_with(outcome.as_str()), blocks);
    }
}

#[test]
fn the_next_account_takes_over_when_nobody_listens_at_the_first() {
    let second = vendor(|_, _| brevo_ok());
    let first = brevo(&format!("http://127.0.0.1:{}", closed_port())).name("first");
    let receipt = start(in_memory([first, brevo(&second.url())])).send(&message()).unwrap();
    assert_eq!(outcomes(&receipt.attempts), ["first transient", "brevo accepted"]);
    assert!(receipt.attempts[0].reason.contains("refused"), "{}", receipt.attempts[0].reason);
}

#[test]
fn an_unclear_answer_sends_nothing_a_second_time() {
    for what in [Do::Lose, answer(500, ""), answer(502, ""), answer(201, "<html>")] {
        let first = vendor(move |_, _| what.clone());
        let second = vendor(|_, _| brevo_ok());
        let recorder = Recorder::default();
        let accounts = [brevo(&first.url()), brevo(&second.url()).name("second")];
        let mailculvert = start(recorder.listen(in_memory(accounts)));
        let error = fails(mailculvert.send(&message()), ErrorCode::Unknown);
        assert_eq!(outcomes(error.attempts()), ["brevo unclear"]);
        assert_eq!((first.count(), second.count()), (1, 0));
        assert_eq!(used(&mailculvert), 1, "it may have been sent, so it counts");
        assert_eq!(recorder.kinds(), [EventKind::AttemptFailed, EventKind::Failed]);
    }
}

#[test]
fn an_answer_that_does_not_come_in_time_is_unclear() {
    let server = vendor(|_, _| Do::Hang);
    let options = in_memory([brevo(&server.url())]).timeout(Duration::from_millis(300));
    let started = Instant::now();
    fails(start(options).send(&message()), ErrorCode::Unknown);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(server.count(), 1);
}

#[test]
fn a_refusal_before_the_request_is_complete_leaves_time_for_the_next_account() {
    let large = message().text("x".repeat(12_000_000));
    for (certificate, scheme) in [(None, "http"), (Some(&*LOCALHOST), "https")] {
        let first = brevo(&format!("{scheme}://localhost:{}", hasty_vendor(certificate))).name("first");
        let second = vendor(|_, _| brevo_ok());
        let options = in_memory([first, brevo(&second.url()).name("second")]).timeout(Duration::from_secs(20));
        let receipt = start(options).send(&large).unwrap();
        assert_eq!(outcomes(&receipt.attempts), ["first auth", "second accepted"], "{scheme}");
    }
}

#[test]
fn only_a_whole_answer_counts() {
    let spaces = " ".repeat(300_000);
    let ok = "HTTP/1.1 201 Created\r\n";
    let id = r#"{"messageId":"<1@relay>"}"#;
    let cases = [
        (format!("{ok}Content-Length: 99\r\n\r\n{id}"), "unclear"),
        (format!("{ok}\r\n{id}{spaces}"), "unclear"),
        (format!("{ok}Content-Length: 300000\r\n\r\n{id}{spaces}"), "unclear"),
        ("HTTP/1.1 401 Unauthorized\r\nContent-Length: 99\r\n\r\n{".into(), "auth"),
        ("HTTP/1.1 201 Cre".into(), "unclear"),
        ("SSH-2.0-OpenSSH\r\n".into(), "unclear"),
        (format!("{ok}x: {spaces}\r\n\r\n{id}"), "unclear"),
        (format!("{ok}\r\n{id}"), "accepted"),
        (format!("HTTP/1.1 100 Continue\r\n\r\n{ok}Content-Length: 25\r\n\r\n{id}and more"), "accepted"),
        (
            format!("{ok}Transfer-Encoding: chunked\r\n\r\n5;x=y\r\n{}\r\n14\r\n{}\r\n0\r\n\r\n", &id[..5], &id[5..]),
            "accepted",
        ),
        (format!("{ok}Transfer-Encoding: chunked\r\n\r\n19\r\n{id}\r\n"), "unclear"),
        (format!("{ok}Transfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n{id}"), "unclear"),
    ];
    for (text, outcome) in cases {
        let start_of = text[..60.min(text.len())].to_owned();
        let server = vendor(move |_, _| Do::Raw(text.clone()));
        let result = start(in_memory([brevo(&server.url())])).send(&message());
        let attempts = result.as_ref().map_or_else(|error| error.attempts(), |receipt| &receipt.attempts);
        assert_eq!(outcomes(attempts), [format!("brevo {outcome}")], "{start_of}");
    }
}

#[test]
fn https_with_a_wrong_certificate_gets_nothing() {
    let account = |port: u16| brevo(&format!("https://localhost:{port}"));
    let unknown: &'static _ = Box::leak(Box::new(certificate(&["localhost"])));
    for (bad, says) in [(&*STRANGER, "not valid for name"), (unknown, "invalid peer certificate")] {
        let server = vendor_with(Some(bad), |_, _| brevo_ok());
        let options = in_memory([account(server.port)]).timeout(Duration::from_secs(2));
        let error = fails(start(options).send(&message()), ErrorCode::Unavailable);
        assert!(error.to_string().contains(says), "{error}");
        assert_eq!(server.count(), 0);
    }
    let good = vendor_with(Some(&LOCALHOST), |_, _| brevo_ok());
    let large = message().text("x".repeat(12_000_000));
    start(in_memory([account(good.port)])).send(&large).unwrap();
    assert!(good.requests()[0].body.contains(&"x".repeat(12_000_000)));
}

#[test]
fn resend_gets_the_same_request_again_after_a_lost_answer() {
    let server = vendor(|_, index| if index == 0 { Do::Lose } else { answer(200, r#"{"id":"49a3"}"#) });
    let mailculvert = start(in_memory([resend(&server.url())]));
    let receipt = mailculvert.send(&message()).unwrap();
    assert_eq!(receipt.message_id.as_deref(), Some("49a3"));
    let requests = server.requests();
    assert!(requests[0].head.contains(&format!("idempotency-key: {}", receipt.id)));
    assert_eq!(requests[0], requests[1]);
    assert_eq!(used(&mailculvert), 1);
}

#[test]
fn a_refusal_of_the_repetition_does_not_settle_the_first_request() {
    let server = vendor(|_, index| match index {
        0 => answer(500, ""),
        1 => answer(401, r#"{"name":"missing_api_key"}"#),
        _ => answer(429, ""),
    });
    fails(start(in_memory([resend(&server.url())])).send(&message()), ErrorCode::Unknown);
    assert_eq!(server.count(), 3);
}

#[test]
fn a_short_block_does_not_reach_the_caller() {
    let server = vendor(|_, index| match index {
        0 => Do::Answer(429, "retry-after: 1\r\n", String::new()),
        _ => brevo_ok(),
    });
    let started = Instant::now();
    let receipt = start(in_memory([brevo(&server.url())])).send(&message()).unwrap();
    assert_eq!(outcomes(&receipt.attempts), ["brevo throttled", "brevo accepted"]);
    assert!(started.elapsed() >= Duration::from_secs(1));
}

#[test]
fn failures_in_a_row_make_the_block_longer_and_an_acceptance_ends_the_row() {
    let started = Instant::now();
    let times = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&times);
    let server = vendor(move |_, index| {
        seen.lock().unwrap().push(started.elapsed().as_millis());
        if matches!(index, 0 | 1 | 3) { answer(429, "") } else { brevo_ok() }
    });
    let mailculvert = start(in_memory([brevo(&server.url())]));
    mailculvert.send(&message()).unwrap();
    mailculvert.send(&message()).unwrap();
    let times = times.lock().unwrap();
    let pauses: Vec<_> = times.windows(2).map(|pair| (pair[1] - pair[0]) / 1000).collect();
    assert_eq!(pauses, [1, 2, 0, 1]);
}

#[test]
fn a_block_that_is_too_long_to_wait_for_is_told_with_its_end() {
    let server = vendor(|_, _| answer(401, ""));
    let mailculvert = start(in_memory([brevo(&server.url())]));
    for _ in 0..2 {
        let error = fails(mailculvert.send(&message()), ErrorCode::Unavailable);
        let left = error.retry_at().unwrap().duration_since(SystemTime::now()).unwrap();
        assert!((595..=600).contains(&left.as_secs()), "{left:?}");
    }
    assert_eq!(server.count(), 1);
}

#[test]
fn a_block_is_not_waited_for_without_time_for_a_hand_over() {
    let server = vendor(|_, _| Do::Answer(429, "retry-after: 1\r\n", String::new()));
    // 0.5 s would be left after the block, and half of the timeout is needed.
    let options = in_memory([brevo(&server.url())]).timeout(Duration::from_millis(1500));
    let started = Instant::now();
    let error = fails(start(options).send(&message()), ErrorCode::Unavailable);
    assert!(started.elapsed() < Duration::from_millis(900));
    assert!(error.retry_at().unwrap() > SystemTime::now());
    assert_eq!(server.count(), 1);
}

#[test]
fn a_limit_that_is_reached_sends_nothing_and_tells_when_to_come_back() {
    let server = vendor(|_, _| brevo_ok());
    let account = brevo(&server.url()).limits([Limit::recipients(3, Per::Rolling24h)]);
    let mailculvert = start(in_memory([account]));
    let two = message().to("a@example.net");
    mailculvert.send(&two).unwrap();
    let error = fails(mailculvert.send(&two), ErrorCode::QuotaExhausted);
    let left = error.retry_at().unwrap().duration_since(SystemTime::now()).unwrap().as_secs();
    assert!((86_400..=87_300).contains(&left), "{left}");
    mailculvert.send(&message()).unwrap();
    assert_eq!(server.count(), 2);
    let limit = mailculvert.usage().unwrap()[0].limits[0];
    assert_eq!((limit.used, limit.remaining, limit.resets_at.is_some()), (3, 0, true));
}

#[test]
fn a_vendor_whose_allowance_is_used_up_counts_as_a_limit() {
    let server = vendor(|_, _| answer(402, r#"{"code":"not_enough_credits"}"#));
    let mailculvert = start(in_memory([brevo(&server.url())]));
    for _ in 0..2 {
        fails(mailculvert.send(&message()), ErrorCode::QuotaExhausted);
    }
    assert_eq!(server.count(), 1);
}

#[test]
fn no_account_can_send_it() {
    let server = vendor(|_, _| answer(400, r#"{"code":"new_code"}"#));
    let accounts = [
        brevo(&server.url()),
        brevo(&server.url()).name("small").limits([Limit::recipients(1, Per::Day)]),
        Account::mailersend("k", "a@example.com").base_url(server.url()),
    ];
    let many = (0..10).fold(message(), |message, i| message.to(format!("r{i}@example.net")));
    let error = fails(start(in_memory(accounts)).send(&many), ErrorCode::Rejected);
    assert_eq!(outcomes(error.attempts()), ["brevo unsuitable", "small unsuitable", "mailersend unsuitable"]);
    assert_eq!(error.retry_at(), None);
    assert_eq!(server.count(), 1);
}

#[test]
fn a_message_that_is_wrong_for_everybody_stops_at_once() {
    let first = vendor(|_, _| answer(400, r#"{"code":"missing_parameter"}"#));
    let second = vendor(|_, _| brevo_ok());
    let mailculvert = start(in_memory([brevo(&first.url()), brevo(&second.url()).name("second")]));
    fails(mailculvert.send(&message()), ErrorCode::Rejected);
    assert_eq!(second.count(), 0);
    assert_eq!(used(&mailculvert), 0);
}

#[test]
fn a_header_that_is_given_twice_is_refused() {
    let mailculvert = start(in_memory([brevo("http://127.0.0.1:1")]));
    let error =
        fails(mailculvert.send(&message().header("X-Tag", "1").header("x-tag", "2")), ErrorCode::InvalidMessage);
    assert!(error.to_string().contains("\"x-tag\" is given twice"), "{error}");
}

#[test]
fn from_and_accounts_choose_who_may_send() {
    let server = vendor(|_, _| brevo_ok());
    let all = Account::brevo("k", "x@example.org").base_url(server.url()).name("all");
    let accounts = [brevo(&server.url()).name("shop"), all.senders(["@Example.COM", "one@example.net"])];
    let mailculvert = start(in_memory(accounts));
    let sent_by = |message: Message| mailculvert.send(&message).map(|receipt| receipt.account);
    assert_eq!(sent_by(message()).unwrap(), "shop");
    assert_eq!(sent_by(message().from("Shop@example.com")).unwrap(), "all", "the part before the @ keeps its case");
    assert_eq!(sent_by(message().from("shop@EXAMPLE.com")).unwrap(), "shop");
    assert_eq!(sent_by(message().from("News <one@example.net>")).unwrap(), "all");
    let body: Value = serde_json::from_str(&server.requests().last().unwrap().body).unwrap();
    assert_eq!(body["sender"]["name"], "News");
    assert_eq!(sent_by(message().accounts(["all"])).unwrap(), "all");
    fails(sent_by(message().from("a@sub.example.com")), ErrorCode::InvalidMessage);
    fails(sent_by(message().accounts(["none"])), ErrorCode::InvalidMessage);
    fails(sent_by(message().accounts(["shop"]).from("one@example.net")), ErrorCode::InvalidMessage);
}

#[test]
fn round_robin_shares_by_weight() {
    let server = vendor(|_, _| brevo_ok());
    let accounts = [brevo(&server.url()).name("a"), brevo(&server.url()).name("b").weight(2)];
    let mailculvert = start(in_memory(accounts).strategy(Strategy::RoundRobin));
    let by_b = (0..9).filter(|_| mailculvert.send(&message()).unwrap().account == "b").count();
    assert_eq!(by_b, 6);
}

// Store trouble ---------------------------------------------------------------------------------

/// Fails from the moment that somebody says so.
#[derive(Default)]
struct Breaking {
    inner: MemoryStore,
    is_broken: Arc<AtomicBool>,
}

impl Breaking {
    fn check(&self) -> Result<(), StoreError> {
        if self.is_broken.load(Ordering::SeqCst) {
            return Err(Box::new(DriverError("disk on fire, key xkeysib-Canary123 of b@example.net".into())));
        }
        Ok(())
    }
}

/// Keeps the reason to itself, as the one of `postgres` does.
#[derive(Debug)]
struct DriverError(StoreError);

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("db error")
    }
}

impl std::error::Error for DriverError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

impl Store for Breaking {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        self.check()?;
        self.inner.load(key)
    }
    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        self.check()?;
        self.inner.save(key, value, expected_version)
    }
}

#[test]
fn without_the_store_nothing_is_sent() {
    let server = vendor(|_, _| brevo_ok());
    let store = Breaking::default();
    store.is_broken.store(true, Ordering::SeqCst);
    // The key of the first is the begin of the other one.
    let short = Account::brevo("xkeysib", "a@example.com").base_url(server.url()).name("short");
    let mailculvert = start(Options::new([short, brevo(&server.url())]).store(store));
    for message in [message(), message().idempotency_key("k")] {
        let error = fails(mailculvert.send(&message), ErrorCode::Store);
        assert!(error.to_string().ends_with("db error: disk on fire, key *** of <address>"), "{error}");
        assert!(std::error::Error::source(&error).is_none());
    }
    fails(mailculvert.usage(), ErrorCode::Store);
    assert_eq!(server.count(), 0);
}

#[test]
fn a_store_that_does_not_work_ends_the_call_in_time() {
    struct Silent;
    impl Store for Silent {
        fn load(&self, _: &str) -> Result<Option<Document>, StoreError> {
            thread::sleep(Duration::from_secs(60));
            Ok(None)
        }
        fn save(&self, _: &str, _: &str, _: i64) -> Result<bool, StoreError> {
            Ok(true)
        }
    }
    struct Slow;
    impl Store for Slow {
        fn load(&self, _: &str) -> Result<Option<Document>, StoreError> {
            Ok(None)
        }
        fn save(&self, _: &str, _: &str, _: i64) -> Result<bool, StoreError> {
            Ok(false)
        }
    }
    struct Panicking;
    impl Store for Panicking {
        fn load(&self, _: &str) -> Result<Option<Document>, StoreError> {
            panic!("this is part of a test")
        }
        fn save(&self, _: &str, _: &str, _: i64) -> Result<bool, StoreError> {
            Ok(false)
        }
    }
    let server = vendor(|_, _| brevo_ok());
    let options = || Options::new([brevo(&server.url())]).timeout(Duration::from_millis(300));
    for options in [options().store(Silent), options().store(Slow), options().store(Panicking)] {
        let started = Instant::now();
        fails(start(options).send(&message()), ErrorCode::Store);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
    assert_eq!(server.count(), 0);
}

#[test]
fn success_stays_success_when_the_store_fails_afterwards() {
    let store = Breaking::default();
    let is_broken = Arc::clone(&store.is_broken);
    let server = vendor(move |_, _| {
        is_broken.store(true, Ordering::SeqCst);
        brevo_ok()
    });
    let recorder = Recorder::default();
    let mailculvert = start(recorder.listen(Options::new([brevo(&server.url())]).store(store)));
    let receipt = mailculvert.send(&message().idempotency_key("k")).unwrap();
    assert_eq!(receipt.message_id.as_deref(), Some("1@relay"));
    // Only for the key: without failures in a row the account has nothing to write.
    assert_eq!(recorder.kinds(), [EventKind::Sent, EventKind::StoreError]);
}

#[test]
fn an_error_of_the_store_tells_the_attempts_before_it() {
    let store = Breaking::default();
    let is_broken = Arc::clone(&store.is_broken);
    let server = vendor(move |_, _| {
        is_broken.store(true, Ordering::SeqCst);
        answer(401, "")
    });
    let accounts = [brevo(&server.url()).name("first"), brevo(&server.url()).name("second")];
    let error = fails(start(Options::new(accounts).store(store)).send(&message()), ErrorCode::Store);
    assert_eq!(outcomes(error.attempts()), ["first auth"]);
}

/// Takes its time for some writes.
struct Late<F> {
    inner: Arc<MemoryStore>,
    pause: Duration,
    is_late: F,
}

impl<F: Fn(&str) -> bool + Send + Sync> Store for Late<F> {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        self.inner.load(key)
    }
    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        if (self.is_late)(key) {
            thread::sleep(self.pause);
        }
        self.inner.save(key, value, expected_version)
    }
}

#[test]
fn time_that_ends_behind_other_calls_is_no_trouble_of_the_store() {
    let is_refused = Arc::new(AtomicBool::new(false));
    let refuse = Arc::clone(&is_refused);
    let server = vendor(move |_, _| {
        refuse.store(true, Ordering::SeqCst);
        answer(401, "")
    });
    let slow = Arc::clone(&is_refused);
    let store = Late {
        inner: Arc::new(MemoryStore::default()),
        pause: Duration::from_secs(3),
        // The block after the refusal.
        is_late: move |key: &str| key == "account/second" && slow.load(Ordering::SeqCst),
    };
    let accounts = [brevo(&server.url()).name("first"), brevo(&server.url()).name("second")];
    let mailculvert = start(Options::new(accounts).store(store).timeout(Duration::from_secs(1)));
    thread::scope(|scope| {
        scope.spawn(|| mailculvert.send(&message().accounts(["second"])));
        wait_until("the refusal", || is_refused.load(Ordering::SeqCst));
        thread::sleep(Duration::from_millis(200));
        let error = fails(mailculvert.send(&message()), ErrorCode::Unavailable);
        assert_eq!(outcomes(error.attempts()), ["first auth"]);
        assert!(error.retry_at().unwrap() <= SystemTime::now());
    });
}

#[test]
fn documents_that_this_version_does_not_know_are_an_error_and_no_new_start() {
    let server = vendor(|_, _| brevo_ok());
    let odd = r#"{"v":1,"q":[[1]],"d":[],"blockedUntil":0,"blockedReason":"","failures":0}"#;
    for text in [r#"{"v":2}"#, "x", "null", "[]", r#"{"v":1}"#, odd] {
        let store = Arc::new(MemoryStore::default());
        store.save("account/brevo", text, 0).unwrap();
        let mailculvert = start(Options::new([brevo(&server.url())]).store(Arc::clone(&store)));
        fails(mailculvert.send(&message()), ErrorCode::Store);
        assert_eq!(store.load("account/brevo").unwrap().unwrap().value, text);
    }
    assert_eq!(server.count(), 0);
}

// Idempotency -----------------------------------------------------------------------------------

#[test]
fn a_key_sends_once_also_after_a_restart_and_gives_the_first_receipt() {
    let server = vendor(|_, _| brevo_ok());
    let store = Arc::new(MemoryStore::default());
    let restart = || start(Options::new([brevo(&server.url())]).store(Arc::clone(&store)));
    let message = message().idempotency_key("order-1");
    let mut first = restart().send(&message).unwrap();
    // The store keeps milliseconds.
    first.attempts[0].at = crate::time::from_millis(crate::time::to_millis(first.attempts[0].at));
    let second = restart().send(&message).unwrap();
    assert_eq!(second, Receipt { duplicate: true, ..first });
    assert_eq!(server.count(), 1);
    fails(restart().send(&message.text("other")), ErrorCode::IdempotencyConflict);
    for digit in "0123456789abcdef".chars() {
        let document = store.load(&format!("keys/{digit}")).unwrap();
        assert!(!document.is_some_and(|document| document.value.contains("order-1")));
    }
}

#[test]
fn of_several_calls_with_one_key_at_once_only_one_sends() {
    let server = vendor(|_, _| {
        thread::sleep(Duration::from_millis(200));
        brevo_ok()
    });
    let mailculvert = start(in_memory([brevo(&server.url())]));
    let results: Vec<_> = thread::scope(|scope| {
        let calls: Vec<_> = (0..5).map(|_| scope.spawn(|| mailculvert.send(&message().idempotency_key("k")))).collect();
        calls.into_iter().map(|call| call.join().unwrap()).collect()
    });
    let (sent, failed): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
    assert_eq!(sent.len(), 1);
    for one in failed {
        fails(one, ErrorCode::InProgress);
    }
    assert_eq!(server.count(), 1);
}

#[test]
fn a_definite_failure_frees_the_key_and_an_unclear_one_does_not() {
    let server = vendor(|_, index| match index {
        0 => answer(400, r#"{"code":"missing_parameter"}"#),
        1 => brevo_ok(),
        _ => Do::Lose,
    });
    let mailculvert = start(in_memory([brevo(&server.url())]));
    fails(mailculvert.send(&message().idempotency_key("k")), ErrorCode::Rejected);
    let better = message().text("better").idempotency_key("k");
    assert!(!mailculvert.send(&better).unwrap().duplicate, "also for other content");
    for _ in 0..2 {
        fails(mailculvert.send(&message().idempotency_key("lost")), ErrorCode::Unknown);
    }
    assert_eq!(server.count(), 3);
}

#[test]
fn a_key_whose_process_died_is_unknown_and_free_after_a_day() {
    let server = vendor(|_, _| Do::Lose);
    let store = Arc::new(MemoryStore::default());
    let options = Options::new([brevo(&server.url())]).store(Arc::clone(&store));
    let mailculvert = start(options.timeout(Duration::from_secs(1)));
    let message = message().idempotency_key("k");
    let send = |code| drop(fails(mailculvert.send(&message), code));
    send(ErrorCode::Unknown);
    let change = |state: &str, age: i64| {
        let shard = "keys/8"; // SHA-256 of `k` begins with 8.
        let Document { value, version } = store.load(shard).unwrap().unwrap();
        let mut document: Value = serde_json::from_str(&value).unwrap();
        for entry in document["keys"].as_object_mut().unwrap().values_mut() {
            entry["state"] = state.into();
            entry["at"] = (crate::time::now() - age).into();
        }
        assert!(store.save(shard, &document.to_string(), version).unwrap());
    };
    change("sending", 1500);
    send(ErrorCode::InProgress);
    change("sending", 2100);
    send(ErrorCode::Unknown);
    send(ErrorCode::Unknown);
    assert_eq!(server.count(), 1);
    change("unknown", 86_400_001);
    send(ErrorCode::Unknown);
    assert_eq!(server.count(), 2, "it was sent again");
}

/// Saves the claim of a key and loses the answer.
struct Forgetful {
    inner: MemoryStore,
    /// What it says instead of the truth, once.
    says: Result<bool, &'static str>,
    lost: AtomicUsize,
}

impl Store for Forgetful {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        self.inner.load(key)
    }
    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        let is_saved = self.inner.save(key, value, expected_version)?;
        if key.starts_with("keys/") && self.lost.fetch_add(1, Ordering::SeqCst) == 0 {
            return self.says.map_err(Into::into);
        }
        Ok(is_saved)
    }
}

#[test]
fn a_claim_whose_answer_was_lost_does_not_poison_the_key() {
    let server = vendor(|_, _| brevo_ok());
    let with = |says| {
        let store = Forgetful { inner: MemoryStore::default(), says, lost: AtomicUsize::new(0) };
        start(Options::new([brevo(&server.url())]).store(store))
    };
    let message = message().idempotency_key("k");
    with(Ok(false)).send(&message).unwrap();
    assert_eq!(server.count(), 1, "the claim is found to be our own");
    let mailculvert = with(Err("the connection was closed"));
    fails(mailculvert.send(&message), ErrorCode::Store);
    assert_eq!(server.count(), 1);
    mailculvert.send(&message).unwrap();
}

#[test]
fn a_claim_that_is_saved_too_late_does_not_poison_the_key() {
    let server = vendor(|_, _| brevo_ok());
    let inner = Arc::new(MemoryStore::default());
    let saves = AtomicUsize::new(0);
    let store = Late {
        inner: Arc::clone(&inner),
        pause: Duration::from_millis(800),
        is_late: move |_: &str| saves.fetch_add(1, Ordering::SeqCst) == 0,
    };
    let mailculvert = start(Options::new([brevo(&server.url())]).store(store).timeout(Duration::from_millis(400)));
    let message = message().idempotency_key("k");
    fails(mailculvert.send(&message), ErrorCode::Store);
    // The first write comes to its end.
    thread::sleep(Duration::from_millis(800));
    assert!(!mailculvert.send(&message).unwrap().duplicate);
    assert_eq!(server.count(), 1);
}

// What is shown ---------------------------------------------------------------------------------

#[test]
fn no_text_shows_credentials_or_recipients() {
    let server = vendor(|request, _| {
        let message = format!("key  xkeysib-CANARY123\n of {} {}", request.body, "x".repeat(500));
        answer(401, &serde_json::json!({ "code": "unauthorized", "message": message }).to_string())
    });
    let recorder = Recorder::default();
    let mailculvert = start(recorder.listen(in_memory([brevo(&server.url())])));
    let error = fails(mailculvert.send(&message()), ErrorCode::Unavailable);
    let shown = format!(
        "{error} {error:?} {:?} {mailculvert:?} {:?} {:?}",
        recorder.events(),
        mailculvert.usage(),
        mailculvert.verify()
    );
    assert!(!shown.to_lowercase().contains("canary123") && !shown.contains("b@example.net"), "{shown}");
    let reason = &error.attempts()[0].reason;
    assert!(reason.starts_with("HTTP 401 unauthorized: key *** of {"), "{reason}");
    assert!(reason.contains("<address>"));
    assert_eq!(reason.len(), 300);
}

#[test]
fn an_event_handler_that_panics_changes_nothing() {
    let server = vendor(|_, _| brevo_ok());
    let options = in_memory([brevo(&server.url())]).on_event(|_| panic!("this is part of a test"));
    start(options).send(&message()).unwrap();
}

#[test]
fn verify_signs_in_sends_nothing_and_changes_nothing() {
    let good = vendor(|_, _| answer(200, r#"{"plan":[]}"#));
    let bad = vendor(|_, _| answer(401, r#"{"code":"unauthorized","message":"Key not found"}"#));
    let store = Arc::new(MemoryStore::default());
    let accounts = [
        brevo(&good.url()).name("good"),
        brevo(&bad.url()).name("bad"),
        brevo(&format!("http://127.0.0.1:{}", closed_port())).name("gone"),
    ];
    let results = start(Options::new(accounts).store(Arc::clone(&store))).verify();
    let shown: Vec<_> = results.iter().map(|one| (one.account.as_str(), one.ok, one.reason.as_str())).collect();
    assert_eq!(shown[..2], [("good", true, ""), ("bad", false, "HTTP 401 Key not found")]);
    assert!(!shown[2].1 && shown[2].2.contains("refused"));
    assert!(good.requests()[0].head.starts_with("GET /v3/account HTTP/1.1\r\n"));
    assert_eq!(store.load("account/bad").unwrap(), None);
}

// Async -----------------------------------------------------------------------------------------

#[cfg(feature = "tokio")]
#[test]
fn a_dropped_future_does_not_stop_the_message() {
    let server = vendor(|_, _| {
        thread::sleep(Duration::from_millis(300));
        brevo_ok()
    });
    let recorder = Recorder::default();
    let mailculvert = start(recorder.listen(in_memory([brevo(&server.url())])));
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    runtime.block_on(async {
        let send = mailculvert.send_async(message());
        tokio::time::timeout(Duration::from_millis(100), send).await.expect_err("it takes longer");
        assert_eq!(mailculvert.usage_async().await.unwrap()[0].limits[0].used, 1);
    });
    wait_until("the event", || recorder.kinds() == [EventKind::Sent]);
    let receipt = runtime.block_on(mailculvert.send_async(message())).unwrap();
    assert_eq!(receipt.account, "brevo");
    assert!(!runtime.block_on(mailculvert.verify_async())[0].ok);
}

#[cfg(feature = "tokio")]
#[test]
fn a_runtime_that_was_shut_down_is_named() {
    let mailculvert = start(in_memory([brevo("http://127.0.0.1:1")]));
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let handle = runtime.handle().clone();
    drop(runtime);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _inside = handle.enter();
        let send = std::pin::pin!(mailculvert.send_async(message()));
        let _ = send.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
    }));
    let text = *panic.unwrap_err().downcast::<&str>().unwrap();
    assert!(text.contains("runtime was shut down"), "{text}");
}
