//! A trusted gateway describes operations. Guests never choose an origin, headers or file type.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Response, StatusCode, Url, header};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, net::IpAddr, sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub const MAX_FILE: usize = 16 << 20;
pub(crate) const MAX_JSON: usize = 1 << 20;

#[derive(Deserialize, Serialize)]
pub struct Operation {
    pub description: String,
    #[serde(default)]
    pub autocomplete: bool,
    conflict: Option<String>,
    media: String,
    filename: Option<String>,
}

pub type Catalog = BTreeMap<String, Operation>;

pub struct Services {
    client: Client,
    origin: Url,
    token: String,
    pub operations: Catalog,
    files: Arc<Semaphore>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChannelAppend {
    pub append_on_create: serde_json::Value,
    pub keep: std::num::NonZeroU16,
}

pub(crate) struct Redraw {
    pub provider: String,
    pub revision: String,
    pub append: Option<ChannelAppend>,
    pub buttons: Vec<crate::runtime::Button>,
}

pub struct Attachment {
    pub(crate) redraw: Option<Box<Redraw>>,
    pub(crate) controls: Vec<crate::app::Control>,
    pub(crate) expression: Option<Box<crate::app::expressions::Preview>>,
    pub caption: Option<String>,
    pub filename: String,
    pub media: String,
    pub bytes: Vec<u8>,
    // Reserve the full maximum until the response body has been sent or dropped.
    pub(crate) _slots: [OwnedSemaphorePermit; 2],
}

#[derive(Clone, Copy)]
pub(crate) enum Destination {
    Attachment(usize),
    Playback,
}

pub struct Playback {
    pub(crate) pcm: crate::wav::PcmStream,
    _slots: [OwnedSemaphorePermit; 2],
}

// Same opaque WIT handle, different consumers selected by the host.
pub enum File {
    Attachment(Attachment),
    Playback(Playback),
}

impl AsRef<[u8]> for Attachment {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

pub enum Data {
    Json(String),
    File(File),
}

// Only locally generated messages are passed to Discord.
#[derive(Debug)]
pub struct UserError(pub String);
impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UserError {}

pub(crate) fn is_typst(name: &str) -> bool {
    matches!(name, "official.typst.render" | "official.typst.pdf")
}

pub fn valid_operation(id: &str) -> bool {
    let mut parts = id.split('.');
    parts.next() == Some("official")
        && parts.clone().count() == 2
        && parts.all(crate::runtime::valid_id)
}

pub(crate) async fn body(mut response: Response, max: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= max - bytes.len(),
            UserError("公式 API の応答がサイズ上限を超えました。".into())
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Only the host configures these links. Never accept an origin from a plugin.
pub(crate) fn official_origin(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    let private =
        url.host_str().is_some_and(
            |host| match host.trim_matches(['[', ']']).parse::<IpAddr>() {
                Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
                Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local(),
                Err(_) => false,
            },
        );
    ensure!(
        (url.scheme() == "https" || (url.scheme() == "http" && private))
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "公式 API と処理サーバーには HTTPS またはループバック・プライベート IP の HTTP オリジンを指定してください"
    );
    Ok(url)
}

impl Services {
    pub async fn connect(url: &str, token: String) -> Result<Self> {
        let origin = official_origin(url)?;
        ensure!(
            token.len() >= 32 && token.bytes().all(|b| b.is_ascii_graphic()),
            "公式 API の資格情報が不正です"
        );
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(35))
            .timeout(Duration::from_secs(35))
            .build()?;
        let response = client
            .get(origin.join("v1/operations")?)
            .bearer_auth(&token)
            .send()
            .await?;
        ensure!(
            response.status() == StatusCode::OK,
            "公式 API の操作一覧を取得できません ({})",
            response.status()
        );
        let operations: Catalog = serde_json::from_slice(&body(response, 65536).await?)?;
        for (name, op) in &operations {
            ensure!(
                valid_operation(name) && !op.description.trim().is_empty(),
                "公式 API の操作定義が不正です"
            );
            if let Some(file) = &op.filename {
                ensure!(
                    (1..=100).contains(&file.len())
                        && !file.starts_with('.')
                        && file
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
                        && op.media.contains('/')
                        && op
                            .media
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric()
                                || matches!(c, b'.' | b'+' | b'-' | b'/')),
                    "公式 API の添付形式が不正です"
                );
            } else {
                ensure!(
                    op.media == "application/json",
                    "公式 API のデータ形式が不正です"
                );
            }
        }
        Ok(Self {
            client,
            origin,
            token,
            operations,
            files: Arc::new(Semaphore::new(4)),
        })
    }

    pub(crate) async fn call(
        &self,
        guild: u64,
        plugin: &str,
        name: &str,
        input: Vec<u8>,
        destination: Destination,
        plugin_files: &Arc<Semaphore>,
    ) -> Result<Data> {
        let op = self.operations.get(name).context("未提供の操作です")?;

        let file = if let Some(filename) = &op.filename {
            ensure!(
                !matches!(destination, Destination::Attachment(0)),
                UserError("この操作ではファイルを添付できません。".into())
            );
            ensure!(
                !matches!(destination, Destination::Playback) || op.media == "audio/wav",
                "VC では音声ファイルだけを再生できます"
            );
            let reserve = |slots: &Arc<Semaphore>| {
                slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| UserError("添付処理が混み合っています。".into()))
            };
            Some((filename, [reserve(&self.files)?, reserve(plugin_files)?]))
        } else {
            None
        };
        let playback = file.is_some() && matches!(destination, Destination::Playback);
        let request = self
            .client
            .post(self.origin.join(&format!("v1/call/{name}"))?)
            .bearer_auth(&self.token)
            .header(
                header::ACCEPT,
                if playback { "audio/L16" } else { &op.media },
            )
            .header("x-nelfie-guild", guild)
            .header("x-nelfie-plugin", plugin)
            .header(
                header::CONTENT_TYPE,
                if is_typst(name) {
                    nelfie_document::MIME
                } else {
                    "application/json"
                },
            )
            .body(input);
        // The bounded playback queue drains at real time, which can outlast
        // the synthesis deadline. Limit idle reads independently of duration.
        let response = if playback {
            request.timeout(crate::wav::PLAYBACK_LIMIT)
        } else {
            request
        }
        .send()
        .await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::TOO_MANY_REQUESTS => {
                let wait = response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok());
                return Err(UserError(match wait {
                    Some(n) => {
                        format!("公式 API の利用枠を超えました。{n} 秒後に再試行してください。")
                    }
                    None => "公式 API が混み合っています。時間をおいてお試しください。".into(),
                })
                .into());
            }
            StatusCode::PAYLOAD_TOO_LARGE => {
                return Err(UserError("入力または出力が上限を超えました。".into()).into());
            }
            StatusCode::CONFLICT => {
                return Err(UserError(
                    op.conflict
                        .clone()
                        .unwrap_or_else(|| "この入力と出力形式は組み合わせられません。".into()),
                )
                .into());
            }
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                return Err(UserError(
                    "入力を処理できません。内容や構文を確認してください。".into(),
                )
                .into());
            }
            status => bail!("公式 API の呼び出しに失敗しました ({status})"),
        }
        if playback {
            let (_, slots) = file.unwrap();
            return Ok(Data::File(File::Playback(Playback {
                pcm: crate::wav::PcmStream::open(response)?,
                _slots: slots,
            })));
        }
        ensure!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .and_then(|m| m.split(';').next())
                == Some(op.media.as_str()),
            "公式 API の応答形式が一致しません"
        );
        if let Some((filename, slot)) = file {
            let Destination::Attachment(max_file) = destination else {
                unreachable!()
            };
            let bytes = body(response, max_file.min(MAX_FILE)).await?;
            ensure!(!bytes.is_empty(), "添付が空です");
            Ok(Data::File(File::Attachment(Attachment {
                redraw: None,
                controls: vec![],
                expression: None,
                caption: None,
                filename: filename.clone(),
                media: op.media.clone(),
                bytes,
                _slots: slot,
            })))
        } else {
            Ok(Data::Json(String::from_utf8(
                body(response, MAX_JSON).await?,
            )?))
        }
    }
}

#[test]
fn official_http_requires_a_local_ip_literal() {
    for url in [
        "https://example.com",
        "http://127.0.0.1",
        "http://192.168.10.13:8082",
        "http://10.1.0.1",
        "http://172.31.0.1",
        "http://[fd00::1]:50022",
    ] {
        assert!(official_origin(url).is_ok(), "{url}");
    }
    for url in [
        "http://0.0.0.0",
        "http://172.32.0.1",
        "http://example.com",
        "http://169.254.169.254",
        "http://user@10.0.0.1",
        "http://10.0.0.1/path",
        "https://example.com/?q=1",
    ] {
        assert!(official_origin(url).is_err(), "{url}");
    }
}
