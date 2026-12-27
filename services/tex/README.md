# TeX 数式の PNG 変換

リポジトリのルートで実行する。Python 3.13、3.14 で動作確認済み。

```sh
uv venv services/tex/.venv
uv pip install --python services/tex/.venv/bin/python -r services/tex/requirements.txt
python3 services/render_server.py tex
```

別の端末から次のように呼び出す。

```sh
curl --fail -H 'Content-Type: application/json' \
  -d '{"source":"\\frac{a}{b}"}' http://127.0.0.1:50023/render -o formula.png
```

Matplotlib の MathText が対応する TeX 記法で、単一の数式を渡す。`$...$`、`$$...$$`、`\(...\)`、`\[...\]` で囲んでもよい。
LaTeX 文書、外部ファイルの読み込み、シェルコマンドの実行には対応しない。
ワーカー単体では UTF-8 の標準入力から数式を読み、背景が `#000000`、数式が `#CCCCCC` の PNG を標準出力に書き出す。
入力エラー時は標準エラー出力に理由を表示し、終了コード 1 を返す。

```sh
printf '%s' '\int_0^1 x^2 dx' | services/tex/.venv/bin/python services/tex/renderer.py > integral.png
```
