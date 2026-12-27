#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::Context;

    /// 指定した名前で挨拶します。
    #[command]
    fn hello(ctx: &Context, #[arg("呼び名")] name: String) -> Result<String, String> {
        let greeting = ctx.setting("greeting")?;
        Ok(format!("{greeting}、{name}さん！"))
    }
}
