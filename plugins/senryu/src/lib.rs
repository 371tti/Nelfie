use nelfie_kotoba::Reading;
use nelfie_sdk::Embed;

fn lines(read: &Reading) -> Option<Vec<(&str, &str)>> {
    match read.count {
        17 => read.lines(&[5, 7, 5]),
        31 => read.lines(&[5, 7, 5, 7, 7]),
        _ => None,
    }
}

fn poem(read: &Reading) -> Option<Embed> {
    let lines = lines(read)?;
    let (title, color) = if lines.len() == 3 {
        ("ふと一句　・　五 七 五", 0x439784)
    } else {
        ("ふと一首　・　五 七 五 七 七", 0x9869ae)
    };
    let verse = lines
        .iter()
        .enumerate()
        .map(|(i, (line, _))| format!("{}**{line}**", "　".repeat(i)))
        .collect::<Vec<_>>()
        .join("\n");
    let kana = lines.iter().map(|(_, k)| *k).collect::<Vec<_>>().join("　");
    Some(
        Embed::new(title)
            .description(verse)
            .field("よみ", kana, false)
            .color(color),
    )
}

fn feedback(read: &Reading) -> Embed {
    let n = read.count;
    let goal: usize = if n <= 24 { 17 } else { 31 };
    let form = if goal == 17 {
        "五・七・五"
    } else {
        "五・七・五・七・七"
    };
    let tip = if n == goal {
        format!(
            "合計はぴったりです。{form} に合うように、言葉のまとまりや空白の位置を調整してみてください。"
        )
    } else if n < goal {
        format!("{form} まであと **{} 音**。", goal - n)
    } else {
        format!(
            "{form} にするには **{} 音** 減らすとぴったりです。",
            n - goal
        )
    };
    let mut card = Embed::new(format!("音数を確認　・　{n} 音"))
        .description(tip)
        .color(0xd19c52)
        .field("よみ", &read.kana, false);
    if !read.breaks.is_empty() {
        let mut prev = 0;
        let counts = read
            .breaks
            .iter()
            .copied()
            .chain([n])
            .map(|i| {
                let size = i - prev;
                prev = i;
                size.to_string()
            })
            .collect::<Vec<_>>()
            .join(" ・ ");
        card = card.field("区切りごとの音数", counts, false);
    }
    card
}

#[nelfie_sdk::plugin]
mod commands {
    use nelfie_kotoba::{self as words, Reading};
    use nelfie_sdk::{CommandResponse as Reply, Context, Embed, SavedReply};
    use std::collections::VecDeque;

    // Even at 96 Japanese characters per input the last 100 entries fit in 32 KiB.
    const LIMIT: usize = 100;
    const PAGE: usize = 5;

    fn history(ctx: &Context) -> Result<VecDeque<(u64, String)>, String> {
        ctx.channel
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(|e| format!("句の記録を読み込めませんでした。{e}"))
    }

    /// 漢字交じりの文を読み、川柳・短歌の音数と句切れを調べます。
    #[command(path = "senryu check")]
    fn check(
        #[arg(
            "調べたい文。句の間に空白を入れても構いません",
            min_length = 1,
            max_length = 96
        )]
        text: String,
    ) -> Embed {
        let Some(read) = Reading::parse(&text) else {
            return words::unreadable();
        };
        super::poem(&read).unwrap_or_else(|| super::feedback(&read))
    }

    /// このチャンネルで偶然の五・七・五を見つけます（管理者用）。
    #[command(
        path = "senryu enable",
        uses = "discord.messages.watch",
        uses = "discord.actor",
        uses = "storage.channel"
    )]
    fn enable(ctx: &Context) -> Result<Reply, String> {
        let Some(text) = &ctx.message else {
            return words::watch(
                ctx,
                "川柳",
                Some(
                    "このチャンネルで見つけた句と発言者の ID を直近100件まで保存します。/senryu list で見返せます。自動返信は15秒に1回までです。",
                ),
            );
        };
        let Some(read) = Reading::parse(text) else {
            return Ok(Reply::Ignore);
        };
        if (read.count == 31 && ctx.setting("detect_tanka")? != "true")
            || words::repeating(&read.kana)
        {
            return Ok(Reply::Ignore);
        }
        let Some(lines) = super::lines(&read) else {
            return Ok(Reply::Ignore);
        };
        let form = if lines.len() == 3 { "川柳" } else { "短歌" };
        let verse = lines
            .iter()
            .map(|(text, _)| *text)
            .collect::<Vec<_>>()
            .join("\n");
        let message = format!("{form}を検知！\n「{verse}」");
        let author = ctx.actor_id()?.ok_or("発言者を確認できませんでした。")?;
        let mut entries = history(ctx)?;
        entries.push_front((author.0, verse));
        entries.truncate(LIMIT);
        let data = serde_json::to_string(&entries).map_err(|e| e.to_string())?;
        Ok(Reply::SaveChannel((data, SavedReply::Text(message))))
    }

    /// このチャンネルで見つけた句と発言者を新しい順に表示します。
    #[command(path = "senryu list", uses = "storage.channel")]
    fn list(
        ctx: &Context,
        #[arg("ページ番号（1から）", min = 1, max = 20)] page: Option<i64>,
    ) -> Result<Embed, String> {
        let entries = history(ctx)?;
        if entries.is_empty() {
            return Ok(Embed::new("このチャンネルの句集")
                .description("まだ句がありません。自動検知で見つけた句がここに並びます。"));
        }
        let page = page.unwrap_or(1) as usize;
        let pages = entries.len().div_ceil(PAGE);
        if page > pages {
            return Ok(Embed::new("ページ番号を確認してください")
                .description(format!("1〜{pages} の範囲で指定してください。")));
        }
        let verses = entries
            .iter()
            .skip((page - 1) * PAGE)
            .take(PAGE)
            .map(|(id, verse)| format!("<@{id}>\n「{verse}」"))
            .collect::<Vec<_>>()
            .join("\n\n");
        Ok(
            Embed::new(format!("このチャンネルの句集　・　{page} / {pages}"))
                .color(0x439784)
                .description(verses),
        )
    }

    /// このチャンネルの川柳・短歌の自動検知を停止します（管理者用）。
    #[command(path = "senryu disable", uses = "discord.messages.watch")]
    fn disable(ctx: &Context) -> Result<Reply, String> {
        words::watch(ctx, "川柳", None)
    }

    /// このチャンネルで川柳を検知しているか確認します。
    #[command(path = "senryu status", uses = "discord.messages.watch")]
    fn status(ctx: &Context) -> Result<Embed, String> {
        words::status(
            ctx,
            "川柳",
            "/senryu check text:寝る前に 動画をひとつ もう朝だ",
        )
    }
}
