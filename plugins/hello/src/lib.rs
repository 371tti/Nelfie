#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::Context;

    /// 指定した名前で挨拶します。
    #[command(api = "hello/greeting@1.greet", discoverable)]
    fn hello(
        ctx: &Context,
        #[arg("呼び名", min_length = 1, max_length = 80)] name: String,
    ) -> Result<String, String> {
        let greeting = ctx.setting("greeting")?;
        Ok(format!("{greeting}、{name}さん！"))
    }
}
