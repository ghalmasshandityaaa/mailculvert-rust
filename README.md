# mailculvert

Send email from Rust through your own free accounts. The library counts what each account has sent, stays below its limits, and goes on with the next account when one is full or fails.

- **No server and no queue.** It runs inside your application, blocking or with tokio.
- **Limits hold** across processes, restarts and crashes.
- **Nothing is sent twice.** When an answer is lost, the library does not guess: it tells you that the message may have been sent.

> The providers were tested against local servers that answer as documented, not yet against the real services.

## Install

Needs Rust 1.85 or newer.

```sh
cargo add mailculvert
```

## Use

```rust,no_run
use mailculvert::{Account, Mailculvert, Message};

struct Config {
    gmail_user: String,
    gmail_app_password: String,
    resend_key: String,
}

fn greet(config: Config) -> Result<(), mailculvert::Error> {
    let mailculvert = Mailculvert::new([
        Account::gmail(config.gmail_user, config.gmail_app_password, "My App <me@gmail.com>"),
        Account::resend(config.resend_key, "My App <hi@example.com>"),
    ])?;

    mailculvert.send(&Message::new("ann@example.net", "Hello").text("Hi Ann"))?;
    Ok(())
}
```

Make one `Mailculvert` and share it. A clone is cheap and is the same one.

The library never reads environment variables or files for its configuration. Your application has its own names for these values and passes them in. A missing, empty or unknown field is an error at once, and names the field.

### With axum and tokio

```sh
cargo add mailculvert --features tokio
```

```rust,ignore
use axum::{Router, extract::State, http::StatusCode, routing::post};
use mailculvert::{Account, Mailculvert, Message};

async fn welcome(State(mail): State<Mailculvert>) -> StatusCode {
    let message = Message::new("ann@example.net", "Welcome").html("<p>Hi Ann</p>");
    match mail.send_async(message).await {
        Ok(_) => StatusCode::NO_CONTENT,
        Err(error) => {
            eprintln!("{}: {error}", error.code());
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

fn app(resend_key: &str) -> Result<Router, mailculvert::Error> {
    let mail = Mailculvert::new([Account::resend(resend_key, "My App <hi@example.com>")])?;
    Ok(Router::new().route("/welcome", post(welcome)).with_state(mail))
}
```

`send_async`, `usage_async` and `verify_async` run on tokio's threads for blocking work. **Dropping the future does not stop the message**: when a client disconnects, the message is still sent and counted. Only the result is lost, and `on_event` still hears of it.

### From a configuration file

`Options` and `Account` implement `serde::Deserialize`, so they can be a field of your own configuration:

```toml
[[mail.accounts]]
provider = "gmail"
username = "me@gmail.com"
password = "abcd efgh ijkl mnop"
from = "My App <me@gmail.com>"
```

### Message

| Method | |
|---|---|
| `Message::new(to, subject)`, `to`, `cc`, `bcc` | Each adds one address, 50 in all: `"a@b.c"`, `"Name <a@b.c>"` or `("Name", "a@b.c")` |
| `text`, `html` | One of them or both |
| `reply_to`, `header` | Each header name once |
| `attachment(Attachment::new(filename, bytes))` | 25 MB in all. With a `content_id` the HTML can show it: `<img src="cid:logo">` |
| `from` | Only accounts that may send as this address are used |
| `accounts` | Use only the accounts with these names |
| `idempotency_key` | The same key is sent once within 24 hours |

The `Receipt` has `id`, `account`, `provider`, `message_id`, `accepted`, `rejected`, `attempts` and `duplicate`. `rejected` lists recipients that the provider refused while it took the others.

### Options

`Mailculvert::new` takes a list of accounts, or `Options::new(accounts)` with:

| Method | Default | |
|---|---|---|
| `strategy` | `Priority` | `Priority`: the order of the list. `RoundRobin`: the fewest messages in the last 24 hours, divided by `weight`. `LeastUsed`: the most room below the limits |
| `store` | files in `.mailculvert` | See [Stores](#stores) |
| `timeout` | 60 seconds | For a whole `send`. A short rate limit is waited for within this time. In serde it is `timeout_ms` |
| `on_event` | | Is called with an `Event`: `Sent`, `AttemptFailed`, `AccountBlocked`, `Failed` or `StoreError`. Never holds recipients, content or credentials |

### Other calls

- `usage()`: what each account has used, what is left and when it comes back
- `verify()`: signs in to each account and sends nothing

## Providers

The limits are those of the free plans. Set `limits` if yours differ.

| `Account::` | Limits, in recipients |
|---|---|
| `gmail(username, password, from)` with an [app password](https://support.google.com/accounts/answer/185833) | 500 in 24 hours |
| `resend(api_key, from)` | 100 a day, 3000 a month |
| `brevo(api_key, from)` | 300 in 24 hours |
| `mailjet(api_key, secret_key, from)` | 200 in 24 hours, 6000 in 31 days |
| `smtp2go(api_key, from)` | 200 in 24 hours, 1000 in 31 days |
| `mailersend(api_key, from)` | 100 messages a day, 500 a month; at most 10 recipients each |
| `postmark(api_key, from)` with the server token | 100 in 31 days |
| `mailgun(api_key, domain, from)`, `region` `Us` or `Eu` | 100 in 24 hours |
| `sendgrid(api_key, from)`, `region` `Global` or `Eu` | 100 in 24 hours (trial) |
| `smtp(host, port, from)`, `credentials(username, password)`, `security` | none |

`from` is the sender that the provider has verified. Every account also takes:

| Method | |
|---|---|
| `senders` | More addresses, or `@example.com`, that this account may send as |
| `name` | Its name in receipts, events and the store. Needed when two accounts have the same provider |
| `limits` | `[Limit::recipients(100, Per::Day)]` or `Limit::messages`. `Per`: `Hour`, `Day`, `Month` (UTC), `Rolling24h`, `Rolling31d`. `[]` for no limit |
| `weight` | For `RoundRobin` |
| `base_url` | For HTTP providers: another scheme and host, for tests and regional hosts |

- **Free hosts often block SMTP** (Render, Railway and others). `gmail` and `smtp` need it, all others use HTTPS.
- Certificates are checked against the public authorities that are built in ([webpki-roots](https://crates.io/crates/webpki-roots)), not against those of the system. A server with a certificate of a company's own authority cannot be used.
- For `smtp`, `security` is `Tls` (default for port 465) or `Starttls` (default otherwise, and required then). `None` works for `localhost` only.
- Mail that you send with the same account from elsewhere is not counted here.
- Brevo takes only [some types of files](https://developers.brevo.com/reference/send-transac-email) and no inline ones. Such a message goes to another account.

## Stores

The store holds the counts and the idempotency keys, with the addresses of the recipients for up to 24 hours. **All applications that use one account must share one store**, or they exceed its limits together.

| Where you run | Store | Feature |
|---|---|---|
| One machine with a disk that stays | Nothing to do: files in `.mailculvert` below the working directory, or `FileStore::new("/var/lib/my-app/mail")` | |
| | `SqliteStore::new(connection)` | `sqlite`, or `sqlite-bundled` to compile SQLite in |
| A free host or serverless, whose disk is wiped; several machines | `PostgresStore::new(connect)` | `postgres` |
| | `MysqlStore::new(pool)` | `mysql` (needs Rust 1.88) |
| | your `sqlx` pool: [an example to copy](examples/sqlx_store.rs) | `tokio` |
| Tests | `MemoryStore::default()`. It forgets everything on a restart | |

```rust,ignore
use mailculvert::{Mailculvert, Options, PostgresStore};
use postgres::{Client, NoTls};

let store = PostgresStore::new(move || Client::connect(&database_url, NoTls));
let mailculvert = Mailculvert::new(Options::new(accounts).store(store))?;
```

- The stores take the types of the crates `rusqlite`, `postgres` and `mysql`, so your application depends on them as well. They create the table `mailculvert_state` if it is missing; `with_table` chooses another name.
- `FileStore` works on **local disks only**, not on network disks (NFS, SMB) or synchronised folders. Several processes, and containers that share a local volume, can use one directory. The directory belongs to the store alone: keep no other files in it, and keep it out of what your web server publishes.
- For `PostgresStore`, put `?connect_timeout=5&tcp_user_timeout=10000` into the URL. Without it, a connection that a firewall drops in the middle of a statement can stop the store for many minutes.
- When the store cannot be read or written, nothing is sent.
- A store of your own implements the trait `Store` with `load` and `save`.

## Errors

An `Error` has `code()`, `attempts()` and sometimes `retry_at()`.

| `ErrorCode::` | Meaning | Was it sent? |
|---|---|---|
| `InvalidConfig`, `InvalidMessage` | A mistake in the call | no |
| `Rejected` | Refused for good, by a provider or by every account | no |
| `QuotaExhausted` | Every usable account is at its limit. `retry_at` says when one is free | no |
| `Unavailable` | All accounts failed or are blocked for now. `retry_at` says when to try again | no |
| `Unknown` | The message was handed over and the answer was lost | **maybe**. The library never sends it again by itself |
| `InProgress` | The same idempotency key is being sent now | by the other call |
| `IdempotencyConflict` | The same key was used for other content | no |
| `Store` | The store cannot be read or written | no |

There is no queue. To send later, use the job system that you have:

```rust
use std::time::SystemTime;
use mailculvert::{Error, Mailculvert, Message};

fn send_or_postpone(
    mailculvert: &Mailculvert,
    message: Message,
    postpone: impl Fn(Message, SystemTime),
) -> Result<(), Error> {
    let Err(error) = mailculvert.send(&message) else {
        return Ok(());
    };
    let at = error.retry_at().ok_or(error)?;
    postpone(message, at);
    Ok(())
}
```

## What is not here

A queue and scheduled retries, templates, bounces and webhooks, OAuth (so no personal Outlook and no Microsoft 365), connection pooling, a dashboard. If you need these, use the Mailculvert gateway, a server of its own.

## License

[Apache-2.0](LICENSE)
