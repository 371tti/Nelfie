# プラグインのリソースと外部処理

[動作確認の手順](../services/README.md)と[運営用の設定](servers.md#公式ホストでの審査と公式-api)を用意しています。

## 実装した境界

| 担当 | 責務 |
|---|---|
| WASI プラグイン | コマンド、設定、入力の組み立て、JSON の使い方、ユーザーへの応答 |
| Bot Server の Core | 実行者と導入先の確定、審査と権限、実行期限、公式 API への認証、添付の保持と配送 |
| [公式 API](../src/official.rs) | 操作一覧、サービス別の入力検証、利用枠、処理サーバーとの通信、出力形式の検証 |
| [処理サーバー](../services/) | 音声モデルと辞書の共有、音声合成、文書や数式のレンダリング |

プラグインは [WIT](../crates/sdk/wit/plugin.wit) の `services.call` で操作 ID と JSON を渡し、JSON かファイルを受け取ります。SDK は `ctx.json` と `ctx.attachment` を提供します。以下は [TeX プラグイン](../plugins/tex/src/lib.rs)の例です。

```rust
#[command(uses = "official.tex.render")]
fn tex(ctx: &Context, #[arg("TeX 数式")] source: String) -> Result<CommandResponse, String> {
    ctx.attachment("official.tex.render", &serde_json::json!({"source": source}))
}
```

[読み上げプラグイン](../plugins/voice-channel/src/lib.rs)は話者とスタイルの補完、投稿の整形、[読み辞書](servers.md#読み辞書)、話速と音高の設定を担当します。Core は音声エンジンに依存せず、Discord の接続と PCM の再生を担当します。[結合テスト](../tests/official.rs)は Bot のビルド時に存在しなかった操作でファイルを返信します。

## プラグイン間 API

[プラグイン間 API の実装例](plugin-api.md)に、必須と任意の使い分け、名前の所有者、入出力の検証、互換実装の条件をまとめています。受け渡しは JSON とファイルハンドルに統一しています。

`voice-channel` は、利用する API と操作ごとの戻り値を宣言します。各コマンドの `uses` にはそのコマンドに必要な操作だけを書きます。音声ファイルの生成だけを利用する例です。入力の組み立てに `serde_json` を使います。

```rust
#[nelfie_sdk::plugin]
#[requires(api = "voicevox/speech@1", file = "synthesize")]
mod commands {
    use nelfie_sdk::{CommandResponse, Context};

    /// テキストを音声ファイルに変換します。
    #[command(uses = "voicevox/speech@1.synthesize")]
    fn read(ctx: &Context, #[arg("本文")] text: String) -> Result<CommandResponse, String> {
        ctx.attachment("voicevox/speech@1.synthesize", &serde_json::json!({
            "text": text, "speaker": 1, "speed": 1.0, "pitch": 0.0
        }))
    }
}
```

提供元を固定する場合は `#[requires(api = "example/text@1", json = "get", plugin = "example-provider", version = "^1.2")]` のようにプラグイン ID とバージョン条件を追加します。1 つのプラグインで複数の API や異なるバージョンを提供できます。[voicevox](../plugins/voicevox/src/lib.rs) は次の操作を提供します。

| 操作 | 入力 | 出力 |
|---|---|---|
| `voicevox/speech@1.speakers` | 空の JSON オブジェクト | 話者名とスタイル（名前・ID）の一覧を含む JSON |
| `voicevox/speech@1.synthesize` | `text`、`speaker`、`speed`、`pitch` | ファイルハンドル。添付は WAV、VC は PCM ストリーム |

共通 WIT は 64 KiB 以下の JSON オブジェクトを受け取り、1 MiB 以下の JSON またはファイルを返します。Core は入力と JSON の戻り値を提供元が宣言した JSON Schema で検証します。ファイルは戻り値の種類を検証します。

- 選択できるのは同じ Guild で有効な提供元です。管理者は導入時に組み合わせを承認し、後から「提供元を変更」で切り替えられます。必須操作の欠落、戻り値の不一致、循環がある構成は保存しません。
- 呼び出しのたびに提供元を別の Wasm インスタンスで実行し、提供元自身の設定と宣言した操作だけを渡します。呼び出し元の個人設定や投稿本文は自動転送しません。補完時の制限、実行期限、呼び出し回数は連携先にも適用します。
- 提供元を無効化・削除したり公式の承認を取り消したりすると、間接的な依存元も停止します。提供元から順に手動で再開します。削除した提供元への接続は再承認が必要です。単発の API エラーでは停止しません。
- `ctx.provider_id("voicevox/speech@1")` は選択した導入先を識別する不透明な ID を返します。互換性のある更新では維持され、削除後の再導入では変わります。話者設定はこの ID ごとに分けています。

## 権限と信頼境界

1. 作者はコマンドごとに必要な操作を `uses` で宣言します。複数指定できます。パッケージの検査中やボタン、フォームの処理中には呼び出せません。
2. [Bot Server](../src/services.rs) は起動時に認証済みの公式 API から操作 ID、説明、応答の種類、添付名を取得します。プラグインから接続先や認証ヘッダーは指定できません。
3. 導入・更新には、公式運営による配布元、公開者、ZIP のダイジェストの承認と、Guild 管理者による各操作の許可が必要です。セルフホストには公式の資格情報を配布しません。
4. [実行時](../src/runtime.rs)にも現在のコマンドの宣言を確認します。同じプラグイン内でも別コマンドの許可は使えません。操作の意味や送信先が変わるときは新しい操作 ID で再承認を受けます。

## 上限と寿命

| 対象 | 現在の上限 |
|---|---|
| ZIP、コンパイル | 8 MiB、Bot Server ごとに同時 2 件 |
| 1 回のコマンド | Wasm メモリ 32 MiB、燃料 1,000 万単位、API 待ちを含む 40 秒（`discord.context` を使う会話は 180 秒）、API 呼び出しの合計は通常 4 回。[任意 API](plugin-api.md) を使うコマンドは、一覧取得とその先の呼び出しを含めて 32 回、うち任意操作の実行 8 回まで |
| 入力補完 | 2 秒、候補 25 件。公式 API は補完用として公開された操作のみ（現在は話者一覧） |
| 個人設定 | Guild とプラグインごとに 1 万人、1 人 4 KiB |
| VC 接続 | Guild ごとに 1 接続、待機中の投稿は最大 16 件 |
| 同時実行 | Bot 全体 16 件、Guild ごと 8 件、Guild とプラグインの組み合わせごと 4 件 |
| 公式 API を宣言したコマンド | 上記のうち全体で最大 6 件。API 待ちの間も数えます |
| 公式 API の出力 | JSON 1 MiB、添付 16 MiB。Discord では通知された添付上限も適用します |
| 受信中・送信中の添付 | Bot 全体 4 件、Guild とプラグインの組み合わせごと 2 件 |

[Core](../src/app.rs) は同時実行上限に達すると、その場で混雑を返します。公式 API を非同期に待つ間も通常のコマンドを受け付けます。プラグインの無効化、更新、設定変更が起きたら旧実行を取り消し、完了時にも実行開始時の構成と照合します。既に API 側で受け付けた処理は継続することがあり、利用枠は戻りません。

ファイルの受信枠は呼び出し前に確保します。バイト列や受信中のストリームは Core が保持し、Wasm はその実行だけで使える `resource file` を受け取ります。応答時に Wasm を破棄し、返したファイルだけを配送処理に引き渡します。Chat は複数のツールから得た添付を 1 回の返信にまとめられます。未使用のファイルは破棄時、返したファイルは配送完了または中断時に枠を解放します。

## VC 接続と個人設定

接続の開始には `discord.voice` と `discord.messages.read` の両方が必要です。プラグインが引数なしのコマンドから `CommandResponse::Listen` を返すと、[Core](../src/app/voice.rs) が実行者の VC とコマンドを実行したチャンネルを紐づけます。プラグインは接続先や読み取り元を指定できません。

Core は新着投稿ごとに同じコマンドを新しい Wasm インスタンスで呼び出し、本文を `ctx.message` に渡します。プラグインは音声のファイルハンドルを返すか `Ignore` で読み飛ばします。投稿は受信順に処理し、満杯のときは新着分を破棄します。[接続](../src/discord/voice.rs)の終了時やプラグインの構成変更時に未処理の投稿も破棄します。

VC の読み上げでは、Core が公式 API に `audio/L16` を要求します。[再生形式](../src/wav.rs)は符号付き 16 ビット PCM、ビッグエンディアン、ステレオ、48 kHz です。最初の 100 ミリ秒分、短い音声では全体を受け取ると再生を開始します。再生キューには最大 8 ブロックを先読みします。受信が遅れたときは無音を挟み、次のサンプルから再開します。切断時に受信と再生を両方取り消します。

`user.settings` を宣言したコマンドでは、`ctx.preference` に実行者の設定が入ります。メンションや読み上げでは投稿者の設定です。Discord のコマンド応答 `Preference((値, 返信文))` で保存し、空文字で削除します。

個人設定を履歴と一緒に更新するには、`ctx.stage_preference(&value)?` を 1 回呼び出し、`SavePersonal` または `SaveChannel` を返します。Core は実行開始時の履歴や個人設定が変わっていないことを確認し、両方をまとめて保存します。実行エラーや競合があればどちらも書き込みません。

## 追加機能の判断基準

- JSON 入力から JSON または添付を生成する機能は、プラグインと公式 API、必要な処理サーバーを追加して実装できます。
- ほかの音声合成サービスでも、添付用 WAV と再生用 PCM を返す公式 API を用意すれば同じ VC 接続と再生処理を利用できます。
- 独自 HTTP、実行をまたぐストレージ、常駐に必要な権限と寿命は[全体設計](design.md)に従って今後実装します。

## 会話データとメンション購読

- `storage.personal` は Guild・導入先・チャンネル・本人に対応する `ctx.personal` を渡します。この権限を持つスラッシュコマンドは本人だけに返信します。`storage.channel` はチャンネル内で共有する `ctx.channel` を渡します。
- `SavePersonal((value, text))` または `SaveChannel((value, text))` を返すと、Core は読み出し時のデータと照合してから保存し、テキストを返信します。空文字列で削除します。1 件 32 KiB、各領域 512 件までです。
- `discord.mentions` を宣言した引数なしのコマンドから管理者が `Mentions((true, text))` を返すと、以後そのチャンネルでの本文付きの明示的な Bot メンションを同じコマンドの `ctx.message` に配送します。`discord.context` も許可した場合は、メンションなしの Bot 宛ての返信と画像だけの呼びかけも受信します。返信先は起点の投稿に固定します。購読はチャンネルごとに 1 つで、再起動後も保持し、パッケージ更新時は同じコマンドに対して明示的に再許可した購読だけを残します。
- [AI チャット](chat.md) の提供元は `http.openai.responses` を宣言します。この権限は公式 API の利用権限とは別に審査・承認し、外部への送信は指定した API のみに限定します。
