# Typst・TeX レンダリングサーバー

[Typst](typst/README.md) と [TeX](tex/README.md) を個別の HTTP サーバーとして起動できる。どちらも単独で動作し、Nelfie 以外からも利用できる。認証と TLS は備えていない。公式 API と同じホスト上で使うか、専用 LAN で公式 API からだけ接続できるようにする。

## ビルドと設定

Linux でリポジトリ直下から実行する。Typst の日本語出力には Noto Serif CJK JP などの和文フォントを用意する。

```sh
cargo build --release --locked --manifest-path services/render/Cargo.toml
services/render/target/release/nelfie-typst --init
services/render/target/release/nelfie-tex --init
```

初回起動時に作業ディレクトリを基準として設定ファイルを生成する。`--init` は生成と検証だけを行う。既存の設定ファイルは上書きしない。`--config PATH` でファイルを指定できる。

| バイナリ | 設定ファイル | 既定の待受アドレス | 出力 |
|---|---|---|---|
| `nelfie-typst` | `config/typst.toml` | `127.0.0.1:50022` | PNG、PDF |
| `nelfie-tex` | `config/tex.toml` | `127.0.0.1:50023` | PNG |

`host` に IP アドレス、`port` に TCP ポート、`max_concurrent` に同時処理数の上限（既定 2、最小 1）を指定する。`--host`、`--port`、`--max-concurrent` は起動時だけ設定を上書きする。各サーバーは別々の端末で起動する。

```sh
services/render/target/release/nelfie-typst
```

```sh
services/render/target/release/nelfie-tex
```

## HTTP API

`GET /health` は稼働中に `200` と `ok` を返す。[Typst](typst/README.md) は `application/cbor`、[TeX](tex/README.md) は `application/json` を受け付ける。どちらも Content-Length が必要で、原稿は空白だけの入力を除き 6,000 文字以内とする。TeX のリクエストは 64 KiB 以内。

`POST /render` は `image/png`、Typst の `POST /pdf` は `application/pdf` のバイナリを返す。出力は 16 MiB 未満。リクエストごとに空の作業ディレクトリでワーカーを起動し、仮想メモリを 1 GiB、CPU 時間を 12 秒、実行時間を 18 秒に制限する。

| HTTP ステータス | 原因 |
|---|---|
| 400、415 | 入力形式または Content-Type の誤り |
| 408 | 本文の受信が 5 秒以内に完了しなかった |
| 409 | Typst で複数ページを PNG に変換しようとした。PDF を指定する |
| 413 | 本文、原稿、出力のいずれかがサイズ制限を超えた |
| 422 | 原稿または数式を処理できなかった |
| 429 | 同時処理数が上限に達した |
| 500、504 | ワーカーの異常終了または実行タイムアウト |
