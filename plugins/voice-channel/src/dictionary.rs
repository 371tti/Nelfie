use crate::Voice;
use nelfie_sdk::{CommandResponse as Reply, Context, SavedReply};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

type Entries = BTreeMap<String, String>;
const EMOJI: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/emoji.rs"));
const PAGE: usize = 8;

#[derive(Default, Deserialize, Serialize)]
pub struct Preferences {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    words: Entries,
    #[serde(flatten)]
    pub voices: BTreeMap<String, Voice>,
}

fn load<T: Default + serde::de::DeserializeOwned>(raw: &Option<String>) -> Result<T, String> {
    match raw {
        Some(raw) => serde_json::from_str(raw).map_err(|e| format!("読み上げ設定が不正です。{e}")),
        None => Ok(T::default()),
    }
}

impl Preferences {
    pub fn read(ctx: &Context) -> Result<Self, String> {
        load(&ctx.preference)
    }

    pub fn save(&self, ctx: &Context, title: &str, message: String) -> Result<Reply, String> {
        let value = if self.words.is_empty() && self.voices.is_empty() {
            String::new()
        } else {
            serde_json::to_string(self).map_err(|e| e.to_string())?
        };
        if value.len() > 4096 {
            return Ok(Reply::Text(
                "個人設定の容量を超えます。辞書の項目を減らしてください。".into(),
            ));
        }
        ctx.notice(title)?;
        Ok(Reply::Preference((value, message)))
    }

    pub fn pronounce(&self, ctx: &Context, text: &str) -> Result<String, String> {
        let mut entries = Entries::new();
        for item in ctx.setting("dictionary")?.split_terminator(';') {
            let (key, value) = item.split_once('=').ok_or("サーバー辞書の形式が不正です")?;
            entries.insert(key.to_owned(), value.to_owned());
        }
        entries.extend(load::<Entries>(&ctx.channel)?);
        entries.extend(self.words.clone());
        Ok(replace(text, &entries))
    }
}

// Literal, longest-prefix, one pass. Never run replacement text through the dictionary.
fn replace(mut text: &str, entries: &Entries) -> String {
    let mut out = String::with_capacity(text.len());
    while let Some(first) = text.chars().next() {
        let start = EMOJI.partition_point(|(key, _)| key.chars().next().unwrap() < first);
        let standard = EMOJI[start..]
            .iter()
            .copied()
            .take_while(|(key, _)| key.starts_with(first));
        let custom = entries
            .range(first.to_string()..)
            .take_while(|(key, _)| key.starts_with(first))
            .map(|(key, value)| (key.as_str(), value.as_str()));
        if let Some((key, value)) = standard
            .chain(custom)
            .filter(|(key, _)| text.starts_with(key))
            .max_by_key(|(key, _)| key.len())
        {
            out.push_str(value);
            text = &text[key.len()..];
        } else {
            out.push(first);
            text = &text[first.len_utf8()..];
        }
    }
    out
}

fn dictionary(ctx: &Context, shared: bool) -> Result<Entries, String> {
    if shared {
        load(&ctx.channel)
    } else {
        Ok(Preferences::read(ctx)?.words)
    }
}

pub fn choices(
    ctx: &Context,
    partial: &str,
    args: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    let shared = args.iter().any(|(k, v)| k == "shared" && v == "true");
    let query = partial.trim().to_lowercase();
    Ok(dictionary(ctx, shared)?
        .into_iter()
        .filter(|(k, v)| k.to_lowercase().contains(&query) || v.to_lowercase().contains(&query))
        .take(25)
        .map(|(k, v)| (format!("{k} → {v}"), k))
        .collect())
}

pub fn list(ctx: &Context, shared: bool, page: usize) -> Result<String, String> {
    let entries = dictionary(ctx, shared)?;
    let scope = if shared { "チャンネル" } else { "個人" };
    if entries.is_empty() {
        return Ok(format!("{scope}辞書は空です。"));
    }
    let pages = entries.len().div_ceil(PAGE);
    if page > pages {
        return Ok(format!("ページは 1〜{pages} で指定してください。"));
    }
    let title = if shared {
        "Channel Dictionary"
    } else {
        "Personal Dictionary"
    };
    let mut result = format!("{title}  ·  Page {page} / {pages}（{} 件）", entries.len());
    for (k, v) in entries.into_iter().skip((page - 1) * PAGE).take(PAGE) {
        result.push_str(&format!("\n{k} → {v}"));
    }
    Ok(result)
}

pub fn edit(
    ctx: &Context,
    shared: bool,
    word: &str,
    reading: Option<&str>,
) -> Result<Reply, String> {
    if shared && !ctx.can_manage {
        return Ok(Reply::Text(
            "チャンネル辞書の変更にはチャンネルの管理権限が必要です。".into(),
        ));
    }
    let word = word.trim();
    let reading = reading.map(str::trim);
    if std::iter::once(word)
        .chain(reading)
        .any(|s| s.is_empty() || s.chars().any(char::is_control))
    {
        return Ok(Reply::Text(
            "単語と読みは空白だけにせず、改行や制御文字を除いてください。".into(),
        ));
    }
    let mut settings = Preferences::read(ctx)?;
    let mut channel: Entries = load(&ctx.channel)?;
    let (scope, words) = if shared {
        ("チャンネル", &mut channel)
    } else {
        ("個人", &mut settings.words)
    };
    let message = if let Some(value) = reading {
        if words.len() >= 256 && !words.contains_key(word) {
            return Ok(Reply::Text("辞書には 256 件まで登録できます。".into()));
        }
        words.insert(word.into(), value.into());
        format!("{scope}辞書に登録しました。{word} → {value}")
    } else if words.remove(word).is_some() {
        format!("{scope}辞書から「{word}」を削除しました。")
    } else {
        return Ok(Reply::Text(format!(
            "{scope}辞書に「{word}」はありません。"
        )));
    };
    let title = if reading.is_some() {
        "Dictionary Entry Saved"
    } else {
        "Dictionary Entry Removed"
    };
    if shared {
        let value = if channel.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&channel).map_err(|e| e.to_string())?
        };
        if value.len() > 32768 {
            return Ok(Reply::Text(
                "チャンネル辞書の容量を超えます。項目を減らしてください。".into(),
            ));
        }
        ctx.notice(title)?;
        Ok(Reply::SaveChannel((value, SavedReply::Text(message))))
    } else {
        settings.save(ctx, title, message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_literal_wins_without_expanding_its_replacement() {
        let words = [
            ("C++".into(), "言語".into()),
            ("言語".into(), "げんご".into()),
            ("👍".into(), "いいね".into()),
        ]
        .into();
        assert_eq!(
            replace("C++言語👍👍🏻", &words),
            "言語げんごいいねさむずあっぷ"
        );
    }
}
