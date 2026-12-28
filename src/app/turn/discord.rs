// Only IDs from an incoming Discord event can become renewable sources.
// Signed URLs and the bot's REST client never cross the guest boundary.
use super::{Images, MAX_IMAGE, MAX_INPUT_IMAGES, Scope, TTL, Turn, valid_image};
use crate::services::{UserError, body};
use anyhow::{Result, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime},
};
use twilight_model::{channel::Attachment, id::Id};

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

fn expiring(url: &Url) -> bool {
    let now = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs();
    url.query_pairs().any(|(key, value)| {
        key == "ex" && !u64::from_str_radix(&value, 16).is_ok_and(|expires| expires > now + 600)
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
    let response = client
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| unavailable())?;
    body(response, MAX_IMAGE)
        .await
        .map_err(|_| unavailable().into())
}

async fn download<F: Future<Output = Result<Vec<u8>>> + Send>(
    fetch: &(impl Fn(Url) -> F + Sync),
    url: Url,
    file: &Attachment,
) -> Result<(&'static str, Vec<u8>)> {
    let media = image_media(file).ok_or_else(unavailable)?;
    ensure!(file.size <= MAX_IMAGE as u64, unavailable());
    let bytes = fetch(url).await?;
    ensure!(valid_image(media, &bytes), unavailable());
    Ok((media, bytes))
}

impl Images {
    pub(in crate::app) async fn context<F: Future<Output = Result<Vec<u8>>> + Send>(
        &self,
        fetch: impl Fn(Url) -> F + Sync,
        scope: &Scope,
        turn: &Turn,
        include_reply: bool,
        mut previous: Vec<ImageSource>,
    ) -> Result<Value> {
        let mut images = Vec::new();
        let mut sources = Vec::new();
        let mut messages = Messages::default();
        let (files, message) =
            if include_reply && !turn.attachments.iter().any(|a| image_media(a).is_some()) {
                (&turn.reply_images, turn.reply_id)
            } else {
                (&turn.attachments, turn.message_id)
            };
        for file in files {
            // Other formats (e.g. SVG) belong to discord.files, not the vision input.
            if image_media(file).is_none() {
                continue;
            }
            if file.size > MAX_IMAGE as u64 || images.len() >= 4 {
                if turn.passive {
                    continue;
                }
                return Err(UserError(
                    "画像は PNG・JPEG・WebP を 1 枚 4 MiB 以内、合計 4 枚まで送れます。".into(),
                )
                .into());
            }
            let url = cdn_url(scope.channel, file)?;
            let origin = message.filter(|_| {
                scope.private.is_none()
                    && !file.ephemeral
                    && url.path().starts_with("/attachments/")
            });
            let reference = format!("nelfie:{}", super::revision());
            if !turn.passive {
                let (media, bytes) = if let (Some(http), Some(message)) = (&turn.http, origin)
                    && expiring(&url)
                {
                    let fresh = messages
                        .attachment(http, scope, message, file.id.get())
                        .await
                        .ok_or_else(unavailable)?;
                    download(&fetch, cdn_url(scope.channel, fresh)?, fresh).await?
                } else {
                    download(&fetch, url, file).await?
                };
                self.cache(scope, reference.clone(), media, bytes);
            } else if origin.is_none() {
                continue;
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
        // Never delay the whole answer for an old attachment. Unavailable
        // references resolve to the same explicit omission as evicted previews.
        if !turn.passive
            && let Some(http) = &turn.http
        {
            let restore = async {
                for source in previous.iter().rev().take(MAX_INPUT_IMAGES - images.len()) {
                    if self.0.lock().unwrap().iter().any(|i| {
                        i.id == source.reference && i.scope == *scope && i.created.elapsed() < TTL
                    }) {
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
        Ok(json!({"metadata":turn.metadata,"images":images,"passive":turn.passive}))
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
        let api = Router::new().route(
            "/api/v10/channels/2/messages/3",
            get(move || async move {
                requests.fetch_add(1, Ordering::Relaxed);
                Json(fresh)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let http = Arc::new(
            twilight_http::Client::builder()
                .proxy(listener.local_addr()?.to_string(), true)
                .ratelimiter(None)
                .build(),
        );
        let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
        let fetch = |url: Url| async move {
            assert_eq!(url.query(), Some("ex=ffffffff&hm=new"));
            Ok(b"\x89PNG\r\n\x1a\n".to_vec())
        };
        let incoming = Turn {
            http: Some(http.clone()),
            message_id: Some(99),
            reply_id: Some(3),
            reply_images: serde_json::from_value(json!([
                file(4, "ex=1&hm=old"),
                file(5, "ex=1&hm=old")
            ]))?,
            ..Turn::default()
        };
        let context = Images::default()
            .context(fetch, &scope, &incoming, true, vec![])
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
            .context(fetch, &renewed, &turn, true, previous)
            .await?;
        assert_eq!(input, json!({"metadata":"","images":[],"passive":false}));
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
