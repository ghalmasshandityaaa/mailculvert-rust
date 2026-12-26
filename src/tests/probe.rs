//! Temporary: what Windows and macOS really do. Goes away with the fixes.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::support::directory;

/// Past the capture of the test runner.
pub fn say(text: &str) {
    let _ = std::io::stderr().write_all(format!("PROBE {text}\n").as_bytes());
}

fn pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    (client, listener.accept().unwrap().0)
}

fn pattern(size: usize) -> Vec<u8> {
    (0..size as u32 / 4).flat_map(u32::to_le_bytes).collect()
}

/// Sends 12 MB in steps of at most `piece` to somebody who begins to read after 400 ms.
fn transfer(name: &str, piece: usize, is_polling: bool) {
    let (mut client, mut server) = pair();
    let all = Arc::new(pattern(12_000_000));
    let reader = thread::spawn(move || {
        thread::sleep(Duration::from_millis(400));
        let mut got = Vec::new();
        let end = server.read_to_end(&mut got);
        (got, end.err())
    });
    if is_polling {
        client.set_nonblocking(true).unwrap();
    } else {
        client.set_write_timeout(Some(Duration::from_millis(100))).unwrap();
    }
    let (mut rest, mut waits, mut steps, mut largest) = (&all[..], 0, 0, 0);
    let begin = Instant::now();
    while !rest.is_empty() && begin.elapsed() < Duration::from_secs(20) {
        match client.write(&rest[..rest.len().min(piece)]) {
            Ok(count) => {
                steps += 1;
                largest = largest.max(count);
                rest = &rest[count..];
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                waits += 1;
                if is_polling {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Err(error) => {
                say(&format!("{name}: write failed: {error:?}"));
                break;
            }
        }
    }
    let took = begin.elapsed();
    drop(client);
    let (got, end) = reader.join().unwrap();
    let same = got.iter().zip(all.iter()).take_while(|(a, b)| a == b).count();
    say(&format!(
        "{name}: said {} written in {steps} steps, largest {largest}, {waits} waits, {took:?}; arrived {}, equal up to {same}, end {end:?}",
        all.len() - rest.len(),
        got.len()
    ));
}

#[test]
fn probe_sockets() {
    transfer("timeout, whole", usize::MAX, false);
    transfer("timeout, 16 KB", 16_384, false);
    transfer("polling, whole", usize::MAX, true);
    transfer("polling, 16 KB", 16_384, true);
    for wait in [1, 10, 100] {
        let (mut client, _server) = pair();
        client.set_read_timeout(Some(Duration::from_millis(wait))).unwrap();
        let begin = Instant::now();
        let error = client.read(&mut [0]).unwrap_err();
        say(&format!("a read of {wait} ms took {:?}: {error:?}", begin.elapsed()));
    }
    let begin = Instant::now();
    for _ in 0..20 {
        thread::sleep(Duration::from_millis(1));
    }
    say(&format!("a sleep of 1 ms takes {:?}", begin.elapsed() / 20));
}

/// Which errors come when names are made, read and removed at once.
#[test]
fn probe_files() {
    let root = directory();
    let count = std::sync::Mutex::new(std::collections::BTreeMap::<String, u32>::new());
    let note = |step: &str, error: &std::io::Error| {
        *count.lock().unwrap().entry(format!("{step}: {error:?}")).or_default() += 1;
    };
    thread::scope(|scope| {
        for worker in 0..8 {
            let (root, note) = (&root, &note);
            scope.spawn(move || {
                for i in 0..400 {
                    let own = root.join(format!("{worker}.{i}.tmp"));
                    let name = |i: i32| root.join(format!("{i}.json"));
                    match fs::OpenOptions::new().write(true).create_new(true).open(&own) {
                        Ok(mut file) => file.write_all(b"text").unwrap(),
                        Err(error) => note("create", &error),
                    }
                    let _ = fs::hard_link(&own, name(i)).inspect_err(|error| note("link", error));
                    let _ = fs::remove_file(&own).inspect_err(|error| note("remove own", error));
                    let _ = fs::read(name(i)).inspect_err(|error| note("read new", error));
                    let _ = fs::read(name(i - 8)).inspect_err(|error| note("read old", error));
                    let _ = fs::remove_file(name(i - 8)).inspect_err(|error| note("remove old", error));
                }
            });
        }
    });
    for (what, times) in count.into_inner().unwrap() {
        say(&format!("{times} x {what}"));
    }
}
