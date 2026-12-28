# サーバーの起動と管理

| 実行ファイル | 設定ファイル | 既定の待受 | 役割 |
|---|---|---|---|
| `nelfie-bot` | [config/bot.toml](../config/bot.example.toml) | `127.0.0.1:8080` | Discord 接続、Web UI、Guild ごとのプラグイン実行 |
| `nelfie-registry` | [config/registry.toml](../config/registry.example.toml) | `127.0.0.1:8081` | パッケージ公開・配布、評価、審査、通報 |
| `nelfie-official` | [config/official.toml](../config/official.example.toml) | `127.0.0.1:8082` | 公式運営用の音声合成・描画 API の認証と中継 |

それぞれ独立して起動・停止できます。自分の Bot で既存のレジストリを使う場合は **`nelfie-bot` だけ**を配置し、`registry` に接続先を指定してください。レジストリを設定せずにローカル ZIP を試す方法は [ローカルで試す](local.md) にあります。

## Core を起動する

[GitHub Actions の Core Bot Server](https://github.com/371tti/Nelfie/actions/workflows/core.yml) から成功した実行の `nelfie-bot-linux-x86_64` をダウンロードします。ZIP を展開し、含まれる tar.gz のあるディレクトリで実行します。Linux x86-64 向けです。

```sh
mkdir nelfie
tar -xzf nelfie-bot-linux-x86_64.tar.gz -C nelfie
cd nelfie
./nelfie-bot --init
./nelfie-bot --allow-local
```

ターミナルに出た専用ログイン URL を開きます。この URL は他の人に共有しないでください。初期状態はローカル Guild 101 で、Discord に接続しません。Discord を使う場合は [接続手順](#discord-接続と認証) を確認し、実際の Guild ID を設定してください。

配布物には実行ファイルと `web/` が含まれます。別の場所から起動する場合は `web_dir` か `--web-dir` に公開ファイルのディレクトリを指定してください。設定、トークン、保存データをこのディレクトリに置かないでください。

## ソースからビルドする

Rust stable を使い、リポジトリのルートで必要なコマンドを選びます。

```sh
cargo build --locked --release -p nelfie --bin nelfie-bot
cargo build --locked --release -p nelfie --bin nelfie-registry
cargo build --locked --release -p nelfie --bin nelfie-official
cargo build --locked --release -p nelfie --bin nelfie
export PATH="$PWD/target/release:$PATH"
```

`nelfie` は [プラグイン開発・公開用 CLI](sdk.md) です。以降の例は実行するコマンドに PATH が通っている前提です。Rust の Wasm ターゲットが必要なのはプラグインのビルド時です。

### 以前の CLI から移行する場合

以前の `nelfie serve` は `nelfie-bot`、`nelfie registry` は `nelfie-registry`、`nelfie official` は `nelfie-official` に変わりました。起動スクリプトとサービス定義を更新してください。

## 設定ファイル

通常起動時にファイルがなければ英語コメント付きの TOML を生成し、その設定を読みます。`--init` はファイルの生成と読み込みを行い、サーバーを起動せずに終了します。既存ファイルは書き換えません。

```sh
nelfie-bot --init
nelfie-registry --init
nelfie-official --init
nelfie-bot --config config/test-bot.toml --init
```

- `--config` で別のファイルを指定できます。相対パスの基準はプロセスを起動した作業ディレクトリです。
- 起動時のオプションを優先します。例として `--guild 101,202` は `guilds` を置き換えます。`--allow-local` と `--voice` は指定すると有効になります。ファイルを編集した場合は対象のサーバーを再起動します。
- `discord` は `"off"`、`"test"`、`"live"` から選びます。`--discord-test` は `"test"`、`--discord` は `"live"` と同じです。公式ホストでは `registry`、`official_api`、`approvals` を指定し、`allow_local = false` にします。
- 環境変数は各プロセスに必要なものだけを渡してください。トークンは設定ファイルに書きません。バイナリは `.env` を自動で読み込みません。不明なキーや型の誤りがある場合は読み込み時に停止します。

待受は `--addr` で変更できます。各サービスは HTTP で待ち受けます。外部公開時は HTTPS を終端するリバースプロキシを前段に置き、各サービスのポートを直接公開しないでください。認証 URL とトークンをアクセスログに残さないようにします。

## 公式ドメイン

| 公開先 | 転送先 | 用途 |
|---|---|---|
| `https://nelfie.371tti.net` | `127.0.0.1:8080` | Web UI、Discord OAuth、Guild 管理 |
| `https://nelfie-plugin.371tti.net` | `127.0.0.1:8081` | パッケージレジストリの API |

プラグインを探す画面は `https://nelfie.371tti.net/registry` です。レジストリのトップページもここへ案内します。API の一覧は `https://nelfie-plugin.371tti.net/v1/packages` です。Bot Server の設定と CLI の `--registry` にはパスを付けずに指定します。

```toml
# config/bot.toml
registry = "https://nelfie-plugin.371tti.net"
```

### 運営用の配置例


以下は 2 つのホスト名を同じマシンで受ける場合の例です。ドメインの取得、DNS の設定、HTTPS の確認を済ませてから、実際の認証情報を使ってください。

1. [Caddyfile](../deploy/official/Caddyfile) で 2 つのホスト名をそれぞれのループバックポートに転送します。公式 API ゲートウェイと処理サーバーは公開対象に含めません。
2. Discord アプリの OAuth2 リダイレクト先に `https://nelfie.371tti.net/auth/callback` を登録します。[Bot の systemd ユニット](../deploy/official/nelfie-bot.service) はこの URL と公式レジストリの接続先を指定しています。Discord の `/web` も同じ Web UI を開きます。
3. `/opt/nelfie/` に `nelfie-bot`、`web/` と別途ビルドした `nelfie-registry` を置きます。[レジストリの systemd ユニット](../deploy/official/nelfie-registry.service) と Bot のユニットはそれぞれ独立して起動します。
4. `/etc/nelfie/bot.env` に `DISCORD_CLIENT_ID`、`DISCORD_CLIENT_SECRET` と Discord 接続用の `DISCORD_BOT_TOKEN` を設定します。`/etc/nelfie/registry.env` には必要に応じて CLI 公開者用の `NELFIE_REGISTRY_PUBLISHERS` を設定します。Web 公開と審査を有効にするには、両方のファイルに同じ `NELFIE_REGISTRY_BOT_TOKEN` を設定します。ファイルは管理者だけが読めるようにします。
5. 初回起動で `/var/lib/nelfie-bot/config/bot.toml` と `/var/lib/nelfie-registry/config/registry.toml` が生成されます。Bot の `guilds` と `admin_ids` を編集し、[Discord の同期範囲](#discord-接続と認証)を確認してから `discord = "live"` に変更し、Bot を再起動します。公式 API を利用する場合は[追加の設定](#審査と-bot-server-の接続)も行います。

## パッケージレジストリ

ローカルで試すには、`rustup target add wasm32-unknown-unknown` でビルドの準備を済ませ、公開用のトークンを生成してレジストリを起動します。同じシェルで次を実行します。

```sh
nelfie build plugins/hello
token=$(openssl rand -hex 32)
export NELFIE_REGISTRY_BOT_TOKEN=$(openssl rand -hex 32)
NELFIE_REGISTRY_PUBLISHERS=$(printf '{"example":"%s"}' "$token") nelfie-registry &
registry_pid=$!
```

起動後に公開し、同じレジストリを使う Bot Server を起動します。

```sh
NELFIE_PUBLISH_TOKEN="$token" nelfie publish plugins/hello/dist/hello-0.1.0.zip --registry http://127.0.0.1:8081 --github https://github.com/371tti/Nelfie
unset token
nelfie-bot --guild 101,202 --registry http://127.0.0.1:8081 --data data/registry-demo
```

新規公開したプラグインは「未審査も表示」を選んで探します。「パッケージレジストリ」からプラグインを選んで導入し、「Guild 管理」で有効化します。終了時は Bot Server を Ctrl+C で止め、同じシェルで `kill "$registry_pid"` を実行します。

「Guild 管理」(`/guilds/<ID>`) と「パッケージレジストリ」(`/registry?guild=<ID>`) は選択中の Guild を引き継ぎます。Guild 名を押すと、名前や ID で別の Guild を検索して切り替えられます。Discord に接続していないローカル環境では「ローカル Guild」と ID を表示します。

「すべての API」から、提供する API 名や、利用側のプラグインが必要とする条件で絞り込めます。パッケージの詳細で「条件を満たすプラグインを探す」を選ぶと、同じ Guild のまま、その必須 API の検索結果に移ります。互換実装も含め、すべての操作と戻り値の型、指定された提供元 ID とバージョン条件を照合します。Bot の制限で利用できないものや、既存の依存関係が循環するものは除外します。提供元を導入して有効にしたら、利用側のプラグインで選択してください。

導入済みのプラグインで「管理」を選ぶと、`/guilds/<ID>/plugins/<プラグイン ID>` で設定の編集、有効化、コマンドのテストができます。プラグイン管理中に Guild を切り替えると、移動先の導入済み一覧に戻ります。[クイズの動作確認手順](local.md#クイズで設定と対話を試す)も参照してください。

- `NELFIE_REGISTRY_PUBLISHERS` は公開者 ID からトークンへの JSON オブジェクトです。CLI の公開者は運営者が登録します。Web 公開は別の認証経路を使います。
- トークンは 32 文字以上の可視 ASCII を使います。公開者 ID とトークンはそれぞれ一意にしてください。継続運用ではトークンを安全に保管し、公開者 ID を別の人に再割り当てしないでください。
- プラグイン ID は最初の公開者に固定されます。別の公開者による同じ ID の利用と、同じバージョンの再公開は HTTP 409 で拒否します。更新時は `Cargo.toml` のバージョンを変更してビルドし、公開します。Guild の管理者が更新を確定するまで既存のバージョンが動きます。
- [プラグイン間 API](plugin-api.md) を定義するパッケージを、利用側や互換実装よりも先に公開してください。同じ操作 ID の入出力を変更したり、未公開の操作を参照したりすると HTTP 409 になります。
- 保存先の既定値は `data/registry/packages` です。各 `.release` ディレクトリに ZIP と公開情報を保存し、審査・評価・通報は `community.json` に保存します。旧形式の ZIP は新しい保存先へソース URL と説明を付けて再公開してください。

### 公開者とレジストリ連携

運営する Registry と信頼する Bot Server に同じ `NELFIE_REGISTRY_BOT_TOKEN` を渡します。32 文字以上のランダムな可視 ASCII を使い、各 CLI 公開用トークンと分けます。この値は Bot がユーザーの本人確認と管理者の権限確認を済ませたことを Registry に伝えるための資格情報です。**これを知るサーバーは任意のユーザーとして公開や審査ができます。** 一般のセルフホスト先・Wasm・ブラウザーには渡さないでください。トークン未設定の Bot からは公開一覧の参照とパッケージの導入ができます。

- **Web 公開** は「プラグインを公開」で ZIP を選びます。GitHub リポジトリ URL と 1〜500 文字の説明が必要です。Discord ログイン時の ID を公開者に結び付け、公開時のユーザー名とアバターを表示します。ローカルログインはテスト用の共有アカウントです。
- **CLI 公開** では `--github https://github.com/owner/repo` を指定します。`--description` の省略時には ZIP 内の説明を使用します。CLI は登録した公開者名と頭文字を表示します。Discord とローカルの予約 ID は使えません。
- GitHub URL は書式を検査します。公開者によるリポジトリ所有やソースと ZIP の一致は自動判定しません。審査時にリンク、配布物、要求権限と API を確認してください。
- 初期表示は審査済みのバージョンのみです。「未審査も表示」を選ぶと審査待ちのバージョンも確認できます。「すべて」ではカード右上でバージョンを選べます。表示の切り替えで Bot の実行制限は変わりません。
- **導入済み** は選択した Guild の現行バージョンを表示します。無効なものや更新可のもの、ZIP から導入したものも含みます。
- **更新可** は同じ配布元・公開者の審査済み安定バージョンから、Bot の制限と既存の API 連携を満たす最新の候補を表示します。「更新を確認」で連携先の更新と権限の差分を確認できます。
- **未導入** は選択した Guild に同じ ID がないプラグインを、表示対象の最新バージョンだけに絞ります。
- **Good / Bad** はユーザーごとにプラグイン ID につき 1 票です。同じ評価を押すと取り消し、反対側を押すと変更できます。自分が公開したものは評価できません。公開者の累計には同じプラグインの票を 1 回だけ加算します。
- **通報** は対象バージョンを選び、1〜1,000 文字で理由を入力します。送信後は同じアカウントから全プラグインを通じて 1 時間に 1 回までです。再ログインや対応完了で制限は解除されません。

### 管理者モード

ローカル管理者、接続中の Discord アプリの所有者（チーム所有ならチームの所有者）、および `config/bot.toml` の `admin_ids` か環境変数 `NELFIE_ADMIN_IDS` に列挙した Discord ユーザー ID が対象です。追加ユーザーの指定は Bot Server 起動時に読みます。両方のリストを合わせて使います。Discord の表示名や Guild ID は使えません。

```toml
admin_ids = [111111111111111111, 222222222222222222]
```

環境変数ではカンマで区切ります。

```sh
NELFIE_ADMIN_IDS="111111111111111111,222222222222222222" nelfie-bot --guild 101,202 --registry http://127.0.0.1:8081
```

通常モードで表示・変更できるのは、Bot の管理対象のうち、ログインユーザーが所有者か Discord の「管理者」権限を持つ Guild です。「サーバー管理」権限だけでは設定を閲覧・変更できません。対象の Guild がないユーザーもレジストリを利用できます。「管理者モード」をオンにしたセッションでは、Bot の管理対象になっている全 Guild の設定・権限・導入状態を変更できます。登録済み Secret の平文は表示しません。モードはセッション単位で、ログイン時はオフです。

連携トークンがあると「審査・通報」に審査待ち・未対応の通報・審査済み・却下の一覧が表示されます。名前・公開者・バージョンで検索できます。通報一覧は理由や通報者 ID でも検索できます。バージョン単位で承認・却下・再審査を選択できます。却下した配布物は新規ダウンロードできません。通報は対象のバージョン、理由、時刻、通報者 ID を確認し、必要な審査を行ったあと「対応済みにする」で閉じます。対応済みの記録は保存され、審査状態は独立しています。

## Bot Server

`guilds = [101, 202]` または `--guild 101,202` で管理する Guild を指定します。ZIP の直接導入はセルフホストで `allow_local = true` または `--allow-local` を指定すると有効です。

### Discord 接続と認証

| 環境変数 | 用途 |
|---|---|
| `DISCORD_BOT_TOKEN` | `--discord` または `--discord-test` を指定したときの Gateway とコマンド登録 |
| `DISCORD_CLIENT_ID` | 管理画面の OAuth2 クライアント ID |
| `DISCORD_CLIENT_SECRET` | OAuth2 コードの交換 |
| `DISCORD_REDIRECT_URI` | 登録したコールバック URL。パスは `/auth/callback` に固定 |

管理画面で Discord ログインを使う場合は、OAuth2 の 3 変数をすべて設定します。例は `https://nelfie.371tti.net/auth/callback` です。ローカル開発ではループバック上の HTTP も使えます。ログインには `identify` と `guilds` を要求し、通常モードでの閲覧時はセッションごとに Discord の権限情報を最大 15 秒間共有します。Guild の設定変更やプラグインの実行など POST 時には最新の権限を取得します。Discord の制限中は指定された時間だけ問い合わせを止め、古い権限での操作を拒否します。セッションは最大 1 時間です。

Discord に接続する場合は対象 Guild にアプリを導入し、`guilds` にその ID を設定します。以下のコマンド例で `--guild "$GUILD_ID"` を使う場合は、シェル変数 `GUILD_ID` に実際の ID を設定します。

`guilds` はサーバーの選択、`admin_ids` は管理者モードを使えるユーザーの追加に使います。

- `guilds = "all"` は `discord = "live"` 専用です。接続した Bot の参加先を Discord Gateway から取得し、参加・退出と名前・アイコンの変更に追従します。再読み込みすると最新の一覧になります。退出後は管理と同期を停止し、保存済みデータは再参加に備えて残します。
- `guilds = [101, 202]` は列挙したサーバーだけを対象にします。`--guild` 指定時はその一覧が優先されます。テストとオフライン起動には個別指定を使います。

**どちらの接続方式でも専用の Discord アプリを使ってください。** このアプリのグローバル登録と、管理対象 Guild の登録をそれぞれ一括置換します。以前のバージョンや別のプロセスが作ったコマンドも対象です。管理対象外の Guild の個別登録と、別アプリの登録には触れません。同じアプリを複数のプロセスから更新しないでください。

| 登録先 | 同期する内容 |
|---|---|
| グローバル | Guild 内で使える `/web` と `/plugins [page]` のみ。どちらも本人だけに応答 |
| 管理対象 Guild | 有効なプラグインのコマンドのみ。無効化・削除したコマンドは消し、残りが 0 件なら一覧を空にする |

`/web` はその Guild の管理画面へのリンクを返します。OAuth2 使用時は `DISCORD_REDIRECT_URI` と同じオリジンを使います。ローカル認証時のリンクは Bot と同じマシン用です。ログイン用の鍵を含まないので、初回は起動時のログイン URL を使ってください。`/plugins` は有効・無効を含めた導入済みプラグインを 20 件ずつ表示します。両コマンド名は予約済みです。プラグイン側と競合する場合は導入時に登録名を変更します。

起動時、Guild のコマンド一覧が変わったとき、成功後 5 分ごとに [Discord の登録内容](https://docs.discord.com/developers/interactions/application-commands)を取得します。差分があるときだけ置換し、結果を照合します。応答を受け取れなかった場合も再取得から始めます。失敗時は 1 秒から最大 30 秒まで間隔を倍にして対象ごとに再試行します。

`--discord-test` ではプラグインのスラッシュコマンドも本人だけに応答し、Ctrl+C で終了するときにグローバルと指定 Guild の登録を空にします。

```sh
nelfie-bot --guild "$GUILD_ID" --registry https://nelfie-plugin.371tti.net --discord-test
```

`--discord` では終了時も登録を残します。両方とも省略すると Web UI のみで動作し、Discord の登録を変更しません。

```sh
nelfie-bot --guild "$GUILD_ID" --registry https://nelfie-plugin.371tti.net --discord
```

Web UI はビルドしたリポジトリの `web/` を配信するため、バイナリ単体の移動には対応していません。

### 保存と実行制限

既定の保存先は `data/bot` です。同じ保存先に対して複数の Bot Server は同時に起動できません。

- `packages/` にダイジェスト別で ZIP を保持します。レジストリ停止中でも再起動でき、導入済みのバージョンを引き続き実行できます。削除済みの ZIP の自動回収は未実装です。
- `guilds/<ID>.json` に設定、有効状態、登録名、許可、会話履歴、メンション購読、暗号化済みの Secret を保存します。ファイルの置換を単位として更新し、旧画面からの上書きは拒否します。
- `secret.key` は初回起動時に生成する暗号化鍵です。データと鍵の両方を読める人は Secret を復元できます。保存先のアクセス権を限定し、バックアップにも同じ保護を適用してください。
- ZIP は最大 8 MiB、呼び出しごとの Wasm メモリは 32 MiB です。Bot Server 全体の Wasm コマンド同時実行数は 16、コンパイルは 2 件までです。コンパイルを含む別プロセスでの隔離は未実装です。

### プラグインのリソース上限

Bot の設定ファイルの末尾で、プラグイン作者が要求できる上限を設定します。次の値が既定値です。

```toml
[resources]
max_fuel = 250_000_000
max_storage_kib = 32768
```

どちらも正の整数で指定し、Bot の再起動で反映します。`max_fuel` は Wasm の実行 1 回、`max_storage_kib` は Guild とプラグインの組み合わせごとに適用します。上限を下げると、明示的な要求が上限を超えるプラグインはデータを保持したまま無効になります。上限を戻したら手動で有効化してください。要求を省略したプラグインには[自動調整](plugin-resources.md#計算量と保存容量)が適用されます。

## 公式ホストでの審査と公式 API

ボタン、フォーム、個人設定、VC、投稿の読み取り、プラグイン間 API の提供・利用、公式 API のいずれかを使うパッケージは、公式ホストではバージョンごとに審査します。セルフホストでは Guild の許可を受けて組み込みの機能を利用できます。公式 API は利用できません。

公式運営用の資格情報と審査済みパッケージの一覧を使います。セルフホストの管理者に公式のトークンを配布しません。トークンは 32 文字以上の可視 ASCII とし、公式 Bot Server と中継プロセスだけに `NELFIE_OFFICIAL_TOKEN` で渡します。公開用のトークンとは別に発行してください。

### 処理サーバーと公式 API


公式 API と処理サーバーの接続先には HTTPS、またはループバック・プライベート IP（IPv4、IPv6 ULA）を直接指定した HTTP が使えます。HTTP では認証情報と処理内容が平文で流れるため、専用の閉域ネットワーク内に限定してください。レジストリのリモート接続には引き続き HTTPS を使います。

[ビルドとデータの準備](../services/README.md#準備)を済ませ、使うサーバーをそれぞれ別の端末で起動します。この例はループバックで起動します。処理サーバーには Bot や公式 API のトークンを渡しません。以下は Nelfie と同じ親ディレクトリにある Lite のモデルと辞書を使う例です。

```sh
services/voicevox-lite/target/debug/voicevox-engine-lite-http \
  --data-dir ../VOICEVOX_ENGINE_LITE/data --host 127.0.0.1 --port 50021 \
  --cpu-threads 3 --max-concurrent-inference 2
```

```sh
services/render/target/debug/nelfie-typst
```

```sh
services/render/target/debug/nelfie-tex
```

別の端末で上記の `NELFIE_OFFICIAL_TOKEN` を設定し、公式 API を起動します。利用する処理サーバーの URL は少なくとも 1 つ必要です。`config/official.toml` の `voicevox_url`、`typst_url`、`tex_url` のうち、使う行のコメントを外します。接続先と各処理の制限は環境変数で上書きできます。

```sh
VOICEVOX_URL=http://127.0.0.1:50021 NELFIE_VOICE_CONCURRENCY=2 \
TYPST_URL=http://127.0.0.1:50022 TEX_URL=http://127.0.0.1:50023 \
nelfie-official
```

Bot Server は起動時に `GET /v1/operations` で提供中の操作を取得します。実行時は `POST /v1/call/{操作ID}` に JSON を送り、Bot Server が確定した Guild とプラグイン ID を `X-Nelfie-Guild` と `X-Nelfie-Plugin` に設定します。両経路とも Bearer 認証が必要です。

| 操作 ID | 入力 | 処理サーバーの経路 | 応答 |
|---|---|---|---|
| `official.voice.speakers` | 空オブジェクト | GET /speakers | JSON |
| `official.voice.synthesize` | text、speaker（スタイル ID）、任意の speed と pitch | POST /audio_query、POST /streaming_synthesis | 添付用 WAV または VC 用 PCM |
| `official.typst.render` | [CBOR の source と files](../services/render/typst/README.md)（1 ページ） | POST /render | PNG |
| `official.typst.pdf` | CBOR の source と files | POST /pdf | PDF |
| `official.tex.render` | source（RaTeX の数式 1 つ） | POST /render | PNG |

音声合成には VOICEVOX ENGINE Lite の `streaming_talk` スタイルを使用します。中継は WAV ヘッダーと実際のバイト数を検証します。同時実行枠、16 MiB の出力上限、30 秒の合成期限は文ごとにリセットせず、要求全体に適用します。

- 通常は全文をまとめて合成し、`audio/wav` と全体の `Content-Length` を返します。合成単位は 0.32 秒で、本文は 20 ミリ秒分ずつ順次送信します。
- VC 再生時は Bot が `Accept: audio/L16` を指定します。合成単位は 0.16 秒、文頭の追加無音は 0 秒、文末は 0.04 秒です。中継は[旧 Nelfie の文分割](https://github.com/371tti/Nelfie/blob/b7f41ed57cf75ba84f79fceacb8bac31b9bbf1a9/src/voice/text.rs#L644-L702)をもとに、文末と改行、12 文字以降の読点、36 文字以降の空白、最長 60 文字を目安に区切ります。小数点や時刻の区切りは保持します。要求あたり最大 16 分割で、16 番目には残りの本文をまとめます。
- 前の文を再生している間に次の文を合成できます。声と話速・音高は全ての文で共通です。中継は各文のヘッダーを外して、`audio/L16;rate=48000;channels=2` の連続した音声を返します。途中で失敗した場合はストリームを打ち切ります。

### 審査と Bot Server の接続

公式ホストはレジストリの審査結果を使います。配布元、公開者、ZIP 全体の SHA-256 の組み合わせごとに判定し、新しい ZIP は再審査が必要です。管理者モードの「審査・通報」から対象のバージョンを開き、ソース、必要な権限、API、リソース、通報内容を確認してください。

Bot は起動時、レジストリの一覧取得時、審査時、稼働中は 60 秒ごとに結果を同期します。`approvals` は通信障害時の起動に使うキャッシュです。既定の保存先は `data` で指定したディレクトリの `approvals.json` です。Bot から書き込める場所を指定してください。手動編集は次の同期で置き換わります。

```sh
nelfie-bot --guild "$GUILD_ID" --registry https://nelfie-plugin.371tti.net \
  --official-api http://127.0.0.1:8082 --approvals data/approvals.json --discord
```

却下されたバージョンは公式ホストの全 Guild で停止し、依存元も停止します。審査待ちに戻した場合は、審査が必要なバージョンが同様に停止します。再承認後は Guild ごとに手動で有効化します。

Guild 管理者は導入・更新時に各操作を許可します。未提供の操作を要求するパッケージは使えません。操作の追加や削除は中継と Bot Server の両方を再起動して反映します。

### VC 読み上げ

Discord Developer Portal の Bot 設定で [Message Content Intent](https://docs.discord.com/developers/events/gateway#privileged-intents) を有効にします。Bot に対象チャンネルの閲覧と VC の接続・発言を許可してください。上記の公式 API とレジストリに接続する例です。

```sh
nelfie-bot --guild "$GUILD_ID" --registry https://nelfie-plugin.371tti.net \
  --official-api http://127.0.0.1:8082 --approvals data/approvals.json \
  --discord-test --voice
```

`--voice` を省略するとVC 用の全投稿本文と VC 状態を購読しません。明示的な Bot メンションは [AI チャット](chat.md) に利用できます。通常運用では `--discord-test` を `--discord` に変更します。テスト時も VC の音声は参加者全員に聞こえます。

1. レジストリから `voicevox` を導入し、公式 API の話者一覧と音声合成を許可して有効化します。次に `voice-channel` の提供元として `voicevox` を選び、2 つの API 操作、個人設定、チャンネル保存、VC 接続、投稿読み取りを許可して有効化します。両パッケージとも公式ホストでの審査が必要です。
2. VC に入って、読み上げたいテキストチャンネルで `/vc join` を実行します。Bot はこのチャンネルの新しい投稿を順番に読み上げます。Bot、Webhook、本文が空の投稿は対象外です。
3. 各投稿者が `/vc speaker` で話者、スタイルの順に候補から選べます。話速は 0.5〜2、音高は −0.15〜0.15 で、指定しなければ現在値を維持します。`/vc status` で自分の設定を確認し、`/vc reset` で Guild の既定値に戻せます。`/speak` でも自分の設定を使います。
4. 同じ VC の参加者が `/vc leave` を実行すると終了します。読み上げ先を変えるには退出後に参加し直します。参加者がいなくなったときやプラグインの無効化、更新、設定変更でも切断します。

VC では最初の音声ブロックが届くと再生を始めます。`/speak` と Chat の添付は 1 つの WAV を最後まで受信してから送信します。

### 読み辞書

`voice-channel` 0.2.0 で `storage.channel` を許可するとチャンネル辞書を使えます。VC での投稿読み上げと `/speak` に適用します。Chat が `voicevox/speech@1.synthesize` を直接呼ぶ場合、投稿者の辞書は渡りません。

| 操作 | 内容 |
|---|---|
| `/vc dict set word:Nelfie reading:ネルフィ` | この Guild で自分の発言に使う読みを登録。同じ単語なら上書き |
| `/vc dict set word:鯖 reading:サーバー shared:true` | このチャンネルの全員に適用 |
| `/vc dict list page:1` | 自分の辞書を 8 件ずつ表示 |
| `/vc dict list shared:true` | 現在のチャンネル辞書を表示 |
| `/vc dict delete word:Nelfie` | 登録を削除。単語や読みの一部で補完可能 |
| `/vc dict delete word:鯖 shared:true` | チャンネル辞書から削除 |

- チャンネルの管理、サーバーの管理、管理者のいずれかの権限があればチャンネル辞書を変更できます。サーバー全体の読みは、プラグイン設定の `dictionary` に `Nelfie=ネルフィ;VC=ブイシー` のように空白を入れずに設定します。
- 同じ位置で一致した最長の語を優先します。同じ語の優先順は個人、チャンネル、サーバー、[標準絵文字辞書](../plugins/voice-channel/emoji.json)です。大文字と小文字を区別し、置き換えた読みは再変換しません。
- 単語は 36 文字、読みは 48 文字まで。個人・チャンネル辞書はそれぞれ 256 件までで、個人設定 4 KiB（話者設定を含む）、チャンネル保存 32 KiB の範囲に収めます。`/vc reset` は話者設定だけを初期化します。個人辞書の読みも投稿の読み上げ時には VC の参加者に聞こえます。

### 利用制限

中継の環境変数名は `NELFIE_サービス名_項目名` です。例えば Typst の同時実行数を 1 にするには `NELFIE_TYPST_CONCURRENCY=1` を指定します。

| 項目名 | VOICE | TYPST | TEX | 対象 |
|---|---:|---:|---:|---|
| `CONCURRENCY` | 4 | 2 | 2 | サービス全体の同時実行数 |
| `MAX_CHARS` | 200 | 6000 | 6000 | 1 回の入力文字数 |
| `QUOTA_CHARS` | 1,000,000 | 6,000,000 | 6,000,000 | Guild とプラグイン ID ごとの期間内の文字数 |
| `WINDOW_SECS` | 3600 | 3600 | 3600 | 集計期間の秒数 |

集計期間は中継の起動時を基準とし、再起動時にリセットします。合成や描画の要求を受け付けた時点で文字数を計上し、処理に失敗しても返却しません。話者一覧は同時実行数の制限だけを共有します。中継の処理期限は 30 秒です。各レンダラーにも同時 2 件、6,000 文字、処理時間 18 秒の上限があります。
