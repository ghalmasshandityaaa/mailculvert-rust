use serde::Deserialize;

/// An email address, with or without a name.
///
/// Comes from a text such as `ann@example.net` or `Ann <ann@example.net>`, or from a pair of name and
/// address. It is checked when it is used, not here.
///
/// ```
/// use mailculvert::Address;
///
/// let plain = Address::from("ann@example.net");
/// let named = Address::from("Ann <ann@example.net>");
/// let pair = Address::from(("Lee, Ann", "ann@example.net"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(from = "Input")]
pub struct Address(Input);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(untagged)]
enum Input {
    Text(String),
    Parts(Parts),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
struct Parts {
    #[serde(default)]
    name: String,
    address: String,
}

impl From<Input> for Address {
    fn from(input: Input) -> Self {
        Self(input)
    }
}

impl From<&str> for Address {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl From<String> for Address {
    fn from(text: String) -> Self {
        Self(Input::Text(text))
    }
}

impl<N: Into<String>, A: Into<String>> From<(N, A)> for Address {
    fn from((name, address): (N, A)) -> Self {
        let (name, address) = (name.into(), address.into());
        Self(Input::Parts(Parts { name, address }))
    }
}

/// A checked address.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Mailbox {
    /// Empty without a name.
    pub name: String,
    pub address: String,
}

/// What is wrong, as the end of a sentence that begins with the field. Never holds the value.
type Fault = &'static str;

impl Address {
    pub(crate) fn check(&self) -> Result<Mailbox, Fault> {
        match &self.0 {
            Input::Text(text) => read(text),
            Input::Parts(Parts { name, address }) => {
                Ok(Mailbox { name: check_name(name)?.to_owned(), address: check_address(address)?.to_owned() })
            }
        }
    }
}

fn read(text: &str) -> Result<Mailbox, Fault> {
    let Some(inner) = text.strip_suffix('>') else {
        return Ok(Mailbox { name: String::new(), address: check_address(text)?.to_owned() });
    };
    let (name, address) = inner.rsplit_once('<').ok_or("has a > without a <")?;
    let address = check_address(address)?.to_owned();
    let name = check_name(name.trim_matches([' ', '\t']))?;
    if let Some(quoted) = name.strip_prefix('"') {
        let name = unquote(quoted).ok_or("has a name whose quotes do not match")?;
        return Ok(Mailbox { name, address });
    }
    // A comma may be the end of another address, which would get no mail.
    if name.contains(['"', ',', ';', '<', '>']) {
        return Err("has a name with , ; \" < or >, which must be in quotes or given as a pair of name and address");
    }
    let name = name.to_owned();
    Ok(Mailbox { name, address })
}

/// What stands before the closing quote, which must be the last character.
fn unquote(quoted: &str) -> Option<String> {
    let mut name = String::with_capacity(quoted.len());
    let mut rest = quoted.chars();
    loop {
        match rest.next()? {
            '\\' => name.push(rest.next()?),
            '"' => return rest.next().is_none().then_some(name),
            other => name.push(other),
        }
    }
}

fn check_name(name: &str) -> Result<&str, Fault> {
    if name.contains(char::is_control) {
        return Err("has a name with a control character");
    }
    Ok(name)
}

fn check_address(address: &str) -> Result<&str, Fault> {
    if address.contains(char::is_control) {
        return Err("contains a control character");
    }
    let (local, domain) = address
        .split_once('@')
        .filter(|(local, domain)| !local.is_empty() && !domain.is_empty() && !domain.contains('@'))
        .ok_or("is not of the form name@domain")?;
    if !domain.is_ascii() {
        return Err("has a domain that is not ASCII: give it in punycode (xn--)");
    }
    if !local.is_ascii() {
        return Err("has a part before the @ that is not ASCII");
    }
    if address.contains([' ', '<', '>', '(', ')', ',', ';', ':', '\\', '"', '[', ']']) {
        return Err("contains a character that is not allowed");
    }
    if local.len() > 64 || address.len() > 254 {
        return Err("is too long");
    }
    let is_number = |label: &str| label.bytes().all(|byte| byte.is_ascii_digit());
    match domain.rsplit_once('.') {
        Some((_, last)) if !is_number(last) && domain.split('.').all(is_label) => Ok(address),
        _ => Err("has no valid domain"),
    }
}

fn is_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

pub(crate) fn domain_of(address: &str) -> &str {
    address.split_once('@').map_or("", |(_, domain)| domain)
}

/// Two spellings of one mailbox give the same text.
pub(crate) fn same_mailbox(address: &str) -> String {
    let mut same = address.to_owned();
    let at = address.find('@').unwrap_or(0);
    same[at..].make_ascii_lowercase();
    same
}
