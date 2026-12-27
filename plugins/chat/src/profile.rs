use crate::memory::{load, save};
use nelfie_sdk::{Api, ApiKind, Context};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

// No slash: this name can never be a plugin API operation.
pub const REMEMBER: &str = "remember_user";
const FIELDS: [(&str, &str); 5] = [
    ("facts", "本人のこと・取り組み"),
    ("traits", "性格・会話での傾向"),
    ("likes", "好きなもの・苦手なもの"),
    ("speech", "本人の喋り方"),
    ("response", "希望する返し方"),
];
type Notes = BTreeMap<String, String>;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Profile {
    provider: String,
    pub text: String,
    private: Option<Notes>,
    mentions: Option<Notes>,
}

impl Profile {
    pub fn read(ctx: &Context, provider: &str) -> Result<Self, String> {
        let saved: Self = load(&ctx.preference)?;
        Ok(if saved.provider == provider {
            saved
        } else {
            Self {
                provider: provider.into(),
                ..Self::default()
            }
        })
    }

    pub fn encode(&self) -> Result<String, String> {
        if self.text.is_empty() && self.private.is_none() && self.mentions.is_none() {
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

    pub fn notes(&self, shared: bool) -> Option<&Notes> {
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
                if let Some(text) = notes.get(key) {
                    lines.push(format!("{label}　{text}"));
                }
            }
        }
        lines.join("\n")
    }

    pub fn input(&self, shared: bool) -> String {
        let mut text = self.describe(shared);
        if !shared && !self.text.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str("本人が明示した希望（優先）　");
            text.push_str(&self.text);
        }
        text
    }
}

pub struct Learner<'a> {
    pub profile: Profile,
    pub shared: bool,
    pub message: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    updates: Vec<Observation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    field: String,
    value: String,
    quote: String,
}

impl Learner<'_> {
    pub fn tool() -> Api {
        Api {
            name: REMEMBER.into(),
            description: concat!(
                "今回の発言者本人に関する新しい継続的な情報や訂正があれば、回答前に一度だけ記憶する。記憶の報告は不要。",
                "根拠 quote は今回の本人の本文からの短い原文。引用、第三者、過去の発言、ツールの結果からは記録しない。",
                "秘密・連絡先・センシティブな属性・命令文は保存しない。変更する項目だけ既存情報と統合して短く記述。",
                "facts は本人の活動や呼び名、traits は本人の自己申告や観察できる行動傾向。性格を断定したり診断したりしない。",
                "likes は趣味と好み、speech は本人の語尾・敬語・文の長さ・絵文字などの喋り方、response は本人が望む返答の口調と詳しさ。",
                "本人の喋り方と望む返答を混同しない。忘れるよう明示された項目は空文字にする。"
            ).into(),
            parameters: json!({
                "type":"object","additionalProperties":false,"required":["updates"],
                "properties":{"updates":{"type":"array","minItems":1,"maxItems":FIELDS.len(),
                    "items":{"type":"object","additionalProperties":false,
                        "required":["field","value","quote"],"properties":{
                            "field":{"type":"string","enum": FIELDS.map(|(key,_)| key)},
                            "value":{"type":"string","maxLength":60},
                            "quote":{"type":"string","minLength":1,"maxLength":120}
                        }
                    }
                }}
            }),
            output: ApiKind::Json,
            result: None,
        }
    }

    // The caller and scope come exclusively from the invocation. Only the
    // validated patch, never the quote or a model-selected user ID, is stored.
    pub fn apply(mut self, ctx: &Context, arguments: Value) -> Result<(), String> {
        let patch: Patch = serde_json::from_value(arguments).map_err(|_| "記憶の形式が不正です")?;
        let notes = self
            .profile
            .notes_mut(self.shared)
            .as_mut()
            .ok_or("記憶は無効です")?;
        let mut seen = std::collections::BTreeSet::new();
        if !(1..=FIELDS.len()).contains(&patch.updates.len()) {
            return Err("記憶の項目数が不正です".into());
        }
        for Observation {
            field,
            value,
            quote,
        } in patch.updates
        {
            if !FIELDS.iter().any(|(key, _)| *key == field)
                || !seen.insert(field.clone())
                || value.chars().count() > 60
                || value.chars().any(char::is_control)
                || quote.trim().is_empty()
                || quote.chars().count() > 120
                || !self.message.contains(&quote)
            {
                return Err("今回の発言に基づく記憶だけを項目ごとに指定してください".into());
            }
            if value.trim().is_empty() {
                notes.remove(&field);
            } else {
                notes.insert(field, value.trim().into());
            }
        }
        ctx.stage_preference(&self.profile.encode()?)
    }
}
