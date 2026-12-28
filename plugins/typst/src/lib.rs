#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::{ApiOutput, AttachmentId, CommandResponse, Context};
    use serde_json::{Value, json};

    fn render(ctx: &Context, mut input: Value) -> Result<ApiOutput, String> {
        let operation = match input
            .as_object_mut()
            .ok_or("入力が不正です")?
            .remove("format")
            .as_ref()
            .and_then(Value::as_str)
        {
            None | Some("png") => "official.typst.render",
            Some("pdf") => "official.typst.pdf",
            _ => return Err("PNG または PDF を選択してください。".into()),
        };
        ctx.call(operation, &input)
    }

    /// Typst から PNG または PDF を作成します。添付は元のファイル名で参照できます。
    #[command(
        uses = "discord.files",
        uses = "official.typst.render",
        uses = "official.typst.pdf"
    )]
    fn typst(
        ctx: &Context,
        #[arg("Typst ソース（例 $ x^2 + y^2 = z^2 $）")] source: String,
        #[arg("出力形式（既定は PNG、複数ページは PDF）",choices("PNG"="png","PDF"="pdf"))] format:Option<String>,
        #[arg("画像・データ・Typst ファイル（4 MiB まで）")] file: Option<AttachmentId>,
        #[arg("追加のファイル")] extra: Option<AttachmentId>,
    ) -> Result<CommandResponse, String> {
        let mut input = json!({"source":source,"format":format});
        if file.is_some() || extra.is_some() {
            let uploads = ctx.uploads(true)?;
            input["files"] = Value::Array(
                uploads
                    .into_iter()
                    .map(|f| json!({"path":f.name,"file":f.file}))
                    .collect(),
            );
        }
        match render(ctx, input)? {
            ApiOutput::Attachment(file) => Ok(CommandResponse::Attachment(file)),
            _ => Err("出力ファイルがありません。".into()),
        }
    }

    /// Typst Universe に対応。画像や添付ファイルを files の path に割り当て、image、read、include などで参照できます。既定は PNG、複数ページは PDF です。
    #[provide(
        path = "typst/document@2.render",
        discoverable,
        output = "file",
        uses = "official.typst.render",
        uses = "official.typst.pdf",
        parameters = r#"{"type":"object","required":["source"],"additionalProperties":false,"properties":{
        "source":{"type":"string","minLength":1,"maxLength":6000},
        "format":{"type":"string","enum":["png","pdf"]},
        "files":{"type":"array","maxItems":12,"items":{"type":"object","required":["path","file"],"additionalProperties":false,
        "properties":{"path":{"type":"string","description":"文書内の相対パス（例 photos/a.png）"},"file":{"type":"string","format":"nelfie-file"}}}}
      }}"#
    )]
    fn document(ctx: &Context, input: Value) -> Result<ApiOutput, String> {
        render(ctx, input)
    }
}
