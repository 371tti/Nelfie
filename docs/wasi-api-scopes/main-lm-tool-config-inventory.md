# mainのLM Tool・Config機能一覧

## 調査対象

- Repository: [371tti/Nelfie](https://github.com/371tti/Nelfie)
- Branch: `main`
- 参照Commit: [`b7f41ed57cf75ba84f79fceacb8bac31b9bbf1a9`](https://github.com/371tti/Nelfie/commit/b7f41ed57cf75ba84f79fceacb8bac31b9bbf1a9)
- HEAD再確認日: 2026-12-04。`git fetch origin main`後も同じCommit。
- 主な調査先: `src/llm/tools/mod.rs`、`src/llm/tools/*.rs`、`src/app/config.rs`、`README.md`、`docs/architecture.md`。

## LM Tool一覧

mainの`registry()`が登録する11個のToolを、v0.2の配置と仕様差に対応付けます。

| mainのTool | mainでの用途 | v0.2の配置 | 照合結果 |
|---|---|---|---|
| `cron-tool` | Guild内Jobの作成・即時実行・削除をToolから行う | `cron` Pluginの`cron-tool` | 配置済み。Guild Plugin KVとGuild Rate内で動く。 |
| `discord-tool` | Message検索・取得・編集、Reaction、Thread、Channel、Member、Voice参加者、最近の投稿者を操作する | `discord-tools`の`discord` / `recent-messages`と、投稿専用の`discord-reply` | 複数Toolへ分割済み。`get_user_profile`はGlobal Profileと起動GuildのMember情報・画像を返す。Guild Memberが取得できない場合もGlobal Profileは返す。汎用Ephemeral投稿は対象外。Presenceによる`online_only`検索はPrivileged Intentを増やさない判断で対象外（S8-P14）。個別操作・Scopeは[実装計画のS8-P09](implementation/implementation-plan.md#stage-8-mainline-feature-parity)で追跡する。 |
| `discord-reply` | 会話元への返信または指定Channelへの投稿を行う | `discord-reply` Pluginの`send` | 1回1投稿、会話Context既定、同一Guildの指定Channel、User 1人への限定Mentionで提供する。 |
| `file` | 添付を一覧し、File/Imageを読み、会話Providerへ渡す | `attachment-tools`の`file` | 対応済み。Text読取は32 KiB、Binaryは最大16 MiB。mainのFile/Provider上限とは異なる制約を維持する。 |
| `get-location-time` | ISO国コードから設定済み代表Timezoneの現地時刻を返す | `time-tool`の`get-location-time` | 対応済み。mainと同じ60国コードの代表Timezoneを返す。都市別検索は行わない。 |
| `latex_expr_render` | LaTeX数式をPNGへ描画する | `document-tools`の`latex-expr-render`とTeX Worker | 対応済み。WASI内描画ではなく、Origin Grant付きの隔離Workerを使う。 |
| `modal-builder-tool` | 入力フォームを開くButtonを作り、回答を会話へ戻す | `modal-builder` Pluginの`modal-builder` | 対応済み。回答はGuild・Channel・Userが一致するSessionへ渡し、Modal応答は非公開で完了する。 |
| `model-control` | Tool呼出し中に現在UserのText/Image Modelを取得・変更し、変更を次のAPI roundへ反映する | `chat` Pluginの`/chat model`と`/chat image-model` | S8-P14判断でTool版は対象外。UserのModel選択はSlash Commandで行い、変更は次のTurnから適用する。 |
| `typst-render` | TypstをPDF・PNG・SVGへ描画し、Preview添付を返す | `document-tools`の`typst-render`とTypst Worker | 対応済み。WorkerのCPU・Memory・時間・入力上限で隔離する。 |
| `typst-publish` | Preview済みDraftを元のGuild/Channelへ投稿する | `document-tools`の`typst-publish` | 対応済み。Draft所有者・Guild・ChannelをCore経由で検証する。 |
| `voicevox-tool` | Voice接続・読み上げ・話者・辞書・自動読み上げを操作する | `voice-channel` Pluginの`speak` / `voicevox`とSlash Command | 操作を移行済み。v0.2はVOICEVOX Engine HTTP APIを使い、mainの同一プロセス`voicevox_core`設定は使わない。 |

## `config.yaml`・Environment設定

| mainの設定 | mainでの用途 | v0.2の対応 | 照合結果 |
|---|---|---|---|
| `DISCORD_TOKEN` | Discord Gateway/REST認証 | Core起動時の`DISCORD_TOKEN` | 対応済み。 |
| `OPENAI_API_KEY` | OpenAI API認証 | `openai-provider` ZIP内の`files/secrets/openai_api_key` | 対応済み。Plugin設定JSONへSecretを入れない。 |
| `RUST_LOG` | `tracing` / `log`出力のFilter | CoreのTracing SubscriberのEnvironment Filter | 対応済み。 |
| `discord_presence_intent_enabled` | Presence Intentを有効化し、Discord Toolのオンライン状態検索を許可する | Presence Intentを要求せず、Presence検索を提供しない | S8-P14判断で対象外。Privileged Intentとオンライン状態への専用認可は導入しない。 |
| `system_prompt` | 会話の既定System Prompt | Guildごとの`chat` Plugin設定`system_prompt`とChannel別`/chat prompt` | 対応済み。所有範囲はmainの単一設定からGuild/Channel単位へ分ける。 |
| `rate_limit_window_size` / `rate_limit_sec_per_cost` | User会話Rateの窓とModel消費単位 | `chat` Plugin設定`rate_limit_window_seconds` / `rate_seconds_per_cost`とModelごとの`rate-cost` | 既定値は16,200秒 / 600秒。Guild Plugin設定で変更できる。User Rate自体はGuild内User単位へ分離する。 |
| `cron_rate_limit_window_size` / `cron_rate_limit_sec_per_run` | Cron Guild Rateの窓と1実行の消費 | Guildごとの`cron` Plugin設定`rate_limit_window_seconds` / `rate_limit_seconds_per_run` | 対応済み。既定値は3,600秒 / 3,600秒。 |
| `admin_users` | `/rate config`、Prompt、Auto-reply等の管理者制限 | CoreのBot Admin設定、Guild Owner、Guild Scope Grant | 認可経路をCoreへ移行済み。単一User ID一覧からBot/Guildの認可境界へ変更。 |
| `timeout_millis` | LM応答等の全体Deadline（30〜600秒） | Command・Tool呼出しのCore Deadlineは5分固定。WASI HTTPには接続・Transfer別上限がある | S8-P14判断で全体Deadline設定は対象外。v0.2のCoreは各Plugin/APIに個別Deadlineを適用し、複数処理を通した総時間はmainと一致しない。 |
| `context_compaction_token_limit` / `context_summary_max_output_tokens` | 会話履歴の推定Token上限で古いTurnを要約し、要約出力も制限する | `lm-chat` Sessionは履歴件数・Byte上限とIdle TTLを持ち、上限時に古い完了Turnを除く | S8-P14判断で要約圧縮は対象外。mainのTokenizerと固定要約ModelをProvider共通動作へ持ち込まない。 |
| `voicevox_default_speaker` | `voicevox_core`の既定話者Style | `voice-channel` PluginのGuild設定`speaker`とUser別Style | 一部置換済み。既定値の所有範囲がGuild Plugin設定になる。 |
| `voicevox_core_acceleration` / `voicevox_core_cpu_threads` | 同一プロセスVoicevox Coreの推論設定 | 外部VOICEVOX Engineの管理設定 | HTTP Engineへ処理を委譲するためv0.2 Coreでは設定しない。 |
| `voicevox_output_sampling_rate` | 同一プロセスVoicevox出力Rate | `voice-channel`はHTTP要求とWAVを48 kHz Stereo PCM16へ制限する | 固定契約へ変更。 |
| `voicevox_open_jtalk_dict_dir` / `voicevox_vvm_dir` / `voicevox_onnxruntime_filename` | Voicevox Coreの辞書・Model・Runtime配置 | 外部VOICEVOX Engineの管理設定 | HTTP Engineへ処理を委譲するためv0.2 Coreでは設定しない。 |
| `monitor_tcp_bind` | TCP Metrics endpointのBind先 | `monitoring` PluginとTCP endpointは提供しない | 2026-12-03のユーザー判断で対象外。汎用Core Metrics・Socket APIは維持する。 |

## S8-P14の差分判断

| 差分 | v0.2の判断 | 理由と利用者への影響 |
|---|---|---|
| Context Compaction | 対象外。`lm-chat` は256履歴項目・512 KiBでSession履歴を制限し、上限時に古い完了Turnから除く | mainは`o200k_base`推定と固定要約Modelを使う。v0.2は選択Providerを組み替えられるため、固定Tokenizer / OpenAI ModelをLM Chat共通動作へ持ち込まない。長期Sessionでは古い履歴が要約されずに失われる。 |
| `model-control` Tool | 対象外。Text / Image ModelはUserが`/chat model`・`/chat image-model`で設定し、次のTurnから適用する | main ToolはOpenAI Model一覧と実行中Tool Loopの次回API要求へ依存する。v0.2 Sessionは選択ProviderとModelに束縛されるので、実行中Turnで別Modelへ切り替える一般契約がない。現在のTurn内でLMから選択を変更できない。 |
| `get-location-time` | 対応済み。`time-tool`がmainと同じ60国コードの代表Timezoneを返す | 国コードは[Plugin API](plugin-api.md#time)に列挙し、都市別検索を行わない点も維持する。 |
| `discord-tool.online_only` / Presence設定 | 対象外。Guild Member検索はオンライン状態で絞らない | Presence取得にはDiscordのPrivileged Presence Intentとオンライン状態データへの専用認可が必要になる。v0.2はそのIntentを要求しない。利用者はGuild Memberの通常検索を使える。 |
| `timeout_millis` | 対象外。全体Deadlineの設定項目は設けず、Coreが固定のCommand / Tool上限と各APIの短いDeadlineを適用する | mainの単一Workflow Deadlineは30〜600秒。v0.2はPluginごとのWASI資源・API呼出しをCoreで個別に打ち切る。通常のCommand / Tool上限は5分で、mainの既定値と一致するが、複数処理を通した総時間は同一にならない。 |

この判断とS8-P09c統合試験をもってP14の未解決仕様差はなくなりました。Command/Event一覧は[mainのCommand・Event機能一覧](main-command-event-inventory.md)、実装状況は[実装計画](implementation/implementation-plan.md#stage-8-mainline-feature-parity)を参照してください。
