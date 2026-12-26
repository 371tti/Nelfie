# 権限とRuntime

## Scopeと承認

Scopeは操作の識別子です。`core.*` はCore実装、`extension.*` はPlugin実装です。1つの操作に1つの具体Scopeを割り当てます。対象Guild、Origin、Tool IDをScope名に含めず、Grant・Context・Bindingに保持します。

| 対象 | 承認・解決 |
|---|---|
| Discord、Plugin一覧、KV | Guild管理者。対象Guild・Instance・Resourceを照合 |
| 自身の設定、CLI、Clock、Random、同梱ファイル読取、HTTP型操作 | 自動Grant。対象リソースと発行元は毎回照合 |
| `core.wasi.http.client.send` | Plugin Manifestが提案するOriginをBot管理者が承認 |
| LM Chat、Formatter | Guild管理者が承認し、Guildごとに実装を1つBinding |
| LM Provider | 自動Grant。Guild管理者が1つのProviderを選択 |
| Tool | 自動Grant。Tool IDで選択し、関連するContextや公開設定を照合 |
| Slash Command | CoreがManifestからRootと有効世代を選択し、内部Command Serviceへ直接配送。Router BindingやCommand Scope Grantはない |
| Plugin独自API | Guild管理者が契約Versionを承認。Guildで選択した名前空間所有Pluginへ配送 |

- `use` は具体Scopeまたは末尾 `.*` です。申請時の既知の具体Scopeへ展開し、承認後に追加されたScopeへ広げません。`provide` は具体 `extension.*` Scopeだけです。同じinterface内でも認可は関数単位で行います。
- Coreは呼び出し元Instanceと起動世代からContextを生成します。引数のIDは対象の指定に使います。Plugin間でGrantを引き継ぎません。別Pluginが後続APIを呼ぶ場合も、そのPlugin自身を呼び出し元として評価します。
- Grant取消後は新規呼び出しと追加の副作用を拒否し、該当APIの進行中Stream・購読・ハンドルを失効させます。送信済みのDiscord要求の結果と、発生済みの副作用は保持します。Binding切替・停止では旧世代の呼び出しや一時IDを失効させます。

## Discordの権限計算

1. Guild、対象Resourceの所属、具体ScopeとGrantを照合します。
2. Plugin側の仮想権限を専用Roleから計算します。v0.2で作成する専用Roleの初期権限は空で、Plugin Roleに設定された`ADMINISTRATOR`は認めません。
3. Channelでは `@everyone` の拒否、専用Roleの拒否、専用Roleの許可の順で適用します。`@everyone` の許可をPlugin側へ追加しません。Threadでは親Channelの上書きを使い、Thread固有のアクセス条件も確認します。`VIEW_CHANNEL` がない場合はChannel操作を拒否します。
4. Botの全Roleの権限を合成し、必要なIntentも独立に確認します。Botに`ADMINISTRATOR`があればDiscord権限の不足とChannel上書きを迂回できます。通常はPlugin RoleとBotの両方に必要権限が必要です。Scope Grantはこの迂回の対象外です。Role階層が要る操作では専用RoleとBotの最高Roleの両方が対象より上である必要があります。権限や対象を確認できなければ変更を行いません。

CoreはGatewayが受け取ったGuild・Channel・Role・Member・Message・User状態を共通のTwilight Cacheへ反映し、RESTベースのDiscord APIから再利用します。Scope Grant、所有権、または認可結果はキャッシュしません。キャッシュ値が不完全・不確実なら既存REST経路へ戻ります。権限は各API呼出しで最新のScope・所有権とともに計算します。

導入時にGuild・Identity専用Roleを作成します。GatewayのRole削除Eventを受けたら対象Instanceを停止し、Runtime Logへ記録します。アンインストール時のRole削除に失敗した場合はGuild・Role IDをDBへ記録し、Core起動時にNotFoundを成功扱いとして削除を再試行します。

## Discord GatewayとIntent

- CoreがTwilight Gateway Shardと同じTokenのREST Clientを所有します。初期実装は単一Shardです。
- Core共有のTwilight `InMemoryCache` は Guild / Channel / Role / Message / User を追跡し、MessageはChannelごとに最大50件を保持します。GatewayイベントをPluginへ配る前にCacheへ反映します。Message・Channel・Guild・Channel一覧・User・permission入力で使い、Cache missや不完全なGuild/Role一覧はRESTへfallbackします。Message履歴一覧はCacheを使わずRESTで取得します。
- `NELFIE_GUILD_MEMBERS_INTENT` は既定で `false` です。有効化する場合はDiscord Developer PortalのServer Members Intentも有効にしてください。未要求・未確認時はMember依存の権限入力をRESTから取り、一覧検索はIntent不足として扱います。部分的なMember情報はGuild所属や認可の根拠にしません。
- Gateway Reconnect / Close / Invalidated Session / Resumed、受信Error、Shard stream終了ではCacheとGuild/Memberの完全性情報を破棄します。Resume後は新しい個別Gateway snapshotだけを使い、Guild全体のRole・Channel一覧は新しいGuildCreateなどで完全性が戻るまでRESTへfallbackします。
- Gateway接続前にRing TLS Providerを設定します。ホストが既にProviderを選択している場合はその設定を保ちます。
- 起動には `DISCORD_TOKEN` が必要です。`NELFIE_DATA_DIR` はFS保存先で、省略時は作業ディレクトリの `data` を使います。Coreは `GUILDS`、`GUILD_MESSAGES`、`GUILD_VOICE_STATES` と、Message Content Intentを既定で要求します。Discord Developer PortalでMessage Content Intentを有効にしてください。明示的に使わない場合だけ `NELFIE_MESSAGE_CONTENT_INTENT=false` で無効にできますが、その場合Voice Channelの自動読上げは通常メッセージ本文を受け取れません。
- Intentは要求しただけでは有効とみなしません。`READY` または `RESUMED` 後に受理済みとして扱い、切断・Session無効化では確認を破棄します。`RESUMED`ではIntent確認後もDiscord Cacheをいったん破棄し、再受信した状態だけで再構築します。
- Message Content Intentが未確認の場合、Bot自身がメンションされた投稿だけ本文を返し、それ以外のMessage API本文は `none` にします。IDなど本文以外の情報は別に返せます。DiscordのMessage Content例外に合わせ、CoreはRESTで取得したMentionsにBot User IDが含まれることを確認してから本文を公開します。
- Core内のGateway Event配送は容量256です。Plugin購読はWASI 0.3 Streamへ変換し、Guild・イベント種別・閲覧可能Channelで絞ります。Command実行やChannel参照APIで後から使われたChannelも、Plugin起動世代内の上限4,096件で追跡し、閲覧権限を再確認した後に購読へ加えます。Pluginごとのキューは64件です。Gatewayの欠落・切断、権限更新、Intent失効、キュー満杯、retry可能なREST障害では、Coreが最大30秒までbackoffしながら再購読し、権限とIntentを再確認します。復旧中に発生したEventは欠落する場合があります。Intent不足や再認可後の権限拒否など再試行できないエラーはStreamの完了Futureへ返し、Grant取消は `cancelled` で終了します。Message本文はイベントに含めません。

## DiscordからのPlugin管理

- Coreが作る利用者向けの案内・結果・エラーは原則Embedで返します。Discord側で別形式に限られるModalやAutocompleteなどはその形式を使い、Plugin自身が作る応答本文はPluginの契約に従います。
- 起動時にCoreがGlobal Slash Commandを `/plugin` のみに同期します。Guild内では `/plugin list`、`detail`、`status`、`settings`、`help` を実行でき、Core管理応答もEmbedで表示します。一覧はページ送りButtonに対応し、Manifestの短い概要を表示します。詳細には説明と使い方を表示します。応答は実行者だけに見えます。
- Bot管理者は導入先Guild内でZIPを添付して `/plugin install` を実行します。Guild IDはInteractionから決まります。対象GuildにBotが参加していることをPackageの取得・登録前に確認します。`/plugin uninstall`、`approve`、`approve-http` もGuild内で実行でき、Guild IDは省略すると現在のGuildになります。Bot DMではGuild IDの明示が必要です。Plugin ID、Guild ID、承認対象Scopeは動的Autocomplete候補を表示します。
- Guild ScopeはGuild所有者、Bot ScopeはBot管理者が承認します。DMの承認依頼はEmbedで表示し、「承認」「拒否」Buttonから直接処理できます。Button操作時にもGuild OwnerまたはBot Adminを再検証します。拒否はGrantを追加せず、該当する依頼の承認操作を閉じます。必要な承認がすべて完了するとPluginを起動し、Coreが対象GuildのSlash Commandを同期します。
- HTTPの承認依頼にはManifestの`http-origins`を接続先として表示し、Bot管理者は値を入力せず「承認」か「拒否」だけを選びます。承認では宣言されたOriginだけをGrantへ登録します。HTTP通信を宣言する新しいPlugin Packageには接続先の宣言が必要です。Originの追加・変更はPlugin Packageの更新で行います。
- Bot管理者かつ対象GuildのAdministratorはGuild内の `/plugin settings <plugin_id>` から設定Modalを開けます。Plugin専用RoleのCore対応Discord権限、Manifestに宣言されたHTTP OriginのGrant、Guild承認Scope、Bot承認Scopeを編集できます。OriginはManifestにある値だけを受け付け、空欄はHTTP Grantを解除します。各項目は1件ずつ改行で設定し、Plugin Roleへ`ADMINISTRATOR`は設定できません。Scope・OriginはRegistryで一括保存します。Role権限はDiscord APIへ更新し、後続の設定保存に失敗した場合はRole権限を元へ戻します。
- Bot管理者はApplication Owner、Team Owner、全権限を持つTeam Admin、および `NELFIE_BOT_ADMIN_IDS` のDiscord User IDです。承認やZIP操作の詳細は[Discordからの管理](manifest.md#discordからの管理)を参照してください。

## API配送

- 標準契約は `nelfie:api@0.2.0` とWASI 0.3.0に固定します。既知の型付きimportはCoreが受け、WIT・提供宣言との不一致や未対応Versionは初期化前に拒否します。リンクされた関数でも、そのGrantなしに本体は呼びません。
- 予約済みExtension APIはTyped WITです。LM Chat、LM Tool、Formatterは対応する `-service` をexportし、Coreが `requester` や検証済み入力を補います。Slash CommandはManifestで定義し、CoreがCommand ServiceへInvocationを直接渡します。Command Serviceは内部WIT契約で、他Pluginから呼ぶScopeではありません。他の予約APIは同じinterfaceをimport/exportします。Pluginは公開するExtension Scopeを宣言します。
- `dynamic-dispatcher.invoke` は明示したScope・Version・CBORを受け、Coreが `use`、Grant、Context、`provide`、名前空間の所有権、契約Versionを照合して `dynamic-handler` に渡します。Dispatcherに包括Grantはありません。重複キー、末尾データ、外部Schema参照、サイズ超過を拒否し、成功結果も登録されたResponse CDDLに照合します。
- 未宣言・権限不足・無効な提供元はWITの共通Error、契約固有の失敗はDiscord・Provider・LM Chatのvariantで返します。上流の資格情報や生レスポンスは返しません。
- Streamは順序とBackpressureを保ち、終了Futureで成功・失敗を確定します。受信者は進捗を消費しながら終了結果を待ちます。バイナリは1回のStreamと転送結果で表し、宣言した長さ・容量を確認します。破棄・Timeout・失効では転送を止めます。
- 通常のPlugin間呼び出しは5秒、Plugin起動は2分、Slash Command配送とLM Tool実行は5分を上限とします。起動後のSlash Command同期はCoreが管理し、Command Pluginの実行時間には含めません。取消・権限失効は時間上限より優先します。

## Lifecycleと資源上限

1. Manifest、WASM Hash、Path、WIT、公開Scopeを検証し、GuildとIdentity単位で登録します。
2. 有効化で新しい起動世代と独立したStore・WASI Contextを作ります。登録とBindingの公開は中間状態が見えないように行います。任意の `lifecycle.run` はCoreが1回呼びます。短い初期化は正常終了を待ち、`event.subscribe` が最初に正常開始したサービスPluginはCoreの起動処理から戻った後も `lifecycle.run` を継続して、他のAPI呼び出しを処理します。
3. 無効化やTrapではその世代を止め、購読・Stream・Voice・一時IDを解放します。再起動では確定済みの永続データを復元し、旧世代の一時処理は再開しません。
4. 同一Hashの更新は同梱ファイルを置き換えて必要に応じ再起動します。新Hashは独立して承認します。削除・保持の対象は[Manifestとパッケージ](manifest.md#identityと更新)に従います。

Pluginごとに独立したWasmtime Storeを作り、線形Memoryを256 MiB、Memory数を1つに制限します。この上限はWASM linear memoryに対するもので、WasmtimeやCoreのnative allocationを含むプロセス全体のRSS上限ではありません。ホストは64-bitを必須とします。線形Memoryには4 GiBの仮想アドレス予約と4 GiBのguard regionを使い、base pointerの移動を禁止します。Native signal trapとguard pageを使い、WASMの範囲外アクセスを検出しながら、線形Memoryの明示的な境界検査を可能な限り省きます。仮想アドレス予約は物理Memoryの確保量ではなく、256 MiBのStoreLimiter上限は維持します。

WASM Fuelは使いません。Coreは10 msごとにEngine epochを進め、実行中のWASMを非同期Runtimeへyieldさせます。通常のCommand/API呼び出しには既存の時間上限があり、期限切れや取消では実行中のJob futureを破棄します。epochは命令数の上限ではなく、CPU総量の保証にもなりません。長時間動作するLifecycleは定期yieldでCoreを塞がないようにしますが、Lifecycle自身のCPU使用量は別途制限されません。ハードなCPU隔離が必要な場合はProcess分離が必要です。

Plugin WASMはCargo Releaseの`opt-level=3`、fat LTO、単一codegen unitで作り、`wasm32-unknown-unknown`ではSIMD128を有効にします。WasmtimeはCraneliftのSpeed最適化とBacktracking register allocationでJIT compileします。

その他の上限と適用単位は[実装計画](implementation/implementation-plan.md)に記録します。同じ呼び出し経路の循環は拒否します。外部API・他Plugin待ちのためにStoreを排他的に保持し続けません。監査ログはGuild・Instance・Scopeと結果を記録し、資格情報・未加工のPayloadを出力しません。
