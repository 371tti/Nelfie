# Nelfie

Discord サーバーごとに WASI プラグインを選び、Web UI で導入・設定できる Bot です。

## プラグインを作って試す

Rust stable を用意し、fork した `v0.3.0` のルートで実行します。Discord トークンは不要です。

```sh
rustup target add wasm32-unknown-unknown
cargo plugin new plugins/my-hello
cd plugins/my-hello
cargo plugin run /hello name:そら
```

`src/lib.rs` を編集して再実行できます。`cargo plugin build` で配布用 ZIP を作成します。

[SDK ガイド](docs/sdk.md) · [Bot の起動と設定](docs/servers.md) · [ドキュメント一覧](docs/README.md)
