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
mod dictionary;
use unicode_general_category::get_general_category;
use unicode_normalization::UnicodeNormalization;

pub fn small(c: char) -> bool {
    matches!(
        c,
        'ゃ' | 'ゅ' | 'ょ' | 'ぁ' | 'ぃ' | 'ぅ' | 'ぇ' | 'ぉ' | 'ゎ'
    )
}

pub fn katakana(c: char) -> bool {
    matches!(c, 'ァ'..='ヶ' | 'ー')
}

fn hiragana(c: char) -> char {
    if matches!(c, 'ァ'..='ヶ') {
        char::from_u32(c as u32 - 96).unwrap()
    } else {
        c
    }
}

pub fn kanji(c: char) -> bool {
    matches!(c, '一'..='鿿' | '々')
}

fn japanese(c: char) -> bool {
    matches!(c, 'ぁ'..='ゖ' | 'ァ'..='ヶ' | 'ー' | 'ｦ'..='ﾟ' | '\u{3099}'..='\u{309c}') || kanji(c)
}

// Inspect Discord syntax before dropping symbols. Never join across hidden text.
fn skip_markup(text: &str) -> Option<&str> {
    for (start, end) in [("||", "||"), ("```", "```"), ("``", "``"), ("`", "`")] {
        if let Some(rest) = text.strip_prefix(start) {
            return Some(rest.split_once(end).map_or("", |(_, tail)| tail));
        }
    }
    if let Some(rest) = text.strip_prefix('<')
        && let Some((_, tail)) = rest.split_once('>')
    {
        return Some(tail);
    }
    if ["http://", "https://", "www."].iter().any(|s| {
        text.get(..s.len())
            .is_some_and(|v| v.eq_ignore_ascii_case(s))
    }) {
        return Some(text.trim_start_matches(|c: char| {
            !c.is_whitespace() && !matches!(c, ')' | '）' | '」' | '。')
        }));
    }
    None
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Gap {
    #[default]
    None,
    Symbol,
    Quote,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Whole,
    Fragments,
    Sentences,
}

#[derive(Clone, Copy, Debug, Default)]
struct Cut {
    surface: usize,
    kana: usize,
    minimum: usize,
    maximum: usize,
}

#[derive(Debug)]
pub struct Reading {
    pub surface: String,
    pub kana: String,
    // Indexed by mora, with no cut inside a dictionary entry or contracted sound.
    cuts: Vec<Option<Cut>>,
    pub breaks: Vec<usize>,
    spaces: Vec<usize>,
    sections: Vec<usize>,
    inside_word: Vec<usize>,
    katakana_runs: Vec<(usize, usize)>,
}

impl Reading {
    fn empty() -> Self {
        Self {
            surface: String::new(),
            kana: String::new(),
            cuts: vec![Some(Cut::default())],
            breaks: Vec::new(),
            spaces: Vec::new(),
            sections: Vec::new(),
            inside_word: Vec::new(),
            katakana_runs: Vec::new(),
        }
    }

    pub fn count(&self) -> usize {
        self.cuts.len() - 1
    }

    fn finish(&mut self, out: &mut Vec<Self>) {
        if self.count() > 0 {
            out.push(std::mem::replace(self, Self::empty()));
        }
    }

    // Spaces are explicit word boundaries. Decorations disappear before lookup
    // so that 新☆聞☆紙 is still one dictionary entry.
    fn append(
        &mut self,
        chars: &[char],
        gaps: &[Gap],
        out: &mut Vec<Self>,
        whole: bool,
    ) -> Option<()> {
        if chars.is_empty() {
            return Some(());
        }
        let path = dictionary::segment(chars);
        let mut i = 0;
        let mut kana_end = 0;
        while i < chars.len() {
            let first = chars[i];
            let step = path[i];
            let mut end = i + 1;
            let start = self.kana.len();
            if i < kana_end {
                self.inside_word.push(self.count());
            } else if step.kana == Some(&[]) {
                kana_end = step.end;
            }
            if let Some(kana) = step.kana.filter(|s| !s.is_empty() && i >= kana_end) {
                end = step.end;
                self.kana.extend(
                    kana.iter()
                        .map(|&c| char::from_u32(0x3040 + u32::from(c)).unwrap()),
                );
            } else if kanji(first) || small(hiragana(first)) || first == 'ー' {
                if whole {
                    return None;
                }
                self.finish(out);
                i += 1;
                continue;
            } else {
                while end < chars.len() && (small(hiragana(chars[end])) || chars[end] == 'ー') {
                    end += 1;
                }
                self.kana
                    .extend(chars[i..end].iter().copied().map(hiragana));
            }
            if self.count() > 0 && (i == 0 || gaps[i] != Gap::None) {
                self.breaks.push(self.count());
                if i == 0 || gaps[i] == Gap::Quote {
                    self.sections.push(self.count());
                }
                if i == 0 {
                    self.spaces.push(self.count());
                }
            }
            self.surface.extend(&chars[i..end]);
            // Ordinary mora count indexes the cuts. The two prefix totals let
            // any line use a short long-vowel or a two-beat contracted sound.
            let previous = self.cuts.last().unwrap().unwrap();
            let mut n = 0;
            let mut minimum = previous.minimum;
            let mut maximum = previous.maximum;
            let mut base = false;
            for c in self.kana[start..].chars() {
                let contracted = small(c);
                n += usize::from(!contracted);
                minimum += usize::from(!contracted && (c != 'ー' || !base));
                maximum += 1;
                if !contracted {
                    base = c != 'ー';
                }
            }
            // A katakana phrase may span several lines of a poem. Keep its full
            // range for palindrome checks, independently of the mora offsets.
            let from = self.count();
            if katakana(first) {
                if i > 0
                    && gaps[i] == Gap::None
                    && katakana(chars[i - 1])
                    && let Some((_, last)) = self.katakana_runs.last_mut()
                    && *last == from
                {
                    *last = from + n;
                } else {
                    self.katakana_runs.push((from, from + n));
                }
            }
            self.cuts.resize(from + n, None);
            self.cuts.push(Some(Cut {
                surface: self.surface.len(),
                kana: self.kana.len(),
                minimum,
                maximum,
            }));
            i = end;
        }
        Some(())
    }

    fn scan(mut text: &str, mode: Scan) -> Option<Vec<Self>> {
        let whole = mode == Scan::Whole;
        let mut out = Vec::new();
        let mut read = Self::empty();
        let mut chars = Vec::new();
        let mut gaps = Vec::new();
        let mut gap = Gap::None;
        while let Some(c) = text.chars().next() {
            if japanese(c) {
                let rest = text.trim_start_matches(japanese);
                let run = &text[..text.len() - rest.len()];
                // Restrict compatibility folding to Japanese input. A circled
                // symbol or an emoji must not expand to an unrelated word.
                for c in run
                    .chars()
                    .map(|c| match c {
                        '゛' => '\u{3099}',
                        '゜' => '\u{309a}',
                        c => c,
                    })
                    .nfkc()
                {
                    if matches!(c, '\u{3099}' | '\u{309a}') {
                        continue;
                    }
                    chars.push(c);
                    gaps.push(std::mem::take(&mut gap));
                }
                text = rest;
                continue;
            }
            let hidden = skip_markup(text);
            text = hidden.unwrap_or(&text[c.len_utf8()..]);
            let stop = mode == Scan::Sentences && "。！？!?「」『』".contains(c);
            if hidden.is_none() && !c.is_whitespace() && !stop {
                match get_general_category(c).abbreviation() {
                    "Cf" | "Mn" | "Me" => continue,
                    category if category.starts_with(['P', 'S']) => {
                        if "「」『』【】（）()〈〉《》“”‘’\"'".contains(c) {
                            gap = Gap::Quote;
                        } else if gap == Gap::None {
                            gap = Gap::Symbol;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            read.append(&chars, &gaps, &mut out, whole)?;
            chars.clear();
            gaps.clear();
            if !c.is_whitespace() {
                if whole {
                    return None;
                }
                read.finish(&mut out);
            }
        }
        read.append(&chars, &gaps, &mut out, whole)?;
        read.finish(&mut out);
        Some(out)
    }

    pub fn parse(text: &str) -> Option<Self> {
        if text.chars().nth(96).is_some() {
            return None;
        }
        Self::scan(text, Scan::Whole)?.pop()
    }

    pub fn phrases(text: &str) -> impl Iterator<Item = Self> {
        Self::scan(text, Scan::Fragments).unwrap().into_iter()
    }

    // Keep sentence and quotation boundaries out of verse windows. Splitting
    // after recognising Discord markup keeps hidden sentences hidden.
    pub fn sentences(text: &str) -> impl Iterator<Item = Self> {
        Self::scan(text, Scan::Sentences).unwrap().into_iter()
    }

    pub fn slice(&self, from: usize, to: usize) -> Option<(&str, &str)> {
        let a = self.cuts.get(from).copied().flatten()?;
        let b = self.cuts.get(to).copied().flatten()?;
        Some((
            &self.surface[a.surface..b.surface],
            &self.kana[a.kana..b.kana],
        ))
    }

    pub fn counts(&self, from: usize, to: usize) -> Option<std::ops::RangeInclusive<usize>> {
        let a = self.cuts.get(from).copied().flatten()?;
        let b = self.cuts.get(to).copied().flatten()?;
        Some(b.minimum - a.minimum..=b.maximum - a.maximum)
    }

    // Each two-character group can change the ordinary count by one.
    // Never break a dictionary word, a contracted sound or a prolonged vowel.
    pub fn line_lengths(&self, from: usize, target: usize) -> impl Iterator<Item = usize> {
        let total = self.cuts.last().unwrap().unwrap();
        let (first, last) = if self.cuts[from].is_none() {
            (1, 0)
        } else if total.maximum == total.minimum {
            (from + target, from + target)
        } else {
            (
                from + target.div_ceil(2),
                self.count().min(from + target * 2),
            )
        };
        (first..=last).filter_map(move |to| {
            if !self.counts(from, to)?.contains(&target) {
                return None;
            }
            let (_, kana) = self.slice(from, to)?;
            if kana.starts_with(['っ', 'ん', 'を', 'ー']) || kana.ends_with('っ') {
                return None;
            }
            Some(to - from)
        })
    }

    // Compare the full message, quoted sections, then individual parts.
    // This also preserves commas and decorations inside a quoted palindrome.
    pub fn parts(&self) -> impl Iterator<Item = (&str, &str)> {
        let whole = std::iter::once((self.surface.as_str(), self.kana.as_str()));
        let sections = [&self.sections, &self.breaks]
            .into_iter()
            .filter(|b| !b.is_empty())
            .flat_map(|breaks| self.split(breaks));
        let words = self
            .katakana_runs
            .iter()
            .filter_map(|&(from, to)| self.slice(from, to));
        whole.chain(sections).chain(words)
    }

    fn split<'a>(&'a self, breaks: &'a [usize]) -> impl Iterator<Item = (&'a str, &'a str)> {
        let mut start = 0;
        breaks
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

    pub fn inside_word(&self, n: usize) -> bool {
        self.inside_word.binary_search(&n).is_ok()
    }

    pub fn katakana_runs(&self) -> &[(usize, usize)] {
        &self.katakana_runs
    }

    pub fn boundary(&self, n: usize) -> bool {
        n == 0 || n == self.count() || self.breaks.binary_search(&n).is_ok()
    }

    pub fn lines<const N: usize>(
        &self,
        from: usize,
        sizes: &[usize; N],
    ) -> Option<[(&str, &str); N]> {
        let end = from + sizes.iter().sum::<usize>();
        let breaks = &self.spaces[self.spaces.partition_point(|&b| b <= from)..];
        let explicit = breaks.partition_point(|&b| b < end) == sizes.len() - 1;
        let mut n = from;
        let mut lines = [("", ""); N];
        for (i, &size) in sizes.iter().enumerate() {
            if explicit && i > 0 && breaks[i - 1] != n {
                return None;
            }
            lines[i] = self.slice(n, n + size)?;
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
        return Ok(Embed::new("ページが見つかりません")
            .description(format!("1〜{pages} の範囲で指定してください。")));
    }
    let collection = entries
        .iter()
        .map(|entry| format!("<@{}>\n「{}」", entry.author_id, entry.text))
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(Embed::new(format!("{title}　{page} / {pages}"))
        .color(color)
        .description(collection))
}

pub fn unreadable() -> Embed {
    Embed::new("読みを確認できませんでした").color(0xc88942)
        .description("漢字・ひらがな・カタカナで入力してください。数字や名前、辞書にない言葉は、ひらがなにすると判定できます。")
}

pub fn watch(ctx: &Context, name: &str, start: Option<&str>) -> Result<Reply, String> {
    if !ctx.can_manage {
        return Embed::new("管理権限が必要です")
            .description("自動検知の切り替えにはチャンネルの管理権限が必要です。手動の判定はどなたでも使えます。")
            .into_response();
    }
    ctx.watch_messages(Some(start.is_some()))?;
    if let Some(message) = start {
        ctx.notice(&format!("{name}の自動検知を開始しました"))?;
        Ok(Reply::Text(message.into()))
    } else {
        ctx.notice(&format!("{name}の自動検知を停止しました"))?;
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
            ("北海道", "ほっかいどう", 6),
            ("法隆寺", "ほうりゅうじ", 5),
            ("雪が降る", "ゆきがふる", 5),
            ("朝が来た", "あさがきた", 5),
            ("夜が明ける", "よがあける", 5),
            ("蝉の声聞く", "せみのこえきく", 7),
            ("桜が咲いた", "さくらがさいた", 7),
            ("ｷｬｯﾁ", "きゃっち", 3),
            ("猫🐱", "ねこ", 2),
            ("コーヒー☕", "こーひー", 4),
            ("しん\u{200b}ふ\u{3099}んし", "しんぶんし", 5),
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
        for word in ["きゃ", "ぎゃ", "ｷﾞｭ", "ギョ", "ピュ", "カー"] {
            let read = Reading::parse(word).unwrap();
            assert_eq!(read.counts(0, read.count()), Some(1..=2), "{word}");
        }
        assert!(Reading::parse("学校").unwrap().lines(0, &[2, 2]).is_none());
        for s in [
            "",
            "　？！",
            "||秘密||",
            "<@123>",
            "https://例.jp",
            "猫🐱<@123>",
            "ゃく",
        ] {
            assert!(Reading::parse(s).is_none(), "{s}");
        }
    }
}
