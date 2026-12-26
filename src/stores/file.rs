use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{Document, Store, StoreError};
use crate::encoding::{random_id, sha256};

/// How many versions of a document stay on the disk. So many others can be faster while a process stands still.
const KEPT: i64 = 32;
const LEFT_OVER: Duration = Duration::from_secs(3600);
/// How long a file may be in use by others before that is an error.
const PATIENCE: Duration = Duration::from_secs(1);

/// Files in a directory, for all processes of one machine. This is the store without any other choice.
///
/// Only the owner can read the files. The directory is made when it is first used, and belongs to the store alone.
///
/// It works on **local disks only**: not on network disks (NFS, SMB), and not in folders that a program synchronises.
/// Several processes, and containers that share a local volume, can use one directory.
//
// There is no lock. Each version of a document is a file of its own, `<sha256 of the key>.<version>.json`, and the
// highest version is the current one. A hard link creates it complete and fails if it exists, so of all writers of a
// version exactly one wins, and one that is killed at any moment leaves the old version or the new one.
#[derive(Debug)]
pub struct FileStore {
    root: PathBuf,
    is_open: AtomicBool,
}

#[derive(Serialize, Deserialize)]
struct Content {
    key: String,
    version: i64,
    value: String,
    /// Tells apart two writers of the same version and value.
    id: String,
}

impl FileStore {
    /// A relative path is below the working directory of now. Nothing is written yet.
    pub fn new(directory: impl AsRef<Path>) -> Self {
        let directory = directory.as_ref();
        Self {
            root: std::path::absolute(directory).unwrap_or_else(|_| directory.to_owned()),
            is_open: AtomicBool::new(false),
        }
    }

    fn open(&self) -> io::Result<()> {
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.recursive(true).create(&self.root)?;
        if self.is_open.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut is_shared = false;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            match entry.file_name().to_str().and_then(own_end) {
                None => is_shared = true,
                Some("tmp") => {
                    // One that is gone by now was not left over.
                    let age = entry.metadata().and_then(|data| data.modified()).ok().and_then(|at| at.elapsed().ok());
                    if age > Some(LEFT_OVER) {
                        let _ = fs::remove_file(entry.path());
                    }
                }
                Some(_) => {}
            }
        }
        // It would hide the files of others from git.
        if !is_shared {
            match create(&self.root.join(".gitignore")) {
                Ok(mut file) => file.write_all(b"*\n")?,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        self.is_open.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn path(&self, name: &str, version: i64) -> PathBuf {
        self.root.join(format!("{name}.{version}.json"))
    }

    /// In no order.
    fn versions(&self, name: &str) -> io::Result<Vec<i64>> {
        let version = |file: OsString| {
            let rest = file.to_str()?.strip_prefix(name)?.strip_prefix('.')?;
            rest.strip_suffix(".json")?.parse().ok()
        };
        let files = fs::read_dir(&self.root)?.map(|entry| Ok(version(entry?.file_name())));
        files.filter_map(Result::transpose).collect()
    }

    fn latest(&self, name: &str) -> io::Result<i64> {
        Ok(self.versions(name)?.into_iter().max().unwrap_or(0))
    }

    fn read(&self, key: &str) -> io::Result<Option<Document>> {
        let name = sha256(key);
        loop {
            let version = self.latest(&name)?;
            if version == 0 {
                return Ok(None);
            }
            let text = match fs::read(self.path(&name, version)) {
                // Several newer versions came between the two steps.
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                text => text?,
            };
            // The error of serde could repeat the content.
            return serde_json::from_slice(&text)
                .ok()
                .filter(|content: &Content| content.key == key && content.version == version)
                .map(|Content { value, version, .. }| Some(Document { value, version }))
                .ok_or_else(|| io::Error::other("a file is damaged"));
        }
    }

    fn write(&self, key: &str, value: &str, expected_version: i64) -> io::Result<bool> {
        let name = sha256(key);
        if self.latest(&name)? != expected_version {
            return Ok(false);
        }
        let version = expected_version + 1;
        let id = random_id();
        let temporary = self.root.join(format!("{name}.{id}.tmp"));
        let content = Content { key: key.to_owned(), version, value: value.to_owned(), id };
        let saved = patiently(|| create(&temporary)).and_then(|mut file| {
            file.write_all(&serde_json::to_vec(&content)?)?;
            file.sync_all()?;
            // The disk can have taken long, and by now the number may even be free again.
            Ok(self.latest(&name)? == expected_version && self.publish(&temporary, &name, version)?)
        });
        // A failure changes nothing, and what is left goes away with the next `open`.
        let _ = fs::remove_file(&temporary);
        saved
    }

    /// The step after the last look at the version. Any time can have gone by in between.
    pub(crate) fn publish(&self, temporary: &Path, name: &str, version: i64) -> io::Result<bool> {
        let path = self.path(name, version);
        let mut is_repeated = false;
        let linked = patiently(|| match fs::hard_link(temporary, &path) {
            // The link can have been made although it gave an error.
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                Ok(is_repeated && fs::read(&path)? == fs::read(temporary)?)
            }
            linked => {
                is_repeated = true;
                linked.map(|()| true)
            }
        });
        if !linked? {
            return Ok(false);
        }
        sync_directory(&self.root)?;
        let all = self.versions(name)?;
        if all.iter().max() >= Some(&(version + KEPT)) {
            // Either others went on from this version, or its number was free again. Nobody can tell.
            return Err(io::Error::other("this process stood still for too long"));
        }
        for old in all.into_iter().filter(|old| *old <= version - KEPT) {
            // The document has been saved, so a failure is left to the next one. Windows keeps a file that
            // somebody reads.
            let _ = fs::remove_file(self.path(name, old));
        }
        Ok(true)
    }

    fn attempt<T>(&self, work: impl FnOnce() -> io::Result<T>) -> Result<T, StoreError> {
        self.open().and_then(|()| work()).map_err(|error| {
            let root = self.root.display();
            format!(
                "cannot keep the state in {root} ({error}): choose another directory with FileStore::new, or a database"
            )
            .into()
        })
    }
}

impl Store for FileStore {
    fn load(&self, key: &str) -> Result<Option<Document>, StoreError> {
        self.attempt(|| patiently(|| self.read(key)))
    }

    fn save(&self, key: &str, value: &str, expected_version: i64) -> Result<bool, StoreError> {
        self.attempt(|| self.write(key, value, expected_version))
    }
}

/// The last part of the name if this store makes such names.
fn own_end(name: &str) -> Option<&str> {
    let is_hex = |text: &str| text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    let parts: Vec<_> = name.split('.').collect();
    let is_own = match parts[..] {
        ["", "gitignore"] => true,
        [hash, middle, end] if hash.len() == 64 && is_hex(hash) => match end {
            "json" => middle.parse::<i64>().is_ok(),
            "tmp" => {
                let lengths = middle.split('-').map(|part| if is_hex(part) { part.len() } else { 0 });
                lengths.eq([8, 4, 4, 4, 12])
            }
            _ => false,
        },
        _ => false,
    };
    is_own.then(|| parts[parts.len() - 1])
}

/// Repeats what Windows refuses while a file is in use: one that another process is just removing, or that a virus
/// scanner looks at, gives "access denied", "sharing violation" or "delete pending". Who really lacks the right gets the
/// same error a little later.
fn patiently<T>(mut work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let end = Instant::now() + PATIENCE;
    loop {
        let done = work();
        let code = done.as_ref().err().and_then(io::Error::raw_os_error);
        if !(cfg!(windows) && matches!(code, Some(5 | 32 | 303)) && Instant::now() < end) {
            return done;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// A new file that only its owner can read.
fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.write(true).create_new(true).open(path)
}

/// Makes a new name durable. Windows cannot open a directory.
fn sync_directory(path: &Path) -> io::Result<()> {
    if cfg!(windows) {
        return Ok(());
    }
    match File::open(path)?.sync_all() {
        // Not every file system can do it.
        Err(error) if error.kind() == ErrorKind::InvalidInput => Ok(()),
        done => done,
    }
}
