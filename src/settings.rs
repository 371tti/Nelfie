//! Server settings are separate from plugin config.yaml and its UI schema.
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use std::{
    fs,
    io::{ErrorKind, Write},
    path::PathBuf,
};

#[derive(clap::Args)]
pub struct ConfigFile {
    /// TOML ファイルのパス。存在しない場合はひな形を作成
    #[arg(long)]
    config: Option<PathBuf>,
    /// 設定ファイルの生成と読み込みだけを行い終了
    #[arg(long)]
    init: bool,
}

impl ConfigFile {
    pub fn load<T: DeserializeOwned>(&self, default: &str, template: &str) -> Result<Option<T>> {
        let path = self.config.as_deref().unwrap_or_else(|| default.as_ref());
        let contents = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let dir = path.parent().context("設定ファイル名を指定してください")?;
                fs::create_dir_all(dir)
                    .with_context(|| format!("{} を作成できません", dir.display()))?;
                let mut file = tempfile::NamedTempFile::new_in(dir)?;
                file.write_all(template.as_bytes())?;
                file.persist_noclobber(path)
                    .with_context(|| format!("{} を作成できません", path.display()))?;
                eprintln!("設定ファイルを作成しました　{}", path.display());
                template.to_owned()
            }
            Err(e) => return Err(e).with_context(|| format!("{} を開けません", path.display())),
        };
        let settings = toml::from_str(&contents)
            .with_context(|| format!("設定ファイルが不正です　{}", path.display()))?;
        if self.init {
            eprintln!("設定ファイルを読み込みました　{}", path.display());
            return Ok(None);
        }
        Ok(Some(settings))
    }
}
