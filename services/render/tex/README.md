# TeX 数式の PNG サービス

[RaTeX](https://github.com/erweixin/RaTeX) で単一の数式を描画する。KaTeX の数式フォントをバイナリに埋め込むため、実行時にフォントのダウンロードや TeX 環境のインストールは不要。

## 起動

リポジトリ直下からビルドして起動する。

```sh
cargo build --release --locked --manifest-path services/render/Cargo.toml -p nelfie-tex
services/render/target/release/nelfie-tex --host 127.0.0.1 --port 50023
```

初回起動時に作業ディレクトリの `config/tex.toml` を作成する。`--config` で別のパスを指定できる。別の端末から `curl --fail http://127.0.0.1:50023/health` で応答を確認できる。

## PNG

`POST /render` に UTF-8 の JSON で数式を渡す。数式はそのままでも、`$...$`、`$$...$$`、`\(...\)`、`\[...\]` で囲んでもよい。JSON 内のバックスラッシュは 2 つ重ねる。

```sh
curl --fail -H 'Content-Type: application/json' \
  -d '{"source":"\\int_0^1 x^2\\,dx = \\frac{1}{3}"}' \
  http://127.0.0.1:50023/render -o formula.png
```

数式のレイアウトは 1 em を 48 px として幅 4096 px、高さ 2048 px まで。背景は `#000000`、数式は `#CCCCCC` で、描画部分の四辺に 20 px の余白を付ける。空の数式、LaTeX 文書、外部ファイルの読み込み、PDF 出力には対応しない。

## 配布

バイナリと一緒に RaTeX の [MIT ライセンス](LICENSE-RaTeX.txt)、KaTeX フォントの[著作権表示](FONT_NOTICE.txt)と [SIL Open Font License](OFL.txt) を配布する。
