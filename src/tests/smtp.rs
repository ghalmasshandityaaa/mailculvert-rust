use std::time::{Duration, Instant, SystemTime};

use super::support::{
    LOCALHOST, Plan, STRANGER, Say, Vendor, brevo, brevo_ok, certificate, fails, in_memory, mail_server, message,
    outcomes, say, smtp, start, vendor,
};
use crate::encoding::base64;
use crate::smtp::{Envelope, Server, Session, Trouble, send};
use crate::{Account, ErrorCode, Mailculvert, Outcome, Provider, Security};

fn sign_in() -> String {
    format!("AUTH PLAIN {}", base64("\0user\0canary-password"))
}

fn alone(account: Account) -> Mailculvert {
    start(in_memory([account]).timeout(Duration::from_secs(3)))
}

/// With a second account over HTTP, which must get the message or must not.
fn with_second(port: u16) -> (Vendor, Mailculvert) {
    let second = vendor(|_, _| brevo_ok());
    let accounts = [smtp(port).name("first"), brevo(&second.url()).name("second")];
    let mailculvert = start(in_memory(accounts).timeout(Duration::from_secs(3)));
    (second, mailculvert)
}

#[test]
fn the_whole_conversation_and_what_the_message_holds() {
    let server = mail_server(Plan::default());
    let message = message().to("c@example.net").bcc("hidden@example.net");
    let receipt = alone(smtp(server.port)).send(&message).unwrap();
    server.wait_for_quit();
    let (commands, bodies) = (server.commands(), server.bodies());
    let size = bodies[0].len();
    assert_eq!(
        commands,
        [
            "EHLO [127.0.0.1]",
            &sign_in(),
            &format!("MAIL FROM:<shop@example.com> SIZE={size}"),
            "RCPT TO:<b@example.net>",
            "RCPT TO:<c@example.net>",
            "RCPT TO:<hidden@example.net>",
            "DATA",
            "DOT",
            "QUIT",
        ]
    );
    assert!(bodies[0].contains(&format!("\r\nMessage-ID: <{}@example.com>\r\n", receipt.id)));
    assert!(!bodies[0].contains("hidden"));
    assert_eq!((receipt.account.as_str(), receipt.message_id), ("smtp:user@127.0.0.1", None));
}

#[test]
fn login_is_used_when_plain_is_not_offered_and_nothing_without_a_user() {
    let server = mail_server(Plan { extensions: vec!["AUTH LOGIN"], ..Plan::default() });
    alone(smtp(server.port)).send(&message()).unwrap();
    let expected = ["AUTH LOGIN", "dXNlcg==", "Y2FuYXJ5LXBhc3N3b3Jk", "MAIL FROM:<shop@example.com>"];
    assert_eq!(server.commands()[1..5], expected);
    let open = mail_server(Plan { extensions: vec![], ..Plan::default() });
    let account = Account::smtp("127.0.0.1", open.port, "a@example.com").security(Security::None);
    alone(account).send(&message()).unwrap();
    assert!(!open.commands().iter().any(|command| command.starts_with("AUTH")));
}

#[test]
fn an_empty_greeting_hides_no_extension() {
    let ehlo = "250-\r\n250-AUTH PLAIN\r\n250 SIZE 100";
    let server = mail_server(Plan::when("EHLO", say(ehlo)));
    let error = fails(alone(smtp(server.port)).send(&message()), ErrorCode::Rejected);
    assert!(error.to_string().contains("larger than the 100 bytes"), "{error}");
    assert!(server.commands().contains(&sign_in()));
}

#[test]
fn dots_at_the_begin_of_a_line_are_doubled() {
    let server = mail_server(Plan::default());
    let to = Server { host: "127.0.0.1".to_owned(), port: server.port, security: Security::None, credentials: None };
    let envelope = Envelope {
        from: "a@example.com",
        recipients: &["b@example.net".to_owned()],
        mime: ".a\r\n\r\n.\r\n..\r\nb.\r\n",
    };
    let reply = send(Provider::Smtp, &to, &envelope, Instant::now() + Duration::from_secs(5));
    assert_eq!(reply.outcome, Outcome::Accepted);
    assert_eq!(server.bodies(), ["..a\r\n\r\n..\r\n...\r\nb.\r\n"]);
}

#[test]
fn one_refused_recipient_does_not_stop_the_others() {
    let server = mail_server(Plan::when("RCPT TO:<x", say("550 5.1.1 <x@example.net> does not exist")));
    let receipt = alone(smtp(server.port)).send(&message().to("x@example.net")).unwrap();
    assert_eq!(receipt.accepted, ["b@example.net"]);
    assert_eq!(receipt.rejected[0].address, "x@example.net");
    assert_eq!(receipt.rejected[0].reason, "550 5.1.1 <address> does not exist");
    assert_eq!(server.bodies().len(), 1);
}

#[test]
fn nobody_gets_the_message_twice_or_never() {
    let cases: [(&str, Say, &str); 16] = [
        ("RCPT", say("550 5.1.1 no"), "rejected"),
        ("RCPT", say("553 5.7.1 not yours"), "unsuitable"),
        ("RCPT TO:<c", say("450 4.2.1 later"), "deferred"),
        ("RCPT TO:<c", say("550 5.4.5 limit"), "quota"),
        ("AUTH", say("535-5.7.8 wrong\r\n535 5.7.8 password"), "auth"),
        ("MAIL", say("550 5.7.1 not yours"), "unsuitable"),
        ("DOT", say("554 5.7.1 looks bad"), "unsuitable"),
        ("DOT", say("451 4.3.0 later"), "transient"),
        ("GREETING", say("554 no"), "transient"),
        ("DATA", Say::Close, "transient"),
        ("MAIL", say("hello"), "transient"),
        ("MAIL", say("250-a\r\n550 b"), "transient"),
        ("MAIL", say(&format!("250 {}", "x".repeat(5000))), "transient"),
        ("MAIL", say(&"250-x\r\n".repeat(20_000)), "transient"),
        ("DATA", say("250 what"), "transient"),
        ("MAIL", say("250 ok\r\n250 nobody asked"), "transient"),
    ];
    for (start, what, outcome) in cases {
        let server = mail_server(Plan::when(start, what));
        let (second, mailculvert) = with_second(server.port);
        let result = mailculvert.send(&message().to("c@example.net"));
        let attempts = result.as_ref().map_or_else(|error| error.attempts(), |receipt| &receipt.attempts);
        assert_eq!(outcomes(attempts)[0], format!("first {outcome}"), "{start}");
        assert_eq!(result.is_ok(), outcome != "rejected", "{start}");
        assert_eq!(second.count(), usize::from(outcome != "rejected"));
        assert_eq!(server.bodies().len(), usize::from(start == "DOT"));
        assert_eq!(server.commands().iter().any(|one| one == "RSET"), start.starts_with("RCPT"), "{start}");
        let is_blocked = mailculvert.usage().unwrap()[0].blocked_until.is_some();
        assert_eq!(is_blocked, !["rejected", "unsuitable", "deferred"].contains(&outcome), "{start}");
    }
}

#[test]
fn a_recipient_that_is_refused_for_now_does_not_block_the_account() {
    let server = mail_server(Plan::when("RCPT TO:<b", say("450 4.2.0 greylisted")));
    let mailculvert = alone(smtp(server.port));
    let error = fails(mailculvert.send(&message()), ErrorCode::Unavailable);
    let left = error.retry_at().unwrap().duration_since(SystemTime::now()).unwrap();
    assert!((295..=300).contains(&left.as_secs()), "{left:?}");
    assert_eq!(outcomes(error.attempts()).len(), 1);
    let another = crate::Message::new("d@example.net", "Hello").text("Hi");
    mailculvert.send(&another).unwrap();
}

#[test]
fn after_the_final_dot_nothing_is_sent_again() {
    for what in [Say::Close, Say::Hang, say("hello"), say("354 more")] {
        let server = mail_server(Plan::when("DOT", what));
        let (second, mailculvert) = with_second(server.port);
        fails(mailculvert.send(&message()), ErrorCode::Unknown);
        assert_eq!((server.bodies().len(), second.count()), (1, 0));
    }
}

#[test]
fn a_reply_before_the_message_is_complete_counts() {
    // It answers DATA twice and closes, while a message is under way that no buffer can hold.
    let refusal = "354 go\r\n552 5.3.4 too big";
    let server = mail_server(Plan { extensions: vec!["AUTH PLAIN"], ..Plan::when("DATA", say(refusal)) });
    let large = message().text("x".repeat(8_000_000));
    // Much time, because a slow machine needs more than a second to write such a message.
    let mailculvert = start(in_memory([smtp(server.port)]).timeout(Duration::from_secs(20)));
    let error = fails(mailculvert.send(&large), ErrorCode::Rejected);
    assert!(error.to_string().contains("552 5.3.4 too big"), "{error}");
}

/// Accepts everything up to DATA, and then says these with a pause between. It neither reads on nor closes.
fn stubborn_server(after_data: &'static [&'static str]) -> Account {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut tcp, _) = listener.accept().unwrap();
        tcp.write_all(b"220 ready\r\n").unwrap();
        for reply in ["250 hello\r\n", "250 ok\r\n", "250 ok\r\n", ""] {
            let mut line = Vec::new();
            while !line.ends_with(b"\r\n") {
                let mut byte = [0];
                tcp.read_exact(&mut byte).unwrap();
                line.push(byte[0]);
            }
            tcp.write_all(reply.as_bytes()).unwrap();
        }
        for part in after_data {
            tcp.write_all(part.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(400));
        }
        std::thread::sleep(Duration::from_secs(60));
    });
    Account::smtp("127.0.0.1", port, "a@example.com").security(Security::None).name("first")
}

#[test]
fn a_refusal_while_the_message_is_written_leaves_time_for_the_next_account() {
    let cases: [&[&str]; 3] = [
        &["354 go\r\n552 5.3.4 too big\r\n"],
        &["354 go\r\n", "552 5.3.4 too big\r\n"],
        &["354 go\r\n552 5.", "3.4 too ", "big\r\n"],
    ];
    let large = message().text("x".repeat(12_000_000));
    for after_data in cases {
        let second = vendor(|_, _| brevo_ok());
        let accounts = [stubborn_server(after_data), brevo(&second.url()).name("second")];
        let receipt = start(in_memory(accounts).timeout(Duration::from_secs(20))).send(&large).unwrap();
        assert_eq!(outcomes(&receipt.attempts), ["first unsuitable", "second accepted"]);
        assert_eq!(receipt.attempts[0].reason, "552 5.3.4 too big");
    }
}

#[test]
fn the_final_dot_is_not_written_when_the_time_is_over() {
    let server = mail_server(Plan::default());
    let to = Server { host: "127.0.0.1".to_owned(), port: server.port, security: Security::None, credentials: None };
    let mut session = Session::open(Provider::Smtp, &to, Instant::now() + Duration::from_secs(5)).unwrap();
    session.deadline = Instant::now();
    // Nothing to write, so only the look at the time can say it.
    let trouble = session.write_message("").unwrap_err();
    assert!(matches!(trouble, Trouble::Broken(_)), "{trouble:?}");
}

#[test]
fn an_account_that_hangs_until_the_end_of_the_call_is_not_the_first_of_the_next() {
    let server = mail_server(Plan::when("GREETING", Say::Hang));
    let second = vendor(|_, _| brevo_ok());
    let accounts = [smtp(server.port).name("first"), brevo(&second.url()).name("second")];
    let mailculvert = start(in_memory(accounts).timeout(Duration::from_secs(1)));
    let error = fails(mailculvert.send(&message()), ErrorCode::Unavailable);
    assert_eq!(outcomes(error.attempts()), ["first transient"]);
    assert!(error.to_string().contains("second: not tried, the time was over"), "{error}");
    assert_eq!(mailculvert.send(&message()).unwrap().account, "second");
}

#[test]
fn a_goodbye_that_fails_changes_nothing() {
    for what in [Say::Close, Say::Hang, say("500 no")] {
        let server = mail_server(Plan::when("QUIT", what));
        assert_eq!(alone(smtp(server.port)).send(&message()).unwrap().accepted, ["b@example.net"]);
    }
}

#[test]
fn a_server_without_a_way_to_sign_in_gets_no_message() {
    let server = mail_server(Plan { extensions: vec!["AUTH CRAM-MD5"], ..Plan::default() });
    let error = fails(alone(smtp(server.port)).send(&message()), ErrorCode::Unavailable);
    assert!(error.to_string().contains("auth: the server offers neither"), "{error}");
    server.wait_for_quit();
    assert_eq!(server.commands(), ["EHLO [127.0.0.1]", "QUIT"]);
}

// TLS -------------------------------------------------------------------------------------------

fn secured(host: &str, port: u16, security: Security) -> Account {
    Account::smtp(host, port, "a@example.com").security(security).credentials("user", "canary-password")
}

#[test]
fn tls_from_the_start_and_starttls() {
    for security in [Security::Tls, Security::Starttls] {
        // An address in the certificate as well.
        for host in ["localhost", "127.0.0.1"] {
            let server = mail_server(Plan { security, ..Plan::default() });
            alone(secured(host, server.port, security)).send(&message()).unwrap();
            let expected = match security {
                Security::Tls => vec!["EHLO [127.0.0.1]".to_owned(), sign_in()],
                _ => ["EHLO [127.0.0.1]", "STARTTLS", "EHLO [127.0.0.1]", &sign_in()].map(str::to_owned).into(),
            };
            assert_eq!(server.commands()[..expected.len()], expected);
            assert_eq!(server.bodies().len(), 1);
        }
    }
}

#[test]
fn a_wrong_certificate_gets_neither_the_password_nor_the_message() {
    let unknown: &'static _ = Box::leak(Box::new(certificate(&["localhost"])));
    for security in [Security::Tls, Security::Starttls] {
        for (bad, says) in [(&*STRANGER, "not valid for name"), (unknown, "invalid peer certificate")] {
            let server = mail_server(Plan { security, certificate: bad, ..Plan::default() });
            let result = alone(secured("localhost", server.port, security)).send(&message());
            let error = fails(result, ErrorCode::Unavailable);
            assert!(error.to_string().contains(says), "{error}");
            let commands = server.commands();
            assert!(!commands.iter().any(|one| one.starts_with("AUTH") || one.starts_with("MAIL")), "{commands:?}");
        }
    }
}

#[test]
fn without_starttls_or_with_text_injected_behind_it_nothing_is_sent() {
    let without = mail_server(Plan::default());
    let error =
        fails(alone(secured("127.0.0.1", without.port, Security::Starttls)).send(&message()), ErrorCode::Unavailable);
    assert!(error.to_string().contains("does not offer STARTTLS"), "{error}");
    without.wait_for_quit();
    assert_eq!(without.commands(), ["EHLO [127.0.0.1]", "QUIT"]);
    let injected = mail_server(Plan {
        security: Security::Starttls,
        certificate: &LOCALHOST,
        ..Plan::when("STARTTLS", say("220 go\r\n250 injected"))
    });
    let error =
        fails(alone(secured("127.0.0.1", injected.port, Security::Starttls)).send(&message()), ErrorCode::Unavailable);
    assert!(error.to_string().contains("text after STARTTLS"), "{error}");
    assert!(!injected.commands().iter().any(|one| one.starts_with("AUTH")));
}

#[test]
fn verify_signs_in_and_says_goodbye() {
    let good = mail_server(Plan::default());
    let bad = mail_server(Plan::when("AUTH", say("535 5.7.8 canary-password is wrong")));
    let result = &alone(smtp(good.port)).verify()[0];
    assert!(result.ok && result.reason.is_empty());
    let result = &alone(smtp(bad.port)).verify()[0];
    assert_eq!((result.ok, result.reason.as_str()), (false, "535 5.7.8 *** is wrong"));
    good.wait_for_quit();
    assert_eq!(good.commands(), ["EHLO [127.0.0.1]", &sign_in(), "QUIT"]);
}
