# 実装計画

[初版の契約](../README.md)と[プロジェクト目標](../../project-goal.md)に沿って、Coreの実行基盤を固め、公開APIを依存順に完成させ、`main` ブランチの利用者向け機能をPlugin Systemへ移します。**Stage 7のCore完了判定を通過してから、Stage 8で配布用Pluginの実装に着手します。** Coreの検証には、同じ導入・認可・配送経路で動く実際のWASMテストComponentを使います。

v0.2は既存Botの段階的な統合ではなく再構築とします。`main` の既存機能は参照元として保持し、Stage 7でCoreを完成させてからStage 8で組み込みPluginとして再実装します。

## 実装順

| Stage | 前提 | 到達点 |
|---|---|---|
| 0 実行基盤 | — | 採用Runtimeで非同期WITと標準WASIが動く |
| 1 導入・認可・配送 | 0 | Componentを導入し、Scopeを検証して呼び出し、停止できる |
| 2 Platform | 1 | 自身の設定、KV、Guild内Plugin一覧の5操作が揃う |
| 3 WASI | 2 | 標準WASIの63操作と外部通信・ファイルの境界を検証できる |
| 4 Discord参照・変更・Event | 3 | Guild内RESTとイベント購読の17操作が揃う |
| 5 Interaction・Command | 4 | InteractionとDiscordへのCommand登録の10操作が揃う |
| 6 Voice | 5 | VC接続・状態・音声送受信の5操作が揃う |
| 7 Core完了 | 6 | Stage 7基準の100操作と導入・更新・取消を統合検証する |
| 8 Plugin実装 | 7 | LM、Command、Tool、VCなどの機能をCore APIで組み合わせる |
| 9 リリース判定 | 8 | 配布物、復旧手順、実環境での統合結果が揃う |

**I** は実装、**T** は対象作業ツリーで検証が成功した記録、**M** は環境・Build・結果を記録した手動確認です。現在の開発・検証対象はLinuxです。TはLinux上のローカル実行でよく、コマンド・結果を証跡に残します。**G** はI・T・該当するMと証跡が揃った時点で完了し、次Stageの開始条件になります。Windows向けCI・テスト・互換性確認は現在の完了条件に含めません。Stage 0〜7のWindows検証記録は当時の履歴として保持し、再実行は求めません。変更時は影響する項目をLinux上で再確認します。

## Core APIの完了基準

- Stage 7完了時の基準は具体 `core.*` Scope 37件と標準WASI操作63件、計100件です。その後Stage 8でScopeを追加しました。2026-12-04のCore Command移行でGuild Command APIの3 Scopeを削除し、現行Catalogは`core.*` 147件（`core.wasi.*` 104件を含む）です。追加契約は各Stage 8項目とPackage Loader確認で追跡します。
- Stage 2〜6で、各具体Scopeを実装先とテストIDに対応付けます。各操作について許可時の結果または副作用、未宣言・Grant不足時の拒否、適用されるContext違反を検証します。共通テストは複数Scopeに適用できます。
- Stream・ハンドルを返す操作は、所有者、期限、取消時の終了と資源解放まで検証します。Stage 7で、公開一覧と実装・テストの対応を照合し、欠落と仮実装が0件であることを確認します。

## Stage 0 実行基盤

- [x] **S0-I01** Windows/LinuxのWasmtime・Rust・bindingsの組合せを検証し、WASI 0.3.0と `nelfie:api@0.2.0` の採用版と生成手順を固定する。
- [x] **S0-T01** Native Asyncの呼び出しで値・複数要素のStream・終了Futureが往復し、読取側を破棄すると送信側が終了する。
- [x] **S0-T02** 採用RuntimeでローカルへのWASI HTTP、応答Bodyの読取、読取専用のpreopenを確認する。
- [x] **S0-G** 採用版を固定し、Stage 0の検証がWindows/Linuxで成功している。

検証記録（2026-11-21）

- Rust 1.99.1、Wasmtime 50.0.3、wit-bindgen 0.62.0、標準WASI bindings `wasip3 0.9.0`（WASI 0.3.0）を固定しました。
- Windows（MSVC）とLinux（Docker、GNU）で `cargo test --locked` が各21件成功しました。`tests/runtime.rs` のNative Async往復・Stream読取側終了、ローカルHTTP応答Body読取、`/package` 読取と書込拒否を確認しました。書込拒否はWASI `ErrorCode::NotPermitted` です。
- [CI設定](../../../.github/workflows/core.yml)も用意しました。ローカル作業中のためGitHub Actionsは未実行で、全CIの確認はStage 9に残します。

証跡（2026-11-21、ローカル実行）

- Windows（MSVC）: `cargo test --locked` 成功（21件）。
- Linux（GNU、Docker）: `cargo test --locked --target-dir /tmp/nelfie-target` 成功（21件）。

## Stage 1 導入・認可・配送

- [x] **S1-I01** Scope Registry、Grant、Coreが発行するContext、Bindingを実装する。型付きHost API、予約済みExtensionの配送、独自APIのCBOR/CDDL検証を、検証用Componentで通す。
- [x] **S1-I02** Manifest、WASM/ZIP、Identity、Store、起動世代、永続状態、Coreの管理経路を実装する。Discord専用Roleの導入・権限連携はStage 4で行う。
- [x] **S1-T01** 別Scope・別Guild・別Identity・旧起動世代を副作用前に拒否し、子呼び出しにGrantを継承しない。取消・Binding切替・停止で該当するStreamと一時IDを失効させる。
- [x] **S1-T02** 不正なManifest・ZIP・WIT・提供宣言を状態変更前に拒否する。独自APIの所有元・対象Scope・Version・不正CBOR/CDDLを検証し、後から追加されたScopeを既存のワイルドカード承認に含めない。
- [x] **S1-T03** 同一Hash更新で設定・Grant・Bindingを保持し、新Hashは無効な別Identityになる。再起動で確定済みの状態が復元される。
- [x] **S1-G** 検証用Componentの導入から認可・配送・停止まで、実際のRuntimeで通る。

検証記録（2026-11-21）

- `Package`／`Registry`を実装し、単体WASM・ZIP、strict Manifest、WIT版・提供宣言・独自API所有元、Identityと起動世代、FS Databaseの復元を検証しました。
- 実WASMでGuild・Identity・Scopeの分離、下流PluginへのGrant非継承、取消時のClock／標準出力／Filesystem Stream終了、停止時のAccess失効、Binding切替・停止後の一時Route失効を確認しました。
- 独自APIのVersion・CBOR/CDDL検査と、Providerを更新してScopeを追加しても既存のWildcard Grantが広がらないことを確認しました。同一Hash再登録後もPlugin設定が維持され、Grant・Bindingは再起動後に復元されます。
- Discord専用Roleの実Discord連携はStage 4で検証します。

永続化は [Database Trait](../database.md) を通し、現行実装はFSレコードと復旧ジャーナルです。Discord専用RoleとGatewayの管理経路はStage 4で接続します。

証跡（2026-11-21、ローカル実行）

- Windows（MSVC）: `cargo test --locked` 成功（21件）。
- Linux（GNU、Docker）: `cargo test --locked --target-dir /tmp/nelfie-target` 成功（21件）。
- `cargo +stable fmt --all -- --check` 成功。

## Stage 2 Platform

- [x] **S2-I01** `core.plugin.config.get`、`core.storage.kv.get` / `set` / `delete`、`core.bot-control.guild.plugin.list` を実装する。
- [x] **S2-T01** 設定とKVがGuild・Identityごとに分離され、同じIdentityの再起動後に取得できる。設定未登録時の空Object、KV未登録時の `none`、削除の結果を確認する。
- [x] **S2-T02** KVの読み書き・削除のGrantは別々に効き、Plugin一覧は許可されたGuildの情報だけを返す。
- [x] **S2-G** Platformの5操作すべてに実装と検証結果がある。

| Scope | 実装 | 検証 |
|---|---|---|
| `core.plugin.config.get` | [Platform](../../../src/plugin/platform.rs) | S2-T01 |
| `core.storage.kv.get`、`set`、`delete` | [Platform](../../../src/plugin/platform.rs) | S2-T01、S2-T02 |
| `core.bot-control.guild.plugin.list` | [Platform](../../../src/plugin/platform.rs) | S2-T02 |

実WASMによるローカルテストで設定・KVの復元とGuild隔離、個別Grant、空Object・未登録・削除、一覧のページ送りを確認しました。FS Databaseのバッチ復旧・再オープンも確認し、Stage 1完了後のWindows/Linux全体テスト各21件をもってS2-Gを確定しました。

設定とKVはFS Databaseの別レコードに保存し、KV更新でWASM本体を書き直しません。

証跡: Stage 1のWindows/Linux全体テスト（各21件、`cargo test --locked`）に包含。

## Stage 3 WASI

- [x] **S3-I01** CLI、Clock、Random、読み取り専用 `/package`、HTTP型操作、`http.client.send` を[公開操作表](../core-api.md#wasi)どおりに実装する。
- [x] **S3-I02** HTTPのOrigin制限、期限、取消と、InstanceごとのCPU・Memory・転送・同時実行上限を実装する。
- [x] **S3-T01** 同梱ファイルは対象Instanceだけが読み取れ、書込とルート外への解決は拒否される。CLIはホストの環境を公開せず、表にないWASI操作は実行されない。
- [x] **S3-T02a** ループバックのWASM Componentで送信Grant・許可Originの許可と拒否、リダイレクト抑止、送信Grant・Body読取Grantの取消、Timeout、Body破棄を検証する。
- [x] **S3-T02b** HTTP ResourceがプラグインごとのStore／ResourceTableに閉じ、別Instanceへ渡すAPIがないことを確認する。別Instanceの応答処理はS3-T03b2の実WASM試験で確認する。
- [x] **S3-T03a** 宣言済みBody上限超過、最初の応答Byte待ち、応答Body途中の低速受信、Body破棄でエラーまたは転送終了となることをループバックで検証する。
- [x] **S3-T03b1** 転送プールが4件で上限となり、拒否後の枠回収と別プールの独立性を単体テストで確認する。
- [x] **S3-T03b2** 実WASMで転送枠を使い切り、別InstanceのHTTP処理が継続し、Body完了後に元Instanceの枠が戻ることをループバックで検証する。
- [x] **S3-T03c** 標準のError型を持たないWASI操作の拒否が契約どおりTrapとなることをWASM Componentで検証する。
- [x] **S3-G1** 公開操作表からCatalogに生成されるWASI Scopeが63件である。
- [x] **S3-G2a** WASM probeで63操作すべての許可時の動作を呼び出し、検証表に対応付ける。
- [x] **S3-G2b** 実WASMで63操作すべてについて、対象Scopeだけを未許可にした呼出しが拒否される。
- [x] **S3-G2b1** CLI環境・Clock・Randomの14操作すべてについて、対象Scopeだけを外した実WASM呼び出しが該当操作名で拒否される。
- [x] **S3-G2b2** CLI標準入出力3操作と、Filesystemの未確認7操作を含む全8操作について個別に拒否を確認する。
- [x] **S3-G2b3** HTTP Types 35操作すべてについて、対象Scopeだけを外した実WASM呼び出しが該当操作名で拒否される。
- [x] **S3-G2b4** Grant取得後に継続中のClock wait・stdout／stderr Stream・Filesystem読取StreamをGrant取消で停止できることを検証する。HTTP送信・Body取消はS3-T02aに記録する。
- [x] **S3-G2c** 適用されるGuild・Instance・Origin・Resource境界違反を検証表に対応付ける。
- [x] **S3-G** WASIの63操作すべてに実装と検証結果がある。

CLI・Clock・Random・読取専用の同梱ファイル27操作と、HTTPの36操作を実装しました。同梱ファイルはホストのファイルシステムを使わず、起動世代のメモリ上で読み出します。実WASMで環境の隔離、標準入出力、時計・乱数の操作別認可、ファイルの列挙・読取・書込拒否・ルート外拒否を確認しました。HTTPはループバック試験でBot管理者承認、Origin・port一致、未承認通信の遮断、リダイレクト不追従、宣言サイズ上限、最初の応答Byte待ちとBody途中の低速受信Timeout、Body破棄、送信GrantとBody読取Grantの失効を確認しました。HTTP Resourceは各プラグインのStore内に保持され、他InstanceへのResource受け渡しAPIはありません。WASMの同時実行試験では、Aの応答Bodyを開いたまま別Instance Bが自分の応答を処理し、Body完了後にAも再送できることを確認しました。

| 対象Scope | 実装 | 検証 |
|---|---|---|
| `core.wasi.cli.environment.*`、`core.wasi.cli.exit.*` | [WASI](../../../src/plugin/wasi.rs) | 環境隔離と未宣言の終了ScopeによるTrapを実WASMで検証 |
| `core.wasi.cli.stdin.*`、`stdout.*`、`stderr.*` | [標準入出力](../../../src/plugin/stdio.rs) | 実WASMのStreamと終了Future |
| `core.wasi.clocks.*`、`core.wasi.random.*` | [WASI](../../../src/plugin/wasi.rs) | 実WASMの時計・乱数と具体Scopeの検査 |
| `core.wasi.filesystem.*` | [同梱ファイル](../../../src/plugin/package_fs.rs) | S3-T01の読取・隔離・書込とルート外の拒否 |
| `core.wasi.http.*` | [HTTP API](../../../src/plugin/http_api.rs)、[HTTP転送](../../../src/plugin/http_transport.rs) | ループバックでOrigin・権限・取消・Timeout・上限を検証。単体検証と実WASMでInstanceごとの4枠制限・回収・別Instanceからの継続を確認 |

### S3-G2a 正常経路の検証表

| 操作群 | 件数 | WASM検証 |
|---|---:|---|
| `cli.environment.*`、`cli.stdin.*`、`cli.stdout.*`、`cli.stderr.*` | 6 | `wasi_core_probe` |
| `cli.exit.*` | 2 | `exit_probe`。`exit` のstatus 0、`exit-with-code` のstatus 23 |
| `clocks.*` | 6 | `wasi_core_probe` |
| `random.*` | 5 | `wasi_core_probe` |
| `filesystem.*` | 8 | `package_fs_probe` |
| `http.client.send` | 1 | `http_core_probe` のループバック試験 |
| `http.types.*` | 35 | `http_core_probe` の型操作試験 |
| **合計** | **63** | Windows・Linuxで成功 |

対象Scopeだけを未許可にしたWASM呼び出しで、WASI 63操作すべてのScope拒否を確認しました。HTTP Typesの35操作は個別に対象を切り替えて検証しています。継続中のClock wait、stdout／stderr Stream、Filesystem読取Streamに対するGrant取消も確認済みです。HTTP送信Grant・Body読取Grantの取消はS3-T02aで検証済みです。

### S3-G2c 境界検証表

| 境界 | 検証内容 | 実WASM・単体試験 |
|---|---|---|
| Guild | Guild 1で承認したHTTP送信Scopeが、同じプラグインを使うGuild 2へ引き継がれない。Guild固有の同梱ファイルも他Guildから読めない。 | [`wasi_http_roundtrip_enforces_scopes_and_origins`](../../../tests/package.rs) はGuild 2からの送信を拒否し、ループバックに接続しない。 [`guest_package_preopen_is_private_read_only_and_scope_checked`](../../../tests/package.rs) はGuild 2からファイルが見えないことを確認。 |
| Instance | HTTP転送枠とWASI ResourceはInstanceごとに分離される。 | [`wasi_http_roundtrip_enforces_scopes_and_origins`](../../../tests/package.rs) で4枠を占有したGuild 1の間も別Instanceが完了し、Body完了後に元Instanceの枠が回復する。各起動のStore／ResourceTableに閉じ、Instance間でResourceを渡すAPIはない（S3-T02b）。 |
| Origin | Bot管理者が許可したOrigin・scheme・portだけへ送信できる。 | [`authorization_is_bound_to_guild_identity_and_generation`](../../../tests/package.rs) のOrigin照合と [`wasi_http_roundtrip_enforces_scopes_and_origins`](../../../tests/package.rs) の未許可Origin・redirect試験で外部接続なしを確認。 |
| Resource・Grant | HTTPのFields／Request／Response Resourceは作成Instanceの表とScope Grantに束縛され、取消後のBody読取を拒否する。 | [HTTP API実装](../../../src/plugin/http_api.rs)のStore内ResourceTable・lease検査と、同HTTP統合試験の送信Grant・Body読取Grant取消、Body終了を確認。 |

Windows（MSVC）とLinux（GNU、Docker）の全体テストは各21件成功しました。HTTP Types 35操作の拒否試験とGuild境界試験を含むHTTP統合テスト、Clock wait・stdout／stderr・Filesystem読取StreamのScope取消も両OSで成功しました。`cargo +stable fmt --all -- --check` も成功しています。HTTPのOrigin・取消・低速受信とBody破棄、WASM Componentによる`exit`／`exit-with-code`の許可時Trap・Scope拒否Trap、転送上限時の別Instance継続と枠回収後の再送まで検証しました。WASI 63操作の許可経路は操作別の検証表に記録済みです。Stage 2完了後、S3-Gを確定しました。

証跡（2026-11-21、ローカル実行）

- Windows（MSVC）: `cargo test --locked` 成功（21件）。
- Linux（GNU、Docker）: `cargo test --locked --target-dir /tmp/nelfie-target` 成功（21件）。
- `cargo +stable fmt --all -- --check` 成功。

## Stage 4 Discord参照・変更・Event

- [x] **S4-I01a** `Registry::set_twilight_client` から渡すREST ClientをInstance起動時に接続し、Scope付きHost APIを追加できるようにする。
- [x] **S4-I01b1** Plugin専用Roleを空権限で作成し、Guild・Identityとの対応を永続化する。Role作成・登録・アンインストール後にRole削除が失敗した場合はGuild・Role IDを永続キューに残し、NotFoundを成功扱いとしてCore起動時に再試行する。
- [x] **S4-I01c** Discord Gateway接続とイベント配送の所有権・終了処理を実装する。
- [ ] **S4-I01b2** Plugin側の仮想権限を専用Roleから計算し、Channelでは `@everyone` の拒否、専用Roleの拒否、許可の順に適用する。Bot自身の権限と必要なIntentは別に確認し、不明な場合は拒否する。Bot `ADMINISTRATOR` はDiscord権限とChannel上書きを迂回するがScope Grantは迂回しない。
  - [ ] **S4-I01b2a** 専用RoleとBot自身のGuild権限・Channel上書きを別々に計算する。Pluginには `@everyone` の権限を加えず、Plugin Roleの`ADMINISTRATOR`も認めない。Botの実効`ADMINISTRATOR`はDiscord権限を満たす。欠落Role・不明な上書きは拒否する。既存の権限境界テストを更新したが、今回の変更後は未実行。
  - [x] **S4-I01b2b** Channelの可視性とメッセージ履歴取得にPlugin・Bot双方の権限を適用し、一覧では権限のないChannelを除外する。Threadは親Channelの上書きを使い、Private ThreadはBotの参加または `MANAGE_THREADS` を確認する。
  - [x] **S4-I01b2c** GatewayでIntentの受理状態を確認し、Message Content IntentがREADY/RESUMEDで確認できない間は本文を返さない。
- [x] **S4-I01b3** Role削除・更新を検出して権限を再評価し、Role削除時は対象Instanceを停止する。
- [x] **S4-I02a** `guild.get`、`guild.channels.list`、`channel.get`、`message.get`、`message.list` を実装し、対象ChannelのGuild所属とPlugin・Bot双方の実効権限を確認する。権限のないChannelは一覧から除く。
  - [x] **S4-I02a1** 5操作をScope付きLinkerへ接続し、Guild所属、可視性、履歴権限を実装する。
- [x] **S4-I02a2** 実WASM Componentを通した各操作の許可・拒否、Message Content Intent不足時の本文非公開を確認する。
- [x] **S4-I02b** `message.send` / `edit` / `delete`、`attachment.read`、Reaction、Thread、Member、BanのREST操作を実装する。
  - [x] **S4-I02b1** `message.send` を実装し、全フィールドと追加権限を送信前に検証する。
  - [x] **S4-I02b2** `message.edit` を実装し、Bot投稿の編集と許可された埋め込み抑止だけを行う。
  - [x] **S4-I02b3** `message.delete` を実装し、Bot投稿と他者投稿で必要権限を分けて事前検証する。
  - [x] **S4-I02b4** `attachment.read` をGuild・Message・Channelに束縛したStreamとして実装する。
  - [x] **S4-I02b5** Reaction追加・解除とPublic / Announcement Thread作成を実装する。
  - [x] **S4-I02b6** Member参照、Kick、Ban作成・解除を権限とRole階層の検証付きで実装する。
- [x] **S4-I02c** `event.subscribe` を実装し、承認済みのイベントだけを配送する。
- [x] **S4-T01a** 単体境界テストでChannelのGuild一致と履歴CursorのGuild・Identity・起動世代・Channel束縛を確認する。
- [x] **S4-T01b** WASM Componentを通し、Grant拒否、Discord権限とRole境界、Cursor再利用、Intent不足時の本文非公開、イベントの配送・破棄・失効を検証する。
  - [x] **S4-T01b1** 権限計算のRole上書き順、BotのGuild Role・Member上書き、管理者権限の分離、欠落・未知入力の拒否とAPI側の可視性・履歴ゲートを単体テストする。
  - [x] **S4-T01b2** 実WASM ComponentからDiscord APIを呼び、Scope・Role・Bot権限の境界とIntent不足時の結果を検証する。
  - [x] **S4-T01b3** 実WASM Componentで添付StreamのMIME・長さ・内容、Scope拒否、履歴権限不足、Intent不足、対象添付なしを確認する。
  - [x] **S4-T01b4** 同じComponent検証にReaction追加・解除、Thread作成、追加権限不足による変更未実行をまとめて確認する。
  - [x] **S4-T01b5** 同じComponent検証にMember参照、Kick、Ban作成・解除、Plugin/Bot権限、Owner拒否、Role階層、履歴削除上限をまとめて確認する。
  - [x] **S4-T01b6** 同じComponent検証にイベント種別・Channel絞り込み、Stream破棄、Grant取消、Scope拒否をまとめて確認する。
- [x] **S4-T01c** Gateway未接続中のIntent拒否、READY後のMessage Content Intent許可、Gateway切断・Session無効化時のIntent失効、専用Role削除時のInstance停止をローカル境界テストで確認する。
- [x] **S4-T02** 送信・編集・削除は、1フィールドまたは対象に権限不足があればDiscordへの変更要求が0件となる。事前確認後のDiscord側失敗は型付きErrorで返る。
  - [x] **S4-T02a** 送信のScope、Plugin/Bot権限、返信先、各追加権限不足でBackendの送信呼出しが0件となる。
  - [x] **S4-T02b** 編集の対象投稿・Embed・添付・Mention権限を事前確認し、拒否時はBackendの編集呼出しが0件となる。
  - [x] **S4-T02c** 削除のScope、Plugin/Bot履歴権限、他者投稿の管理権限不足でBackendの削除呼出しが0件となる。
  - [x] **S4-T02d** 事前確認を通過後のBackend失敗をWITの型付き `upstream` Errorとして返す。
- [x] **S4-T03** Role作成に失敗した導入は登録されず、専用Roleの削除で対象Instanceが停止する。
- [x] **S4-G** RESTとEventの17操作すべてに実装と検証結果がある。

実装状況（2026-11-21）：`DiscordGateway::start` はTwilight 0.18の単一Shardと対応するREST Clientを所有し、Gatewayイベントを容量256のbroadcast streamへ配送します。Plugin単位の受信側は遅延時に `Lagged` を検知できます。終了時は通常Closeを送り、最大3秒でGateway Taskの終了を待ちます。接続前にRing TLS Providerを設定し、ホストが先にProviderを選択済みならその設定を保ちます。`READY` / `RESUMED` で受理済みIntentを記録し、CloseまたはSession無効化で破棄します。Message Content Intentはこの確認後だけ利用可能とし、未確認ならREST Messageの `body` を隠します。Role削除時はGuildとRole IDが一致するInstanceを停止して無効状態を保存し、Role更新後の権限はREST API呼出しごとにRole一覧を再取得して反映します。無効状態の保存に失敗した場合も実行中Instanceは停止しますが、再起動後の無効化は保証できません。Gateway起動・切断、Intent状態、Role削除のローカル境界テストを追加しました。Stage 7の実Guild試験でGateway READY、Intent確認、Event購読開始とMarker由来イベント配送まで確認しました。

`discord_read_probe` の実WASM Componentから `guild.get`、`guild.channels.list`、`channel.get`、`message.get`、`message.list` を呼び、全Scope許可・Scope未承認、Plugin Role、PluginとBotそれぞれの履歴権限不足、本文が非公開の応答、複数ページのCursorを検証しました。Scope拒否時はBackend呼出しが発生しないことも確認しています。本文非公開ケースはBackendから本文なしのDiscord応答を返し、WIT上で `option<message-body>` の `none` として見えることを確認します。Intent確認による本文ゲート自体はTwilight変換とGateway状態の単体テストで確認しています。Stage 7ではMarker Messageの `message.get` を確認しましたが、Guild/Channel一覧取得と履歴ページングの実Guild確認は未実施です。

`message.send` はチャンネル種別に応じた送信権限とEmbed・添付・返信・TTS・Poll・外部Sticker・全体Mentionの追加権限をREST呼出し前に確認します。Guildと返信先の一致、入力値、添付名・宣言サイズも確認し、添付はWASI 0.3 Streamから合計16 MiB・最大10件まで読み、完了Futureと宣言長を照合してから送信します。Twilightのリクエスト検証もHTTP送信前に行います。`message.edit` は対象MessageとBot IDを先に確認し、Bot自身の投稿だけ編集できます。他者の投稿は `MANAGE_MESSAGES` がある場合の埋め込み抑止だけに制限します。Componentテストで複合フィールド付き送信・編集、Plugin/Bot権限不足、各追加権限不足、外部Sticker不足、他者投稿の編集拒否と埋め込み抑止を確認しました。事前確認後のBackend失敗がWITの `upstream` Errorとして返ることも確認しました。Stage 7では実Guildのテキスト送信と添付アップロードを確認しましたが、編集・削除と添付読取を含む一連の実Guild確認は未完了です。

`reaction.add` / `reaction.remove-own` はChannel可視性・履歴権限とMessageのGuild・Channel所属を確認します。追加時はDiscord応答に含まれるReaction数とBot自身の状態から `ADD_REACTIONS` の要否を判定し、別GuildのCustom Emojiには `USE_EXTERNAL_EMOJIS` を要求します。解除APIはBot自身のReactionだけを対象とします。`thread.create` はGuild Text / Announcement Channelを親にし、Public Threadは `CREATE_PUBLIC_THREADS`、Private Threadは `CREATE_PRIVATE_THREADS` をPlugin RoleとBotの両方に要求します。既存Message指定時は同Guild・同ChannelのMessageと `READ_MESSAGE_HISTORY` を確認し、Public / Announcement Threadだけを作ります。Private ThreadはMessageなしに限ります。作成結果のGuild・親Channel・ID・種別を検証します。既存の `discord_read_probe` Component検証にThreadのMessage由来Public・単独Public・単独Private、Scope拒否、履歴権限拒否、Thread作成権限不足をまとめて確認しました。実Discord接続は未確認です。

`message.delete` は削除前にGuild、Channel、履歴権限と対象Messageを確認します。Bot自身の投稿だけならそのまま削除し、他者の投稿にはPlugin RoleとBotの両方で `MANAGE_MESSAGES` を要求します。WASM ComponentテストでScope拒否とPlugin/Botの履歴権限不足時に削除REST要求が0件であること、Bot自身の投稿と管理権限付き削除が成功することを確認しました。

`attachment.read` はScope、Guild、Channel、Message、添付IDを順に確認し、Plugin RoleとBotの両方に `VIEW_CHANNEL`・`READ_MESSAGE_HISTORY` を要求します。Message Content Intentが使えない場合は添付URLを要求せず `content-unavailable` を返します。DiscordのMessage応答から対象添付のメタデータを取得し、HTTPSのDiscord CDNホストに限ってリダイレクトなしでダウンロードします。メタデータと実データの長さを一致させ、16 MiBを上限としてWASI 0.3のByte Streamと完了Futureを返します。実WASM ComponentでMIME・長さ・内容、Scope拒否、Plugin/Botの履歴権限不足、Intent不足、添付ID不在を確認しました。実Guildでの添付CDN読取は未確認です。

`member.get` はGuild Memberを1人取得し、Gatewayの `GUILD_MEMBERS` Intentに依存しません。`member.kick` と `ban.create` はPlugin専用RoleとBotの両方に対応する権限があることを確認してからDiscord変更を行います。Guild所有者・Bot自身を拒否し、Guild内Memberへの操作では対象の最高Roleが両方の操作主体より下かを確認します。同じ位置のRoleは小さいIDを上位として比較し、欠落Roleは拒否します。GuildにいないユーザーへのBanは許可し、Ban解除は `BAN_MEMBERS` 権限だけを確認します。理由は512文字、削除履歴は0〜604,800秒に制限します。実WASM ComponentでMember応答、Kick、Guild内外へのBan、Ban解除、権限不足、Owner・Bot・上下Roleの拒否、削除履歴上限をまとめて確認しました。実Discord接続は未確認です。

GatewayをIntent・Role・Event APIの前提として、Stage 4内の依存順を修正しました。`main` は `DISCORD_TOKEN` とFSデータディレクトリからRegistryを開き、Gatewayを起動します。Message Content Intentは `NELFIE_MESSAGE_CONTENT_INTENT=true` の明示設定時だけ要求します。

`event.subscribe` は承認済みScopeと確認済みIntentを検査し、イベント種別・Guild・閲覧可能Channelで絞ったWASI 0.3 Streamを提供します。Message本文は送らず、Message参照・Button押下・ModalのText Input値・Voice状態を配送します。購読のキューは64件で、Gateway欠落・切断、権限変更、Intent失効、キュー満杯で `unavailable` として終了します。Grant取消では `cancelled` となり、Streamまたは完了Futureの破棄で購読を止めます。Component検証では購読したまま別Discord APIを呼べることも含め、Channel絞り込み、配送、Scope拒否、Stream破棄、Grant取消を確認しました。Stage 7では実GuildのMarker Message配送まで確認しました。Button、Modal、Voice状態イベントは同試験で未確認です。

`guild.get`、`guild.channels.list`、`channel.get`、`message.get`、`message.list` はScope付きでLinkerへ接続し、Twilight HTTP Clientから取得します。Channel取得前にGuild所属を確認します。Channel可視性とメッセージ履歴取得では最新のGuild Role一覧、Bot MemberのRole一覧、Channelの上書きを取得し、専用RoleとBotの実効権限を別々に計算します。Channel一覧は両方に `VIEW_CHANNEL` がある項目に絞り、Channel参照とメッセージ取得は可視性を、履歴取得はさらに `READ_MESSAGE_HISTORY` を確認します。Threadは親Channelの上書きを使い、Private ThreadはBotの参加または `MANAGE_THREADS` を求めます。未知の上書き、Role欠落、取得できない上書きは許可側へ倒しません。`register_with_discord` はパッケージ検証後に空権限の専用Roleを作り、Role IDをPluginレコードと同じDB更新で保存します。Role作成失敗時は未登録のまま、DB更新失敗時は作成済みRoleの削除を試みます。既存IdentityへのRole後付け、同一Identity更新時のRole再利用、再起動後のRole ID復元もモックDiscordで確認しました。Role作成とRegistry登録の本番管理経路は未完了です。補償削除自体がDiscord側で失敗した場合、Roleが残る可能性があります。

| 操作 | 実装 | 検証 |
|---|---|---|
| `guild.get`、`guild.channels.list`、`channel.get` | [Discord API](../../../src/plugin/discord_api.rs)、[Twilight接続](../../../src/plugin/twilight_discord.rs) | 実WASM Componentからの成功・Scope拒否・専用Role境界 |
| `message.get`、`message.list` | [Discord API](../../../src/plugin/discord_api.rs)、[Twilight接続](../../../src/plugin/twilight_discord.rs) | 実WASM ComponentでPlugin/Bot履歴権限、ページCursor、本文なし応答。CursorのGuild・Identity・起動世代・Channel束縛は単体テスト |
| `message.send`、`message.edit` | [Discord API](../../../src/plugin/discord_api.rs)、[Twilight接続](../../../src/plugin/twilight_discord.rs) | 実WASM Componentで複合フィールド、添付Stream、Role権限、追加権限、他者投稿の編集制限。拒否時のBackend変更呼出し0件、Upstream Errorの型保持 |
| `message.delete` | [Discord API](../../../src/plugin/discord_api.rs)、[Twilight接続](../../../src/plugin/twilight_discord.rs) | 実WASM Componentで自身の投稿、他者投稿の`MANAGE_MESSAGES`、拒否時に変更要求が0件 |
| `attachment.read` | [Discord API](../../../src/plugin/discord_api.rs)、[Twilight接続](../../../src/plugin/twilight_discord.rs) | 実WASM ComponentでStreamのMIME・長さ・内容、Scope・履歴権限・Intent境界、添付ID不在。CDN URLのHTTPS・ホスト・ポート許可単体テスト |
| `member.get`、`member.kick`、`ban.create`、`ban.delete` | [Discord API](../../../src/plugin/discord_api.rs)、[権限計算](../../../src/plugin/discord_permissions.rs)、[Twilight接続](../../../src/plugin/twilight_discord.rs) | 実WASM Componentでプロフィール、成功操作、Scope・Plugin/Bot権限、Owner・Bot拒否、Role順位、Guild外Ban、秒数上限 |
| `event.subscribe` | [Discord API](../../../src/plugin/discord_api.rs)、[Gateway](../../../src/plugin/gateway.rs) | 実WASM Componentで購読中のAPI呼び出し、イベントとChannel絞り込み、Stream破棄、Scope拒否、Grant取消。実GuildでREADY・Marker Message・Button・Voiceイベント配送を確認。ModalはInteraction Component検証で確認 |
| Message Content Intent | [Gateway](../../../src/plugin/gateway.rs)、[Twilight接続](../../../src/plugin/twilight_discord.rs) | 未確認・非要求・確認済みIntentの本文ゲート、Session失効 |
| Gateway起動とRuntime設定 | [起動処理](../../../src/main.rs)、[Gateway](../../../src/plugin/gateway.rs) | Token必須、FS保存先、Message Content Intentの明示Opt-in |
| Plugin・Bot権限計算とChannel可視性 | [権限計算](../../../src/plugin/discord_permissions.rs)、[Discord API](../../../src/plugin/discord_api.rs)、[Twilight接続](../../../src/plugin/twilight_discord.rs) | 上書き順・Bot Member権限・管理者分離・欠落Role拒否・履歴権限ゲート |
| Plugin専用Roleの作成・永続化 | [Registry](../../../src/plugin/registry.rs)、[Twilight接続](../../../src/plugin/twilight_discord.rs) | Role作成失敗・DB失敗時の補償削除、同一Identity更新、FS再起動復元 |
| GatewayとRole削除時の停止 | [Gateway](../../../src/plugin/gateway.rs)、[Registry](../../../src/plugin/registry.rs) | 受理Intentの状態遷移、削除Roleに対応するInstanceの永続停止、DB失敗時も実行中世代を停止 |

直近のローカル検証（2026-11-22）

- `cargo +stable check --locked --tests --target-dir target\wasi-api-verify -j 2` 成功。
- `cargo +stable test --locked moderation_respects_owner_and_both_role_hierarchies -j 2` 成功（1単体テスト）。
- `cargo +stable test --locked discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component -- --nocapture` 成功（1 WASM Component統合テスト、196秒）。
- `cargo +stable test --locked discord_event_subscription_filters_events_and_cancels_after_drop_or_grant_revocation_in_a_component --target-dir target\wasi-api-verify -- --nocapture` 成功（1 WASM Component統合テスト、27秒）。
- `cargo +stable fmt --all -- --check` 成功。ビルド・テストは既存Proc Macro DLLのファイルロックを避けるため `target\wasi-api-verify` を使用。

Guild所属・Scope Grant・Cursor、読み取り・書き込み・Reaction・Thread・Member・Ban・Event APIのローカル境界は検証済みです。旧Stage 4のGuild実地確認案はStage 7の単一統合試験に集約しました。GuildのRole・メンバー・Ban境界はローカルComponent検証で確認し、実Guildではメッセージ・Event・Interaction・Voiceの代表経路を確認します。Kick/BanはローカルComponent検証で扱います。

参照：Discordの[Permission計算とThreadの継承](https://docs.discord.com/developers/topics/permissions)、[Privileged Intents](https://support-dev.discord.com/hc/en-us/articles/6207308062871-What-are-Privileged-Intents)。

証跡（2026-11-21、ローカル実行）

- Windows（MSVC）: `cargo test --locked -j 1` 成功（37件）。
- Linux（GNU、Docker）: `cargo test --locked --target-dir /tmp/nelfie-target -j 1` 成功（37件）。
- `cargo +stable fmt --all -- --check` 成功。

## Stage 5 Interaction・Command

- [x] **S5-I01** `core.discord.interaction.*` の7操作を実装し、IDの所有者と期限、初回応答の一意性、添付の所属をCoreで管理する。
  - [x] **S5-I01a** Gatewayから受けたInteractionをPlugin・起動世代に束縛した期限付きContextとして保持し、上限と期限切れの回収を行う。
  - [x] **S5-I01b** `respond` / `defer` / `update` / `modal.open` の初回応答をInteraction種別に応じて一度だけ受け付ける。
  - [x] **S5-I01c** `original.edit` / `followup.send` / `attachment.read` を同じ所有者・期限・Interactionに束縛する。
- [x] **S5-I02 (retired)** 初期設計のGuild Command Extension API。2026-12-04にCore-owned Command機能へ移し、WIT操作とSDK公開面を削除した。後継はStage 8 S8-I02d。
  - [x] **S5-I02a (retired)** ManifestのCommand定義をGuild Commandへ変換し、RootとCommand IDを永続化する初期実装。
  - [x] **S5-I02b (retired)** Gateway Interactionを選択中Routerへ送り、`command.execute` から対象Command Pluginへ渡す初期実装。
  - [x] **S5-I02c (retired)** PluginからGuild Commandを `list` / `upsert` / `delete` する初期API。
- [x] **S5-T01** 種別ごとの初回応答、編集、追加送信、添付取得を通す。二重応答、期限切れ、別Instance、別Interactionの添付を拒否する。
  - [x] **S5-T01a** 1つのWASM Component統合テストで初回応答、Defer後の編集、Followup、Modal、添付を通す。
- [x] **S5-T02 (retired)** 旧Router構成でRoot衝突、Guild境界、応答状態を確認した。現行Core実装の同等Runtime確認はS8-I02d。
  - [x] **S5-T02a (retired)** 初期WASM統合テストでGuild分離、Root衝突、Router→CommandのInvocationとDefer状態引継ぎを通した。
- [x] **S5-G** Interaction操作は維持する。旧Command登録APIの実装・検証記録は履歴であり、現行仕様はStage 8 S8-I02dを参照する。

Interactionの初回応答はGateway受信から3秒以内、Interaction Tokenは15分間有効です。期限とCallback種別は[Discord Receiving and Responding](https://docs.discord.com/developers/interactions/receiving-and-responding)に従います。

証跡（2026-11-22、ローカル実行）

- `cargo +stable check --locked --tests --target-dir target\wasi-api-verify -j 2` 成功。
- `cargo +stable test --locked --lib discord_commands_sync_per_guild_and_route_through_wasm_plugins --target-dir target\wasi-api-verify -j 2 -- --nocapture` 成功（1件）。2 Guildの登録・削除、Command定義変換、Root衝突、Guild境界、Router→Command配送とDefer後の応答を確認。
- `cargo +stable test --locked --lib discord_interaction_context_enforces_acknowledgement_expiry_and_instance_attachment_ownership_in_a_component --target-dir target\wasi-api-verify -j 2 -- --nocapture` 成功（1件）。初回応答、期限、別PluginからのInteraction ID利用拒否、別Interaction添付の拒否を確認。

## Stage 6 Voice

- [x] **S6-I01** `core.discord.voice.join`、`leave`、`state.get`、`audio.send`、`audio.receive` を実装し、VCの所有Instanceと音声StreamをCoreで管理する。
- [x] **S6-T01** 接続・状態参照・指定PCMでの送受信・切断を通す。別所有者からの利用、必要なDiscord権限の不足、PCM形式の不一致を拒否する。
- [x] **S6-T02** 切断・Grant取消・Instance停止によって送受信Streamが終了し、同じGuildの接続枠と資源が解放される。
- [x] **S6-G** Voiceの5操作すべてに実装と検証結果がある。

証跡（2026-11-22、ローカル実行）

- `cargo +stable check --locked --tests --target-dir target\wasi-api-verify -j 2` 成功。
- `cargo +stable test --lib discord_voice_apis_enforce_permissions_pcm_ownership_and_stream_cancellation_in_a_component -- --test-threads=1` 成功（1件）。WASM Componentを通し、状態取得・接続・切断、PCM送受信、無効フレーム、Discord権限、別Instanceの所有権拒否、送受信Grant取消、Instance停止時の接続解放をまとめて確認。
- API統合テストはVoice Backendを差し替えたローカル検証。Stage 7の実Guild一括試験でTwilight Gateway、Songbird音声の送受信・切断まで確認済み。

## Stage 7 Core完了

- [x] **S7-T01** WITとWASI操作表を実装・テスト一覧に照合する。100操作すべてで成功・拒否が確認でき、未登録・未実装・仮実装・未実行の項目が0件である。
- [ ] **S7-T02** WASM/ZIPの導入、承認、API利用、取消、更新・削除、再起動を通す。状態・資源が他Instanceへ漏れず、終了した旧世代の処理が復活しない。Core独自の資源上限を実測し、依存ライブラリの上限は適用箇所と値を監査する。2026-12-05の資源方針変更後、epoch yieldと256 MiB Memory上限の再検証が必要。
- [x] **S7-M01** テストGuildでWASMテストComponentを使い、専用Role、Core REST API（メッセージ送受信・編集・削除・添付CDN取得を含む）、イベント配送、Buttonからの元Message更新とFollowup、VC送受信・切断を確認する。添付編集では既存添付を残したまま新規添付を追加できることも確認する。
- [x] **S7-G** Coreの全操作とLifecycleの検証結果が揃う。配布用Pluginの実装を開始できる。

### S7-T02 Lifecycle・隔離・資源上限

- [x] WASMでの承認・Grant、Component API利用、設定/KVの再起動後の保持、Guild間分離を `platform_api_persists_data_and_isolates_guilds` で確認する。
- [x] 同テスト内で同一IdentityのZIP更新後に新世代のComponent APIを実行し、旧世代Accessの失効、削除時のAccess失効、再起動後の削除状態を確認する。ケースを増やさず、既存のComponent統合テストにLifecycle経路をまとめた。
- [x] `authorization_is_bound_to_guild_identity_and_generation` と既存のEvent / Voice統合テストで、Grant取消・Guild/Identity境界・処理取消・Instance終了時の解放を確認する。
- [ ] `plugin_runtime_enforces_linear_memory_limit` で、実Componentの線形Memoryが4096ページ（256 MiB）まで増加した後に上限で止まることを測定する。Fuel停止検証は廃止し、通常Jobの時間上限・取消とepoch yieldの連携を確認する。
- [x] `wasi_http_roundtrip_enforces_scopes_and_origins` で、同一Instanceの4転送枠、5件目の保留、別Instanceの独立枠を実Componentで確認する。
- [x] Wasmtime StoreLimiter、ResourceTable、Plugin/Gateway/Event/Voiceのbounded channelとSemaphoreを実装箇所で照合し、上限値と適用単位を記録する。依存ライブラリのコンテナ上限を再テストするケースは増やさない。

| 上限 | 設定値 | 確認状況 |
|---|---:|---|
| WASM実行のyield | Engine epochを10 msごとに進め、Storeごとに1 tickごとにyield | Fuel計測なしでCPU-boundなJobをasync Runtimeへ戻す。命令数ベースの決定的なCPU上限ではない |
| 線形Memory | 64-bit hostのみ。Plugin Storeあたり256 MiB（4096ページ）、1 Memory | 実Component上限の再検証待ち。Wasmtime StoreLimiterへ適用 |
| 仮想Memory配置 | 4 GiB reservation + 4 GiB guard、base relocationなし、Native signal traps | 64-bit Linuxを前提にvirtual-memory bounds-check elisionを有効化。予約は仮想領域で物理Memory上限ではない |
| WASM compile optimization | Rust Release opt-level 3 + fat LTO + 1 codegen unit + SIMD128、Wasmtime Cranelift Speed + Backtracking | 設定適用をSourceで確認。Runtime性能の実測は未実施 |
| Store内Instance / Memory / Table / Table要素 | 64 / 1 / 32 / 16,384 | [execution.rs](../../../src/plugin/execution.rs) でStoreLimiterへ適用 |
| WASI ResourceTable | 1,024項目 | [execution.rs](../../../src/plugin/execution.rs) で各Storeへ適用 |
| Plugin実行 | Queue 16件 + 実行中16件まで | [execution.rs](../../../src/plugin/execution.rs) のPlugin別mpsc容量とWorker上限 |
| Gateway Event / Command dispatch | Broadcast 256件 / 同時dispatch 64件 | [gateway.rs](../../../src/plugin/gateway.rs) のbounded channel / Semaphore |
| Event subscription / Voice PCM | 64件 / 送信2・受信64件 | [discord_api.rs](../../../src/plugin/discord_api.rs) と [discord_voice.rs](../../../src/plugin/discord_voice.rs) のbounded channel |
| HTTP転送（Instanceごと） | 4 | [http_transport.rs](../../../src/plugin/http_transport.rs) の4件保持・5件目待機・Instance分離Component検証 |

旧Fuel/32 MiB設定での証跡（2026-11-22、ローカル実行。2026-12-05に資源方針を更新したため、現在の上限に対する証跡ではない）

- `cargo +stable test --locked --test package platform_api_persists_data_and_isolates_guilds -- --nocapture` 成功（1件）。ZIP更新・旧世代失効・削除後再起動まで含む既存Component統合テスト。
- `cargo +stable test --locked --test package loads_component_and_package_with_same_identity -- --nocapture` 成功（1件）。WASM/ZIP導入時のIdentity同一性とCore Scope数を確認。
- `cargo +stable test --locked --test package plugin_runtime_enforces_fuel_and_linear_memory_limits -- --nocapture` 成功（1件）。当時は20,000,000 Fuelと32 MiBのMemory境界を実行経路で確認。
- `cargo +stable test --locked --test package` 成功（15件、227.39秒）。Lifecycle通知Channelを容量2へ限定した後の全Package統合テストで、HTTP型Scope拒否、4転送枠、Fuel/Memory境界、ZIP更新・失効・再起動を再確認。
- `cargo +stable test --locked --lib discord_voice_apis_enforce_permissions_pcm_ownership_and_stream_cancellation_in_a_component -- --test-threads=1` 成功（1件）。Lifecycle通知経路変更後もVoice Component統合を確認。
- 全Packageテストの後、Voice Component統合テストもLifecycle通知Channel容量2の状態で再実行して成功。
- Wasmtime/Tokioのコンテナ境界値は採用ライブラリの上限機構へ委譲し、Nelfie側では設定適用箇所を監査した。旧方針ではFuel・Memory・HTTP転送挙動をComponent統合で実測済み。

2026-12-05変更: 20,000,000 Fuelによる命令数制限を撤去し、Wasmtime epoch interruptionで10 msごとに実行をyieldする。Command/APIの時間上限と取消で通常Jobを止める。Plugin Storeの線形Memory上限を256 MiBへ引き上げ、1 Memoryへ制限する。64-bit hostで4 GiB reservation + 4 GiB guard、memory relocationなし、SIMD128、Cranelift Speed、fat LTOを設定した。Core Release BuildとSDK Buildが成功し、14 PluginのWASM/ZIPを`target/fresh-install`へ再生成。28成果物のSHA-256とZIP整合性を確認した。変更後のPackage Loader、epoch yield、Memory境界、仮想Memory guard、Runtime性能の実測は未実施。

実施証跡（2026-12-05）: `cargo +stable fmt --all`、`cargo +stable check --locked --package Nelfie`、Core Release Build（7分21秒）、SDK Release Buildが成功。14 Built-in PluginのWASM / ZIPを`target/fresh-install`へ生成し、28成果物のSHA-256と全ZIPのCRC整合性を確認。配布Directoryは`700`、OpenAI Keyを含み得るZIPは`600`。新Coreを通常DBで再起動し、64-bit Wasmtime設定のEngine初期化、Discord Gateway Ready、Plugin 1件の起動を確認。テストと実Voice再生は未実施。全PluginのLoader受理、256 MiB境界、epochによる取消、guard page trap、Runtime性能測定は継続確認が必要。

### S7-T01 操作カバレッジ

| Scope群 | 操作数 | 実装との照合 | 成功・拒否の検証 |
|---|---:|---|---|
| `core.plugin.*`、`core.storage.kv.*`、`core.bot-control.guild.plugin.list` | 5 | [WIT](../wit/platform.wit) と [Platform](../../../src/plugin/platform.rs) の5Scopeが一致 | `platform_api_persists_data_and_isolates_guilds` で設定・KV・一覧、Guild分離、KV Grant拒否を確認 |
| Discord参照・変更・Event | 17 | [Discord WIT](../wit/discord.wit) と [Discord API](../../../src/plugin/discord_api.rs) / [Twilight](../../../src/plugin/twilight_discord.rs) | `discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component`、`discord_event_subscription_filters_events_and_cancels_after_drop_or_grant_revocation_in_a_component` |
| Interaction | 7 | Discord WITの6応答操作と添付読取をLinker・所有者・期限管理へ照合 | `discord_interaction_context_enforces_acknowledgement_expiry_and_instance_attachment_ownership_in_a_component` |
| Voice | 5 | Discord WIT・[Voice API](../../../src/plugin/voice_api.rs)・[VoiceHub](../../../src/plugin/discord_voice.rs) | `discord_voice_apis_enforce_permissions_pcm_ownership_and_stream_cancellation_in_a_component` |
| WASI 0.3 | 63 | [公開操作表](../core-api.md#wasi)からCatalogを構成し、WASI Linkerへ照合 | S3-G2a / S3-G2bの正常・Scope拒否表と `tests/package.rs` のEnvironment/Clock/Random、Exit、Filesystem、HTTP検証 |
| **Stage 7基準の合計** | **100** | Core WIT 37 + WASI 63 | 各StageのWASM Component検証と共通Scope認可経路 |

Guild Slash Command登録・配送はCore基盤処理のためWIT Scopeを持ちません。初期設計でDiscord WITに置いた3 ScopeとPlugin RouterはStage 5 / 7から退役し、後継のCore同期・直接配送はStage 8 S8-I02dで追跡します。

証跡（2026-11-22、ローカル照合）

- `cargo +stable test --locked --test package loads_component_and_package_with_same_identity -- --nocapture` はStage 7完了時点でCatalogのCore Scope 100件、WASI Scope 63件を確認しました。Stage 8ではSocket操作とmainline機能に必要なCore Scopeを追加しています。
- Discord WITの32個のScope名と `discord_api.rs` / `voice_api.rs` の認可Scope名が全件一致。Platform WITの5個も `platform.rs` の認可Scope定義に一致。
- 100操作の個別ケースはStage 2〜6とS3-G2a / S3-G2bの既存Component検証を対応付けた。各操作に同じテストを増やさず、Scope拒否は共通認可経路、API固有拒否は各StageのContext検証で確認する。
- ここで照合したCore APIの試験Backendはローカル用。実GuildでGateway、Message/Event、添付、Interaction、Songbird音声の一括経路を修正後にPASSした。

### S7-M01 実Guild検証の準備

Discord確認は一つの専用テストGuildでまとめて行い、APIごとのGuildテストを量産しない。

- [x] [discord_live.rs](../../../tests/discord_live.rs) に実Guild確認を1本だけ用意する。通常の `cargo test` では実行せず、`--ignored` を指定したときだけDiscordへ接続する。
- [x] [discord_stage7_live_probe.rs](../../../tests/fixtures/runtime-probe/examples/discord_stage7_live_probe.rs) で、Marker Message・添付・Button・Voiceの操作を一つのWASM Componentにまとめる。
- [x] Runnerが添付読取・編集、Button Interaction、Voice参加・発話の進行段階を表示し、タイムアウト時に最後の待機段階を報告する。
- [x] ComponentとテストRunnerをGuild接続なしでビルド・型確認する。
- [x] 更新したStage 7 Componentを既存のRegistry検証で読み込み、宣言Scopeの登録・承認が通ることを確認する。
- [x] 既存のCore Component統合テストを拡張し、`message.edit` の添付追加時に `keep-attachments` 省略で既存添付IDが保持されることを確認する。
- [x] 専用Botの認証・Gateway接続、Message Content Intent、Plugin Role作成と権限付与、Scope承認、Event購読の開始、READY通知まで確認する。
- [x] Marker Message Eventの配送・本文取得、テキスト送信、添付アップロードを実Guildで確認する。
- [x] `message.get` での添付メタデータ取得とCDN読取、既存添付を保持する追加編集、新規添付のCDN読取、削除、Button Interactionによる元Message更新・Followup、Songbird送受信・切断を、修正後の一括プローブでテストGuildにて最後まで確認する。

実行前にまとめて用意するもの:

- 専用GuildのテキストChannelとVoice Channel。両方が同じGuildにあり、作成されるPlugin RoleをChannel上書きで拒否しないこと（専用ChannelをGuild内で通常公開する形が簡単）。テスト参加者はテキスト投稿・Button操作・Voice接続・発話ができること。
- 専用のテストBotを推奨する。同じBot Tokenで稼働中のGatewayを残したままRunnerを起動しない。
- `DISCORD_TOKEN`、`NELFIE_STAGE7_GUILD_ID`、`NELFIE_STAGE7_TEXT_CHANNEL_ID`、`NELFIE_STAGE7_VOICE_CHANNEL_ID` を設定する。Runnerはリポジトリ直下の `.env` があれば読み込み、既に設定されたプロセス環境変数を優先する。Stage 7のGuild/Channel IDはこの手動統合テストの対象選択専用であり、通常起動時のGuild/Channel許可リストには使わない。Tokenはチャット・ソース・ログへ出さない。
- Discord Developer Portalで `MESSAGE CONTENT INTENT` を許可する。Runnerは `GUILDS`、`GUILD_MESSAGES`、`GUILD_VOICE_STATES`、`MESSAGE_CONTENT` を要求する。
- BotにはGuildのRole作成・削除に必要な `MANAGE_ROLES`（Role階層も作成Roleを管理できる位置）と、テストChannelで `VIEW_CHANNEL`、`READ_MESSAGE_HISTORY`、`SEND_MESSAGES`、`MANAGE_MESSAGES`、`ATTACH_FILES`、`CONNECT`、`SPEAK` を与える。Runnerが一時Plugin Roleを作り、Plugin側の必要権限を設定する。
- 参加者1名がRunnerの `READY` 表示後に指定Markerを投稿し、生成されたButtonを押し、`VOICE-READY` 表示後にVoice Channelで短く発話する。

Linuxでの実行コマンド:

```sh
cargo +stable test --locked --test discord_live stage7_discord_live_integration -- --ignored --nocapture
```

一回の実行で、Marker本文の読取、添付付きMessageの送信、添付を追加した編集での既存添付保持と新規添付読取、削除、Event購読、Buttonで元Messageを更新してFollowupを送る経路、Voice接続・PCM送受信・切断を確認する。実行後、Run ID付きMessageと一時Plugin Roleを削除する。Kick/Banは実Guildでは行わず、既存のComponent検証を使う。

証跡（2026-11-22、ローカル・実Guild）

- `cargo +stable check --locked --test discord_live` 成功。
- `cargo +stable build --locked --package nelfie-runtime-probe --example discord_stage7_live_probe --target wasm32-unknown-unknown` 成功。
- Runnerの段階表示と添付読取後に編集する順序へ変更後、`cargo +stable fmt --all --check`、上記Runner確認、WASM Componentビルドが成功。
- `cargo +stable test --locked --test discord_live stage7_live_probe_registers_and_approves_its_declared_scopes -- --nocapture` 成功（1件、14.68秒）。更新した実WASM Componentのimport・Manifest登録と、Runnerが使うGuild-admin GrantをRegistry経由で検証。
- `cargo +stable test --locked --lib discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component -- --nocapture` 成功（1件、233.88秒）。既存添付付きMessageへの添付追加編集をWASM Componentから呼び、既存Attachment IDが保持対象としてBackendへ渡ることを確認。
- 添付追加編集では、`keep-attachments` 未指定時に現在のMessageまたはInteraction応答から既存Attachment IDを引き継ぐよう修正。現在のMessage本文を取得できない場合は `content-unavailable` で編集前に終了する。
- 修正後の `cargo +stable fmt --all --check`、`cargo +stable check --locked --test discord_live`、Stage 7 WASM Componentのビルドが成功。
- Bot tokenの認証、Gateway READY、Message Content Intent、専用Plugin Roleの作成・権限設定、Guild-admin Grant、Event購読開始、READY Message送信を実Guildで確認。両Channelは同じGuild（Text type 0 / Voice type 2）。
- 初回の添付取得失敗を受け、Componentは `message.get` で添付メタデータを取得してからCDN読取する。さらに既存 `stage7.txt` を残したまま `stage7-edit.txt` を追加し、両方の保持と新規添付読取を検証する形にした。
- 旧Interaction経路での実Guild実行（Run ID `1795324365703330100`）はRunnerがPASSを報告し、プロセスも終了コード0（1件、385.47秒）。添付の追加・保持・CDN読取・削除、Buttonイベント、Songbirdの送信・ユーザー音声受信・切断を通過した。
- 旧Runと修正Runの両方でSongbirdがOpus `InvalidPacket` をログ出力した。Songbirdは該当SSRCのデコード失敗をそのTickの無音として扱って受信ループを継続し、修正RunのComponentはユーザーの非ゼロPCMを受信してPASSした。不正パケットが一部あった事実は記録する。
- ユーザー画面では旧経路の `click-button` と `followup` が非公開メッセージとして表示され、元投稿も別に残った。テストコードが期待した編集後文字列と画面表示が一致しなかったため、旧RunのPASSだけではInteraction表示を完了判定しない。
- Button検証を `interaction.update` で元Messageを更新し、`message.get` で本文更新とボタン除去を確認してから、非公開Followupを1件送る形に変更した。ManifestとGrantは実際に使う `interaction.update` / `followup.send` のみに絞った。
- 修正後に `cargo +stable fmt --all` と `cargo +stable test --locked --test discord_live stage7_live_probe_registers_and_approves_its_declared_scopes -- --nocapture` が成功（1件、14.87秒）。このテストは更新後WASMのビルド、Manifest import、Guild-admin Grantを確認する。
- 修正後の実Guild実行（Run ID `1795326171069408400`）はRunnerがPASSを報告し、プロセス終了コード0（1件、120.64秒）。ユーザー画面で元Messageの更新、添付2件の保持、ボタン除去、非公開Followup、VC参加通知を確認し、ユーザーが最後のPASSを確認した。Runnerの後片付けも完了。

## Stage 8 Plugin実装

- [x] **S8-I01a** `extension.lm.provider.generate` のStreamと終端FutureをPlugin間で中継する。境界は有界キューとし、取消・切断・Grant失効で両側を終了する。
- [x] **S8-I01b** `extension.lm.tool.list` / `invoke` をManifestのTool定義と照合し、呼び出し元Instance・Tool IDのGuild管理者設定を認可する。
- [x] **S8-I01c** `extension.lm.chat.session.*` を選択済みLM Chatへ配送し、Session IDを所有Instance・Guild・起動世代・Binding世代に束縛する。
- [x] **S8-I01d** 組み込みLM ChatでCoW分岐、Provider/Toolの組合せ、成功時だけのTurn確定、失敗・取消時の履歴維持を実装する。
- [x] **S8-I02** Command、Formatter、組み込みPluginをCore APIで組み合わせ、SDKでWASM/ZIPを作れるようにする。
- [x] **S8-I02a (retired)** 当初の組み込みCommand Router Plugin実装。2026-12-04にCore責務へ移行し、Plugin・Binding・Guild Command Extension APIを削除した。
- [x] **S8-I02b** SDKがPlugin Manifestを埋め込んだWASM Componentと、任意の `files/` を含むZIPを作り、Core Package Loaderで検証する。
- [x] **S8-I02c** Formatter APIをCore経由で選択済みFormatterへ配送し、構造化Draftと添付Streamを往復させる。
- [x] **S8-I02d** Coreが有効PluginのManifestからGuild Commandを同期し、Gateway Interactionを該当するCommand Serviceへ直接配送する。
  - [x] Gateway Readyで把握した全Guildを起動時に照合し、DBが空でも残存する不要なGuild Chat Input Commandを削除する。管理操作で登録状態が変わった場合も直ちに対象Guildを同期し、既存Root IDを引き継ぐ。User / Message Context Menuは同期対象外として保持する。
  - [x] Gateway Command / AutocompleteをGuild・Root・Command ID・有効世代で検証してPlugin Serviceへ配送し、失敗・処理枠超過時もCoreが応答する。
  - [x] Router Plugin、Binding、Guild Command WIT import / Scope、`extension.command.*`、SDK登録helper、各Pluginの旧`provide`宣言を削除する。
  - [x] 旧Routerパッケージを起動時に移行削除し、Role削除待ちを同じDB transactionで永続化する。Discord削除の失敗後も次回起動で再試行し、既存Command IDは新Core同期で引き継ぐ。
  - [x] LinuxでCoreと全14組み込みPlugin / SDKのbuild checkを行う。`cargo +stable fmt --all -- --check`、`cargo +stable check --bin Nelfie`、全Pluginの`--lib --target wasm32-unknown-unknown`が成功。
  - [x] `discord_commands_sync_per_guild_and_route_through_wasm_plugins` でGuild別同期、Root / Command ID検証、誤Guild拒否とCore応答、WASMへの直接配送、停止後のRoot削除を確認した。
  - [x] `builtin_chat_keeps_private_sessions_and_uses_configured_tools` でRoot / Group / Subcommand、Autocomplete、実WASM応答とTool経路を確認した。`builtin_bot_health_command_reports_discord_and_guild_plugin_status` でCore移行後のHealth Commandを確認した。
  - [x] `startup_migrates_legacy_command_router_and_preserves_command_ids` で旧Routerの保存状態削除、Role削除失敗後のファイルDB再起動・再試行、他Plugin状態保持を確認した。Guild同期のCommand ID引継ぎは `discord_commands_sync_per_guild_and_route_through_wasm_plugins` で確認した。
- [x] **S8-I03** `openai-provider` を実装する。OpenAI Responses APIの推論・Function CallとImages APIを、設定済みモデル・Bot管理者承認済みHTTP Originで利用する。
- [x] **S8-I04** `time-tool` にUnix時刻と、mainで使うISO国コード別の代表Timezone時刻をLM Toolとして実装する。
  - [x] **S8-I05** `attachment-tools` が指定Messageの添付を検証して1件だけLM Tool結果へ渡す。Discordの読取Scopeは独立してGrantする。
  - [x] **S8-I06** `discord-tools` が最大10件のMessage履歴をToolへ返し、同一Plugin起動中に使えるページカーソルを引き継ぐ。
  - [x] **S8-I07** `bot-health` がGuild RESTの応答とPluginの導入・有効状態をGuild内Commandで確認する。
  - [x] **S8-I08** `voice-channel` がVOICEVOX EngineのHTTP APIで音声を合成し、Voice APIのPCM Streamへ送る。
- [x] **S8-T01** Discordなしの一時Session、Toolを含むTurn、SessionのCoW分岐、失敗・取消後の履歴を同じ実WASM経路で確認する。
- [x] **S8-T02** `discord_message_event_runs_builtin_lm_chat_and_sends_the_reply`、`builtin_chat_keeps_private_sessions_and_uses_configured_tools`、`builtin_attachment_tool_returns_only_a_granted_message_attachment`、`wasi_http_audio_is_sent_to_voice_only_after_http_grant` とDiscord API権限統合テストで、イベント応答、Core Command、添付Tool、HTTP Voice、Grantなしの副作用前拒否を確認した。Core Commandの直接配送・Autocomplete・失敗応答はS8-I02dで確認済み。
- [x] **S8-T03** ローカルHTTPだけを使い、実Provider Componentのモデル一覧、Responsesの入力・Tool・構造化出力、Images応答、HTTP Grantなしの副作用前拒否を検証する。
- [x] **S8-T04** 実WASMの`time-tool`をLM Tool許可経由で呼び、Unix時刻・国別時刻・未対応国コードとScope拒否を確認する。
  - [x] **S8-T05** 実Manifestの`attachment-tools`をTool Consumerから呼び、メタデータ・File Streamを確認する。Discord読取Grantの取消後はBackendへ読取を出さない。
  - [x] **S8-T06** 実Manifestの`discord-tools`をTool Consumerから呼び、Coreの不透明カーソルで次ページを取得できることを確認する。
  - [x] **S8-T07** 実Manifestの`bot-health`を旧Router経由で呼び、Guild REST応答、導入・有効数、非公開応答を確認した。Core移行後の同等経路はS8-I02dで再確認した。
  - [x] **S8-T08** 実Manifestの`voice-channel`をTool Consumerから呼び、HTTP Origin拒否時のVC副作用なしと、VOICEVOX WAVからVoice PCM送信までを確認する。
- [x] **S8-G** 初期組み込みPluginの代表機能を、それぞれのManifestと必要なGrantで再現した。Core Command移行後の代表Command、Autocomplete、失敗応答をS8-I02dで確認した。

進捗記録（2026-11-22）

- Providerの`generate`を別PluginのWASM Componentへ中継する型付き経路を実装しました。Textイベント、終端Future、Binary入力・出力をStoreごとの資源として再構成し、有界チャンクキューで転送します。
- 通常EOFを取消と誤認しないよう修正しました。Stream/Future破棄とRouteの失効を中継へ通知し、待機中の各ブリッジも取消で起床します。
- `cargo +stable check --locked --all-targets` 成功。
- `cargo +stable test --locked --test package guest_routes_typed_and_custom_calls_between_stores -- --nocapture` 成功（1件）。実WASM間のTextイベント・終端結果、4 byteのBinary入出力、Stream破棄による取消を確認しました。
- Tool Scopeは自動Grantとし、Guild管理者設定を呼び出し元Instance・Tool IDの許可リストとしてGrantに保存します。JSON Schema 2020-12をオフライン検証し、ManifestのTool名との一致、Guild内の有効Providerへの配送、入力検証、添付数と値サイズを制限します。
- 同じ統合テストでTool一覧、未許可ID拒否、Schema不一致の副作用前拒否、Tool実行・JSON返却、Guild境界拒否、再起動後の許可設定保持を検証しました。`cargo +stable check --locked --all-targets` と同テスト1件が成功しました。
- Session APIを選択済みLM Chatへ配送し、CoreがProvider内部IDを128 bitの不透明IDへ置き換えて、呼び出し元・Guild・起動世代・Provider世代・Binding世代に束縛します。TTL失効とCore再起動ではID対応を失効させ、上限を4096 Sessionとしました。
- Sessionのcreate・Sessionからのfork・Turn実行・TextイベントStream・最終Future・cancel・closeを実WASM Component間で確認する統合テストを1件追加しました。無効なSessionへの再closeが `not-found` になることも確認します。TurnのStream/Future中継は有界キューを使い、初期応答のtimeout・呼び出し取消・Route失効時にProvider側も止めます。
- `cargo +stable check --locked --all-targets` と `cargo +stable test --locked --test package guest_routes_lm_chat_sessions_between_stores -- --nocapture` が成功しました。既存の `guest_routes_typed_and_custom_calls_between_stores` も再実行し成功しました。

途中証跡（2026-11-22、ローカルWindows実行）

- S8-I01a: 型検査成功、実WASM統合テスト1件成功。Discord実Guildでの検証は不要なため実施していません。
- S8-I01b: 型検査成功、実WASM統合テスト1件成功。許可設定のファイル保存・再読込を確認しました。Discord実Guildでの検証は不要なため実施していません。
- S8-I01c: 型検査成功、Session APIの実WASM間統合テスト1件成功（create/fork/run-turn/Stream/Future/cancel/close）。Discord実Guildでの検証は不要なため実施していません。
- S8-I01d / S8-T01: `plugins/lm-chat` を追加し、Session履歴を`Rc<Vec<_>>`で共有するCoW分岐、選択Providerと許可Toolの組み合わせ、成功したTurnだけの履歴確定を実装しました。履歴上限超過、Provider失敗、取消では確定履歴を更新しません。WASI単調時計ScopeをManifestに宣言し、oneshot取消通知に必要なWIT Bindgenの`inter-task-wakeup`を有効にしました。
- `builtin_lm_chat_composes_provider_tools_and_commits_turns_transactionally` が成功しました。1件の実WASM統合テストでProvider/Tool経路、CoWの分離、失敗・取消後に履歴が混入しないことを確認しました。`cargo +stable fmt --all` 済み。Discord実地テストは不要です。
- （旧実装の証跡）S8-I02a / I02bでは`plugins/command-router` とSDK経由のGuild Command同期を使いました。Routerは有効なPlugin一覧をページングし、起動時にCommandをupsert、無効になったRootをdeleteし、受け取ったInvocationをCommand Pluginへ渡していました。2026-12-04に削除し、現行仕様はS8-I02dです。SDKはWASM ComponentとZIPを生成し、両方をCore Package Loaderで検証します。
- SDKからCommand RouterのRelease配布物を生成し、WASMとZIPの両方がCore Package Loaderを通ることを確認しました。`cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-command-router --all-targets` 成功。
- S8-I02c: `extension.discord.format.message` を選択済みFormatterへ配送し、Draftの本文・構造化フィールドと最大16件の添付StreamをCore経由で往復させます。Binding・Guild承認を確認してから入力Streamを中継し、呼び出し元が出力を受け取った後も添付Streamが読めることを実WASM統合テストで確認しました。
- `discord_commands_sync_per_guild_and_route_through_wasm_plugins` 成功（1件）。実際の組み込みRouterを2 Guildで起動し、Command登録・配送・Command停止後の古い登録削除を確認しました。Command Plugin側が応答をDeferする構成も確認します。
- `formatter_binding_routes_drafts_and_attachment_streams_between_wasm_plugins` 成功（1件）。Guild承認済みのFormatter Bindingを通じ、添付入力StreamをProviderで読み、別添付の出力Streamを呼び出し元で読み取る往復を確認しました。
- `plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader` 成功（1件）。SDKがManifestを埋め込んだWASMとカスタムファイル入りZIPを作成し、両方をCore Package Loaderが受理することを確認しました。
- S8-T02: `discord_message_event_runs_builtin_lm_chat_and_sends_the_reply`、`discord_commands_sync_per_guild_and_route_through_wasm_plugins`、`builtin_lm_chat_composes_provider_tools_and_commits_turns_transactionally`、`wasi_http_audio_is_sent_to_voice_only_after_http_grant` が各1件成功しました。
- HTTP→Voice結合では、Bot管理者Grantがない状態で `HttpRequestDenied` となり、ループバック接続とVoice参加・送信が発生しないことを確認しました。Grantと許可Originの追加後はHTTP応答のPCMを送信し、VCを退出します。イベントGrant失効は `discord_event_subscription_filters_events_and_cancels_after_drop_or_grant_revocation_in_a_component`、Voice権限・Scope境界は `discord_voice_apis_enforce_permissions_pcm_ownership_and_stream_cancellation_in_a_component` が各1件成功しました。
- `cargo +stable fmt --all -- --check` 成功。すべてWindows上のローカル統合テストで、Discord実環境での追加確認は不要です。
- `cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-command-router --all-targets` と、Command Router・Formatter・LM Chat・SDK配布物の各Stage統合テストが成功しました。`cargo check --workspace --all-targets` はWASM専用runtime-probe例をNativeで検査して失敗するため、対象Packageごとに確認しました。
- S8-I03: `openai-provider` を追加しました。設定済みモデル一覧、Responses APIの入力・Function Call・Structured Output、Images APIのPNG出力を提供し、HTTPはBot管理者が承認したOriginへ送ります。Responses APIには `store: false` を指定します。`extension.lm.provider.image.generate` のCore中継も追加し、選択Provider間でBinary Streamと完了Futureを移送します。
- S8-T03: 実際のOpenAI Provider Componentを、Loopback HTTP fixtureへ接続する統合テスト1件で検証しました。未承認時は推論・画像生成の双方がPermission Deniedとなり、fixtureへの接続はありません。承認後は2件のResponses要求とImages要求のPath・Body・Authorizationを確認し、画像のBinary Streamと完了Futureを読めます。
- `cargo +stable test --locked --test package openai_provider_uses_configured_models_and_granted_wasi_http -- --nocapture` 成功（1件）。外部OpenAI APIとDiscord実Guildへの追加接続はありません。
- S8-I04: `time-tool` はWASI System ClockのUnix秒・ナノ秒と、mainと同じ60コードの国別代表Timezone時刻をLM Toolで返します。Tool入力はSDKの`ToolInput`でJSON BodyとAttachmentを分け、添付を拒否します。
- S8-T04初回: `builtin_time_tool_returns_clock_through_approved_lm_tool_route` で実PluginをCoreに登録し、Guild管理者のTool許可後にUnix時刻を取得しました。別Consumerでは`extension.lm.tool.invoke`をManifestから外し、Coreが副作用前に `not-declared` で拒否することを同じ統合テストで確認しました。
- `cargo +stable test --locked --test package builtin_time_tool_returns_clock_through_approved_lm_tool_route -- --nocapture` 成功（1件）。Discord実Guildでの確認はありません。
- S8-I05 / S8-T05: `attachment-tools` は10進文字列のChannel・Message・Attachment Snowflakeを受け、Coreから取得したMessageの添付一覧に指定IDがある場合だけ、その添付1件をFile StreamとしてTool結果へ返します。`core.discord.message.get` と `core.discord.attachment.read` は別Grantです。
- `cargo +stable test --locked --lib builtin_attachment_tool_returns_only_a_granted_message_attachment -- --nocapture` 成功（1件）。実Plugin Manifestを通し、添付メタデータとBinary Streamを確認しました。実行中のPluginから読取Grantを取り消した後、Toolは `PermissionDenied` となり、Discord Backendの `read_attachment` は呼ばれません。ローカルProbeDiscordを使い、実Guild接続はしていません。
- S8-I06 / S8-T06: `discord-tools` は`core.discord.message.list`だけを組み合わせ、最大10件の本文・著者・添付メタデータとCore発行カーソルをTool結果で返します。IDは精度を保つため10進文字列です。
- `cargo +stable test --locked --lib builtin_discord_tool_returns_message_history_pages_through_core -- --nocapture` 成功（1件）。実Plugin Manifestを使用し、同じGuild・Plugin起動中にカーソルを次のTool呼び出しへ戻して残りのMessageを取得しました。ローカルProbeDiscordで検証し、実Guild接続はしていません。
- `cargo +stable check --locked --package nelfie-attachment-tools --package nelfie-discord-tools --target wasm32-unknown-unknown --target-dir target\wasi-api-verify -j 2` と `cargo +stable fmt --all -- --check` が成功しました。
- S8-I07 / S8-T07: `bot-health` はGuild Plugin一覧とDiscord Guild REST APIを組み合わせ、`/bot-health` への非公開応答に導入数・有効数を表示します。各Pluginの内部処理状態までは報告しません。
- `cargo +stable test --locked --lib builtin_bot_health_command_reports_discord_and_guild_plugin_status -- --nocapture` 成功（1件）。実Command Router・Bot Health ManifestをCoreへ登録し、無効Pluginも含む導入・有効数と、Guild REST確認、非公開Defer、応答本文をProbe Backendで検証しました。実Guild接続はしていません。
- `cargo +stable check --package nelfie-bot-health --target wasm32-unknown-unknown --target-dir target\wasi-api-verify -j 2` 成功。
- S8-I08 / S8-T08: `voice-channel` はGuildごとの設定にあるVOICEVOX Engine Originとspeaker IDを使い、`/audio_query`・`/synthesis`を呼びます。AudioQueryを48 kHz・ステレオに指定し、PCM16 WAVを増分解析でf32 PCMの1,920 sample frameに変換してSongbird推奨の送信APIへ渡します。Voice joinは合成とWAV検証の後に行い、正常・失敗いずれもleaveを実行します。
- `cargo +stable test --locked --lib builtin_voice_tool_uses_granted_voicevox_http_and_sends_48khz_pcm -- --nocapture` 成功（1件）。実Plugin ManifestとLM Tool Consumer、ローカルHTTP VOICEVOX fixture、Probe Voice Backendを使い、Bot管理者のHTTP Origin Grantがない場合は接続もVC参加もないこと、許可後はspeaker/text・48 kHz/stereo設定・2 PCM frame・切断まで確認しました。Discord実Guildには接続していません。
- S8-Gの初期対象は `lm-chat`、`openai-provider`、`time-tool`、`attachment-tools`、`discord-tools`、`discord-reply`、`modal-builder`、`bot-health`、`voice-channel`、`chat`、`cron` の11件です。各Pluginは実ManifestをCoreへ登録し、代表経路を統合検証します。Commandの登録・配送はCore内の基盤機能です。
- `modal-builder` はフォーム定義を短いButton custom_idへ符号化し、後続のButton Interactionで無状態にModalを開きます。回答はGuild・Channel・Userが一致する既存Chat Sessionへ送り、Modal Interactionを非公開で完了します。モデル選択は既に `chat` Pluginの `/chat model list|get|set` に含まれるため、重複する `model-control` Pluginは作りません。
- 数式描画をWASI Component内で試したところ、KaTeXフォントとSVGの処理に高いCPU・Memory負荷がありました。RendererはPlugin Storeに詰め込まず、mainのTool名を保ったままTeX / Typstの実レンダーを隔離HTTP Workerへ移します。

## Stage 8 Practical follow-up

Stage 8の代表経路を、通常のGuild設定で利用できる対話機能へ補います。Core Scopeの追加は、既存Primitiveの組み合わせでは実現できない場合に限ります。

- [x] **S8-P01** `/chat` をGuild・Channel・利用者ごとの継続Sessionにし、Sessionリセット、承認済みTool、Interaction添付、Guild別System Promptを組み合わせる。
- [x] **S8-P02** `voice-channel` にSlash Commandを追加し、実行者の参加中VCでVOICEVOX合成音声を再生する。ローカルEngineの既定Originを `http://127.0.0.1:50021` とする。
- [x] **S8-P03** 会話の継続・利用者分離・Sessionリセット・Tool実行、およびVCコマンドのWASM起動を、既存のComponent統合経路で確認する。
- [x] **S8-P04** 更新した全組み込みPluginをSDKでWASM/ZIPへ生成し、Core Package Loaderで受け付けることを確認する。
- [ ] **S8-P05** Discord上の `/chat` と `/voice-channel` を一度のまとまった実Guild確認で検証する。Voice確認ではVOICEVOX EngineへのHTTP承認とGuildのVoice Scope承認を含める。2026-12-05に英字入力時の互換Engine HTTP 501を避けるため `audio_query` に `enable_katakana_english=false` を指定。ローカルEngineの日本語・英字混在合成を確認したが、実VCの再生確認は引き続き必要。
  - 受け入れ順: 現行候補のChecksumを確認し、通常の永続DBでCoreを起動する。専用Text Channelとテスト利用者で`/chat ask`への一意な短いMarker応答、`/chat model set`のAutocomplete候補とCommand説明、選択後の`/chat model get`、`/bot-health`の非公開応答を確認する。テスト利用者がVCへ参加した状態で`/voice-channel join`、続けて`/voice-channel say`へ読み上げ文を渡し、再生完了後に`/voice-channel leave`を確認する。
  - 後片付け: 専用Text Channelで`/chat clear`を実行して検証会話を消す。User別Model選択は専用のテスト利用者で行う。テスト専用Channel / Userを使えない場合は既存会話・Model設定を変更する操作を行わない。
  - 前提: `voice-channel`の`http://127.0.0.1:50021` OriginをBot管理者として許可し、Guild OwnerとしてVoice State・Join・Audio Send・Leaveの必要Scopeを許可する。話者設定と通常のCore Plugin起動を確認する。成功時はコマンド・結果・候補表示・再生・後片付けを記録し、失敗時はScope、HTTP Origin、Bot権限、実行者のVC参加状態を分けて記録する。

## Stage 8 Mainline feature parity

参照対象は `origin/main` の `b7f41ed57cf75ba84f79fceacb8bac31b9bbf1a9`（2026-11-23に確認）です。2026-12-04に`git fetch origin main`で再確認し、同じCommitがHEADでした。既存のmain機能を利用者向けの能力単位でPluginへ再配置します。古い実装の型や内部構造は引き継がず、初期APIの組み合わせで足りる範囲を優先します。コマンドごとのテストを増やさず、機能グループごとに代表経路を統合検証します。CommandとGateway Eventの使い方・対応先・差分は[mainのCommand・Event機能一覧](../main-command-event-inventory.md)に整理しています。

| mainの機能群 | WASI側の配置 | 状態 |
|---|---|---|
| 会話、応答モード、履歴消去、Text/Image Model・Prompt・Rate設定 | `chat`、`lm-chat`、`openai-provider` | Text/Image Model選択・画像生成投稿とRate境界をS8-P15a、Cron Guild Rate状態をS8-P15bで機能グループ検証済み。User Rateは`/chat rate status`に分離。Bot Mention本文のContent Intent例外はS8-P17確認待ち。Mention応答生成中のDiscord入力中表示はCore Channel Typing ScopeとSDK `DiscordTyping`で実装し、実Guild確認はS8-P05に集約 |
| Cronコマンド、会話からのCron操作 | `cron` | 実装済み。Guild別KV、定期実行、`/cron` とLM ToolをWASM統合確認済み |
| Discord検索・プロフィール・操作、会話返信 | `discord-tools`、`discord-reply` | Toolに12操作と1投稿返信を実装。Global / Guild Profile情報と両方の画像Streamを確認済み（S8-P09d）。汎用Ephemeral送信・Presence検索は対象外。実Guild確認はS8-P05に集約 |
| 添付一覧・テキスト読取・会話入力 | `attachment-tools`、`openai-provider` | 一覧・32 KiB UTF-8読取・最大16 MiB File / Image入力を実装。Core Binary上限に合わせた制限をP09c統合試験で確認済み |
| VOICEVOX読み上げ、話者・辞書・チャンネル設定 | `voice-channel` | Command・Message Eventによる自動読上げとQueue再生をWASM統合確認済み。読み上げはPCM16 WAVを増分解析してf32フレームへ変換し、Songbird推奨のf32送信APIを使う。i16 / f32の送受信APIと形式ごとの推奨方向をS8-P20で更新。英字入力時に互換Engineが返すHTTP 501を避けるため `audio_query` の英字変換を無効化し、CORE側の既定処理へ渡す。Text Channel共有辞書のChannel分離・User辞書優先（S8-P15e）、Voice参加/退出案内・無人時退出・自動読み上げ停止（S8-P15d）を機能グループ確認済み。実Guild確認はS8-P05に集約 |
| Gateway Eventによる会話・Voice補助動作 | `chat`、`voice-channel`、`modal-builder` | Message・Reaction・Modal・Button Eventを実装。Reactionは直近32件をChannel KVへ保存し、次の会話Contextへ反映する（S8-P15f確認済み）。Channel/Thread削除Eventは確認済みResourceでChat Stateを掃除する（S8-P15g確認済み）。Voice前後状態Eventの初期状態と権限外Channel ID redaction（S8-P15d1）、参加者案内・最終退出後の再確認・自動退出・自動読み上げ停止・Text通知（S8-P15d2）を確認済み。Command経由だけで利用したPrivate Threadの削除追跡も確認済み（S8-P15g） |
| Model Control、Stateless Modal Tool | `chat`、`modal-builder` | 実装済み。Modal回答は既存Chat Sessionへ入り、Interactionを非公開で完了する |
| Command説明、固定Choice、動的Autocomplete | Manifest、Core Command Service、`chat` | Root / Group / Subcommand / Argumentの説明とChoice登録、型付きAutocomplete Hookから最大25候補を返す経路をSDK生成とWASM統合経路で確認済み（S8-P15h）。2026-12-04のCore移行後の同期・直接配送もS8-I02dで再確認済み |
| Rust Plugin SDK | `nelfie-plugin-sdk` | Command invocation / Autocomplete helper・Platform・LM・Discord Event / Interaction / Voice・Message / Channel REST・Typing Indicator・bounded WASI HTTP helperを型付きRust APIとして組み込みPluginとProbeへ適用済み（S8-P16）。HTTP Body Stream APIとVoice再生QueueのbackpressureはS8-P19で確認し、Voice PCM形式別APIと推奨方向はS8-P20で確認する。Guild Command登録・同期・配送はCoreの責務でSDK対象外。Formatter / Dynamicはmainに対応機能がない拡張APIとしてSDK fixtureで確認 |
| Plugin Command UIと入力UX | Core Interaction整形、Manifest、SDK `Card` Builder | Slash CommandのInteraction応答・編集・Followupを共通色のEmbedへ整形し、SDKでカードとButtonを作る。動的なJob ID / 読み辞書EntryはAutocomplete、固定値はManifest Choiceにする（S8-P18）。WIT Scopeとpackage ABIは追加しない |
| TeX・Typst生成 | `document-tools` と制限付き外部Renderer | Plugin・Worker・WASM/ZIPを実装し、Package Loader、local Worker機能、HTTP Origin Grant拒否を確認済み（S8-P12） |
| Ping・状態 | `ping`、`status`、`bot-health` | `/ping` latency、`/status` のRuntime・Bot ID、`/bot-health` のGuild状態を機能グループ検証済み（S8-P13b） |
| mainの監視メトリクス配信 | 対象外 | 2026-12-03のユーザー判断により `monitoring` PluginとTCP Metrics endpointを除外。Gateway Metrics APIなどのCore primitiveは他Plugin向けに維持 |
| Bot DMでのPlugin導入・削除・承認、Guild内 `/plugin` | Core管理機能 | 実装済み。代表テスト・実Guild確認待ち |

- [x] **S8-P06** Bot DMの `/plugin` 管理を実装する。Guild ScopeはGuild Owner、Bot ScopeはApplication Owner・Team Owner/Adminまたは `NELFIE_BOT_ADMIN_IDS` で認証し、ZIP導入、削除、Scope通知・承認、状態確認を同じRegistryへ適用する。承認DMはEmbedと直接操作できるAllow / Deny Buttonを使う。Guild内の管理応答もEmbedで非公開表示にする。Global Slash Commandは `/plugin` のみを保持し、旧コマンドを一括削除する。
  - [x] **S8-P06a** 認証主体、Guild OwnerへのGuild Scope承認、Bot管理者へのBot Scope承認を定義し、管理専用のGlobal `/plugin` をGuildとBot DMで使う。
  - [x] **S8-P06b** ZIP添付をDiscord CDNからサイズ制限付きで取得し、Registryへ導入・削除できる経路と稼働Plugin集合を共有する。
  - [x] **S8-P06c** Guild内でPlugin一覧・詳細・承認状態を表示し、DM承認後に起動、変更後にCoreがGuild Commandを同期する。
- [ ] **S8-P06d** 管理認可とDiscord上の導入・承認・削除を受け入れ確認する。Guild内でのGuild ID省略、DMでのGuild ID指定、動的Autocompleteも確認する。
  - [x] **S8-P06d1** Guild OwnerとBot Adminの承認主体が混同されないことを代表テストで確認する。
  - [ ] **S8-P06d2** 実Guildで一覧・ZIP導入・DM承認・状態・アンインストールを一括確認する。
    - 先に既存テストGuildの`/plugin list`で`document-tools`が未導入だと確認する。導入済みならそのGuildの設定を変更せず、別の検証Guildを使う。未導入ならBot Adminが対象Guild内で`document-tools.zip`を添付して`/plugin install`する（Guild IDは入力しない）。Guild OwnerとBot Adminは各DMの「承認」「拒否」Buttonを操作する。HTTP接続先`http://127.0.0.1:50022`はManifestから表示され、入力Modalは使わない。追加のGuild権限・Plugin Role権限の確認には、Guild Administrator権限を持つBot Adminが同Guild内の`/plugin settings document-tools`を使う。Renderer Workerは機能を呼び出さないため起動不要。
    - Guild内`/plugin list`・`detail`・`status`で導入Identity・Grant状態を確認する。Guild内のBot AdminがAutocompleteでPlugin IDを選び、Guild IDを省略して`/plugin uninstall`する。DM経路も確認する場合はGuild IDをAutocompleteで選ぶ。対象Plugin・設定・Grant・KV・専用Roleが消え、Core同期から`/document-tools`が削除されることを確認する。
- [ ] **S8-P17** LMの直接Mention応答、VOICEVOX既定設定、Plugin管理UIを改善する。
  - [ ] **S8-P17a** Message Content Intent未使用時も、CoreがBotをMentionしたMessageだけ本文をChatへ渡し、Mention応答を確認する。
  - [ ] **S8-P17b** `voice-channel` の設定省略時に既定Engine・話者Styleで読み上げる。`join`は話者設定なしで接続し、実行したText Channelの投稿を投稿者ごとの話者・速度・音高・Pan設定で読み上げる。Coreはmainと同じMessage Content Intentを既定要求し、自動読上げがMessage本文を受け取れるようにする。VC未参加を区別して案内する。`/voice-channel styles`で利用可能な話者・Styleを表示し、話者・Styleの動的候補と数値Style ID入力に対応し、無効な保存済みUser StyleはGuild既定Styleへフォールバックする。
- [x] **S8-P17c** Coreが作成する利用者向けメッセージを原則Embedにし、`/plugin` ではManifestの短い概要・詳細説明・使い方を表示する。Plugin一覧のButtonページ送りとGuild ID入力なしのGuild内Installに加え、Bot AdminかつGuild Administrator向けのPlugin Role権限・HTTP(S)接続先 / Scope設定Modalを提供する。Guild内では対象GuildをInteractionから解決し、Bot DMではGuild IDを必須入力としてGuild名付きAutocompleteを提供する。Plugin IDと未承認Scopeも該当する全引数でAutocompleteに対応する。管理Embedはタイトルと短い説明を先に表示し、単独情報は`### 詳細情報`以下に文章でまとめ、繰り返す同種項目だけを`> ###`形式の引用カードにする。Discord Embedが表示できる見出し深度に合わせ、`####`以降は`###`へ正規化する。Guild OwnerとBot Adminの承認Buttonは「承認」「拒否」に統一する。HTTP(S)接続先はManifestの`http-origins`でPluginが提示し、Bot Adminは入力せず承認か拒否を選ぶ。Plugin Interaction応答も同じ表示規則と出力元Pluginの末尾メタデータへ共通整形する。
- [ ] **S8-P17d** Linux Build・Package Loaderと実GuildでMention、VOICEVOX、ページ送り・Guild内Install、Guild ID省略、Plugin ID / Scope Autocomplete、Guild / Bot承認Button、Manifest HTTP(S)接続先表示と承認/拒否、設定Modal、構造化メッセージ表示を確認する。

- [ ] **S8-P18 Plugin Command UIと入力UX** 各Plugin Commandの応答に統一したEmbed表示を適用し、Embed・Button作成をSDKで簡単にする。選択可能な入力は固定Choiceまたは動的Autocompleteへ寄せる。既存WIT Draft / Interaction APIを使い、権限境界とpackage ABIを増やさない。
  - [x] **S8-P18a** Core Interactionのrespond / update / original-edit / followupで本文を共通色 `#5865F2` のEmbed Descriptionへ整え、要点と補足を分け、既存Embedには未指定時だけ色を補う。
  - [x] **S8-P18b** Rust SDKに共通色、Card / Field / Action Button / Link Buttonを持つ`discord_ui_api!`を追加し、Statusと`discord_interaction_probe`例で使う。
  - [x] **S8-P18c** Cron ID・Voice Channel読み辞書削除のAutocomplete、Cron定期実行の候補、Typst形式とVoice同時読上げ数のManifest固定Choice、Chat Prompt Reset専用Subcommandを追加する。
  - [ ] **S8-P18d** Linux WASM Check、更新Plugin packageのCore Package Loader受入れ、Discord上でのEmbed・Button・Autocomplete表示を確認し、代表操作で入力UXと既存操作を確認する。
    - [x] **S8-P18d1** `cargo +stable fmt --all`、Core / SDK `cargo +stable check --locked --package Nelfie --package nelfie-plugin-sdk`、5対象PluginのWASM Check、`discord_interaction_probe`例のWASM Checkを実行する。対象5 PluginのRelease WASM / ZIPを`target/ui-candidate/`へ生成し、10成果物のSHA-256を照合する。
    - [ ] **S8-P18d2** 更新Plugin packageをPackage Loaderと実Guildへ適用し、Embed・Button・Autocompleteを確認する。Interaction実装の機能テストは今回の依頼範囲では実行していない。

実装状況（2026-12-05）: WITの既存`Draft` / Interaction操作で実現できるため、Embed送信用Core Scopeは追加しない。CoreはPlugin Interactionの本文・編集・Followupを共通色Embedへ正規化する。SDKの`discord_ui_api!`はStatusとInteraction Probeで使用。Cron ID・schedule、Voice Channelの辞書削除候補をAutocompleteへ追加し、Typst形式とVoice同時読上げ数を固定Choice化、ChatへPrompt Reset専用Subcommandを加えた。`cargo +stable fmt --all`とCore / SDK / 5対象Plugin / Interaction Probe例のLinux Checkは成功し、候補10成果物をBuildしてSHA-256照合した。Package Loader受入れと実Guildの画面確認は未実施のためS8-P18d2を未完了とする。

実装状況（2026-12-05）: CoreはMessage Content Intentが未確認でも、REST MessageのMentionsにBot User IDが含まれる場合に限り本文を公開するよう変更。`voice-channel`は未設定・空ObjectからローカルEngineとStyle ID `2` を既定利用し、話者未検出と不正設定の案内を分けた。Manifestへ省略可能な`summary`・長文`description`・`help`を追加し、Plugin管理応答をEmbed・Buttonページ送りへ変更。`/plugin install`は対象Guild内での実行に変え、Guild ID引数を除去した。今回、Core管理DMをEmbed化しScope承認Allow / Deny Button、Guild内`/plugin settings` Modal、Bot Admin + Guild Administrator認可、Plugin RoleのCore対応Discord権限、Originと手動Scope Grantの一括保存、Discord Administrator権限バイパス、Role削除キューを実装した。さらに`uninstall`・`approve`・`approve-http`はGuild内でGuild IDを省略でき、Bot DMでは明示する契約へ変更。全Plugin ID引数、Guild ID、未承認ScopeにAutocompleteを追加した。`cargo +stable fmt --all`と`cargo +stable check --locked --package Nelfie`は成功。権限境界テストは期待値を更新したが実行していない。Loaderと実GuildでのMention・VOICEVOX・管理UI確認も未実施のためS8-P17は未完了。
- 2026-12-05: Bot Admin DMのHTTP承認依頼をOrigin入力Modal付きButtonに変更し、Scope説明、Guild名・補足ID、Autocomplete名を追加。Core管理EmbedとFieldを要点先頭・小さな補足に統一。`cargo +stable fmt --all`、`cargo +stable check --locked --package Nelfie`、`cargo +stable build --locked --release --package Nelfie`が成功し、更新CoreのGateway Ready・1 Plugin起動を確認。テストと実GuildのButton・Modal・画面表示は未確認のためS8-P17dは未完了。
- 2026-12-05: 読みにくさの指摘を受け、共通メッセージ整形をCoreへ移した。管理Embedに加え、Plugin Interactionの本文・Embed説明・Field・編集・Followupも要点を先頭にし、後続説明を`-#`で小さく表示する。並列箇条書きと引用は維持。Linux `cargo +stable fmt --all`、`cargo +stable check --locked --package Nelfie`、`cargo +stable build --locked --release --package Nelfie`が成功し、更新CoreのGateway Ready・1 Plugin起動を確認。Discord実画面での表示確認は未実施のためS8-P17d / P18dは未完了。
- 2026-12-05: Guild内では`uninstall`・`approve`・`approve-http`のGuild IDを省略してInteraction Guildへ固定し、Bot DMではAutocomplete可能なGuild IDを必須扱いにした。全Plugin ID欄とScope欄にもCore Autocompleteを登録。`cargo +stable fmt --all`、`cargo +stable check --locked --package Nelfie`、`cargo +stable build --locked --release --package Nelfie`が成功し、Release Core再起動後にDiscord Gateway READYと6 Pluginの起動を確認。起動経路のGlobal `/plugin`同期は成功したが、Discord上の候補選択やコマンド実行は未確認のためS8-P06dとS8-P17dは未完了。
- 2026-12-05: 開発Guildの有効`voice-channel`を現行Release CandidateへUpgradeし、Guild設定に`base_url=http://127.0.0.1:50021`、`speaker=2`を保存した。VOICEVOX互換Engineの`/version`と`/speakers`が応答し、Style ID `2`（四国めたん・ノーマル）を確認。`data/`を維持してRelease Coreを再起動し、Gateway Readyと5 Pluginの起動を確認した。Guild Voice Channelでの実際の音声再生は未確認のためS8-P17b/dは未完了。
- 2026-12-05: `/voice-channel speaker`でNotFound応答が出たとの報告を受けDiscordのGuild Command定義を読み取り確認。`speaker`は登録済みだが、案内していた`/voice-channel styles`はLM Tool内のactionのみでSlash subcommandとして未登録だった。Manifestへ`styles` subcommandを加え、利用可能な話者・Style IDを表示する処理を実装。合わせて`/speaker`へ話者・StyleのEngine依存Autocompleteと数値Style ID入力を追加。
- 2026-12-05: 修正版のVoice Channel WASM Checkと、現行14 PluginのWASM / ZIP全28成果物のSHA-256照合に成功。更新ZIPをoffline Registry Upgradeで受理し、Guild設定を再保存。Engine `0.1.0`とStyle ID `2`の存在、Release CoreのGateway Readyと5 Plugin起動を確認した。再起動後のDiscord REST確認で`styles` subcommandと`speaker`・`style`のAutocomplete登録を確認。ユーザーによるコマンド実行とVC音声再生は未確認のためS8-P17b/dは未完了。
- 2026-12-05: `/voice-channel join`が話者未検出と表示したとの報告を受け、Join経路を確認。Joinは話者検索をせず、呼出者のVoice Stateがない場合に返る`NotFound`を共通エラー表示がStyleエラーと誤認していた。Join固有のVC未参加案内に分離し、読み上げ時は保存済みUser StyleをEngineが拒否した場合にGuild既定Styleで再試行する。
- 2026-12-05: Bot AdminのHTTP承認は入力Modalを廃止し、Plugin Manifestの`http-origins`を表示した「承認」「拒否」Buttonへ統一した。`/plugin approve-http`とオフラインCLIもOrigin入力をなくし、宣言済みOriginを使う。設定ModalからもManifest外Originは保存できない。旧Origin入力Modalの記録（上記2026-12-05）はこの仕様へ置き換えた。`/plugin` Autocompleteが表示名をPlugin ID値として返していた不具合を修正し、アンインストール時にRegistryが正しいIDで対象を解決できるようにした。管理EmbedのFieldは引用カードにまとめ、Guild名・IDを末尾へ移動。Plugin InteractionとEmbed付きMessageのFieldも引用カード化し、出力元Plugin名・ID・Versionを末尾に加える。`cargo +stable fmt --all`、`cargo +stable check --locked --package Nelfie`とRelease Buildが成功。既存Guildの`voice-channel` v0.3.0をoffline upgradeでv0.3.1へ更新し、設定・Grantを維持したままCoreを再起動。Gateway READYとCore起動を確認した。テストとDiscord実画面での新しいDM・Button・Embed確認は未実施のためS8-P17dは未完了。
- 2026-12-05: `/voice-channel join`がVC参加中にもVC未参加案内を返すとの報告を受け、Guild内Voice State取得時のNotFoundと、Voice接続先Channel検証時のNotFoundを区別した。実GuildログでVoice State自体は受信できているが、Coreの`VIEW_CHANNEL`認可がNotFoundになっていることを確認。Bot RoleまたはPlugin専用RoleにChannelの`VIEW_CHANNEL`がない可能性を示す案内へ変更し、運用手順とManifestにもBot Role・Plugin Role双方の`VIEW_CHANNEL`、`CONNECT`、`SPEAK`を追記。PluginのWASM Check成功。Channel権限を変更した後の実Guild再確認待ち。
- 2026-12-05: 修正後のVoice Channel WASM Check、Package Build、現行14 PluginのWASM / ZIP全28件のSHA-256照合、offline Registry Upgrade、Guild Config再保存に成功。Release Coreを再起動しGateway Ready・5 Plugin起動を確認。実行者のVC状態が必要な`join` Slash Command自体はここでは発行していないためVC接続・再生は未確認。
- 2026-12-05: 実行者がVC参加中でもCoreが不参加扱いするとの報告を受け、Gatewayは`EventTypeFlags::all()`で全イベント型を受信し、`GUILD_VOICE_STATES`を常時要求、Core VoiceHubがPlugin購読フィルタより前にVoice Stateを保持することを確認。Voice State受信とCore cache miss（要求Guild以外に同Userが見つかるかを含む）のdebug/warn診断を追加し、Release Core Build・再起動を完了。再現時のログ確認は未実施。
- 2026-12-05: `/plugin uninstall`で選択したPluginを見つけられない原因は、Autocomplete候補が表示名をPlugin ID値として返していたことと特定し、表示名とIDを正しい組で返すよう修正。Embed表示は単独項目を`### 詳細情報`以下の文章、Plugin一覧や複数Scopeなど繰り返す同種項目を`> ###`引用カードに分けた。見出しは最大`###`へ正規化し、表示名を「HTTP(S)接続先」に統一。Manifestに接続先がない場合の案内から開発環境固有のPackage更新指示を除去。Linuxで`cargo +stable fmt --all`、`cargo +stable check --locked --package Nelfie`、`cargo +stable build --locked --release --package Nelfie`が成功。Release Coreを起動し、Gateway READY・1 Plugin起動を確認。テストとDiscord上の画面・アンインストール再確認は未実施のためS8-P06d / P17dは未完了。
- 2026-12-05: Discord Embedの見出しを`###`までに制限し、Pluginから届く説明内の`####`以降もCoreで`###`へ正規化。Voice Channel Manifestをv0.3.2へ更新。Originを宣言する`voice-channel`、`openai-provider`、`document-tools`のWASM / ZIPを`target/fresh-install/`へ再生成し、Manifest内の接続先と版、ZIP整合性、全28成果物のSHA-256を確認。OpenAI ProviderのAPI KeyはZIPに含まれるため、生成先Directoryはowner-only、Keyファイルはowner-read/writeへ制限。Guild `1327811830780788818`のオフライン一覧には`ping v0.2.0`のみがあり、voice-channelの更新対象は存在しなかったためDatabaseは変更せず、直前のDatabase Backupを保持。Core ReleaseのGateway READYと1 Plugin起動を再確認した。実Guild上でのInstall、承認Buttonおよび画面確認は未実施。
- 2026-12-05: 自動読上げが動かない原因を照合。Pluginは投稿User IDでVoice設定を読み`prepare_speech`へ渡していたが、CoreがMessage Content Intentを既定で要求せず、通常Messageの本文取得を遮断していた。mainと同じくCoreでIntentを既定要求し、`NELFIE_MESSAGE_CONTENT_INTENT=false`だけを明示的な無効化にした。Voice Pluginは現在接続中の`join`対象Text ChannelのMessageだけを読み、投稿者ごとの話者・速度・音高・Panを適用する。`voice-channel` Manifestをv0.3.3へ更新し`target/fresh-install/voice-channel.zip`とWASMを生成。Core Check、Voice Channel Linux WASM Check、Release Build、SHA256・ZIP整合性確認が成功し、Core再起動後のGateway READYログで`message_content_intent=true`、稼働Plugin 2件を確認。実GuildのMessage投稿による可聴確認とテストは未実施のためS8-P17b / P17dは未完了。
- [x] **S8-P07** Chatのmain機能を `chat` と関連Provider Pluginに移す。Mention-only / Auto-reply、Enable / Disable、Clear、System Prompt、Model選択、User Rate設定と状態を、Guild・Channel・Userの正しい範囲に保存する。
  - [x] **S8-P07a** mainの会話動作と既存 `/chat` の境界を照合し、WIT・Grant・KV上の状態Ownerを一覧化する。
  - [x] **S8-P07b** すべての会話制御を既存LM Session・Event・KV・Command APIで実装する。新しいCore APIは不足するPrimitiveを確認した場合だけ追加する。
  - [x] **S8-P07c** 継続会話、Mode切替、別Userの分離、Prompt・Model・Rate設定、Clear後の状態を1つの会話統合経路で確認する。

### S8-P07 Chat状態と認可

| データ | 所有者と保存先 | 境界・寿命 |
|---|---|---|
| Guild既定Prompt | Guildの`chat` Plugin設定 `system_prompt` | Guild・Plugin単位 |
| Channel有効状態・Mode・Prompt・Clear位置・Judge状態 | `core.storage.kv.*` の `channel/{channel-id}/…` | Guild・Plugin KV内でChannel IDごと |
| 利用者Model・Rate Line | 同KVの `user/{user-id}/…` | Guild・Plugin KV内でUser IDごと。Guildを跨いで共有しない |
| 会話Session ID | Chat Component内の `{guild, channel, user}` キャッシュ | LM ChatのメモリSession。25分未使用またはPlugin/Core再起動で消える |
| Model一覧・Rate cost | 選択Providerの `list-models` 返却値 | Chatは選択IDだけ保存し、Provider設定がモデル能力とRate costを所有 |

mainの `/enable`・`/disable`・`/clear`、`/model`、`/set_system_prompt`、`/rate` を照合し、Mention応答、Auto-reply、モデル選択、Channel Prompt、利用者Rateを実装しました。mainでは一部User設定がGuildを跨ぎますが、WASI v0.2ではGuild・Plugin KV境界に合わせModelとRateをGuildごとに保存します。Bot管理者限定のAuto-reply・Prompt・Rate設定はCore管理者一覧から `Invocation.bot-admin` を設定し、呼び出し元IDやGuild権限から推定しません。Rate予約には同時Turnでも上限を越えない `core.storage.kv.compare-exchange` を使います。
- [x] **S8-P08** `cron` Pluginを作成する。Cron Toolと `/cron add|test|delete`、Guild単位の永続化、ローカル時刻のSchedule、Rate制限を既存APIで実現する。
  - [x] **S8-P08a** 再起動・Guild分離・時刻境界・重複実行の不変条件を定義する。
  - [x] **S8-P08b** Timer、KV、LM Chat、Discord応答を同じPluginで接続し、不要な専用Core APIなしで実装する。
  - [x] **S8-P08c** Schedule保存・復元、即時実行、削除、重複防止、失敗後の継続を1つのScheduler統合検証で確認する。

### S8-P08 Cronの不変条件

| 対象 | 契約 |
|---|---|
| 分離 | Cron PluginのGuild単位KVだけを使い、別GuildのJob ID・Channelへアクセスしない。 |
| 設定 | Plugin ConfigでIANA `timezone`、`rate_limit_window_seconds`、`rate_limit_seconds_per_run`、任意の `system_prompt` を設定する。 |
| 永続化と競合 | Job一覧を1つのJSON値に保存し、作成・削除・期限確定は `compare-exchange` で更新する。128件・60 KiBのPlugin側上限を設ける。 |
| 時刻 | mainと同じ5-field Cron文法（`*`、`?`、list、range、step、月・曜日名、曜日0/7）と、先頭秒が0の6-field互換を使う。Plugin設定のIANA timezoneを使い、未指定はNelfie環境の `Asia/Tokyo` とする。 |
| 精度 | 分単位。Schedulerは最大30秒間隔で期限を再確認し、Clock変更や新規登録を次の確認で反映する。 |
| 再起動 | 起動時に保存Jobを読む。停止中に過ぎた実行は追いつき実行せず、次の未来時刻へ進める。 |
| 重複 | 期限到来時に `last_run_at` と `next_run_at` を1回のCASで先に確定してからLM処理を始める。各発生は最大1回だけ試行し、確定直後のプロセス停止時は実行が失われる可能性を許容する（mainの先行更新方式に合わせる）。 |
| 手動実行 | `/cron test` は次回Scheduleを変更せず、通常実行と同じGuild Rate枠を使う。ID省略時は現ChannelにJobが1件だけの場合に限り選ぶ。手動実行はCommand応答の寿命内で完了させ、Component呼び出し終了後に残るDetached Taskへ処理を預けない。 |
| Rate | Guild単位の独立Bucket。既定は3600秒窓・実行ごと3600秒消費（およそ1回/時）。同一Plugin KVのCASで予約し、超過時はその回を実行せず次のScheduleへ進む。 |
| 失敗 | LM・Discord送信の失敗でSchedulerを終了しない。確定済みJobは次回時刻を維持し、rate拒否または処理失敗はChannelへ通知を試みる。 |
- [x] **S8-P09** mainのDiscord Tool・会話返信・File ToolをPluginへ移す。検索、Global / Guildプロフィール、チャンネル操作、1回1投稿の返信、添付一覧・UTF-8読取を個別の最小Scopeで合成する。
  - [x] **S8-P09a** mainのTool定義、引数、応答、副作用と既存Discord APIの対応表を完成する。
  - [x] **S8-P09b** `discord-tools` / `attachment-tools` を再配置し、専用 `discord-reply` と必要なFile APIだけを追加する。
    - [x] **S8-P09b1** Channel表示順、Guild Member prefix検索、指定VC参加者一覧をCore APIへ追加し、一覧をGuild・Channel・Scope境界内に制限する。
    - [x] 会話元Channel / Message / Userの `ToolContext` をLM Tool呼出しまで伝播し、既存のWASM統合経路でIDを確認する。
    - [x] `core.discord.user.profile.*` と `core.discord.thread.create` を追加し、Global Profile取得、画像URLのCore管理、Thread権限を実WASM Componentで確認する。
    - [x] **S8-P09b2** Discord Tool操作とFile Toolを組み合わせ、Built-in Toolをmain相当の機能へ移す。
      - [x] `discord-reply` を独立した1投稿Toolとして追加する。会話ContextのChannel / Message / Userを既定値にし、明示Channel指定も同一GuildのCore権限内に制限する。返信・単独投稿・User 1人への限定Mentionを許可し、投稿済みMessage IDだけを結果に返す。
      - [x] `discord-reply` のTool Context付き呼出しをCore境界から実WASM Componentで確認し、同一Tool呼出しで1投稿だけ行う。
      - [x] `attachment-tools` に`list` / `read` / `attach`を追加する。一覧は最大400 Messageを見て添付最大256件で打ち切り、読取・添付は一覧から得たGuild内Channel / Message / Attachment IDを組み合わせ、UTF-8読取は32 KiB単位にする。
      - [x] ProviderはTool結果の許可済み画像MIMEを`input_image`、他の対応Fileを`input_file`に変換する。画像入力とFile入力のModel能力を個別に確認する。
      - [x] `discord-tools`にGuild固定の`discord` Toolを追加し、Message検索・取得・編集、Reaction、Thread作成、Channel一覧、Voice Channel / 参加者一覧、Member検索、Profile取得、最近の投稿者一覧を既存Core APIの組合せで提供する。プロフィール画像はCore管理の画像StreamをTool添付としてProviderへ渡す。
      - [x] `discord` Toolの実WASM経路でツール一覧、履歴Cursor、Message本文検索を同じGuildのCore APIから確認する。個々のCore権限とDiscord境界はStage 4 / P09b1 / P09b2の既存Component統合確認に委ね、操作ごとの重複テストを増やさない。
  - [x] **S8-P09c** Grant不足、Guild境界、返信先、添付サイズ・MIME、Tool出力を含む1つのTool経路を統合検証する。
    - [x] 2026-12-04 `cargo +stable check --locked --package nelfie-runtime-probe --example provider_probe --example lm_tool_path_consumer_probe --target wasm32-unknown-unknown` 成功。
    - [x] 2026-12-04 `cargo +stable test --locked --lib lm_provider_tool_path_enforces_grants_guilds_and_returns_attachment_and_reply_results -- --nocapture` 成功。LM ChatからProviderのTool Loopを通し、discord-toolsのCore Grant不足とGuild外Channel、16 MiB超の添付拒否、取得添付のMIME・長さ・内容、元Messageへの1回の返信とUser限定Mention、Tool結果のProvider受け渡しを確認した。
- [x] **S8-P09d** `get_user_profile`にGlobal Name、Guild MemberのNickname・Display Name・参加日時・Role ID・Guild画像hashとGlobal / Guild Avatar・Banner・Decoration画像を追加する。Guild参照とGuild画像を別Scopeに分け、Coreが固定CDN URL・画像上限・MIMEを管理し、SDKから型付きMember Profileと画像Streamを使える。
  - [x] `cargo +stable check --locked --package nelfie-discord-tools --target wasm32-unknown-unknown` と `cargo +stable check --locked --package nelfie-runtime-probe --example discord_read_probe --example discord_tools_consumer_probe --target wasm32-unknown-unknown` が成功。
  - [x] `cargo +stable test --locked --lib discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component -- --nocapture --test-threads=1` 成功（1件、159.59秒）。Member metadata、Global / Guild画像Stream、Scope拒否をCore実WASM経路で確認。
  - [x] `cargo +stable test --locked --lib builtin_discord_tool_returns_message_history_pages_through_core -- --nocapture --test-threads=1` 成功（1件、10.36秒）。Guild Member Profileの表示名・参加日時・Roleと、Global / Guildの6画像添付をDiscord Tool経路で確認。
  - [x] Guild Member Scope未承認時のGlobal Profileフォールバックを`cargo +stable check --locked --package nelfie-runtime-probe --example discord_tools_profile_fallback_probe --target wasm32-unknown-unknown`と`cargo +stable test --locked --lib builtin_discord_tool_returns_global_profile_without_member_scope -- --nocapture --test-threads=1`で確認（1件、10.10秒）。Global NameとGlobal画像3件が返り、Guild Profileは空となる。
  - [x] `cargo +stable test --locked --test package plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader -- --nocapture --test-threads=1` 成功（1件、98.22秒）。更新した15 Built-in PluginすべてのWASM / ZIPをCore Package Loaderが受理。

P09b1では `channel.position`、`core.discord.guild.member.search`、`core.discord.voice.state.list` を追加しました。Member検索はGatewayで `GUILD_MEMBERS` Intentを確認し、Voice一覧は対象VCの閲覧権限を先に確認して最大1,000人を返します。実WASMの既存Voice統合テストへ成功・Grant拒否をまとめ、`cargo +stable test --locked --lib discord_voice_apis_enforce_permissions_pcm_ownership_and_stream_cancellation_in_a_component --target-dir target\wasi-api-verify -j 2 -- --nocapture --test-threads=1` が成功しました。`cargo +stable check --locked --lib --target-dir target\wasi-api-verify -j 2` も成功しています。

#### S8-P09a mainline照合

照合元はGitHub `main` の `b7f41ed57cf75ba84f79fceacb8bac31b9bbf1a9`。`discord-tool` は `add_reaction`、`remove_reaction`、`create_thread`、`send_message`、`send_ephemeral_message`、`edit_message`、`fetch_message`、`search_messages`、`list_channels`、`list_voice_channels`、`list_voice_members`、`get_user_profile`、`search_users`、`list_recent_users` の14操作を1つのJSON Toolにまとめる。共通引数は`guild_id`、`channel_id`、`user_id`、`username`、`message_id`、`reaction`、`name`、`thread_type`、`content`、`reply_to`、`query`、`limit`、`online_only`、`role_id`、`include_bots`、`activity_limit`、`channel_type`、`include_members`。Snowflakeは文字列として扱う。検索・一覧は結果JSONを返し、Discord変更操作は1回だけ実行してMessage IDなどの結果と「投稿済み」情報を返す。

`discord-reply` は2000文字以内を1回投稿し、省略時は要求元Messageへの返信、`none`は単独投稿、`request`は要求元への返信を意味する。Mentionは要求元Userまたは明示User 1人だけを許可し、全体・Role Mentionは無効にする。Tool出力に投稿済みのMessage IDを含め、本文を再投稿しないようモデルへ知らせる。File ToolはChannelあたり直近256件の添付参照を保持し、`list`で列挙、`read`でUTF-8の32 KiB以下のChunkを返し、`attach`でCore上限に合わせた最大16 MiBの対応Fileまたは画像を次のProvider入力へ追加する。Profile画像は`get_user_profile`のTool添付として直接Providerへ渡す。

| main機能 | 現行WASI APIと不足 | P09での扱い |
|---|---|---|
| Message取得・履歴・本文検索・最近の投稿者 | `message.get` / `message.list`で合成可能。`discord-tools`は履歴ページングと本文検索を提供 | `discord` Toolで直近100件までを検索し、Core Cursorを次の検索へ渡す。最近の投稿者一覧は最大100件を数える |
| Message送信・編集・Reaction | `message.send` / `message.edit` / `reaction.add` / `reaction.remove-own`がある | 送信は専用`discord-reply`、編集とReactionは`discord-tools`から呼び、既存Core権限検査を使う |
| Thread作成 | `core.discord.thread.create`はText / Announcement ChannelにPublic Threadを作り、Text ChannelではMessageなしのPrivate Threadにも対応 | `discord` Toolから親Channel・任意Message・Public / Privateを渡す |
| Channel一覧 | `guild.channels.list`で可視Channelと基本情報を取得できる | Channel位置で整列し、Voice参加者の任意一覧は最大64 Channelに制限して`member_lists_truncated`を返す |
| Member検索・Profile | `guild.member.search`はGuild Member、`member.get`は起動GuildのMember、Profile ScopeはGlobal User属性とCore経由のAvatar / Banner / Decoration画像を提供する。Member Profile画像は別ScopeでGuild Avatar / Banner / Decorationを読む | username / nickname / Global Nameのprefix検索、Role・Channel活動filter、User IDまたは名前でProfile取得を行う。Global・Guildの画像はTool添付としてProviderへ渡す。Guild Memberが見えない場合はGlobal Profileを返し、Presence filterは提供しない |
| VC参加者・検索Filter | `voice.state.list`はVoice / Stageごとに最大1,000件を返す。Presence APIはない | Voice参加者IDとMute / Deafen状態を返し、`search_users`はVoice参加者または直近Text投稿者で絞る。online-onlyは入力Schemaに出さない |
| 返信先・投稿Context | `message.send`はReplyと許可Mentionを持つ。LM Tool Contextから会話Channel / 要求元Message / Userを受け取れる | `discord-reply`でContext既定の返信と限定Mentionを提供する。Contextは既定値の情報で、認可は毎回Core APIが行う |
| Ephemeral Interaction | LM Tool ContextにアクティブInteraction IDはない。Modal回答後のInteractionはEventから取得できる | LM Toolに汎用Ephemeral送信は提供しない。`modal-builder` はButton / Modal EventのInteraction IDを使い、Modal回答の応答だけ非公開で完了する |
| 添付一覧・読取・Provider入力 | `attachment-tools`は`list` / `read` / `attach`を提供し、Providerは許可済み画像MIMEを`input_image`へ変換する | Coreの16 MiB Binary上限に沿って最大256件の参照、32 KiB UTF-8読取、最大16 MiBの対応File / Image入力を提供する |

新しい操作ScopeはMember検索・参照・Guild Profile画像、Global Profile取得・画像、Voice State一覧、汎用Thread作成に限定する。Message履歴検索・Channel一覧・添付列挙は既存Primitiveの組み合わせで実現する。Global User属性とGuild Member情報は別API・別Scopeに分ける。画像読取は任意URLを受けず、User IDまたは起動Guild内のMemberと画像種別からCoreがCDN URLを確定し、Stream上限・MIMEを検証する。ThreadはMessage指定時だけ履歴権限を確認し、作成種別に応じてPublic / Private権限を別々に要求する。

P09b2のCore Primitiveとして `core.discord.thread.create` と `core.discord.user.profile.*` を実装しました。プロフィール画像はDiscord CDNの固定URLだけを使い、HTTPS・Host・リダイレクト・MIME・16 MiB上限をCore側で検査します。Profile APIはGlobal Userデータのみを返し、Guild Member情報は別APIに分けます。ThreadはText / Announcement ChannelのPublic Thread、Text ChannelのPrivate Threadを作り、Message ID指定時は同Guild・同ChannelのMessageを事前確認します。`cargo +stable test --locked --lib discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component --target-dir target\wasi-api-verify -j 2 -- --nocapture --test-threads=1` が成功し、同じ実WASM ComponentでScope拒否、画像StreamとSVG拒否、Message由来Thread、単独Public / Private Thread、非対応のPrivate + Message組合せ、各権限拒否を検証しました。Core `cargo check` とBuilt-in PluginのWASM `cargo check` も成功しました。Discord CDN実接続と実GuildでのThread作成は未確認です。

`discord-reply` は `core.discord.message.send` だけを要求します。LM Tool ContextのChannel / Message / Userを既定値にし、任意の同Guild Channelを送信先に指定できます。省略時は同じ会話Channelの要求元Messageへ返信し、`none`は単独投稿、User IDまたは`request_author`による1人Mentionを提供します。送信先が会話Channelと異なる場合、要求元Messageへの返信は拒否します。Coreには選択Userだけを許可するMention Policyを渡し、Role / everyone / replied-user通知を無効にします。Tool結果は投稿済みMessage IDを返し、本文を繰り返さないよう示します。`cargo +stable test --locked --lib plugin::registry::tests::builtin_discord_reply_posts_once_to_the_request_context --target-dir target\wasi-api-verify -j 2 -- --nocapture --test-threads=1` が成功し、同じ実WASM Component経路でContext返信と明示Channelへの単独投稿を確認しました。実Guild投稿は未確認です。

`discord-tools`の`discord` ToolはGuild IDを受け付けず、インストール先GuildのCore APIだけを呼びます。`fetch_message`、`search_messages`、`edit_message`、`add_reaction`、`remove_reaction`、`create_thread`、`list_channels`、`list_voice_channels`、`list_voice_members`、`get_user_profile`、`search_users`、`list_recent_users`を提供します。検索・一覧は最大100件、Profile画像は最大16 MiBのCore Binary上限を使います。`get_user_profile`はGlobal NameとGlobal Profileに加え、取得できる場合は起動Guild内のMember情報とGuild画像を含みます。画像はCore管理のStreamからTool添付としてProviderへ渡します。送信は`discord-reply`、添付の一覧・読取・Provider入力は`attachment-tools`に分けています。`send_ephemeral_message`はLM Tool Contextに有効なInteractionがないため提供せず、Presence検索はCore APIがないため省略しました。

`cargo +stable test --locked --lib plugin::registry::tests::builtin_discord_tool_returns_message_history_pages_through_core --target-dir target\wasi-api-verify -j 2 -- --nocapture --test-threads=1` が成功しました。実ManifestとWASM Component間でTool一覧、最近のMessageのCursorページング、`discord.search_messages`からの本文検索を確認しました。各Discord PrimitiveのScope・Guild境界・副作用はStage 4 / P09b1 / P09b2の既存Core Component確認を利用し、Discord Toolの全操作を重複した個別テストにはしていません。

`attachment-tools` は最大400件の直近Messageを走査し、添付参照を最大256件まで一覧します。`read` / `attach`は一覧のChannel・Message・Attachment IDを受け取り、再検索せずMessageと添付の対応を確認します。読取対象はmainと同じUTF-8テキスト拡張子、1回32 KiBです。`attach`はmainの対応File形式とPNG / JPEG / GIF / WebPを受けますが、Coreの既定Binary上限に合わせて16 MiBを最大値とします。`cargo +stable test --locked --lib plugin::registry::tests::builtin_attachment_tool_returns_only_a_granted_message_attachment --target-dir target\wasi-api-verify -j 2 -- --nocapture --test-threads=1` が成功し、同じComponent経路で一覧・UTF-8読取・File Stream・`attachment.read` Grant拒否を確認しました。OpenAI Providerの実WASM・ローカルHTTP統合確認 `cargo +stable test --locked --test package openai_provider_uses_packaged_secret_configured_models_and_granted_wasi_http --target-dir target\wasi-api-verify -j 2 -- --nocapture --test-threads=1` も成功し、Tool結果画像を`input_image`として送信しました。通常のDiscordやOpenAI API接続は行っていません。
- [x] **S8-P10a** Model Controlを`chat`の `/chat model list|get|set` として提供する。モデル変更後の次回Responses呼出しは `builtin_chat_keeps_private_sessions_and_uses_configured_tools` で確認済み。
- [x] **S8-P10b** `modal-builder` Toolでフォーム定義付きの短命・無状態Buttonを投稿し、Button押下でModalを開く。回答は `chat` の既存User/Channel Sessionへ渡し、応答をInteractionへ返す。
  - [x] Toolによるフォーム投稿からButton押下・Modal表示までを実WASM経路で確認する。
  - [x] Modal回答が同じGuild・Channel・UserのChat Sessionへ入り、Ephemeral応答になることを既存Chat統合経路へ加えて確認する。
- [x] **S8-P11** `voice-channel` をmainのVC機能へ拡張する。Join / Leave / Say / Download / Config / AutoRead、User Speaker、Guild・User辞書、ページ操作、Message Eventによる自動読み上げを実装する。音声合成はVOICEVOX互換HTTP APIを呼ぶ。
  - [x] **S8-P11a** Guild・Text Channel・Userごとの設定範囲と音声Queue所有権を定義する。
  - [x] **S8-P11b** 既存Voice API・Event・KVで再生・辞書・読み上げを実装し、HTTP・VC Scopeを分離する。
  - [x] **S8-P11c** Joinから読上げ・切断まで、User設定・辞書適用・Queue終了を1つの音声統合経路で確認する。

### S8-P11a Voice状態とQueueの所有範囲

| データ | 所有者と保存先 | 境界・寿命 |
|---|---|---|
| VOICEVOX Origin・Guild既定Style | Guildの`voice-channel` Plugin設定 | HTTP OriginはBot管理者のWASI HTTP Grantでも制限。Style未設定時のみ既定値を利用 |
| Channel共有読み辞書 | 同Pluginの`core.storage.kv.*` の`channel/{channel-id}/dictionary` | Guild・Plugin・Text Channel単位。同Channelの読み上げ本文へ適用 |
| User Style・速度・音高・Pan・個人辞書 | 同KVの`user/{user-id}/...` | Guild・Plugin・User単位。別Guildへ共有しない |
| Text Channelの自動読上げ・システム告知・並列数 | 同KVの`channel/{channel-id}/...` | Guild・Plugin・Text Channel単位。並列数は1〜4 |
| Voice Connection ID | 同Pluginの実行時メモリ | Guildにつき1接続。Plugin停止時にCoreが接続を解放するため再起動後は再接続が必要 |
| 読み上げQueue | `voice-channel` Pluginの実行時メモリ | Guildにつき1 Queue。Slash CommandとMessage Eventが同じQueueへ登録 |

CoreのVoice送信APIはConnectionあたり同時に1 Streamだけを受け付ける。その制約を維持し、`voice-channel` が単一f32 PCM出力へ合成音声を混ぜて送る。Text Channelの`parallel_count`件までの合成・再生を同時に重ね、Queueの上限を設ける。Voice APIに並列送信操作や別の専用Core APIは追加しない。

自動読み上げはGuild内の`message-created`を購読し、`message.get`で本文を取得する。設定済みText Channelだけを処理し、Bot投稿・本文なし・空文は読み上げない。`join`で呼び出しUserのVoice Channelへ接続し、現在のText Channelの自動読上げを既定で有効にする。`leave`ではVoice Connectionを閉じ、現在のText Channelの自動読上げを停止する。
- [x] **S8-P12** TeX / Typstのmain機能を `document-tools` へ移す。RendererはWASI Component内で任意バイナリを起動せず、CPU・Memory・時間・入出力上限のある外部HTTP Workerへ分離する。
  - [x] **S8-P12a** Rendererのrequest / response、Attachment入力、全ページPreview、Publish ID、Format、上限、Worker隔離契約を[定義](../document-renderer-worker.md)する。
  - [x] **S8-P12b** Plugin WASM/ZIPをSDKで作成し、Core Package Loaderで受理されることを確認する。Origin Grantの拒否は既存Core HTTP Grant統合検証を再利用し、Preview確認後だけのDiscord公開を確認する。
  - [x] **S8-P12c** 1つのローカルWorker統合経路でTeX・Typstの全形式、添付、入力上限、失敗時の未公開を確認する。
- [x] **S8-P13** `/ping`・`/status`・`/bot-health` の利用者向け状態機能を実装し、機能グループで確認する。mainの監視Metrics配信は2026-12-03のユーザー判断により対象外とする。
  - [x] **S8-P13a** 対象外の範囲を明記し、`monitoring` PluginとTCP Metrics endpointを削除する。Gateway Metrics API、Runtime Info uptime、Bot承認付きWASI SocketsなどのCore primitiveは維持する。
  - [x] **S8-P13b** `/ping`・`/status`・`/bot-health` をLinuxの機能グループ検証で確認する。
- [x] **S8-P14** [Command・Event](../main-command-event-inventory.md)と[LM Tool・Config](../main-lm-tool-config-inventory.md)の全件を照合し、対応漏れまたは妥当性のあるScope判断を文書化する。最小GrantとSDK生成物のLoad成功を確認してMainline parityを完了する。
  - [x] 2026-12-04に`git fetch origin main`で参照Commitを再確認。同じCommitであることを確認した。
  - [x] mainのPoise Command・Gateway Eventと、組み込みPlugin Root / Event処理の対応表を更新した。
  - [x] mainの11 LM Toolと全Config/Environment設定を対応表に追加し、仕様差と未解決判断を記録した。
  - [x] S8-P16e SDK/REST API family監査とLoader証跡を参照し、現行15 Built-in PluginのWASM / ZIP受け入れを確認した。
  - [x] ChatのRate窓・Model消費単位をGuild Plugin設定で変更できるようにし、`builtin_chat_keeps_private_sessions_and_uses_configured_tools`で21,600秒 / 300秒の設定とStatus表示を確認した。
  - [x] Country Time差分: `time-tool`にmainと同じ60国コード・代表Timezone変換を追加し、`builtin_time_tool_returns_clock_and_country_time_through_approved_lm_tool_route`で`JP`・未対応`ZZ`を検証した。
  - [x] Context Compaction、Model Control Tool、Presence検索、全体Deadlineは[main LM Tool・Config一覧のS8-P14判断](../main-lm-tool-config-inventory.md#s8-p14の差分判断)に理由と利用者への影響を記録した。
  - [x] discord / attachment / reply / Providerを通るLM Tool経路のGrant・Guild・返信先・添付制限・Tool出力をS8-P09cの基準に沿ってまとめて照合する。
- [x] **S8-P15** [mainのCommand・Event機能一覧](../main-command-event-inventory.md)に記録した差分を実装するか、理由を付けて対象外判断する。画像生成Model切替、Cron Rate状態表示、Message Prefix、Reaction Event、VC参加者案内・無人時退出、Channel/Thread削除時のChat State掃除、Voice辞書の共有範囲を追跡・検証済み。
  - [x] **S8-P15a** mainの `/model image-set` に相当する画像生成Model選択を、同じ`chat` Root下に実装した操作・Provider契約・Rate境界ごと機能グループで検証する。
    - [x] `image-model get|list|set` はProvider Catalogの`image-generate` capabilityだけを選択候補にし、Guild内User単位のKVへ保存する。
    - [x] `image-model generate` は保存済みModel・User Rate・Providerの画像生成Scopeを使い、上限内の画像だけを同じGuild/Channelへ投稿する。
  - [x] **S8-P15b** `/cron rate status` が表示するCron Guild Rateを機能グループで検証する。User Rateは`/chat rate status`に分け、所有範囲をGuild共通とUser単位で明示する。
  - [x] **S8-P15c** v0.2はSlash Commandを唯一のCommand入口とし、`!` prefixは対象外にする。mainのPrefixはPoise Commandの便利な別入口であり、v0.2は各Pluginの単一Root下に機能を集約するため、Prefixまで提供するには独立したMessage解析・返信契約が必要になる。Command機能自体はSlashのPlugin Root配下に残す。mainに合わせ、Chatの`auto-reply`は先頭が`!`のMessageを無視する。
    - [x] `cargo +stable test --locked --lib builtin_chat_keeps_private_sessions_and_uses_configured_tools -- --nocapture` 成功（1件、27.00秒）。Linux実WASM経路で、Auto-reply中の`!chat ask ...`はMessage送信せず、通常Messageには返信することを確認する。
- [x] **S8-P15d** VCの人の参加/退出案内と無人時自動退出を移行する。前後状態EventとChannel権限境界を定義し、機能グループのLinux検証証跡を記録する。
  - [x] **S8-P15d1** Voice State Eventの前後状態、購読開始時の初期状態、移動元/先Channelの権限フィルタをCore/WITで検証する。
  - [x] **S8-P15d2** `voice-channel` の人の参加/退出案内、最後の人が退出した後の再確認、自動退出、自動読み上げ停止、Text Channel通知を検証する。
  - [x] **S8-P15g** Channel/Thread削除時にChat Session・Contextを掃除するEvent契約を機能グループで検証し、削除後に古いStateが使われない証跡を記録する。
  - [x] CoreはPlugin起動世代ごとに最大4,096件のCommand/API参照Channelを追跡し、Event配送前にPlugin RoleとBotの閲覧権限を再確認する。追跡上限は新しいCommand/API参照へ`limit-exceeded`として返す。
  - [x] `channel-deleted` Eventを閲覧確認済みPrivate Threadに配送し、削除後はCoreの権限キャッシュを捨てて再確認する。
  - [x] `chat` が削除対象ThreadのSession・Reaction Context・Channel KVを消去し、同じThread IDでも古いSessionを再利用しない。
  - [x] Commandでのみ利用されたPrivate Threadを、同じPlugin起動世代のEvent購読へ追加し、Event配送前に権限を再確認する。
  - [x] **S8-P15f** `reaction-added` Event配送、Chat Contextへの追加、`/chat clear`後に古いReactionが再利用されないことを機能グループ統合経路で確認する。
  - [x] **S8-P15e** mainと同じText Channel単位の共有読み辞書を維持し、別Channelへの適用・漏えいがないことを機能グループで確認する。
    - [x] Guild共通からChannel共通へ変更し、`dict`・一覧・削除・自動読上げ・手動読み上げ・Tool読上げをChannel KVへ束縛する。旧開発用Guild辞書Keyの自動移行は行わない。
    - [x] Linux機能検証で2つのChannelの辞書分離と、User辞書による同Channel共有辞書の上書きを確認する。
- [x] **S8-P15h** Command定義を説明・固定Choice・動的Autocomplete対応にし、Rust SDKから型付きで使う機能グループ証跡を記録する。
  - [x] **S8-P15h1** ManifestとCore登録をRoot / Group / Subcommand / Argumentの説明、Text / Integer / Numberの固定ChoiceとAutocompleteへ対応させる。Command PluginのHookはFocused Optionと同じPathの他引数を受け取り、最大25件の型付き候補を返す。
  - [x] **S8-P15h2** SDKにCommand Context、Path判定、型付きArgs、Autocomplete入力、Attachment View、Choice Factoryを用意し、Chat Pluginで使う。
  - [x] **S8-P15h3** Chat・RouterのRelease ArtifactをPackage Loaderへ通し、Command登録内容と動的候補のInteraction往復を機能グループで確認する。
- [x] **S8-P16 Rust SDK API-family ergonomics** WITの各API群をRust Plugin作者向けに監査し、よく使う操作を型付き・高水準の共通SDKへまとめ、対応する組み込みPluginへ適用する。mainline由来の機能がない拡張専用APIはSDK fixtureとLoader受入れで確認し、組み込みconsumerを捏造しない。WITの認可境界と低レベルescape hatchは保つ。
  - [x] **S8-P16a** Platform設定/KV、Discord REST・Event・Interaction・Voice、Command、LM Provider・Session・Tool、Formatter・Dynamic、WASI helperの各API群について、反復する低水準処理とSDKの提供先を[sdk API inventory](../sdk-api-inventory.md)へ一覧化する。
  - [x] **S8-P16b** Platform Config/KVに型付きJSON、CAS更新、設定読取の共通Rust APIを整え、`chat`以外の代表Pluginへ適用する。
    - [x] Platform KVのbyte/JSON操作・bounded CAS更新をSDKへ追加し、`chat`と`voice-channel`で使用する。
    - [x] Plugin Configの型付き読取を追加し、5 Pluginへ適用する。
  - [x] **S8-P16c** DiscordのID・ページング・添付Stream・Interaction応答・Event購読・Voice接続に、所有権と取消を保つ共通Rust APIを整える。
    - [x] bounded Binary Stream read helperでlength検証・byte上限・完了Futureをまとめ、Chat・Attachment Tools・OpenAI Providerへ適用する。
    - [x] bounded Binary Stream read helperをDocument Toolsにも適用し、手書きの非bounded collect処理を共通化する。
    - [x] Guild / Channel / Message / User / Role / AttachmentのSnowflake ID newtypeを追加し、Command Context / ArgsとChat Session Keyで型を保つ。
    - [x] Discord Eventの型付きFilter BuilderとStream adapterで購読events・completion Futureを同時に消費し、Chat・Voice Channelへ適用する。
    - [x] Core Event workerはGateway切断・受信欠落・権限更新・retry可能なREST障害後にbackoff付きで再購読し、Guild Channel・権限・Intentを取り直す。欠落しうる復旧中のEventと完了Futureの終了条件をWIT / Core API / Runtime docsへ記録する。
    - [x] Interaction IDを所有するClientからdefer / respond / update / modal / original-edit / followupを呼び、Chat・Modal Builderへ適用する。
    - [x] Voice接続Clientでjoin / state / send / receive / explicit leaveを束ね、Voice ChannelとDiscord Toolsへ適用する。
  - [x] **S8-P16d** LM Session・Provider Stream・Tool入出力に、型付きBuilder / Clientと取消・完了処理を隠す共通Rust APIを整える。
    - [x] 境界付きCursor Paging / Fold helperを追加し、Cursor循環・Item上限・Page上限を検証しながらChat・LM Chat・Command Router・Bot Healthで使用する。
    - [x] LM ToolのJSON bodyとattachment所有権を束ねる`ToolInput` decode / encode APIを追加し、Document Toolsへ適用する。
    - [x] LM Session Clientからcreate / fork / run / cancel / 明示closeを型付きで呼び、paired Stream / Futureを取消・完了処理込みで消費するAPIをChat・LM Chatへ適用する。
  - [x] **S8-P16e** mainline由来の機能に使うAPI群は組み込みPluginとRust例の両方で利用し、WASM ArtifactのCore Package Loader受入れと機能グループ統合証跡を記録する。対応するmainline機能がない拡張専用APIは、その範囲を明記し、SDK fixtureとLoaderを通るProvider/Consumer統合経路で確認する。
    - [x] 共通の`MessageDraft` builderを追加し、Chat・Voice Channel・Discord ReplyとFormatter probeへ適用する。
    - [x] `DynamicClient`とCBOR encode / decode helperを追加し、Scope / contract Versionを型生成時に固定して既存のcustom API provider / consumer統合経路へ適用する。
    - [x] Channel-bound `DiscordMessages`と送信request builderを追加し、Chat・Cron・Voice Channelへ適用する。Message IDとChannel IDを型で保持し、get / list / send / edit / deleteは生成WIT bindingへ委譲する。Chat・Cron・Voice Channelと`discord_event_lm_chat_probe` fixtureで使用する。
    - [x] bounded WASI HTTP request / response helperでURL・headers・request bodyを構築し、応答を8 KiB単位で上限確認しながら読み、trailer completionとstream cancellationを扱う。Document Tools・Voice Channel・OpenAI Providerへ適用する。
    - [x] `GuildPlugins`のbounded `all` / `fold`とtyped Plugin identity、`Runtime`の`Duration` uptime helperを追加し、Command Router・Bot Health・Statusと`platform_probe` fixtureへ適用する。Gateway metricsはCore primitiveとして維持し、共通処理がないため高水準wrapperは作らない。
    - [x] `DiscordGuild`でactivation Guildを読み、`BotIdentity`でtyped `UserId`を返すAPIを追加し、Bot Health・Status・Chat・Cron・Voice Channel・`discord_read_probe`へ適用する。
    - [x] `DiscordChannel::get`と`DiscordGuildChannels::in_guild`を別Clientにして、異なるWIT ScopeをPlugin単位で選べるようにする。Cron・Discord Tools・`discord_read_probe`へ適用する。
    - [x] `DiscordAttachments`でChannel / Message / Attachment IDを束ね、raw Binaryと上限付きbyte読取を提供する。Attachment Toolsと`discord_read_probe`の両方で使い、bounded read・raw Stream・Grant境界を機能グループで確認する。
    - [x] `InteractionAttachments`でInteraction所有権とtyped Attachment IDを結び、raw Stream / bounded byte readを提供する。Chat・Document Tools・`discord_interaction_probe`へ適用する。
    - [x] `DiscordProfiles`でtyped User IDにGlobal ProfileとAvatar / Banner Stream操作を束ね、raw Stream / bounded byte readを提供する。Discord Toolsと`discord_read_probe`へ適用する。
    - [x] `DiscordGuildMemberProfile`でtyped User IDを起点にactivation GuildのMember取得とGuild Avatar / Banner / Decorationのraw Stream・bounded byte readを束ね、Discord Toolsと`discord_read_probe`へ適用する。
    - [x] `DiscordReactions`でMessage IDにReaction追加・自分のReaction削除を束ね、`DiscordThreads`で親Channelに単独 / Message起点のThread作成を束ねる。Discord Toolsと`discord_read_probe`へ適用する。
    - [x] `DiscordGuildMembers::search`でGuild Member Searchのtyped Record返却を共通化し、Discord Toolsと`discord_read_probe`へ適用する。Kick / Banはmainに利用者機能がなく、再利用Clientの共通Workflowもないためdirect WIT bindingを維持する。
    - [x] `command_api!`に生成`discord-types` moduleを受け取る短い呼出し形を追加し、ChatのCommand / Autocomplete binding列挙を1引数に減らす。
    - [x] **retired** 初期実装では`GuildCommands::sync`をSDKへ置きRouterから使った。登録・同期・配送をCoreへ移した2026-12-04にSDK helperとそのWIT APIを削除した。
    - [x] Message・Channel以外のDiscord REST familyなど残るSDK API familyを監査する。Guild Command登録はCore基盤責務のためPlugin SDKへ公開しない。Guild Member direct-get / kick / ban、Gateway Metrics、および型付きProvider requestの1対1呼出しは複数利用Plugin共通の追加Workflowがないため生成WIT bindingを維持する。残るPlatform / LM / Event / Interaction / Voice / Formatter / Dynamic / WASI API familyの使用先と対象外理由を[sdk API inventory](../sdk-api-inventory.md)へ記録する。
    - [x] built-in Pluginの現行ArtifactをPackage Loaderへ再度通し、Formatter・Dynamic等に現行consumerが存在しない場合は対象範囲とfixture証跡を記録する。
    - [x] Formatter familyはmainに該当する組み込みconsumerがない拡張専用APIとして扱う。`MessageDraft` SDKを`discord_format_consumer_probe`で使用し、`formatter_binding_routes_drafts_and_attachment_streams_between_wasm_plugins`でCore Package Loaderを通るProvider/ConsumerとDraft・Attachment Streamを確認する。組み込みconsumerは追加しない。
    - [x] Custom Dynamic API familyはmainに該当する組み込みconsumerがない拡張専用APIとして扱う。型付き`DynamicClient`を`consumer_probe`で使用し、`guest_routes_typed_and_custom_calls_between_stores`でCore Package Loaderを通るProvider/Consumer、Scope・Version・CBOR契約を確認する。組み込みconsumerは追加しない。
  - [x] **S8-P16f** Command Autocompleteの高水準SDKでFocused Optionの型と他引数を読め、型の一致とDiscord上限25件を守るChoice Builderを提供する。Chatで候補返却に使い、Manifestの各階層の説明・固定Choice・Autocomplete指定とWIT Hookを統合確認する。

- [x] **S8-P19 VOICEVOX playback streaming** HTTP BodyをCoreの既存Stream配送とWASI 0.3 Body Stream上で消費し、Voice Pluginで受信からPCM送信までを有界化する。WITやCoreの配送は、検証で具体的な欠陥が見つからない限り変更しない。
  - [x] Rust SDKにStatus / Headers付き`send_stream`と、上限付き`ResponseBody::next_chunk` / 明示的な全量`collect`を追加する。既存`send`は同じStream APIを使う収集wrapperにする。
  - [x] `say`、LM `speak`、自動読み上げで任意のBody/WAV chunk境界に対応する増分RIFF/WAV解析を行い、最大4件のQueueと音声あたり2 PCM frameの有界Queueで送信までバックプレッシャーをつなぐ。`download`のみ添付用全量保持を継続する。
  - [x] WAV形式、4 MiB上限、Pan、既定Style fallback、HTTP Grant / 取消 / 期限、Voice送信エラーの既存契約を保ち、Voice統合経路と全Plugin Package Loaderで確認する。

- [ ] **S8-P20 Voice PCM formats** Songbirdの入出力形式に合わせたVoice PCM APIを整え、Core Package Loaderで受理されることを確認する。
  - [x] WITで`send-i16` / `send-f32` / `receive-i16` / `receive-f32`と対応する型名を明示し、Scopeを各形式に分ける。
  - [x] CoreでSongbirdのf32送信とi16受信を直接利用し、反対形式はCore境界で変換する。
  - [x] SDKを1つのVoice APIへまとめ、4操作を明示名だけで公開する。Voice Channelは推奨のf32送信を使う。
  - [x] Linux Core / SDK / Voice Plugin WASM / Discord Voice Probe / HTTP Voice Probe / Stage 7 Voice Probe checksを通し、v0.3.6 Voice Plugin WASM / ZIPを`target/fresh-install`へ生成した。28成果物のSHA-256とZIP integrityを確認。
  - [ ] Core Package Loader acceptanceを確認し、実Voice playbackの状態を記録する。

- [x] **S8-P21 Discord cache and event concurrency** [Gateway Cache / Event設計](../gateway-cache-events.md)に沿ってCore共有状態キャッシュとPlugin内のbounded worker経路を実装し、MessageCreateからVOICEVOX HTTP開始までの直列待ちを取り除く。
  - [x] Twilight CacheをGateway dispatchより前に更新し、Guild / Channel / Role / Member / MessageのCore APIでキャッシュhitと安全なREST fallbackを使い分ける。Messageは既存`MessageRef` Eventのまま通常の`message.get`でキャッシュhitさせる。
  - [x] Gateway reconnect / Resume / Event欠落時に古いキャッシュを認可根拠に使わない。Member未cache時は`GUILD_MEMBERS`を既定要求せずRESTへfallbackする。
  - [x] Voice LifecycleのEvent reader、FIFO speech coordinator、Button worker、bounded synthesis concurrency、PCM mixerを有界化し、順序・`parallel_count`・キャンセル・満杯時の方針を決定的にする。
  - [x] LinuxでCache order / REST fallback / permission equivalence / Member intent fallback / stalled HTTP concurrency / FIFO / queue-full / cancellation / cross-Plugin isolationを確認し、最新版v0.3.7のCore Package LoaderとVoice Plugin artifactsも確認する。

#### S8-P13a 対象外判断

`main` にはGateway・VOICEVOX状態などを返すTCP Metrics機能がありますが、2026-12-03にユーザーが不要と判断したため、監視Pluginとしては提供しません。`monitoring` Plugin、TCP endpoint、監視専用のVOICEVOX確認設定とloopback固定を削除しました。Gatewayの集計値を取得するCore API、Runtime Info uptime、Socket Scope・Linker・Address Checkは、他Pluginから利用する汎用Core primitiveとして維持します。`/ping`・`/status`・`/bot-health` は独立した機能として残します。

### Practical follow-up ローカル証跡
- 2026-12-06 S8-P21 Discord cache and event concurrency: Core所有のTwilight `InMemoryCache`をChannel / Guild / Role / Member / Message / Userへ適用し、Gatewayイベント配送前に同期更新する。MessageCreateは既存`MessageRef` Eventのまま本文を保持してCore `message.get`で再利用する。50件/channelのMessage上限、完全性marker、 reconnect / close / invalidated session / Resume / receive error後の全消去、cache miss時のREST fallbackを実装した。Member Intentは`NELFIE_GUILD_MEMBERS_INTENT` opt-in（default false）で、member権限情報が不完全ならRESTへ戻す。Discord権限計算はTwilight permission calculatorに揃え、Core固有Grant・所有権・Plugin仮想Role・Bot Administrator境界を維持。
- 2026-12-06 Discord typing indicator: Message Event向けAPIがなかったため、独立WIT interface `discord-typing.trigger` / Scope `core.discord.channel.typing` とSDK `DiscordTyping::while_working` を追加。CoreはGuild所属、Channel可視性、BotとPlugin Role双方の送信権限を確認し、SDKはDiscordの10秒Indicatorを8秒間隔で更新して処理完了時にHTTP要求をdropする。Chat Manifest v0.2.4は新Scopeを要求し、Mentionは処理開始から返信送信まで、Auto-replyは応答が決まった後の生成中に表示する。Typing失敗ではChat処理を失敗させない。Linux Core / Chat Check、Core Release Build、Chat WASM / ZIP Build、28件Checksum照合、オフラインUpgradeによるPackage Loader受理、再起動後のGateway READYと7 Plugin起動を確認。Guild上のScope承認とTyping表示操作は未確認。テストは実行していない。
- 2026-12-06 Chat typing stop修正: DiscordログからTyping初回通知の後、SDK `PluginClock::sleep` がManifest未宣言の `core.wasi.clocks.monotonic-clock.wait-for` を呼び、WASI Scope拒否でPlugin worker全体が停止したと特定。Chat Manifestをv0.2.5へ上げてこの自動Grant Scopeを宣言し、`target/fresh-install/chat.wasm` / `chat.zip`を再生成した。28成果物のChecksumとZIP整合性を確認。Guild `1327811830780788818`では停止時にChatがdisabled v0.2.4だった。Databaseをバックアップし、オフライン`plugin upgrade`でv0.2.5をPackage Loaderへ通した後、保存済みPlugin状態を維持してChatを再有効化。Core再起動後にGateway READYと7 Plugin起動を確認。実メンションによる更新待ち・最終返信は再確認していない。テストは実行していない。
- 2026-12-06 Chat復旧: `/chat ask` の本文省略は入力案内を返すよう変更し、InvalidArgumentをモデル・Mode・Rateの誤った説明へ変換しない。保存済みの古いText/Image Model IDは現在のProvider CatalogからCapability一致するModelへ選び直し、無効なChannel Mode / Prompt / Rate設定も既定値へ戻す。壊れたRate Line・Clear位置・Auto-reply判定・Reaction履歴も安全な初期値へ戻す。Mention処理の履歴一覧に本文なしのキャッシュMessageが含まれても、受信した本文付きMessageを優先する。`/chat status`で稼働中が確認された一方、実Mentionは失敗したため、返信へ処理段階と`CallError`診断コードを含めた。`/chat model list`が`InvalidArgument`だったため実DBを読み取り、Guildの`openai-provider` Configが未保存と判明。API Keyは既存PackageのSecretを使い、過去のStage 9実Guild確認でも使用した`gpt-6-luna`をモデルとしてProvider Configへ保存。Core再起動後、Gateway Readyと7 Plugin起動を確認。`/chat model list`とMention応答の再操作結果は未確認。
- 同日、Voice Lifecycleをbounded speech / VoiceState FIFO（4件）とButton lane（16件）へ分け、新しいEvent readerはtry-sendのみで滞留を待たない。音声再生は4スロットの予約順を維持し、各HTTP producerから最大2 PCM frameを単一mixerへ流す。`parallel_count`は1–4の同時PCM mix数、Queue満杯時は各laneの最新Eventをdropする。HTTP Body/WAV逐次解析でPCMを送信してから次のBody chunkを読むため、再生開始前に全量を受信しない。Command経路のjoin/leave告知はrequest context内でawaitし、Lifecycle Task外でspawnされたTaskが即時dropされる問題を避ける。
- 実行したLinux確認: `cargo fmt --all -- --check`、`cargo check --workspace`、`cargo test -p nelfie-voice-channel --lib -- --test-threads=1`（2件成功）、Core cache / Gateway order / REST fallback / permission / intent関連unit testsは`cargo test --lib -- --test-threads=1`の初回実行で成功。`builtin_voice_keeps_processing_bounded_events_while_synthesis_body_is_open`（1件成功）は1件目のSynthesis Bodyを開いたまま最初のPCMを再生し、2件目のMessageCreateから2件目のHTTP queryが始まること、`parallel_count=2`のPCM mix、Button応答、Plugin dropによるHTTP stream cancellationを確認。さらに独立したDiscord Event PluginへMessageDeleteと2件のVoiceStateChangedを送信し、Voice HTTP Bodyを開いたまま別PluginのEvent workflowが完了してsubscriberを解放することを確認した。Voice join announcement / streaming (`builtin_voice_announces_participants_and_leaves_after_the_channel_is_empty`, `builtin_voice_tool_uses_granted_voicevox_http_and_streams_pcm_through_its_queue`) とPing / Status、Bot Health、Cronの修正後の個別統合も成功。イベントlane full時の古い4 speech / VoiceState・16 Buttonを保ち新規をdropするunit testも成功。
- 広範囲`cargo test --lib -- --test-threads=1`の初回結果は50成功 / 7失敗。Embed共通整形およびf32出力に対する古い期待値は個別テストを新契約に合わせて修正し、Ping/Status・Bot Health・Cron・Voice 3経路を再実行して成功した。Chat modal submission deadlineとDiscord read/delete probeの起動時`invalid-result`は個別再実行でも失敗し、本変更との因果関係は未確定。残る2件は本作業の focused testsでは再現していない。
- `cargo clean`で45,177 files / 20.6 GiBを削除。`target/fresh-install`は実行前に外部一時領域へ退避・復元。Manifest v0.3.7のVoice WASM / ZIPを再生成し、Core Package Loader acceptance（`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`、1件成功、73.33秒）、28成果物のSHA-256、`voice-channel.zip`のintegrityを確認。
- 2026-12-06 install packages: SDK build loopで全14 Built-in PluginのRelease WASM / ZIPを`target/fresh-install/`へ生成し、Core Package Loader acceptance（`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`、1件成功、73.53秒）、28成果物のSHA-256、14 ZIPすべてのintegrityを確認。OpenAI API Keyを含むZIPを保護するためDirectoryを`700`、成果物とChecksumを`600`に設定。これはGuildへのInstallではなく、CoreからInstall可能なPackage生成までの確認。
- 同日、Core再起動: `cargo clean`後に動き続けていた旧Release processを終了し、現行CoreをRelease build。既存DBの2 Guildに残っていた`voice-channel v0.3.4`が削除済みScope `core.discord.voice.audio.send`でRegistry復元を止めたため、DBを消去せず`plugin upgrade`でv0.3.7へ更新。Upgradeは同じIdentityの有効状態・設定・KVを保持し、互換grantだけを引き継いだ。DiscordのCommand PATCHが約16秒のRate Limit retryを返す状況で既定15秒のDiscord timeoutがCore起動を止めたため、Guild Command同期に限って60秒の期限を追加。再起動後Gateway READYと`Nelfie Core started ... message_content_intent=true ... plugins=7`を確認。Chatへの再メンションによる実Guild応答はユーザー確認待ち。
- 2026-12-04 S8-P16c Event recovery: `discord_message_event_runs_builtin_lm_chat_and_sends_the_reply`でGatewayReconnect後に購読SourceとGuild Channel一覧を取り直し、その後のMessage Eventが再配送されることを実WASM経路で確認（1件、17.19秒）。retry可能なUnavailable / Busy / Timeout / upstream 408・429・5xxは250 ms〜30秒のbackoffで再試行し、429の`retry-after`を尊重する。Chatは完了FutureにScope / Permission系の回復不能エラーが来てもEvent機能だけを終了し、Command Pluginを停止しない。LinuxローカルProbeで、実Guild接続はしていません。

- 2026-12-04 S8-P15a/P15d/P15g初回実装: Chat配下に `image-model get|list|set|generate` を追加し、Provider Catalog capabilityで候補を選び、Guild内User単位の設定・Rate・16 MiB上限付き画像投稿を実装しました。Voice State Eventを前後状態に変更し、前後どちらかの許可Channelに一致する場合だけ配送、非許可側IDをredactする処理を追加しました。Channel/Thread削除を共通 `channel-deleted` Eventにまとめ、`chat` の対象SessionとChannel KV掃除を追加しました。当時はCore Package LoaderとFeature Event経路の検証、およびCommand経由だけのPrivate Thread追跡が未完了でした。後続のS8-P15a/d/g・S8-P16e証跡を参照してください。
- 2026-12-04 S8-P15h完了: Root・Group・Subcommand・Argumentの説明、固定Choice、動的Autocomplete HookをWIT・Manifest・Core・Router・Chatで接続しました。AutocompleteはFocused Optionと他引数を受け、Coreが型・候補数・期限を検証してDiscordへ返します。Rust SDKに型付きCommand / Args / Autocomplete / Attachment / Choiceヘルパーを追加し、Chat Pluginへ適用しました。`builtin_chat_keeps_private_sessions_and_uses_configured_tools` で実Chat・Router WASMを使ったGroup / Root説明、固定Choice・Autocomplete定義、 `/chat model set` の候補2件往復を確認しました。`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader` は15 Built-in PluginすべてのWASM / ZIPを受理しました。
- 2026-12-04 S8-P13b完了: `builtin_ping_and_status_commands_report_runtime_information` で `/ping` の編集応答と遅延値、`/status` のVersion・Linux Runtime・Bot User IDを確認し、`builtin_bot_health_command_reports_discord_and_guild_plugin_status` でGuild状態と非公開応答を再確認しました。どちらもProbe Discordを使うLinux WASM統合経路で、実Guild接続はしていません。
- 2026-12-04 S8-P15a完了: `builtin_chat_keeps_private_sessions_and_uses_configured_tools` で、Text/Image capabilityを分けたProvider Catalog、画像Model Autocomplete、User別の選択、既定Modelへの分離、選択ModelのRate消費差分、Guild/ChannelへのPNG添付投稿をChat・Provider・Routerの実WASM間で確認しました。Linuxで1件成功。実Guild接続はしていません。
- 2026-12-04 S8-P15b完了: `builtin_cron_persists_jobs_runs_due_work_and_routes_its_tool` で、Guild Rateを消費した後の `/cron rate status` がGuild共通の残量・毎時回復・全回復予定を表示することを確認しました。1件成功。`tests/package.rs` の`guest_routes_` 2件もFixture ProviderのImage Export契約更新後に成功しました。LinuxのProbe/WASM経路で、実Guild接続はしていません。
- 2026-12-04 S8-P15f完了: `builtin_chat_keeps_private_sessions_and_uses_configured_tools` のLinux実WASM統合経路で、`reaction-added`をChatのChannel KVへ保存し、Message 22へのReactionが次の会話Contextへ含まれること、`/chat clear`後に履歴を読み直してもReactionが応答へ再利用されないことを確認しました（`reaction context used` / `reaction cleared`、1件成功、25.91秒）。イベント応答を本文で待ち、非同期送信記録との競合を避けています。実Guild接続はしていません。
- 2026-12-04 S8-P15g実装・証跡: 同じChat Linux実WASM統合テストで、Reaction Eventにより閲覧確認されたPrivate Threadへの`ThreadDelete`配送、`enabled`・`mode`・`reaction-history` KVの消去、`thread-session-seed`を含まない新Sessionへの切替を確認しました。削除後に同Threadへ送るReactionは再認可で拒否され、対照の既知Channel Eventは届くことも確認しました（1件成功、25.63秒）。当初残っていたCommandだけで参照されたPrivate Threadの追跡も、後続のS8-P15c/P15g統合確認で完了しました。実Guild接続はしていません。
- S8-P16 Platform / LM / Stream進捗: `nelfie-plugin-sdk` にKV byte/JSON read/write/delete、bounded CAS JSON update、typed Plugin Config read/default helpersを追加し、KVをChat・Voice、ConfigをChat・Voice・Cron・OpenAI Provider・Document Toolsへ適用しました。LMではbounded Cursor Paging / Fold helperをChat・LM Chatへ、attachment ownership付き`ToolInput`をDocument Toolsへ適用しました。Platform pagingはCommand Router・Bot Healthへ適用しました。Discord/Provider Binary用のbounded Stream readerはChat・Attachment Tools・Document Tools・OpenAI Providerで使用します。Event・Interaction・Voice、REST request builder、WASI HTTPのSDK移行証跡は下記P16c/P16e項目に記録済みです。残るfamily基準はFormatterとCustom Dynamicの組み込み利用先です。
- 2026-12-04 S8-P16d完了: SDKにWIT Stream readerの`StreamRead` adapterと`finish_stream`を追加し、イベント消費中も対応するcompletion Futureをpollし、どちらかのError時に他Resourceをdropする形でChat・LM Chatへ適用しました。typed LM Session Clientはcreate / fork / run-turn / cancel-turn / closeを包み、Dropで非同期closeを装わず、ChatのSession管理へ適用しました。`cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-chat --package nelfie-lm-chat --package nelfie-modal-builder --target wasm32-unknown-unknown`成功。`builtin_chat_keeps_private_sessions_and_uses_configured_tools`成功（1件、27.21秒）。`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`成功し、現行15 PluginすべてのWASM / ZIPを受理（1件、93.91秒）。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16c完了: Discord Snowflake ID newtype、Event Filter Builder、bounded Binary Stream reader、ID-bound Interaction client、Voice connection/state clientを追加し、Chat・Voice Channel・Discord Tools・Document Tools・Modal Builder・Attachment Tools・OpenAI Providerへ適用しました。Chat・Voice ChannelはEvent streamとcompletion Futureを同時に処理し、Voiceの切断は明示的に行います。`cargo +stable fmt --all -- --check`、`cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-chat --package nelfie-voice-channel --package nelfie-discord-tools --package nelfie-document-tools --target wasm32-unknown-unknown`が成功。`builtin_chat_keeps_private_sessions_and_uses_configured_tools`成功（1件、27.82秒）、`builtin_voice_tool_uses_granted_voicevox_http_and_streams_pcm_through_its_queue`成功（1件、21.00秒）、`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`成功し15 PluginすべてのWASM / ZIPを受理（1件、94.73秒）。LinuxのProbe/WASM経路で、実Guild接続はしていません。
- 2026-12-04 S8-P16e進捗: Common `MessageDraft` builderをChat・Voice Channel・Discord ReplyとFormatter consumer probeへ適用し、Dynamic API用の型付きCBOR `DynamicClient` / codecを追加して既存provider / consumer fixtureへ適用しました。`cargo +stable fmt --all -- --check` と `cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-runtime-probe --example consumer_probe --example provider_probe --example discord_format_consumer_probe --target wasm32-unknown-unknown` が成功。`guest_routes_typed_and_custom_calls_between_stores`成功（1件、19.40秒）、`formatter_binding_routes_drafts_and_attachment_streams_between_wasm_plugins`成功（1件、4.87秒）。後続のSDK移行後Loader確認は下の記録を参照。LinuxのProbe/WASM経路で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Dynamic SDK改善: `dynamic_api!`の型宣言へScope / contract Versionを固定し、Client生成時の任意文字列による不一致を防ぎました。`consumer_probe`を新形式へ移行し、`cargo +stable fmt --all`、SDK・ProbeのLinux WASM check、`guest_routes_typed_and_custom_calls_between_stores`成功（1件、21.88秒）で型付きCBOR要求・応答とCore契約配送を確認しました。mainにこのAPIを使う組み込み機能はないため、Formatter / Dynamic familyのP16e完了条件は未達のままです。
- 2026-12-04 Mainline API consumer再照合: `git fetch origin main`後も参照Commitは`b7f41ed57cf75ba84f79fceacb8bac31b9bbf1a9`でした。Formatter / Dynamic APIを検索し、mainにはMessage FormatterやPlugin間独自APIを使う機能がないことを再確認しました。該当familyへ場当たりな組み込み呼出しは追加せず、具体的なmainline由来consumerがないためP16eを未完了のまま保持します。
- 2026-12-04 S8-P16e Loader追確認: `cargo +stable test --locked --package Nelfie --test package plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader -- --nocapture --test-threads=1`成功（1件、92.54秒）。DraftBuilder適用後の現行15 Built-in PluginすべてのWASM / ZIPをPackage Loaderが受理しました。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e SDK継続: `nelfie_plugin_sdk::message_api!`でChannel-bound Message Clientとfluent send builderを追加し、Chatの返信送信とVoice Channelの告知送信へ適用しました。Message ID / Channel IDをnewtypeで受け、get / list / send / edit / deleteは各Core WIT bindingへ委譲します。`wasi_http_api!`は1 byteごとの`StreamReader::next`から8 KiBのbounded readへ変更し、上限越過とCancelledを検出し、0件readをEOFと誤認せずresponse trailer Futureをawaitします。Voiceの従来HTTP helper統合が`Unavailable`で失敗することを確認後、bounded chunk readに修正して再実行し成功（1件、19.65秒）。同じHTTP helper経路でOpenAI Provider（1件、15.95秒）とDocument Tools（1件、17.07秒）、Message API適用後のChat統合（1件、29.05秒）、Clock API移行済みCron（1件、40.42秒）とPing（1件、7.30秒）の統合テストが成功。`cargo +stable test --locked --package Nelfie --test package plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader -- --nocapture --test-threads=1`も成功（1件、95.78秒）し、Message API適用後の現行15 Built-in PluginすべてをPackage Loaderが受理しました。`discord_event_lm_chat_probe`でSDK Message Clientを使うWASM example checkも成功し、`discord_message_event_runs_builtin_lm_chat_and_sends_the_reply`が成功（1件、16.55秒）してget・返信送信とEvent経路を確認。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Platform情報SDK: `GuildPlugins`がPlugin identityを`PluginId` newtypeへ変換し、bounded `all` / `fold`を提供。`Runtime::get`はuptime秒を`Duration`へ変換します。Command Router・Bot Health・Statusと`platform_probe`へ適用。`platform_api_persists_data_and_isolates_guilds`成功（1件、15.40秒）でページング、typed Plugin ID、Runtime Info、未承認Guildでの自動Runtime Info利用を確認。`builtin_ping_and_status_commands_report_runtime_information`成功（1件、8.52秒）、`builtin_bot_health_command_reports_discord_and_guild_plugin_status`成功（1件、6.08秒）、Routerを含む`builtin_chat_keeps_private_sessions_and_uses_configured_tools`成功（1件、28.89秒）。SDK・対象Plugin・`platform_probe`のLinux WASM checkと`cargo +stable fmt --all -- --check`成功。更新後の`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`も成功（1件、96.48秒）、現行15 Built-in PluginのWASM / ZIPを受理。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Channel SDK: `DiscordChannels`でtyped Channel IDのgetとGuild内listを共通化し、Discord Toolsと`discord_read_probe` fixtureへ適用。Probeに残っていた旧Voice State Event fieldとHost fixture添付byteの期待値を現行WIT / fixtureに同期。`cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-discord-tools --target wasm32-unknown-unknown`、`cargo +stable check --locked --package nelfie-runtime-probe --example discord_read_probe --target wasm32-unknown-unknown`と`cargo +stable fmt --all -- --check`成功。`discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component`成功（1件、145.61秒）し、typed Guild Channel list / getと既存REST権限・添付・Reaction・Thread・Profile・Moderation群を確認。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Channel API Loader追確認: `cargo +stable fmt --all -- --check`、SDK・Chat・Voice Channel・Discord Tools・Command Router・Bot Health・StatusのLinux WASM check、`platform_probe` / `discord_event_lm_chat_probe` / `discord_read_probe`のWASM checkが成功。更新後の`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`も成功（1件、95.71秒）し、Channel Clientを使う現行15 Built-in PluginのWASM / ZIPを受理。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Discord Attachment SDK: `attachment_api!`にtyped Channel / Message / Attachment IDで束縛する`DiscordAttachments`を追加し、元のBinary Streamを返す`read`と、共通Binary helperで上限・length・完了Futureを扱う`read_bytes`を提供しました。`attachment-tools`と`discord_read_probe`へ適用。`cargo +stable fmt --all -- --check`とSDK・Attachment Tools・ProbeのLinux WASM checkが成功。`builtin_attachment_tool_returns_only_a_granted_message_attachment`成功（1件、11.41秒）で、実WASMの2添付読取、Message参照、Attachment Read Grant取消後の拒否を確認。`discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component`も成功（1件、146.97秒）し、Probe内のbounded read・raw Stream・添付参照と他REST操作の権限境界を確認。変更後の`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`成功（1件、96.34秒）で現行15 Built-in PluginのWASM / ZIPを受理。その他Discord REST familyは未完了。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Interaction Attachment SDK: `interaction_attachment_api!`にInteraction IDとtyped Attachment IDを束ねる`InteractionAttachments`を追加し、raw Stream / bounded byte readを提供しました。ChatはFile Streamを保持し、Document Toolsは10 MiB入力上限へbounded readし、`discord_interaction_probe`が両経路を使います。`cargo +stable fmt --all -- --check`とSDK・Chat・Document Tools・ProbeのLinux WASM checkが成功。`discord_interaction_context_enforces_acknowledgement_expiry_and_instance_attachment_ownership_in_a_component`（1件、6.62秒）、`builtin_chat_keeps_private_sessions_and_uses_configured_tools`（1件、28.51秒）、`builtin_document_tools_returns_preview_then_publishes_its_bound_draft`（1件、16.29秒）が成功。更新後の`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`成功（1件、96.04秒）で現行15 Built-in PluginのWASM / ZIPを受理。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e User Profile SDK: `user_profile_api!`にtyped User IDを束ねる`DiscordProfiles`を追加し、Profile取得、raw Avatar / Banner Stream、bounded byte readを提供しました。Discord Toolsは添付Streamを保持し、`discord_read_probe`はAvatarをbounded readしてlengthと完了を検証します。`cargo +stable fmt --all -- --check`とSDK・Discord Tools・ProbeのLinux WASM checkが成功。更新後の`discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component`成功（1件、145.11秒）でProfileと画像のScope / Stream経路を確認。`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`も成功（1件、95.87秒）し、変更後の現行15 Built-in PluginのWASM / ZIPを受理。その他Discord REST familyは継続中。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Reaction / Thread SDK: `reaction_api!`のMessage-bound `DiscordReactions`と`thread_api!`のChannel-bound `DiscordThreads`を追加し、Discord Toolsと`discord_read_probe`へ適用しました。`cargo +stable fmt --all -- --check`、Discord Tools / ProbeのLinux WASM checkが成功。`discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component`成功（1件、148.10秒）し、Reaction add/remove、Message起点と単独Public / Private Thread、非対応組合せ、各Scope拒否を同じ実WASM経路で確認。`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`成功（1件、96.63秒）で更新後の現行15 Built-in PluginのWASM / ZIPを受理。Guild/member/moderation REST familyは継続中。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Guild / Current User SDK: `guild_api!`の`DiscordGuild`と`current_user_api!`のtyped `BotIdentity`を追加し、Bot Health・Status・Chat・Cron・Voice Channel・REST Probeへ適用しました。`cargo +stable fmt --all -- --check`と各対象のLinux WASM checkが成功。`discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component`（1件、148.49秒）、`builtin_ping_and_status_commands_report_runtime_information`（1件、7.64秒）、`builtin_bot_health_command_reports_discord_and_guild_plugin_status`（1件、5.44秒）、Chat（28.06秒）、Cron（36.75秒）、Voice（19.96秒）の統合が成功。`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`も成功（1件、96.64秒）し、変更後15 Built-in PluginのWASM / ZIPを受理。`discord-current-user` Scopeは既存APIを使い、新しい権限境界は追加していません。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Command SDK ergonomics: `command_api!(discord_types)`の短縮呼出しを追加し、Chat内の7個の生成型パス列挙を1引数へ整理しました。Manifestの説明・固定ChoiceとSDKの型付きAutocomplete Hook契約には変更ありません。`cargo +stable fmt --all -- --check`、Chat WASM check、`builtin_chat_keeps_private_sessions_and_uses_configured_tools`（1件、28.71秒）、`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`（1件、96.75秒）が成功し、現行15 Built-in PluginのWASM / ZIPを受理。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Guild Member Search SDK: `guild_member_api!`で型付き`Member`を返す`DiscordGuildMembers::search`を追加し、Discord Toolsの2検索箇所と`discord_read_probe`へ適用しました。Probe Manifestに既存の`core.discord.guild.member.search` grantを追加し、`cargo +stable fmt --all -- --check`、Discord Tools / ProbeのLinux WASM check、`discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component`成功（1件、153.06秒）でGuild検索結果・既存Scope境界を確認。`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`成功（1件、96.23秒）で現行15 Built-in PluginのWASM / ZIPを受理。Kick / Banはmainの利用者機能ではなく共通Client Workflowもないため、直接WIT APIをProbeで確認し高水準SDK wrapperは追加しない。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e Command SDK完了: `GuildCommands::sync`へGuild Command Rootの取得・upsert・stale削除をまとめ、Command Routerへ適用しました。`cargo +stable fmt --all`、SDK / RouterのLinux WASM check、`discord_commands_sync_per_guild_and_route_through_wasm_plugins`成功（1件、13.13秒）でGuildごとの登録・ルーティングと再起動後の削除を確認しました。更新後の`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`も成功（1件、96.83秒）し、現行15 Built-in PluginのWASM / ZIPを受理しました。REST auditでは直接User Member get・kick / ban、Gateway Metrics、型付きProvider Requestなどに複数Pluginで共有するWorkflowはなく、低レベルWIT bindingをescape hatchとして維持します。Formatter・Dynamicの既存WASM fixture証跡も確認済み。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16f Command API ergonomics: `Autocomplete::args()`で同Subcommandの他引数へアクセスでき、型付き`CommandChoices`がDiscord上限25件で候補Iteratorを止めるようにしました。ChatのModel Autocompleteと`discord_command_probe`でSDKを使用。ManifestのRoot / Group / Subcommand / Argument説明、固定Choice、動的Autocomplete定義は既存WIT/Core経路を利用し、Chat統合で登録後の説明・Choice・候補返却を確認しました。`cargo +stable test --locked --package nelfie-plugin-sdk`（1件）、`cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-chat --target wasm32-unknown-unknown`、`cargo +stable check --locked --package nelfie-runtime-probe --example discord_command_probe --target wasm32-unknown-unknown`、`cargo +stable fmt --all -- --check`成功。`discord_commands_sync_per_guild_and_route_through_wasm_plugins`成功（1件、13.62秒）、`builtin_chat_keeps_private_sessions_and_uses_configured_tools`成功（1件、27.33秒）、`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`成功（1件、96.38秒）で、現行15 Built-in PluginのWASM / ZIPを受理しました。Linuxローカル検証で、実Guild接続はしていません。この記録時点ではFormatter・Custom Dynamicの範囲判断が未記録でした。mainlineに対応consumerがないこととLoader経由fixtureの証跡を後続のS8-P16完了判断へ記録しました。
- 2026-12-04 S8-P16f Autocomplete型整合: `command_api!`の公開形を生成`discord_types` moduleを受け取る1引数に揃え、Autocomplete HookからFocused Optionの型を読めるようにしました。候補Builderは`Autocomplete::choices()`からのみ作り、focused kindに一致しないText / Integer / Number Choiceを追加せず、Unsupported kindも空候補にします。25件上限でIteratorが余分な候補を評価しないことをSDK単体テストで確認。`cargo +stable test --locked --package nelfie-plugin-sdk`（2件）、SDK・Chat・Runtime Probe Command exampleのLinux WASM check、`discord_commands_sync_per_guild_and_route_through_wasm_plugins`（1件、13.67秒）、`builtin_chat_keeps_private_sessions_and_uses_configured_tools`（1件、29.43秒）、`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`（1件、98.51秒、現行15 Plugin）成功。`cargo +stable fmt --all -- --check`も成功。ManifestのRoot / Group / Subcommand / Argument説明と固定Choiceは静的登録情報としてSDK docsに明記。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P16e SDK適用拡大: `DiscordChannel::get`と`DiscordGuildChannels::in_guild`を別Clientに分け、異なるScopeを持つWIT interfaceをPluginが必要な分だけimportできるようにしました。Cronへtyped Channel / Message ClientとSDK Command Argsを適用し、手書きのVariant引数読取・Message list / send・Channel lookupを共通化。`cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-cron --package nelfie-discord-tools --target wasm32-unknown-unknown`、Probe example check、`builtin_cron_persists_jobs_runs_due_work_and_routes_its_tool`（1件、39.05秒）、`discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component`（1件、154.57秒）、`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`（1件、97.75秒、現行15 Plugin）成功。Rust/WASMローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P14 Country Time: `time-tool`へmainと同じ60国コードの代表Timezone変換を追加し、SDK `ToolInput`でJSONと添付を分離しました。`builtin_time_tool_returns_clock_and_country_time_through_approved_lm_tool_route`成功（1件、8.81秒）でUnix Clock、JPの`Asia/Tokyo`と`+09:00`、未対応ZZの拒否、Clock Scope未宣言の拒否を確認。`cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-time-tool --target wasm32-unknown-unknown`と`cargo +stable fmt --all -- --check`成功。`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`成功（1件、88.09秒）し、更新した`time-tool`を含む現行15 Built-in PluginのWASM / ZIPを受理。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P15e完了: `builtin_voice_dictionaries_are_channel_scoped_and_user_entries_override_them` が成功（1件、18.70秒）。実ManifestのVoice Channel・Command Router WASMとCore HTTP Grantを使い、Channel 10の共有辞書とUser辞書を設定した後の読み上げ本文がUser値を優先し、User辞書のない別UserがChannel 11で読み上げた本文はChannel 11の共有値になることをVOICEVOX互換HTTP fixtureで確認しました。チャンネル間の辞書漏えいとUser上書き、`download` Commandから音声合成までの経路を同じ機能グループで確認。実Guild接続はしていません。
- 2026-12-04 S8-P15d1完了: `discord_event_subscription_filters_events_and_cancels_after_drop_or_grant_revocation_in_a_component` 成功（1件、20.28秒）。イベント購読開始時にVoice State一覧から初期状態を取り込み、同じVoice Channelへの状態更新で`previous`と`current`を両方渡すこと、Channel 10から権限外Channel 11への移動で前状態は保持しCurrent Channel IDを隠すことを実WASM Probeで確認しました。Channel削除・Scope取消など既存Event購読の境界も同じ機能経路で継続確認。Linuxローカル検証で、実Guild接続はしていません。
- 2026-12-04 S8-P15d2完了: `builtin_voice_announces_participants_and_leaves_after_the_channel_empties` 成功（1件、20.02秒）。実Voice Channel・Command Router WASMで`system_read`を設定し、`join`案内と人の参加案内のVOICEVOX合成を確認。最後の人の退出後にVoice Stateを再確認し、再生終了・Voice leave、Channel `auto_read=false`、Text Channelへの自動切断通知まで確認しました。最初のProbeではVoice/ Text Channelを同じIDにしたためCoreの型検証が通知を拒否し、Voice ID 30とText ID 10へ分離したfixtureで成功しました。実Guild接続はしていません。
- 2026-12-04 S8-P15c/P15g完了: Chatはmainと同様に`auto-reply`で先頭が`!`の投稿へ返信せず、Prefixコマンド自体は単一Slash Rootを保つ設計判断として対象外にしました。`builtin_chat_keeps_private_sessions_and_uses_configured_tools`成功（1件、27.00秒）。同じ実WASM経路で、Slash Commandだけで利用したPrivate ThreadをCoreが起動世代内で追跡し、閲覧権限を再確認して`ThreadDelete`を配送、Session・Channel設定・Reaction Contextを削除すること、削除後の古いReactionが届かないこと、新Sessionで古い履歴を再利用しないことを確認しました。LinuxローカルProbe検証で、実Guild接続はしていません。
- 2026-12-04 S8-P14 Settings照合: `chat` Plugin設定へ`rate_limit_window_seconds`と`rate_seconds_per_cost`を追加し、既定値をmainの16,200秒 / 600秒に揃えました。`builtin_chat_keeps_private_sessions_and_uses_configured_tools`成功（1件、27.48秒）。Guild設定を21,600秒 / 300秒に変更し、`/chat rate status`が72単位窓を表示すること、予約Rateも同じ設定値を使うことを確認しました。LinuxローカルWASM統合で、実Guild接続はしていません。
- Package Loader網羅性確認で`status`が`core.runtime.info.get`を使う一方、WITの`contract-client` Worldに`runtime-info`と`discord-gateway-metrics`のImportがない不整合を発見しました。両Importを契約Worldへ追加し、公開Core API・Manifest・Loaderの契約を揃えました。`cargo +stable test --locked --package Nelfie --test package plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader -- --nocapture --test-threads=1` は全15 Built-in PluginのWASM / ZIPで成功しました。
- S8-P13a: 2026-12-03に監視Metricsを対象外とするユーザー判断を受け、専用PluginとTCP endpointをコードと公開契約から削除しました。Gateway Metrics API、Runtime Info、Socket permission supportは汎用Core primitiveとして残しています。

- S8-P12b: `plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader` 成功（1件、92.32秒）。SDKが全Built-in Plugin 13件のWASM・ZIPを生成し、Core Package Loaderが両形式を受理しました。`builtin_document_tools_returns_preview_then_publishes_its_bound_draft` も成功（1件、16.51秒）。実WASMのLM ToolでPDF Previewを返して中身を読み、その後のPublishでは別Userを拒否し、元UserだけがGuild内ChannelへPDFを1件送信することを確認しました。HTTP Origin Grant拒否は既存Core HTTP統合検証を再利用しています。
- S8-P12c: `cargo +stable test --locked --package nelfie-document-renderer --test http_api --target-dir target\document-renderer-verify -j 2 -- --nocapture` 成功（1件）。1つのWorker HTTP経路でTeX PNG、Typst PDF・全Page PNG・SVG、添付ファイル読取、Preview、削除、入力上限超過、Compile失敗時に成果物を公開しないことを確認しました。
- S8-P06: `cargo +stable test --locked --lib plugin::management::tests::approval_requires_each_administrator_class_independently --target-dir target\wasi-api-verify -j 2 -- --nocapture --test-threads=1` 成功（1件）。Global `/plugin` は旧Global Commandを削除して一括同期し、Bot管理者設定が有効な場合だけ起動します。DM導入では添付取得前に対象GuildへのBot参加を確認し、Guild Owner / Bot Adminの承認通知を分離します。Global同期・DM操作・実Guildでの導入・承認・削除は未確認のためS8-P06d2は未完了。
- `builtin_chat_keeps_private_sessions_and_uses_configured_tools` 成功（1件、25.77秒）。会話継続・利用者分離・Model切替・Prompt更新・Rate設定・Clear、MentionとAuto-replyのEvent応答、Guild管理者だけのAuto-reply設定拒否、Bot管理者による設定許可、Interaction添付、承認済みToolを実WASM Component間で確認。
- S8-P10: `cargo +stable test --locked --lib plugin::registry::tests::builtin_modal_builder_posts_a_stateless_trigger_and_opens_its_form --target-dir target\wasi-api-verify -j 2 -- --nocapture --test-threads=1` 成功（1件、8.31秒）。実WASMのLM ToolでフォームButtonを投稿し、Button Eventから無状態custom_idを復元してModalを開くところまで確認しました。更新した `builtin_chat_keeps_private_sessions_and_uses_configured_tools` も成功（1件、25.04秒）。Modal回答のGuild・Channel・User・field値、同じ利用者の既存履歴と選択Model、別利用者との分離、Ephemeral Deferと元Interactionへの回答を確認しました。Discord実Guildでの追加確認はしていません。
- S8-P08: `builtin_cron_persists_jobs_runs_due_work_and_routes_its_tool` 成功（1件）。実ManifestとWASM Componentで期限到来・失敗後の継続・Guild KVへの期限確定・`/cron add|test|delete`・ChatからのCron Tool作成・Plugin再起動後の重複なしを同じ統合経路で確認しました。LM Chatから呼び出し経路へ戻るCron Toolは一覧から除外され、他のJobは実行されます。ProbeDiscordによるオフライン検証で、実GuildのCron操作は未確認です。
- `cargo +stable check --locked --tests --target-dir target\wasi-api-verify -j 2` 成功。Plugin SDKで `chat`・`lm-chat`・`openai-provider` のWASMとZIPを再生成し、`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader` 成功（1件、52.49秒）。
- `builtin_voice_tool_uses_granted_voicevox_http_and_sends_48khz_pcm` 成功（1件）。`POST /audio_query` と明示的な空本文、`POST /synthesis`、Origin Grant前後の挙動、VOICEVOX互換応答からの48 kHz PCM送信を確認。空本文を省略するとWASI HTTPの送信完了が通知されず、合成要求へ進まない問題を修正。
- S8-P11c: 常駐Lifecycleとコマンド呼出し間のPlugin内Queue通知が動作せず、Join後にQueueが停止することを確認。常駐Actorの通知待ちを取り除き、Queueが空から動く時にWASIローカルTaskがPCMを排出する形へ変更。`voice.audio.send` のStream権限をコマンド呼出しではなくPlugin世代に結び付け、応答終了後も再生を継続する。`cargo +stable check --locked --package nelfie-voice-channel --target wasm32-unknown-unknown --target-dir target\\wasi-api-verify -j 2` と `cargo +stable test --locked --lib plugin::registry::tests::builtin_voice_tool_uses_granted_voicevox_http_and_streams_pcm_through_its_queue --target-dir target\\wasi-api-verify -j 2 -- --nocapture --test-threads=1` が成功。1つの実WASM経路でHTTP Grant拒否、User話者設定、辞書置換、VC Join、VOICEVOX合成、2 PCM frame送信、Queue完了、Leaveを確認した。
- SDKで更新版 `voice-channel.wasm` / `voice-channel.zip` を生成し、`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader` 成功（1件、85.08秒）。実GuildでのSlash Commandと音声再生はS8-P05に残す。
- `http://127.0.0.1:50021` のローカルVOICEVOX互換APIで話者ID `2` の合成成功を確認。応答WAVは48 kHz・ステレオ・16 bit。
- 2026-12-05 `/voice-channel say` の汎用エラーを調査。英字 `Hello` と `こんにちは Hello` を既定の `enable_katakana_english=true` で送ると互換EngineがHTTP 501を返し、`false` では両方ともAudio QueryとWAV合成に成功した。Pluginから同値を送る修正をWASM/ZIPへBuildし、候補28成果物のChecksumを再生成して全件一致を確認。Guild `1327811830780788818` の `voice-channel` をオフライン `plugin upgrade` で置換。互換Stateを保ったPackage Loader受理、Core再起動後のGateway READYと6 Plugin起動を確認。実VC確認では同じ汎用エラーが続いた。
- 続くCore診断ログでSongbirdの音声Trackが `Parse(DecodeError("no compatible track found"))` になることを確認。SongbirdのFeatureを絞ったCoreでSymphonia PCM Decoderを有効にしていなかったため、`Cargo.toml` に `symphonia` の `pcm` Featureを明示し、失敗時のTrackStateログも追加。`cargo +stable tree --locked -e features -i symphonia-codec-pcm` でFeature統合、`cargo +stable build --locked --release --package Nelfie` とFormat確認が成功。Core再起動後Gateway READY・6 Plugin起動を確認。Voice接続は再起動で切れるため、修正後の実VC再生確認をS8-P05に残す。
- 2026-12-05 Linux Releaseの`ldd`監査で、VC依存の`libopus.so.0`だけがRust外部ライブラリとして動的リンクされていることを確認。`opus2`のbundled/static Featureを明示し、OpusをCoreへ静的に含める。WASI HTTP診断ではOrigin・Method・Path・HTTP Statusのみ記録し、読み上げ本文やQuery文字列をログへ出さない。EngineのHTTP段階を特定するために追加。
- 2026-12-05 同じ汎用エラーを固定文で調査。現行Pluginと同じAudioQuery項目でローカルEngineへ送ると、`pan`を含むSynthesisだけが501になり、panを含まない要求はWAVを返す。Lite EngineはAudioQueryのpanを非対応としている。mainの`apply_pan_to_wav`と同じ左右GainをPluginの48 kHz Stereo PCM処理へ移し、非標準pan項目の送信を除去。これで既定読み上げ、保存済みPan、WAV Downloadを互換Engineで扱う。
- `cargo +stable build --locked --release --package Nelfie` とVoice Channel SDK Buildが成功。`ldd target/release/Nelfie` から`libopus.so.0`が消え、動的依存はLinux標準の`libm`・`libgcc_s`・`libc`・Loaderのみ。VOICEVOX互換Engineの現行要求（48 kHz Stereo、speed/pitch、panなし）はHTTP 200で251,948 byteのWAVを返し、pan付き要求は501を再現。生成した`voice-channel.zip`をGuild `1327811830780788818`へオフラインUpgradeし、0.3.0のLoader受理とCore再起動後のGateway Ready・6 Plugin起動を確認。実Slash Commandと可聴再生は修正後まだ未確認のためS8-P05は保留。
- `plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader` の以前の実行では、Modal Builder追加前のPlugin 9件についてWASM/ZIPをSDKで作成し、すべてCore Package Loaderへ読み込み。
- `cargo +stable fmt --all -- --check` 成功。
- Discord Guildへ `voice-channel` を登録し、話者ID `2`、HTTP Origin、VCの4 Scopeを保存して有効化。通常起動時の5秒期限では複数コマンドのDiscord同期が完了しなかったため、Plugin起動全体の上限を2分へ分離。再起動後、Guild Command一覧に `/voice-channel say`、`/chat ask`、`/bot-health` があることを確認。Slash Commandの実行とVC再生は未確認。

実Guildの確認前に、生成済みZIP、必要なScope、HTTP Origin、実行するSlash Commandを揃えます。実Guildテストは接続を伴うため、この計画ではオフライン検証を先行させます。

S8-P16完了判断（2026-12-04、Core Command移行前）: mainline由来の機能があるAPI familyは組み込みPluginとSDKを適用し、当時の15 PluginのWASM / ZIPがCore Package Loaderに受理された。FormatterとCustom Dynamicはmainに対応する組み込み機能がない拡張契約のため、`discord_format_consumer_probe` / `consumer_probe`を使うProvider・Consumer統合で確認した。両統合は`Registry::register`から`Package::load`を通り、Draft・Attachment StreamとDynamic Scope / Version / CBOR契約を検証する（`formatter_binding_routes_drafts_and_attachment_streams_between_wasm_plugins`、`guest_routes_typed_and_custom_calls_between_stores`）。2026-12-04のCommand API削除後は14 Pluginとなった。LoaderはS9-T01b、Core Command直接配送はS8-I02dで移行後に再確認した。

## Stage 9 リリース判定

- [x] **S9-T01** Core Command API移行後のLinux候補で、配布物、WITとScopeの対応、設定・Grant・KVのバックアップと復旧を再検証する。
- [x] **S9-T02** 実Guild検証用Runnerを用意し、候補ZIPのチェックサム、ProbeのWIT・Manifest・Guild Scopeを接続なしで確認する。
- [x] **S9-M01** 一時Registryの実Guild確認で `openai-provider` / `lm-chat` を使い、テキスト応答を確認する。
- [x] **S9-M02** ZIPを通常の管理CLIで永続インストールし、Botの通常起動と `/chat` を確認する。
- [ ] **S9-G** リリース候補の検証結果と運用手順が揃う。
  - [x] **S9-G01** Linux向けの候補Build・Checksum・Loader検証、管理CLI、通常起動、排他Database、Backup / Restore手順を[運用手順](../operations.md)にまとめた。
  - [ ] **S9-G02** 実Guildで残るS8-P05、S8-P06d2の操作結果を記録し、候補の運用判定を完了する。

### S9-T01 ローカル証跡

- [x] **S9-T01a** 現行14組み込みPluginのRelease WASMとZIPを再生成し、SHA-256一覧を更新する。候補は `target/wasi-api-candidate/`、SHA-256一覧は同ディレクトリの `SHA256SUMS.txt`。
- [x] **S9-T01b** SDK統合経路でサンプルと現行14組み込みPluginすべてのWASM・ZIPをCore Package Loaderへ読み込み、各PluginのIDとWASM/ZIP間のIdentity一致を確認する。`cargo +stable test --locked --test package plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader -- --nocapture --test-threads=1` 成功。
- [x] **S9-T01c** `filesystem_database_copy_restores_plugin_state` でPlugin / Grant / Config / KVレコードをファイルDBの複製から復元した。`startup_migrates_legacy_command_router_and_preserves_command_ids` で旧Router状態の削除とRole削除待ちの同時永続化、Role API失敗後のファイルDB再起動・再試行、他Plugin状態の保持を確認した。`package_upgrade_rekeys_compatible_state_and_drops_removed_grants` と実 `data/` のオフライン `plugin upgrade` で、古いCommand Extension APIを宣言するPackageを新Identityへ移し、互換Grant・Config・KV・Role・Binding・Command IDを保ってDBを開けることを確認した。
- [x] **S9-T01d** Stage 7の100操作と現行Stage 8 ScopeをWIT・Catalog・実装・Package Loaderへ照合する。現行はWIT注釈43件とWASI表104件からCatalogのCore Scope 147件を構成する。Package Loaderはサンプルと現行14 Pluginの全WASM / ZIPを受理した。
- [x] **S9-T01e** Linux上でRust stableの `cargo +stable fmt --all -- --check` と `cargo +stable test --locked -- --test-threads=1` を実行し、移行後ソース候補を確認する。

2026-12-04のCore Command API移行で以前のRelease候補とLoader証跡は無効になりました。現行14 Pluginの成果物・Loader・DB移行を再確認し、Stage 9のローカル検証を完了しました。Core全Workspaceを`wasm32-unknown-unknown`で確認すると、Native用Nelfie Core依存の`mio`が未対応で失敗するため、WASM Pluginは14 packageのlibrary targetを個別に指定してcheckします。

証跡（2026-12-04、Core Command移行後）

- `nelfie-plugin-sdk build`で現行14 PluginのRelease WASM / ZIPを再生成し、28成果物の`SHA256SUMS.txt`を更新。`sha256sum -c`で全28件一致。旧Routerを含む候補は`target/wasi-api-candidate-legacy-20261204/`へ退避しました。
- Event購読の再接続修正後に現行14 PluginのWASM / ZIPを再生成し、28件すべてのSHA-256検証が成功。`plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader`も成功（1件、85.63秒）し、サンプルと14 PluginのWASM / ZIPをCore Package Loaderが受理してIdentity一致を確認しました。
- Core本体、Plugin SDK packager、14 PluginのWASM library checkと`cargo +stable fmt --all -- --check`が成功。Loaderはサンプルと14 Pluginの全WASM / ZIPを受理した。Core Command同期・直接配送・Autocomplete・旧Router移行のLinux統合テストも成功した。
- Stage 7の既存操作表はPlatform 5、Discord 17、Interaction 7、Voice 5、WASI 63の100操作。現行WITにはCore Scope注釈43件、`Catalog::new`はそのWITとWASI表からCatalogを構成し、LoaderテストはCore Scope 147件（WASI 104件）と14 Pluginの契約整合を確認した。Slash CommandはWIT ScopeなしのCore基盤処理としてS8-I02dで照合した。
- 旧Router移行テストはCommand IDと他Plugin状態の保持、Role削除失敗後の待ち状態のFile DB永続化・再起動後の再試行を確認した。Filesystem DBのコピー復旧テストでPlugin / Grant / Config / KVレコードを復元できることを確認した。
- `cargo +stable fmt --all -- --check` 成功。2026-12-04の現行ソースで `cargo +stable test --locked -- --test-threads=1` 成功（Unit 47、Main 1、Database 2、通常Discord Live 1、Package 21、Runtime 2。計74件成功、Live接続が必要な2件はignored）。Event再接続後のChatイベント再配送も含む。各Test Binaryの実行時間合計は901.06秒。初回の並列全体実行ではUnit 44件成功後にWIT Component生成中の`wit-component` panicが1件発生したが、該当テスト単独と直列全体実行では成功した。

Windows向けのCI matrix・テスト・互換性確認は現在の完了条件に含めません。Stage 0〜7および過去のStage 9記録にあるWindowsの結果は、実施時点の履歴として残します。

証跡（2026-11-22、ローカル）

- 以前のSDK実行では組み込みPlugin 9件がWASM/ZIPを生成し、サンプルを含む10件のPackageをCore Package Loaderが受理した。
- Stage 9 Runner追加前のWindows・Linux全体テストは各58 passed / 1 ignored（Stage 7実Guildテスト）。Runner追加後、Windows全体テストは58 passed / 2 ignored、LinuxではS9-T02対象テストが1件成功した。Linux全体テストはRunner追加後に再実行していない。現在の実Guildテスト2件はどちらも明示的な `--ignored` が必要。
- `platform_api_persists_data_and_isolates_guilds` 成功。既存の1テスト内でファイルDBの停止・バックアップ・別ディレクトリへの復元を通した。
- Linux実行で `src/plugin/registry.rs` の `#[path]` が存在しない仮想module directoryを経由していた問題を確認し、`CARGO_MANIFEST_DIR` 基準の `include!` に変更した。Windows・Linux両方で最終ソースの全テストを再確認した。
- GitHub Actionsの実行状況はこのLinuxローカル検証の完了条件に含めない。

証跡（2026-11-23、ローカル）

- 以前の `cargo +stable test --locked --test package plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader -- --nocapture --test-threads=1` は成功（1件、62.68秒）。Modal BuilderとDiscord Replyの追加前に組み込みPlugin 10件のRelease WASM/ZIPを生成し、サンプルを合わせた全Packageを受理した。

証跡（2026-11-23、Modal Builder追加）

- `cargo +stable test --locked --test package plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader --target-dir target\wasi-api-verify -j 2 -- --nocapture --test-threads=1` 成功（1件、90.51秒）。現在の組み込みPlugin 12件すべてのRelease WASM/ZIPをSDKで生成し、サンプルを合わせた全PackageをCore Package Loaderが受理しました。配布候補ディレクトリは未更新です。

証跡（2026-12-04、Linux Release候補更新）

- `nelfie-plugin-sdk build`で現行15組み込みPluginのRelease WASM / ZIPを`target/wasi-api-candidate/`へ生成し、30成果物の`SHA256SUMS.txt`を更新した。`sha256sum -c SHA256SUMS.txt`で全30件の一致を確認した。
- `cargo +stable test --locked --test package plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader -- --nocapture --test-threads=1` 成功（1件、86.86秒）。SDKが現行15組み込みPluginのRelease WASM / ZIPを再生成し、Core Package Loaderが各PackageとIdentity一致を受理した。
- `cargo +stable fmt --all -- --check`成功。`cargo +stable test --locked`は69 passed / 2 ignored / 0 failedで成功した。CatalogのCore Scope数とStorage KV wildcard期待値、Provider ProbeのTool invoke Scope宣言、Stage 7 Voice Event Probeの`current.channel`参照を現行契約へ揃えた。ignoredは専用Guildと明示承認を要する実Guildテスト2件。

証跡（2026-12-04、SDK適用後のLinux全体テスト）

- SDK Command Autocomplete、Cron Message / Channel client、Discord Tools clientの変更後に`cargo +stable fmt --all -- --check`と`cargo +stable test --locked`が成功（69 passed、2 ignored、0 failed）。同じWASM fixture build directoryを並列テストが読む際の一時的な欠落を再現し、共通Component builderをMutexで直列化して解消。Package Loaderは同実行内で現行15組み込みPluginを受理した。
- S8-P09dのGuild Profile API反映後に、SDKで現行15組み込みPluginのRelease WASM / ZIPを`target/wasi-api-candidate/`へ再生成した。30成果物のSHA-256一覧を更新し、`cd target/wasi-api-candidate && sha256sum -c SHA256SUMS.txt`で30件すべて一致。`openai-provider.zip`には`files/secrets/openai_api_key`が含まれる。
- 現行Catalogは`core.*` 150件（`core.wasi.*` 104件）。Guild Profile画像Scopeを追加した後も`loads_component_and_package_with_same_identity`が件数と`core.discord.member.profile.image.read`のGuildAdmin承認を確認する。フォールバック用Probe追加後の`cargo +stable fmt --all -- --check && cargo +stable test --locked` が成功（70 passed、2 ignored、0 failed）。ignoredは専用Guildと明示承認を要する実Guildテスト2件。

### S9-T02 一括実Guild Runner

- [x] **S9-T02a** `stage9_lm_chat_live_integration` を通常実行から除外し、明示実行時だけ候補の `openai-provider` / `lm-chat` ZIPを読み込む。SHA256SUMS.txtとの照合後にCore Package Loaderへ通し、Guildに登録する。
- [x] **S9-T02b** 一時Probeでイベント購読・メッセージ読取・送信・LM Chat Sessionを組み合わせ、外部Providerのテキスト応答を確認する。失敗時は診断を出し、一時PluginとRun ID付き投稿を後片付けする。
- [x] **S9-T02c** 既存のオフラインScope確認テストを広げ、Stage 9 ProbeのComponentとGuild承認Scopeを接続なしで検証する。

証跡（2026-11-22、ローカル）

- `cargo +stable test --locked -j 2 --test discord_live stage7_live_probe_registers_and_approves_its_declared_scopes -- --nocapture --test-threads=1` 成功（1件）。Stage 7とStage 9のProbe ComponentをCoreへ登録し、Guild-admin Scopeの宣言・承認を確認した。
- WindowsとLinux（Debian）で同テストが各1件成功。同実行でStage 9用WASM Probeをビルドし、`tests/discord_live.rs` の統合Runnerも両OSでコンパイルした。実Guild、OpenAI、VOICEVOXには接続していない。
- `openai-provider.zip`、`lm-chat.zip`、`voice-channel.zip` のSHA-256が候補一覧と一致することを確認した。Stage 9実Guild RunnerではVOICEVOXを一旦対象外とし、`openai-provider.zip` と `lm-chat.zip` のみを検証する。
- Runner追加後のWindows全体テスト: `cargo +stable test --locked --target-dir target\wasi-api-windows-final -j 2` 成功（58 passed、2 ignored、0 failed）。
- Linuxコンテナのテストプロセスは終了コード0。Docker Desktopは終了後のcontainer metadata書込みでI/O errorを報告し、一時containerの自動削除に失敗した。テスト結果には影響せず、停止済みcontainerは手動削除も同じDocker metadata errorで拒否された。
- `cargo +stable fmt --all -- --check` 成功。
- 実Guild用コマンド（Linux shell）: `NELFIE_STAGE9_OPENAI_MODEL='gpt-6-luna' cargo +stable test --locked -j 2 --test discord_live stage9_lm_chat_live_integration -- --ignored --nocapture --test-threads=1`。

### S9-M01 一括実Guild確認

- [x] **S9-M01a** 同じ候補の `openai-provider` / `lm-chat` をテストGuildへ導入し、必要なScope・HTTP Originを承認して設定する。他7件はS9-T01bのCore Package Loader検証で扱う。
- [x] **S9-M01b** テキストChannelで一度会話し、`lm-chat` から `openai-provider` への実API呼び出しとDiscord応答を確認する。

実行証跡（2026-11-23）

- `gpt-6-luna` を指定し、VOICEVOXなし・LM Tool無効でRunnerを実行。ユーザーがMarkerを投稿し、Discord上の応答 `うけとりました。` とRunnerの `PASS` を確認した。
- `cargo +stable test --locked -j 2 --test discord_live stage9_lm_chat_live_integration -- --ignored --nocapture --test-threads=1` 成功（1 passed、0 failed、実行時間340.27秒）。一時Plugin登録の解除、Run ID付き投稿と一時Roleの後片付けも成功した。
- この実行では `voice-channel` をGuildへ登録・起動していない。VOICEVOX・VC経路は未検証のまま後続確認へ保留する。

### S9-M02 通常のPlugin運用

- [x] **S9-M02a** `startup_restores_enabled_command_plugins_and_syncs_saved_command_ids` でファイルDBから有効Command Pluginと専用Roleを復元し、Guild Command IDを維持してCore同期・WASM直接配送を確認した。実 `data/` に残っていた旧Command APIの `chat`・`bot-health`・`voice-channel` PackageをオフラインCLIで現行Candidateへ更新し、5 Pluginすべてが有効状態で再度CLIから開けることを確認した。`startup_migrates_legacy_command_router_and_preserves_command_ids` ではRole削除失敗後の再起動・再試行も確認した。通常CoreとDiscordを使う運用確認は当時S9-M02dに残っていたが、2026-12-05のユーザー確認を受けて完了を記録した。
- [x] **S9-M02b** `plugin install`、Guild/Bot別 `approve`、`approve-http`、`bind`、`config`、`enable` に加え、DBを開けない旧Packageを互換状態ごと新Identityへ移すオフライン `plugin upgrade` を備えたローカル管理CLIを確認する。
- [x] **S9-M02c** API Keyを同封したProvider ZIPと、`lm-chat`・`chat`・`bot-health`・`voice-channel` ZIPをテストGuildへ永続登録し、Scope・HTTP Origin・Binding・モデル・話者設定を保存する。旧RouterはCore起動時にDBから移行・削除する。
- [x] **S9-M02d** 通常のCoreを起動し、Discordの `/chat` と `/bot-health` を実際に使う。

実行証跡（2026-12-05 command reconciliation）: DBリセット後、対象Guildのローカル一覧は `enabled ping 0.2.0` のみだった。修正版Release CoreはGateway Ready後に起動し、Discord Guild Command REST一覧を読み取り専用で再取得すると `/ping` のみが残り、旧 `/voice-channel`・`/chat`・`/bot-health` Rootは消えていた。Guild一覧はDB内のCommand記録に依存せずGateway Readyから復元し、削除対象をChat Inputに限る。検証は `cargo +stable check --locked --package Nelfie`、Release build、通常Core起動、Discord REST読取で行い、テストは実行していない。

途中確認（2026-12-04）: `chat` はイベント購読中の旧Runtime `unavailable` によりDB上で無効状態だったため、開発Guildで再有効化した。修正版Coreは通常DBから5 Pluginを起動し、Guild Commandを同期した。現時点の読み取り専用Discord REST確認ではGlobal Rootは`/plugin`のみ、対象Guild Rootは`/chat`・`/bot-health`・`/voice-channel`だった。`/chat`の操作はSubcommand type 1、`model`・`image-model`・`rate`はGroup type 2で登録されている。これは登録Schemaの確認であり、実Guild上の操作確認は保留としていた。

実行証跡（2026-12-05）: ユーザーからDiscord上のコマンドが正常に機能しているとの確認を受けた。これを通常Coreの `/chat`・`/bot-health` の実操作確認として記録し、S9-M02dを完了とする。コマンドごとの応答内容やVoice再生、PluginのDM導入・承認・削除はこの報告では特定されていないため、S8-P05とS8-P06d2は未完了のまま管理する。

この段階では一時Probeを使わず、通常のPlugin package、ファイルDB、Core起動処理、Core-owned Command同期・直接配送を通す。

実行証跡（2026-11-23）

- ローカル管理CLIと通常起動処理を実装し、Core・`chat` Pluginを対象に `cargo +stable check --locked` とWASM target checkを通した。Providerと4つの利用PluginのZIPをPlugin SDKで生成した。
- `openai-provider.zip` のZIP Directoryに `files/secrets/openai_api_key` があり、設定JSONにはAPI Keyが含まれないことを確認した。秘密ファイルとファイルDBはGit対象外にした。
- 12個の現行PluginをRelease WASM / ZIPとして再生成し、全24成果物をCore Package Loaderへ一括で読み込むSDK統合確認が成功した（1件、79.47秒）。`target/wasi-api-candidate/` へ成果物を揃えてSHA-256一覧を更新した。OpenAI API Keyは `openai-provider.zip` の `files/secrets/openai_api_key` にだけ同封する。
- （Core移行前の実行記録）指定テストGuildへ6 ZIPを管理CLIから登録し、HTTP Origin・Scope Grant・Provider/LM Chat/Command Router Binding・`gpt-6-luna`・VOICEVOX話者ID `2` を保存して全件有効化した。現在は旧Router Bindingがなく、旧Router保存状態は起動時に移行削除する。
- `voice-channel` を含む通常起動後、Discord RESTでGuild Command一覧を読み、`/chat ask` と `/voice-channel say` の登録を確認した。Discord上のコマンド実行・音声再生は未確認のため、S8-P05とS9-M02dを未完了とする。
- 新DBでの通常起動時に `/plugin` Command構築が `Command.version = 0` でpanicする原因を確認し、Twilightが必要とする非ゼロのVersion IDへ修正した。更新Coreは空の専用DB `target/wasi-api-verify/live-data-dm-install/` で起動中。Global Command同期を通過しGateway接続まで進んだが、DM導入・Scope承認・アンインストールは未確認のためS8-P06d2は未完了。旧DB `data/` は削除要求が自動ポリシーに拒否されたため残置し、新Coreからは参照していない。

- 2026-12-05 S8-P19 VOICEVOX streaming: Core HTTP transport source audit confirmed a streamed Body with 16 MiB request/response limits, 64 KiB headers, 5 s connect / 10 s first-and-between-byte / 30 s transfer deadlines, per-Origin Grant checks and transfer cancellation; Core and WIT were unchanged. The SDK now exposes `send_stream` (`status`, `headers`, bounded `ResponseBody::next_chunk`) and keeps `send` as a bounded collector over it. Voice Channel's `say`, LM `speak`, system and autoread paths incrementally parse WAV chunks into 20 ms frames; up to 4 queued voices each buffer at most 2 PCM frames, propagating playback backpressure into HTTP reads. A Voice writer failure signals the corresponding producer and drops its HTTP Body Stream immediately. Streaming playback requires the `fmt ` chunk before `data`, as VOICEVOX emits; the old full-file parser also accepted the reverse order. The existing integration test was updated to split RIFF / WAV fields over chunked HTTP frames and withhold the remainder until the first PCM frame reaches the Voice backend; it passed and also verified HTTP Grant refusal/approval and Pan. `cargo +stable check --locked --package nelfie-plugin-sdk --package nelfie-voice-channel --target wasm32-unknown-unknown -j 2`, SDK tests (2), Core check, formatting check, the Voice integration test (1), and `plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader` (1; all 14 Built-in Plugin WASM / ZIPs) succeeded. `voice-channel` was released as Manifest v0.3.4 to `target/fresh-install`; all 28 WASM / ZIP checksums and 14 ZIP integrity checks passed. The buffered WAV collector remains only for `/voice-channel download`. Live Discord / VOICEVOX audio, timeout/cancellation fault injection, malformed WAV, 4 MiB boundary, and fallback failure cases were not newly exercised end-to-end.

- 2026-12-05 S8-P20 implementation evidence: Replaced ambiguous Voice operations and data types with `send_i16`, `send_f32`, `receive_i16`, and `receive_f32` throughout WIT, Core, SDK, probes, permissions, and the Voice Plugin. The SDK exposes all four methods on one typed `DiscordVoice` API without compatibility aliases. Recommended formats are f32 for sending directly to Songbird and i16 for receiving directly from Songbird; the alternate forms convert at the Core boundary. Voice Channel continues to parse PCM16 WAV incrementally into f32 and keeps f32 through its bounded Queue and mixer. Manifest v0.3.6 requests `core.discord.voice.audio.send-f32`. `cargo +stable fmt --all -- --check`, native Core / SDK checks, Voice Plugin WASM check, and Discord Voice / HTTP Voice / Stage 7 Voice Probe WASM checks passed. The Voice Plugin WASM / ZIP were regenerated at `target/fresh-install`; all 28 candidate checksums match and `unzip -t voice-channel.zip` passed. Package Loader acceptance and actual Voice playback have not been checked; S8-P20 remains incomplete.

`voice-channel` の実VC接続と音声再生は、S8-P05で他の実Guild操作とまとめて確認する。

実行前に `.env` または環境変数へ設定する項目:

- 既存の `DISCORD_TOKEN`、`NELFIE_STAGE7_GUILD_ID`、`NELFIE_STAGE7_TEXT_CHANNEL_ID`。
- `OPENAI_API_KEY`。
- 今回のOpenAI試験モデルはユーザー指定の `gpt-6-luna` とする。
- Runnerが `READY` を出したら指定MarkerをテキストChannelへ投稿する。VOICEVOX Engine、VC接続、音声確認は不要。
- 配布候補は `target/wasi-api-candidate/` を使う。別ディレクトリなら `NELFIE_STAGE9_ARTIFACT_DIR` で指定する。
- BotにはGuildのRole管理、対象Text Channelの閲覧・履歴読取・投稿・メッセージ管理が必要。

Stage 7ではCoreの実Guild経路を一括確認済み。Stage 9の実Guild・外部API確認は上記のテキスト会話を一回の実行にまとめる。現在のStage 7確認Runはユーザー画面でも `PASS` を確認し、後片付けまで完了している。
