# Typst PNG・PDF サービス

Typst の原稿を CBOR で受け取り、PNG または PDF を返す。Nelfie 本体や Python、Typst CLI は不要。

## 起動

Typst 標準の欧文・数式フォントはバイナリに含まれる。日本語を使う場合は、実行環境に Noto Serif CJK JP などの和文フォントをインストールする。Debian や Ubuntu では `apt install fonts-noto-cjk` で導入できる。

リポジトリ直下からビルドして起動する。

```sh
cargo build --release --locked --manifest-path services/render/Cargo.toml -p nelfie-typst
services/render/target/release/nelfie-typst --host 127.0.0.1 --port 50022
```

別の端末から `curl --fail http://127.0.0.1:50022/health` で応答を確認できる。

## 公式ホストのフォント

日本語に絵文字を混ぜる場合や、コードだけ等幅にする場合は、原稿の先頭でフォントを指定する。[fonts.typ](fonts.typ) をそのまま `source` に渡すと、同じ文や記号で書体を見比べられる。

```typst
#set text(lang: "ja", font: ("Noto Sans CJK JP", "Noto Color Emoji"))
#show raw: set text(font: "UDEV Gothic 35NF")

日本語に絵文字を添える 🐈 #linebreak()
`let 答え = 6 * 7;`
```

| 用途 | フォント名の例 |
| --- | --- |
| ゴシック・明朝 | Noto Sans CJK JP、Noto Serif CJK JP |
| 欧文・記号 | Noto Sans、Noto Serif、Noto Sans Mono、Noto Sans Symbols 2、Noto Sans Math、Noto Music |
| 日本語の等幅・コード | UDEV Gothic、UDEV Gothic 35、UDEV Gothic LG、UDEV Gothic JPDOC |
| Nerd Fonts のアイコン | UDEV Gothic NF、UDEV Gothic 35NF |
| 絵文字 | Noto Color Emoji（カラー）、Noto Emoji（モノクロ） |

[日本語の書体見本](design-fonts.typ) は、追加した28ファミリーを同じ文で並べる原稿。漫画のセリフには GenEi Antique v6、太い見出しには Dela Gothic One、手書きには Klee One、筆文字には Yuji Boku を試せる。

公式ホストは[源暎アンチック](https://okoneya.jp/font/download)の通常版とプロポーショナル版、[Google Fonts](https://github.com/google/fonts/tree/d50d12f162efc7bde4ce60f64b03949c56c9f317/ofl) の26ファミリーを使用する。同じ構成にする場合は見本に記載されたファミリーのフォントファイルとライセンスを `/usr/local/share/fonts/nelfie-design/` に配置する。

セルフホストでは [Noto](https://fonts.google.com/noto)、[Noto Emoji](https://github.com/googlefonts/noto-emoji)、[UDEV Gothic v2.2.0](https://github.com/yuru7/udev-gothic/releases/tag/v2.2.0) の通常版と NF のフォントをライセンスと一緒に `/usr/local/share/fonts/nelfie/` に配置し、`fc-cache -f` を実行する。ワーカーはリクエストごとにシステムフォントを探索する。

## PNG

`POST /render` は 216 ppi、余白 8pt、白背景で原稿に合わせてページの大きさを決める。日本語の組版とフォントに `lang: "ja"`、`font: ("Libertinus Serif", "Noto Serif CJK JP")` を使う。これらの既定値は原稿内の `#set` で変更できる。複数ページになる場合は HTTP 409 を返す。

## 添付と Typst Universe

`POST /render` と `POST /pdf` のリクエストは `Content-Type: application/cbor`。マップに `source`（文字列）と任意の `files`（配列）を指定する。各要素は `path`（相対パス）と `data`（CBOR バイト列）を持つ。最大12件、1件4 MiB、合計8 MiB、本文全体は8 MiB + 64 KiB。

次の例は Python の `cbor2` と手元の `photo.png` を使う。

```python
from pathlib import Path
from urllib.request import Request, urlopen
import cbor2

doc = {
    "source": '#include "title.typ"\n#image("photo.png", width: 6cm)',
    "files": [
        {"path": "title.typ", "data": "= 写真".encode()},
        {"path": "photo.png", "data": Path("photo.png").read_bytes()},
    ],
}
request = Request("http://127.0.0.1:50022/render", cbor2.dumps(doc),
                  headers={"Content-Type": "application/cbor"})
Path("example.png").write_bytes(urlopen(request).read())
```

添付はリクエスト内でのみ有効。`main.typ`、絶対パス、親ディレクトリ、重複を拒否する。`.typ` は UTF-8 で指定する。ローカルファイルの探索は行わない。

`#import "@preview/cetz:0.3.4"` のように公開名とバージョンを指定する。許可リストは設けず、依存先もワーカーが `https://packages.typst.org` から取得する。キャッシュはワーカーのメモリ内だけに残る。Typst のバージョン、フォント、ネットワーク、実行上限によっては描画できない。取得先にはパッケージ名、バージョンと接続元が伝わる。

## PDF

`POST /pdf` はページやフォントの設定を加えず、原稿をそのままコンパイルする。複数ページにも対応する。

## 配布

バイナリと一緒に Typst の [Apache License 2.0](LICENSE-Typst.txt) と、typst-as-lib および埋め込みフォントなどの[ライセンス・著作権表示](NOTICE-Typst.txt)を配布する。
