//! Several real processes on one store.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::stores::{for_each_shared, open};
use super::support::{Do, brevo, brevo_ok, message, start, vendor, wait_until};
use crate::{Limit, Options, Per};

/// What a child does.
#[derive(Clone, Serialize, Deserialize)]
struct Work {
    kind: String,
    root: String,
    table: String,
    url: String,
    messages: usize,
    max: u64,
    timeout: u64,
    key: Option<String>,
}

impl Work {
    fn new(kind: &str, root: &Path, table: &str, url: String) -> Self {
        Self {
            kind: kind.to_owned(),
            root: root.to_str().unwrap().to_owned(),
            table: table.to_owned(),
            url,
            messages: 1,
            max: 1_000_000,
            timeout: 60_000,
            key: None,
        }
    }

    fn spawn(&self) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::processes::child", "--ignored", "--nocapture"])
            .env("MAILCULVERT_TEST_WORK", serde_json::to_string(self).unwrap())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn run(&self) -> Vec<String> {
        outcomes_of(self.spawn())
    }

    fn used(&self) -> u64 {
        let store = open(&self.kind, Path::new(&self.root), &self.table).unwrap();
        let mailculvert = start(Options::new([brevo("http://127.0.0.1:1")]).store(store));
        mailculvert.usage().unwrap()[0].limits[0].used
    }
}

const MARK: &str = "OUTCOMES ";

fn outcomes_of(child: Child) -> Vec<String> {
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let line = text.lines().find_map(|line| line.split_once(MARK));
    let (_, outcomes) = line.unwrap_or_else(|| panic!("the child said {text}"));
    outcomes.split(' ').map(str::to_owned).collect()
}

/// One application of the tests below.
#[test]
#[ignore = "is started by the other tests"]
fn child() {
    let Ok(work) = std::env::var("MAILCULVERT_TEST_WORK") else {
        return;
    };
    let work: Work = serde_json::from_str(&work).unwrap();
    let store = open(&work.kind, Path::new(&work.root), &work.table).unwrap();
    let account = brevo(&work.url).limits([Limit::recipients(work.max, Per::Rolling24h)]);
    let timeout = Duration::from_millis(work.timeout);
    let mailculvert = start(Options::new([account]).store(store).timeout(timeout));
    let outcomes = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..work.messages {
            scope.spawn(|| {
                let message = match &work.key {
                    Some(key) => message().idempotency_key(key),
                    None => message(),
                };
                let result = mailculvert.send(&message);
                if let Err(error) = &result {
                    if error.code() == crate::ErrorCode::Store {
                        super::probe::say(&format!("child: {error}"));
                    }
                }
                outcomes.lock().unwrap().push(result.map_or_else(|error| error.code().as_str(), |_| "accepted"));
            });
        }
    });
    println!("{MARK}{}", outcomes.into_inner().unwrap().join(" "));
}

#[test]
fn many_processes_at_once_never_exceed_a_limit() {
    for_each_shared(|kind, root, table| {
        let server = vendor(|_, _| brevo_ok());
        let work = Work { messages: 10, max: 37, ..Work::new(kind, root, table, server.url()) };
        let children: Vec<_> = (0..8).map(|_| work.spawn()).collect();
        let all: Vec<_> = children.into_iter().flat_map(outcomes_of).collect();
        let count = |outcome: &str| all.iter().filter(|one| *one == outcome).count();
        assert_eq!((count("accepted"), count("quota_exhausted")), (37, 43), "{all:?}");
        assert_eq!(server.count(), 37);
        assert_eq!(work.used(), 37);
    });
}

#[test]
fn a_message_counts_although_its_process_is_killed_in_the_middle() {
    for_each_shared(|kind, root, table| {
        let server = vendor(|_, _| Do::Hang);
        let work = Work { max: 1, key: Some("order-1".into()), ..Work::new(kind, root, table, server.url()) };
        let mut child = work.spawn();
        wait_until("the request", || server.count() == 1);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(work.used(), 1);

        let others = vendor(|_, _| brevo_ok());
        let again = Work { url: others.url(), ..work };
        assert_eq!(Work { key: None, ..again.clone() }.run(), ["quota_exhausted"]);
        assert_eq!(again.run(), ["in_progress"], "nobody knows yet that it is dead");
        thread::sleep(Duration::from_secs(2));
        let impatient = Work { timeout: 1000, ..again.clone() };
        assert_eq!(impatient.run(), ["unknown"], "it has been silent for twice the timeout");
        assert_eq!(again.run(), ["unknown"], "and it stays so");
        assert_eq!(others.count(), 0);
    });
}

#[test]
fn processes_that_are_killed_at_any_moment_leave_a_count_that_is_never_too_small() {
    for_each_shared(|kind, root, table| {
        let server = vendor(|_, _| brevo_ok());
        let work = Work { messages: 100, ..Work::new(kind, root, table, server.url()) };
        for _ in 0..3 {
            let before = server.count();
            let mut children: Vec<_> = (0..5).map(|_| work.spawn()).collect();
            wait_until("some requests", || server.count() >= before + 10);
            for child in &mut children {
                thread::sleep(Duration::from_millis(u64::from(crate::encoding::random_up_to(20))));
                child.kill().unwrap();
            }
            for mut child in children {
                child.wait().unwrap();
            }
        }
        // A request of a dead process can still be on its way to the server.
        thread::sleep(Duration::from_millis(200));
        let (used, sent) = (work.used(), server.count() as u64);
        assert!(used >= sent, "{used} counted, {sent} sent");
        assert_eq!(Work { messages: 1, ..work.clone() }.run(), ["accepted"]);
        assert_eq!(work.used(), used + 1, "the next process goes on");
    });
}

#[test]
fn the_count_is_there_after_a_restart() {
    for_each_shared(|kind, root, table| {
        let server = vendor(|_, _| brevo_ok());
        for i in 1..=3 {
            let store = open(kind, root, table).unwrap();
            start(Options::new([brevo(&server.url())]).store(store)).send(&message()).unwrap();
            assert_eq!(Work::new(kind, root, table, server.url()).used(), i);
        }
    });
}
