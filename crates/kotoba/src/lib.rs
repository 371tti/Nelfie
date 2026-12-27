//! Shared, offline Japanese reading for the wordplay plugins.
use nelfie_sdk::{CommandResponse as Reply, Context, Embed, dispatch::Response};

// The upstream notices travel with each Wasm package, including standalone ZIPs.
#[used]
#[cfg_attr(
    target_arch = "wasm32",
    unsafe(link_section = "nelfie.open-jtalk.COPYING")
)]
static NOTICE: [u8; include_bytes!("../COPYING").len()] = *include_bytes!("../COPYING");
const DICT: &[u8] = include_bytes!("../readings.bin");

fn number(index: usize) -> usize {
    u32::from_le_bytes(DICT[4 * index..4 * index + 4].try_into().unwrap()) as usize
}

fn entry(i: usize) -> (&'static [u8], &'static [u8]) {
    let data = &DICT[(number(0) + 2) * 4..];
    let start = number(i + 1);
    let end = number(i + 2) & 0xff_ffff;
    data[(start & 0xff_ffff)..end].split_at(start >> 24)
}

// Look for the longest prefix. After a miss only the common prefix of the
// preceding entry and the query can still contain a match.
fn lookup(text: &str) -> Option<(&str, String)> {
    let mut query = text.as_bytes();
    let mut hi = number(0);
    while !query.is_empty() {
        let mut lo = 0;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if entry(mid).0 <= query {
                lo = mid + 1
            } else {
                hi = mid
            }
        }
        let (key, kana) = entry(lo.checked_sub(1)?);
        if query.starts_with(key) {
            let reading = kana
                .iter()
                .map(|c| char::from_u32(0x3040 + u32::from(*c)).unwrap())
                .collect();
            return Some((&text[..key.len()], reading));
        }
        let n = key.iter().zip(query).take_while(|(a, b)| a == b).count();
        query = &query[..n];
        hi = lo - 1;
    }
    None
}

fn separator(c: char) -> bool {
    c.is_whitespace() || "、。？！・…，．!?.,「」『』（）()".contains(c)
}

fn small(c: char) -> bool {
    "ゃゅょぁぃぅぇぉゎ".contains(c)
}

fn hiragana(c: char) -> char {
    if matches!(c, 'ァ'..='ヶ') {
        char::from_u32(c as u32 - 96).unwrap()
    } else {
        c
    }
}

#[derive(Debug, Default)]
pub struct Reading {
    pub surface: String,
    pub kana: String,
    pub count: usize,
    // Byte offsets of possible cuts in the original spelling and its reading.
    ends: Vec<(usize, usize, usize)>,
    pub breaks: Vec<usize>,
}

impl Reading {
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > 96 * 3 || text.chars().count() > 96 {
            return None;
        }
        let mut result = Self::default();
        for piece in text.split(separator).filter(|s| !s.is_empty()) {
            if result.count != 0 {
                result.breaks.push(result.count);
            }
            let mut tail = piece;
            while let Some(first) = tail.chars().next() {
                let (word, kana) = if let Some(pair) = lookup(tail) {
                    pair
                } else if matches!(first,'ぁ'..='ゖ'|'ァ'..='ヶ'|'ー') {
                    let mut len = first.len_utf8();
                    for c in tail[len..].chars() {
                        // Keep a katakana word together. A small kana is part of its preceding beat.
                        if !(small(hiragana(c))
                            || c == 'ー'
                            || (matches!(first, 'ァ'..='ヶ') && matches!(c, 'ァ'..='ヶ')))
                        {
                            break;
                        }
                        len += c.len_utf8();
                    }
                    let word = &tail[..len];
                    (word, word.chars().map(hiragana).collect())
                } else {
                    return None;
                };
                if kana.starts_with(small) || kana.starts_with('ー') {
                    return None;
                }
                result.count += kana.chars().filter(|c| !small(*c)).count();
                result.surface.push_str(word);
                result.kana.push_str(&kana);
                result
                    .ends
                    .push((result.count, result.surface.len(), result.kana.len()));
                tail = &tail[word.len()..];
            }
        }
        (result.count > 0).then_some(result)
    }

    pub fn lines(&self, sizes: &[usize]) -> Option<Vec<(&str, &str)>> {
        let (mut n, mut i, mut j) = (0, 0, 0);
        let mut lines = Vec::new();
        for (i_line, size) in sizes.iter().enumerate() {
            // Honour explicit line divisions rather than shifting a beat
            // from an overlong line into a neighbouring short one.
            if self.breaks.len() + 1 == sizes.len() && i_line != 0 && self.breaks[i_line - 1] != n {
                return None;
            }
            n += size;
            let &(_, a, b) = self.ends.iter().find(|e| e.0 == n)?;
            let line = &self.kana[j..b];
            if line.starts_with(['っ', 'ん', 'を']) || line.ends_with('っ') {
                return None;
            }
            lines.push((&self.surface[i..a], line));
            i = a;
            j = b;
        }
        (n == self.count).then_some(lines)
    }
}

// Suppress chants, prolonged laughter and key repeats for passive replies.
pub fn repeating(kana: &str) -> bool {
    let chars: Vec<_> = kana.chars().collect();
    (1..=chars.len() / 3).any(|n| chars[n..] == chars[..chars.len() - n])
}

pub fn unreadable() -> Embed {
    Embed::new("読みを確かめられませんでした").color(0xc88942)
        .description("漢字・ひらがな・カタカナで入力してください。数字や名前、辞書にない言葉は、ひらがなにすると判定できます。")
}

pub fn watch(ctx: &Context, name: &str, enabled: bool) -> Result<Reply, String> {
    if !ctx.can_manage {
        return Embed::new("チャンネルの管理権限が必要です")
            .description("手動の判定はどなたでも使えます。")
            .into_response();
    }
    ctx.watch_messages(Some(enabled))?;
    if enabled {
        ctx.notice(&format!("{name}の検知を開始しました"))?;
        Ok(Reply::Text("このチャンネルの新しい投稿を読み、見つけたときだけ返信します。本文は保存せず、外部にも送りません。自動返信は15秒に1回までです。".into()))
    } else {
        ctx.notice(&format!("{name}の検知を停止しました"))?;
        Ok(Reply::Text(
            "このチャンネルでの自動検知を停止しました。手動の判定は引き続き使えます。".into(),
        ))
    }
}

pub fn status(ctx: &Context, name: &str, example: &str) -> Result<Embed, String> {
    let enabled = ctx.watch_messages(None)?;
    Ok(Embed::new(format!("{name}の自動検知"))
        .description(if enabled {
            "このチャンネルで検知中です。"
        } else {
            "このチャンネルでは停止中です。"
        })
        .color(if enabled { 0x359476 } else { 0x80848e })
        .field("試してみる", example, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn readings_keep_compounds_and_count_beats_instead_of_code_points() {
        for (s, k, n) in [
            ("出張中", "しゅっちょうちゅう", 6),
            ("学校", "がっこう", 4),
            ("きっぷ", "きっぷ", 3),
            ("コーヒー", "こーひー", 4),
            ("きょう", "きょう", 2),
            ("チョコレート", "ちょこれーと", 5),
            ("キャッチ", "きゃっち", 3),
        ] {
            let read = Reading::parse(s).unwrap();
            assert_eq!((&*read.kana, read.count), (k, n), "{s}");
        }
        assert!(Reading::parse("学校").unwrap().lines(&[2, 2]).is_none());
        for s in [
            "",
            "　？！",
            "||秘密||",
            "<@123>",
            "https://例.jp",
            "猫🐱",
            "ゃく",
        ] {
            assert!(Reading::parse(s).is_none(), "{s}");
        }
    }
}
