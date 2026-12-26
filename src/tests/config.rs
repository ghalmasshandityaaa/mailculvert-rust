use std::time::Duration;

use super::support::{directory, fails, in_memory};
use crate::{Account, ErrorCode, FileStore, Limit, Mailculvert, Options, Per, Region, Security};

const FROM: &str = "Shop <shop@example.com>";

fn resend() -> Account {
    Account::resend("re_canary", FROM)
}
fn smtp() -> Account {
    Account::smtp("mail.example.com", 587, FROM)
}

#[test]
fn names_limits_and_servers_that_nobody_wrote_down() {
    let check = |account: Account| account.check(1).unwrap();
    let gmail = check(Account::gmail("Me@gmail.com", "abcd efgh ijkl mnop", FROM));
    let server = gmail.server.unwrap();
    assert_eq!((server.host.as_str(), server.port, server.security), ("smtp.gmail.com", 465, Security::Tls));
    assert_eq!(server.credentials.unwrap(), ("Me@gmail.com".into(), "abcdefghijklmnop".into()));
    assert_eq!(gmail.limits, [Limit::recipients(500, Per::Rolling24h)]);
    let with_user = Account::smtp("Mail.example.com", 465, FROM).credentials("U", "p");
    let named = [
        (gmail.name, "gmail:me@gmail.com"),
        (check(resend()).name, "resend"),
        (check(smtp()).name, "smtp@mail.example.com"),
        (check(with_user.clone()).name, "smtp:u@mail.example.com"),
        (check(resend().name("second")).name, "second"),
    ];
    for (found, expected) in named {
        assert_eq!(found, expected);
    }
    assert!(check(smtp()).server.unwrap().security == Security::Starttls);
    assert!(check(with_user).server.unwrap().security == Security::Tls);
    assert_eq!(check(resend().limits([])).limits, []);
    let base_url = check(resend().base_url("https://eu.example.com/")).base_url;
    assert_eq!(base_url.unwrap(), "https://eu.example.com");
}

#[test]
fn mistakes_name_the_field_and_not_the_value() {
    let mailgun = |domain: &str| Account::mailgun("k", domain, FROM);
    let cases: Vec<(Options, &str)> = vec![
        (in_memory([]), "\"accounts\""),
        (in_memory([resend()]).timeout(Duration::ZERO), "timeout"),
        (in_memory([resend()]).timeout(Duration::MAX), "timeout"),
        (in_memory([smtp(), Account::resend("", FROM)]), "account 2 (resend): \"api_key\" is missing or empty"),
        (in_memory([Account::resend("re_canary\n", FROM)]), "\"api_key\" has a character"),
        (in_memory([resend().credentials("canary", "canary")]), "\"username\" is not a field of resend"),
        (in_memory([resend().region(Region::Eu)]), "\"region\" is not a field of resend"),
        (in_memory([Account::resend("k", "canary")]), "\"from\" is not of the form"),
        (in_memory([resend().senders(["@canary"])]), "\"senders\" has no valid domain"),
        (in_memory([resend().limits([Limit::messages(0, Per::Day)])]), "\"limits\""),
        (in_memory([resend().weight(0)]), "\"weight\""),
        (in_memory([resend().base_url("http://api.example.com")]), "\"base_url\" must begin with https"),
        (in_memory([resend().base_url("http://127.0.0.1.example.com")]), "\"base_url\" must begin with https"),
        (in_memory([resend().base_url("https://canary:canary@example.com")]), "\"base_url\""),
        (in_memory([resend().base_url("https://example.com/?canary")]), "\"base_url\""),
        (in_memory([resend().base_url("https://example.com\r\nx")]), "\"base_url\""),
        (in_memory([mailgun("mg.example.com").region(Region::Global)]), "\"region\" is not one of [us, eu]"),
        (in_memory([mailgun("a/../b")]), "\"domain\""),
        (in_memory([Account::smtp("a b", 25, FROM)]), "\"host\""),
        (in_memory([Account::smtp("mail.example.com", 0, FROM)]), "\"port\""),
        (in_memory([smtp().security(Security::None)]), "for this machine only"),
        (in_memory([smtp().credentials("canary", "")]), "\"password\" is missing or empty"),
        (in_memory([Account::gmail("canary", "canary", FROM)]), "\"username\""),
        (in_memory([Account::gmail("me@gmail.com", "  ", FROM)]), "\"password\" is missing or empty"),
        (in_memory([resend(), resend()]), "called \"resend\": give each a name"),
        (in_memory([resend().name("n".repeat(201))]), "\"name\""),
        (in_memory([resend().name("")]), "\"name\""),
    ];
    for (options, says) in cases {
        let error = fails(Mailculvert::new(options), ErrorCode::InvalidConfig).to_string();
        assert!(error.contains(says), "{error}\nshould contain {says}");
        assert!(!error.contains("canary"), "{error}");
    }
}

#[test]
fn options_come_from_the_configuration_of_the_application() {
    let read = |text: &str| serde_json::from_str::<Options>(text);
    let good = r#"{ "timeout_ms": 5000, "strategy": "least_used", "accounts": [
        { "provider": "mailgun", "api_key": "k", "domain": "mg.example.com", "region": "eu", "from": "a@example.com",
          "name": "x", "weight": 2, "senders": ["@example.com"], "limits": [{ "max": 5, "per": "31d", "count": "messages" }] },
        { "provider": "smtp", "host": "localhost", "port": 25, "security": "none", "username": "u", "password": "p",
          "from": { "name": "A, B", "address": "a@example.com" } }] }"#;
    let options = read(good).unwrap();
    assert_eq!(options.timeout, Duration::from_secs(5));
    let account = options.accounts[0].check(1).unwrap();
    assert_eq!(account.limits, [Limit::messages(5, Per::Rolling31d)]);
    Mailculvert::new(options).unwrap();

    for (bad, says) in [
        (r#"{ "accounts": [], "retries": 3 }"#, "retries"),
        (r#"{ "accounts": [{ "provider": "resend", "from": "a@example.com", "apikey": "canary" }] }"#, "apikey"),
        (r#"{ "accounts": [{ "provider": "resend", "from": "a@example.com", "api_key": 1234567 }] }"#, "not text"),
        (
            r#"{ "accounts": [{ "provider": "resend", "from": "a@example.com",
            "limits": [{ "max": 1, "per": "day", "cuont": "messages" }] }] }"#,
            "cuont",
        ),
    ] {
        let error = read(bad).unwrap_err().to_string();
        assert!(error.contains(says), "{error}");
        assert!(!error.contains("canary") && !error.contains("1234567"), "{error}");
    }
}

#[test]
fn nothing_shows_credentials() {
    let accounts =
        [Account::mailjet("key-canary", "secret-canary", FROM), Account::gmail("me@gmail.com", "pass canary", FROM)];
    let options = in_memory(accounts);
    let shown = format!("{options:?} {:?}", Mailculvert::new(options.clone()).unwrap());
    assert!(!shown.contains("canary"), "{shown}");
}

#[test]
fn making_one_writes_nothing() {
    let path = directory().join("state");
    Mailculvert::new(Options::new([resend()]).store(FileStore::new(&path))).unwrap();
    assert!(!path.exists());
}

#[cfg(all(feature = "sqlite", feature = "postgres"))]
#[test]
fn the_name_of_a_table_cannot_hold_sql() {
    use crate::{PostgresStore, SqliteStore};
    let connect = || postgres::Client::connect("", postgres::NoTls);
    for name in ["a\"; DROP", "a`b", "1a", "", &"a".repeat(64)] {
        fails(PostgresStore::with_table(connect, name), ErrorCode::InvalidConfig);
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        fails(SqliteStore::with_table(connection, name), ErrorCode::InvalidConfig);
    }
}
