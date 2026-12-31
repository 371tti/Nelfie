# プラグイン間 API

一つの操作を一度だけ定義し、使う側が接続方法を選びます。例えば `typst/document@2.render` を、帳票プラグインは必須の描画機能として、Chat は会話で選べる任意の機能として使えます。どちらも同じ Wasm の関数に同じ JSON を渡し、同じファイルを受け取ります。

| | 必須 API | 任意 API |
|---|---|---|
| 作者が指定するもの | `#[requires]` で操作と戻り値、`uses` で使える関数を指定 | 呼び出し元のコマンドに `uses = "api.optional"` |
| 管理者が選ぶもの | API ごとに条件を満たす提供元を一つ | 呼び出し元ごとに個別の操作を 0〜32 件 |
| 実行時 | 宣言した ID を指定 | `ctx.apis()?` で許可済みの操作を取得 |
| 呼び出し | `ctx.call`、`ctx.json`、`ctx.attachment` | 左と同じ |
| 提供元が停止 | 依存しているプラグイン全体を停止。復旧後は手動で再開 | 操作が候補から外れる。実行中の呼び出しは中断 |
| 例 | `voice-channel` から音声合成を呼ぶ | [Chat が描画や時刻取得をツールとして提示する](tools.md) |

## 名前と入出力の一意性

`typst/document@2.render` の各部分は、定義の所有者 `typst`、API 名 `document`、メジャーバージョン `2`、操作名 `render` です。Discord の登録名やパッケージのバージョンは、操作 ID に影響しません。短い名前だけでの探索や、同名の別実装への自動切り替えは行いません。

| 変更 | 扱い |
|---|---|
| `typst/document@2.render` と `tex/math@1.render` | 別の操作として同時に利用可能 |
| 説明文や内部実装を変更する | 同じ ID で新しいパッケージを公開可能 |
| 新しい操作を追加する | 同じメジャーバージョンに追加可能。既存の許可は新操作に及ばない |
| 引数の型、範囲、必須指定、返す JSON の型や形式を変える | 同じ ID での公開を拒否。`typst/document@3.render` のように新しい ID を使う。新旧の併存も可能 |
| 別のプラグインが既存の API を実装する | 自分の ID で公開し、`implements` で既存の API を参照。入出力の一致と管理者による選択が必要 |

レジストリは最初にプラグイン ID を取得した公開者だけに、その名前空間での定義を許可します。元の定義を含むパッケージを先に公開してください。必須依存と互換実装は既存の操作を参照します。公開時、レジストリ起動時、Bot が一覧を受信したときに全バージョンを照合します。競合した公開は HTTP 409 で拒否します。

判定対象は入力の JSON Schema、戻り値の種類（JSON またはファイル）、JSON の場合は出力の JSON Schema です。スキーマは JSON 値の構造で比較します。オブジェクトのキー順や空白は自由です。配列の順序やスキーマ内の注釈まで変えると別定義と判定します。ファイルの MIME 型や処理の意味までは比較しません。型が同じでも意味を変える場合は新しいメジャーバージョンにしてください。

ローカル ZIP では、更新前後と同じ Guild 内にある各実装の定義を比較できます。元の定義が手元にない互換実装を単独で読み込む場合、レジストリ全体の履歴や公開者までは検証できません。

## 公開する

コマンドの処理を共有する場合は `api` を付けます。SDK が型・範囲・選択肢・必須指定から入力スキーマを生成します。文字列を返すコマンドでは結果は JSON 文字列です。[Typst](../plugins/typst/src/lib.rs) のようにファイルを返す場合は `output = "file"` を指定します。

```rust
// プラグイン ID は math
#[nelfie_sdk::plugin]
mod commands {
    /// 整数を 2 倍にします。
    #[command(api = "math/integer@1.double", discoverable)]
    fn double(#[arg("整数", min = 1)] n: i64) -> String {
        (n * 2).to_string()
    }
}
```

### Rust の型から JSON API を作る

API だけを公開する場合は `#[provide]` に操作 ID を指定します。`parameters`、`result`、`output` を省略すると、SDK が関数の入力型と戻り値から JSON Schema を生成します。入力はオブジェクト型にします。入力には `Deserialize`、出力には `Serialize`、両方に `JsonSchema` が必要です。[Dice](../plugins/dice/src/lib.rs) のように範囲制約やフィールドの説明も記述できます。

```toml
# Cargo.toml の [dependencies] に追加
serde = { version = "1", features = ["derive"] }
schemars = "1.2"
```

```rust
#[nelfie_sdk::plugin]
mod api {
    #[derive(serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct Number {
        /// 計算する整数
        #[schemars(range(min = 1, max = 1000))]
        n: i64,
    }

    /// 整数を 2 倍にして数値で返します。
    #[provide(path = "math/integer@2.double", discoverable)]
    fn double(_: &nelfie_sdk::Context, input: Number) -> Result<i64, String> {
        Ok(input.n * 2)
    }
}
```

### スキーマを明示する

手書きの JSON Schema を使う場合、関数は `Result<ApiOutput, String>` を返します。入力の既定値は空のオブジェクトです。以下は型から生成する例とは別の定義です。既存の操作を移行する際は `nelfie inspect` で比較し、差分があればメジャーバージョンを上げてください。ファイルを返す場合は [音声合成](../plugins/voicevox/src/lib.rs) のように `output = "file"` を指定します。

```rust
/// 整数を 2 倍にして数値で返します。
#[provide(
    path = "math/integer@3.double",
    discoverable,
    parameters = r#"{"type":"object","properties":{"n":{"type":"integer","minimum":1,"maximum":1000}},"required":["n"],"additionalProperties":false}"#,
    result = r#"{"type":"integer"}"#
)]
fn double_number(_: &nelfie_sdk::Context, input: std::collections::BTreeMap<String, i64>)
    -> Result<nelfie_sdk::ApiOutput, String>
{
    nelfie_sdk::json_output(&(input["n"] * 2))
}
```

`discoverable` は任意 API の選択肢に加える指定です。既定では必須の接続先にしか使えません。任意利用を許可するかは Guild 管理者が操作ごとに選びます。

### 提供元のチャンネル記録を読み取る

`#[provide(path = "senryu/history@1.list", discoverable, uses = "storage.channel")]` のように宣言すると、SDK は提供元自身が保存したチャンネル記録を `ctx.channel` に渡します。Discord で呼び出しを開始した Guild とチャンネルに固定され、提供関数から記録全体の上書きはできません。編集可能な PNG には[作成時の追記](sdk.md#添付画像の再描画)を指定できます。Web 試行と補完からは参照できません。SDK による記録の読み取りは API 呼び出し枠を1回使います。

[川柳・回文の例](kotoba.md#chat-から記録を振り返る)では提供元が記録を絞り込み、呼び出し元に渡す項目を決めています。公開するデータの範囲を操作の説明に明記してください。

### 画像を引数で受け取る

[Expressions](../plugins/expressions/src/lib.rs) と同じく、入力スキーマのトップレベルの `image` を `{"type":"string","format":"nelfie-image"}` と宣言する。Chat は質問ごとに添付・生成画像に短いラベルを付け、モデルが選んだラベルを呼び出し時だけ画像参照に変換する。Chat 以外の呼び出し元は、`discord.context` で受け取った参照や `ctx.image_ref(&file)?` で得た参照を渡せる。

提供元が `discord.expressions.prepare` を宣言して `ctx.call` に `image`、`kind`（`emoji` または `sticker`）、`name`、`crop`（真偽値）を渡すと、Core が選択された 1 枚を変換し、添付ファイルを返す。絵文字化のために署名付き URL をプラグインに渡す必要はない。推論に URL を使う場合は [専用権限](sdk.md) を宣言する。最終返信に添付した変換結果だけに[登録ボタン](tools.md#絵文字スタンプを作る)が付く。

## 利用する

接続先が必須なら、利用する操作を宣言します。同じプラグインの他のコマンドには権限が広がりません。提供元を固定する場合は `#[requires]` に `plugin = "math", version = "^1"` も指定します。

```rust
#[nelfie_sdk::plugin]
#[requires(api = "math/integer@1", json = "double")]
mod commands {
    use nelfie_sdk::Context;
    use std::collections::BTreeMap;

    /// 計算結果を表示します。
    #[command(uses = "math/integer@1.double")]
    fn calculate(ctx: &Context) -> Result<String, String> {
        ctx.json("math/integer@1.double", &BTreeMap::from([("n", 21)]))
    }
}
```

操作 ID が分かっている場合は `ctx.api(id)?` で、実行中のハンドラーに許可された必須・任意 API の定義を取得できます。未宣言・未許可の操作や停止した任意 API は `None` です。互換提供元を選んでも `api.name` はそのまま呼び出しに使えます。任意 API 全体を列挙する場合は `ctx.apis()?` を使います。どちらも `name`、`description`、`parameters`、`output`（`ApiKind::Json` または `ApiKind::File`）、`result` を返します。

```rust
/// 許可されていれば計算します。
#[command(uses = "api.optional")]
fn calculate(ctx: &nelfie_sdk::Context) -> Result<String, String> {
    let Some(api) = ctx.api("math/integer@1.double")? else {
        return Ok("計算機能は無効です。".into());
    };
    ctx.json(&api.name, &std::collections::BTreeMap::from([("n", 21)]))
}
```

## 実行と許可

- 任意 API は管理画面の **任意 API の許可を変更** から選びます。初期状態は未許可です。許可は Guild、利用側、操作 ID、提供元 ZIP のダイジェストに紐づきます。提供元を更新・削除すると許可が消えます。
- Core は一覧取得時と実行時に提供元の有効状態、許可、循環を調べます。ID を直接指定しても許可を省略できません。必須操作は任意の候補から除きます。
- 入力を検証してから提供元の Wasm を起動し、戻り値を検証してから利用側に渡します。提供元には自身の設定と操作ごとの権限を渡します。Discord への返信は元のコマンドが担当します。
- 任意 API を利用できるのは許可を宣言したコマンドです。補完中は任意 API の定義と一覧を取得できます。提供関数から別の必須 API を使う場合は通常の `requires` と `uses` を宣言してください。一覧は 32 KiB、任意呼び出しは 8 回までです。個別の定義取得、一覧取得、API 実行は[呼び出し回数の上限](plugin-resources.md)を共有します。

[結合テスト](../tests/dependencies.rs)は AI・Discord・外部サービスを使わず、計算 API を必須・任意の両方から呼び、入力・出力の不一致、許可の欠落、提供元の停止を検証します。

## 参考にした設計

[Backstage の Utility APIs](https://backstage.io/docs/api/utility-apis/) から API の参照と実装を分ける考え方、[OSGi の Service Layer](https://docs.osgi.org/specification/osgi.core/8.0.0/framework.service.html) から提供元の稼働状態に応じて利用可能な操作を取得する仕組みを取り入れました。[WIT のパッケージとインターフェース](https://component-model.bytecodealliance.org/design/wit.html) を参考に操作名を修飾し、[Confluent の互換性検査](https://docs.confluent.io/platform/current/schema-registry/fundamentals/schema-evolution.html) を参考に全公開履歴と照合します。Nelfie では同じ操作 ID の入出力を固定することで、互換性の推測を省いています。
