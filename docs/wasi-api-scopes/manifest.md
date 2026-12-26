# Plugin Manifestとパッケージ

## 形式

単体のWASM Component、またはルートにWASM Componentを1つ置いたZIPを受け付けます。追加ファイルはZIPの `files/` に置きます。絶対パス、親ディレクトリ参照、シンボリックリンク、正規化後に衝突するパスを拒否します。追加ファイルはPlugin専用の読取専用 `/package` として提供します。Plugin固有の秘密値もここへ同封し、他のPluginやホストの環境変数からは読めません。

ManifestはComponentの `nelfie:manifest` Custom Sectionに1件のUTF-8 YAMLを埋め込みます。`manifest_version: 1` を指定し、未知の項目、重複キー、型の不一致を拒否します。パッケージは圧縮前後とも最大64 MiB、ZIPは1,024エントリ、Manifestは64 KiBが上限です。

| 項目 | 形式と用途 |
|---|---|
| `plugin.id` | 英小文字から始まるkebab-case。英小文字・数字をハイフン1つで区切れます |
| `plugin.version` | SemVer文字列 |
| `plugin.name` | Pluginの表示名 |
| `plugin.summary` | 任意。Plugin一覧に表示する1行の機能要約。180文字以内 |
| `plugin.description` | 任意。Pluginが提供する機能の詳しい説明。複数行のプレーンテキストで1,800文字以内 |
| `plugin.help` | 任意。基本的な使い方・必要な設定・制約。複数行のプレーンテキストで1,800文字以内 |
| `use` | 具体Scopeまたは末尾 `.*` の配列 |
| `http-origins` | 任意。`core.wasi.http.client.send`を使うPluginが承認を求めるHTTP(S)接続先の配列 |
| `provide` | 提供する具体Extension Scopeの配列 |
| `command` | Coreが登録・配送するSlash Command定義。1 Pluginにつき1つで、Root名は `plugin.id` |
| `tools` | `extension.lm.tool.*` を提供する場合のTool名の配列 |
| `custom_contracts` | 独自API Scopeをキーにした契約のマップ。契約ごとに `version`、`request`、`response` が必須 |

`use`、`http-origins`、`provide` の省略時は空配列です。`http-origins`はHTTP(S)接続先のOrigin部分（scheme・host・port）を正規表記で列挙し、Path・Query・Fragment・認証情報は受け付けません。重複接続先とHTTP Scope未宣言の接続先も拒否します。既存Packageの互換性のため省略できますが、未宣言の場合はHTTP(S)接続先を承認できません。HTTP Scopeの承認ButtonはManifestに列挙した接続先だけをGrantへ登録します。提供APIと対応する契約・Component Exportも検証します。標準APIの具体名はCatalogと一致させます。提供元が未導入の独自Scopeは `use` に記述できますが、その登録と承認が済むまで呼び出せません。Channelや利用者など実行時の値はManifestに含めず、Coreが管理するGuild設定・Grant・Bindingから確定します。`description` はインストール時とPlugin情報に表示します。

`summary` は `/plugin list` の各Pluginカードに表示し、`description` と `help` は `/plugin detail` で別の領域に表示します。3項目は既存Packageとの互換性のため省略できます。省略時は一覧に`description`の先頭行を使い、詳細・Helpには登録がないことを表示します。

Commandを持つPluginは、Manifestの `command` にPrimary Slash Commandの定義を1つだけ記述します。Root名を独立して指定したり、同じPluginから複数のRootを登録したりはできません。複数操作はRootの `subcommands` に定義します。`path` は `["ask"]` のような1要素か `["model", "set"]` の2要素で、後者はPrimary Root配下にGroupとSubcommandを作ります。2要素PathのGroupは`groups`に名前と説明を一度だけ記述します。`arguments` と `subcommands` はどちらか一方を使います。Root、Group、Subcommand、引数の説明は各レベルでDiscord登録へ渡します。

引数には固定`choices`または動的な`autocomplete: true`を指定できます。固定Choiceは名前と、引数型に合うText / Integer / Number値を持ちます。動的補完はText / Integer / Numberだけに対応し、Pluginは`command-autocomplete-service`をexportします。固定Choiceと動的補完は同じ引数で併用できません。Group説明の不足、未使用Group、重複Path、Discordの選択肢・説明上限をパッケージ検証で拒否します。Rootの導出とmainからのCommand移行一覧は[Command・Event機能一覧](main-command-event-inventory.md#command登録ルール)を参照してください。

## LM Chat Pluginの例

~~~yaml
manifest_version: 1
plugin:
  id: lm-chat
  version: "1.0.0"
  name: Nelfie LM Chat
  description: |-
    他のPluginにLMの会話セッションを提供します。
    ギルドで選んだProviderと、許可されたToolを使って応答します。
use:
  - core.wasi.clocks.monotonic-clock.now
  - extension.lm.provider.list-models
  - extension.lm.provider.generate
  - extension.lm.tool.list
  - extension.lm.tool.invoke
provide:
  - extension.lm.chat.session.create
  - extension.lm.chat.session.fork
  - extension.lm.chat.session.run-turn
  - extension.lm.chat.session.cancel-turn
  - extension.lm.chat.session.close
~~~

Discordに連携するLM Chat実装は、イベント購読、メッセージ読取、送信など必要な具体Scopeを追加します。独立したセッションだけを提供する場合、LM Chatの各操作と選択したProvider・Toolを組み合わせて動作します。

## 推論Providerの例

~~~yaml
manifest_version: 1
plugin:
  id: openai-provider
  version: "1.0.0"
  name: OpenAI Provider
  description: OpenAIのチャットをProvider APIで提供します。
use:
  - core.plugin.config.get
  - core.wasi.http.client.send
  - core.wasi.http.types.*
provide:
  - extension.lm.provider.list-models
  - extension.lm.provider.generate
  - extension.lm.provider.image.generate
~~~

API KeyはZIP内の `files/secrets/openai_api_key` から読み取ります。Base URLと利用モデル一覧はGuildごとのPlugin設定から読み取り、`list-models` は設定済みモデルを返します。推論にはOpenAI Responses API、画像生成にはImages APIを使用します。HTTP送信はManifestの`http-origins`に列挙した接続先だけを使い、Bot管理者の承認を受けます。HTTPの型操作は自動Grantです。API Keyをログや応答へ出さず、Responses APIには `store: false` を指定します。

`openai-provider`はBase URLをGuildごとに設定できますが、接続できるHTTP(S)接続先はManifestの`http-origins`に宣言されたものに限られます。別の互換APIを使う場合は、その接続先を宣言したPackageを用意し、Bot管理者の承認を受けてください。

設定例:

~~~json
{
  "base_url": "https://api.openai.com/v1",
  "models": [
    {
      "id": "your-text-model-id",
      "name": "Your text model",
      "image_input": true,
      "file_input": true,
      "tools": true,
      "structured_output": true,
      "image_generation": false,
      "rate_cost": 1
    },
    {
      "id": "your-image-model-id",
      "image_generation": true
    }
  ]
}
~~~

`openai-provider` を配布するZIPには、次のPlugin専用ファイルを含めます。

~~~text
openai-provider.wasm
files/secrets/openai_api_key
~~~

API KeyをManifest、Plugin設定、ホスト環境変数としてRuntimeへ渡しません。SDKは `plugins/openai-provider/files/` 以下をZIPへ含めます。

`chat` PluginはGuildごとのPlugin設定から任意の会話指示を読み込みます。設定は会話Sessionの作成時に適用されます。

~~~json
{
  "system_prompt": "日本語で簡潔に回答してください。"
}
~~~

OpenAI Providerの各Model設定では、`rate_cost` にRate消費単位を指定します。省略時は `1` です。`chat` がUser Rateを適用するとき、この値を利用します。

`voice-channel` のPlugin設定は任意です。設定を省略するか空Objectにすると、GuildごとにローカルEngine `http://127.0.0.1:50021` と話者Style ID `2` を使います。必要なら接続先と話者IDを指定します。話者IDはEngineの`/speakers`で利用可能な値を選びます。

~~~json
{
  "speaker": 2
}
~~~

HTTP送信にはBot管理者が `http://127.0.0.1:50021` 接続先を承認し、Guild管理者がVC状態取得・接続・音声送信・退出Scopeを承認する必要があります。

## 独自APIの例

~~~yaml
manifest_version: 1
plugin:
  id: weather
  version: "1.0.0"
  name: Weather
provide:
  - extension.custom.weather.forecast.get
custom_contracts:
  extension.custom.weather.forecast.get:
    version: "1.0.0"
    request: 'request = { city: tstr }'
    response: 'response = { description: tstr }'
~~~

Rust callers can declare a `dynamic_api!` client with the Scope and contract Version as literals, then pass typed request and response values. The SDK handles CBOR conversion; Core continues to enforce the Manifest declaration, Grant, provider ownership, Version, and CDDL.

## Identityと更新

- Identityは `plugin.id + plugin.version + WASM全体のSHA-256` です。Manifestの説明文だけを変更したWASMも別Hashになります。
- `files/` とZIP全体はWASM Hashの対象外です。同一Hashの再アップロードはカスタムファイル一式の置換として扱い、GrantやBindingは保持します。Guildごとに同じPlugin IDは1つだけ導入できます。新Hashへ更新する場合は旧Pluginを先にアンインストールし、新しいIdentityへScopeを再承認します。
- SHA-256はバイナリを識別します。初版の登録時にPlugin発行者の署名は検証しません。導入およびBindingの変更は管理者が対象Identityを選びます。アンインストール時にPlugin・設定・Grant・KV・同梱ファイル・専用Roleを削除します。
- Plugin自身が使う保護情報の保管方法はPluginが選びます。パッケージのカスタムファイルは通常の配布ファイルです。Guild内の永続化にはKVを組み合わせられます。

## Plugin SDK

Workspace内のPluginは次のコマンドでRelease WASM ComponentとZIPを作れます。

~~~sh
cargo run --locked --package nelfie-plugin-sdk -- build plugins/chat
~~~

出力先はPluginの `dist/` です。`--output <directory>` で変更できます。SDKは `manifest.yaml` をComponentの `nelfie:manifest` Sectionに埋め込み、WASMとZIPを生成します。ZIPにはルートのWASM Componentを1つと、任意の `files/` 以下の通常ファイルを含めます。シンボリックリンクと64 MiBを超える配布物は拒否します。導入時はCoreのPackage LoaderがManifest・WIT・ZIPを検証します。

同じPackageはRust Libraryとしても使えます。Pluginの`Cargo.toml`から`default-features = false`で依存すると配布ビルダーを含めず、WIT生成型をSDKのCommand・Args・Choiceヘルパーへ接続できます。

~~~rust
nelfie_plugin_sdk::command_api!(
    discord_types
);

let command = nelfie_plugin_sdk::Command::new(&event);
let message = command.args().required_text("message")?;
let choice = nelfie_plugin_sdk::text_choice("Model A", "model-a");
let completion = nelfie_plugin_sdk::Autocomplete::new(&autocomplete_event);
let query = completion.query();
let choices = completion.choices(); // focused option type is checked by the builder
~~~

`Command`はRoot・Path・Guild・Channel・User・管理者状態と引数をまとめ、`is_path`でSubcommandを判定します。`Args`は重複・不明引数を検証し、Text、Integer、Number、Boolean、User、Channel、Role、Attachmentを型付きで取り出します。`Autocomplete`はFocused Option名・型・入力文字列・Command Contextをまとめます。`choices()`はFocused Optionと同じText / Integer / Number候補だけを保持し、25件を超えません。Descriptionsと固定Choiceは登録時にCoreが読むManifest metadataです。動的候補だけをRust Hookの戻り値として送ります。WITの型と所有権は変えず、Rust Pluginの反復するVariant処理をまとめます。

Platform KVにも、生成WIT bindingをRust向けに接続する共通APIがあります。

~~~rust
nelfie_plugin_sdk::storage_api!(
    Storage,
    storage_api_binding,
    nelfie::api::storage_kv,
    nelfie::api::common::CallError
);

let state = Storage::get_json_or_default::<State>("state").await?;
Storage::set_json("state", &state).await?;
Storage::update_json::<State, _>("state", 32, |state| {
    state.count += 1;
    Ok(())
})
.await?;
~~~

`Storage` はbyte読書き・削除・compare-exchangeに加えて、Serde JSON読書きとCAS retryをまとめます。`update_json`の更新Closureは競合時に再実行されるため、外部API呼出しなどの副作用を含めません。ほかのAPI群もWITの認可を維持したまま、同じ方針でSDKへまとめます。現在の監査・移行範囲は[実装計画S8-P16](implementation/implementation-plan.md#stage-8-mainline-feature-parity)に記録しています。

Plugin Configは型付きで読み込めます。Config型ごとの検証は各Pluginに残し、SDKはJSON復号とCall Errorへの変換を扱います。

~~~rust
nelfie_plugin_sdk::config_api!(
    PluginConfig,
    config_api_binding,
    nelfie::api::plugin_config,
    nelfie::api::common::CallError
);

let settings = PluginConfig::get::<Settings>().await?;
let optional = PluginConfig::get_or_default::<Settings>().await?;
~~~

`get_or_default`は未設定の空文字列または`{}`にだけ既定値を使います。その他の不正なJSONは`invalid-argument`として返します。生成WIT bindingの`raw`読取も使えるため、独自のデコード規則は保てます。

添付やProvider出力のBinary Streamは、byte上限・宣言length・完了Futureを共通helperで検証できます。

~~~rust
nelfie_plugin_sdk::binary_api!(
    read_binary,
    nelfie::api::common::Binary,
    nelfie::api::common::CallError
);

let data = read_binary(binary, 16 * 1024 * 1024).await?;
~~~

helperは宣言lengthが上限を超える場合にStreamを読む前に失敗し、実読取中も上限を強制します。完了Futureの失敗と宣言lengthの不一致も返し、早期終了時はWIT StreamをDropして取消を伝えます。Chat・Attachment Tools・OpenAI Providerが使います。

Cursorを使うCore / Provider APIには、上限・循環検査付きの共通ページング関数を使えます。全件が必要な場合は`collect_pages`、集計して保持量を抑える場合は`fold_pages`、最初の一致で止める場合は`find_page`を選びます。fetch closureはページ項目と次Cursorを返します。

~~~rust
let models = nelfie_plugin_sdk::collect_pages(512, 64, 100, |after, limit| async move {
    let page = lm_provider_catalog::list_models(after, limit).await?;
    Ok((page.models, page.next))
})
.await?;
~~~

これらの関数は上限超過とCursor循環を明示的な`PageError`で返します。SDKはAPIの呼出しエラーを握りつぶさず、`PageError::Fetch`で返します。Bot Health・Chat・LM Chatで使用しています。

LM ToolのJSON本文を型付きで取り出す場合は、添付ファイルを同時に保持する`ToolInput`を使えます。

~~~rust
nelfie_plugin_sdk::tool_value_api!(
    nelfie::api::lm_types::ToolValue,
    nelfie::api::common::File
);

let input = nelfie_plugin_sdk::ToolInput::<RenderInput, File>::decode(arguments)?;
let payload = nelfie_plugin_sdk::ToolInput {
    body: RenderOutput { status: "preview_ready" },
    attachments: files,
}
.encode::<nelfie::api::lm_types::ToolValue>()?;
~~~

`ToolInput::decode`は不正なJSONを明示的に返し、WITのFile所有権を`attachments`として維持します。SDKはTool固有の入力検証や権限判断を追加しません。Document Toolsが使用しています。

- [Scopeの宣言と承認](runtime.md#scopeと承認)
- [Command・Toolのメタデータ](plugin-api.md)
- [Lifecycle](runtime.md#lifecycleと資源上限)

## Discordからの管理

Coreの起動時にGlobal Slash Commandを `/plugin` のみに同期します。旧バージョンなどのGlobal Commandは一括で削除します。Guild内の `/plugin list`、`detail`、`status`、`settings`、`help` はEmbedで実行者だけに表示されます。

CoreがDiscord上で作成する案内・結果・エラーのメッセージは原則Embedです。Modal入力欄やAutocomplete候補などDiscordが専用形式を要求するUIと、Pluginが作成する応答本文はこの規則の対象外です。

- Bot管理者は導入先Guild内で `/plugin install` を実行し、ZIPを添付します。Guild IDは実行中のGuildから自動で決まります。`/plugin uninstall`、`approve`、`approve-http` もGuild内で実行でき、Guild ID引数は省略できます。Guild内では指定されたGuild IDが現在のGuildと異なる場合は拒否します。Bot DMではGuild IDを指定してください。Plugin ID・Guild ID・承認対象Scopeは動的Autocompleteに対応します。Bot管理者はDiscord Application Owner、Team Owner、全権限を持つTeam Admin、および `NELFIE_BOT_ADMIN_IDS` に列挙した追加User IDです。環境変数はDiscord User IDをカンマ区切りで指定します。
- Guild Scopeが必要な場合はGuild OwnerへEmbedのDMを送り、「承認」「拒否」Buttonで直接処理します。Bot ScopeもBot管理者へEmbedのDMを送り、Button操作時に権限を再検証してGrantへ反映します。HTTP(S)接続先はPlugin Manifestの`http-origins`から表示し、Bot管理者は接続先を入力せず承認か拒否を選びます。拒否はGrantを作らず、承認待ち状態を維持します。手動操作では `/plugin approve` のScopeに`*`ですべて、`prefix.*`でScope Prefixを指定できます。
- Bot管理者かつ対象GuildのAdministratorは、Guild内の `/plugin settings <plugin_id>` からPlugin専用RoleのCore対応Discord権限、Manifestに宣言されたHTTP(S)接続先のGrant、Guild / Bot承認Scopeを編集できます。各項目は1件ずつ改行で入力し、空欄はその項目を解除します。Plugin専用Roleへ`ADMINISTRATOR`は設定できません。RegistryはManifestにない接続先を拒否します。Scope / 接続先は一括保存し、Discord Role更新後に保存が失敗した場合はRole権限を元へ戻します。未宣言Scopeや手動承認できないScopeも拒否します。接続先はHTTPまたはHTTPSのscheme・host・portに制限されます。Discordの`/plugin approve-http`もManifestに宣言された接続先を承認します。
- Bot管理者はGuild内なら `/plugin uninstall` とPlugin IDを指定し、Bot DMならGuild IDとPlugin IDを指定します。Plugin IDとBot DMで使うGuild IDはAutocompleteから選べます。Pluginの設定・Grant・KV・Roleを削除し、Coreが対象GuildのSlash Commandを再同期して不要Rootを削除します。Discord Role削除が失敗した場合はGuild・Role IDを永続キューへ残し、Core起動時に再試行します。

## ローカル管理と起動

Core実行ファイルの管理CLIは、ZIPを登録してGrant・Binding・Guild設定を保存します。通常の管理操作は `DISCORD_TOKEN` と `NELFIE_DATA_DIR` を読みます。Bot管理者として実行するローカルCLIなので、実行できる人を管理者に限定してください。変更は次回のCore起動時に有効になります。

~~~sh
cargo run --locked -- plugin install <guild-id> target/wasi-api-candidate/openai-provider.zip target/wasi-api-candidate/lm-chat.zip target/wasi-api-candidate/chat.zip target/wasi-api-candidate/bot-health.zip
cargo run --locked -- plugin upgrade <guild-id> target/wasi-api-candidate/chat.zip target/wasi-api-candidate/bot-health.zip
cargo run --locked -- plugin approve-http <guild-id> openai-provider
cargo run --locked -- plugin config <guild-id> openai-provider target/openai-provider.json
cargo run --locked -- plugin bind <guild-id> openai-provider lm-provider lm-chat lm-chat
cargo run --locked -- plugin enable <guild-id> openai-provider lm-chat chat bot-health
cargo run --locked
~~~

Guild Scope Grantは `plugin approve <guild-id> <plugin-id> <scope-pattern>...`、Bot Scope Grantは `plugin approve-bot <guild-id> <plugin-id> <scope-pattern>...` で指定します。HTTP送信Grantは `plugin approve-http <guild-id> <plugin-id>` でManifestに宣言されたHTTP(S)接続先を登録します。BindingはPlugin IDとBindingを続けて複数指定でき、`plugin list <guild-id>` で状態を表示します。Pluginを停止する場合は `plugin disable <guild-id> <plugin-id>...` を使います。

既存Pluginの新しいWASM Identityを導入するときは、Core起動前に `plugin upgrade <guild-id> <zip>...` を使います。このオフライン操作は旧Packageの読込を必要とせず、Guild Role、Enabled状態、Config、KV、引き続き宣言され承認形式も一致するGrant、互換BindingをDBの1 transactionで新Identityへ移します。削除または権限区分が変わったScopeのGrantとBindingは引き継ぎません。Command Root記録は残すため、次回同期でGuild Command IDを引き継げます。新しいScopeは通常の承認操作で確認してからCoreを起動します。Global `/plugin install` は従来どおり新Identityの導入時に旧Packageの削除を求めます。
