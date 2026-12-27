#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::Context;

    /// 初回応答にかかった時間を表示します。
    #[command]
    fn ping(ctx: &Context) -> Result<String, String> {
        let ms = ctx
            .initial_response_ms
            .ok_or("Discord 経由で実行すると初回応答時間を計測できます")?;
        Ok(format!("Pong! {ms} ms"))
    }
}
