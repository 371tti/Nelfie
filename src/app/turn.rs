// History keeps handles. Short-lived URLs are issued only to a granted command
// and passed through its current call tree, never persisted by the host.
use super::{Actor, App, Invocation, policy, revision};
use crate::services::UserError;
mod discord;
mod links;
mod vision;
use anyhow::{Result, ensure};
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::STANDARD};
pub(super) use discord::{ImageOptions, cdn_url, fetch};
pub(crate) use discord::{ImageSource, image_media};
pub(crate) use links::extract as extract_image_links;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, mpsc};
use twilight_model::channel::Attachment;

#[derive(Default)]
pub(crate) struct Turn {
    pub text: String,
    pub requires_context: bool,
    pub passive: bool,
    pub metadata: String,
    pub attachments: Vec<Attachment>,
    pub links: Vec<String>,
    pub reply_links: Vec<String>,
    pub reply_images: Vec<Attachment>,
    pub message_id: Option<u64>,
    pub reply_id: Option<u64>,
    pub http: Option<Arc<twilight_http::Client>>,
    pub image_sources: std::sync::OnceLock<Vec<ImageSource>>,
    pub progress: Option<mpsc::Sender<String>>,
    pub display: crate::runtime::DisplayHint,
}

impl From<&str> for Turn {
    fn from(text: &str) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Eq, PartialEq, PartialOrd, Ord)]
pub(super) struct Scope {
    guild: u64,
    pub(super) revision: String,
    pub(super) channel: u64,
    pub(super) private: Option<String>,
}

impl Scope {
    pub(super) fn new(guild: u64, call: &Invocation, actor: &Actor) -> Self {
        let private = call.command.private_reply();
        Self {
            guild,
            revision: call.revision.clone(),
            channel: call.channel.unwrap_or_default(),
            private: private.then(|| match actor {
                Actor::Discord(id) => id.to_string(),
                Actor::Web(id) => format!("web/{id}"),
            }),
        }
    }
}

#[derive(Default)]
pub(super) struct Conversations(Mutex<BTreeMap<Scope, Weak<AsyncMutex<()>>>>);

impl Conversations {
    // Queue before taking execution permits or reading the saved history.
    pub(super) async fn enter(
        &self,
        app: &App,
        guild: u64,
        call: &Invocation,
        actor: &Actor,
    ) -> Result<(OwnedMutexGuard<()>, Option<OwnedMutexGuard<()>>)> {
        let scope = Scope::new(guild, call, actor);
        let chat = call.command.uses.iter().any(|id| id == policy::CONTEXT);
        let conversation = self.lock(scope.clone(), chat).await?;
        // Enabled memory shares one settings record across the user's channels.
        // Lock it after the conversation, never in reverse order.
        let profile = if let Actor::Discord(user) = actor
            && call.command.uses.iter().any(|s| s == policy::SETTINGS)
            && app
                .guild(guild)?
                .plugins
                .get(&call.package.manifest.id)
                .is_some_and(|p| p.saved.preferences.contains_key(user))
        {
            let key = Scope {
                channel: 0,
                private: Some(format!("profile/{user}")),
                ..scope
            };
            Some(self.lock(key, chat).await?)
        } else {
            None
        };
        Ok((conversation, profile))
    }

    async fn lock(&self, key: Scope, chat: bool) -> Result<OwnedMutexGuard<()>> {
        let lock = {
            let mut locks = self.0.lock().unwrap();
            locks.retain(|_, lock| lock.strong_count() > 0);
            let entry = locks.entry(key).or_default();
            ensure!(
                entry.strong_count() < if chat { 8 } else { 32 },
                UserError(
                    "処理の順番待ちが上限に達しました。少し待ってから再試行してください。".into()
                )
            );
            entry.upgrade().unwrap_or_else(|| {
                let lock = Arc::new(AsyncMutex::new(()));
                *entry = Arc::downgrade(&lock);
                lock
            })
        };
        tokio::time::timeout(
            Duration::from_secs(if chat { 300 } else { 2 }),
            lock.lock_owned(),
        )
        .await
        .map_err(|_| UserError("処理の順番待ちがタイムアウトしました。".into()).into())
    }
}

pub(super) const MAX_INPUT_IMAGES: usize = 12;
const MAX_INPUT_BYTES: usize = 24 << 20;
const MAX_IMAGE: usize = 4 << 20;
const CACHE_BYTES: usize = 64 << 20;
const TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy)]
enum Origin {
    Generated,
    Discord,
}

struct Image {
    origin: Origin,
    id: String,
    scope: Scope,
    created: Instant,
    media: String,
    bytes: Bytes,
}

#[derive(Default)]
pub(super) struct Images {
    bytes: Mutex<VecDeque<Image>>,
    links: Mutex<VecDeque<discord::Remote>>,
}

fn valid_image(media: &str, bytes: &[u8]) -> bool {
    match media {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    }
}

impl Images {
    pub(super) fn source(&self, scope: &Scope, id: &str) -> Result<Vec<u8>> {
        self.file(scope, id).map(|(_, bytes)| bytes)
    }

    // Take a shared handle under the cache lock. Copying bytes and Base64
    // encoding must not block concurrent conversations in other guilds.
    fn lookup(&self, scope: &Scope, id: &str) -> Option<(Origin, String, Bytes)> {
        self.bytes
            .lock()
            .unwrap()
            .iter()
            .find(|i| i.id == id && i.scope == *scope && i.created.elapsed() < TTL)
            .map(|i| (i.origin, i.media.clone(), i.bytes.clone()))
    }

    pub(super) fn file(&self, scope: &Scope, id: &str) -> Result<(String, Vec<u8>)> {
        self.lookup(scope, id)
            .map(|(_, media, bytes)| (media, bytes.to_vec()))
            .ok_or_else(|| {
                UserError(
                    "この会話から画像を参照できません。期限切れの場合は画像を再送してください。"
                        .into(),
                )
                .into()
            })
    }

    pub(super) fn insert(&self, scope: &Scope, media: &str, bytes: &[u8]) -> Option<String> {
        if bytes.len() > MAX_IMAGE || !valid_image(media, bytes) {
            return None;
        }
        let id = format!("nelfie:{}", revision());
        self.cache(scope, id.clone(), Origin::Generated, media, bytes.to_vec());
        Some(id)
    }

    fn cache(&self, scope: &Scope, id: String, origin: Origin, media: &str, bytes: Vec<u8>) {
        let mut images = self.bytes.lock().unwrap();
        images.retain(|i| i.id != id || i.scope != *scope);
        let mut size = bytes.len() + images.iter().map(|i| i.bytes.len()).sum::<usize>();
        while size > CACHE_BYTES
            || images.len() >= 512
            || images.front().is_some_and(|i| i.created.elapsed() >= TTL)
        {
            size -= images.pop_front().unwrap().bytes.len();
        }
        images.push_back(Image {
            origin,
            id,
            scope: scope.clone(),
            created: Instant::now(),
            media: media.to_owned(),
            bytes: bytes.into(),
        });
    }

    // Only return handles the caller supplied or received for this turn.
    // Reserve space for the question before considering the newest history.
    pub(super) fn available<'a>(
        &self,
        scope: &Scope,
        ids: impl Iterator<Item = &'a str>,
    ) -> (Vec<&'a str>, BTreeMap<String, String>) {
        let mut budget = MAX_INPUT_BYTES;
        let mut available = Vec::new();
        let mut urls = BTreeMap::new();
        for id in ids {
            if available.contains(&id) {
                continue;
            }
            if let Some(link) = self.link(scope, id) {
                urls.insert(id.to_owned(), link.url);
            } else if let Some((Origin::Generated, _, bytes)) = self.lookup(scope, id)
                && bytes.len() <= budget
            {
                budget -= bytes.len();
            } else {
                continue;
            }
            available.push(id);
            if available.len() == MAX_INPUT_IMAGES {
                break;
            }
        }
        (available, urls)
    }

    // Resolve only typed image parts, newest first. Old images may have expired
    // or been evicted. Their captions and editable source remain usable.
    pub(super) fn resolve(
        &self,
        scope: Option<&Scope>,
        urls: &BTreeMap<String, String>,
        request: &mut Value,
    ) -> Result<()> {
        let mut budget = MAX_INPUT_BYTES;
        let mut remaining = MAX_INPUT_IMAGES;
        let Some(input) = request.get_mut("input").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        for item in input.iter_mut().rev() {
            let field = if item["type"] == "function_call_output" {
                "output"
            } else {
                "content"
            };
            let Some(parts) = item.get_mut(field).and_then(Value::as_array_mut) else {
                continue;
            };
            for part in parts
                .iter_mut()
                .rev()
                .filter(|p| p["type"] == "input_image")
            {
                let id = part["image_url"]
                    .as_str()
                    .ok_or_else(|| UserError("画像参照が不正です。".into()))?;
                // An HTTPS string is not a capability on its own. Only the
                // exact URL issued for this invocation can pass the boundary.
                let url = if id.starts_with("nelfie:") {
                    urls.get(id)
                } else {
                    let issued = urls.values().find(|s| s.as_str() == id);
                    ensure!(
                        issued.is_some(),
                        UserError("この会話で発行されていない画像 URL です。".into())
                    );
                    issued
                };
                *part = if let Some(url) = url
                    && remaining > 0
                {
                    remaining -= 1;
                    json!({"type":"input_image","image_url":url,"detail":"auto"})
                } else if remaining > 0
                    && let Some((Origin::Generated, media, bytes)) =
                        scope.and_then(|s| self.lookup(s, id))
                    && bytes.len() <= budget
                {
                    budget -= bytes.len();
                    remaining -= 1;
                    let mut url = format!("data:{media};base64,");
                    STANDARD.encode_string(bytes, &mut url);
                    let mut image = json!({"type":"input_image","detail":"auto"});
                    image["image_url"] = Value::String(url);
                    image
                } else {
                    json!({"type":"input_text","text":"[画像を取得できないか入力上限を超えたため省略]"})
                };
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_cache_cannot_replace_an_expired_discord_link_in_inference() {
        let images = Images::default();
        let scope = Scope {
            guild: 1,
            revision: "a".into(),
            channel: 2,
            private: None,
        };
        let id = "nelfie:attachment";
        images.cache(
            &scope,
            id.into(),
            Origin::Discord,
            "image/png",
            b"file".to_vec(),
        );
        assert!(images.available(&scope, std::iter::once(id)).0.is_empty());
        let mut request = json!({"input":[{"content":[{"type":"input_image","image_url":id}]}]});
        images
            .resolve(Some(&scope), &BTreeMap::new(), &mut request)
            .unwrap();
        assert_eq!(request["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(images.source(&scope, id).unwrap(), b"file");
    }

    #[test]
    fn only_the_originating_conversation_can_resolve_an_image() {
        let images = Images::default();
        let scope = Scope {
            guild: 1,
            revision: "a".into(),
            channel: 2,
            private: Some("3".into()),
        };
        let image = images
            .insert(&scope, "image/png", b"\x89PNG\r\n\x1a\n")
            .unwrap();
        let request = json!({"input":[{"role":"user","content":[
            {"type":"input_text","text":image},
            {"type":"input_image","image_url":image}
        ]}]});
        let mut own = request.clone();
        images
            .resolve(Some(&scope), &BTreeMap::new(), &mut own)
            .unwrap();
        assert!(
            own["input"][0]["content"][1]["image_url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(own["input"][0]["content"][0]["text"], image);
        for other in [
            Scope {
                guild: 9,
                ..scope.clone()
            },
            Scope {
                private: None,
                ..scope.clone()
            },
            Scope {
                private: Some("4".into()),
                ..scope.clone()
            },
            Scope {
                channel: 5,
                ..scope.clone()
            },
            Scope {
                revision: "b".into(),
                ..scope.clone()
            },
        ] {
            assert!(images.source(&other, &image).is_err());
            let mut copy = request.clone();
            images
                .resolve(Some(&other), &BTreeMap::new(), &mut copy)
                .unwrap();
            assert!(!copy.to_string().contains("base64"));
        }
        let mut malicious = request.clone();
        malicious["input"][0]["content"][1]["image_url"] = json!("https://example.com/");
        assert!(
            images
                .resolve(Some(&scope), &BTreeMap::new(), &mut malicious)
                .is_err()
        );
        images.bytes.lock().unwrap()[0].created -= TTL;
        assert!(images.source(&scope, &image).is_err());
        let mut expired = request;
        images
            .resolve(Some(&scope), &BTreeMap::new(), &mut expired)
            .unwrap();
        assert!(!expired.to_string().contains("base64"));
    }

    #[tokio::test]
    async fn discord_attachments_cannot_redirect_the_host_to_a_different_origin_or_channel() {
        let scope = Scope {
            guild: 1,
            revision: "a".into(),
            channel: 2,
            private: None,
        };
        let images = Images::default();
        for url in [
            "http://127.0.0.1/attachments/2/5/x.png",
            "https://cdn.discordapp.com.evil.example/attachments/2/5/x.png",
            "https://cdn.discordapp.com/attachments/8/5/x.png",
        ] {
            let turn=Turn{attachments:serde_json::from_value(json!([{
                "id":"5","filename":"x.png","content_type":"image/png","size":45,"url":url,"proxy_url":""
            }])).unwrap(),..Default::default()};
            let error = images
                .context(&scope, &turn, &ImageOptions::default(), vec![])
                .await
                .unwrap_err();
            assert!(error.to_string().contains("確認できません"));
        }
    }
}
