# Nelfie v0.3.0

[SDK ガイド](docs/sdk.md) ・ [プラグイン公開](docs/servers.md#公開者とレジストリ連携) ・ [管理者モードと審査](docs/servers.md#管理者モード)

Discord サーバー（Guild）ごとに WASI プラグインを導入して使う Bot です。Rust で書いたプラグインを手元で試し、同じ ZIP を管理画面またはパッケージレジストリ経由で導入できます。

このブランチではコマンドの実行、ボタンとフォーム、配布、設定、[AI チャット](docs/chat.md)と[プラグイン間 API](docs/plugin-api.md)、公式 API による音声合成・文書生成・数式描画を実装しています。[3つのサービスを試す](services/README.md)では、Discord に接続せず実際のファイルを生成できます。[全体設計](docs/design.md)と[権限設計](docs/permissions.md)には今後の機能も含まれます。[実装範囲と制約](#実装範囲と制約)も確認してください。

## Discord に接続せずに試す

Rust の stable ツールチェーンを使います。以下はリポジトリのルートで実行します。

```sh
rustup target add wasm32-unknown-unknown
cargo build --locked
export PATH="$PWD/target/debug:$PATH"

nelfie run --project plugins/hello /hello name:そら
nelfie build plugins/hello
nelfie serve --guild 101,202 --allow-local
```

最初のコマンド実行で「こんにちは、そらさん！」が返ります。最後のコマンドは管理画面を起動します。ここでの `101` と `202` は動作確認用の Guild ID です。

1. ターミナルに表示されたログイン URL を開き、管理するサーバーを選びます。この URL を知る人は起動中の全対象 Guild を管理できるため、共有しないでください。
2. 「Guild 管理」→「ZIP から導入」で `plugins/hello/dist/hello-0.1.0.zip` を選び、「内容を確認」から導入します。コマンド名が重なる場合はここで変更できます。
3. `hello` の「管理」を開いて有効化し、挨拶を変更して「設定を保存」を押します。
4. 同じ画面で `/hello` を開き、`name` に「そら」を入力して実行します。別の Guild に切り替えると導入状況が独立していることを確認できます。

OAuth2 の設定を省略するとログインはループバック限定です。ログアウト後は起動時の URL で再ログインできます。Bot Server を再起動すると URL とセッションは失効します。

## プラグインを書く

```sh
nelfie new my-hello
cd my-hello
nelfie run /hello name:そら
nelfie build
nelfie inspect dist/my-hello-0.1.0.zip
nelfie run --package dist/my-hello-0.1.0.zip /hello name:そら
```

ひな形はこのリポジトリの SDK を絶対パスで参照します。別の環境にソースを移した場合は `Cargo.toml` のパスを更新してください。パッケージ ID、バージョン、説明も同ファイルで指定します。

```rust
#[nelfie_sdk::plugin]
mod commands {
    /// 指定した名前で挨拶します。
    #[command]
    fn hello(#[arg("呼び名")] name: String) -> String {
        format!("こんにちは、{name}さん！")
    }
}
```

同じモジュールの複数の関数に `#[command]` を付けられます。引数には `String`、`i64`、`f64`、`bool` とそれぞれの `Option<T>` を使えます。Discord の選択欄は SDK の `UserId`、`RoleId`、`ChannelId`、`MentionableId`、`AttachmentId` で宣言します。プラグインには選択された ID が渡ります。通常の戻り値は `String` または `Result<String, String>` です。

| 引数の指定例 | Discord での動作 |
|---|---|
| `#[arg("話速", min = 0.5, max = 2.0)]` | 数値の範囲を制限 |
| `#[arg("題名", min_length = 1, max_length = 80)]` | 文字数を制限 |
| `#[arg("形式", choices("PNG" = "png", "PDF" = "pdf"))]` | 固定の候補から選択 |
| `#[arg("スタイル", autocomplete = styles)]` | 入力中に候補を更新 |

補完関数は `fn styles(ctx: &Context, partial: &str, args: &[(String, String)]) -> Result<Vec<(String, String)>, String>` の形で、表示名と値の組を最大 25 件返します。[読み上げの例](plugins/voice-channel/src/lib.rs)では、先に選択した話者を `args` から取り出し、入力中の文字列 `partial` でスタイルを絞り込みます。固定候補と補完はどちらか一方を指定します。補完では候補以外の値も入力できるため、実行時に話者とスタイルの組み合わせを確認します。

`#[command(path = "quiz list")]` は `/quiz list`、`#[command(path = "quiz play answer")]` は `/quiz play answer` を登録します。関数名は自由です。共有するルートは Discord で1件にまとめ、導入時の改名は配下のすべての操作に適用します。単独の `/quiz` と `/quiz list` の併用や、同じ階層での名前の衝突はビルド時にエラーになります。

| サンプル | 試し方 |
|---|---|
| [hello](plugins/hello/src/lib.rs) | `nelfie run --project plugins/hello /hello name:そら --set greeting:こんばんは` |
| [dice](plugins/dice/src/lib.rs) | `nelfie run --project plugins/dice /dice sides:20` |
| [time-tool](plugins/time-tool/src/lib.rs) | スラッシュコマンドを登録せず、指定した地域の現在時刻を返す。`chat` の「任意 API」で許可し、`/chat ask` の `tool` から選択 |
| [ping](plugins/ping/src/lib.rs) | `nelfie run --project plugins/ping /ping --initial-response-ms 42` |
| [quiz](plugins/quiz/src/lib.rs) | `nelfie run --project plugins/quiz /quiz play answer number:1 text:東京 hint:true` |
| [openai-provider](plugins/openai-provider/src/lib.rs) | API キーと使用を許可するモデルを設定して有効化。既定は `gpt-6-luna`。セルフホストでも利用可能 |
| [chat](plugins/chat/src/lib.rs) | `/chat ask` で個人会話、`/chat enable` でメンション応答を開始。`/chat context` で固定メモ、`/chat compact` で履歴の要約、`/chat profile` で回答の好み、`/chat memory` で好みや喋り方の自動記憶を設定。[使い方と保存範囲](docs/chat.md) |
| [voicevox](plugins/voicevox/src/lib.rs) | 公式ホストで話者一覧と合成 API を提供。先に有効化 |
| [voice-channel](plugins/voice-channel/src/lib.rs) | 提供元に `voicevox` を指定。`/vc join` で投稿を読み上げ、`/vc speaker` で声を設定。[`/vc dict`](docs/servers.md#読み辞書) で読み方を登録。`/speakers` で話者検索、`/speak` で WAV を生成 |
| [typst](plugins/typst/src/lib.rs) | 公式ホストで `/typst` に原稿を渡して PNG を生成。複数ページは `format:PDF` を選択 |
| [tex](plugins/tex/src/lib.rs) | 公式ホストで `/tex` に TeX 数式を渡して PNG を生成 |

`nelfie build` は Cargo の出力を [WIT](crates/sdk/wit/plugin.wit) に沿ったコンポーネントに変換し、検証済みの `manifest.json`、`plugin.wasm`、任意の `config.yaml` を ZIP にまとめます。ソースからのビルドでは Cargo がビルドスクリプトを実行できるため、信頼したソースだけを使ってください。サーバーに配布するのはビルド済み ZIP です。

### プラグイン間 API

`#[provide]` で操作を公開できます。コマンドと同じ処理を公開する場合は `#[command(api = "typst/document@1.render", output = "file", discoverable)]` のように指定します。必須の接続先と、実行時に選べる任意 API のどちらも同じ `ctx.call()` で呼び出せます。[API の宣言と利用例](docs/plugin-api.md)と [Chat のツールとして許可する手順](docs/tools.md)を参照してください。

メンションの処理中に入力中表示を出すには `#[command(typing, uses = "discord.mentions")]` を指定します。

### 設定フォーム

プラグイン直下に [config.yaml](plugins/hello/config.yaml) を置きます。ブロック形式のマップと固定長リストを扱い、入れ子のキーは `services.0.name` のように参照します。キーの直前に説明や制約を書きます。

```yaml
# @description 挨拶の言葉
# @required
# @pattern ^.{1,40}$
greeting: "こんにちは"

# @description 上限回数
# @min 1
# @max 20
limit: 3

# @description API キー
# @secret
api_key: ""
```

整数と小数は既定値の型で区別します。正規表現は Rust の `regex` で照合します。通常設定は `ctx: &nelfie_sdk::Context` を受け取って `ctx.setting("greeting")?` で読み取れます。必須設定が不足していると有効化できません。保存時に対象プラグインの旧実行を失効させ、次の呼び出しから新設定を使います。

Secret の既定値は空文字です。保存後は設定済みかどうかだけが画面に返り、空欄のまま保存すれば値を保持します。Secret は Core が暗号化して保存し、Wasm には渡しません。任意の外部 HTTP 認証への利用は未実装です。

### クイズで設定と対話を試す

1. `nelfie build plugins/quiz` で生成した `plugins/quiz/dist/quiz-0.2.0.zip` を「Guild 管理」から導入します。レジストリから旧バージョンを導入済みなら、同じ公開者の新しいバージョンで「詳細を見る」を選びます。コマンドの登録名を決めたら「権限を確認」を押し、ボタンとフォームの利用を許可して導入または更新します。
2. 「管理」を開くと、「権限を確認」から許可済みの操作を確認できます。[クイズの設定例](plugins/quiz/config.yaml)はマップとリストの直前にも `@description` を付けています。グループの見出しに使われ、リストの要素は1から順に表示されます。
3. 基本点を `40`、得点倍率を `0.25` に変更し、保存して有効化します。`test_key` は任意の保存テスト用です。実際の認証情報を入れず、試す場合は `dummy1234` などを使ってください。
4. 「コマンドのテスト」で `/quiz play show` を選び、問題番号を `1`、ヒントをオンにして実行します。Discord でも `/quiz play show number:1 hint:true` で試せます。
5. 5 分以内に「回答する」を押し、既定の正答 `東京` を送ると 10 点になります。「次の問題」で第 2 問に進めます。直接採点する `/quiz play answer` も使えます。

### ボタンとフォームを書く

`#[nelfie_sdk::plugin]` のモジュールに操作を定義します。関数名から `actions` の定数が生成されます。

```rust
use nelfie_sdk::{Button, Context, Message};

/// アンケートを表示します。
#[command]
fn survey() -> Message {
    Message::new("今日の感想を教えてください。")
        .button(Button::new("回答する", actions::answer, 300).state("今日"))
        .button(Button::new("説明", actions::help, 300))
}

#[button(id = "survey.help.v1")]
fn help() -> String {
    "回答は一言でどうぞ。".into()
}

#[form(title = "アンケート")]
fn answer(ctx: &Context, #[arg("感想")] text: String) -> String {
    format!("{}の回答を受け取りました。{}文字です。", ctx.state(), text.chars().count())
}
```

- ボタンは既定で本人専用です。`.everyone()` を付けると同じ Guild の他の人も押せます。開いたフォームを送信できるのは開いた本人だけで、1 回限りです。Discord ではボタン操作と送信の結果を本人にのみ表示します。
- 最後の引数は必須の有効秒数です。Bot 再起動や設定保存後も元の期限までボタンを使えます。更新時は両方のバージョンで同じ `id` と種類を指定した操作が残ります。無効化・削除すると失効します。開いたフォームは設定保存・更新時に失効します。
- フォームには `String` または `Option<String>` を 1〜5 個指定します。1 応答のボタンは最大 5 個、各 `.state()` は 1024 バイトまでです。状態は Core が保存するため、Secret を入れないでください。ボタンと未送信のフォームを合わせて 1 導入あたり最大 1024 件です。
- SDK の宣言に応じて `discord.buttons` と `discord.forms` の許可が必要になります。セルフホストでも使用できます。公式ホストではパッケージの審査も必要です。

## サーバーを運用する

同じバイナリで [パッケージレジストリ、Bot Server、公式 API](docs/servers.md) を別々に起動できます。環境変数は各プロセスの起動時に渡してください。

**`--discord` と `--discord-test` の両方で専用の Discord アプリを使ってください。** グローバル登録は `/web`（管理画面の URL）と `/plugins`（導入済み一覧）だけに、指定した Guild の登録は有効なプラグインのコマンドだけに同期します。以前の登録は同名でも更新し、不要なものは削除します。

一時的に試すには環境変数 `DISCORD_BOT_TOKEN` を設定し、`nelfie serve --discord-test --guild "$GUILD_ID" --allow-local` を使います。Ctrl+C でグローバルと指定 Guild の登録を解除します。[同期と認証の詳細](docs/servers.md#discord-接続と認証)も確認してください。

## 実装範囲と制約

- [権限レベル](docs/permissions.md#権限レベル) は L0〜L3 の 4 段階です。`nelfie serve --max-permission-level 2 --guild 42` で外部送信・投稿受信・VC の権限を使うプラグインを制限できます。既定の上限は L3 です。Guild での承認は操作ごとに行います。
- [プラグイン API](docs/plugin-api.md) は Rust の入出力型から JSON Schema を生成できます。`ctx.api("dice/random@1.roll-many")?` で許可された操作の定義を取得できます。
- Web UI はローカル開発用ログインと Discord OAuth2 に対応します。Bot 管理者と指定ユーザーは管理者モードで対象の全 Guild と審査・通報を管理できます。メンバーやロールへの権限委任は未実装です。専用ロールは作りません。
- レジストリでは最初に登録した公開者だけがその ID の新しいバージョンを公開できます。1 Guild につき同じ ID は 1 件です。レジストリからの手動更新では配布元と公開者を固定し、互換性のある設定を引き継ぎます。ローカル ZIP の差し替えには削除と再導入が必要です。削除時に設定と Secret も消えます。
- コマンドごとに Wasmtime の Store を生成し、応答後に破棄します。時刻、経過時間、乱数を利用できます。通常のコマンドに任意のネットワーク、ホストの環境変数、ファイル、待機、追加投稿の権限はありません。
- [公式 API](docs/servers.md#公式ホストでの審査と公式-api) はパッケージ審査、Guild の許可、実行中のコマンドの操作宣言が揃うと使えます。CLI の `nelfie run` は公式 API にアクセスできません。セルフホスト独自エンジンの接続は未実装です。
- [VC 読み上げ](docs/servers.md#vc-読み上げ)は `--voice` を付けた Discord 接続で利用できます。発言者ごとの設定は Guild とプラグインごとに保存します。
- SDK と WIT は 0.7.0 に更新しました。旧 SDK の ZIP は再ビルドが必要です。既存の保存先を残し、動作確認には新しい `--data` を指定してください。
- [プラグイン間 API](docs/plugin-resources.md#プラグイン間-api) は導入済みの提供元を選択して利用します。公開 WIT からの型生成、複数パッケージの一括更新は今後の対象です。
- 投稿済みメッセージの編集、予約・常駐、AI による通常投稿への自動応答、AI 画像生成、旧バージョンの `/status` と `/bot-health` は今後の対象です。

## 検証

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace -- --include-ignored
```

最後のコマンドでは通常の単体テストに加え、Rust の Wasm ターゲットを使う[実行テスト](tests/commands.rs)、[連携と停止のテスト](tests/dependencies.rs)、[導入・権限・再起動のテスト](tests/lifecycle.rs)を実行します。Discord トークンは不要です。
