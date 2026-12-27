# Nelfie プラグイン SDK

Nelfie v0.3.0 は Rust SDK と WIT の 0.7.0 を使います。プラグインの ID とバージョンは Cargo、コマンドと API は Rust、管理画面に出す設定は `config.yaml` で定義します。

## 最初のプラグインを試す

Rust stable と Git を用意します。以下の例では `Nelfie` と同じ階層に `greeting-demo` を作ります。手元で試す間は Discord のアカウントも Bot トークンも不要です。

```sh
git clone --branch v0.3.0 https://github.com/371tti/Nelfie.git
cd Nelfie
rustup target add wasm32-unknown-unknown
cargo build --locked --bin nelfie
export PATH="$PWD/target/debug:$PATH"
nelfie new ../greeting-demo
cd ../greeting-demo
nelfie run /hello name:そら
```

「こんにちは、そらさん！」が返れば準備完了です。`nelfie new` が作る `Cargo.toml` は開発中の SDK を絶対パスで参照します。別の環境でもビルドできるよう、ソースを公開する際は、その依存を次のように変更できます。

```toml
[dependencies]
nelfie-sdk = { git = "https://github.com/371tti/Nelfie.git", branch = "v0.3.0" }
```

リリースごとに使う SDK を固定するには `branch` の代わりに `rev` にコミット ID を指定します。`[lib]` の `crate-type = ["cdylib"]` は残してください。

## 設定とコマンドを追加する

プラグイン直下に `config.yaml` を作ります。説明と制約は対象のキーの直前に書きます。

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
nelfie run /hello say name:そら polite:false --set greeting:おはよう
nelfie build
nelfie inspect dist/greeting-demo-0.1.0.zip
nelfie run --package dist/greeting-demo-0.1.0.zip /hello say name:そら
```

最初は「おはよう、そら！」、最後は「こんにちは、そらさん！」です。`inspect` で ID・バージョン・権限・API・設定が想定どおりか確認してください。ZIP には `manifest.json` と `plugin.wasm`、設定があれば `config.yaml` が入ります。手でマニフェストを書き換えると Wasm 内の定義と一致せず、導入が拒否されます。

管理画面も試す場合は `nelfie serve --guild 101 --allow-local` を起動します。ターミナルに表示された専用 URL でログインし、**Guild 管理 → ZIP から導入 → 管理** と進みます。有効化してコマンドを実行し、設定の保存後にもう一度試してください。ローカルの ZIP 導入とレジストリへの公開は別の操作です。

## 目的別リファレンス

| やりたいこと | 使う API | 動作例 |
|---|---|---|
| 複数のコマンドを登録する | `#[command]`、`path = "ルート グループ サブコマンド"` | [Quiz](../plugins/quiz/src/lib.rs) |
| 数値・文字数を制限する | `min`、`max`、`min_length`、`max_length` | [引数と補完](../README.md#プラグインを書く) |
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

## 公開と更新

1. `Cargo.toml` の `name` は小文字の英字、数字、ハイフン、アンダースコアで 1〜64 文字にします。登録済みの ID を別の公開者が取得することはできません。
2. GitHub にソースを用意し、`description` に用途と必要な設定を書きます。Secret やビルド環境固有のパスを含めないでください。
3. **パッケージレジストリ → プラグインを公開** で ZIP を選び、GitHub のリポジトリ URL と説明を確認して公開します。公開直後のバージョンは「未審査も表示」で探せます。
4. 更新は同じ公開者で `version` を上げ、再ビルドして公開します。配布済みの ZIP は置換できません。審査は新しい ZIP ごとに行います。評価はプラグイン ID ごとに引き継がれます。

CLI で公開する場合は、[公開トークンの発行と起動例](servers.md#パッケージレジストリ)を参照してください。CLI の公開者 ID と Discord のアカウントは別の公開者として扱われます。

## SDK の型を手元で調べる

Nelfie のルートで `cargo doc --locked -p nelfie-sdk --no-deps --open` を実行します。[SDK ソース](../crates/sdk/src/lib.rs)と[マクロの実装](../crates/macros/src/lib.rs)も参照できます。
