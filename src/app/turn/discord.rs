// Only IDs from an incoming Discord event can become renewable sources.
// Signed URLs and the bot's REST client never cross the guest boundary.
use super::{Images, MAX_IMAGE, MAX_INPUT_IMAGES, Scope, Turn, vision};
use crate::services::{UserError, body};
use anyhow::{Context, Result, ensure};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime},
};
use twilight_model::{channel::Attachment, id::Id};

#[derive(Default, Deserialize)]
#[serde(default)]
pub(in crate::app) struct ImageOptions {
    pub reply_images: bool,
    pub restore_images: bool,
    pub report_omissions: bool,
    pub history_images: Option<Vec<String>>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ImageSource {
    pub reference: String,
    message: u64,
    attachment: u64,
}

pub(crate) fn image_media(file: &Attachment) -> Option<&'static str> {
    let media = file
        .content_type
        .as_deref()
        .unwrap_or_default()
        .split(';')
        .next()?
        .trim();
    match media.to_ascii_lowercase().as_str() {
        "image/gif" => Some("image/gif"),
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "" | "application/octet-stream" => match file
            .filename
            .rsplit_once('.')?
            .1
            .to_ascii_lowercase()
            .as_str()
        {
            "gif" => Some("image/gif"),
            "png" => Some("image/png"),
            "jpg" | "jpeg" => Some("image/jpeg"),
            "webp" => Some("image/webp"),
            _ => None,
        },
        _ => None,
    }
}

pub(in crate::app) fn cdn_url(channel: u64, file: &Attachment) -> Result<Url> {
    let invalid = || UserError("Discord の添付画像を確認できません。".into());
    let url = Url::parse(&file.url).map_err(|_| invalid())?;
    ensure!(
        url.origin().ascii_serialization() == "https://cdn.discordapp.com"
            && url.username().is_empty()
            && url.password().is_none()
            && ["attachments", "ephemeral-attachments"]
                .iter()
                .any(|path| url
                    .path()
                    .strip_prefix(&format!("/{path}/{channel}/{}/", file.id))
                    .is_some_and(|name| !name.is_empty() && !name.contains('/'))),
        invalid()
    );
    Ok(url)
}

fn expired(url: &Url) -> bool {
    let now = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs();
    url.query_pairs().any(|(key, value)| {
        key == "ex" && u64::from_str_radix(&value, 16).is_ok_and(|expires| expires <= now)
    })
}

fn unavailable() -> UserError {
    UserError("添付画像を読み込めませんでした。画像を再送してください。".into())
}

// Request each source message at most once per turn, including failed lookups.
#[derive(Default)]
struct Messages(BTreeMap<u64, Option<Vec<Attachment>>>);

impl Messages {
    async fn attachment(
        &mut self,
        http: &twilight_http::Client,
        scope: &Scope,
        message: u64,
        attachment: u64,
    ) -> Option<&Attachment> {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(message) {
            let fetched = async {
                let response = match http
                    .message(Id::new_checked(scope.channel)?, Id::new_checked(message)?)
                    .await
                {
                    Ok(response) => response,
                    Err(error) if matches!(error.kind(), twilight_http::error::ErrorType::Response {status,..} if status.get()==404) =>
                    {
                        return Some(vec![]);
                    }
                    Err(_) => return None,
                };
                let post = response.model().await.ok()?;
                (post.channel_id.get() == scope.channel
                    && post.id.get() == message
                    && post.guild_id.is_none_or(|g| g.get() == scope.guild))
                .then_some(post.attachments)
            };
            entry.insert(
                tokio::time::timeout(Duration::from_secs(5), fetched)
                    .await
                    .ok()
                    .flatten(),
            );
        }
        self.0
            .get(&message)?
            .as_ref()?
            .iter()
            .find(|a| a.id.get() == attachment)
    }
}

pub(in crate::app) async fn fetch(client: &reqwest::Client, url: Url) -> Result<Vec<u8>> {
    fetch_cdn(client, url, MAX_IMAGE).await
}

pub(in crate::app) async fn fetch_image(client: &reqwest::Client, url: Url) -> Result<Vec<u8>> {
    fetch_cdn(client, url, vision::MAX_DOWNLOAD).await
}

fn rejected(error: &anyhow::Error) -> bool {
    matches!(
        error
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status),
        Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
    )
}

async fn fetch_cdn(client: &reqwest::Client, url: Url, limit: usize) -> Result<Vec<u8>> {
    // Retry one transient GET, never a generation or a rate-limited request.
    for attempt in 0..=1 {
        let result = async {
            let response = client
                .get(url.clone())
                .header(
                    reqwest::header::USER_AGENT,
                    "DiscordBot (https://github.com/371tti/Nelfie, 0.3)",
                )
                .timeout(Duration::from_secs(10))
                .send()
                .await?
                .error_for_status()?;
            ensure!(response.status().is_success(), "unexpected CDN response");
            body(response, limit).await
        }
        .await;
        let Err(error) = result else { return result };
        let http = error.downcast_ref::<reqwest::Error>();
        let status = http.and_then(reqwest::Error::status);
        let transient = status.is_some_and(|s| s.is_server_error())
            || http.is_some_and(|e| e.is_timeout() || e.is_connect() || e.is_body());
        if transient && attempt == 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        // Never log a signed URL, filename or response body.
        eprintln!("Discord CDN GET failed status={status:?} transient={transient}");
        let message = match status {
            Some(StatusCode::TOO_MANY_REQUESTS) => {
                "Discord の画像取得が混み合っています。少し待って再試行してください。"
            }
            Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) => {
                "Discord の添付画像にアクセスできません。投稿と閲覧権限を確認してください。"
            }
            _ if transient => "Discord の画像取得が一時的に失敗しました。もう一度お試しください。",
            _ => return Err(unavailable().into()),
        };
        return Err(error.context(UserError(message.into())));
    }
    unreachable!()
}

async fn download<F: Future<Output = Result<Vec<u8>>> + Send>(
    fetch: &(impl Fn(Url) -> F + Sync),
    url: Url,
    file: &Attachment,
) -> Result<(&'static str, Vec<u8>)> {
    let media = image_media(file).ok_or_else(unavailable)?;
    ensure!(file.size <= vision::MAX_DOWNLOAD as u64, unavailable());
    vision::prepare(media, fetch(url).await?).await
}

impl Messages {
    async fn current<F: Future<Output = Result<Vec<u8>>> + Send>(
        &mut self,
        fetch: &(impl Fn(Url) -> F + Sync),
        scope: &Scope,
        file: &Attachment,
        url: Url,
        origin: Option<(&twilight_http::Client, u64)>,
    ) -> Result<(&'static str, Vec<u8>)> {
        let Some((http, message)) = origin else {
            return download(fetch, url, file).await;
        };
        if !expired(&url) {
            match download(fetch, url.clone(), file).await {
                Err(error) if rejected(&error) => (),
                result => return result,
            }
        }
        let fresh = self
            .attachment(http, scope, message, file.id.get())
            .await
            .context(UserError(
                "画像を再取得できません。元の投稿と履歴の閲覧権限を確認してください。".into(),
            ))?;
        let renewed = cdn_url(scope.channel, fresh)?;
        ensure!(renewed != url && !expired(&renewed), unavailable());
        download(fetch, renewed, fresh).await
    }
}

impl Images {
    pub(in crate::app) async fn context<F: Future<Output = Result<Vec<u8>>> + Send>(
        &self,
        fetch: impl Fn(Url) -> F + Sync,
        scope: &Scope,
        turn: &Turn,
        options: &ImageOptions,
        mut previous: Vec<ImageSource>,
    ) -> Result<Value> {
        #[cfg(test)]
        let fetch = |url: Url| match turn.test_cdn {
            Some(addr) => fetch(
                format!(
                    "http://{addr}{}?{}",
                    url.path(),
                    url.query().unwrap_or_default()
                )
                .parse()
                .unwrap(),
            ),
            None => fetch(url),
        };
        let mut images = Vec::new();
        let mut sources = Vec::new();
        let mut omitted = Vec::new();
        let mut messages = Messages::default();
        let (files, message) = if options.reply_images
            && !turn.passive
            && !turn.attachments.iter().any(|a| image_media(a).is_some())
        {
            (&turn.reply_images, turn.reply_id)
        } else {
            (&turn.attachments, turn.message_id)
        };
        for file in files {
            // Other formats (e.g. SVG) belong to discord.files, not the vision input.
            if image_media(file).is_none() {
                continue;
            }
            if file.size > vision::MAX_DOWNLOAD as u64 || images.len() >= 4 {
                if turn.passive {
                    continue;
                }
                let reason = if images.len() >= 4 {
                    "画像は一度に4枚までです。"
                } else {
                    "画像は1枚16 MiBまでです。"
                };
                if options.report_omissions {
                    omitted.push(reason.to_owned());
                    continue;
                }
                return Err(UserError(reason.into()).into());
            }
            let url = cdn_url(scope.channel, file)?;
            let origin = message.filter(|_| {
                scope.private.is_none()
                    && !file.ephemeral
                    && url.path().starts_with("/attachments/")
            });
            // A reply can quote a post already collected passively. Reuse its
            // handle and never restore the same attachment a second time.
            let existing = previous.iter().position(|source| {
                Some(source.message) == origin && source.attachment == file.id.get()
            });
            let reference = match existing {
                Some(index) => previous[index].reference.clone(),
                None => format!("nelfie:{}", super::revision()),
            };
            if turn.passive && origin.is_none() {
                continue;
            }
            if !turn.passive && self.lookup(scope, &reference).is_none() {
                let renewable = turn.http.as_deref().zip(origin);
                match messages.current(&fetch, scope, file, url, renewable).await {
                    Ok((media, bytes)) => self.cache(scope, reference.clone(), media, bytes),
                    Err(error) if options.report_omissions => {
                        omitted.push(error.downcast::<UserError>()?.0);
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            if let Some(index) = existing {
                previous.remove(index);
            }
            if let Some(message) = origin {
                sources.push(ImageSource {
                    reference: reference.clone(),
                    message,
                    attachment: file.id.get(),
                });
            }
            images.push(reference);
        }
        // Never answer a question about missing images from unrelated history.
        if images.is_empty()
            && let Some(reason) = omitted.first()
        {
            return Err(UserError(reason.clone()).into());
        }
        // Limit history restoration to handles still present in Chat.
        if !turn.passive
            && let Some(http) = &turn.http
        {
            let restore = async {
                for source in previous
                    .iter()
                    .rev()
                    .filter(|s| {
                        options
                            .history_images
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&s.reference))
                    })
                    .take(MAX_INPUT_IMAGES - images.len())
                {
                    if self.lookup(scope, &source.reference).is_some() {
                        continue;
                    }
                    let Some(file) = messages
                        .attachment(http, scope, source.message, source.attachment)
                        .await
                    else {
                        // A deleted attachment is a normal omission. Only transport
                        // failures need a retry when the next mention arrives.
                        if matches!(messages.0.get(&source.message), Some(None)) {
                            eprintln!(
                                "Guild {} の過去の画像を省略しました（Discord 投稿の再取得に失敗）",
                                scope.guild
                            );
                        }
                        continue;
                    };
                    let Ok(url) = cdn_url(scope.channel, file) else {
                        eprintln!(
                            "Guild {} の過去の画像を省略しました（添付 URL の検証に失敗）",
                            scope.guild
                        );
                        continue;
                    };
                    match download(&fetch, url, file).await {
                        Ok((media, bytes)) => {
                            self.cache(scope, source.reference.clone(), media, bytes)
                        }
                        Err(_) => eprintln!(
                            "Guild {} の過去の画像を省略しました（CDN 取得または画像検証に失敗）",
                            scope.guild
                        ),
                    }
                }
            };
            if tokio::time::timeout(Duration::from_secs(12), restore)
                .await
                .is_err()
            {
                eprintln!(
                    "Guild {} の添付画像の更新が時間切れになりました",
                    scope.guild
                );
            }
        }
        // Forget confirmed removals, but keep an origin across timeouts and rate limits.
        previous.retain(|src| {
            messages
                .0
                .get(&src.message)
                .and_then(Option::as_ref)
                .is_none_or(|files| files.iter().any(|file| file.id.get() == src.attachment))
        });
        previous.extend(sources);
        turn.image_sources
            .set(previous)
            .map_err(|_| anyhow::anyhow!("画像の出典が既に登録されています"))?;
        Ok(
            json!({"metadata":turn.metadata,"images":images,"passive":turn.passive,"omitted":omitted}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn renewed_attachments_stay_scoped_across_restart_and_drop_deleted_sources() -> Result<()>
    {
        let scope = Scope {
            guild: 1,
            channel: 2,
            revision: "before".into(),
            private: None,
        };
        let file = |id, signature: &str| {
            json!({
                "id":format!("{id}"), "size":8, "filename":"a.PNG",
                "url":format!("https://cdn.discordapp.com/attachments/2/{id}/a.PNG?{signature}"),
                "proxy_url":""
            })
        };
        let fresh = json!({
            "id":"3","guild_id":"1","channel_id":"2","type":0,
            "author":{"id":"100","username":"a","discriminator":"0"},
            "content":"not part of the restored turn","timestamp":"2026-01-01T00:00:00.000000+00:00","tts":false,
            "mention_everyone":false,"mentions":[],"mention_roles":[],
            "attachments":[file(4,"ex=ffffffff&hm=new"),file(5,"ex=ffffffff&hm=new")],
            "embeds":[],"pinned":false
        });
        let count = Arc::new(AtomicUsize::new(0));
        let requests = count.clone();
        let api = Router::new()
            .route("/denied", get(|| async { StatusCode::FORBIDDEN }))
            .route(
                "/api/v10/channels/2/messages/3",
                get(move || async move {
                    requests.fetch_add(1, Ordering::Relaxed);
                    Json(fresh)
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let denied = format!("http://{}/denied", listener.local_addr()?);
        let http = Arc::new(
            twilight_http::Client::builder()
                .proxy(listener.local_addr()?.to_string(), true)
                .ratelimiter(None)
                .build(),
        );
        let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
        let denied = denied.as_str();
        let fetch = |url: Url| async move {
            if url.query() == Some("ex=ffffffff&hm=rejected") {
                return fetch_image(&reqwest::Client::new(), denied.parse()?).await;
            }
            assert_eq!(url.query(), Some("ex=ffffffff&hm=new"));
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbaImage::new(2, 2).write_to(&mut png, image::ImageFormat::Png)?;
            Ok(png.into_inner())
        };
        let incoming = Turn {
            http: Some(http.clone()),
            message_id: Some(99),
            reply_id: Some(3),
            reply_images: serde_json::from_value(json!([
                file(4, "ex=1&hm=old"),
                file(5, "ex=ffffffff&hm=rejected")
            ]))?,
            ..Turn::default()
        };
        let context = Images::default()
            .context(
                fetch,
                &scope,
                &incoming,
                &ImageOptions {
                    reply_images: true,
                    ..Default::default()
                },
                vec![],
            )
            .await?;
        assert_eq!(count.load(Ordering::Relaxed), 1);
        let saved = serde_json::to_string(incoming.image_sources.get().unwrap())?;
        assert!(!saved.contains("https") && !context.to_string().contains("hm="));
        let mut previous: Vec<ImageSource> = serde_json::from_str(&saved)?;
        previous.push(ImageSource {
            reference: "nelfie:gone".into(),
            message: 3,
            attachment: 6,
        });
        let images = Images::default();
        let renewed = Scope {
            revision: "after".into(),
            ..scope.clone()
        };
        let turn = Turn {
            http: Some(http),
            ..Turn::default()
        };
        let input = images
            .context(fetch, &renewed, &turn, &ImageOptions::default(), previous)
            .await?;
        assert_eq!(
            input,
            json!({"metadata":"","images":[],"passive":false,"omitted":[]})
        );
        assert_eq!(count.load(Ordering::Relaxed), 2);
        assert_eq!(turn.image_sources.get().unwrap().len(), 2);
        let mut request = json!({"input":[{"content":[
            {"type":"input_image","image_url":context["images"][1]},
            {"type":"input_image","image_url":"nelfie:gone"}
        ]},{"role":"user","content":"続けて"}]});
        images.resolve(Some(&renewed), &mut request)?;
        assert!(request.to_string().contains("data:image/png;base64,"));
        assert_eq!(request["input"][0]["content"][1]["type"], "input_text");
        assert_eq!(request["input"][1]["content"], "続けて");
        assert!(
            images
                .source(&scope, context["images"][0].as_str().unwrap())
                .is_err()
        );
        server.abort();
        Ok(())
    }
}
