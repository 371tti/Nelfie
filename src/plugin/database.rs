use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Persistent key-value storage used by the Core. Prefix scans return each
/// matching key once in bytewise order. `apply` commits the whole ordered batch
/// as one unit; later changes to the same key take precedence. An error means
/// the batch was not committed, and a successful batch is visible to the next
/// operation.
pub trait Database: Send + Sync {
    /// Read the exact key.
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;

    /// Read every entry whose key starts with `prefix`.
    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>>;

    /// Commit a set of ordered changes atomically.
    fn apply(&self, changes: &[Change]) -> Result<()>;
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Change {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

#[derive(Default)]
pub struct MemoryDatabase {
    values: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
}

impl Database for MemoryDatabase {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.values.lock().unwrap().get(key).cloned())
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(self
            .values
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect())
    }

    fn apply(&self, changes: &[Change]) -> Result<()> {
        let mut values = self.values.lock().unwrap();
        for change in changes {
            match change {
                Change::Put { key, value } => {
                    values.insert(key.clone(), value.clone());
                }
                Change::Delete { key } => {
                    values.remove(key);
                }
            }
        }
        Ok(())
    }
}

/// Filesystem-backed implementation. Records are content-addressed by their
/// key. A published journal is the transaction's commit point and is replayed
/// after an interrupted write.
pub struct FilesystemDatabase {
    root: PathBuf,
    _lock: File,
    gate: Mutex<()>,
}

#[derive(Deserialize, Serialize)]
struct Record {
    key: Vec<u8>,
    value: Vec<u8>,
}

impl FilesystemDatabase {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let root = path.as_ref().to_path_buf();
        fs::create_dir_all(&root).context("create database directory")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join(".lock"))
            .context("open database lock")?;
        lock.try_lock()
            .context("database directory is already open")?;
        let database = Self {
            root,
            _lock: lock,
            gate: Mutex::new(()),
        };
        database.recover()?;
        Ok(database)
    }

    fn recover(&self) -> Result<()> {
        let journal = self.root.join(".journal");
        if !journal.exists() {
            return Ok(());
        }
        let bytes = fs::read(&journal).context("read database journal")?;
        let changes: Vec<Change> =
            ciborium::de::from_reader(bytes.as_slice()).context("decode database journal")?;
        self.apply_records(&changes)?;
        fs::remove_file(journal).context("remove committed database journal")?;
        Ok(())
    }

    fn apply_records(&self, changes: &[Change]) -> Result<()> {
        for change in changes {
            match change {
                Change::Put { key, value } => self.write_record(key, value)?,
                Change::Delete { key } => {
                    let path = self.record_path(key);
                    remove_if_exists(&path)?;
                    remove_if_exists(&old_path(&path))?;
                }
            }
        }
        Ok(())
    }

    fn write_record(&self, key: &[u8], value: &[u8]) -> Result<()> {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let path = self.record_path(key);
        let temp = self.root.join(format!(
            ".write-{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let file = File::create(&temp).context("create database record temporary file")?;
        let mut writer = std::io::BufWriter::new(file);
        ciborium::ser::into_writer(
            &Record {
                key: key.to_vec(),
                value: value.to_vec(),
            },
            &mut writer,
        )
        .context("encode database record")?;
        writer.flush().context("flush database record")?;
        writer
            .get_ref()
            .sync_all()
            .context("sync database record")?;
        drop(writer);

        let old = old_path(&path);
        if path.exists() {
            remove_if_exists(&old)?;
            fs::rename(&path, &old).context("move old database record")?;
        }
        if let Err(error) = fs::rename(&temp, &path) {
            if old.exists() {
                let _ = fs::rename(&old, &path);
            }
            let _ = fs::remove_file(&temp);
            return Err(error).context("replace database record");
        }
        remove_if_exists(&old)?;
        Ok(())
    }

    fn record_path(&self, key: &[u8]) -> PathBuf {
        let hash = Sha256::digest(key);
        self.root.join(format!("{}.record", hex(&hash)))
    }

    fn records(&self) -> Result<Vec<Record>> {
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.root).context("list database records")? {
            let entry = entry?;
            let path = entry.path();
            if path
                .extension()
                .is_none_or(|extension| extension != "record")
            {
                continue;
            }
            let mut bytes = Vec::new();
            File::open(path)?.read_to_end(&mut bytes)?;
            let record: Record =
                ciborium::de::from_reader(bytes.as_slice()).context("decode database record")?;
            ensure!(
                self.record_path(&record.key) == entry.path(),
                "database record key does not match its file name"
            );
            records.push(record);
        }
        Ok(records)
    }
}

impl Database for FilesystemDatabase {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let _gate = self.gate.lock().unwrap();
        self.recover()?;
        let path = self.record_path(key);
        if !path.exists() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;
        let record: Record =
            ciborium::de::from_reader(bytes.as_slice()).context("decode database record")?;
        ensure!(record.key == key, "database key hash collision");
        Ok(Some(record.value))
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let _gate = self.gate.lock().unwrap();
        self.recover()?;
        let mut records: Vec<_> = self
            .records()?
            .into_iter()
            .filter(|record| record.key.starts_with(prefix))
            .map(|record| (record.key, record.value))
            .collect();
        records.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(records)
    }

    fn apply(&self, changes: &[Change]) -> Result<()> {
        let _gate = self.gate.lock().unwrap();
        self.recover()?;
        if changes.is_empty() {
            return Ok(());
        }
        let journal = self.root.join(".journal");
        let temp = self.root.join(".journal.tmp");
        let file = File::create(&temp).context("create database journal")?;
        let mut writer = std::io::BufWriter::new(file);
        ciborium::ser::into_writer(changes, &mut writer).context("encode database journal")?;
        writer.flush().context("flush database journal")?;
        writer
            .get_ref()
            .sync_all()
            .context("sync database journal")?;
        drop(writer);
        fs::rename(&temp, &journal).context("publish database journal")?;
        // Once the journal is published, the batch is committed. Applying the
        // records or removing the journal can be retried by the next operation.
        if self.apply_records(changes).is_ok() {
            let _ = fs::remove_file(journal);
        }
        Ok(())
    }
}

fn old_path(path: &Path) -> PathBuf {
    path.with_extension("old")
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[usize::from(byte >> 4)] as char);
        text.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    text
}
