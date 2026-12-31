//! Binary capabilities are local to a call. A child gets only explicitly
//! selected arguments, never its parent's file table or conversation scope.
use super::{Access, Data, Destination, Scope, UserError};
use crate::services::{Attachment, File};
use anyhow::{Result, ensure};
use nelfie_document::{Asset, COUNT, Document, FILE_LIMIT, TOTAL_LIMIT};
use parking_lot::Mutex;
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Default)]
pub(super) struct Exchange {
    files: Mutex<BTreeMap<String, Arc<Blob>>>,
    pub(super) images: BTreeMap<String, Scope>,
    reads: std::sync::atomic::AtomicU8,
}
struct Blob {
    filename: String,
    media: String,
    bytes: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    source: String,
    #[serde(default)]
    files: Vec<Input>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    file: String,
}

impl Access {
    pub(crate) fn put_file(
        &self,
        filename: String,
        media: String,
        bytes: Vec<u8>,
    ) -> Result<String, String> {
        if self.completing || self.turn.as_ref().is_some_and(|t| t.passive) {
            return Err("この処理ではファイルを作成できません。".into());
        }
        if filename.is_empty()
            || filename.len() > 255
            || filename.contains(['/', '\\'])
            || filename.chars().any(char::is_control)
            || matches!(filename.as_str(), "." | "..")
            || media.len() > 100
            || !media.split_once('/').is_some_and(|(a, b)| {
                [a, b].iter().all(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))
                })
            })
        {
            return Err("ファイル名またはメディア形式が不正です。".into());
        }
        let mut files = self.exchange.files.lock();
        if bytes.len() > FILE_LIMIT
            || files.len() >= 16
            || bytes.len() + files.values().map(|v| v.bytes.len()).sum::<usize>() > 16 << 20
        {
            return Err("ファイルは1件4 MiB、1回の処理で16件・合計16 MiBまでです。".into());
        }
        let id = format!("file:{}", crate::app::revision());
        files.insert(
            id.clone(),
            Arc::new(Blob {
                filename,
                media,
                bytes,
            }),
        );
        Ok(id)
    }

    pub(super) fn image_scope(&self, id: &str) -> Option<&Scope> {
        self.exchange
            .images
            .get(id)
            .or_else(|| self.turn.as_ref().and(self.scope.as_ref()))
    }

    fn blob(&self, id: &str) -> Result<Arc<Blob>> {
        if id.starts_with("nelfie:")
            && let Some(scope) = self.image_scope(id)
        {
            let (media, bytes) = self.app.0.images.file(scope, id)?;
            let filename = format!("image.{}", media.trim_start_matches("image/"));
            return Ok(Arc::new(Blob {
                filename,
                media,
                bytes,
            }));
        }
        self.exchange.files.lock().get(id).cloned().ok_or_else(|| {
            UserError("このファイルは渡されていないか、期限切れです。".into()).into()
        })
    }

    pub(crate) fn read_file(&self, id: &str) -> Result<Vec<u8>, String> {
        use std::sync::atomic::Ordering;
        if self
            .exchange
            .reads
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 16).then_some(n + 1)
            })
            .is_err()
        {
            return Err("読み取りは16回までです。".into());
        }
        self.blob(id)
            .map(|b| b.bytes.clone())
            .map_err(|e| e.to_string())
    }

    pub(super) fn delegate(&self, child: &mut Self, id: &str, image: bool) -> Result<()> {
        if id.starts_with("nelfie:")
            && let Some(scope) = self.image_scope(id)
        {
            ensure!(
                child.exchange.images.len() < COUNT,
                UserError("画像参照が多すぎます。".into())
            );
            child.exchange.images.insert(id.into(), scope.clone());
        } else {
            ensure!(!image, UserError("画像参照を指定してください。".into()));
            let blob = self.blob(id)?;
            child.exchange.files.get_mut().insert(id.into(), blob);
        }
        Ok(())
    }

    pub(super) fn attach(&self, id: &str) -> Result<Data> {
        let Destination::Attachment(max) = self.destination else {
            anyhow::bail!("添付できません")
        };
        let file = self.blob(id)?;
        ensure!(
            !self.completing && !file.bytes.is_empty() && file.bytes.len() <= max,
            UserError("添付サイズが不正です。".into())
        );
        let acquire = |s: &Arc<tokio::sync::Semaphore>| {
            s.clone()
                .try_acquire_owned()
                .map_err(|_| UserError("添付処理が混み合っています。".into()))
        };
        Ok(Data::File(File::Attachment(Attachment {
            redraw: None,
            controls: vec![],
            expression: None,
            caption: None,
            filename: file.filename.clone(),
            media: file.media.clone(),
            _slots: [acquire(&self.app.0.conversions)?, acquire(&self.files)?],
            bytes: file.bytes.clone(),
        })))
    }

    pub(super) fn document(&self, input: &str) -> Result<Vec<u8>> {
        let req: Request = serde_json::from_str(input)
            .map_err(|_| UserError("Typst の入力が不正です。".into()))?;
        ensure!(
            req.files.len() <= COUNT,
            UserError("添付は12件までです。".into())
        );
        let mut files = Vec::new();
        let mut total = 0;
        for entry in req.files {
            let file = self.blob(&entry.file)?;
            total += file.bytes.len();
            ensure!(
                total <= TOTAL_LIMIT,
                UserError("添付の合計は8 MiBまでです。".into())
            );
            files.push(Asset {
                path: entry.path,
                data: file.bytes.clone(),
            });
        }
        Document {
            source: req.source,
            files,
        }
        .encode()
        .map_err(|s| UserError(s.into()).into())
    }
}
