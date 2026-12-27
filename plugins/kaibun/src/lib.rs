use nelfie_kotoba::Reading;
use nelfie_sdk::Embed;

fn mirror(read: &Reading, minimum: usize) -> Option<Embed> {
    let n = read.kana.chars().count();
    if n < minimum || !read.kana.chars().eq(read.kana.chars().rev()) {
        return None;
    }
    let mid = n / 2;
    let left: String = read.kana.chars().take(mid).collect();
    let right: String = read.kana.chars().skip(n - mid).collect();
    let center = if n % 2 == 1 {
        format!(" **{}** ", read.kana.chars().nth(mid).unwrap())
    } else {
        " ｜ ".to_owned()
    };
    Some(
        Embed::new(format!("回文発見　・　{n} 文字"))
            .color(0x3999ac)
            .description(format!("**{}**", read.surface))
            .field("折り返すと", format!("{left}{center}{right}"), false),
    )
}

#[nelfie_sdk::plugin]
mod commands {
    use nelfie_kotoba::{self as words, Reading};
    use nelfie_sdk::{CommandResponse as Reply, Context, Embed, dispatch::Response};

    /// 漢字をかなに直して回文か調べます。違うときは最初のずれを示します。
    #[command(path = "kaibun check")]
    fn check(
        #[arg("回文にしたい文。例「竹やぶ焼けた」", min_length = 1, max_length = 96)] text: String,
    ) -> Embed {
        let Some(read) = Reading::parse(&text) else {
            return words::unreadable();
        };
        if let Some(card) = super::mirror(&read, 3) {
            return card;
        }
        let tip = if read.kana.chars().count() < 3 {
            "読みが3文字以上の言葉で試してみてください。".to_owned()
        } else {
            let (i, (a, b)) = read
                .kana
                .chars()
                .zip(read.kana.chars().rev())
                .enumerate()
                .find(|(_, (a, b))| a != b)
                .unwrap();
            format!(
                "両端から **{} 文字目** で「{a}」と「{b}」がずれています。",
                i + 1
            )
        };
        Embed::new("回文を確認")
            .color(0xd19c52)
            .description(tip)
            .field("上から", &read.kana, false)
            .field("下から", read.kana.chars().rev().collect::<String>(), false)
    }

    /// このチャンネルで会話に隠れた回文を見つけます（管理者用）。
    #[command(path = "kaibun enable", uses = "discord.messages.watch")]
    fn enable(ctx: &Context) -> Result<Reply, String> {
        let Some(text) = &ctx.message else {
            return words::watch(
                ctx,
                "回文",
                Some(
                    "このチャンネルの新しい投稿を読み、回文を見つけたときだけ返信します。本文は保存せず、外部にも送りません。自動返信は15秒に1回までです。",
                ),
            );
        };
        let Some(read) = Reading::parse(text) else {
            return Ok(Reply::Ignore);
        };
        let limit = ctx
            .setting("min_letters")?
            .parse()
            .map_err(|_| "最短文字数が不正です")?;
        if words::repeating(&read.kana) {
            return Ok(Reply::Ignore);
        }
        match super::mirror(&read, limit) {
            Some(card) => card.into_response(),
            None => Ok(Reply::Ignore),
        }
    }

    /// このチャンネルの回文の自動検知を停止します（管理者用）。
    #[command(path = "kaibun disable", uses = "discord.messages.watch")]
    fn disable(ctx: &Context) -> Result<Reply, String> {
        words::watch(ctx, "回文", None)
    }

    /// このチャンネルで回文を検知しているか確認します。
    #[command(path = "kaibun status", uses = "discord.messages.watch")]
    fn status(ctx: &Context) -> Result<Embed, String> {
        words::status(ctx, "回文", "/kaibun check text:竹やぶ焼けた")
    }
}
