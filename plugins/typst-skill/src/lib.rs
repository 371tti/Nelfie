#[nelfie_sdk::plugin]
mod guide {
    use nelfie_sdk::{ApiOutput, Context, json_output};
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Topic {
        Layout,
        Quote,
        Fonts,
        Files,
        Diagram,
    }
    #[derive(Deserialize)]
    struct Request {
        topic: Topic,
    }

    /// Typst で画像や PDF を作る前、または描画に失敗したときに、目的に合う手順と実行例を取得します。引用画像・会話・漫画は quote、日本語・虹色・絵文字は fonts、図解や Universe は diagram、添付は files、ページや改行は layout。ガイドの参照のみです。
    #[provide(
        path = "typst-skill/guide@1.read",
        discoverable,
        parameters = r#"{"type":"object","additionalProperties":false,"required":["topic"],"properties":{"topic":{"type":"string","enum":["layout","quote","fonts","files","diagram"]}}}"#,
        result = r#"{"type":"object","required":["guide","example","check"],"properties":{"guide":{"type":"string"},"example":{"type":"object"},"check":{"type":"string"}}}"#
    )]
    fn read(_: &Context, input: Request) -> Result<ApiOutput, String> {
        let (guide, source) = match input.topic {
            Topic::Layout => (
                "typst/document@2.render の source に原稿を指定。PNG は1ページで 1pt が3px。下の例は1200×630。PDF は format を pdf にし、用紙と和文書体を明示。空行は段落、強制改行には #linebreak()。文字が多い場合は height: auto を使う。",
                include_str!("layout.typ"),
            ),
            Topic::Quote => (
                "発言をそのまま画像化する場合は quote/card@2.render を優先。本人の投稿と会話履歴から、同じチャンネルで文脈が分かる実在の投稿IDだけを message_ids に1〜6件入れる。漫画なら manga、虹色なら rainbow を true。短い和文は吹き出しの縦書き、英数字や長文は横書き。書体は font で指定でき、依頼者は5分間編集可能。自由な組版が必要な場合だけ、許可済みの quote/discord@1.message と avatar から本人の本文・画像を取得し、下の原稿を typst/document@2.render に渡す。画像のラベルを files に割り当てる。本文と署名は文字列としてエスケープし、マークアップとして挿入しない。創作文を実在人物の発言として扱わない。",
                include_str!("quote.typ"),
            ),
            Topic::Fonts => (
                "本文は Noto Sans CJK JP、明朝は Noto Serif CJK JP。漫画のセリフは GenEi Antique v6、見出しは Dela Gothic One や Reggae One、手書きは Klee One や Yomogi、筆文字は Yuji Boku、丸文字は Zen Maru Gothic、レトロは DotGothic16。細い書体は明暗差を強く。等幅は UDEV Gothic、記号付きは UDEV Gothic 35NF。絵文字は Noto Color Emoji、白黒は Noto Emoji。虹色には gradient.linear と relative: \"parent\" を使う。",
                include_str!("fonts.typ"),
            ),
            Topic::Files => (
                "添付やツール結果のラベルを files の file に渡し、相対パスを path に指定。image で画像、read でテキスト、csv や json でデータ、include で信頼できる .typ を読み込む。原稿6000文字、12件、各4MiB、合計8MiB。URL やローカルパスは使わない。",
                include_str!("files.typ"),
            ),
            Topic::Diagram => (
                "図を描くには Typst Universe の @preview/パッケージ名:バージョン を import。下の CeTZ の例は円と直線。取得失敗や互換性の問題があれば Typst 標準の grid、rect、line、circle で構成する。",
                include_str!("diagram.typ"),
            ),
        };
        let mut example = json!({"source":source,"format":"png"});
        if matches!(input.topic, Topic::Quote | Topic::Files) {
            example["files"] = json!([{"path":"photo.png","file":"image1"}]);
        }
        json_output(
            &json!({"guide":guide,"example":example,"check":"例のラベルは今回の入力に合わせる。利用可能な操作だけを呼び、PNG で文字化け・欠け・改行・配色を確認してから最終出力する。"}),
        )
    }
}
