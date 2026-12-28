# Nelfie のドキュメント

| 目的 | ガイド |
|---|---|
| Discord に接続せずに使ってみる | [ローカルで試す](local.md) · [公式プラグイン一覧](local.md#公式プラグイン一覧) |
| プラグインを作る | [SDK とサンプル](sdk.md) · [コマンドと補完](sdk.md#引数と補完) · [プラグイン間 API](plugin-api.md) |
| 配布・運用する | [サーバーの起動と設定](servers.md) · [公式ドメイン](servers.md#公式ドメイン) · [公開](servers.md#公開者とレジストリ連携) · [審査と通報](servers.md#管理者モード) |
| サーバーで参加者を募る | [投票・抽選・出欠確認](community.md) |
| チャットで言葉遊びをする | [川柳・短歌・回文の検知](kotoba.md) |
| AI チャットを使う | [Chat と記憶](chat.md) · [ツール連携](tools.md) |
| 音声や画像を扱う | [VC 読み上げ](servers.md#vc-読み上げ) · [VOICEVOX・Typst・TeX の動作確認](../services/README.md) |
| 設計・制約を調べる | [全体設計](design.md) · [権限](permissions.md) · [リソースと実行制限](plugin-resources.md) |

設計書には実装予定の項目も含みます。

## 実装範囲と制約

- [権限レベル](permissions.md#権限レベル) は L0〜L3 の 4 段階です。`nelfie-bot --max-permission-level 2 --guild 42` で外部送信・投稿受信・VC の権限を使うプラグインを制限できます。既定の上限は L3 です。Guild での承認は操作ごとに行います。
- [プラグイン API](plugin-api.md) は Rust の入出力型から JSON Schema を生成できます。`ctx.api("dice/random@1.roll-many")?` で許可された操作の定義を取得できます。
- Web UI はローカル開発用ログインと Discord OAuth2 に対応します。Bot 管理者と指定ユーザーは管理者モードで対象の全 Guild と審査・通報を管理できます。メンバーやロールへの権限委任は未実装です。専用ロールは作りません。
- レジストリでは最初に登録した公開者だけがその ID の新しいバージョンを公開できます。1 Guild につき同じ ID は 1 件です。レジストリからの手動更新では配布元と公開者を固定し、互換性のある設定を引き継ぎます。ローカル ZIP の差し替えには削除と再導入が必要です。削除時に設定と Secret も消えます。
- コマンドごとに Wasmtime の Store を生成し、応答後に破棄します。時刻、経過時間、乱数を利用できます。通常のコマンドに任意のネットワーク、ホストの環境変数、ファイル、待機、追加投稿の権限はありません。
- [公式 API](servers.md#公式ホストでの審査と公式-api) はパッケージ審査、Guild の許可、実行中のコマンドの操作宣言が揃うと使えます。CLI の `nelfie run` は公式 API にアクセスできません。セルフホスト独自エンジンの接続は未実装です。
- [VC 読み上げ](servers.md#vc-読み上げ)は `--voice` を付けた Discord 接続で利用できます。発言者ごとの設定は Guild とプラグインごとに保存します。
- SDK と WIT は 0.7.2 です。VC の通常返信とスラッシュコマンドの非公開指定を使うには、Bot とレジストリを更新してください。既存の保存先を残し、動作確認には新しい `--data` を指定してください。
- [プラグイン間 API](plugin-resources.md#プラグイン間-api) は導入済みの提供元を選択して利用します。公開 WIT からの型生成、複数パッケージの一括更新は今後の対象です。
- 投稿済みメッセージの編集、予約・常駐、AI による通常投稿への自動応答、AI 画像生成、旧バージョンの `/status` と `/bot-health` は今後の対象です。

## 検証

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace -- --include-ignored
```

最後のコマンドでは通常の単体テストに加え、Rust の Wasm ターゲットを使う[実行テスト](../tests/commands.rs)、[連携と停止のテスト](../tests/dependencies.rs)、[導入・権限・再起動のテスト](../tests/lifecycle.rs)を実行します。Discord トークンは不要です。
