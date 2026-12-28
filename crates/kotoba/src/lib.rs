//! Shared, offline Japanese reading for the wordplay plugins.
use nelfie_sdk::{CommandResponse as Reply, Context, Embed, dispatch::Response};
use std::collections::VecDeque;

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

// Discord markup must never become visible through a reply or a saved record.
fn skip_markup(text: &str) -> Option<&str> {
    for (start, end) in [
        ("||", "||"),
        ("```", "```"),
        ("``", "``"),
        ("`", "`"),
        ("<", ">"),
    ] {
        if let Some(rest) = text.strip_prefix(start) {
            return Some(rest.split_once(end).map_or("", |(_, tail)| tail));
        }
    }
    if text.starts_with("http://") || text.starts_with("https://") {
        return Some(text.trim_start_matches(|c: char| !c.is_whitespace()));
    }
    None
}

pub fn kanji(c: char) -> bool {
    matches!(c, '一'..='鿿' | '々')
}

fn word(tail: &str, first: char) -> Option<(&str, String)> {
    if !matches!(first,'ぁ'..='ゖ'|'ァ'..='ヶ'|'ー') && !kanji(first) {
        return None;
    }
    // The generator checks that no entry starts with more than eight kana.
    if tail.chars().take(9).any(kanji)
        && let Some(pair) = lookup(tail)
    {
        return Some(pair);
    }
    if kanji(first) || small(hiragana(first)) || first == 'ー' {
        return None;
    }
    let mut len = first.len_utf8();
    for c in tail[len..].chars() {
        // Don't cut katakana words, or separate small kana from the preceding beat.
        if !(small(hiragana(c))
            || c == 'ー'
            || (matches!(first, 'ァ'..='ヶ') && matches!(c, 'ァ'..='ヶ')))
        {
            break;
        }
        len += c.len_utf8();
    }
    let word = &tail[..len];
    Some((word, word.chars().map(hiragana).collect()))
}

#[derive(Debug)]
pub struct Reading {
    pub surface: String,
    pub kana: String,
    // Indexed by mora, with no cut inside a dictionary entry or katakana word.
    cuts: Vec<Option<(usize, usize)>>,
    pub breaks: Vec<usize>,
}

impl Reading {
    pub fn count(&self) -> usize {
        self.cuts.len() - 1
    }

    fn take(tail: &mut &str, whole: bool) -> Self {
        let mut result = Self {
            surface: String::new(),
            kana: String::new(),
            cuts: vec![Some((0, 0))],
            breaks: Vec::new(),
        };
        let mut separated = false;
        while let Some(c) = tail.chars().next() {
            if c.is_whitespace() || "、，・,".contains(c) || (whole && separator(c)) {
                separated = true;
                *tail = &tail[c.len_utf8()..];
                continue;
            }
            let Some((word, kana)) = word(tail, c) else {
                break;
            };
            if separated && result.count() != 0 {
                result.breaks.push(result.count());
            }
            separated = false;
            let count = result.count() + kana.chars().filter(|c| !small(*c)).count();
            result.surface.push_str(word);
            result.kana.push_str(&kana);
            result.cuts.resize(count, None);
            result
                .cuts
                .push(Some((result.surface.len(), result.kana.len())));
            *tail = &tail[word.len()..];
        }
        result
    }

    pub fn parse(mut text: &str) -> Option<Self> {
        if text.chars().nth(96).is_some() {
            return None;
        }
        let read = Self::take(&mut text, true);
        (text.is_empty() && read.count() > 0).then_some(read)
    }

    // Read a message once. Never join two phrases across hidden or unreadable text.
    pub fn phrases(mut text: &str) -> impl Iterator<Item = Self> + '_ {
        std::iter::from_fn(move || {
            loop {
                text = text.trim_start_matches(separator);
                let c = text.chars().next()?;
                if let Some(rest) = skip_markup(text) {
                    text = rest;
                    continue;
                }
                let read = Self::take(&mut text, false);
                if read.count() > 0 {
                    return Some(read);
                }
                text = &text[c.len_utf8()..];
            }
        })
    }

    pub fn slice(&self, from: usize, to: usize) -> Option<(&str, &str)> {
        let (a, b) = self.cuts.get(from).copied().flatten()?;
        let (c, d) = self.cuts.get(to).copied().flatten()?;
        Some((&self.surface[a..c], &self.kana[b..d]))
    }

    pub fn parts(&self) -> impl Iterator<Item = (&str, &str)> {
        let mut start = 0;
        self.breaks
            .iter()
            .copied()
            .chain([self.count()])
            .map(move |end| {
                let part = self
                    .slice(start, end)
                    .expect("separators are word boundaries");
                start = end;
                part
            })
    }

    pub fn boundary(&self, n: usize) -> bool {
        n == 0 || n == self.count() || self.breaks.binary_search(&n).is_ok()
    }

    pub fn lines(&self, from: usize, sizes: &[usize]) -> Option<Vec<(&str, &str)>> {
        let end = from + sizes.iter().sum::<usize>();
        let breaks = &self.breaks[self.breaks.partition_point(|&b| b <= from)..];
        let explicit = breaks.partition_point(|&b| b < end) == sizes.len() - 1;
        let mut n = from;
        let mut lines = Vec::with_capacity(sizes.len());
        for (i, &size) in sizes.iter().enumerate() {
            if explicit && i > 0 && breaks[i - 1] != n {
                return None;
            }
            let (surface, kana) = self.slice(n, n + size)?;
            if kana.starts_with(['っ', 'ん', 'を']) || kana.ends_with('っ') {
                return None;
            }
            lines.push((surface, kana));
            n += size;
        }
        Some(lines)
    }
}

// Suppress chants, prolonged laughter and key repeats for passive replies.
pub fn repeating(kana: &str) -> bool {
    let chars: Vec<_> = kana.chars().collect();
    (1..=chars.len() / 3).any(|n| chars[n..] == chars[..chars.len() - n])
}

// Up to 96 Japanese characters per record, 100 records fit within 32 KiB.
const LIMIT: usize = 100;
const PAGE: usize = 5;

fn history(ctx: &Context) -> Result<VecDeque<(u64, String)>, String> {
    ctx.channel
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(|e| format!("記録を読み込めませんでした。{e}"))
}

pub fn record(ctx: &Context, text: String, card: Embed) -> Result<Reply, String> {
    let author = ctx.actor_id()?.ok_or("発言者を確認できませんでした。")?;
    let mut entries = history(ctx)?;
    entries.push_front((author.0, text));
    entries.truncate(LIMIT);
    card.save_channel(serde_json::to_string(&entries).map_err(|e| e.to_string())?)
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HistoryQuery {
    /// 新しい順に5件ずつ。省略時は1ページ目。
    #[schemars(range(min = 1, max = 20))]
    page: Option<usize>,
    /// 発言者を絞る場合のみ Discord のユーザー ID を数字の文字列で指定。
    #[schemars(regex(pattern = "^[1-9][0-9]{0,19}$"))]
    author_id: Option<String>,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct HistoryPage {
    page: usize,
    pages: usize,
    total: usize,
    entries: Vec<Entry>,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
struct Entry {
    author_id: String,
    text: String,
}

pub fn history_page(ctx: &Context, query: HistoryQuery) -> Result<HistoryPage, String> {
    let mut entries = history(ctx)?;
    if let Some(author) = query.author_id {
        entries.retain(|(id, _)| id.to_string() == author);
    }
    let page = query.page.unwrap_or(1);
    let total = entries.len();
    let entries = entries
        .into_iter()
        .skip((page - 1) * PAGE)
        .take(PAGE)
        .map(|(id, text)| Entry {
            author_id: id.to_string(),
            text,
        })
        .collect();
    Ok(HistoryPage {
        page,
        pages: total.div_ceil(PAGE),
        total,
        entries,
    })
}

pub fn list(
    ctx: &Context,
    page: Option<i64>,
    title: &str,
    item: &str,
    color: u32,
) -> Result<Embed, String> {
    let HistoryPage {
        page,
        pages,
        total,
        entries,
    } = history_page(
        ctx,
        HistoryQuery {
            page: page.map(|n| n as usize),
            author_id: None,
        },
    )?;
    if total == 0 {
        return Ok(Embed::new(title).description(format!(
            "まだ{item}がありません。自動検知で見つけた{item}がここに並びます。"
        )));
    }
    if page > pages {
        return Ok(Embed::new("Invalid Page")
            .description(format!("1〜{pages} の範囲で指定してください。")));
    }
    let collection = entries
        .iter()
        .map(|entry| format!("<@{}>\n「{}」", entry.author_id, entry.text))
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(Embed::new(format!("{title}  ·  {page} / {pages}"))
        .color(color)
        .description(collection))
}

pub fn unreadable() -> Embed {
    Embed::new("Unknown Reading").color(0xc88942)
        .description("漢字・ひらがな・カタカナで入力してください。数字や名前、辞書にない言葉は、ひらがなにすると判定できます。")
}

pub fn watch(ctx: &Context, name: &str, start: Option<&str>) -> Result<Reply, String> {
    if !ctx.can_manage {
        return Embed::new("Permission Required")
            .description("自動検知の切り替えにはチャンネルの管理権限が必要です。手動の判定はどなたでも使えます。")
            .into_response();
    }
    ctx.watch_messages(Some(start.is_some()))?;
    if let Some(message) = start {
        ctx.notice(&format!("{name} Detection Enabled"))?;
        Ok(Reply::Text(message.into()))
    } else {
        ctx.notice(&format!("{name} Detection Disabled"))?;
        Ok(Reply::Text(
            "このチャンネルでの自動検知を停止しました。手動の判定は引き続き使えます。".into(),
        ))
    }
}

pub fn status(ctx: &Context, name: &str, example: &str) -> Result<Embed, String> {
    let enabled = ctx.watch_messages(None)?;
    Ok(Embed::new(format!("{name} Detection"))
        .description(if enabled {
            "このチャンネルで検知中です。"
        } else {
            "このチャンネルでは停止中です。"
        })
        .color(if enabled { 0x359476 } else { 0x80848e })
        .field("Try It", example, false))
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
            assert_eq!((&*read.kana, read.count()), (k, n), "{s}");
        }
        assert!(Reading::parse("学校").unwrap().lines(0, &[2, 2]).is_none());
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
