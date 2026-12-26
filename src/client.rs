//! The way of a message through the accounts.

use std::collections::{BTreeMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::account::Checked;
use crate::encoding::{random_id, random_up_to, sha256};
use crate::error::{clean, whole_text};
use crate::http::{self, Request};
use crate::message::{Letter, Mail};
use crate::mime::push_mime;
use crate::options::{Event, EventHandler, EventKind};
use crate::providers::{Api, Reply, read_answer, request_to};
use crate::quota::{self, Reservation, State};
use crate::smtp::{self, Envelope, Server};
use crate::time::{from_millis, now};
use crate::{
    AccountUsage, Attempt, Error, ErrorCode, FileStore, LimitUsage, Message, Options, Outcome, Receipt, Rejected,
    Store, StoreError, Strategy, Verification, net,
};

const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
/// For the state after an answer, which is written even when the time of the call is over.
const AFTERMATH: Duration = Duration::from_secs(10);
/// A hand-over with less time than this, or than half of the timeout, would mostly end without an answer.
const HAND_OVER: Duration = Duration::from_secs(5);
/// Pauses before the same request goes to Resend again, which knows it by its key.
const RESEND_PAUSES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];
const KEY_LIFETIME: i64 = 86_400_000;
/// How long an account that refused a recipient for now is not tried for this message.
const DEFERRAL: i64 = 300_000;

pub(crate) struct Core {
    accounts: Vec<Checked>,
    strategy: Strategy,
    store: Arc<dyn Store>,
    timeout: Duration,
    on_event: Option<Arc<EventHandler>>,
    turns: Turns,
}

/// One message on its way.
struct Job<'a> {
    id: &'a str,
    mail: &'a Mail<'a>,
    recipients: Vec<String>,
    date: i64,
    attempts: Vec<Attempt>,
    deadline: Instant,
}

/// An account on the way of one message.
struct Candidate<'a> {
    /// In the list of the options.
    place: usize,
    account: &'a Checked,
    /// Written once it is needed.
    parcel: Option<Parcel<'a>>,
    /// Refused a recipient for now.
    deferred: Option<Waiting>,
}

/// A message as it goes to a provider.
enum Parcel<'a> {
    Http(&'static dyn Api, Request),
    Smtp(&'a Server, String),
}

/// Why an account could send the message, but not before `until`.
#[derive(Clone)]
struct Waiting {
    until: i64,
    reason: String,
    is_quota: bool,
}

impl Waiting {
    fn blocked(until: i64, reason: String) -> Self {
        let is_quota = quota::is_quota(&reason);
        Self { until, reason, is_quota }
    }
}

enum Turn {
    Sent(Receipt),
    Waiting(Waiting),
    Unsuitable,
}

/// A reservation that has been saved.
struct Taken {
    at: i64,
    recipients: u64,
    /// The account has failures in a row.
    has_failed: bool,
}

impl Core {
    pub fn new(options: Options) -> Result<Self, Error> {
        let invalid = |text: String| Error::new(ErrorCode::InvalidConfig, text);
        if options.accounts.is_empty() {
            return Err(invalid("\"accounts\" needs at least one account".into()));
        }
        if options.timeout < Duration::from_millis(1) || options.timeout > MAX_TIMEOUT {
            return Err(invalid("the timeout is not between a millisecond and a day".into()));
        }
        let mut accounts: Vec<Checked> = Vec::with_capacity(options.accounts.len());
        for (i, account) in options.accounts.iter().enumerate() {
            let account = account.check(i + 1).map_err(invalid)?;
            if accounts.iter().any(|other| other.name == account.name) {
                let name = account.name;
                return Err(invalid(format!("two accounts are called \"{name}\": give each a name")));
            }
            accounts.push(account);
        }
        Ok(Self {
            accounts,
            strategy: options.strategy,
            store: options.store.unwrap_or_else(|| Arc::new(FileStore::new(".mailculvert"))),
            timeout: options.timeout,
            on_event: options.on_event,
            turns: Turns::default(),
        })
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.accounts.iter().map(|account| account.name.as_str())
    }

    pub fn send(&self, message: &Message) -> Result<Receipt, Error> {
        let mail = message.check()?;
        let accounts = self.accounts_for(&mail)?;
        let id = random_id();
        let job = Job {
            id: &id,
            mail: &mail,
            recipients: mail.recipients(),
            date: now(),
            attempts: Vec::new(),
            deadline: Instant::now() + self.timeout,
        };
        let result = match mail.idempotency_key {
            None => self.deliver(job, accounts),
            Some(key) => self.send_once(&sha256(key), job, accounts),
        };
        if let Err(error) = &result {
            self.emit(&id, EventKind::Failed, None, format!("{}: {error}", error.code()));
        }
        result
    }

    pub fn usage(&self) -> Result<Vec<AccountUsage>, Error> {
        let deadline = Instant::now() + self.timeout;
        let usage_of = |account: &Checked| {
            let state = self.state_of(account, deadline)?;
            let now = now();
            let limits = account.limits.iter().map(|&limit| {
                let quota::Usage { used, remaining, resets_at } = quota::usage(limit, &state, now);
                LimitUsage { limit, used, remaining, resets_at: resets_at.map(from_millis) }
            });
            let is_blocked = state.blocked_until > now;
            Ok(AccountUsage {
                account: account.name.clone(),
                provider: account.provider,
                limits: limits.collect(),
                blocked_until: is_blocked.then(|| from_millis(state.blocked_until)),
                blocked_reason: if is_blocked { state.blocked_reason } else { String::new() },
            })
        };
        self.accounts.iter().map(usage_of).collect()
    }

    pub fn verify(&self) -> Vec<Verification> {
        let deadline = Instant::now() + self.timeout;
        let verify = |account: &Checked| {
            let result = match (account.facts.api, &account.server) {
                (Some(api), _) => match http::exchange(&request_to(account, api, api.probe(account)), deadline) {
                    Ok(answer) => api.probed(&answer),
                    Err(http::Failure::NotSent(why) | http::Failure::NoAnswer(why)) => Err(why),
                },
                (None, Some(server)) => smtp::verify(account.provider, server, deadline),
                (None, None) => unreachable!("a checked account has one of both"),
            };
            Verification {
                account: account.name.clone(),
                ok: result.is_ok(),
                reason: clean(&result.unwrap_or_else(|why| why), &account.secrets),
            }
        };
        thread::scope(|scope| {
            let all: Vec<_> = self.accounts.iter().map(|one| scope.spawn(move || verify(one))).collect();
            all.into_iter().map(|one| one.join().expect("it does not panic")).collect()
        })
    }

    fn accounts_for(&self, mail: &Mail<'_>) -> Result<Vec<Candidate<'_>>, Error> {
        let invalid = |text: &str| Error::new(ErrorCode::InvalidMessage, text);
        let names = mail.accounts;
        if !names.unwrap_or_default().iter().all(|name| self.names().any(|known| known == name)) {
            return Err(invalid("\"accounts\" names an account that does not exist"));
        }
        let is_usable = |account: &Checked| {
            names.is_none_or(|names| names.contains(&account.name))
                && mail.from.as_ref().is_none_or(|from| account.may_send_as(&from.address))
        };
        let usable = self.accounts.iter().enumerate().filter(|(_, account)| is_usable(account));
        let candidates: Vec<_> =
            usable.map(|(place, account)| Candidate { place, account, parcel: None, deferred: None }).collect();
        if candidates.is_empty() {
            return Err(invalid("no account may send as the \"from\" of the message"));
        }
        Ok(candidates)
    }

    // Idempotency -------------------------------------------------------------------------------

    fn send_once(&self, hash: &str, job: Job<'_>, accounts: Vec<Candidate<'_>>) -> Result<Receipt, Error> {
        let id = job.id;
        let fingerprint = job.mail.fingerprint();
        let entry = |progress| KeyEntry { id: id.to_owned(), at: now(), fingerprint: fingerprint.clone(), progress };
        let claimed = self.claim(hash, entry(Progress::Sending), job.deadline);
        if matches!(&claimed, Err(error) if error.code() == ErrorCode::Store) {
            // The claim can have been saved although its answer was lost, or can still be on its way. Then the
            // new version of the document stops it.
            let deadline = Instant::now() + AFTERMATH;
            let _ = self.update_key(hash, deadline, |entry, _| match entry {
                Some(entry) if entry.id != id => ((), Change::Nothing),
                _ => ((), Change::Remove),
            });
        }
        if let Some(receipt) = claimed? {
            return Ok(receipt);
        }
        let result = self.deliver(job, accounts);
        let progress = match &result {
            Ok(receipt) => Some(Progress::Sent { result: receipt.clone() }),
            Err(error) if error.code() == ErrorCode::Unknown => Some(Progress::Unknown),
            Err(_) => None,
        };
        let last = progress.map(entry);
        self.aftermath(id, |deadline| {
            self.update_key(hash, deadline, |_, _| ((), last.clone().map_or(Change::Remove, Change::Put)))
        });
        result
    }

    /// Marks the key as being sent, or gives the result of an earlier call.
    fn claim(&self, hash: &str, claim: KeyEntry, deadline: Instant) -> Result<Option<Receipt>, Error> {
        let dead_after = 2 * self.timeout.as_millis() as i64;
        let found = self.update_key(hash, deadline, |found, now| match found {
            None => (None, Change::Put(claim.clone())),
            // Saved by an earlier round, whose answer was lost.
            Some(entry) if entry.id == claim.id => (None, Change::Nothing),
            Some(entry) => {
                let is_dead = matches!(entry.progress, Progress::Sending)
                    && entry.fingerprint == claim.fingerprint
                    && now - entry.at >= dead_after;
                if is_dead {
                    let entry = KeyEntry { progress: Progress::Unknown, ..entry };
                    (Some(entry.clone()), Change::Put(entry))
                } else {
                    (Some(entry), Change::Nothing)
                }
            }
        })?;
        let Some(found) = found else {
            return Ok(None);
        };
        let (code, text) = match found.progress {
            _ if found.fingerprint != claim.fingerprint => {
                (ErrorCode::IdempotencyConflict, "another message has been sent with this idempotency key")
            }
            Progress::Sent { result } => return Ok(Some(Receipt { duplicate: true, ..result })),
            Progress::Sending => (ErrorCode::InProgress, "a message with this idempotency key is being sent now"),
            Progress::Unknown => (
                ErrorCode::Unknown,
                "a message with this idempotency key was handed over earlier and the answer was lost: \
                 it may have been sent",
            ),
        };
        Err(Error::new(code, text))
    }

    fn update_key<R>(
        &self,
        hash: &str,
        deadline: Instant,
        mut change: impl FnMut(Option<KeyEntry>, i64) -> (R, Change),
    ) -> Result<R, Error> {
        self.update(&format!("keys/{}", &hash[..1]), deadline, |mut document: Keys, now| {
            document.keys.retain(|_, entry| now - entry.at < KEY_LIFETIME);
            let (result, change) = change(document.keys.remove(hash), now);
            match change {
                Change::Nothing => return (result, None),
                Change::Remove => {}
                Change::Put(entry) => {
                    document.keys.insert(hash.to_owned(), entry);
                }
            }
            (result, Some(document))
        })
    }

    // Delivery ----------------------------------------------------------------------------------

    fn deliver(&self, mut job: Job<'_>, mut open: Vec<Candidate<'_>>) -> Result<Receipt, Error> {
        loop {
            self.sort(&mut open, job.deadline).map_err(|error| error.after(std::mem::take(&mut job.attempts)))?;
            let mut waiting = Vec::new();
            let mut still_open = Vec::with_capacity(open.len());
            for mut candidate in open {
                match self.attempt(&mut job, &mut candidate)? {
                    Turn::Sent(receipt) => return Ok(receipt),
                    Turn::Unsuitable => {}
                    Turn::Waiting(turn) => {
                        waiting.push((candidate.account.name.as_str(), turn));
                        still_open.push(candidate);
                    }
                }
            }
            open = still_open;
            let next = waiting.iter().map(|(_, turn)| turn.until).min();
            let pause = Duration::from_millis(next.map_or(0, |next| (next - now()).max(0)) as u64);
            if next.is_some() && self.has_time(job.deadline, pause) {
                thread::sleep(pause);
                continue;
            }
            let unsuitable = job.attempts.iter().filter(|one| one.outcome == Outcome::Unsuitable);
            let reasons: Vec<_> = unsuitable
                .map(|one| format!("{}: {}", one.account, one.reason))
                .chain(waiting.iter().map(|(account, turn)| format!("{account}: {}", turn.reason)))
                .collect();
            let is_quota = waiting.iter().all(|(_, turn)| turn.is_quota);
            let (code, text) = match next {
                None => (ErrorCode::Rejected, "no account can send this message"),
                Some(_) if is_quota => (ErrorCode::QuotaExhausted, "every usable account is at its limit"),
                Some(_) => (ErrorCode::Unavailable, "no account could send the message"),
            };
            let error = Error::new(code, format!("{text} ({})", reasons.join("; "))).after(job.attempts);
            return Err(match next {
                Some(next) => error.retry(from_millis(next)),
                None => error,
            });
        }
    }

    /// Whether a hand-over after this pause can still get its answer.
    fn has_time(&self, deadline: Instant, pause: Duration) -> bool {
        let left = deadline.saturating_duration_since(Instant::now());
        left > pause + HAND_OVER.min(self.timeout / 2)
    }

    fn sort(&self, open: &mut [Candidate<'_>], deadline: Instant) -> Result<(), Error> {
        if self.strategy == Strategy::Priority || open.len() < 2 {
            return Ok(());
        }
        let mut ranks = vec![0.0; self.accounts.len()];
        for Candidate { place, account, .. } in open.iter() {
            let state = self.state_of(account, deadline)?;
            ranks[*place] = quota::rank(self.strategy, &account.limits, account.weight, &state, now());
        }
        open.sort_by(|a, b| ranks[a.place].total_cmp(&ranks[b.place]).then(a.place.cmp(&b.place)));
        Ok(())
    }

    /// Reserves, hands over and acts on the outcome. An error when the message must not go to another account.
    fn attempt<'a>(&self, job: &mut Job<'_>, candidate: &mut Candidate<'a>) -> Result<Turn, Error> {
        let account = candidate.account;
        let id = job.id;
        if let Some(deferred) = candidate.deferred.as_ref().filter(|one| one.until > now()) {
            return Ok(Turn::Waiting(deferred.clone()));
        }
        let no_time = || {
            Turn::Waiting(Waiting { until: now(), reason: "not tried, the time was over".to_owned(), is_quota: false })
        };
        if !self.has_time(job.deadline, Duration::ZERO) {
            return Ok(no_time());
        }
        let parcel = match candidate.parcel.take().map_or_else(|| write(account, job), Ok) {
            Ok(parcel) => &*candidate.parcel.insert(parcel),
            Err(reason) => {
                self.note(job, account, Outcome::Unsuitable, &reason);
                return Ok(Turn::Unsuitable);
            }
        };

        #[cfg(test)]
        if job.mail.text.map_or(0, str::len) > 1_000_000 {
            let left = job.deadline.saturating_duration_since(Instant::now());
            crate::tests::probe::say(&format!("{}: written with {left:?} of {:?} left", account.name, self.timeout));
        }
        let recipients = job.recipients.len() as u64;
        let reserved = self.reserve(account, recipients, job.deadline);
        let taken = match reserved.map_err(|error| error.after(std::mem::take(&mut job.attempts)))? {
            Reserved::Taken(taken) => taken,
            Reserved::Waiting(waiting) => return Ok(Turn::Waiting(waiting)),
            Reserved::Unsuitable(reason) => {
                self.note(job, account, Outcome::Unsuitable, &reason);
                return Ok(Turn::Unsuitable);
            }
        };
        let give_back = || {
            self.aftermath(id, |deadline| {
                self.update_state(account, deadline, |state, now| {
                    ((), Some(quota::release(state, now, taken.at, taken.recipients)))
                })
            });
        };
        if !self.has_time(job.deadline, Duration::ZERO) {
            give_back();
            return Ok(no_time());
        }

        let reply = parcel.hand_over(account, job);
        let outcome = reply.outcome;
        let reason = self.note(job, account, outcome, &reply.reason);
        match outcome {
            Outcome::Accepted => {
                if taken.has_failed {
                    self.aftermath(id, |deadline| {
                        self.update_state(account, deadline, |mut state, _| {
                            state.failures = 0;
                            ((), Some(state))
                        })
                    });
                }
                self.emit(id, EventKind::Sent, Some((account, outcome)), String::new());
                Ok(Turn::Sent(receipt(job, account, reply)))
            }
            Outcome::Unclear => {
                let name = &account.name;
                let text = format!(
                    "the message was handed over to {name} and the answer was lost ({reason}): it may have been sent"
                );
                Err(Error::new(ErrorCode::Unknown, text).after(std::mem::take(&mut job.attempts)))
            }
            Outcome::Rejected => {
                give_back();
                let text = format!("{} refused the message for good: {reason}", account.name);
                Err(Error::new(ErrorCode::Rejected, text).after(std::mem::take(&mut job.attempts)))
            }
            Outcome::Unsuitable => {
                give_back();
                Ok(Turn::Unsuitable)
            }
            Outcome::Deferred => {
                give_back();
                let deferred =
                    Waiting { until: now() + DEFERRAL, reason: quota::said(outcome, &reason), is_quota: false };
                candidate.deferred = Some(deferred.clone());
                Ok(Turn::Waiting(deferred))
            }
            Outcome::Quota | Outcome::Throttled | Outcome::Auth | Outcome::Transient => {
                let after = reply.retry_after;
                let blocked = self.aftermath(id, |deadline| {
                    self.update_state(account, deadline, |state, now| {
                        let state = quota::block(state, now, taken.at, taken.recipients, outcome, after, &reason);
                        (Waiting::blocked(state.blocked_until, state.blocked_reason.clone()), Some(state))
                    })
                });
                let blocked = blocked.unwrap_or_else(|| {
                    Waiting::blocked(now() + quota::block_for(outcome, 1, after), quota::said(outcome, &reason))
                });
                self.emit(id, EventKind::AccountBlocked, Some((account, outcome)), reason);
                Ok(Turn::Waiting(blocked))
            }
        }
    }

    /// Adds an attempt, and gives its reason without secrets.
    fn note(&self, job: &mut Job<'_>, account: &Checked, outcome: Outcome, reason: &str) -> String {
        let reason = clean(reason, &account.secrets);
        job.attempts.push(Attempt {
            account: account.name.clone(),
            provider: account.provider,
            outcome,
            reason: reason.clone(),
            at: SystemTime::now(),
        });
        if outcome != Outcome::Accepted {
            self.emit(job.id, EventKind::AttemptFailed, Some((account, outcome)), reason.clone());
        }
        reason
    }

    // State of an account -----------------------------------------------------------------------

    fn state_of(&self, account: &Checked, deadline: Instant) -> Result<State, Error> {
        self.update_state(account, deadline, |state, _| (state, None))
    }

    fn update_state<R>(
        &self,
        account: &Checked,
        deadline: Instant,
        change: impl FnMut(State, i64) -> (R, Option<State>),
    ) -> Result<R, Error> {
        self.update(&format!("account/{}", account.name), deadline, change)
    }

    fn reserve(&self, account: &Checked, recipients: u64, deadline: Instant) -> Result<Reserved, Error> {
        self.update_state(account, deadline, |state, now| {
            let has_failed = state.failures != 0;
            match quota::reserve(&account.limits, state, now, recipients) {
                Reservation::Reserved(state) => {
                    (Reserved::Taken(Taken { at: now, recipients, has_failed }), Some(state))
                }
                Reservation::Blocked { retry_at, reason } => {
                    (Reserved::Waiting(Waiting::blocked(retry_at, reason)), None)
                }
                Reservation::Full { retry_at, limit } => {
                    let waiting =
                        Waiting { until: retry_at, reason: format!("the limit of {limit} is reached"), is_quota: true };
                    (Reserved::Waiting(waiting), None)
                }
                Reservation::Unsuitable(limit) => {
                    let reason = format!("the message is larger than the limit of {limit}");
                    (Reserved::Unsuitable(reason), None)
                }
            }
        })
    }

    // Store -------------------------------------------------------------------------------------

    /// A write after an answer. It cannot change what has happened to the message, so a failure is only reported.
    fn aftermath<R>(&self, id: &str, work: impl FnOnce(Instant) -> Result<R, Error>) -> Option<R> {
        let result = work(Instant::now() + AFTERMATH);
        result.map_err(|error| self.emit(id, EventKind::StoreError, None, error.to_string())).ok()
    }

    /// Loads a document, and saves it if `change` gives a new one; again and again while others are faster.
    fn update<D: DeserializeOwned + Serialize + Default, R>(
        &self,
        key: &str,
        deadline: Instant,
        change: impl FnMut(D, i64) -> (R, Option<D>),
    ) -> Result<R, Error> {
        // The store has not been asked, so nothing is wrong with it.
        let too_late = || Error::new(ErrorCode::Unavailable, "not tried, the time was over").retry(SystemTime::now());
        let _turn = self.turns.wait(key, deadline).ok_or_else(too_late)?;
        self.try_update(key, deadline, change).map_err(|error| {
            // A driver can put anything into its text, also the documents.
            let mut secrets: Vec<_> = self.accounts.iter().flat_map(|one| one.secrets.clone()).collect();
            secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
            let text = clean(&whole_text(&*error), &secrets);
            Error::new(ErrorCode::Store, format!("the store failed: {text}"))
        })
    }

    fn try_update<D: DeserializeOwned + Serialize + Default, R>(
        &self,
        key: &str,
        deadline: Instant,
        mut change: impl FnMut(D, i64) -> (R, Option<D>),
    ) -> Result<R, StoreError> {
        loop {
            let (store, name) = (Arc::clone(&self.store), key.to_owned());
            let found = net::within(deadline, move || store.load(&name))??;
            let version = found.as_ref().map_or(0, |document| document.version);
            let document = found.map_or_else(|| Ok(D::default()), |document| read(&document.value))?;
            let (result, next) = change(document, now());
            let Some(next) = next else {
                return Ok(result);
            };
            let (store, name, value) = (Arc::clone(&self.store), key.to_owned(), serde_json::to_string(&next)?);
            if net::within(deadline, move || store.save(&name, &value, version))?? {
                return Ok(result);
            }
            thread::sleep(Duration::from_millis(5 + u64::from(random_up_to(45))));
        }
    }

    fn emit(&self, id: &str, kind: EventKind, about: Option<(&Checked, Outcome)>, reason: String) {
        let Some(handler) = &self.on_event else {
            return;
        };
        let event = Event {
            kind,
            id: id.to_owned(),
            account: about.map(|(account, _)| account.name.clone()),
            provider: about.map(|(account, _)| account.provider),
            outcome: about.map(|(_, outcome)| outcome),
            reason,
            at: SystemTime::now(),
        };
        let _ = catch_unwind(AssertUnwindSafe(|| handler(&event)));
    }
}

enum Reserved {
    Taken(Taken),
    Waiting(Waiting),
    Unsuitable(String),
}

fn receipt(job: &mut Job<'_>, account: &Checked, reply: Reply) -> Receipt {
    let clean_one = |one: Rejected| Rejected { reason: clean(&one.reason, &account.secrets), ..one };
    let rejected: Vec<_> = reply.rejected.into_iter().map(clean_one).collect();
    let mut accepted = std::mem::take(&mut job.recipients);
    accepted.retain(|address| !rejected.iter().any(|one| one.address == *address));
    Receipt {
        id: job.id.to_owned(),
        account: account.name.clone(),
        provider: account.provider,
        message_id: reply.message_id,
        accepted,
        rejected,
        attempts: std::mem::take(&mut job.attempts),
        duplicate: false,
    }
}

// Accounts at work ------------------------------------------------------------------------------

/// Writes the request of a message, or says why this account cannot send it.
fn write<'a>(account: &'a Checked, job: &Job<'_>) -> Result<Parcel<'a>, String> {
    let (facts, mail) = (&account.facts, job.mail);
    if job.recipients.len() > facts.max_recipients {
        return Err(format!("it takes at most {} recipients", facts.max_recipients));
    }
    let texts = mail.text.map_or(0, str::len) + mail.html.map_or(0, str::len);
    let size = texts + mail.attachments.iter().map(|file| file.content.len()).sum::<usize>();
    if size > facts.max_size {
        return Err(format!("it takes at most {} bytes", facts.max_size));
    }
    let from = mail.from.as_ref().unwrap_or(&account.from);
    let letter = Letter { mail, from, id: job.id, date: job.date };
    match (facts.api, &account.server) {
        (Some(api), _) => Ok(Parcel::Http(api, request_to(account, api, api.draft(letter, account)?))),
        (None, Some(server)) => {
            let mut mime = String::new();
            push_mime(&mut mime, letter);
            Ok(Parcel::Smtp(server, mime))
        }
        (None, None) => unreachable!("a checked account has one of both"),
    }
}

impl Parcel<'_> {
    fn hand_over(&self, account: &Checked, job: &Job<'_>) -> Reply {
        let Job { mail, recipients, deadline, .. } = job;
        match self {
            Self::Smtp(server, mime) => {
                let from = mail.from.as_ref().unwrap_or(&account.from);
                let envelope = Envelope { from: &from.address, recipients, mime };
                smtp::send(account.provider, server, &envelope, *deadline)
            }
            Self::Http(api, request) => {
                let once = || match http::exchange(request, *deadline) {
                    Ok(answer) => read_answer(*api, &answer, recipients),
                    Err(http::Failure::NotSent(why)) => Reply::refused(Outcome::Transient, why),
                    Err(http::Failure::NoAnswer(why)) => Reply::refused(Outcome::Unclear, why),
                };
                let first = once();
                if first.outcome != Outcome::Unclear || account.provider != crate::Provider::Resend {
                    return first;
                }
                for pause in RESEND_PAUSES {
                    if deadline.saturating_duration_since(Instant::now()) <= pause {
                        break;
                    }
                    thread::sleep(pause);
                    let reply = once();
                    // A refusal of the repetition says nothing about the first request.
                    if reply.outcome == Outcome::Accepted {
                        return reply;
                    }
                }
                first
            }
        }
    }
}

// Documents -------------------------------------------------------------------------------------

/// The errors do not repeat the content, as those of serde can.
fn read<D: DeserializeOwned>(text: &str) -> Result<D, String> {
    #[derive(Deserialize)]
    struct Head {
        v: serde_json::Value,
    }
    let head: Head = serde_json::from_str(text).map_err(|_| "a stored document is damaged")?;
    if head.v != 1 {
        return Err("a stored document has an unknown version".to_owned());
    }
    serde_json::from_str(text).map_err(|_| "a stored document is damaged".to_owned())
}

#[derive(Serialize, Deserialize)]
struct Keys {
    v: u32,
    keys: BTreeMap<String, KeyEntry>,
}

impl Default for Keys {
    fn default() -> Self {
        Self { v: 1, keys: BTreeMap::new() }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct KeyEntry {
    /// Of the message.
    id: String,
    at: i64,
    fingerprint: String,
    #[serde(flatten)]
    progress: Progress,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum Progress {
    Sending,
    Sent { result: Receipt },
    Unknown,
}

// One at a time, on the stack.
#[allow(clippy::large_enum_variant)]
enum Change {
    Nothing,
    Remove,
    Put(KeyEntry),
}

// Turns -----------------------------------------------------------------------------------------

/// Lets one thread at a time work on a document, so that this process does not compete with itself.
#[derive(Default)]
struct Turns {
    busy: Mutex<HashSet<String>>,
    freed: Condvar,
}

struct TurnGuard<'a> {
    turns: &'a Turns,
    key: &'a str,
}

impl Turns {
    /// `None` when the time is over.
    fn wait<'a>(&'a self, key: &'a str, deadline: Instant) -> Option<TurnGuard<'a>> {
        let busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        let left = deadline.saturating_duration_since(Instant::now());
        let (mut busy, _) = self
            .freed
            .wait_timeout_while(busy, left, |busy| busy.contains(key))
            .unwrap_or_else(PoisonError::into_inner);
        if Instant::now() >= deadline || !busy.insert(key.to_owned()) {
            return None;
        }
        Some(TurnGuard { turns: self, key })
    }
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.turns.busy.lock().unwrap_or_else(PoisonError::into_inner).remove(self.key);
        self.turns.freed.notify_all();
    }
}
