use nelfie_kotoba::Reading;
use nelfie_sdk::Embed;

fn poem(read: &Reading) -> Option<Embed> {
    let (sizes, title, color) = match read.count {
        17 => (&[5, 7, 5][..], "ふと一句　・　五 七 五", 0x439784),
        31 => (
            &[5, 7, 5, 7, 7][..],
            "ふと一首　・　五 七 五 七 七",
            0x9869ae,
        ),
        _ => return None,
    };
    let lines = read.lines(sizes)?;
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
    use nelfie_sdk::{CommandResponse as Reply, Context, Embed, dispatch::Response};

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
    #[command(path = "senryu enable", uses = "discord.messages.watch")]
    fn enable(ctx: &Context) -> Result<Reply, String> {
        let Some(text) = &ctx.message else {
            return words::watch(ctx, "川柳", true);
        };
        let Some(read) = Reading::parse(text) else {
            return Ok(Reply::Ignore);
        };
        if (read.count == 31 && ctx.setting("detect_tanka")? != "true")
            || words::repeating(&read.kana)
        {
            return Ok(Reply::Ignore);
        }
        match super::poem(&read) {
            Some(card) => card.into_response(),
            None => Ok(Reply::Ignore),
        }
    }

    /// このチャンネルの川柳・短歌の自動検知を停止します（管理者用）。
    #[command(path = "senryu disable", uses = "discord.messages.watch")]
    fn disable(ctx: &Context) -> Result<Reply, String> {
        words::watch(ctx, "川柳", false)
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
