use std::fs::File;

use anyhow::Result;
use nelfie::plugin::{Database, DatabaseChange, FilesystemDatabase};

#[test]
fn filesystem_database_batches_recovers_and_reopens() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("state");
    let database = FilesystemDatabase::open(&path)?;

    database.apply(&[
        DatabaseChange::Put {
            key: b"plugin/a".to_vec(),
            value: b"package".to_vec(),
        },
        DatabaseChange::Put {
            key: b"kv/a/key".to_vec(),
            value: b"value".to_vec(),
        },
    ])?;
    assert!(FilesystemDatabase::open(&path).is_err());
    assert_eq!(database.get(b"plugin/a")?, Some(b"package".to_vec()));
    assert_eq!(
        database.scan_prefix(b"kv/a/")?,
        vec![(b"kv/a/key".to_vec(), b"value".to_vec())]
    );

    let interrupted = [
        DatabaseChange::Delete {
            key: b"plugin/a".to_vec(),
        },
        DatabaseChange::Put {
            key: b"kv/a/key".to_vec(),
            value: b"updated".to_vec(),
        },
    ];
    let mut journal = File::create(path.join(".journal"))?;
    ciborium::ser::into_writer(&interrupted, &mut journal)?;
    journal.sync_all()?;
    drop(journal);
    drop(database);

    let reopened = FilesystemDatabase::open(&path)?;
    assert_eq!(reopened.get(b"plugin/a")?, None);
    assert_eq!(reopened.get(b"kv/a/key")?, Some(b"updated".to_vec()));
    Ok(())
}

#[test]
fn filesystem_database_copy_restores_plugin_state() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("source");
    let backup = directory.path().join("backup");
    let records = [
        (
            b"plugin/7/chat/1.0.0/hash".as_slice(),
            b"package".as_slice(),
        ),
        (b"grant/7/chat/scope".as_slice(), b"grant".as_slice()),
        (b"config/7/chat/settings".as_slice(), b"config".as_slice()),
        (b"kv/7/chat/session".as_slice(), b"state".as_slice()),
    ];
    let database = FilesystemDatabase::open(&source)?;
    database.apply(
        &records
            .iter()
            .map(|(key, value)| DatabaseChange::Put {
                key: key.to_vec(),
                value: value.to_vec(),
            })
            .collect::<Vec<_>>(),
    )?;
    drop(database);

    std::fs::create_dir(&backup)?;
    for entry in std::fs::read_dir(&source)? {
        let entry = entry?;
        std::fs::copy(entry.path(), backup.join(entry.file_name()))?;
    }

    let restored = FilesystemDatabase::open(&backup)?;
    for (key, value) in records {
        assert_eq!(restored.get(key)?, Some(value.to_vec()));
    }
    Ok(())
}
