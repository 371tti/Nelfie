#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::{CommandResponse, Context};

    /// Typst のソースから PNG 画像または PDF を作成します。
    #[command(
        api = "typst/document@1.render",
        discoverable,
        output = "file",
        uses = "official.typst.render",
        uses = "official.typst.pdf"
    )]
    fn typst(
        ctx: &Context,
        #[arg("Typst ソース（例 $ x^2 + y^2 = z^2 $）")] source: String,
        #[arg("出力形式（既定は PNG、複数ページは PDF）", choices("PNG" = "png", "PDF" = "pdf"))]
        format: Option<String>,
    ) -> Result<CommandResponse, String> {
        let operation = match format.as_deref() {
            None | Some("png") => "official.typst.render",
            Some("pdf") => "official.typst.pdf",
            Some(_) => return Err("PNG または PDF を選択してください。".into()),
        };
        ctx.attachment(operation, &serde_json::json!({"source": source}))
    }
}
