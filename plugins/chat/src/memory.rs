use crate::provider::{models, summarize};
use nelfie_sdk::{CommandResponse as Reply, Context, SavedReply};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Default, Deserialize, Serialize)]
struct Images {
    user: Vec<String>,
    generated: Vec<String>,
}

#[derive(Default, Deserialize, Serialize)]
pub struct History {
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    pub turns: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    images: std::collections::BTreeMap<usize, Images>,
    #[serde(skip)]
    pub limit: usize,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Channel {
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub history: History,
}

pub fn load<T: DeserializeOwned + Default>(data: &Option<String>) -> Result<T, String> {
    match data {
        Some(raw) => serde_json::from_str(raw).map_err(|_| "会話データが不正です。".into()),
        None => Ok(T::default()),
    }
}

pub fn save(data: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(data).map_err(|e| e.to_string())
}

impl History {
    pub fn open(ctx: &Context, channel: &mut Channel, private: bool) -> Result<Self, String> {
        let mut history: Self = if private {
            load(&ctx.personal)?
        } else {
            std::mem::take(&mut channel.history)
        };
        let provider = ctx.provider_id("openai-provider/text@3")?;
        if history.provider != provider {
            history = Self {
                provider,
                ..Self::default()
            };
        }
        history.limit = ctx
            .setting("history_turns")?
            .parse()
            .map_err(|_| "履歴の上限が不正です")?;
        history.trim_turns();
        if history.limit == 0 {
            history.summary.clear();
        }
        Ok(history)
    }

    fn trim_turns(&mut self) {
        self.remove(self.turns.len().saturating_sub(self.limit));
    }

    pub fn remove(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        self.turns.drain(..count);
        self.images = self
            .images
            .split_off(&count)
            .into_iter()
            .map(|(i, pair)| (i - count, pair))
            .collect();
    }

    pub fn append(
        &mut self,
        message: String,
        text: String,
        user: Vec<String>,
        generated: Vec<String>,
    ) {
        if !user.is_empty() || !generated.is_empty() {
            self.images
                .insert(self.turns.len(), Images { user, generated });
        }
        self.turns.push((message, text));
    }

    pub fn auto_compact(&mut self, ctx: &Context, model: &str) -> Result<(), String> {
        let turns = self.turns.len();
        if turns < 2 || ctx.setting("auto_compact")? != "true" {
            return Ok(());
        }
        let pressure = save(self)?.len() >= 16 * 1024;
        if pressure || turns == self.limit {
            let keep = if pressure { 1 } else { turns / 2 };
            self.compact(ctx, model, turns - keep)?;
        }
        Ok(())
    }

    // Only send old exchanges and the previous summary, never the full history object.
    pub fn compact(&mut self, ctx: &Context, model: &str, count: usize) -> Result<(), String> {
        self.summary = summarize(ctx, model, &self.summary, &self.turns[..count])?;
        self.remove(count);
        Ok(())
    }

    pub fn input(&self, profile: &str, message: &str, images: &[String]) -> Vec<Value> {
        let mut input = Vec::new();
        for (label, text) in [
            ("以前の会話の要約", self.summary.as_str()),
            ("今回の発言者についての参考情報", profile),
            ("この会話の固定メモ（前提情報）", self.note.as_str()),
        ] {
            if !text.is_empty() {
                input.push(json!({"role":"user","content":format!("{label}\n{text}")}));
            }
        }
        for (index, (user, assistant)) in self.turns.iter().enumerate() {
            let media = self.images.get(&index);
            let mut question = json!({"role":"user","content":user});
            if let Some(pair) = media {
                question["images"] = json!(pair.user);
            }
            input.push(question);
            input.push(json!({"role":"assistant","content":assistant}));
            if let Some(pair) = media.filter(|m| !m.generated.is_empty()) {
                input.push(json!({"role":"user","content":"直前の回答で Bot が生成した添付画像（参考資料）","images":pair.generated}));
            }
        }
        input.push(json!({"role":"user","content":message,"images":images}));
        input
    }

    pub fn store(mut self, channel: Option<Channel>, reply: SavedReply) -> Result<Reply, String> {
        self.trim_turns();
        // Count escaped UTF-8 bytes once, then discard whole exchanges oldest first.
        let mut size = save(&self)?.len();
        let mut remove = 0;
        for turn in &self.turns {
            if size <= 24 * 1024 {
                break;
            }
            remove += 1;
            size -= save(turn)?.len() + usize::from(remove < self.turns.len());
        }
        self.remove(remove);
        if let Some(mut channel) = channel {
            channel.history = self;
            Ok(Reply::SaveChannel((save(&channel)?, reply)))
        } else {
            Ok(Reply::SavePersonal((save(&self)?, reply)))
        }
    }
}

impl Channel {
    pub fn reply(self, text: impl Into<String>) -> Result<Reply, String> {
        Ok(Reply::SaveChannel((
            save(&self)?,
            SavedReply::Text(text.into()),
        )))
    }

    pub fn selected(&self, ctx: &Context) -> Result<String, String> {
        let list = models(ctx)?;
        if let Some(id) = &self.model
            && list.contains(id)
        {
            return Ok(id.clone());
        }
        list.into_iter()
            .next()
            .ok_or_else(|| "利用できるモデルがありません。".into())
    }
}
