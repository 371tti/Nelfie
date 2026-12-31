use crate::provider::{models, summarize};
use nelfie_sdk::{CommandResponse as Reply, Context, SavedReply};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const COMPACT_BYTES: usize = 320 << 10;
const HISTORY_BYTES: usize = 448 << 10;
const MAX_BLOCKS: usize = 8;

#[derive(Default, Deserialize, Serialize)]
struct TurnInfo {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    user: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    generated: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minute: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
}

pub struct Question {
    pub location: String,
    text: String,
    info: TurnInfo,
}

impl Question {
    pub fn new(message: &str, metadata: &str, images: Vec<String>) -> Result<Self, String> {
        let mut info = TurnInfo {
            user: images,
            ..Default::default()
        };
        if metadata.is_empty() {
            return Ok(Self {
                location: String::new(),
                text: message.to_owned(),
                info,
            });
        }
        let data: Value =
            serde_json::from_str(metadata).map_err(|_| "Discord の発言情報が不正です。")?;
        info.minute = data["minute"].as_u64();
        info.message_id = data["message_id"].as_str().map(str::to_owned);
        let mut text = format!("ユーザー {}\n", data["author"]);
        if let Some(id) = &info.message_id {
            text.push_str(&format!("メッセージID {id}\n"));
        } else if let Some(id) = data["interaction_id"].as_str() {
            text.push_str(&format!("操作ID {id}\n"));
        }
        if data["mentions"].as_array().is_some_and(|v| !v.is_empty()) {
            text.push_str(&format!("メンション {}\n", data["mentions"]));
        }
        if !data["reply_to"].is_null() {
            text.push_str(&format!("返信元 {}\n", data["reply_to"]));
        }
        text.push_str(message);
        let location = match (data["guild_id"].as_str(), data["channel"].as_str()) {
            (Some(guild), Some(channel)) => format!(
                "\n投稿先 {channel}。メッセージリンク https://discord.com/channels/{guild}/{}/メッセージID",
                channel.trim_start_matches("<#").trim_end_matches('>')
            ),
            _ => String::new(),
        };
        Ok(Self {
            location,
            text,
            info,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct Note {
    pub kind: String,
    pub text: String,
    pub message_ids: Vec<String>,
}

type Summary = VecDeque<Vec<Note>>;

// Preserve summaries already stored by installed versions, without assigning
// any message IDs to prose that predates source tracking.
fn read_summary<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Summary, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Blocks(Summary),
        Prose(String),
    }
    Ok(match Saved::deserialize(d)? {
        Saved::Blocks(blocks) => blocks,
        Saved::Prose(text) => VecDeque::from([vec![Note {
            kind: "topic".into(),
            text,
            message_ids: vec![],
        }]]),
    })
}

#[derive(Default, Deserialize, Serialize)]
pub struct History {
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(
        default,
        deserialize_with = "read_summary",
        skip_serializing_if = "VecDeque::is_empty"
    )]
    pub summary: Summary,
    pub turns: Vec<(String, String)>,
    #[serde(default, alias = "images", skip_serializing_if = "BTreeMap::is_empty")]
    info: BTreeMap<usize, TurnInfo>,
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
        let provider = ctx.provider_id("openai-provider/text@4")?;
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
        self.info = self
            .info
            .split_off(&count)
            .into_iter()
            .map(|(i, data)| (i - count, data))
            .collect();
    }

    pub fn append(&mut self, mut question: Question, text: String, generated: Vec<String>) {
        question.info.generated = generated;
        self.info.insert(self.turns.len(), question.info);
        self.turns.push((question.text, text));
    }

    pub fn auto_compact(&mut self, ctx: &Context, model: &str) -> Result<(), String> {
        let turns = self.turns.len();
        if turns >= 2
            && ctx.setting("auto_compact")? == "true"
            && (turns == self.limit || save(self)?.len() >= COMPACT_BYTES)
        {
            self.compact(ctx, model, turns.div_ceil(2))?;
        }
        Ok(())
    }

    pub fn compact(&mut self, ctx: &Context, model: &str, count: usize) -> Result<(), String> {
        // Summarize each prefix just once. Do not let a later model rewrite
        // already archived facts or their references.
        let block = summarize(ctx, model, &self.turns[..count], |index| {
            self.info.get(&index)?.message_id.clone()
        })?;
        self.summary.push_back(block);
        if self.summary.len() > MAX_BLOCKS {
            self.summary.pop_front();
        }
        self.remove(count);
        Ok(())
    }

    pub fn summary_text(&self) -> String {
        self.summary
            .iter()
            .rev()
            .flatten()
            .map(|item| {
                let kind = match item.kind.as_str() {
                    "decision" => "決定",
                    "constraint" => "制約",
                    "correction" => "訂正",
                    "open" => "未解決",
                    _ => "話題",
                };
                let mut line = format!("【{kind}】{}", item.text);
                if !item.message_ids.is_empty() {
                    line.push_str(&format!(" 〔{}〕", item.message_ids.join(", ")));
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    // Ask the host about the newest references, including generated previews.
    // The original handles stay in storage in case a failed fetch can be retried.
    pub fn recent_images(&self) -> Vec<&str> {
        let mut seen = BTreeSet::new();
        self.info
            .values()
            .rev()
            .flat_map(|turn| turn.generated.iter().rev().chain(turn.user.iter().rev()))
            .filter(|id| seen.insert(*id))
            .take(12)
            .map(String::as_str)
            .collect()
    }

    pub fn input(
        &self,
        guild_note: &str,
        profile: &str,
        question: &Question,
        available: &[String],
    ) -> Vec<Value> {
        // A reply may point to an attachment already recorded as a normal post.
        // Show it once, under the latest request, rather than consuming two slots.
        let mut remaining: BTreeSet<_> = available
            .iter()
            .filter(|id| !question.info.user.contains(id))
            .collect();
        let mut selected = BTreeMap::new();
        for (&index, info) in self.info.iter().rev() {
            if remaining.is_empty() {
                break;
            }
            let mut select = |ids: &[String]| {
                ids.iter()
                    .filter(|id| remaining.remove(*id))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let generated = select(&info.generated);
            let user = select(&info.user);
            if !generated.is_empty() || !user.is_empty() {
                selected.insert(index, (user, generated));
            }
        }
        let mut input = Vec::new();
        if !self.summary.is_empty() {
            input.push(json!({"role":"user","content":format!("以前の会話の要約（古い順、message_ids は参照元）\n{}",json!(self.summary))}));
        }
        for (label, text) in [
            ("このサーバー共通の固定メモ", guild_note),
            ("この会話の固定メモ（前提情報）", self.note.as_str()),
        ] {
            if !text.is_empty() {
                input.push(json!({"role":"user","content":format!("{label}\n{text}")}));
            }
        }
        let mut previous = None;
        for (index, (user, assistant)) in self.turns.iter().enumerate() {
            let info = self.info.get(&index);
            let (images, generated) = selected.remove(&index).unwrap_or_default();
            push_user(&mut input, &mut previous, user, info, &images);
            if !assistant.is_empty() {
                input.push(json!({"role":"assistant","content":assistant}));
            }
            if !generated.is_empty() {
                input.push(json!({"role":"user","content":"直前の回答で Bot が生成した添付画像（参考資料）","images":generated}));
            }
        }
        // Only the current turn uses the selected notes. Keep the shared prefix
        // unchanged when speakers or topics change in a long conversation.
        if !profile.is_empty() {
            input.push(json!({"role":"user","content":format!("今回の発言者についての参考情報\n{profile}")}));
        }
        push_user(
            &mut input,
            &mut previous,
            &question.text,
            Some(&question.info),
            &question.info.user,
        );
        input
    }

    fn trim(&mut self) -> Result<(), String> {
        self.trim_turns();
        // Keep enough space for the channel prompt and model in a 512 KiB record.
        let mut size = save(&self)?.len();
        let mut remove = 0;
        for (index, turn) in self.turns.iter().enumerate() {
            if size <= HISTORY_BYTES {
                break;
            }
            size -= save(turn)?.len();
            if let Some(info) = self.info.get(&index) {
                size -= save(info)?.len();
            }
            remove += 1;
        }
        self.remove(remove);
        Ok(())
    }

    pub fn record(
        mut self,
        ctx: &Context,
        mut channel: Channel,
        question: Question,
    ) -> Result<Reply, String> {
        if self.limit == 0 {
            return Ok(Reply::Ignore);
        }
        self.append(question, String::new(), vec![]);
        self.trim()?;
        channel.history = self;
        ctx.record_channel(&save(&channel)?)
    }

    pub fn store(mut self, channel: Option<Channel>, reply: SavedReply) -> Result<Reply, String> {
        self.trim()?;
        if let Some(mut channel) = channel {
            channel.history = self;
            Ok(Reply::SaveChannel((save(&channel)?, reply)))
        } else {
            Ok(Reply::SavePersonal((save(&self)?, reply)))
        }
    }
}

fn push_user(
    input: &mut Vec<Value>,
    previous: &mut Option<u64>,
    text: &str,
    info: Option<&TurnInfo>,
    images: &[String],
) {
    if let Some(minute) = info.and_then(|m| m.minute)
        && previous.replace(minute) != Some(minute)
    {
        let jst = (minute + 9 * 60) % 1440;
        input.push(json!({"role":"user","content":format!("{:02}:{:02}", jst/60, jst%60)}));
    }
    let mut message = json!({"role":"user","content":text});
    if !images.is_empty() {
        message["images"] = json!(images);
    }
    if info.is_some_and(|turn| turn.user.len() > images.len()) {
        message["content"] = json!(format!("{text}\n[過去の添付画像を一部またはすべて省略]"));
    }
    input.push(message);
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
