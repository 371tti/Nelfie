// Discord supplies all targets. A guest can retain an opaque image reference,
// never a signed CDN URL or the raw bytes of another conversation.
use super::{Actor, App, Invocation, policy, revision};
use crate::services::{UserError, body};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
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
    pub metadata: String,
    pub attachments: Vec<Attachment>,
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
    revision: String,
    channel: u64,
    private: Option<String>,
}

impl Scope {
    pub(super) fn new(guild: u64, call: &Invocation, actor: &Actor) -> Self {
        let private = call.command.uses.iter().any(|s| s == policy::PERSONAL);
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

const MAX_IMAGE: usize = 4 << 20;
const CACHE_BYTES: usize = 64 << 20;
const TTL: Duration = Duration::from_secs(30 * 60);

struct Image {
    id: String,
    scope: Scope,
    created: Instant,
    media: String,
    bytes: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Images(Mutex<VecDeque<Image>>);

fn valid_image(media: &str, bytes: &[u8]) -> bool {
    match media {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    }
}

impl Images {
    pub(super) fn insert(&self, scope: &Scope, media: &str, bytes: &[u8]) -> Option<String> {
        if bytes.len() > MAX_IMAGE || !valid_image(media, bytes) {
            return None;
        }
        let mut images = self.0.lock().unwrap();
        let mut size = bytes.len() + images.iter().map(|i| i.bytes.len()).sum::<usize>();
        while size > CACHE_BYTES
            || images.len() >= 512
            || images.front().is_some_and(|i| i.created.elapsed() >= TTL)
        {
            size -= images.pop_front().unwrap().bytes.len();
        }
        let id = format!("nelfie:{}", revision());
        images.push_back(Image {
            id: id.clone(),
            scope: scope.clone(),
            created: Instant::now(),
            media: media.to_owned(),
            bytes: bytes.to_owned(),
        });
        Some(id)
    }

    pub(super) async fn context(
        &self,
        client: &reqwest::Client,
        scope: &Scope,
        turn: &Turn,
    ) -> Result<Value> {
        let mut images = Vec::new();
        for file in &turn.attachments {
            let Some(media) = file
                .content_type
                .as_deref()
                .filter(|m| m.starts_with("image/"))
            else {
                continue;
            };
            ensure!(
                file.size <= MAX_IMAGE as u64
                    && images.len() < 4
                    && matches!(media, "image/png" | "image/jpeg" | "image/webp"),
                UserError(
                    "画像は PNG・JPEG・WebP を 1 枚 4 MiB 以内、合計 4 枚まで送れます。".into()
                )
            );
            let url = reqwest::Url::parse(&file.url)?;
            ensure!(
                url.origin().ascii_serialization() == "https://cdn.discordapp.com"
                    && ["attachments", "ephemeral-attachments"]
                        .iter()
                        .any(|path| url
                            .path()
                            .starts_with(&format!("/{path}/{}/{}/", scope.channel, file.id))),
                UserError("Discord の添付画像を確認できません。".into())
            );
            let failure =
                || UserError("添付画像を読み込めませんでした。画像を再送してください。".into());
            let response = client
                .get(url)
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|_| failure())?;
            let bytes = body(response, MAX_IMAGE).await.map_err(|_| failure())?;
            images.push(self.insert(scope, media, &bytes).ok_or_else(failure)?);
        }
        Ok(json!({"metadata":turn.metadata,"images":images}))
    }

    // Resolve only typed image parts, newest first. Old images may have expired
    // or been evicted. Their captions and editable source remain usable.
    pub(super) fn resolve(&self, scope: Option<&Scope>, request: &mut Value) -> Result<()> {
        let mut budget = 24 << 20;
        let mut remaining = 12;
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
                    .filter(|id| id.starts_with("nelfie:"))
                    .ok_or_else(|| UserError("画像参照が不正です。".into()))?;
                let images = self.0.lock().unwrap();
                let image = images
                    .iter()
                    .find(|i| i.id == id && Some(&i.scope) == scope && i.created.elapsed() < TTL);
                *part = if let Some(image) =
                    image.filter(|i| i.bytes.len() <= budget && remaining > 0)
                {
                    budget -= image.bytes.len();
                    remaining -= 1;
                    json!({"type":"input_image","image_url":format!("data:{};base64,{}",image.media, STANDARD.encode(&image.bytes)),"detail":"auto"})
                } else {
                    json!({"type":"input_text","text":"[画像の参照期限または入力上限を超えたため省略]"})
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
        images.resolve(Some(&scope), &mut own).unwrap();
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
            let mut copy = request.clone();
            images.resolve(Some(&other), &mut copy).unwrap();
            assert!(!copy.to_string().contains("base64"));
        }
        let mut malicious = request.clone();
        malicious["input"][0]["content"][1]["image_url"] = json!("https://example.com/");
        assert!(images.resolve(Some(&scope), &mut malicious).is_err());
        images.0.lock().unwrap()[0].created -= TTL;
        let mut expired = request;
        images.resolve(Some(&scope), &mut expired).unwrap();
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
        let client = reqwest::Client::new();
        for url in [
            "http://127.0.0.1/attachments/2/5/x.png",
            "https://cdn.discordapp.com.evil.example/attachments/2/5/x.png",
            "https://cdn.discordapp.com/attachments/8/5/x.png",
        ] {
            let turn=Turn{attachments:serde_json::from_value(json!([{
                "id":"5","filename":"x.png","content_type":"image/png","size":45,"url":url,"proxy_url":""
            }])).unwrap(),..Default::default()};
            let error = images.context(&client, &scope, &turn).await.unwrap_err();
            assert!(error.to_string().contains("確認できません"));
        }
    }
}
