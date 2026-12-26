# mainのCommand・Event機能一覧

## 調査対象

- Repository: [371tti/Nelfie](https://github.com/371tti/Nelfie)
- Branch: `main`
- 参照Commit: [`b7f41ed57cf75ba84f79fceacb8bac31b9bbf1a9`](https://github.com/371tti/Nelfie/commit/b7f41ed57cf75ba84f79fceacb8bac31b9bbf1a9)
- HEAD再確認日: 2026-12-04。`git fetch origin main`後も実装計画に記録した参照Commitから変更なし。
- 主な調査先: `src/discord/command_registry.rs`、`src/discord/commands/`、`src/discord/events.rs`、`src/discord/message_events.rs`、`src/discord/interactions.rs`、`src/discord/voice_events.rs`、`src/app/cron.rs`。

この文書では、mainの利用者向けCommandとGateway Eventが何をするか、v0.2でどのSlash Command・Pluginへ移ったかをまとめます。未移行の動作も機能差分として記録します。

## Command登録ルール

v0.2では、1 PluginにつきPrimary Slash Command Rootを1つだけ登録します。Root名はManifestの `plugin.id` から決まり、Manifestに別のRoot名を指定するフィールドはありません。`Manifest.command` は単一の `CommandSpec` で、複数のCommand Rootを宣言できません。Registryも `plugin.id` と同じRootだけを同期し、Guild内でRootが重複した登録は受け付けません。

1 Pluginに複数の操作がある場合は、そのRoot配下にSubcommandを置きます。`path` は最大2要素で、たとえば `chat` Pluginの `[model, set]` は `/chat model set` になります。`arguments` と `subcommands` は同じRoot定義に混在できません。操作が1つのPluginはRoot自体を操作にできます（例: `/ping`）。

```yaml
plugin:
  id: chat
command:
  description: 会話を管理します。
  subcommands:
    - path: [ask]
      description: LMと会話します。
    - path: [model, set]
      description: 利用モデルを変更します。
```

この例で登録されるRootは `/chat` だけです。`/ask` や `/model` が別Rootとして登録されることはありません。詳しいManifest形式は[Manifest](manifest.md)、API契約は[Plugin API](plugin-api.md#commandとformatter)を参照してください。

mainではSlash Commandに加えて、多くの操作を `!` prefixでも実行できます。TypstはSlash専用です。v0.2では各Pluginの単一Root下に操作をまとめる方針に沿ってSlashを唯一のCommand入口とし、`!` prefixは便利な別入口として対象外にします。Command機能はSlashのPlugin Root配下に残ります。Message Prefix実行には独立したMessage解析・返信契約が必要です。Chatの`auto-reply`はmainと同様に先頭が`!`のMessageを無視します。

## mainのCommandとv0.2での配置

mainのSlash Commandは `src/discord/command_registry.rs` に登録されています。以下の旧Command表記は、mainでは原則Slashと `!` prefixの両方に対応します。移行先は現在のPlugin Manifestの登録内容です。

| mainのCommand | mainでの用途 | v0.2の配置 |
|---|---|---|
| `/ping` | Discordへの応答にかかった時間を返す | `/ping` (`ping`) |
| `/status` | NelfieのVersion、OS/Architecture、Bot User IDを表示する | `/status` (`status`) |
| `/enable [mode]` | Channelの会話を有効化する。`mode` は `mention`（既定）または管理者限定の `auto-reply` | `/chat enable [mode]` |
| `/disable` | Channelの自動応答を無効にする | `/chat disable` |
| `/clear` | Channelの会話Contextと添付参照を消去する | `/chat clear` |
| `/model get`、`list`、`set` | 自分の会話Modelの確認・一覧・変更。mainの一覧・Getには画像生成Modelも含む | `/chat model get`、`list`、`set`。TextとImageを`/chat image-model get|list|set`へ分ける |
| `/model image-set` | 自分の画像生成Modelを変更する | `/chat image-model set <model_id>`。`get` / `list` と、選択Modelを使う `/chat image-model generate <prompt>` を提供する。Text/Image Model IDは動的Autocomplete候補を返す |
| `/set_system_prompt <text>` | 管理者がChannelのSystem Promptを変更する。`reset` で既定値へ戻す | `/chat prompt <text>`。v0.2ではBot Admin認可とGuild既定Promptへの復帰として再配置 |
| `/rate config <user> <limit>` | 管理者がUserのRateを `reset`、`unlimit`、または数値で調整する | `/chat rate config <user> <limit>`。`limit`は固定Choiceでmainの候補を表示する |
| `/rate status [user]` | 自分または指定Userの通常・Cron Rate状態を表示する | User Rateは`/chat rate status [user]`、Cron Rateは`/cron rate status`で表示する。User RateはGuild内User単位、Cron RateはPlugin KV境界に合わせGuild共通 |
| `/cron add <schedule> <prompt>` | 現在のGuild/Channelに定期実行Promptを登録する | `/cron add <schedule> <prompt>` |
| `/cron test [id]` | Jobを即時実行する。ID省略時は現在のChannelにJobが1つだけなら選択する | `/cron test [id]` |
| `/cron delete <id>` | Jobを削除する | `/cron delete <id>` |
| `/cron rate status` | Guild内Cron Job全体のRate状態を表示する | `/cron rate status` |
| `/tex <expression>` | LaTeX数式をPNG画像にして返す | `/document-tools tex <expression>` |
| `/typst ...` | Typstソースまたは `.typ` 添付と素材から文書を生成する。Slash専用 | `/document-tools typst ...` |
| `/vc ...` | Voice接続、読み上げ、辞書、話者、状態を管理する | `/voice-channel ...` |

現在のv0.2 Command RootとそのSubcommandは次の通りです。

| Plugin / Root | 登録中の操作 |
|---|---|
| `chat` / `/chat` | `ask`、`enable`、`disable`、`clear`、`status`、`prompt`、`model get|list|set`、`image-model get|list|set|generate`、`rate status|config` |
| `cron` / `/cron` | `add`、`test`、`delete`、`rate status` |
| `document-tools` / `/document-tools` | `tex`、`typst` |
| `voice-channel` / `/voice-channel` | `join`、`leave`、`say`、`download`、`config`、`autoread`、`dict`、`dict-list`、`dict-delete`、`dict-user`、`dict-user-list`、`dict-user-delete`、`speaker`、`status` |
| `ping` / `/ping` | Root Commandで応答時間を返す |
| `status` / `/status` | Root CommandでVersionとRuntime情報を返す |
| `bot-health` / `/bot-health` | Root CommandでDiscord RESTとGuild内Pluginの導入・有効状態を返す。mainからの移植ではなくv0.2の管理補助機能 |

`/plugin` はCoreが提供するPlugin導入・承認・状態管理Commandで、PluginのCommand Rootには数えません。

### Voice Commandの用途

mainのRoot `/vc` は14個のSubcommandを持ちます。v0.2では単一Rootの原則に合わせて `/voice-channel` の配下へ移しています。

| mainの操作 | 用途 | v0.2のPath |
|---|---|---|
| `/vc join [auto_read]` | 実行者が参加中のVCへ接続し、このText Channelの自動読み上げを設定する（既定ON） | `/voice-channel join [auto_read]` |
| `/vc leave` | VCから退出し、このText Channelの自動読み上げをOFFにする | `/voice-channel leave` |
| `/vc say <text>` | 指定文を辞書置換してVCで読み上げる | `/voice-channel say <text>` |
| `/vc download <text>` | 現在の話者設定でWAVを生成して添付する | `/voice-channel download <text>` |
| `/vc config [system_read] [auto_read] [parallel_count]` | システム告知、自動読み上げ、並列数（1〜4）を確認・変更する | `/voice-channel config ...` |
| `/vc autoread <enabled>` | 現在のText Channelの自動読み上げを切り替える | `/voice-channel autoread <enabled>` |
| `/vc dict <source> <target>`、`dict-list`、`dict-delete <source>` | Text Channel単位の読み辞書を追加・一覧・削除する | `/voice-channel dict ...`、`dict-list`、`dict-delete ...`（同じChannelの読み上げに適用） |
| `/vc dict-user <source> <target>`、`dict-user-list`、`dict-user-delete <source>` | 実行者個人の読み辞書を追加・一覧・削除する | `/voice-channel dict-user ...`、`dict-user-list`、`dict-user-delete ...` |
| `/vc speaker <speaker> <style> [speed] [pitch] [pan]` | 実行者の話者・スタイルと音声パラメーターを設定する | `/voice-channel speaker ...` |
| `/vc status` | VC接続、話者、読み上げ設定を表示する | `/voice-channel status` |

mainと同じく `/vc dict*` はText Channel単位の共有辞書とします。別Channelへ読み設定を漏らさないための境界で、`voice/channel/{channel-id}/dictionary` に保存します。Userの話者・個人辞書はPlugin KVの境界に合わせGuildごとに分離します。会話Model・User Rateも同じくGuildごとに分離します。旧Guild共通辞書Keyからの移行は行わず、開発中の旧Keyは利用されません。

## mainのEvent処理とv0.2の対応

| mainのEvent / trigger | mainでの動作 | v0.2側と差分 |
|---|---|---|
| Message Create | Channel会話履歴に投稿者・時刻・本文・添付参照を記録する。BotへのMentionで回答を予約し、Channelが無効なら無効案内を返す。Auto-replyではBot以外の通常投稿を判定対象にし、`!` で始まる投稿は除外する。 | `chat` が `message-created` を購読してMention/Auto-replyを処理する。`voice-channel` も同Eventを自動読み上げに使う。Message Content Intentが不足する場合は本文を扱えない。 |
| Message Create / voice auto-read | 設定されたText Channelの投稿を読み辞書に通し、投稿Userの話者・速度・音高・PanでVCへ送る。 | `voice-channel` のMessage Event処理とGuild/User KV設定に対応。 |
| Reaction Add | 追加者、表示名、絵文字、Message ID、Channel IDを会話Contextへ追加する。単独で返信を起こす処理ではない。 | Coreの `reaction-added` Eventを `chat` が購読し、Guild内Channel KVへ直近32件を保存する。次のMention/Auto-reply Contextへ含める。`/chat clear` で履歴を消去する。 |
| Button Interaction | LM Modal ToolのButtonならModalを開く。Voice辞書一覧のページ送りButtonはEmbedの表示ページを更新する。 | `button-invoked` を `modal-builder` と `voice-channel` が処理する。 |
| Modal Submit | 入力欄の値をUser入力として会話Contextへ加え、Interactionを非公開でDeferしてLM応答を予約する。 | `chat` が `modal-submitted` を購読する。Modalを開くButtonは `modal-builder` が扱う。 |
| Voice State Update | Botが接続中のVCへ人が参加・退出したら、`system_read` が有効な場合に音声で案内する。VCが空になったら再確認後Botが退出し、自動読み上げも停止してText Channelへ通知する。 | `voice-channel` がVoice状態遷移を使い、人の参加・退出案内と無人時退出を処理する。Core Eventは前後状態を渡し、購読Channelの権限範囲外となる移動先・移動元のIDを伏せる。初期State引継ぎ・Channel ID redaction（S8-P15d1）と、Voice接続中の参加案内・最終退出後の再確認・自動退出・Text通知・自動読み上げ停止（S8-P15d2）をLinux実WASM経路で確認済み。 |
| Channel Delete / Thread Delete | 対象Channelの会話Contextをメモリから削除する。 | `channel-deleted` Eventで`chat` がSession・Channel KVを削除する。Coreは起動世代中のCommand/API利用Channelを追跡し、通知前にPlugin RoleとBotの閲覧権限を再確認する。Commandだけで使われたPrivate ThreadもLinux実WASM統合で確認済み（S8-P15g）。 |
| Ready / Guild Create | 起動・Guild参加時にBotのPresenceを「参加Guild数」と共に更新する。 | Presence操作は現在のCore APIにない。v0.2の対象外として扱う。 |
| Resume / Shard Stage Update | Gateway接続状態を監視用Stateへ反映する。 | Monitoring機能と共に対象外。Gateway Metrics API等のCore Primitiveは別用途のため残す。 |
| Cron timer | Schedule到来時にGuild/ChannelのPromptをLMへ渡し、同じChannelに応答を投稿する。 | `cron` PluginのTimer・KV・LM Chat・Discord APIで再構成済み。詳細は[Plugin APIのCron](plugin-api.md#cron)。 |

mainの`events.rs`でその他のGateway Eventに対する特別な処理はありません。Slash Command自体はGateway Event購読ではなく、mainではPoise Commandとして直接処理されます。v0.2ではCoreがGuild Commandを同期し、Invocationを対応する有効Pluginの内部Command Serviceへ直接配送します。

## 機能差分として追跡する項目

以下はmainのソースで確認できた差分です。実装計画のStage 8では完了扱いにせず、実装または明示的な対象外判断が済むまで未解決として管理します。

| 差分 | 状態 |
|---|---|
| `/model image-set` に相当する利用者向け画像生成Model選択 | `/chat image-model get|list|set` はProvider Catalogの`image-generate`能力で候補を判定し、Guild内User単位に保存する。`generate`は選択Model・User Rate・Provider画像生成APIを使ってChannelへ投稿する。`builtin_chat_keeps_private_sessions_and_uses_configured_tools`でModel選択・User分離・Rate消費・PNG投稿をLinux実WASM経路で確認済み（S8-P15a）。 |
| `/model get|list` の画像生成Model表示 | Image Model専用の`/chat image-model get|list`として実装。mainと操作配置は異なるが、選択中・利用可能Modelを確認できる。S8-P15aの同じ機能グループで確認済み。 |
| `/rate status` のCron Rate表示 | `/cron rate status`を追加。Cron RateはGuild共通、User Rateとは異なる所有範囲として表示する。 |
| Voice辞書・個人設定の保存範囲 | `/vc dict*` はmainと同じText Channel単位。2 Channelの独立値とUser辞書優先をLinux実WASMの`download`経路で確認済み。Userの話者・個人辞書・会話Model・RateはGuild横断からGuild単位へ分離。 |
| `!` Message Prefix Command | 明示的に対象外。各Pluginの単一Slash Root配下に機能を維持し、Prefixは別入口として提供しない。Chatの`auto-reply`はmainに合わせて先頭が`!`のMessageを無視する。 |
| Reaction AddをLM Contextへ追加する動作 | 実装・Linux実WASM統合確認済み。`reaction-added`配送、次の会話ContextへのReaction注入、`/chat clear`後の再利用なしをS8-P15fで確認。 |
| VC参加・退出の音声案内と、VCが空になった際の自動退出 | 実装済み。前後状態Event、`system_read`音声案内、無人状態の再確認・自動退出・Text Channel通知を追加。`builtin_voice_announces_participants_and_leaves_after_the_channel_empties`でLinux実WASM経路を確認済み（S8-P15d2）。 |
| Channel / Thread削除時のChat関連State掃除 | `channel-deleted` EventでSession・Reaction Context・Channel KVを消す。CoreはCommand/APIで利用したChannelをPlugin起動世代内で追跡し、Event配送前に閲覧権限を再確認する。Commandだけで使ったPrivate Threadの削除もLinux実WASM統合で確認済み（S8-P15g）。 |
| PresenceのGuild数表示 | Core APIにPresence設定がないため対象外。 |
| Gateway接続メトリクスとTCP Metrics endpoint | ユーザー判断により対象外。Gateway Metrics API、Runtime uptime、許可制WASI Socketsは維持する。 |

LM Toolと`config.yaml`設定の全件対応表は[mainのLM Tool・Config機能一覧](main-lm-tool-config-inventory.md)を参照してください。これらのStage 8進捗は[実装計画](implementation/implementation-plan.md#stage-8-mainline-feature-parity)で追跡し、Guild別KV、Prompt/Model/Rateの所有範囲、添付サイズ、その他既知の動作差は一覧と実装計画に記録します。
