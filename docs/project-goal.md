# プロジェクト目標

## 目的

[371tti/Nelfie の `main` ブランチ](https://github.com/371tti/Nelfie)にある利用者向け機能を、NelfieのWASI Plugin Systemとして作り直します。現在の `dev/0.2` 作業ツリーを実装先、`main` を動作と機能の参照元とします。

目標は、利用者が使うCommand、LM Tool、設定、運用上の動作をPlugin Systemへ移して機能を揃えることです。mainのCommand/Eventは[一覧](wasi-api-scopes/main-command-event-inventory.md)、LM ToolとConfigは[対応表](wasi-api-scopes/main-lm-tool-config-inventory.md)、作業項目は[実装計画の「Stage 8 Mainline feature parity」](wasi-api-scopes/implementation/implementation-plan.md#stage-8-mainline-feature-parity)で管理します。対象機能ごとにPlugin、既存または必要性を説明できるCore API、または理由を記録した対象外判断を定めます。

実装計画書には、2026-11-23に確認した `main` の参照コミットを記録しています。新たな機能差分の棚卸しを行う際は、その時点の `main` と比較し、機能に変更があれば一覧を更新します。

## アーキテクチャ方針

- CoreはDiscord接続、WASI実行、認可、API配送を担当します。
- PluginはCore APIとExtension APIを組み合わせ、利用者向け機能を提供します。
- 既存のAPIの組合せで実現できない動作、または新しい権限境界が必要な場合にCore APIを追加します。
- Guild、Plugin Identity、起動世代、Resource所有者、Grantの境界をCoreで強制します。
- データ所有者や権限など、`main` から意図的に変える動作は理由とともに記録します。

## 現在の開発環境

当面の開発・検証環境はLinuxです。Build、テスト、パッケージ作成、実行確認はLinuxを対象にします。Windows向けCI、テスト、互換性確認は現在の完了条件に含めません。実装計画書にある過去のクロスプラットフォーム検証は履歴として残し、現行作業での再実行は求めません。

## 対象外の判断

`main` の監視メトリクス機能は、2026-12-03のユーザー判断により対象外です。`monitoring` PluginとTCP Metrics endpointは実装しません。Gateway Metrics API、Runtime Infoのuptime、Bot管理者Grantで制御する汎用WASI Socketsなど、他Pluginで使えるCore primitiveは維持します。`/ping`、`/status`、`/bot-health` は独立した利用者向け機能として残します。

## 進捗と完了基準

機能対応、進捗、検証記録、制約、リリース準備は[実装計画書](wasi-api-scopes/implementation/implementation-plan.md)で管理します。現在の `main` の機能一覧との照合が済み、対象機能の実装と権限・設定仕様が揃い、配布物をCore Package Loaderが受理し、Linux対象のリリース・通常運用項目が解決した時点で目標達成とします。
