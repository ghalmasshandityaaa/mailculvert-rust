//! The state of one account and all arithmetic on it. Pure functions: `now` is given.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::Outcome;
use crate::time::{DAY, month_after};

const SLOT: i64 = 900_000;
const SLOTS_PER_HOUR: i64 = 4;
const SLOTS_PER_DAY: i64 = 96;
/// How many slots and days are kept: the length of the rolling windows, which hold one more than
/// 24 hours and 31 days.
const KEPT_SLOTS: i64 = 97;
const KEPT_DAYS: i64 = 32;

/// The window of a [`Limit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Per {
    /// The hour of the clock.
    Hour,
    /// The calendar day in UTC.
    Day,
    /// The calendar month in UTC.
    Month,
    /// The last 24 hours. In serde it is `24h`.
    #[serde(rename = "24h")]
    Rolling24h,
    /// The last 31 days. In serde it is `31d`.
    #[serde(rename = "31d")]
    Rolling31d,
}

/// What a [`Limit`] counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Count {
    /// Each recipient of each message.
    #[default]
    Recipients,
    /// Each message, whatever the number of its recipients.
    Messages,
}

/// How much an account may send in a window of time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limit {
    /// The most that may be sent in one window.
    pub max: u64,
    /// The window.
    pub per: Per,
    /// What is counted.
    #[serde(default)]
    pub count: Count,
}

impl Limit {
    /// At most `max` recipients.
    pub const fn recipients(max: u64, per: Per) -> Self {
        let count = Count::Recipients;
        Self { max, per, count }
    }

    /// At most `max` messages.
    pub const fn messages(max: u64, per: Per) -> Self {
        let count = Count::Messages;
        Self { max, per, count }
    }

    fn cost(&self, recipients: u64) -> u64 {
        match self.count {
            Count::Recipients => recipients,
            Count::Messages => 1,
        }
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = match self.count {
            Count::Recipients => "recipients",
            Count::Messages => "messages",
        };
        let per = match self.per {
            Per::Hour => "hour",
            Per::Day => "day",
            Per::Month => "month",
            Per::Rolling24h => "24h",
            Per::Rolling31d => "31d",
        };
        write!(f, "{} {count} per {per}", self.max)
    }
}

/// Which account is tried first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Strategy {
    /// The order of the list.
    #[default]
    Priority,
    /// The fewest messages in the last 24 hours, divided by the weight of the account.
    RoundRobin,
    /// The most room below its limits.
    LeastUsed,
}

/// Number of the slot or day, messages, recipients.
type Entry = (i64, u64, u64);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct State {
    v: u32,
    q: Vec<Entry>,
    d: Vec<Entry>,
    pub blocked_until: i64,
    pub blocked_reason: String,
    pub failures: u32,
}

impl Default for State {
    fn default() -> Self {
        Self { v: 1, q: Vec::new(), d: Vec::new(), blocked_until: 0, blocked_reason: String::new(), failures: 0 }
    }
}

/// When an entry stops counting. One of the future counts already.
fn leaves(per: Per, index: i64) -> i64 {
    let end_of = |slots: i64| (index.div_euclid(slots) + 1) * slots * SLOT;
    match per {
        Per::Hour => end_of(SLOTS_PER_HOUR),
        Per::Day => end_of(SLOTS_PER_DAY),
        Per::Rolling24h => (index + KEPT_SLOTS) * SLOT,
        Per::Month => month_after(index) * DAY,
        Per::Rolling31d => (index + KEPT_DAYS) * DAY,
    }
}

/// Amount and end of what counts now, oldest first.
fn counted(limit: Limit, state: &State, now: i64) -> impl Iterator<Item = (u64, i64)> + '_ {
    let list = match limit.per {
        Per::Hour | Per::Day | Per::Rolling24h => &state.q,
        Per::Month | Per::Rolling31d => &state.d,
    };
    list.iter()
        .map(move |&(index, messages, recipients)| {
            let amount = match limit.count {
                Count::Recipients => recipients,
                Count::Messages => messages,
            };
            (amount, leaves(limit.per, index))
        })
        .filter(move |&(amount, end)| amount > 0 && end > now)
}

fn used(limit: Limit, state: &State, now: i64) -> u64 {
    counted(limit, state, now).map(|(amount, _)| amount).sum()
}

#[derive(Debug, PartialEq)]
pub(crate) struct Usage {
    pub used: u64,
    pub remaining: u64,
    pub resets_at: Option<i64>,
}

pub(crate) fn usage(limit: Limit, state: &State, now: i64) -> Usage {
    let used = used(limit, state, now);
    Usage {
        used,
        remaining: limit.max.saturating_sub(used),
        resets_at: counted(limit, state, now).next().map(|(_, end)| end),
    }
}

/// The first moment at which `cost` fits, which is at most the limit itself.
fn fits_at(limit: Limit, state: &State, now: i64, cost: u64) -> i64 {
    let mut used = used(limit, state, now);
    let mut at = now;
    for (amount, end) in counted(limit, state, now) {
        if used + cost <= limit.max {
            break;
        }
        used -= amount;
        at = end;
    }
    at
}

#[derive(Debug, PartialEq)]
pub(crate) enum Reservation {
    Reserved(State),
    Blocked {
        retry_at: i64,
        reason: String,
    },
    Full {
        retry_at: i64,
        limit: Limit,
    },
    /// More than the limit itself. It never fits.
    Unsuitable(Limit),
}

/// One message to `recipients` addresses, in every limit or in none.
pub(crate) fn reserve(limits: &[Limit], state: State, now: i64, recipients: u64) -> Reservation {
    if let Some(limit) = limits.iter().find(|limit| limit.cost(recipients) > limit.max) {
        return Reservation::Unsuitable(*limit);
    }
    if state.blocked_until > now {
        return Reservation::Blocked { retry_at: state.blocked_until, reason: state.blocked_reason };
    }
    let mut full: Option<(i64, Limit)> = None;
    for &limit in limits {
        let retry_at = fits_at(limit, &state, now, limit.cost(recipients));
        if retry_at > full.map_or(now, |(latest, _)| latest) {
            full = Some((retry_at, limit));
        }
    }
    match full {
        Some((retry_at, limit)) => Reservation::Full { retry_at, limit },
        None => Reservation::Reserved(change(state, now, now, 1, recipients as i64)),
    }
}

/// Takes a reservation of the moment `reserved_at` back.
pub(crate) fn release(state: State, now: i64, reserved_at: i64, recipients: u64) -> State {
    change(state, now, reserved_at, -1, -(recipients as i64))
}

fn change(mut state: State, now: i64, at: i64, messages: i64, recipients: i64) -> State {
    let apply = |list: &mut Vec<Entry>, unit: i64, kept: i64| {
        let index = at.div_euclid(unit);
        let place = match list.binary_search_by_key(&index, |entry| entry.0) {
            Ok(place) => place,
            Err(place) => {
                list.insert(place, (index, 0, 0));
                place
            }
        };
        let entry = &mut list[place];
        entry.1 = entry.1.saturating_add_signed(messages);
        entry.2 = entry.2.saturating_add_signed(recipients);
        let oldest = now.div_euclid(unit) - kept + 1;
        list.retain(|entry| entry.0 >= oldest && (entry.1 > 0 || entry.2 > 0));
    };
    apply(&mut state.q, SLOT, KEPT_SLOTS);
    apply(&mut state.d, DAY, KEPT_DAYS);
    state
}

/// Takes the reservation back and lets the account rest. A longer block that is already there stays.
pub(crate) fn block(
    state: State,
    now: i64,
    reserved_at: i64,
    recipients: u64,
    outcome: Outcome,
    retry_after: Option<u64>,
    reason: &str,
) -> State {
    let mut state = release(state, now, reserved_at, recipients);
    state.failures = state.failures.saturating_add(1);
    let until = now + block_for(outcome, state.failures, retry_after);
    if until > state.blocked_until {
        state.blocked_until = until;
        state.blocked_reason = said(outcome, reason);
    }
    state
}

pub(crate) fn said(outcome: Outcome, reason: &str) -> String {
    if reason.is_empty() { outcome.to_string() } else { format!("{outcome}: {reason}") }
}

/// Whether a block with this reason counts as a limit that is reached.
pub(crate) fn is_quota(blocked_reason: &str) -> bool {
    blocked_reason.starts_with(Outcome::Quota.as_str())
}

/// For how many milliseconds an account rests after its `failures`th failure in a row.
/// `retry_after` is in seconds.
pub(crate) fn block_for(outcome: Outcome, failures: u32, retry_after: Option<u64>) -> i64 {
    let growing = |first: u64, most: u64| {
        let factor = 1_u64.checked_shl(failures.saturating_sub(1)).unwrap_or(u64::MAX);
        first.saturating_mul(factor).min(most)
    };
    let given = retry_after.map(|seconds| seconds * 1000);
    let pause = match outcome {
        Outcome::Quota => given.unwrap_or(3_600_000),
        Outcome::Throttled => given.unwrap_or_else(|| growing(1000, 60_000)),
        Outcome::Auth => 600_000,
        _ => growing(5000, 300_000),
    };
    pause as i64
}

/// The account with the smallest number is tried first. Equal ones keep the order of the list.
pub(crate) fn rank(strategy: Strategy, limits: &[Limit], weight: u32, state: &State, now: i64) -> f64 {
    match strategy {
        Strategy::Priority => 0.0,
        Strategy::RoundRobin => used(Limit::messages(1, Per::Rolling24h), state, now) as f64 / f64::from(weight),
        Strategy::LeastUsed => {
            limits.iter().map(|&limit| used(limit, state, now) as f64 / limit.max as f64).fold(0.0, f64::max)
        }
    }
}
