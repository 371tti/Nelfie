use anyhow::{Context, Result, ensure};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

use crate::{config::Values, package::digest};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Sealed {
    nonce: [u8; 24],
    ciphertext: String,
}

// One writer per data directory. A single rename commits the Guild settings,
// encrypted secrets, package references, and enabled flags together.
pub(crate) struct Storage {
    root: PathBuf,
    cipher: XChaCha20Poly1305,
    _lock: fs::File,
}

pub(crate) fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = NamedTempFile::new_in(path.parent().unwrap())?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

impl Storage {
    pub fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(root.join("packages"))?;
        fs::create_dir_all(root.join("guilds"))?;
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("bot.lock"))?;
        lock.try_lock()
            .context("同じ保存先で複数の Bot を起動できません")?;
        let key = root.join("secret.key");
        if !key.try_exists()? {
            replace(&key, &rand::random::<[u8; 32]>())?;
        }
        let cipher = XChaCha20Poly1305::new_from_slice(&fs::read(key)?)
            .map_err(|_| anyhow::anyhow!("Secret 保存鍵の長さが不正です"))?;
        Ok(Self {
            root,
            cipher,
            _lock: lock,
        })
    }

    pub fn seal(&self, context: &str, values: &Values) -> Result<Option<Sealed>> {
        if values.is_empty() {
            return Ok(None);
        }
        let nonce = rand::random::<[u8; 24]>();
        let ciphertext = self
            .cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: &serde_json::to_vec(values)?,
                    aad: context.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("Secret の保存に失敗しました"))?;
        Ok(Some(Sealed {
            nonce,
            ciphertext: hex::encode(ciphertext),
        }))
    }

    pub fn unseal(&self, context: &str, sealed: &Option<Sealed>) -> Result<Values> {
        let Some(blob) = sealed else {
            return Ok(Values::new());
        };
        let plaintext = self
            .cipher
            .decrypt(
                (&blob.nonce).into(),
                Payload {
                    msg: &hex::decode(&blob.ciphertext)?,
                    aad: context.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("Secret の復元に失敗しました"))?;
        Ok(serde_json::from_slice(&plaintext)?)
    }

    fn guild(&self, guild: u64) -> PathBuf {
        self.root.join("guilds").join(format!("{guild}.json"))
    }
    pub fn read(&self, guild: u64) -> Result<Option<Vec<u8>>> {
        let path = self.guild(guild);
        Ok(if path.try_exists()? {
            Some(fs::read(path)?)
        } else {
            None
        })
    }
    pub fn commit(&self, guild: u64, bytes: &[u8]) -> Result<()> {
        replace(&self.guild(guild), bytes)
    }
    pub fn load(&self, id: &str) -> Result<Vec<u8>> {
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "ダイジェストが不正です"
        );
        let bytes = fs::read(self.root.join("packages").join(format!("{id}.zip")))?;
        ensure!(
            digest(&bytes) == id,
            "保存済みパッケージのダイジェストが一致しません"
        );
        Ok(bytes)
    }
    pub fn cache(&self, id: &str, bytes: &[u8]) -> Result<()> {
        let path = self.root.join("packages").join(format!("{id}.zip"));
        if !path.try_exists()? {
            replace(&path, bytes)?;
        }
        Ok(())
    }
}
