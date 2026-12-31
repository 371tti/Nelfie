# Nelfie プラグイン SDK

Nelfie の `v0.3` ブランチは Rust SDK と WIT の 0.7.2 を使います。プラグインの ID とバージョンは Cargo、コマンドと API は Rust、管理画面に出す設定は `config.yaml` で定義します。

## fork から最初のプラグインを作る

Git と Rust stable を用意します。[Nelfie を fork](https://github.com/371tti/Nelfie/fork) するときは `v0.3` ブランチも含めます。以下の `YOUR_ACCOUNT` を自分の GitHub ユーザー名に置き換えてください。

```sh
git clone --branch v0.3 https://github.com/YOUR_ACCOUNT/Nelfie.git
cd Nelfie
rustup target add wasm32-unknown-unknown
cargo plugin new plugins/my-hello
cd plugins/my-hello
cargo plugin run /hello name:そら
```

「こんにちは、そらさん！」と返ります。`src/lib.rs` の挨拶を書き換え、最後のコマンドを再実行してください。初回は開発 CLI と依存ライブラリもビルドします。Discord、Bot Server、レジストリの起動は不要です。

- `cargo plugin` はリポジトリの [Cargo エイリアス](../.cargo/config.toml) です。開発 CLI を PATH に登録せずに利用できます。
- `plugins/my-hello` は Cargo ワークスペースに自動で含まれ、SDK の参照は `../../crates/sdk` です。変更した `Cargo.lock` も一緒にコミットしてください。
- 公開時の ID は `Cargo.toml` の `name` です。例の `my-hello` は自分用の未登録 ID に変えてください。作成先の名前は英小文字、数字、ハイフン、アンダースコアで指定します。
- 既存のサンプルを試すだけなら、ルートで `cargo plugin run --project plugins/hello /hello name:そら` を実行できます。

## 設定とコマンドを追加する

引き続き `plugins/my-hello` で作業します。`config.yaml` を作ります。説明と制約は対象のキーの直前に書きます。

```yaml
# @description 最初に付ける挨拶
# @required
# @pattern ^.{1,40}$
greeting: "こんにちは"
```

`src/lib.rs` を次の内容にします。スラッシュコマンドの説明は関数のドキュメントコメント、引数の説明は `#[arg]` から生成します。

```rust
#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::Context;

    /// 設定した挨拶を返します。
    #[command(path = "hello say")]
    fn say(
        ctx: &Context,
        #[arg("呼び名", min_length = 1, max_length = 32)] name: String,
        #[arg("敬称を付ける")] polite: Option<bool>,
    ) -> Result<String, String> {
        let greeting = ctx.setting("greeting")?;
        let suffix = if polite.unwrap_or(true) { "さん" } else { "" };
        Ok(format!("{greeting}、{name}{suffix}！"))
    }
}
```

```sh
cargo plugin run /hello say name:そら polite:false --set greeting:おはよう
cargo plugin build
cargo plugin inspect dist/my-hello-0.1.0.zip
cargo plugin run --package dist/my-hello-0.1.0.zip /hello say name:そら
```

最初は「おはよう、そら！」、最後は「こんにちは、そらさん！」です。`inspect` で ID・バージョン・権限・API・設定が想定どおりか確認してください。ZIP には `manifest.json` と `plugin.wasm`、設定があれば `config.yaml` が入ります。手でマニフェストを書き換えると Wasm 内の定義と一致せず、導入が拒否されます。

管理画面も試す場合は、別の端末でリポジトリのルートから `cargo bot --config config/dev.toml --data data/dev --allow-local` を実行します。ターミナルに表示された専用 URL でログインし、**Guild 管理 → ZIP から導入 → 管理** と進みます。有効化してコマンドを実行し、設定の保存後にもう一度試してください。ローカルの ZIP 導入とレジストリへの公開は別の操作です。

## 目的別リファレンス

| やりたいこと | 使う API | 動作例 |
|---|---|---|
| 複数のコマンドを登録する | `#[command]`、`path = "ルート グループ サブコマンド"` | [Quiz](../plugins/quiz/src/lib.rs) |
| 数値・文字数を制限する | `min`、`max`、`min_length`、`max_length` | [引数と補完](#引数と補完) |
| リアルタイムに候補を返す | `#[arg("説明", autocomplete = 関数名)]` | [話者・スタイル・辞書](../plugins/voice-channel/src/lib.rs) |
| ボタンで次の処理を呼ぶ | `Message::new`、`Button::new`、`#[button]`、`ctx.state()` | [回答フォーム](../plugins/quiz/src/lib.rs) |
| 設定を読む | `ctx.setting("key")?`。ネストした項目は `questions.0.prompt` の形式 | [設定の定義](../plugins/quiz/config.yaml) |
| ほかのプラグインに処理を公開する | `#[provide]` または `#[command(api = "…")]` | [Dice](../plugins/dice/src/lib.rs) |
| 必須 API を呼ぶ | モジュールの `#[requires]`、関数の `uses`、`ctx.json()` / `ctx.attachment()` | [接続先の指定](plugin-api.md) |
| ユーザーが許可した API を選ぶ | `uses = "api.optional"`、`ctx.apis()`、`ctx.api()`、`ctx.call()` | [Chat のツール連携](tools.md) |
| ファイルを Discord へ返す | `ctx.attachment()` で Core が保持するファイルを返す | [Typst](../plugins/typst/src/lib.rs) |
| 経過時間・乱数を使う | `monotonic_time()`、`unix_time()`、`random_u64()` | [Ping](../plugins/ping/src/lib.rs) |

必須引数を先に並べ、任意引数は `Option<T>` にします。Discord の対象は `UserId`、`RoleId`、`ChannelId`、`MentionableId`、`AttachmentId` で受け取れます。補完は入力途中の候補を最大 25 個返します。任意の値を入力できるので、確定時にも意味上の制約を確認します。

### 実行とデータの範囲

通常は 1 回の呼び出しで応答を返すと実行が終わります。次の呼び出しまでメモリ上の変数を保持する設計にはできません。

| 保存範囲 | 読み出し | 必要な権限 |
|---|---|---|
| 投稿者または実行者の Guild 内設定 | `ctx.preference` | `user.settings` |
| チャンネル内の個人データ | `ctx.personal` | `storage.personal` |
| チャンネルの共有データ | `ctx.channel` | `storage.channel` |

保存には [WIT の応答型](../crates/sdk/wit/plugin.wit) を使います。イベントやボタンは新しい呼び出しです。本人専用のボタンには有効期限を設定し、全員用にする場合だけ `.everyone()` を付けます。ボタンの状態に秘密情報を入れないでください。

`@secret` の初期値は空文字にします。Core が保持する Secret はゲストの `ctx.setting()` に渡りません。外部への送信、チャンネル保存、VC などは [権限](permissions.md) が必要です。CLI の `run` ではホストに接続する処理を確認できないので、必要な提供元を導入したテスト Guild を使ってください。[実行上限とファイルの扱い](plugin-resources.md)も参照してください。

### 計算量と保存容量を指定する

通常は引数なしの `#[nelfie_sdk::plugin]` で十分です。必要な項目だけ指定できます。次の例では 1 回の実行に 8,000 万 Fuel、Guild ごとに 16 MiB を要求します。

```rust
#[nelfie_sdk::plugin(fuel = 80_000_000, storage_kib = 16_384)]
mod commands {
    use nelfie_sdk::Context;

    /// このチャンネルの記録サイズを表示します。
    #[command(uses = "storage.channel")]
    fn usage(ctx: &Context) -> String {
        format!("{} bytes", ctx.channel.as_deref().unwrap_or_default().len())
    }
}
```

容量の指定と保存権限は別々に宣言します。`storage_kib` には `user.settings`、`storage.personal`、`storage.channel` のいずれかが必要です。Bot の上限を超えた要求は導入できません。[自動計算の方法と保存の単位](plugin-resources.md#計算量と保存容量)も参照してください。

### 引数と補完

同じモジュールの複数の関数に `#[command]` を付けられます。引数には `String`、`i64`、`f64`、`bool` とそれぞれの `Option<T>` を使えます。Discord の選択欄は SDK の `UserId`、`RoleId`、`ChannelId`、`MentionableId`、`AttachmentId` で宣言します。プラグインには選択された ID が渡ります。通常の戻り値は `String` または `Result<String, String>` です。

| 引数の指定例 | Discord での動作 |
|---|---|
| `#[arg("話速", min = 0.5, max = 2.0)]` | 数値の範囲を制限 |
| `#[arg("題名", min_length = 1, max_length = 80)]` | 文字数を制限 |
| `#[arg("形式", choices("PNG" = "png", "PDF" = "pdf"))]` | 固定の候補から選択 |
| `#[arg("スタイル", autocomplete = styles)]` | 入力中に候補を更新 |

補完関数は `fn styles(ctx: &Context, partial: &str, args: &[(String, String)]) -> Result<Vec<(String, String)>, String>` の形で、表示名と値の組を最大 25 件返します。[読み上げの例](../plugins/voice-channel/src/lib.rs)では、先に選択した話者を `args` から取り出し、入力中の文字列 `partial` でスタイルを絞り込みます。固定候補と補完はどちらか一方を指定します。補完では候補以外の値も入力できるため、実行時に話者とスタイルの組み合わせを確認します。

`#[command(path = "quiz list")]` は `/quiz list`、`#[command(path = "quiz play answer")]` は `/quiz play answer` を登録します。関数名は自由です。共有するルートは Discord で1件にまとめ、導入時の改名は配下のすべての操作に適用します。単独の `/quiz` と `/quiz list` の併用や、同じ階層での名前の衝突はビルド時にエラーになります。

`#[command(path = "chat profile", private)]` のように指定すると Discord で実行者本人にだけ応答を表示します。非公開の応答は VC で読み上げません。`storage.personal` を使うコマンドは常に非公開です。

### プラグイン間 API

`#[provide]` で操作を公開できます。コマンドと同じ処理を公開する場合は `#[command(api = "typst/document@2.render", output = "file", discoverable)]` のように指定します。必須の接続先と、実行時に選べる任意 API のどちらも同じ `ctx.call()` で呼び出せます。[API の宣言と利用例](plugin-api.md)と [Chat のツールとして許可する手順](tools.md)を参照してください。

メンションの処理中に入力中表示を出すには `#[command(typing, uses = "discord.mentions")]` を指定します。

### 会話の画像と進捗

- `uses = "discord.context"` を宣言すると `ctx.json("discord.context", &serde_json::json!({}))` で一度だけ発言者・返信元などの情報（`metadata` 文字列）と添付画像の参照（`images` 配列）を取得できます。Discord では `metadata` に発言時刻 `minute`（Unix 時刻の分単位）と、投稿の `message_id` またはコマンドの `interaction_id` が含まれます。引数に `{"reply_images":true}` を指定すると、今回の投稿に画像がないときは同じチャンネルの返信元の添付画像を参照できます。[画像の受け渡し](plugin-api.md#画像を引数で受け取る)にも使えます。添付だけの投稿では `ctx.message` の本文が空になることがあります。
- 同じコマンドで `uses = "discord.attachments.urls"`（L3）を宣言すると、`discord.context` の戻り値に `image_urls` が加わります。キーは画像参照、値は一時的な署名付き URL または外部画像の HTTPS URL です。URL を知る人は有効期限内にアクセスできます。ログや履歴には参照だけを残し、URL は当該実行でのみ使用してください。通常投稿の記録時やツールの生成画像には URL を発行しません。
- `history_images` に直近の画像参照を新しい順に最大 12 件渡すと、`available_images` に今回の画像を優先して利用可能な参照が入ります。`restore_images` も指定すると共有履歴から添付の URL を更新できます。`report_omissions` が真なら一部の画像を省略して続行し、理由を `omitted` に返します。
- API が返した `ApiOutput::Attachment(file)` は `ctx.image_ref(&file)?` で同じ会話内の画像参照にできます。プレビューできない場合は `None` です。Discord へ送る先頭の添付には `ctx.caption(&file, "完成した図です")?` で本文を付けられます。
- `uses = "discord.progress"` を宣言すると `ctx.progress("図を作成しています…")?` で処理中の返信を更新できます。最大 4 回、各 200 文字です。公開範囲は変わりません。進捗の送信が追いつかない場合は最終結果を優先します。

### チャンネルの会話を記録する

公開のメンション購読コマンドに `discord.messages.history`、`discord.mentions`、`discord.context`、`storage.channel` を宣言します。管理者がそのチャンネルで購読を開始した後の投稿だけが届きます。[Chat の実装](../plugins/chat/src/lib.rs)も参照してください。

- `discord.context` の戻り値で `passive` が真のときは通常投稿の記録です。`ctx.record_channel(&json)` でチャンネル記録を保存するか `CommandResponse::Ignore` を返します。返信、進捗、推論や他の API の呼び出し、個人設定の更新は許可されません。
- `{"restore_images":true}` を付けると、Core が同じチャンネルで保存した参照元を使います。通常投稿ではダウンロードを行わず、次回の呼びかけ時に履歴の画像を復元します。参照を保存データから取り除くと参照元も消えます。プラグインから URL や復元対象の投稿 ID を指定することはできません。

### チャンネルの新着本文を受け取る

[川柳](../plugins/senryu/src/lib.rs)と[回文](../plugins/kaibun/src/lib.rs)は、引数なしのコマンドに `uses = "discord.messages.watch"` を指定しています。Message Content Intent が有効な Bot で、チャンネルまたはサーバーを管理できる人が開始できます。

- `ctx.watch_messages(Some(true))?` で、実行中のコマンドをこのチャンネルでの受け取り先にします。プラグインごとに1チャンネル1コマンドです。設定変更はコマンドが正常にテキストを返した時点で確定します。`ctx.notice(...)` で見出しを付けられます。
- 以後の新着本文は同じコマンドの `ctx.message` に入ります。反応しない場合は `CommandResponse::Ignore` を返します。返信はボタンなしのテキストか埋め込みを1件だけ返せます。返信後15秒間は同じチャンネルでの自動返信を控えます。`storage.channel` を併用したコマンドには引き続き新着本文を渡し、`CommandResponse::SaveChannel((data, SavedReply::Text(text)))` で記録を更新できます。
- 同じ権限のコマンドから `ctx.watch_messages(None)?` で現在の状態を取得し、`ctx.watch_messages(Some(false))?` で停止します。プラグインの無効化・更新でも停止します。
- メンション購読や VC の開始には別のコマンドを使ってください。チャンネルの履歴や添付は渡りません。本文の検知に伴う保存や外部 API の利用には、それぞれ該当する権限が必要です。

### 設定フォーム

プラグイン直下に [config.yaml](../plugins/hello/config.yaml) を置きます。ブロック形式のマップと固定長リストを扱い、入れ子のキーは `services.0.name` のように参照します。キーの直前に説明や制約を書きます。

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

整数と小数は既定値の型で区別します。正規表現は Rust の `regex` で照合します。通常設定は `ctx: &nelfie_sdk::Context` を受け取って `ctx.setting("greeting")?` で読み取れます。任意の文字列を空欄にして保存すると、`ctx.setting` は空文字列を返します。必須設定が不足していると有効化できません。保存時に対象プラグインの旧実行を失効させ、次の呼び出しから新設定を使います。

Secret の既定値は空文字です。保存後は設定済みかどうかだけが画面に返り、空欄のまま保存すれば値を保持します。Secret は Core が暗号化して保存し、Wasm には渡しません。任意の外部 HTTP 認証への利用は未実装です。

### 埋め込みで返信する

コマンド・ボタン・フォームのテキスト応答は、Core が Discord の埋め込みに整えます。タイトルや項目を指定するには `Embed` を返します。追加の送信権限は不要です。メンションへの通常の会話文と添付ファイルはそのまま送信します。

```rust
use nelfie_sdk::Embed;

/// 読み上げ設定を表示します。
#[command]
fn sound() -> Embed {
    Embed::new("Voice Settings")
        .description("このサーバーで使用中の設定です。")
        .field("Sample Rate", "48 kHz", true)
        .field("Channels", "ステレオ", true)
        .color(0x5865f2)
}
```

`.field` の第 3 引数は横並びの指定です。`.button(Button::new(...))` も使えます。タイトルは必須で最大 256 文字、説明は最大 4,096 文字、項目は最大 25 件です。項目名は最大 256 文字、値は最大 1,024 文字、全体で最大 6,000 文字です。CLI と Web UI の試行画面ではテキストで内容を確認できます。

### システム通知と会話の表示を指定する

公式プラグインでは、通知の見出しと埋め込みの項目名を英語に統一し、説明や操作案内は日本語で書きます。

Discord のコマンドでテキストを返す前に、次のどちらかを 1 回だけ指定できます。指定する文は改行や制御文字を含まない 1〜160 文字です。長さは UTF-16 のコード単位で数えます。

- `ctx.notice("Dictionary Updated")?` はシステム通知の見出しを指定します。公開のコマンド応答が送信に成功すると、読み上げが有効な VC に見出しだけが届きます。独自の `Embed` を返す場合はタイトルと一致させてください。見出しに個人設定や秘密情報を含めないでください。
- `ctx.subtext("model: gpt-6-luna time: 842 ms")?` は会話の本文を通常のメッセージとして送り、末尾に小さな補足を加えます。添付の説明とメンションへの回答でも使えます。

VC 接続時に `ctx.listen(announcements, replies)` を返します。第 1 引数は入退室とシステム通知（`discord.voice.announcements` が必要）、第 2 引数は Bot 自身の公開返信です。対象の通知と権限は [VC 接続と個人設定](plugin-resources.md#vc-接続と個人設定) を参照してください。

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

### ボタンで共有データを更新する

[投票・抽選・出欠確認](community.md) のようにチャンネル全員で使う操作では、コマンドとボタンのそれぞれに必要な権限を宣言します。

- `#[button(id = "poll.vote.v1", uses = "storage.channel", uses = "discord.actor")]` では、ボタンを発行したチャンネルの `ctx.channel` と、押した本人の `ctx.actor_id()?` を利用できます。フォームにも同じ 2 つの権限を指定できます。親コマンドの権限は継承しません。
- `ctx.actor_id()?` は Discord で `Some(UserId)`、Web UI と CLI で `None` を返します。Discord のプロフィールやほかのメンバーの情報は含みません。
- `Embed::save_channel(value)` はチャンネル記録と応答用ボタンをまとめて保存します。ボタンを発行できなければ記録も変更しません。ボタンと共有する記録は同じチャンネル・導入先の中で順番に処理します。
- 期限より早く受付を終了できる場合は、[募集ごとの ID](../crates/community/src/lib.rs) をボタンの状態に入れ、現行の募集と一致するか検証してください。[投票の実装](../plugins/poll/src/lib.rs) が参考になります。

## プラグインを別のリポジトリに移す

独立したリポジトリに移す場合は `Cargo.toml` の SDK 依存を Git 参照に変更します。`[lib]` の `crate-type = ["cdylib"]` は残してください。

```toml
[dependencies]
nelfie-sdk = { git = "https://github.com/371tti/Nelfie.git", branch = "v0.3" }
```

SDK を固定する場合は `branch` を `rev` に変更してコミット ID を指定します。

外部ディレクトリで CLI を使うには、Nelfie のルートで `cargo build --locked --bin nelfie` を実行し、`target/debug` を PATH に追加してから、`cargo plugin` の代わりに `nelfie` を使います。ワークスペース外で `nelfie new` を使う場合はローカル SDK への絶対パスが生成されます。

## 導入済みプラグインの更新

Guild 管理で対象のプラグインを開き、「更新を確認」を選びます。現在と同じレジストリ・同じ公開者の審査済みパッケージから、登録済みの提供元を維持できる組み合わせを探します。必須 API の変更で提供元や呼び出し元の更新も必要なら、最大 8 件までまとめて確認できます。別の提供元の選択や新しい依存先のインストールは自動で行いません。

追加の権限、提供元、引き継げない設定を確認してから確定します。設定と有効状態を引き継ぎ、必須 API や設定の検証で失敗したら、どのプラグインも更新しません。任意 API とチャンネルの購読は改めて許可したものだけを引き継ぎます。提供元の ZIP が変わる任意 API は更新後に選び直してください。

## 公開と更新

[公式ドメイン](servers.md#公式ドメイン)では Web UI の `https://nelfie.371tti.net/registry` から公開します。CLI では `--registry https://nelfie-plugin.371tti.net` を指定します。セルフホストでは利用するレジストリの URL を指定してください。

1. `Cargo.toml` の `name` は小文字の英字、数字、ハイフン、アンダースコアで 1〜64 文字にします。登録済みの ID を別の公開者が取得することはできません。
2. GitHub にソースを用意し、`description` に用途と必要な設定を書きます。Secret やビルド環境固有のパスを含めないでください。
3. **パッケージレジストリ → プラグインを公開** で ZIP を選び、GitHub のリポジトリ URL と説明を確認して公開します。公開直後のバージョンは「未審査も表示」で探せます。
4. 更新は同じ公開者で `version` を上げ、再ビルドして公開します。配布済みの ZIP は置換できません。審査は新しい ZIP ごとに行います。評価はプラグイン ID ごとに引き継がれます。

CLI で公開する場合は、[公開トークンの発行と起動例](servers.md#パッケージレジストリ)を参照してください。CLI の公開者 ID と Discord のアカウントは別の公開者として扱われます。

## SDK の型を手元で調べる

Nelfie のルートで `cargo doc --locked -p nelfie-sdk --no-deps --open` を実行します。[SDK ソース](../crates/sdk/src/lib.rs)と[マクロの実装](../crates/macros/src/lib.rs)も参照できます。

## Discord の投稿とファイルの受け渡し

[Quote](../plugins/quote/src/lib.rs) は投稿を読み、アバターと JSON を [Typst](../plugins/typst/src/lib.rs) に渡す実装例です。各ハンドラーの `uses` で使う権限を個別に宣言します。

| 権限 | SDK | 取得範囲 |
|---|---|---|
| `discord.message.menu` | ルートコマンドの必須文字列引数 `message_id` | Discord のメッセージメニューで選択した ID。ほかの引数は任意にする |
| `discord.message` | `ctx.discord_message(id, Avatar::Grayscale)?` | 実行チャンネルの指定投稿と発言者 |
| `discord.message` | `ctx.discord_messages(&ids, Avatar::Grayscale)?` | 同じチャンネルの重複しない投稿1〜6件を時系列で取得。一括取得は1回まで |
| `discord.profile` | `ctx.discord_profile(id, Avatar::Color)?` | 現在の Guild のメンバー名とアイコン。名前だけなら `Avatar::None` |
| `discord.files` | `ctx.uploads(true)?` | 呼び出し元・返信元の添付。false なら画像入力用の PNG、JPEG、WebP を除く |
| `files.exchange` | `put_file`、`read_file`、`file_ref`、`export_file` | 作成・受領したバイナリの読み書きと添付 |

```rust
// #[requires(api = "typst/document@2", file = "render")]
// uses = "files.exchange", uses = "typst/document@2.render"
let file = ctx.put_file("data.txt", "text/plain", "こんにちは".as_bytes())?;
ctx.call("typst/document@2.render", &serde_json::json!({
    "source": "#text(read(\"data.txt\"))",
    "files": [{"path":"data.txt","file":file}]
}))
```

受け手は JSON Schema の文字列に `"format":"nelfie-file"` を付けます。画像専用の入力は `nelfie-image` です。`properties` と `items` の入れ子にも対応します。参照は指定した引数を受け取った呼び出し先だけに渡ります。`ctx.read_file(&id)?` がバイト列を返します。戻り値は `output = "file"` とし、`ctx.export_file(&id)` で返します。呼び出し側は `ApiOutput::Attachment` を `ctx.file_ref(&file)?` で再利用できます。

ファイルは1件4 MiB、実行ごとに16件・合計16 MiB、読み取り16回まで。一般ファイルの参照は実行終了時に失効します。画像の会話履歴は従来の期限に従います。Typst へ送る際は Core が参照を解決し、[CBOR の文書](../services/render/typst/README.md)に変換します。署名付き URL の取得には別途 `discord.attachments.urls` が必要です。

## 添付画像の再描画

[Quote の実装](../plugins/quote/src/lib.rs)では、同じプラグインの PNG を返す API に対して次の操作を登録します。

```rust
ctx.redraw_select_for_everyone("背景", "quote/card@5.render", "background", &card)?;
ctx.redraw_select_for_everyone("フォント", "quote/card@5.render", "font", &card)?;
ctx.redraw_select_for_everyone("アイコン", "quote/card@5.render", "icon", &card)?;
```

ボタンには変更後の入力、選択メニューには現在の入力と変更するフィールド名を指定します。選択肢は入力スキーマの文字列 `enum` から取得します（1〜25件）。操作の状態には投稿 ID や設定値を渡します。実行中のファイル参照は次の呼び出しに持ち越せません。

`redraw_select_for_everyone` は元のチャンネルの全員が操作できます。`redraw_select` と `redraw_button` は依頼者専用です。同じ画像の操作はすべて同じ公開範囲にしてください。

Chat が最終回答に選んだ画像にも操作が付きます。Core が操作した人の権限で API を再実行し、該当する添付だけを置き換えます。元の生成から5分で失効します。再描画を繰り返しても期限は延びません。

編集可能な PNG を返すコマンドと提供 API が `storage.channel` を宣言すると、メニュー設定後に `ctx.append_on_create(&entry, 100)?` で作成履歴を1件指定できます。Core は最終応答の確定時に、その画像を提供したプラグインの `ctx.channel` を JSON 配列として読み、新しい項目を先頭に追加して指定件数まで残します。保存先が未作成なら空の配列から開始します。既存の記録が配列以外の場合や保存容量を超える場合は、応答全体の確定に失敗します。

指定は1実行に1回です。画像を破棄した場合やメニューから再描画した場合は追加しません。確定は Discord への送信前なので、送信が失敗しても記録は残る場合があります。
