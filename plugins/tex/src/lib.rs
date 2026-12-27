#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::{CommandResponse, Context};

    /// TeX の数式から PNG 画像を作成します。
    #[command(
        api = "tex/math@1.render",
        discoverable,
        output = "file",
        uses = "official.tex.render"
    )]
    fn tex(
        ctx: &Context,
        #[arg("TeX 数式（例 \\frac{a}{b}、$ で囲んでも可）")] source: String,
    ) -> Result<CommandResponse, String> {
        ctx.attachment(
            "official.tex.render",
            &serde_json::json!({"source": source}),
        )
    }
}
