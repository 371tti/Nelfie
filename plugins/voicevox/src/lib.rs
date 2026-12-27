#[nelfie_sdk::plugin]
mod api {
    use nelfie_sdk::{ApiOutput, Context};
    use serde_json::Value;

    /// 話者とスタイルの一覧を取得します。
    #[provide(
        path = "voicevox/speech@1.speakers",
        result = r#"{"type":"array","items":{"type":"object","properties":{
            "name":{"type":"string"},"styles":{"type":"array","items":{
                "type":"object","properties":{"id":{"type":"integer"},"name":{"type":"string"}},"required":["id","name"]
            }}},"required":["name","styles"]}}"#,
        uses = "official.voice.speakers"
    )]
    fn speakers(ctx: &Context, input: Value) -> Result<ApiOutput, String> {
        ctx.call("official.voice.speakers", &input)
    }

    /// 日本語を VOICEVOX で読み上げた WAV ファイルを添付します。
    #[provide(
        path = "voicevox/speech@1.synthesize",
        discoverable,
        parameters = r#"{
            "type":"object",
            "properties":{
                "text":{"type":"string","minLength":1,"description":"読み上げるテキスト"},
                "speaker":{"type":"integer","minimum":0,"description":"話者検索で取得したスタイル ID"},
                "speed":{"type":"number","minimum":0.5,"maximum":2.0,"description":"話速"},
                "pitch":{"type":"number","minimum":-0.15,"maximum":0.15,"description":"音高"}
            },
            "required":["text","speaker"],
            "additionalProperties":false
        }"#,
        output = "file",
        uses = "official.voice.synthesize"
    )]
    fn synthesize(ctx: &Context, input: Value) -> Result<ApiOutput, String> {
        ctx.call("official.voice.synthesize", &input)
    }
}
