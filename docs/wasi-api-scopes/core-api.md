# Core API

WITの各 `/// scope = …` は具体Scopeを示します。DiscordはGuild単位で動作し、GuildはCoreが呼び出し元Instanceから確定します。以下のDiscord操作名には `core.discord.` を付けます。[Discord WIT](wit/discord.wit)

以下に記載するDiscord権限ビットは、通常のBot Roleで実行する場合の要件です。Botの実効権限に`ADMINISTRATOR`が含まれる場合、Discord権限ビットとChannel上書きによる拒否を迂回します。専用Plugin Roleの`ADMINISTRATOR`は使いません。この迂回はCore Scope Grant、Gateway Intent、Guild/Resource所有権、Plugin所有権、Role階層検査を迂回しません。

## Discord

| 操作 | 動作 |
|---|---|
| `guild.get`、`guild.channels.list`、`channel.get` | Guild情報とアクセスできるChannel（表示位置を含む）を取得する |
| `channel.typing` | Guild内のText Channel / Threadで短時間の入力中表示を出す |
| `current-user.get` | 接続中のBot User IDを取得する |
| `message.get`、`message.list` | 対象の取得・新しい順の履歴ページ（1〜100件）。検索はPluginが本文を絞り込む |
| `message.send`、`message.edit`、`message.delete` | メッセージの作成・更新・削除 |
| `attachment.read` | 対象メッセージに属する添付をStreamで取得する |
| `reaction.add`、`reaction.remove-own` | Bot自身のリアクションを付ける・外す |
| `thread.create` | Guild Text / Announcement ChannelにPublic Thread、Guild Text ChannelにPrivate Threadを作る |
| `member.get`、`member.profile.image.read`、`guild.member.search`、`user.profile.get`、`user.profile.image.read` | Guild Member/Profileの参照とプロフィール画像の安全な読取 |
| `member.kick`、`ban.create`、`ban.delete` | 基本のモデレーション |
| `event.subscribe` | Message、Reaction、Interaction、Channel/Thread削除、Voice StateのイベントをChannelで絞ったStreamとして受け取る。Coreは一時的なGateway切断・配送欠落・権限更新後に購読を再確立し、Guild・Channel・Intentを再確認する |
| `voice.join`、`voice.leave`、`voice.state.get`、`voice.state.list` | 接続・切断とメンバーのVC状態 |
| `voice.audio.send-i16`、`voice.audio.send-f32`、`voice.audio.receive-i16`、`voice.audio.receive-f32` | 型を明記したi16 / f32 PCMの送受信Stream |
| `interaction.respond`、`defer`、`update`、`modal.open`、`original.edit`、`followup.send`、`attachment.read` | Interactionの応答・編集・添付 |

### Slash Command

Gateway Readyで受け取った全Guildを対象に、Coreは有効PluginのManifestとDiscord上のGuild Slash Commandを照合します。DBを空にしてCoreが過去のCommand IDを知らない場合も、Pluginのない古いRootを削除します。削除対象はChat Input Commandに限り、User / Message Context Menuは保持します。Pluginの導入・有効化・無効化・承認・アンインストールなど登録状態が変わる管理操作の完了時も、そのGuildを直ちに再同期します。RootはManifestのPlugin IDで固定し、Discord上の既存同名CommandがこのBot Applicationの登録なら同じIDを引き継いで更新します。Guild内のRoot重複は有効化時に拒否します。

InvocationはCoreがGuild・Root・Command ID・有効世代を照合し、該当するPluginの `command-service` または `command-autocomplete-service` へ直接配送します。Command同期用のPlugin、Binding、公開API、Grantはありません。配送先不在や処理枠超過ではCoreがInteractionへ失敗応答を返し、Autocompleteは空候補で応答します。旧Routerを含むDBは、旧RouterのManifestと旧API宣言を照合して専用Instance・Grant・設定・KV・Bindingを移行削除します。旧Roleの削除待ちは同じDB transactionで保存し、Discord削除に失敗しても次のCore起動で再試行します。Guild Command IDは有効Pluginの同期時に引き継ぎます。

### Plugin管理UI

Coreの`/plugin`応答と承認DMはEmbedを使います。タイトルと短い説明を先に出し、詳細情報を`###`見出しの下へまとめます。単独の情報は通常の説明文として表示し、Plugin一覧や複数の同種権限のような繰り返し項目だけを`> ### カード見出し`形式の引用カードにします。見出しはDiscord Embedで表示できる深さ（最大`###`）に揃えます。カードの詳細は引用内に置き、ID・Guild名・Plugin名などのメタデータは末尾の小さな表示へまとめます。操作結果・対象Plugin・権限・HTTP(S)接続先は順序立てて表示し、エラー詳細も短い説明から区別します。Guild所有者とBot管理者は「承認」「拒否」Buttonで処理します。HTTP(S)接続先はPlugin Manifestの`http-origins`から提示し、Bot管理者は値を入力せず、提示された接続先を承認するか拒否します。Plugin Interactionの本文・Embed説明・Field値・編集・Followupも同じ規則で整え、繰り返し項目だけをカード化し、出力元Pluginの名前・ID・Versionを末尾へ表示します。

### Voice

`GUILD_VOICE_STATES` Intentを有効にしたGatewayで利用できます。接続はGuildごとに1つで、`join`を呼び出したPlugin Instanceと起動世代に束縛します。接続IDは他Instanceへ渡しても利用できません。

`join` と`audio.receive-i16` / `audio.receive-f32`はPlugin RoleとBotの両方に対象Channelの `VIEW_CHANNEL`・`CONNECT` を要求します。`audio.send-i16` / `audio.send-f32`はさらに両方へ `SPEAK` を要求します。`state.get` は対象ユーザーのVoiceStateが属するChannelを閲覧できることを確認します。`state.list` は指定したVoice Channelの現在の参加者だけを返します。Channelの閲覧権限とGatewayのVoice State Intentが必要で、結果は最大1,000件です。

音声Streamは48 kHz・ステレオ・1 itemあたり1,920サンプル（20 ms）です。送信は`audio.send-i16`（符号付き16-bit PCM）と`audio.send-f32`（`-1.0..=1.0`に正規化したf32 PCM）、受信は`audio.receive-i16`と`audio.receive-f32`を選べます。Songbirdは再生時にf32、受信デコード時にi16を使うため、**送信には`audio.send-f32`、受信には`audio.receive-i16`を推奨**します。i16送信はCore境界でf32へ変換し、f32受信はCore境界で`i16 / 32768.0`に変換します。どちらも話者ID付きです。接続ごとに送信Streamと受信Streamをそれぞれ1つまで開けます。明示切断、Grant取消、Instance停止で接続と関連Streamを終了します。

### 参照と変更

- 参照・購読・操作には対象Resourceへのアクセスを確認します。Messageの参照・履歴・添付には `VIEW_CHANNEL` と `READ_MESSAGE_HISTORY` を要求し、Voice Channelでは `CONNECT` も確認します。Private Threadは `MANAGE_THREADS` を要します。閲覧不可の結果を除外してページを作り、Cursorは呼び出し元と対象・操作に結び付けます。Messageの `next` Cursorはギルド、PluginのIdentity、起動世代、Channelに結び付け、同じ履歴の次ページにだけ使えます。
- Message Content Intentがない場合、Bot自身がMentionされたMessageだけはDiscordの例外に合わせて`body`を返し、それ以外の`body`は`none`です。ID、投稿者、時刻は返せます。購読はMessage IDだけを配送し、本文の取得は別Scopeです。Streamまたは終端Futureを破棄すると購読を解除します。
- `event.subscribe` は1つ以上のイベント種別を要求します。Channel指定は重複のないIDを最大100件まで渡せます。空のChannel一覧はPlugin RoleとBot双方が閲覧できるGuild内Channelを対象とし、イベントごとにGuild・Channelの閲覧権限を照合します。さらに起動世代中のGuild Command実行と、成功したChannel参照APIで使われたChannelも追跡し、各Event前にPlugin RoleとBotの閲覧権限を再確認します。追跡上限はPlugin起動世代ごとに4,096 Channelです。上限到達後の新しいCommand実行またはChannel参照APIは `limit-exceeded` になります。Channel指定時も購読開始時に閲覧権限を確認し、Scope未承認ならBackendへ接続しません。Voiceの状態遷移は前後のChannelのどちらかが購読対象なら配送し、閲覧または選択されていない側のChannel IDは返しません。Channel削除は購読開始時または購読中に閲覧権限を確認済みのResourceだけを通知します。Thread削除も同じ `channel-deleted` Eventとして配送します。
- 配送対象はMessage作成・編集・削除の参照情報、Reaction追加者・絵文字・対象Message、Button押下、ModalのText Input値、Channel/Thread削除ID、Voice状態遷移です。Message本文や非TextのModal値は含めません。Voice Eventは利用者ID、表示名（Member情報がない場合はID文字列）、取得できた場合だけのBot判定、前の状態（購読時に観測できない場合は`none`）、現在の状態を返します。購読開始時に閲覧できるVoice Channelの参加状態を初期化し、その後の変更を前後状態として渡します。Channel削除後は権限キャッシュを破棄し、後続EventのChannelを再確認します。
- Messageイベントには `GUILDS` と `GUILD_MESSAGES`、Reactionには `GUILDS` と `GUILD_MESSAGE_REACTIONS`、Voice状態には `GUILDS` と `GUILD_VOICE_STATES` の確認済みIntentが必要です。一時的なGateway切断・受信欠落・権限更新・配送キュー満杯、およびretry可能なUnavailable / Timeout / upstreamエラーではCoreがbackoff付きで購読を張り直し、Channel・権限・Intentを再確認します。再確立中に発生したEventは欠落する場合があります。再確認後も必要なIntentがない場合は `unsupported`、閲覧権限がない場合は `permission-denied` で完了します。Grant取消は `cancelled` で終了し、Streamまたは完了Futureを破棄すると購読を解除します。
- `send`、`edit`、`delete` は対象、返信先、各フィールドに必要な権限を副作用の前にすべて検証します。1つでも不足すれば `permission-denied` で、Discordへの変更は0件です。事前確認後のDiscord側失敗は `upstream` です。
- `discord-typing.trigger` はGuild内でPlugin RoleとBotの双方が閲覧・送信できるText / Announcement ChannelまたはThreadに限ります。CoreがChannel所属と権限を確認してからDiscordへ要求し、Scope Grantも別途必要です。表示はDiscord側で10秒後に消えます。Plugin SDKは処理中に8秒ごとに再通知できます。Typing APIの失敗は呼び出し側の処理結果を失敗させません。
- 送信には `SEND_MESSAGES`、Threadでは `SEND_MESSAGES_IN_THREADS` が必要です。Embed、添付、返信、TTS、Poll、外部Sticker、全体Mentionには、それぞれDiscordが求める条件を確認します。初版はMention設定の省略時に通知を抑止します。`edit` の省略フィールドは保持し、空値は消去を指定します。添付を追加するときも、`keep-attachments` の省略時は既存添付を保持します。明示した場合はそのID一覧だけを保持します。既存添付を取得できない場合は `content-unavailable` で編集を行いません。Botが作った投稿を編集でき、他の投稿は `MANAGE_MESSAGES` がある場合の埋め込み抑止だけを許します。他ユーザーの投稿削除にも `MANAGE_MESSAGES` が必要です。
- `message.send` と `message.edit` の添付はWASI 0.3のByte Streamと完了Futureで渡します。1操作につき合計16 MiB・最大10ファイルまでで、宣言された長さと実際の長さが一致しない場合は送信しません。WITの `binary.mime` は補助情報で、Discordが返す添付の `content_type` を確定値とします。
- `attachment.read` は `VIEW_CHANNEL` と `READ_MESSAGE_HISTORY`、Message Content Intentの利用可能状態を確認します。指定したGuild・Channel・Messageに属する添付だけを読み、最大16 MiBです。HTTPSのDiscord CDN URLだけをリダイレクトなしで取得し、Discordの添付メタデータにある長さと実データを照合します。Content Typeは同じメタデータを返し、欠落時は `application/octet-stream`、Intent不足時は `content-unavailable` です。
- Reactionの追加・解除は `READ_MESSAGE_HISTORY` を要求します。追加は同じEmojiを他者がすでに使っていない場合に `ADD_REACTIONS`、別GuildのCustom Emojiでは `USE_EXTERNAL_EMOJIS` も必要です。解除できるのはBot自身のReactionだけです。
- `thread.create` は親Channel、名前、Public / Private、任意のMessage IDを受け取ります。Text ChannelではPublic / Private Thread、Announcement ChannelではAnnouncement Threadを作れます。Announcement ChannelはPublicのみです。Message IDを指定した場合はそのGuild・親Channelに属するMessageをCoreが確認し、Public Threadだけを作ります。Private ThreadはMessage IDなしで作ります。前者は `CREATE_PUBLIC_THREADS`、後者は `CREATE_PRIVATE_THREADS` をPlugin RoleとBotの両方に要求し、Message ID指定時は `READ_MESSAGE_HISTORY` も確認します。Channel名は1〜100文字です。Forum / Media Channelは対象外です。[Discord Permissions](https://docs.discord.com/developers/topics/permissions)、[Channel API](https://docs.discord.com/developers/resources/channel)
- `user.profile.get` はSnowflake IDで指定されたDiscord UserのGlobal Profileを返し、User Name・Global Name・Avatar / Banner / Decorationのhashなどを含みます。Guild Member情報は含めず、必要な場合は `member.get` と組み合わせます。公開User Profileの取得はGuild操作を行わないため、他Guildへのアクセスではありません。`user.profile.image.read` はUser IDとAvatar / Banner / Decoration種別のみを受け、任意URLは受け付けません。CoreがDiscord CDN URLを組み立て、HTTPS・許可Host・リダイレクトなし、最大16 MiB、PNG / JPEG / GIF / WebPを確認してStreamを返します。存在しない画像は `not-found` です。
- `member.get` は起動Guild内のMember、Global Name、Nickname、Role ID、参加日時、Guild Avatar / Banner / Decorationのhashを取得します。1人を取得するこのAPIはGatewayの `GUILD_MEMBERS` Intentに依存しません（一覧取得はIntentが必要です）。`member.profile.image.read` はUser IDとGuild画像種別のみを受け、Coreが起動Guildに属するMemberのhashからCDN URLを組み立て、global画像と同じHost・Redirect・Byte・MIME検査を適用します。[Guild Member API](https://docs.discord.com/developers/resources/guild)
- `guild.member.search` はDiscordのprefix検索を使い、1〜1,000人を返します。Gatewayで `GUILD_MEMBERS` Intentが確認できない場合は `unavailable` です。結果は現在のGuild内のMemberに限定されます。
- `member.kick` と `ban.create` はPlugin専用RoleとBotの両方に対応する `KICK_MEMBERS` / `BAN_MEMBERS` 権限を要求します。Guild所有者とBot自身を対象にできず、Guild内の対象Memberは最高RoleがPlugin専用RoleとBotの最高Roleの両方より低い場合だけ変更できます。同じ位置なら小さいRole IDを上位として比較します。GuildにいないユーザーへのBanも許可します。[Discord Permissions](https://docs.discord.com/developers/topics/permissions)
- `ban.delete` は両方の `BAN_MEMBERS` 権限を要求します。Ban解除にはMember Role階層を適用しません。Ban作成時に削除するメッセージ履歴は0〜604,800秒です。監査ログ理由は512文字以内です。

### VoiceとInteraction

- VCはGuildにつき1つの所有Instanceに割り当てます。参加には `VIEW_CHANNEL` と `CONNECT`、送信には `SPEAK` を確認します。PCMは48 kHz・ステレオ交互・20 msで1,920サンプルです。i16 / f32は方向ごとに選べます。送信はf32、受信はi16がSongbirdと同じ形式なので変換がなく推奨です。受信は話者ID付きで返し、切断・取消でStreamを終了します。
- Interaction IDはCoreが発行し、所有Instanceと期限を確認します。`respond`、`defer`、`update`、`modal.open` は種別に合う初回応答を1回だけ行います。編集・追加応答も対象と全フィールドを検証します。`interaction.attachment.read` はInvocationに属する添付だけを読みます。期限とDiscord TokenはCoreが管理します。[Discord Interactions](https://docs.discord.com/developers/interactions/receiving-and-responding)
- PluginのInteraction応答・編集・FollowupはCoreがNelfie共通のEmbed表示へ整えます。本文とEmbedの説明・Field値は最初の要点を通常表示し、後続説明をDiscordの小さい`-#`表示へ分けます。箇条書きは並列項目として保ち、Scopeや識別子は説明の下に示します。Embedなしの本文は共通色 `#5865F2` のDescriptionへ移し、既存Embedは色未指定時だけ同色を補います。Button更新も同じ整形を通します。WITの `draft` / `edit-message` にある既存Embed・Button・添付の権限境界を使い、新しい送信Scopeは追加しません。

## Platform

| Scope | 動作 |
|---|---|
| `core.plugin.config.get` | 管理者が設定した呼び出し元InstanceのJSON Objectを読む。未設定は空Object |
| `core.storage.kv.get`、`set`、`compare-exchange`、`delete` | 呼び出し元のGuild・Identity専用領域を操作する。`compare-exchange` は期待値が一致する場合だけ1キーを原子的に置換・削除する |
| `core.bot-control.guild.plugin.list` | 同じGuildのPlugin一覧と、状態・表示情報・割り当て済みCommand Rootを取得する |
| `core.runtime.info.get` | Coreのバージョン、OS、CPUアーキテクチャ、Core起動からの秒数を取得する |
| `core.discord.gateway.metrics.get` | Gateway接続状態、Heartbeat RTT、Guild数、Core自身のVC接続数を取得する。Bot管理者の承認が必要 |

KVの未登録は `none`、削除と比較更新は成功時に `true` を返します。比較更新の期待値・置換値とも `none` を指定できます。`get` / `set` / `compare-exchange` / `delete` のScopeは個別に宣言し、Grantを受けます。設定とKVの各値は最大64 KiBです。KVはキーが1〜256バイトで、1 Instanceあたり最大1,024件・キーと値の合計1 MiBです。Plugin一覧は1ページ1〜100件で、Cursorは呼び出し元の起動世代に紐付きます。データを他Pluginから使う場合は、所有Pluginが明示した独自APIを呼び出します。導入、有効化、承認、Binding、設定変更は管理者がCoreの管理経路から行います。[Platform WIT](wit/platform.wit)

Commandの `Invocation.guild-admin` はDiscord Interactionの実効権限から、`Invocation.bot-admin` は起動時に確定したBot管理者一覧からCoreが設定します。Bot管理者はApplication Owner、Team Owner/Admin、`NELFIE_BOT_ADMIN_IDS` で指定した利用者です。Pluginは呼び出し元が送った値から管理者権限を推測せず、このCore値を使います。[Discord WIT](wit/discord-types.wit)

## WASI

[WASI 0.3.0](https://github.com/WebAssembly/WASI/releases/tag/v0.3.0)の標準WITを直接importします。次の表の左欄と操作名をドットで結合し、`core.wasi.` を付けたものが各具体Scopeです。Resourceの生成は `constructor` と表します。

| Package / Interface / Resource | 操作 |
|---|---|
| `cli.environment` | `get-environment`、`get-arguments`、`get-initial-cwd` |
| `cli.exit` | `exit`、`exit-with-code` |
| `cli.stdin` | `read-via-stream` |
| `cli.stdout`、`cli.stderr` | `write-via-stream`（各1つ） |
| `clocks.monotonic-clock` | `now`、`get-resolution`、`wait-until`、`wait-for` |
| `clocks.system-clock` | `now`、`get-resolution` |
| `random.random` | `get-random-bytes`、`get-random-u64` |
| `random.insecure` | `get-insecure-random-bytes`、`get-insecure-random-u64` |
| `random.insecure-seed` | `get-insecure-seed` |
| `http.client` | `send` |
| `http.types.fields` | `constructor`、`from-list`、`get`、`has`、`set`、`delete`、`get-and-delete`、`append`、`copy-all`、`clone` |
| `http.types.request` | `new`、`get-method`、`set-method`、`get-path-with-query`、`set-path-with-query`、`get-scheme`、`set-scheme`、`get-authority`、`set-authority`、`get-options`、`get-headers`、`consume-body` |
| `http.types.request-options` | `constructor`、`get-connect-timeout`、`set-connect-timeout`、`get-first-byte-timeout`、`set-first-byte-timeout`、`get-between-bytes-timeout`、`set-between-bytes-timeout`、`clone` |
| `http.types.response` | `new`、`get-status-code`、`set-status-code`、`get-headers`、`consume-body` |
| `filesystem.preopens` | `get-directories` |
| `filesystem.types.descriptor` | `open-at`、`read-via-stream`、`read-directory`、`get-flags`、`get-type`、`stat`、`stat-at` |
| `sockets.types.tcp-socket` | `create`、`bind`、`connect`、`listen`、`send`、`receive`、`get-local-address`、`get-remote-address`、`get-is-listening`、`get-address-family`、`set-listen-backlog-size`、`get-keep-alive-enabled`、`set-keep-alive-enabled`、`get-keep-alive-idle-time`、`set-keep-alive-idle-time`、`get-keep-alive-interval`、`set-keep-alive-interval`、`get-keep-alive-count`、`set-keep-alive-count`、`get-hop-limit`、`set-hop-limit`、`get-receive-buffer-size`、`set-receive-buffer-size`、`get-send-buffer-size`、`set-send-buffer-size` |
| `sockets.types.udp-socket` | `create`、`bind`、`connect`、`disconnect`、`send`、`receive`、`get-local-address`、`get-remote-address`、`get-address-family`、`get-unicast-hop-limit`、`set-unicast-hop-limit`、`get-receive-buffer-size`、`set-receive-buffer-size`、`get-send-buffer-size`、`set-send-buffer-size` |
| `sockets.ip-name-lookup` | `resolve-addresses` |

- CLI、Clock、Randomは自動Grantです。CLIはPlugin専用の環境・I/Oだけを扱い、ホストの環境変数や作業ディレクトリを公開しません。
- Filesystemは読取専用の `/package` だけです。自動Grantをこのルートに限定し、作成・変更のフラグやルート外への解決を拒否します。永続化はKVを使います。
- HTTPの型操作は自動Grantです。外部通信を開始する `core.wasi.http.client.send` は独立したBot管理者承認で、Grantに登録したHTTP(S)接続先（scheme・host・portの組）だけを許します。HTTPSの証明書を検証し、自動リダイレクトやホスト環境由来のProxyを使いません。HTTPで運用するVOICEVOXは、管理者が対象接続先を明示します。CoreはBodyをStreamとして転送し、Upload / Downloadに各16 MiB、Headerに64 KiB、接続に5秒、初回・後続Byteに10秒、転送全体に30秒の上限を適用します。応答から得たBody・Headerのハンドルは発行元Instanceと送信Grantに紐付け、取消後は新しい読取を拒否し進行中の転送を終了します。
- `core.wasi.sockets.*` はWASI 0.3標準のTCP・UDP・名前解決APIです。標準WASIはinterface単位で全関数をimportするため、Socket interfaceを使うPluginはimportしたinterface内の全操作Scopeを宣言し、起動前にBot管理者がすべてGrantする必要があります。Scopeのどれかを取り消すと、そのPlugin世代を停止して既存Socketも閉じます。Sockets interfaceは該当importのあるPluginにだけリンクし、未承認のPluginは起動できません。
- `core.discord.gateway.metrics.get` はGatewayの接続状態とBot全体の集計値を返すため、個別にBot管理者承認を要求します。Guild・ユーザーIDなどの一覧は返しません。このAPIは他Pluginから利用できるCore primitiveとして維持し、標準のTCP Metrics endpointは提供しません。
- 同じinterfaceの型をリンクする場合も関数ごとに確認します。拒否はWASIのエラー型で返し、表現できない関数はTrapで終了します。公開表にないinterfaceは導入時に拒否し、公開interface内の対象外の操作も実行しません。
