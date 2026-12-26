# Plugin API

各操作の具体Scopeと型は[WIT](wit/README.md)にあります。予約済みAPIはCoreが契約を管理し、Pluginが提供します。

## LM Provider

| Scope | 動作 |
|---|---|
| `extension.lm.provider.list-models` | 選択されたProviderのモデル一覧と対応機能を返す |
| `extension.lm.provider.generate` | マルチモーダル入力、テキストまたは構造化出力、Tool宣言を扱う推論 |
| `extension.lm.provider.image.generate` | Promptから画像データのStreamを返す |

`generate` は差分のStreamと最終結果Futureを返します。一括で使う側はStreamを読み進めながらFutureを待ちます。外部サービスが一括応答の場合、空のStreamと最終結果を返せます。入力には指示やTool結果も含められ、出力は応答内容とTool Callに限ります。Tool Callの相関IDは対応するTool結果に引き継ぎます。ProviderはToolの候補と呼び出しを返します。

`image.generate` は選択済みProviderへ画像生成を依頼し、Binary Streamと完了Futureを返します。利用側はこのScopeを宣言し、Provider側は必要に応じて `core.wasi.http.client.send` とBot管理者が許可したOriginを使います。

モデル一覧と能力はProviderの返却値で確定し、提供したScopeの範囲に限ります。各モデルはRate消費単位 `rate-cost` を正の整数で返します。未対応のモデル・入力・機能は型付きErrorになり、別Providerへ自動で切り替えません。構造化出力では要求SchemaをProviderへ渡します。結果のSchema検証が必要な利用側は受け取ったJSONを検証します。追加のTaskは、必要なPluginがBot管理者承認済みのHTTPまたは独自APIを使って接続できます。

## LM Chat

| `extension.lm.chat.session.` 配下 | 動作 |
|---|---|
| `create` | 指示・任意のモデルID・Tool方針を受け、空の一時セッションを作る |
| `fork` | 所有セッション、または公開可能なChannel履歴から分岐する |
| `run-turn` | 入力を受け、Toolを組み合わせた推論の進捗と最終結果を返す |
| `cancel-turn` | 所有セッションの実行中Turnを止める |
| `close` | セッションと関連資源を解放する |

- LM Chat提供Pluginが会話、Prompt、履歴、Tool loopを管理します。Sessionのモデル省略時は選択済みProviderの最初のテキスト生成モデルを使い、指定時は同じProviderのモデル一覧と照合します。CoreはProvider内部IDを隠し、暗号学的乱数128 bitのSession IDに置き換えます。対応表はCoreのメモリ上に置き、呼び出し元Instance・Guild・起動世代・Provider起動世代・Binding世代に束縛します。Core再起動後、別所有者、期限切れ、失効したIDは `not-found` です。Core内のSession上限は4096件です。
- Session履歴は最大256項目・512 KiBです。上限を超える場合、古い完了Turnを除きます。mainのTokenizerと固定Summary Modelに依存するContext Compactionは行いません。Providerを差し替えられるv0.2の共通LM Chatとして、その処理を固定しない判断です。
- Providerが返す `idle-ttl-ms` をCoreも適用し、期限を過ぎたIDへの操作を拒否します。Providerは同じ期限で内部Sessionを解放します。`run-turn` のStreamと終端FutureはCoreが中継し、呼び出し元の取消、切断、期限切れ、Binding失効でProvider側も止めます。
- CoW分岐は確定済みの履歴を不変のまま共有し、分岐後は差分を独立して追加します。履歴に保持する入力・応答はテキストです。画像や添付などのStreamは現在のTurnの入力・出力に使い、過去Turnのメディアは再利用時に呼び出し元が渡します。
- Channel分岐では、Coreが利用Plugin自身の `core.discord.message.list` と対象Channelの閲覧権限を確認します。履歴を取得するLM Chat Providerも、自身の同Scope GrantとChannel閲覧権限が必要です。元Channelの参照は再分岐にも引き継ぎ、Providerは公開を許す履歴だけを共有します。利用できないChannelは `not-found`、実装が未対応なら `unsupported` とします。
- 同一セッションの並行Turnは `busy` です。中断と確定の先に成立した結果を採用し、成功時にだけ履歴を進めます。実行中のCancelは `true`、既に終端なら `false`、所属不明は `not-found` です。外部Toolで済んだ副作用は保持します。セッションは終了・アイドル期限・世代失効で破棄されます。
- Toolはセッション指定と、その利用Pluginに許可されたToolの範囲を両方満たすものだけ使います。LM Chatは提供側が受け取る `requester` の公開範囲を上限とし、自身のProvider・Tool Grantを使い、Discord連携は必要なPluginが別のScopeで組み合わせます。

## LM Tool

`extension.lm.tool.list` はGuild管理者が利用を許可した有効なToolの定義を返し、`extension.lm.tool.invoke` は指定Toolを実行します。IDは `{ plugin, name }` です。Scope自体は自動Grantですが、利用許可はGuild管理者が呼び出し元InstanceとTool IDの組み合わせで設定します。設定上限は256組です。

`run-turn` は任意のTool ContextとしてChannel、元Message、要求Userを渡せます。LM ChatはこれをTurn内の各Toolへ引き継ぎます。これは返信先などの既定情報であり、権限を与えません。Discord操作は呼び出したTool PluginのGuildとCore Grantで認可されます。

提供PluginはManifestの `tools` にTool名を列挙し、`list` と `invoke` を両方提供します。Coreは定義のPlugin ID・名前をManifestと照合し、重複IDを拒否します。説明とSchemaは形式と上限を検証します。引数JSONは最大64 KiB・64段までとし、外部参照を使わない[JSON Schema 2020-12](https://json-schema.org/draft/2020-12)で検証します。Schemaも最大64 KiB・64段、説明は最大4 KiBです。添付は明示的に対応するToolだけが受け取り、1回につき最大16件です。返り値は最大64 KiBのJSONと最大16件の添付を組み合わせられます。

`Tools::Configured` は現在の呼び出し経路に含まれる循環Toolを一覧から除きます。他の許可Toolは引き続き使え、循環するToolを直接呼び出す場合はCoreが拒否します。

## CommandとFormatter

Gateway ReadyでCoreが把握した全Guildを起動時に照合し、有効Pluginのない古いSlash Commandも削除します。削除するのはChat Input Commandだけで、User / Message Context Menuは保持します。Guild内の導入・有効化・無効化・承認・アンインストールなど、登録状態が変わる操作の後はそのGuildを即時同期します。Rootは `plugin.id` から決まり、1 Pluginにつき1 Rootです。別名Rootや複数Rootの登録はできません。既存の同名Commandが同じBot Applicationにあれば更新して引き継ぎます。登録・同期・Interaction配送はCoreが担い、専用Router PluginやCommand同期APIのGrantはありません。

Application Command Interactionを受けたCoreはGuild・Root・登録済みCommand IDを照合し、Manifest定義が一致する有効なCommand PluginのWASM Serviceへ型付きInvocationを一度だけ渡します。`command-service.execute` はCoreから呼ぶ内部WIT契約で、Pluginが他Pluginへ配送したり権限を委任したりするExtension APIではありません。応答はPlugin自身のInteraction ScopeとGrantで行います。Coreが処理前の失敗を検出した場合は非公開の失敗応答を返し、処理枠超過もDiscordへ応答します。Manifestには単一の `command` 定義だけを持てます。複数操作は `subcommands` の `path` でRoot配下に表現し、`path` は最大2要素です（例: `path: [model, set]` は `/chat model set`）。Rootの直接操作は `arguments` で定義できますが、同じ定義で `arguments` と `subcommands` を混在できません。Guild内のRoot重複は有効化前に拒否します。現在のCommand配置とmainからの差分は[mainのCommand・Event機能一覧](main-command-event-inventory.md)を参照してください。

Command定義の説明はRoot、Group、Subcommand、引数ごとに保持します。`groups`でSubcommand Group名と説明を一度定義し、各Leafの説明と引数説明を個別に登録します。これらの説明と固定ChoiceはDiscordへ登録する静的なManifest metadataです。固定Choiceは引数の`choices`へ名前・値を宣言し、値はText / Integer / Numberの引数型と一致させます。動的補完はText / Integer / Number引数に`autocomplete: true`を指定します。対応するCommand Pluginは `command-autocomplete-service.autocomplete` をexportし、CoreはFocused Option、入力中の値、同じSubcommandの他引数を含む型付き`autocomplete-invocation`を渡します。

~~~yaml
command:
  description: Guildのモデル設定を管理します。
  groups:
    - name: model
      description: 文章生成モデルを管理します。
  subcommands:
    - path: [model, set]
      description: 利用するモデルを選びます。
      arguments:
        - name: model_id
          description: 利用可能なモデルID
          kind: text
          required: true
          autocomplete: true
~~~

Root・Group・Subcommand・引数の`description`はDiscordのコマンド定義へ渡り、固定候補は同じ引数の`choices`に置きます。動的HookはFocused Optionと他の入力済み引数を使って候補を絞り、Rust SDKの`Autocomplete::choices()`へ追加します。BuilderはFocused Optionと同じ値型の候補だけを保持し、Discord上限の25件まで追加します。

`Autocomplete::args()`は同じSubcommandで入力済みの他引数を型付きで返します。たとえば先に選んだProviderやカテゴリで後続候補を絞れます。Focused Option自体は`query()`と`choice_kind()`から読み、同じ値型の候補だけを`choices()`へ加えます。

~~~rust
async fn autocomplete(event: AutocompleteInvocation) -> Result<Vec<CommandChoice>, CallError> {
    let input = nelfie_plugin_sdk::Autocomplete::new(&event);
    if input.choice_kind() != nelfie_plugin_sdk::CommandChoiceKind::Text {
        return Ok(Vec::new());
    }
    let query = input.query().to_lowercase();
    let mut choices = input.choices();
    for model in load_models().await? {
        if model.id.to_lowercase().starts_with(&query)
            && !choices.text(model.name, model.id)
        {
            break;
        }
    }
    Ok(choices.into_vec())
}
~~~

Autocomplete Hookは最大25件のChoiceを返します。CoreはFocused Optionの型、Choice名と値の上限、初回応答期限を検証してDiscordへ返します。Hook失敗・期限超過・処理枠超過は空の候補で応答し、別Guildや別Pluginのデータは参照しません。固定Choiceは登録時にCommand定義へ反映するためHookを必要としません。

PluginのCommandが `discord-interaction` で送る応答・編集・FollowupはCoreが共通色 `#5865F2` のEmbedに整えます。Embedを直接組み立てる場合は色指定を省略しても統一色が補われ、本文だけの応答はEmbed Descriptionになります。Rust SDKの `discord_ui_api!` は `Card` BuilderでTitle、Description、Field、Action Button、Link Buttonを組み立て、通常の `discord-interaction` または `discord-message` bindingへ渡す `draft` を作ります。ファイル添付など特殊な組合せには既存の `draft_api!` と生成WIT型を使えます。新しいScopeや別の認可経路は設けません。

`extension.discord.format.message` は本文・Embed・添付・Button・Mentionからなる `draft` を選択済みFormatterへ渡して整形します。添付は最大16件で、CoreがStreamを中継します。送信や応答は呼び出し元が行い、Coreは整形結果の全フィールドを認可します。

Manifestの `command` は `description`、必要に応じて `arguments` または `subcommands` を持ちます。引数には `name`・`description`・`kind`・`required`、Subcommandには `path`・`description`・`arguments` を指定し、[WITの引数型](wit/discord-types.wit)とDiscordのSlash Command制約に照合します。

## Cron

`cron` は `/cron add|test|delete` と `cron-tool` を提供します。JobはGuild単位のPlugin KVに保存し、Tool呼び出しも現在のGuild内だけを操作します。5-field scheduleと、先頭秒が0の6-field表記を受け付け、IANA timezoneの既定値は `Asia/Tokyo` です。Schedulerは30秒間隔で期限を確認し、停止中に過ぎた回は追いかけず次の未来時刻へ進みます。期限はLM呼出しより先にCASで確定するため、各発生は最大1回だけ試行します。確定直後の停止ではその発生が失われる可能性があります。RateはGuild単位で既定1時間に1回です。`/cron test` は同じRate枠を使い、次回Scheduleは変えません。

## Time

`time-tool` は添付なしの `current-time` と `get-location-time` を提供します。前者はWASI System ClockのUnix秒・ナノ秒を返します。後者は大文字のISO 3166-1 alpha-2コードから、mainと同じ代表Timezoneを選び、現地日時とUTC offsetを返します。対応コードは `AE AR AT AU BE BG BO BR CA CH CL CN CO CZ DE DK EC EG ES FI FR GB GR HK HU ID IE IL IN IR IT JP KR MX MY NG NL NO NZ PE PH PK PL PT PY QA RO RU SA SE SG TH TR TW UA US UY VE VN ZA` です。国の代表Timezoneを返すため、都市別のTimezoneは解決しません。国コード不正・未対応は `invalid-argument` です。Guild管理者は利用Pluginに対してTool IDごとの利用許可を設定します。

## 独自API

独自APIは `extension.custom.<plugin-id>.<api-path>` とし、Manifestに契約Version、Request・ResponseのCDDLを登録します。CoreのDispatcher経由で、指定ScopeとVersionに合うCBOR値を1件ずつ受け渡します。利用側の認可と提供元の所有権を検査し、Request・Responseともに最大64 KiBで、CDDLの最初の規則を起点に検証します。CDDLは各8 KiB、構文の入れ子は最大32段です。[配送契約](runtime.md#api配送)

## Pluginの組み合わせ例

v0.2の組み込みPluginと機能一覧は[組み込みPlugin](built-in-plugins.md)を参照してください。

### 将来候補

| 候補 | 方針 |
|---|---|
| `modal-builder` | 初期対象外。フォーム定義とModal表示は `core.discord.interaction.modal.open` で直接組み合わせられ、薄い中継Pluginの役割がない |
| `latex-renderer`、`typst-renderer` | 初期対象外。フォントとSVG解析を含む数式描画の品質・実行時間・Memory使用量を確認できていないため、外部Renderer Workerへ分離する。 |
`discord-tools` と `attachment-tools` のSnowflake IDはJSON Numberの精度落ちを避けるため10進文字列で指定します。Message履歴のカーソルは同じPlugin起動中にそのまま次の呼び出しへ渡します。添付は1回のTool呼び出しにつき1件だけ返します。返却Fileを外部Providerへ渡すには、そのProviderと選択モデルがFile入力に対応している必要があります。

`bot-health` が表示するのはGuild RESTの応答とCoreが管理するPluginの導入・有効状態です。各Pluginの内部処理や外部サービスの健全性までは判定しません。

`chat` は `/chat ask` で同じGuild・Channel・利用者のLM Chat Sessionを再利用します。`message` に質問を指定し、`attachment` で添付をLMへ渡せます。本文を省略した場合は入力を促し、モデル設定エラーとして扱いません。`reset: true` は質問の前にその利用者のSessionを初期化します。`/chat clear` はそのChannelを使う全利用者のSessionと、Event応答に使う履歴範囲を消去します。返信は非公開です。Sessionと会話履歴はRuntime内に保持し、25分間利用がないSessionは破棄されます。PluginまたはCoreの再起動後には新しい会話になります。期限管理には自動Grantの `core.wasi.clocks.monotonic-clock.now` を使います。

`/chat enable` はChannelのMention応答を有効にします。`mention` ModeではBotへの直接@メンションに応答します。Message Content IntentがなくてもDiscordからBot言及投稿の本文が返るため、そのMessageだけをCoreが確認後にChatへ渡します。通常の履歴やAuto-replyにはMessage Content Intentが必要です。応答を生成している間は `core.discord.channel.typing` で入力中表示を出し、Discord側の10秒期限に合わせてSDKが8秒ごとに更新します。この更新待ちには自動Grantの `core.wasi.clocks.monotonic-clock.wait-for` が必要です。Auto-replyは応答すると決まった後から表示します。Mention後のProvider・Rate・履歴処理が失敗した場合は、Chatは失敗した処理段階と診断コードを含めて簡潔に返信します。`mode: auto-reply` はBot管理者だけが有効にでき、10秒間隔の参加判定、指数Backoff、直近50件までのDiscord履歴を組み合わせます。Message CreateとReaction AddはChannel履歴Contextへ反映し、Reactionだけでは返信しません。Channel/Thread削除Eventでは、そのChannelに属するSession、Prompt、応答設定、Judge状態、Reaction履歴を消去します。CoreはSlash Commandで利用されたChannelと、成功したChannel参照APIの対象をPlugin起動世代内で追跡し、Plugin RoleとBotの閲覧権限を再確認した後に削除Eventを届けます。`/chat disable` はEvent応答を停止し、`/chat status` は状態とModeを表示します。Event購読には `core.discord.current-user.get`、`core.discord.event.subscribe`、`core.discord.message.get` / `list` / `send` と入力中表示の `core.discord.channel.typing` が必要です。Reaction Addには `GUILD_MESSAGE_REACTIONS` Intentが必要です。未承認ScopeではEvent購読を開始せず、Reaction Intentが不足するとReactionを取得できないため応答せず、Slash Commandは利用できます。

`chat` は `Tools::Configured` でLM Chat Sessionを作成します。Toolの利用はLM Chat PluginのGuild内Tool許可に従います。添付の読取は `core.discord.interaction.attachment.read` Scopeを別に承認し、対象モデルがFile入力に対応している必要があります。Guildごとの `chat` Plugin設定で `system_prompt`、`rate_limit_window_seconds`、`rate_seconds_per_cost` を指定でき、Rateの既定値はそれぞれ16,200秒と600秒です。無効な保存済みRate値やPromptは既定値へ戻し、未提供のModelや対応Capabilityが失われたModel IDは現在のCatalogから対応Modelを選び直して保存します。`/chat prompt` はChannel別のPrompt上書きを管理します。Auto-reply、Prompt変更、Rate設定はBot Admin限定です。Modelは利用者ごとに選択し、PromptまたはModel変更はLM SessionのCoW Forkで履歴を保って次のTurnから適用します。

Chat設定はGuild・Plugin単位KVに保存します。Channelの有効状態・Mode・Prompt・Clear位置・Auto-reply Judge状態はChannel IDで分け、Text Model・Image Model・Rate Lineは同じGuild内のUser IDで分けます。そのためGuildごとに設定・Rateは独立します。`/chat image-model get|list|set` は選択Providerの `image-generate` 能力から候補を選び、`/chat image-model generate` は選択中Modelへ依頼してPNG/JPEG/WebP（最大16 MiB）をChannelへ投稿します。この操作にはChatの `extension.lm.provider.image.generate` と `core.discord.message.send`、Providerの画像生成Scope、およびProviderが必要とする承認済みHTTP Originが必要です。User Rateは1時間あたりの利用窓16,200秒、1 Rate単位600秒で、Modelの `rate-cost` を消費します。複数Turnが同時に来ても上限を越えないよう `core.storage.kv.compare-exchange` でRate Lineを予約します。画像生成にも選択Modelの `rate-cost` を適用します。Bot Adminは `/chat rate config` でUserを `reset` / `unlimit` または消費単位数に設定できます。`/chat rate status` では自身の状態を確認でき、他Userの状態表示はBot Adminに限ります。

`voice-channel` のGuild Plugin設定は省略できます。未設定・空ObjectではEngineを `http://127.0.0.1:50021`、既定話者Styleを `2` とします。`/voice-channel styles` はEngineが提供する話者・Style名と数値IDを一覧表示します。`/voice-channel speaker` の話者名・Style名は動的Autocompleteで選べ、Style IDも直接指定できます。AutocompleteはEngine停止時に空候補を返します。`/voice-channel join` は呼出者が参加中のVCへ接続し、話者設定や音声合成を接続条件にしません。呼出者がVCにいない場合はその旨を案内します。`/voice-channel say` は引数 `text` を現在接続中のVCで読み上げます。保存済みのUser Style IDをEngineが受け付けない場合、その読み上げにはGuild既定Styleを使います。接続前に `/voice-channel join` を実行します。`speak` LM Toolは引数で指定されたChannelへ送信します。HTTP OriginはBot管理者が承認し、Voice状態・join・audio send・leave ScopeはGuild管理者が個別に承認します。VOICEVOX応答は48 kHz・ステレオ・PCM16 WAVとして検証し、再生時はPCM16サンプルを増分解析しながらf32 PCMへ変換して、Songbirdが直接受け取る`core.discord.voice.audio.send-f32`へ送ります。WAV全体を返す`download`はPCM16のまま添付します。Voice APIには`send_i16` / `send_f32`と`receive_i16` / `receive_f32`があり、送信はf32、受信はSongbirdのデコード型と一致するi16を推奨します。Voice State Eventでは人の参加/退出をシステム音声で案内し、VCが空の状態を2回確認してからBotを退出させ、自動読み上げを停止してText Channelへ通知します。退出確認には `core.discord.voice.state.list`、通知には `core.discord.message.send`、無人確認の待機には標準WASI `core.wasi.clocks.monotonic-clock.wait-for` が必要です。

`say`、LMの`speak`、Message Eventの自動読み上げは、HTTP応答Bodyを8 KiB以下のチャンクで読み、境界をまたぐRIFF/WAVヘッダー・チャンクを増分解析します。完全な20 ms PCMフレームから再生を始めるため、WAV全体の受信を待ちません。WAVの`fmt `チャンクは`data`より前に必要です（VOICEVOXの出力順）。Guild Queueは最大4音声、音声ごとのPCMバッファは2フレームで、再生が追いつかない場合はHTTP読取へバックプレッシャーがかかります。Voice送信失敗やPlugin取消では進行中のBody Streamを閉じ、HTTP転送を止めます。HTTP BodyとPCM dataはそれぞれ4 MiBを上限とし、保存済みStyleの既定Styleへのフォールバック、Pan、WAV形式検証を適用します。`download`は添付用WAV全体を保持します。
