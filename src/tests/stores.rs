//! The stores. PostgreSQL and MySQL run where `POSTGRES_URL` and `MYSQL_URL` point; without them their tests are
//! skipped.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use super::support::{brevo, brevo_ok, directory, fails, message, start, vendor};
use crate::{Document, ErrorCode, FileStore, MemoryStore, Options, Store};

/// The kinds of stores that other processes can open.
pub const SHARED: [&str; 4] = ["file", "sqlite", "postgres", "mysql"];

/// A name that is a table and a directory, new for each call.
pub fn new_place() -> String {
    format!("t_{}", &crate::encoding::random_id()[..8])
}

/// `None` when this kind is not under test here.
pub fn open(kind: &str, root: &Path, table: &str) -> Option<Box<dyn Store>> {
    let _ = table;
    match kind {
        "file" => Some(Box::new(FileStore::new(root.join("state")))),
        #[cfg(feature = "sqlite")]
        "sqlite" => {
            let connection = rusqlite::Connection::open(root.join("state.db")).unwrap();
            Some(Box::new(crate::SqliteStore::with_table(connection, table).unwrap()))
        }
        #[cfg(feature = "postgres")]
        "postgres" => {
            let url = std::env::var("POSTGRES_URL").ok()?;
            let connect = move || postgres::Client::connect(&url, postgres::NoTls);
            Some(Box::new(crate::PostgresStore::with_table(connect, table).unwrap()))
        }
        #[cfg(feature = "mysql")]
        "mysql" => {
            let url = std::env::var("MYSQL_URL").ok()?;
            let pool = mysql::Pool::new(url.as_str()).unwrap();
            Some(Box::new(crate::MysqlStore::with_table(pool, table).unwrap()))
        }
        _ => None,
    }
}

impl Store for Box<dyn Store> {
    fn load(&self, key: &str) -> Result<Option<Document>, crate::StoreError> {
        (**self).load(key)
    }
    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, crate::StoreError> {
        (**self).save(key, value, expected_version)
    }
}

/// Runs `check` for every kind that can be opened here.
pub fn for_each_shared(check: impl Fn(&str, &Path, &str)) {
    for kind in SHARED {
        let (root, table) = (directory(), new_place());
        if open(kind, &root, &table).is_none() {
            println!("skipped: {kind}");
            continue;
        }
        println!("{kind}");
        check(kind, &root, &table);
    }
}

/// `stores` are one store that was opened several times.
fn check_promises(stores: &[Box<dyn Store>]) {
    let on_all = |work: &(dyn Fn(usize, &dyn Store) -> bool + Sync)| -> Vec<bool> {
        thread::scope(|scope| {
            let all: Vec<_> = (0..20)
                .map(|i| {
                    let store = &stores[i % stores.len()];
                    scope.spawn(move || work(i, store))
                })
                .collect();
            all.into_iter().map(|one| one.join().unwrap()).collect()
        })
    };
    // All at once, because two processes can create the table at the same time.
    assert!(on_all(&|_, store| store.load("a").unwrap().is_none()).into_iter().all(|is_empty| is_empty));
    for version in 0..2 {
        let won = on_all(&|i, store| store.save("a", &format!("{version} {i}"), version).unwrap());
        assert_eq!(won.iter().filter(|won| **won).count(), 1);
        let winner = won.iter().position(|won| *won).unwrap();
        let expected = Document { value: format!("{version} {winner}"), version: version + 1 };
        for store in stores {
            assert_eq!(store.load("a").unwrap().unwrap(), expected);
        }
    }
    let store = &stores[0];
    for version in [0, 1, 3, 99] {
        assert!(!store.save("a", "x", version).unwrap());
    }
    assert!(!store.save("b", "x", 1).unwrap(), "there is nothing to replace");
    assert_eq!(store.load("b").unwrap(), None);

    assert!(store.save("A", "another key", 0).unwrap());
    assert_eq!(store.load("a").unwrap().unwrap().version, 2);
    let large = format!(r#"{{"é🎉\u0000'\"\\": "{}"}}"#, "x".repeat(300_000));
    let long_key = format!("account/{}", "n".repeat(200));
    assert!(store.save(&long_key, &large, 0).unwrap());
    assert_eq!(store.load(&long_key).unwrap().unwrap().value, large);
    for version in 2..30 {
        assert!(store.save("a", &version.to_string(), version).unwrap());
    }
    assert_eq!(store.load("a").unwrap().unwrap(), Document { value: "29".into(), version: 30 });
}

#[test]
fn what_every_store_promises() {
    check_promises(&[Box::new(MemoryStore::default())]);
    for_each_shared(|kind, root, table| {
        let stores: Vec<_> = (0..5).map(|_| open(kind, root, table).unwrap()).collect();
        check_promises(&stores);
    });
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_connects_again_after_its_connection_was_closed() {
    let Ok(url) = std::env::var("POSTGRES_URL") else {
        println!("skipped");
        return;
    };
    let table = new_place();
    let name = table.clone();
    let connect = {
        let url = url.clone();
        move || {
            let mut config: postgres::Config = url.parse()?;
            config.application_name(&name).connect(postgres::NoTls)
        }
    };
    let store = crate::PostgresStore::with_table(connect, &table).unwrap();
    assert!(store.save("a", "1", 0).unwrap());
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let end = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1";
    assert_eq!(admin.query(end, &[&table]).unwrap().len(), 1);
    assert!(store.save("a", "2", 1).unwrap());
}

/// Between a client and PostgreSQL.
#[cfg(feature = "postgres")]
struct Relay {
    url: String,
    /// What the client has said.
    said: Arc<std::sync::Mutex<Vec<u8>>>,
    /// Connections before this one take everything and pass nothing on, as behind a firewall that forgot them.
    first_alive: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(feature = "postgres")]
fn relay(url: &str) -> Relay {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::Ordering;
    let target = url.parse::<postgres::Config>().unwrap().get_ports()[0];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let relay = Relay {
        url: url.replace(&format!(":{target}/"), &format!(":{port}/")),
        said: Arc::default(),
        first_alive: Arc::default(),
    };
    let (said, first_alive) = (Arc::clone(&relay.said), Arc::clone(&relay.first_alive));
    thread::spawn(move || {
        for (number, client) in listener.incoming().flatten().enumerate() {
            let server = TcpStream::connect(("127.0.0.1", target)).unwrap();
            let ways = [
                (client.try_clone().unwrap(), server.try_clone().unwrap(), Some(Arc::clone(&said))),
                (server, client, None),
            ];
            for (mut from, mut to, said) in ways {
                let first_alive = Arc::clone(&first_alive);
                thread::spawn(move || {
                    let mut buffer = [0; 4096];
                    while let Ok(size @ 1..) = from.read(&mut buffer) {
                        if number < first_alive.load(Ordering::SeqCst) {
                            continue;
                        }
                        if let Some(said) = &said {
                            said.lock().unwrap().extend(&buffer[..size]);
                        }
                        if to.write_all(&buffer[..size]).is_err() {
                            break;
                        }
                    }
                    let _ = to.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    relay
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_goes_on_after_its_connection_died_in_silence() {
    use std::time::{Duration, Instant};
    let Ok(url) = std::env::var("POSTGRES_URL") else {
        println!("skipped");
        return;
    };
    let relay = relay(&url);
    let url = relay.url.clone();
    let connect = move || postgres::Client::connect(&url, postgres::NoTls);
    let store = crate::PostgresStore::with_table(connect, &new_place()).unwrap();
    assert!(store.save("a", "1", 0).unwrap());
    relay.first_alive.store(1, std::sync::atomic::Ordering::SeqCst);
    let end = Instant::now() + Duration::from_secs(20);
    let is_saved = crate::net::within(end, move || store.save("a", "2", 1).unwrap());
    assert!(is_saved.expect("it takes 5 seconds to find out"));
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_gives_no_names_to_statements() {
    let Ok(url) = std::env::var("POSTGRES_URL") else {
        println!("skipped");
        return;
    };
    let relay = relay(&url);
    let url = relay.url.clone();
    let connect = move || postgres::Client::connect(&url, postgres::NoTls);
    let store = crate::PostgresStore::with_table(connect, &new_place()).unwrap();
    assert!(store.save("a", "1", 0).unwrap() && store.save("a", "2", 1).unwrap());
    assert_eq!(store.load("a").unwrap().unwrap().value, "2");
    let said = relay.said.lock().unwrap();
    for start in ["INSERT INTO", "UPDATE \"", "SELECT value"] {
        let at = said.windows(start.len()).position(|part| part == start.as_bytes()).unwrap();
        // The message `Parse`: its letter, four bytes of length, the name and a zero, the statement.
        assert_eq!((said[at - 6], said[at - 1]), (b'P', 0), "{start}");
    }
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_that_cannot_serialize_a_change_says_that_somebody_was_faster() {
    let Ok(url) = std::env::var("POSTGRES_URL") else {
        println!("skipped");
        return;
    };
    let table = new_place();
    let connect = {
        let (url, name) = (url.clone(), table.clone());
        move || {
            let mut config: postgres::Config = url.parse()?;
            config.application_name(&name).options("-c default_transaction_isolation=serializable");
            config.connect(postgres::NoTls)
        }
    };
    let store = crate::PostgresStore::with_table(connect, &table).unwrap();
    assert!(store.save("a", "1", 0).unwrap());
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let mut watcher = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let mut transaction = admin.transaction().unwrap();
    transaction.batch_execute(&format!("UPDATE \"{table}\" SET version = 2")).unwrap();
    thread::scope(|scope| {
        let save = scope.spawn(|| store.save("a", "2", 1));
        let waiting = "SELECT 1 FROM pg_stat_activity WHERE application_name = $1 AND wait_event_type = 'Lock'";
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while watcher.query(waiting, &[&table]).unwrap().is_empty() {
            assert!(std::time::Instant::now() < end, "it never waited");
            thread::sleep(std::time::Duration::from_millis(5));
        }
        transaction.commit().unwrap();
        assert!(!save.join().unwrap().unwrap());
    });
}

#[cfg(feature = "mysql")]
#[test]
fn mysql_keeps_a_change_also_without_autocommit() {
    let Ok(url) = std::env::var("MYSQL_URL") else {
        println!("skipped");
        return;
    };
    let table = new_place();
    let options = mysql::OptsBuilder::from_opts(mysql::Opts::from_url(&url).unwrap()).init(vec!["SET autocommit = 0"]);
    let store = crate::MysqlStore::with_table(mysql::Pool::new(options).unwrap(), &table).unwrap();
    assert!(store.save("a", "1", 0).unwrap() && store.save("a", "2", 1).unwrap());
    let other = open("mysql", Path::new(""), &table).unwrap();
    assert_eq!(other.load("a").unwrap(), Some(Document { value: "2".into(), version: 2 }));
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_can_be_used_and_dropped_in_an_async_runtime() {
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    runtime.block_on(async {
        let Some(store) = open("postgres", Path::new(""), &new_place()) else {
            println!("skipped");
            return;
        };
        let mailculvert = start(Options::new([brevo("http://127.0.0.1:1")]).store(store));
        assert_eq!(mailculvert.usage().unwrap()[0].limits[0].used, 0);
    });
}

// Files -----------------------------------------------------------------------------------------

fn names(root: &Path, end: &str) -> Vec<String> {
    let names = fs::read_dir(root).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap());
    names.filter(|name| name.ends_with(end)).collect()
}

#[cfg(unix)]
#[test]
fn only_the_owner_reads_the_files_and_old_ones_go_away() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let directory = directory();
    let root = directory.join("a/b");
    fs::create_dir_all(&root).unwrap();
    let own = |id: &str| format!("{}.{id}.tmp", crate::encoding::sha256("key"));
    let (old, new) = (own("6f1c2b1e-0000-4000-8000-000000000001"), own("6f1c2b1e-0000-4000-8000-000000000002"));
    for name in [&old, &new] {
        fs::write(root.join(name), "").unwrap();
    }
    let make_old = |path: &Path| fs::File::open(path).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    make_old(&root.join(&old));
    let store = FileStore::new(&root);
    for version in 0..40 {
        assert!(store.save("key", "1", version).unwrap());
    }
    let files = names(&root, ".json");
    assert_eq!(files.len(), 32);
    assert!(files.iter().all(|name| name.len() > 70 && mode(&root.join(name)) == 0o600));
    assert_eq!(fs::read_to_string(root.join(".gitignore")).unwrap(), "*\n");
    assert_eq!(names(&root, ".tmp"), [new]);
    let made = directory.join("made");
    FileStore::new(&made).load("key").unwrap();
    assert_eq!(mode(&made), 0o700);

    let shared = directory.join("shared");
    fs::create_dir(&shared).unwrap();
    let foreign = ["customers-export.tmp".to_owned(), own("backup"), format!("x{old}")];
    for name in &foreign {
        fs::write(shared.join(name), "").unwrap();
        make_old(&shared.join(name));
    }
    FileStore::new(&shared).load("key").unwrap();
    assert_eq!(names(&shared, "").len(), foreign.len(), "nothing removed and no .gitignore");
}

#[test]
fn a_process_that_stood_still_does_not_win_with_an_old_number() {
    let root = directory();
    let (slow, fast) = (FileStore::new(&*root), FileStore::new(&*root));
    assert!(slow.save("key", "first", 0).unwrap());
    // Between the look at the version and the creation of the next one.
    for version in 1..40 {
        assert!(fast.save("key", &format!("fast{version}"), version).unwrap());
    }
    let temporary = root.join("slow");
    fs::write(&temporary, "").unwrap();
    let error = slow.publish(&temporary, &crate::encoding::sha256("key"), 2).unwrap_err();
    assert!(error.to_string().contains("stood still"), "{error}");
    let expected = Document { value: "fast39".into(), version: 40 };
    assert_eq!(slow.load("key").unwrap().unwrap(), expected);
    assert!(slow.save("key", "next", 40).unwrap());
}

#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_used_sends_nothing_and_says_what_to_do() {
    let server = vendor(|_, _| brevo_ok());
    let directory = directory();
    fs::write(directory.join("file"), "").unwrap();
    let mut roots = vec![directory.join("file/x")];
    let locked = directory.join("locked");
    fs::create_dir(&locked).unwrap();
    let permissions = std::os::unix::fs::PermissionsExt::from_mode(0o500);
    fs::set_permissions(&locked, permissions).unwrap();
    // The administrator may write everywhere.
    if fs::write(locked.join("probe"), "").is_err() {
        roots.extend([locked.clone(), locked.join("x")]);
    }
    for root in roots {
        let options = Options::new([brevo(&server.url())]).store(FileStore::new(root));
        let error = fails(start(options).send(&message()), ErrorCode::Store);
        assert!(error.to_string().contains("choose another directory with FileStore::new, or a database"), "{error}");
    }
    assert_eq!(server.count(), 0);
}

/// A name that is not free before all who have the file open have closed it, and a file that nobody else may open.
#[cfg(windows)]
#[test]
fn a_file_that_is_in_use_is_waited_for_but_not_forever() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = directory();
    let store = FileStore::new(&*root);
    assert!(store.save("key", "first", 0).unwrap());
    let path = root.join(&names(&root, ".json")[0]);
    let name = crate::encoding::sha256("key");
    let held = |file: fs::File| {
        thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(200));
            drop(file);
        })
    };
    let alone = || fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();

    let reader = held(alone());
    assert_eq!(store.load("key").unwrap().unwrap().value, "first");
    reader.join().unwrap();

    let file = alone();
    let error = store.load("key").unwrap_err().to_string();
    assert!(error.contains("choose another directory with FileStore::new, or a database"), "{error}");
    drop(file);

    let temporary = root.join("next");
    fs::copy(&path, &temporary).unwrap();
    let reader = held(fs::File::open(&path).unwrap());
    // DELETE, and FILE_FLAG_DELETE_ON_CLOSE.
    drop(fs::OpenOptions::new().access_mode(0x0001_0000).custom_flags(0x0400_0000).open(&path).unwrap());
    assert!(fs::File::open(&path).is_err(), "it is being removed");
    assert!(store.publish(&temporary, &name, 1).unwrap());
    reader.join().unwrap();
    assert_eq!(store.load("key").unwrap().unwrap().value, "first");
}

#[test]
fn a_damaged_file_is_an_error_that_does_not_repeat_its_content() {
    let root = directory();
    let store = Arc::new(FileStore::new(&*root));
    assert!(store.save("key", "x", 0).unwrap());
    let path = root.join(&names(&root, ".json")[0]);
    for text in [
        "",
        "canary",
        r#"{"key":"other","version":1,"value":"canary","id":"a"}"#,
        r#"{"key":"key","version":2,"value":"canary","id":"a"}"#,
    ] {
        fs::write(&path, text).unwrap();
        let error = store.load("key").unwrap_err().to_string();
        assert!(error.contains("damaged") && !error.contains("canary"), "{error}");
    }
}
