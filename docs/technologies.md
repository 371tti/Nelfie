# 利用 lib

## Discord

| Crate | 機能 |
|---|---|
| `twilight-model` | Discord API の型定義、イベント、構造体 |
| `twilight-gateway` | Gateway WebSocket、Shard 管理 |
| `twilight-http` | Discord REST API クライアント |
| `twilight-cache-inmemory` | ギルド、メンバー、チャンネルなどのキャッシュ |
| `twilight-standby` | 特定イベントの非同期待機 |
| `twilight-util` | 権限計算、ID 操作などのユーティリティ |
| `twilight-validate` | Discord API の入力値検証 |
| `twilight-mention` | ユーザーやロールのメンション生成 |
| `twilight-gateway-queue` | Gateway Identify のレート制限制御 |
| `twilight-http-ratelimiting` | HTTP リクエストのレート制限処理 |

## Runtime・Voice・Logging

| Crate | 機能 |
|---|---|
| `wasmtime` | WASI 0.3 Component Runtimeとホスト側WIT bindings |
| `wasmtime-wasi` | 標準WASIのホスト実装。Stage 0では同梱ファイル読取の検証に使用 |
| `wasmtime-wasi-http` | WASI HTTPのホスト実装。Stage 0ではローカル接続の検証に使用 |
| `wit-bindgen`、`wasip3` | Rustで書くWASM側のWIT bindingsとWASI 0.3 API |
| `songbird` | Discord Voice 接続・音声処理 |
| `tracing` | 構造化ログ・処理トレース |
| `tracing-subscriber` | ログ出力・フィルタリング |

採用版と実行確認の記録は[実装計画のStage 0](wasi-api-scopes/implementation/implementation-plan.md#stage-0-実行基盤)にあります。
