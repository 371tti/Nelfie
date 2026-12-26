# Linux向けBuild・運用手順

現行のWASIパッケージをBuildし、Guildへ導入し、Coreを起動し、永続状態をバックアップ・復元するための手順です。Windowsの確認は現在の完了条件に含めません。コマンドはリポジトリのルートで実行します。

## 起動前の準備

- `rust-toolchain.toml` が指定するRust toolchainを使います。必要な `wasm32-unknown-unknown` targetも設定されています。
- `DISCORD_TOKEN` は保護された環境変数またはSecret Managerから渡します。実行ファイルは作業ディレクトリの `.env` も読み込みます。`.env`をGitへ追加したり、TokenをShell履歴へ入力したりしないでください。
- `NELFIE_DATA_DIR` には絶対パスの永続保存先を指定します。省略時は作業ディレクトリの `data/` を使います。保存先にはPlugin Package、設定、Grant、KVが入り、PackageにはOpenAI API KeyなどのSecretが含まれることがあります。
- 必要に応じて `NELFIE_BOT_ADMIN_IDS` にBot管理者のDiscord User IDを設定します。Message Content IntentをDiscord Developer Portalで有効にしてください。Coreは既定でこのIntentを要求します。無効にする場合は `NELFIE_MESSAGE_CONTENT_INTENT=false` を指定しますが、Voice Channelの自動読上げは通常メッセージ本文を読めなくなります。`GUILD_MEMBERS` Intentは既定で無効です。CoreのMember cacheを使う場合のみDiscord Developer PortalのServer Members Intentを有効にして `NELFIE_GUILD_MEMBERS_INTENT=true` を設定してください。未設定時のMember依存APIはRESTへfallbackします。
- Botを対象Guildに参加させ、使う機能に必要なDiscord権限をBot Roleへ付けます。VOICEVOXを使う場合は、Coreを実行するHostから承認済みHTTP Originへ接続できるようにします。
- Linux Release CoreはVC用Opusを同梱静的リンクします。実行Hostには`libopus.so`を要求しません。Linuxの標準C runtimeはOS側の依存として残ります。

## 候補PackageのBuildと検証

各PluginのManifestからWASM / ZIPを作り、候補Directoryへ保存してChecksumを検証します。

~~~sh
set -eu
artifact_dir=target/wasi-api-candidate
mkdir -p "$artifact_dir"

for plugin_dir in plugins/*; do
  [ -f "$plugin_dir/manifest.yaml" ] || continue
  cargo run --locked --package nelfie-plugin-sdk -- build "$plugin_dir" --output "$artifact_dir"
done

(cd "$artifact_dir" && sha256sum *.wasm *.zip > SHA256SUMS.txt && sha256sum -c SHA256SUMS.txt)
~~~

SDKはRelease WASMとZIPを生成し、各Pluginの `files/` 以下もZIPへ含めます。Release WASMにはopt-level 3、fat LTO、単一codegen unit、SIMD128を適用します。CoreのWasmtimeはCranelift SpeedでComponentを実行前にJIT compileします。起動環境は64-bitを必須とし、linear memoryのguard pageに仮想アドレス空間を使います。`plugins/openai-provider/files/secrets/openai_api_key` があれば、`openai-provider.zip` に同じパスで同封されます。Keyファイルと生成済みZIPはアクセスを制限してください。現在のWorkspaceには14個の組み込みPluginがあります。Command同期はCoreの機能で、Router Pluginの成果物はありません。

現行ソースのRelease確認では次を実行します。

~~~sh
cargo fmt --all -- --check
cargo test --locked -- --test-threads=1
cargo test --locked --test package plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader -- --nocapture --test-threads=1
cargo build --locked --release
~~~

Package Loader統合テストはSDK Fixtureと全組み込みPluginを一時Directoryへ生成し、各WASM / ZIPをCore Loaderで読み込んでIdentityを確認します。前のChecksum確認は別に作成した候補Directoryを検証します。実Discord・OpenAI・Voiceの操作確認は[実装計画のStage 8 / 9](implementation/implementation-plan.md)に記録します。ローカルテストだけでは実環境確認の代わりになりません。

## Pluginの導入・更新

ローカル `plugin` CLIと通常Coreは、同じDatabase Directoryの排他Lockを使います。ローカルCLIを使う前にCoreを正常停止し、同じGuildへ複数Coreを接続しないでください。CLIによる変更はDatabaseへすぐ保存され、次のCore起動時に反映されます。オンラインの `/plugin` 操作は稼働中Coreを通じて行います。

Coreを停止し、`DISCORD_TOKEN`を利用できる状態にしてから、GuildへZIPを導入します。

~~~sh
export NELFIE_DATA_DIR=/srv/nelfie/data
: "${GUILD_ID:?Set GUILD_ID to the target Discord Guild ID}"
guild_id=$GUILD_ID
cargo run --locked --release -- plugin install "$guild_id" target/wasi-api-candidate/openai-provider.zip target/wasi-api-candidate/lm-chat.zip target/wasi-api-candidate/chat.zip target/wasi-api-candidate/bot-health.zip
cargo run --locked --release -- plugin list "$guild_id"
~~~

導入でPackageを登録し、専用Discord Roleを作ります。必要なScopeとHTTP Originを承認し、Plugin設定とBindingを保存してから、使うPluginを有効化します。たとえば次のように設定します。

~~~sh
cargo run --locked --release -- plugin approve-http "$guild_id" openai-provider
cargo run --locked --release -- plugin config "$guild_id" openai-provider target/openai-provider.json
cargo run --locked --release -- plugin bind "$guild_id" openai-provider lm-provider lm-chat lm-chat
cargo run --locked --release -- plugin enable "$guild_id" openai-provider lm-chat chat bot-health
~~~

`openai-provider.json` にはSecret以外の設定を置き、API Keyは `files/secrets/openai_api_key` に置きます。Plugin Manifestを確認して必要なScopeだけを `plugin approve` と `plugin approve-bot` で承認します。HTTP OriginはPlugin Manifestが提示し、Bot管理者はDMの「承認」「拒否」または`plugin approve-http`で判断します。`voice-channel` は設定省略時に `http://127.0.0.1:50021` とStyle ID `2` を使います。必要なGuild Voice Scopeも承認してください。読み上げ時は `audio_query` に `enable_katakana_english=false` を指定します。これにより英字を含む文でも、英語変換未対応の互換EngineがHTTP 501を返さず、Engine/Core側の既定処理へ渡せます。英字の発音結果はEngineが提供するCOREと辞書に依存します。Botに`ADMINISTRATOR`がない場合、Voice Channelの権限上書きでBot RoleとそのGuildのPlugin専用Roleの両方に`VIEW_CHANNEL`、`CONNECT`、`SPEAK`を許可します。Bot管理者かつGuild AdministratorはGuild内の`/plugin settings voice-channel`からPlugin Role権限や、Manifestに宣言された接続先のGrantを管理できます。Voice State参照にも`VIEW_CHANNEL`が必要です。`/voice-channel styles`でEngineが提供する話者名とStyle IDを確認し、`/voice-channel speaker`で候補選択またはStyle ID指定ができます。`/voice-channel join`はVC接続だけを行い、無効になった保存済みUser Styleは読み上げ時にGuild既定Styleへフォールバックします。

Voice PCM APIは`send_i16` / `send_f32`と`receive_i16` / `receive_f32`を提供します。Songbirdの再生入力はf32、デコード出力はi16なので、推奨形式は送信f32・受信i16です。`voice-channel`は`core.discord.voice.audio.send-f32`を要求します。Packageを更新したらGuild管理者がこのScopeを承認してください。

導入済みPluginを新しいWASM Identityへ更新するときは、Coreを止めてDatabaseをバックアップしてから `plugin upgrade <guild-id> <zip>...` を使います。互換性のある状態だけが引き継がれます。削除されたScopeや権限区分が変わったGrantは引き継がれないため、必要なGrantを再承認してから有効化します。複数ZIPを渡した場合も各Packageを順に処理し、後続のPackageが失敗すると先に成功したPackageは保存済みです。`plugin list`で状態を確認して続きから実行してください。

Discord上ではBot管理者が導入先Guild内で`/plugin install`を実行してZIPを添付できます。Guild ScopeのDM依頼はGuild所有者、Bot ScopeとHTTP通信のDM依頼はBot管理者がEmbedの「承認」「拒否」Buttonで処理できます。HTTP接続先はPlugin Manifestが提示し、承認者は入力しません。`/plugin approve-http`も宣言済みOriginを承認します。Bot管理者はGuild内の`/plugin uninstall`、`/plugin approve`、`/plugin approve-http`でも操作できます。この場合Guild IDは省略すると現在のGuildになり、Bot DMでは明示が必要です。Plugin ID・Guild ID・承認ScopeはAutocompleteから選べます。Bot管理者かつGuild AdministratorはGuild内の`/plugin settings`でManifestに宣言されたOriginのGrant、承認Scope、Plugin Role権限を管理できます。ローカルCLIや別Coreを同じDatabase Directoryへ同時接続しないでください。

VOICEVOXの左右PanはEngine固有AudioQuery項目にせず、Engine出力の48 kHz Stereo PCMをPlugin内で処理します。これにより標準外のpan項目を拒否する互換Engineでも、既定読み上げとUser別Pan設定の両方を利用できます。

## Coreの起動と停止

管理CLIと同じ永続Directoryを指定し、保護された環境から `DISCORD_TOKEN` を渡して起動します。

~~~sh
export NELFIE_DATA_DIR=/srv/nelfie/data
cargo run --locked --release
~~~

CoreはDiscordへ接続し、有効Pluginを復元してからGlobal `/plugin` と有効PluginのGuild Commandを同期します。起動後は `Nelfie Core started` をログに出します。Guild Command Rootは有効PluginのManifestから決まります。終了時はCtrl+Cを押し、Pluginを停止してGatewayを閉じるまで待ちます。

Core停止中は `plugin list <guild-id>` で保存状態を確認できます。稼働中はDiscordで `/plugin list`、`/plugin detail`、`/plugin status` を使います。DiscordにCommand Schemaが表示されることは登録確認であり、Commandが実際に応答することも確認してください。

## DatabaseのBackupとRestore

CoreとローカルCLIを停止してからBackupします。Filesystem Databaseは排他LockとRecovery Journalを使います。Directory全体を保管し、`.journal`などのファイルを削除・編集しないでください。PackageにSecretが含まれる場合があるため、Backupへのアクセスを制限します。

~~~sh
set -eu
data_dir=${NELFIE_DATA_DIR:-data}
backup_dir=/var/backups/nelfie
mkdir -p -m 700 "$backup_dir"
chmod 700 "$backup_dir"
backup_file="$backup_dir/data-$(date -u +%Y%m%dT%H%M%SZ).tar.gz"
tar -C "$data_dir" -czf "$backup_file" .
chmod 600 "$backup_file"
(cd "$backup_dir" && sha256sum "$(basename "$backup_file")" > "$(basename "$backup_file").sha256")
~~~

Restore時もCoreとローカルCLIを停止します。まずArchiveのChecksumを確認し、現在のDirectoryは削除せず別名で残してから、新しいDirectoryへ全ファイルを展開します。

~~~sh
set -eu
data_dir=${NELFIE_DATA_DIR:-data}
: "${BACKUP_FILE:?Set BACKUP_FILE to the archive to restore}"
backup_file=$BACKUP_FILE
backup_name=$(basename "$backup_file")
(cd "$(dirname "$backup_file")" && sha256sum -c "$backup_name.sha256")
stamp=$(date -u +%Y%m%dT%H%M%SZ)
mv "$data_dir" "$data_dir.before-restore-$stamp"
mkdir -m 700 "$data_dir"
tar -C "$data_dir" -xzf "$backup_file"
~~~

Databaseは起動時にCommit済みJournalを再適用します。`filesystem_database_copy_restores_plugin_state` はPlugin、Grant、Config、KVの復元を確認します。復旧Copyは本番Botで使う前に、分離した検証環境で確認してください。

Databaseを開けない場合は、同じ `NELFIE_DATA_DIR` を使う他のCoreまたはCLIを停止します。LockやJournalを削除してエラーを回避しないでください。

## 関連資料

- [Core APIとCommandの責務](core-api.md)
- [Runtime、Scope、Discord管理](runtime.md)
- [Manifest、Package、ローカルCLI](manifest.md)
- [Databaseの保存方式](database.md)
- [実装計画と現在のRelease証跡](implementation/implementation-plan.md)
