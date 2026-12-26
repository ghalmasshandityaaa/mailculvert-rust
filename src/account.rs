use std::collections::HashSet;
use std::fmt;

use serde::de::{Deserializer, Error as _};
use serde::{Deserialize, Serialize};

use crate::address::{Address, Mailbox, domain_of, same_mailbox};
use crate::encoding::base64;
use crate::http::Url;
use crate::message::is_visible;
use crate::net::is_loopback;
use crate::providers::Facts;
use crate::smtp::Server;
use crate::{Limit, Provider};

/// The keys of the store have 255 characters in SQL.
const MAX_NAME: usize = 200;

/// How an account of [`Provider::Smtp`] protects its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Security {
    /// TLS from the first byte on. The default for port 465.
    Tls,
    /// TLS after a greeting in plain text. The default for other ports. Without TLS nothing is sent.
    Starttls,
    /// No TLS. For a server on this machine only.
    None,
}

/// Where a provider keeps an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Region {
    /// The default of Mailgun.
    Us,
    /// The European Union, for Mailgun and SendGrid.
    Eu,
    /// The default of SendGrid.
    Global,
}

/// Access to a provider, with the values of your own configuration.
///
/// It is checked by [`Mailculvert::new`](crate::Mailculvert::new). With serde it has the field `provider`
/// and the names of the parameters and methods here; an unknown field is an error.
///
/// ```
/// use mailculvert::{Account, Limit, Per};
///
/// let account = Account::resend("re_123", "My App <hi@example.com>")
///     .name("newsletter")
///     .limits([Limit::recipients(1000, Per::Day)]);
/// ```
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[must_use]
pub struct Account {
    provider: Provider,
    from: Address,
    #[serde(default)]
    senders: Vec<String>,
    name: Option<String>,
    limits: Option<Vec<Limit>>,
    weight: Option<u32>,
    username: Option<String>,
    #[serde(default, deserialize_with = "secret")]
    password: Option<String>,
    #[serde(default, deserialize_with = "secret")]
    api_key: Option<String>,
    #[serde(default, deserialize_with = "secret")]
    secret_key: Option<String>,
    domain: Option<String>,
    region: Option<Region>,
    base_url: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    security: Option<Security>,
}

/// The error of serde would show the value.
fn secret<'de, D: Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(from).map_err(|_| D::Error::custom("a password or key is not text"))
}

impl Account {
    fn new(provider: Provider, from: impl Into<Address>) -> Self {
        Self {
            provider,
            from: from.into(),
            senders: Vec::new(),
            name: None,
            limits: None,
            weight: None,
            username: None,
            password: None,
            api_key: None,
            secret_key: None,
            domain: None,
            region: None,
            base_url: None,
            host: None,
            port: None,
            security: None,
        }
    }

    fn with_key(provider: Provider, api_key: impl Into<String>, from: impl Into<Address>) -> Self {
        Self { api_key: Some(api_key.into()), ..Self::new(provider, from) }
    }

    /// Gmail, with an [app password](https://support.google.com/accounts/answer/185833).
    /// 500 recipients in 24 hours.
    pub fn gmail(username: impl Into<String>, password: impl Into<String>, from: impl Into<Address>) -> Self {
        Self::new(Provider::Gmail, from).credentials(username, password)
    }

    /// Resend. 100 recipients a day, 3000 a month.
    pub fn resend(api_key: impl Into<String>, from: impl Into<Address>) -> Self {
        Self::with_key(Provider::Resend, api_key, from)
    }

    /// Brevo. 300 recipients in 24 hours.
    pub fn brevo(api_key: impl Into<String>, from: impl Into<Address>) -> Self {
        Self::with_key(Provider::Brevo, api_key, from)
    }

    /// Mailjet. 200 recipients in 24 hours, 6000 in 31 days.
    pub fn mailjet(api_key: impl Into<String>, secret_key: impl Into<String>, from: impl Into<Address>) -> Self {
        Self { secret_key: Some(secret_key.into()), ..Self::with_key(Provider::Mailjet, api_key, from) }
    }

    /// SMTP2GO. 200 recipients in 24 hours, 1000 in 31 days.
    pub fn smtp2go(api_key: impl Into<String>, from: impl Into<Address>) -> Self {
        Self::with_key(Provider::Smtp2go, api_key, from)
    }

    /// MailerSend. 100 messages a day, 500 a month, with at most 10 recipients each.
    pub fn mailersend(api_key: impl Into<String>, from: impl Into<Address>) -> Self {
        Self::with_key(Provider::Mailersend, api_key, from)
    }

    /// Postmark, with the token of the server. 100 recipients in 31 days.
    pub fn postmark(api_key: impl Into<String>, from: impl Into<Address>) -> Self {
        Self::with_key(Provider::Postmark, api_key, from)
    }

    /// Mailgun, with the domain that sends. 100 recipients in 24 hours.
    pub fn mailgun(api_key: impl Into<String>, domain: impl Into<String>, from: impl Into<Address>) -> Self {
        Self { domain: Some(domain.into()), ..Self::with_key(Provider::Mailgun, api_key, from) }
    }

    /// SendGrid. 100 recipients in 24 hours, the limit of its trial.
    pub fn sendgrid(api_key: impl Into<String>, from: impl Into<Address>) -> Self {
        Self::with_key(Provider::Sendgrid, api_key, from)
    }

    /// Any SMTP server. Without a limit.
    pub fn smtp(host: impl Into<String>, port: u16, from: impl Into<Address>) -> Self {
        Self { host: Some(host.into()), port: Some(port), ..Self::new(Provider::Smtp, from) }
    }

    /// For [`smtp`](Self::smtp): how to sign in. In serde they are `username` and `password`.
    pub fn credentials(mut self, username: impl Into<String>, password: impl Into<String>) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }

    /// For [`smtp`](Self::smtp): how the connection is protected.
    pub fn security(mut self, security: Security) -> Self {
        self.security = Some(security);
        self
    }

    /// For [`mailgun`](Self::mailgun) and [`sendgrid`](Self::sendgrid).
    pub fn region(mut self, region: Region) -> Self {
        self.region = Some(region);
        self
    }

    /// For providers over HTTPS: scheme and host in place of the usual ones, for tests and regional hosts.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// More addresses, or domains such as `@example.com`, that this account may send as.
    pub fn senders<S: Into<String>>(mut self, senders: impl IntoIterator<Item = S>) -> Self {
        self.senders = senders.into_iter().map(Into::into).collect();
        self
    }

    /// Its name in results, events and the store. Needed when two accounts have the same provider.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Replaces the limits of the free plan. An empty list means no limit.
    pub fn limits(mut self, limits: impl IntoIterator<Item = Limit>) -> Self {
        self.limits = Some(limits.into_iter().collect());
        self
    }

    /// For [`Strategy::RoundRobin`](crate::Strategy::RoundRobin): an account with the weight 2 sends twice as much
    /// as one with 1, which is the default.
    pub fn weight(mut self, weight: u32) -> Self {
        self.weight = Some(weight);
        self
    }
}

/// Without credentials.
impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("provider", &self.provider)
            .field("name", &self.name)
            .field("from", &self.from)
            .finish_non_exhaustive()
    }
}

/// A checked account.
pub(crate) struct Checked {
    pub name: String,
    pub provider: Provider,
    pub facts: Facts,
    pub from: Mailbox,
    /// Mailboxes and `@domain`s as `same_mailbox` writes them.
    senders: HashSet<String>,
    pub limits: Vec<Limit>,
    pub weight: u32,
    /// What no text may show, the longest first.
    pub secrets: Vec<String>,
    // For providers over HTTP. Those that a provider does not have are empty.
    pub api_key: String,
    pub secret_key: String,
    pub domain: String,
    pub region: Option<Region>,
    pub base_url: Option<String>,
    /// For providers over SMTP.
    pub server: Option<Server>,
}

/// A field and what is wrong with it.
type Fault = (&'static str, String);

fn fault<T>(field: &'static str, problem: impl Into<String>) -> Result<T, Fault> {
    Err((field, problem.into()))
}

impl Account {
    pub(crate) fn check(&self, number: usize) -> Result<Checked, String> {
        self.read().map_err(|(field, problem)| format!("account {number} ({}): \"{field}\" {problem}", self.provider))
    }

    fn read(&self) -> Result<Checked, Fault> {
        let facts = self.provider.facts();
        self.check_fields(&facts)?;
        let from = self.from.check().map_err(|problem| ("from", problem.to_owned()))?;
        let mut senders = HashSet::from([same_mailbox(&from.address)]);
        for sender in &self.senders {
            // A domain is checked as part of an address.
            let whole = if sender.starts_with('@') { format!("x{sender}") } else { sender.clone() };
            let mailbox = Address::from(whole).check().map_err(|problem| ("senders", problem.to_owned()))?;
            let same = same_mailbox(&mailbox.address);
            senders.insert(if sender.starts_with('@') { same[1..].to_owned() } else { same });
        }
        let limits = self.limits.clone().unwrap_or_else(|| facts.limits.clone());
        if limits.iter().any(|limit| limit.max == 0) {
            return fault("limits", "has a \"max\" of 0");
        }
        if self.weight == Some(0) {
            return fault("weight", "is 0");
        }
        let server = if facts.api.is_none() { Some(self.server()?) } else { None };
        let base_url = self.base_url.as_deref().map(|url| {
            Url::parse(url).map_err(|problem| ("base_url", problem.to_owned()))?;
            Ok(url.trim_end_matches('/').to_owned())
        });

        let mut name = self.provider.to_string();
        if let Some(Server { host, credentials, .. }) = &server {
            if let Some((username, _)) = credentials {
                name += &format!(":{}", username.to_lowercase());
            }
            if self.provider == Provider::Smtp {
                name += &format!("@{}", host.to_lowercase());
            }
        }
        let name = self.name.clone().unwrap_or(name);
        if name.chars().count() > MAX_NAME {
            return fault("name", format!("is needed, with at most {MAX_NAME} characters"));
        }
        Ok(Checked {
            name,
            provider: self.provider,
            from,
            senders,
            limits,
            weight: self.weight.unwrap_or(1),
            secrets: self.secrets(),
            api_key: self.api_key.clone().unwrap_or_default(),
            secret_key: self.secret_key.clone().unwrap_or_default(),
            domain: self.domain.clone().unwrap_or_default(),
            region: self.region,
            base_url: base_url.transpose()?,
            server,
            facts,
        })
    }

    /// Whether each field belongs to the provider, is there, and is harmless in a header line or a path.
    fn check_fields(&self, facts: &Facts) -> Result<(), Fault> {
        let is_plain = |text: &str| !text.contains(char::is_control);
        let is_domain = |text: &str| {
            text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
                && !text.starts_with(['.', '-'])
        };
        let is_host = |text: &str| text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".:_-".contains(&byte));
        type Pattern<'a> = &'a dyn Fn(&str) -> bool;
        let texts: [(&'static str, &Option<String>, Pattern<'_>); 7] = [
            ("username", &self.username, &is_plain),
            ("password", &self.password, &is_plain),
            ("api_key", &self.api_key, &is_visible),
            ("secret_key", &self.secret_key, &is_visible),
            ("domain", &self.domain, &is_domain),
            ("host", &self.host, &is_host),
            ("base_url", &self.base_url, &|url| !url.contains('?')),
        ];
        let is_known = |field| facts.required.contains(&field) || facts.optional.contains(&field);
        let others =
            [("region", self.region.is_some()), ("port", self.port.is_some()), ("security", self.security.is_some())];
        let given = texts.iter().map(|(field, value, _)| (*field, value.is_some())).chain(others);
        for (field, is_given) in given {
            if is_given && !is_known(field) {
                return fault(field, format!("is not a field of {}", self.provider));
            }
            if !is_given && facts.required.contains(&field) {
                return fault(field, "is missing or empty");
            }
        }
        for (field, value, is_allowed) in texts {
            match value.as_deref() {
                Some("") => return fault(field, "is missing or empty"),
                Some(text) if !is_allowed(text) => {
                    return fault(field, "has a character that is not allowed");
                }
                _ => {}
            }
        }
        if let Some(name) = &self.name {
            if name.is_empty() || !is_plain(name) {
                return fault("name", "is empty or has a control character");
            }
        }
        if self.region.is_some_and(|region| !facts.regions.contains(&region)) {
            return fault("region", format!("is not one of {:?}", facts.regions).to_lowercase());
        }
        Ok(())
    }

    /// Only after `check_fields`.
    fn server(&self) -> Result<Server, Fault> {
        let credentials = match (&self.username, &self.password) {
            (Some(username), Some(password)) => Some((username.clone(), password.clone())),
            (None, None) => None,
            (None, _) => return fault("username", "is missing or empty"),
            (_, None) => return fault("password", "is missing or empty"),
        };
        if self.provider == Provider::Gmail {
            let (username, password) = credentials.expect("both are required");
            Address::from(username.as_str()).check().map_err(|problem| ("username", problem.to_owned()))?;
            // Google shows an app password in groups of four.
            let password = password.replace(' ', "");
            if password.is_empty() {
                return fault("password", "is missing or empty");
            }
            return Ok(Server {
                host: "smtp.gmail.com".to_owned(),
                port: 465,
                security: Security::Tls,
                credentials: Some((username, password)),
            });
        }
        let host = self.host.clone().expect("it is required");
        let port = self.port.filter(|port| *port > 0).ok_or(("port", "is 0".to_owned()))?;
        let usual = if port == 465 { Security::Tls } else { Security::Starttls };
        let security = self.security.unwrap_or(usual);
        if security == Security::None && !is_loopback(&host) {
            return fault("security", "can be \"none\" for this machine only (localhost)");
        }
        Ok(Server { host, port, security, credentials })
    }

    fn secrets(&self) -> Vec<String> {
        let mut secrets = Vec::new();
        if let Some(password) = &self.password {
            let username = self.username.as_deref().unwrap_or("");
            let used = match self.provider {
                Provider::Gmail => password.replace(' ', ""),
                _ => String::new(),
            };
            for password in [&used, password].into_iter().filter(|one| !one.is_empty()) {
                secrets.push(base64(format!("\0{username}\0{password}")));
                secrets.push(base64(password));
                secrets.push(password.clone());
            }
        }
        if let Some(key) = &self.api_key {
            let secret_key = self.secret_key.as_deref().unwrap_or("");
            secrets.push(base64(format!("{key}:{secret_key}")));
            secrets.push(base64(format!("api:{key}")));
            secrets.extend([key.clone(), secret_key.to_owned()]);
        }
        secrets.retain(|secret| !secret.is_empty());
        // A part of one that contains another would stay otherwise.
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets
    }
}

impl Checked {
    pub fn may_send_as(&self, address: &str) -> bool {
        let mailbox = same_mailbox(address);
        self.senders.contains(&format!("@{}", domain_of(&mailbox))) || self.senders.contains(&mailbox)
    }
}
