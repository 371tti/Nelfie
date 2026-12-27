# 公式 API をローカルで試す

[VOICEVOX ENGINE Lite](voicevox-lite/README.md)、[Typst](typst/README.md)、[TeX](tex/README.md) と Nelfie の公式 API、レジストリ、Bot Server をまとめて起動できます。Discord トークンは不要です。

## 準備

Linux で Rust 1.96 以降、C/C++ ビルド環境、Python 3、uv、util-linux の `/usr/bin/prlimit`、libseccomp 2、和文フォント（Noto CJK JP など）を用意します。以下はリポジトリのルートで実行します。

```sh
rustup target add wasm32-unknown-unknown
cargo build --locked
for plugin in voicevox voice-channel typst tex ping dice time-tool openai-provider chat; do
  target/debug/nelfie build "plugins/$plugin"
done
(cd services/voicevox-lite && cargo build --locked -p voicevox-engine-lite-http)
for service in typst tex; do
  uv venv "services/$service/.venv"
  uv pip install --python "services/$service/.venv/bin/python" -r "services/$service/requirements.txt"
done
```

音声モデル、ONNX Runtime、辞書は含めていません。用意済みの Lite のデータを次のように指定します。新規に用意する場合は [Lite の手順](voicevox-lite/README.md#起動)で作成したディレクトリに読み替えてください。

```sh
python3 -B services/demo.py --voice-data ../VOICEVOX_ENGINE_LITE/data
```

## 試し方

起動時にテスト用の公開者と Guild 42 を作り、7 個の ZIP を公開・承認し、下表の機能を使う 5 個を導入して有効化します。補完、話者検索、ファイル生成の確認が終わったら、表示されたログイン URL を開きます。URL は共有しないでください。「Guild 管理」から対象の「管理」を開き、「コマンドのテスト」で実行します。

| プラグイン | コマンド | 入力例 | 結果 |
|---|---|---|---|
| voice-channel | `/speakers` | name に「ずんだもん」 | 話者とスタイル ID |
| voice-channel | `/speak` | text に「こんにちは」、speaker に `1` | voice.wav |
| typst | `/typst` | source に `= 日本語の見出し` | document.png |
| typst | `/typst` | source に `前 #pagebreak() 後`、format に PDF | document.pdf |
| tex | `/tex` | source に `\int_0^1 x^2\,dx = \frac{1}{3}` | formula.png |
| ping | `/ping` | なし | 応答の確認 |

`voice-channel` は `voicevox` を提供元として導入済みです。「連携先」から現在の選択を確認できます。`voicevox` を無効化すると `voice-channel` も停止します。提供元を再び有効化したあと、`voice-channel` の管理画面で「再開」を押してください。

レジストリには [AI チャット](../docs/chat.md) の 2 パッケージも登録します。キー入力と課金を伴うため、通常起動時には自動導入しません。`--check` の場合に限りダミーのキーを設定して導入、モデル補完、[AI ツール](../docs/tools.md) 7 件の許可とツール名の補完を確認します。推論は行いません。

画像と音声は管理画面でプレビューできます。音声サンプルは VOICEVOX:ずんだもん です。`/vc speaker` の話者とスタイルの補完も試せます。個人設定の保存と [VC 読み上げ](../docs/servers.md#vc-読み上げ)には Discord 接続が必要です。

Typst の PNG 出力は 1 ページまでです。外部パッケージは取得できません。TeX は MathText が扱える単一の数式に対応し、`$...$`、`$$...$$`、`\(...\)`、`\[...\]` で囲めます。

起動時の生成結果は `target/official-demo/` に保存されます。Ctrl+C でサービスを終了すると、テスト用の Guild とレジストリは削除され、生成結果は残ります。自動確認だけ行う場合は `--check` を追加します。3 つの処理サーバーを自分で起動済みの場合は `--voice-data` を省略します。

| 待受ポート（127.0.0.1） | プロセス |
|---|---|
| 8081、8082、8083 | パッケージレジストリ、公式 API、Bot Server と管理画面 |
| 50021、50022、50023 | VOICEVOX ENGINE Lite、Typst、TeX |

このスクリプトはローカルのサンプル ZIP を自動承認する開発専用です。通常の審査とサービス別の利用制限は[サーバーの起動と管理](../docs/servers.md#公式ホストでの審査と公式-api)に従ってください。レンダリングの正常系と不正入力は `python3 -B services/test_render_server.py` で検証できます。
