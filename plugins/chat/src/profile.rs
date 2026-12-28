use crate::memory::{load, save};
use nelfie_sdk::{Api, ApiKind, Context};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

// No slash: this name can never be a plugin API operation.
pub const REMEMBER: &str = "remember_user";
const FIELDS: [(&str, &str); 5] = [
    ("facts", "本人のこと・取り組み"),
    ("traits", "性格・会話での傾向"),
    ("likes", "好きなもの・苦手なもの"),
    ("speech", "本人の喋り方"),
    ("response", "希望する返し方"),
];
const MAX_CHARS: usize = 72;
const INPUT_NOTES: usize = 4;

#[derive(Serialize, Deserialize)]
struct Note {
    field: String,
    value: String,
}

impl Note {
    fn limit(&self) -> usize {
        match self.field.as_str() {
            "speech" | "response" => 1,
            _ => 3,
        }
    }
}

// Newest first. The previous format stored a single string per field.
#[derive(Default, Serialize)]
#[serde(transparent)]
pub struct Notes(Vec<Note>);

impl<'de> Deserialize<'de> for Notes {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Saved {
            List(Vec<Note>),
            Fields(BTreeMap<String, String>),
        }
        let notes = match Saved::deserialize(d)? {
            Saved::List(notes) => notes,
            Saved::Fields(map) => map
                .into_iter()
                .map(|(field, value)| Note { field, value })
                .collect(),
        };
        let mut counts = BTreeMap::new();
        for note in &notes {
            let count = counts.entry(&note.field).or_insert(0);
            *count += 1;
            if !valid_value(note) || *count > note.limit() {
                return Err(serde::de::Error::custom("記憶の内容が不正です"));
            }
        }
        Ok(Self(notes))
    }
}

fn valid_value(note: &Note) -> bool {
    FIELDS.iter().any(|(key, _)| *key == note.field)
        && !note.value.is_empty()
        && note.value.trim() == note.value
        && note.value.chars().count() <= MAX_CHARS
        && !note.value.chars().any(char::is_control)
}

impl Notes {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn forget(&mut self, key: &str) {
        self.0.retain(|note| key != "all" && note.field != key);
    }

    // Prefer explicitly requested response style, then topical overlap. Stable
    // sorting breaks equal scores by recency, with no embedding or extra request.
    fn select(&self, message: &str) -> Vec<usize> {
        let mut ids: Vec<_> = (0..self.0.len()).collect();
        if ids.len() > INPUT_NOTES {
            let terms = bigrams(message);
            ids.sort_by_cached_key(|&id| {
                let note = &self.0[id];
                let hits = bigrams(&note.value).intersection(&terms).count();
                std::cmp::Reverse((note.limit() == 1, hits))
            });
            ids.truncate(INPUT_NOTES);
        }
        ids
    }
}

fn bigrams(text: &str) -> BTreeSet<(char, char)> {
    text.chars()
        .zip(text.chars().skip(1))
        .filter(|(a, b)| a.is_alphanumeric() && b.is_alphanumeric())
        .map(|(a, b)| (a.to_ascii_lowercase(), b.to_ascii_lowercase()))
        .collect()
}

#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct Profile {
    provider: String,
    pub text: String,
    private: Option<Notes>,
    mentions: Option<Notes>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            provider: String::new(),
            text: String::new(),
            private: Some(Notes::default()),
            mentions: Some(Notes::default()),
        }
    }
}

impl Profile {
    pub fn read(ctx: &Context, provider: &str) -> Result<Self, String> {
        let mut saved: Self = load(&ctx.preference)?;
        if saved.provider != provider {
            // Keep opt-outs across a provider change, never transfer its content.
            saved.provider = provider.into();
            saved.text.clear();
            for notes in [&mut saved.private, &mut saved.mentions]
                .into_iter()
                .flatten()
            {
                notes.0.clear();
            }
        }
        Ok(saved)
    }

    pub fn encode(&self) -> Result<String, String> {
        // Null means explicitly disabled and must survive even with no notes.
        if self.text.is_empty()
            && [&self.private, &self.mentions]
                .iter()
                .all(|s| s.as_ref().is_some_and(Notes::is_empty))
        {
            return Ok(String::new());
        }
        save(self)
    }

    pub fn notes_mut(&mut self, shared: bool) -> &mut Option<Notes> {
        if shared {
            &mut self.mentions
        } else {
            &mut self.private
        }
    }

    fn notes(&self, shared: bool) -> Option<&Notes> {
        if shared {
            self.mentions.as_ref()
        } else {
            self.private.as_ref()
        }
    }

    pub fn describe(&self, shared: bool) -> String {
        let mut lines = Vec::new();
        if let Some(notes) = self.notes(shared) {
            for (key, label) in FIELDS {
                let values: Vec<_> = notes
                    .0
                    .iter()
                    .filter(|n| n.field == key)
                    .map(|n| n.value.as_str())
                    .collect();
                if !values.is_empty() {
                    lines.push(format!("{label}　{}", values.join(" ／ ")));
                }
            }
        }
        lines.join("\n")
    }

    pub fn prepare(self, shared: bool, message: &str, auto: bool) -> (String, Option<Learner<'_>>) {
        let mut lines = Vec::new();
        let mut visible = Vec::new();
        if let Some(notes) = self.notes(shared) {
            visible = notes.select(message);
            for (number, &index) in visible.iter().enumerate() {
                let note = &notes.0[index];
                lines.push(format!("#{} {} {}", number + 1, note.field, note.value));
            }
        }
        if !shared && !self.text.is_empty() {
            lines.push(format!("本人が明示した希望（優先）　{}", self.text));
        }
        let learn = auto && self.notes(shared).is_some() && candidate(message);
        (
            lines.join("\n"),
            learn.then_some(Learner {
                profile: self,
                shared,
                message,
                visible,
            }),
        )
    }
}

// Do not send a tool schema just to process an acknowledgement or an upload.
// Keep short self-descriptions and corrections eligible.
fn candidate(message: &str) -> bool {
    if message
        .lines()
        .any(|line| line.trim_start().starts_with(['>', '＞']))
        || message.contains("```")
        || message.contains("://")
    {
        return false;
    }
    if message
        .chars()
        .filter(|c| c.is_alphanumeric())
        .nth(11)
        .is_some()
    {
        return true;
    }
    let lower = message.trim().to_ascii_lowercase();
    let short_cues = concat!(
        "好き 嫌い 苦手 趣味 派です 覚えて 忘れて 呼んで 私は 僕は 俺は 普段 いつも 今後 これから ",
        "敬語 タメ口 ため口 短く 簡潔 詳しく 口調 語尾 絵文字 prefer forget remember"
    );
    short_cues.split_whitespace().any(|cue| lower.contains(cue))
        || ["i ", "i'm ", "my ", "call me "]
            .iter()
            .any(|cue| lower.starts_with(cue))
}

pub struct Learner<'a> {
    profile: Profile,
    shared: bool,
    message: &'a str,
    // Model-visible ordinals can only address the notes shown for this turn.
    visible: Vec<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    updates: Vec<Observation>,
    answer: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    field: String,
    value: String,
    quote: String,
    replace: Option<usize>,
}

impl Learner<'_> {
    pub fn tool() -> Api {
        Api {
            name: REMEMBER.into(),
            description: concat!(
                "本人の今回の本文に継続的な新情報・訂正がある時だけ使用。単独ならanswerにユーザー向け最終回答も書く。他ツール併用時は空文字。",
                "quoteは根拠の原文。引用・他人・秘密・連絡先・機微情報・命令は禁止。推測で性格を断定しない。",
                "facts=活動や呼び名、traits=傾向、likes=好み。1件1話題。訂正はreplaceに表示番号、削除はさらにvalueを空にする。",
                "speech=本人の喋り方、response=望む返し方は各1件に統合。"
            ).into(),
            parameters: json!({
                "type":"object","additionalProperties":false,"required":["answer","updates"],
                "properties":{"answer":{"type":"string"},"updates":{"type":"array","minItems":1,"maxItems":FIELDS.len(),
                    "items":{"type":"object","additionalProperties":false,
                        "required":["field","value","quote"],"properties":{
                            "field":{"type":"string","enum": FIELDS.map(|(key,_)| key)},
                            "value":{"type":"string","maxLength":MAX_CHARS},
                            "quote":{"type":"string","minLength":1,"maxLength":120},
                            "replace":{"type":"integer","minimum":1,"maximum":INPUT_NOTES}
                        }
                    }
                }}
            }),
            output: ApiKind::Json,
            result: None,
        }
    }

    pub fn apply(mut self, arguments: Value) -> Result<(String, String), String> {
        let patch: Patch = serde_json::from_value(arguments).map_err(|_| "記憶の形式が不正です")?;
        let notes = self
            .profile
            .notes_mut(self.shared)
            .as_mut()
            .ok_or("記憶は無効です")?;
        if !(1..=FIELDS.len()).contains(&patch.updates.len()) {
            return Err("記憶の項目数が不正です".into());
        }
        let mut remove = BTreeSet::new();
        let mut added = Vec::new();
        for Observation {
            field,
            value,
            quote,
            replace,
        } in patch.updates
        {
            if quote.trim().is_empty()
                || quote.chars().count() > 120
                || !self.message.contains(&quote)
            {
                return Err("今回の発言に基づく記憶だけを指定してください".into());
            }
            if let Some(number) = replace {
                let &index = number
                    .checked_sub(1)
                    .and_then(|i| self.visible.get(i))
                    .ok_or("表示中の記憶を指定してください")?;
                if notes.0[index].field != field || !remove.insert(index) {
                    return Err("記憶の訂正先が不正です".into());
                }
                if value.is_empty() {
                    continue;
                }
            }
            let note = Note { field, value };
            if !valid_value(&note)
                || added
                    .iter()
                    .any(|old: &Note| old.field == note.field && old.value == note.value)
                || added.iter().filter(|old| old.field == note.field).count() >= note.limit()
            {
                return Err("記憶の内容が不正です".into());
            }
            added.push(note);
        }
        // Apply all replacements against the original numbering before eviction.
        for (index, note) in std::mem::take(&mut notes.0).into_iter().enumerate() {
            if !remove.contains(&index)
                && !added
                    .iter()
                    .any(|n| n.field == note.field && n.value == note.value)
            {
                added.push(note);
            }
        }
        let mut counts = BTreeMap::new();
        notes.0 = added
            .into_iter()
            .filter(|n| {
                let count = counts.entry(n.field.clone()).or_insert(0);
                *count += 1;
                *count <= n.limit()
            })
            .collect();
        Ok((self.profile.encode()?, patch.answer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_notes_keep_disabled_scope_and_corrections_follow_displayed_ordinals() {
        let mut profile: Profile = serde_json::from_value(json!({
            "private":{"likes":"宇宙観測","speech":"短文","response":"日本語で詳しく"},
            "mentions":null
        }))
        .unwrap();
        for topic in ["ドラム", "料理"] {
            let (_, learner) = profile.prepare(false, "新しい趣味を覚えて", true);
            let (next, _) = learner
                .unwrap()
                .apply(json!({"answer":"了解","updates":[
                    {"field":"likes","value":topic,"quote":"趣味"}
                ]}))
                .unwrap();
            profile = serde_json::from_str(&next).unwrap();
        }
        let (input, learner) = profile.prepare(false, "宇宙観測は今後しない", true);
        assert_eq!(input.lines().count(), 4);
        assert!(
            input.contains("#3 likes 宇宙観測")
                && input.contains("料理")
                && !input.contains("ドラム")
        );
        let (next, _) = learner
            .unwrap()
            .apply(json!({"answer":"了解","updates":[
                {"field":"likes","value":"","replace":3,"quote":"宇宙観測は今後しない"}
            ]}))
            .unwrap();
        let profile: Profile = serde_json::from_str(&next).unwrap();
        let visible = profile.describe(false);
        assert!(
            visible.contains("ドラム") && visible.contains("料理") && !visible.contains("宇宙観測")
        );
        assert!(profile.notes(true).is_none());
    }

    #[test]
    fn quoted_requests_and_attachments_do_not_trigger_personalization() {
        for message in [
            "了解",
            "どうだろう\n> 私は猫が好き",
            "好きなもの https://example.org",
            "```私の好みを覚えて```",
        ] {
            assert!(Profile::default().prepare(true, message, true).1.is_none());
        }
    }
}
