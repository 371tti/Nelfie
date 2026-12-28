#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::{Button, Context, Message};

    fn question<'a>(ctx: &'a Context, number: i64, key: &str) -> Result<&'a str, String> {
        if !(1..=2).contains(&number) {
            return Err("問題番号は1か2を選んでください。".into());
        }
        ctx.setting(&format!("questions.{}.{key}", number - 1))
    }

    /// 問題の一覧を表示します。
    #[command(path = "quiz list", api = "quiz/questions@1.list", discoverable)]
    fn list(ctx: &Context) -> Result<String, String> {
        Ok(format!(
            "{}\n1. {}\n2. {}",
            ctx.setting("title")?,
            question(ctx, 1, "prompt")?,
            question(ctx, 2, "prompt")?
        ))
    }

    /// 番号を選んで出題します。
    #[command(path = "quiz play show")]
    fn show(
        ctx: &Context,
        #[arg("問題番号")] number: i64,
        #[arg("ヒントを表示する")] hint: Option<bool>,
    ) -> Result<Message, String> {
        let mut content = format!(
            "{}  ·  第{number}問\n{}",
            ctx.setting("title")?,
            question(ctx, number, "prompt")?
        );
        if hint.unwrap_or(false) {
            content.push_str(&format!("\nヒント　{}", question(ctx, number, "hint")?));
        }
        Ok(Message::new(content)
            .button(
                Button::new("回答する", actions::submit, 300)
                    .state(format!("{number}:{}", hint.unwrap_or(false))),
            )
            .button(Button::new("次の問題", actions::next, 300).state((3 - number).to_string())))
    }

    #[button(id = "quiz.next.v1")]
    fn next(ctx: &Context) -> Result<Message, String> {
        let number = ctx.state().parse().map_err(|_| "問題番号が不正です")?;
        show(ctx, number, None)
    }

    #[form(title = "クイズに回答")]
    fn submit(ctx: &Context, #[arg("回答")] text: String) -> Result<String, String> {
        let state = ctx.state();
        let (number, hint) = state.split_once(':').ok_or("問題が不正です")?;
        answer(
            ctx,
            number.parse().map_err(|_| "問題番号が不正です")?,
            text,
            Some(hint == "true"),
        )
    }

    /// 回答を採点します。ヒントの使用は自己申告です。
    #[command(
        path = "quiz play answer",
        api = "quiz/questions@1.answer",
        discoverable
    )]
    fn answer(
        ctx: &Context,
        #[arg("問題番号", min = 1, max = 2)] number: i64,
        #[arg("回答", min_length = 1, max_length = 200)] text: String,
        #[arg("ヒントを使った")] hint: Option<bool>,
    ) -> Result<String, String> {
        let expected = question(ctx, number, "answer")?;
        if expected.trim() != text.trim() {
            return Ok(if ctx.setting("scoring.show_answer")? == "true" {
                format!("不正解。正答は「{expected}」です。")
            } else {
                "不正解。もう一度挑戦してみてください。".into()
            });
        }
        let mut points = ctx
            .setting("scoring.points")?
            .parse::<f64>()
            .map_err(|_| "基本点が不正です")?;
        if hint.unwrap_or(false) {
            points *= ctx
                .setting("scoring.multiplier")?
                .parse::<f64>()
                .map_err(|_| "倍率が不正です")?;
        }
        Ok(format!("正解！ {points:.0} 点です。"))
    }
}
