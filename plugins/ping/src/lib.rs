#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::Context;

    /// Bot 内の API の疎通を確認します。Discord の通信時間は /ping で確認できます。
    #[provide(
        path = "ping/health@1.check",
        discoverable,
        result = r#"{"type":"string"}"#
    )]
    fn check(
        _: &Context,
        _: std::collections::BTreeMap<String, String>,
    ) -> Result<nelfie_sdk::ApiOutput, String> {
        nelfie_sdk::json_output(&"Pong!")
    }

    /// 初回応答にかかった時間を表示します。
    #[command]
    fn ping(ctx: &Context) -> Result<String, String> {
        let ms = ctx
            .initial_response_ms
            .ok_or("Discord 経由で実行すると初回応答時間を計測できます")?;
        Ok(format!("Pong! {ms} ms"))
    }
}
