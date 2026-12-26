# Nelfie 0.2 WASI Plugin System

このPlugin Systemで、[mainブランチにある利用者向け機能](../project-goal.md)を組み直します。CoreはDiscord接続・WASIランタイム・認可と配送を担当し、Pluginが小さなAPIを組み合わせて機能を作ります。初版の公開契約は `nelfie:api@0.2.0` とWASI 0.3.0です。

現在の開発・検証対象はLinuxです。Windows向けのCI・テスト・互換性確認は、当面の完了条件に含めません。進捗と機能差分は[実装計画](implementation/implementation-plan.md)で管理します。

| 文書 | 内容 |
|---|---|
| [Core API](core-api.md) | Discord、設定、KV、WASIの公開操作 |
| [Database](database.md) | 保存Traitと現在のFS実装 |
| [Plugin API](plugin-api.md) | LM Chat、Provider、Tool、Command、独自APIと機能の組み合わせ |
| [Rust SDK API inventory](sdk-api-inventory.md) | WIT API familyごとの型付きRust helper、Builder、適用Pluginと低レベルbindingの範囲 |
| [組み込みPlugin](built-in-plugins.md) | v0.2のPlugin一覧と各Pluginの機能 |
| [mainのCommand・Event機能一覧](main-command-event-inventory.md) | mainのCommand/Eventの用途、Pluginへの配置、未移行差分 |
| [mainのLM Tool・Config機能一覧](main-lm-tool-config-inventory.md) | mainの11 LM Toolと全Config設定のPlugin対応、仕様差、未解決項目 |
| [Document Renderer Worker](document-renderer-worker.md) | TeX / Typst Pluginと隔離Renderer間の契約 |
| [権限とRuntime](runtime.md) | Scope、Grant、Context、Binding、配送、隔離と終了 |
| [Discord CacheとEvent処理](gateway-cache-events.md) | Core共有キャッシュ、権限計算、イベント並列化、Voice読み上げ待ち関係 |
| [Manifest](manifest.md) | 宣言、説明文、WASM/ZIP、Identityと更新 |
| [Linux向けBuild・運用手順](operations.md) | Linuxでの候補Build、管理CLI、通常起動、DB Backup / Restore |
| [WIT契約](wit/README.md) | APIの型・署名・具体Scope |
| [実装計画](implementation/implementation-plan.md) | Core完了からPlugin実装へ進む順序とテスト |

APIを追加する基準は、既存操作の組み合わせでは実現できない外部操作か、新しい権限境界が必要かです。初版ではGuild横断操作、Pluginによる管理権限の変更、書込Filesystem、用途別の追加LM Taskを公開対象外とします。WASI Socketsは標準APIとして公開しますが、importするPluginはすべてのSocket操作についてBot管理者のGrantを必要とします。管理操作はCoreの管理経路から行います。

ローカル管理CLIでPlugin ZIPをGuildへ登録・承認・設定し、通常起動時に有効なPluginを再開できます。会話例は`/chat`です。詳細は[Manifestとローカル管理](manifest.md#ローカル管理と起動)を参照してください。

## 主な利用ライブラリ

- `wasmtime`、`wasmtime-wasi`、`wasmtime-wasi-http`: WASI 0.3 Componentの実行
- `twilight-gateway`、`twilight-http`、`twilight-model`: Discord Gateway、REST、API型
- `reqwest`: Discord CDNから添付を取得
- `tokio`: 非同期Runtime
- `tracing`、`tracing-subscriber`: 構造化ログと出力
- `rustls`: Gateway接続のTLS Provider
