# Typst PNG・PDF サービス

Linux に uv、libseccomp 2、和文フォント（Noto CJK JP など）を用意し、リポジトリ直下で実行する。

```sh
(cd services/typst && uv venv && uv pip install -r requirements.txt)
python3 services/render_server.py typst --port 50022
```

別の端末から UTF-8 の Typst 原稿を送る。`/render` は余白 8pt、白背景、自動サイズの PNG を返す。原稿内で上書きできる。複数ページは HTTP 409 になるため、PDF 用の `/pdf` に送る。PDF ではページ設定を追加しない。

```sh
curl --fail -H 'Content-Type: application/json' \
  -d '{"source":"日本語の例 $ x^2 + y^2 = z^2 $"}' \
  http://127.0.0.1:50022/render -o example.png

curl --fail -H 'Content-Type: application/json' \
  -d '{"source":"1 ページ目 #pagebreak() 2 ページ目"}' \
  http://127.0.0.1:50022/pdf -o example.pdf
```

`renderer.py` はサーバー専用。サーバーがリクエストごとに用意する空の作業ディレクトリを Typst のルートとパッケージ検索先に使う。既存ファイルのある場所で直接実行しないこと。外部パッケージの取得は seccomp で通信を遮断して防ぐ。
