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
                concat!(
                    "引用は会話履歴や返信元から同じチャンネルに実在する投稿 ID を選ぶ。原文と話者の対応を守り、創作した台詞を実際の発言として扱わない。\n",
                    "通常の引用画像には quote/card@5.render を使う。message_ids に1〜6件。layout は「通常」「会話」「文字のみ」、color は「赤」「青」「黄」「虹」など選択肢の色名、background は「白」「黒」、書体は font。アイコンは icon で「通常」（元の色）、「モノクロ」（既定）、「セピア」「ノイズ」「青写真」「夕焼け」「ネオン」「ポスター」「白黒2階調」「ネガ」を指定。文字のみではアイコンを表示しない。同じチャンネルの全員が5分間編集できる。\n",
                    "漫画を依頼されたら引用カードや下の例を使い回さず、会話の流れからオリジナルの Typst 原稿を作って typst/document@2.render で描画する。先に見せ場、間、視線の順を決め、台詞の長さに合わせてコマの大小と余白を設計する。右上から左下へ読み進める配置にし、話者を追える位置に吹き出しと尻尾を置く。人物の寄り引き、無言の間、手描き風の効果線は必要なコマだけに使う。PNG を確認し、読み順や文字の重なりを直してから仕上げる。\n",
                    "原文は許可済みの quote/discord@1.message、顔写真は quote/discord@1.avatar から取得し、画像ラベルを files に割り当てる。投稿を Typst コードとして評価しない。文字列リテラルに埋め込む場合だけ引用符やバックスラッシュを処理する。必要な API がなければ不足を伝える。",
                ),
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
