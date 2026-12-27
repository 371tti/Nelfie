# VOICEVOX ENGINE Lite

ローカルの `VOICEVOX_ENGINE_LITE` から移植した Rust 製の互換 HTTP サーバーです。独立した Cargo ワークスペースとして、このディレクトリで実行します。Rust 1.96 以降と C/C++ ビルド環境が必要です。

## 起動

既に利用条件を確認して用意したデータの絶対パスを指定します。以下は隣のプロジェクトのデータを使う例です。

```sh
export CARGO_BUILD_BUILD_DIR="$PWD/target" CARGO_BUILD_JOBS=4
cargo build --locked -p voicevox-engine-lite-http
./target/debug/voicevox-engine-lite-http \
  --data-dir "$HOME/Workspace/RP/VOICEVOX_ENGINE_LITE/data" \
  --host 127.0.0.1 --port 50021 --cpu-threads 4
```

指定先には次のファイルが必要です。

- `onnxruntime/lib/` に OS と CPU に合う VOICEVOX ONNX Runtime 1.23.2 の共有ライブラリ
- `dict/open_jtalk_dic_utf_8-1.11/` に Open JTalk 辞書
- `models/` に VOICEVOX 0.17.0 のトーク用 `.vvm`

ビルド時に Haqumei 辞書のキャッシュがなければ取得が発生します。起動時に対応する Runtime がない場合も取得処理に進みます。新規にデータを用意するときは、空の専用ディレクトリを指定して次を実行し、表示される利用条件を確認してください。既存のモデルはバージョンにより置き換わります。

```sh
cargo run --locked -p voicevox-engine-lite-downloader -- --data-dir "$PWD/data"
```

この場合は起動時にも `--data-dir "$PWD/data"` を指定します。

## 動作確認

[ローカルの試聴画面](http://127.0.0.1:50021/) で話者を選んで合成できます。`GET /speakers` のスタイル ID を `speaker` に指定し、`POST /audio_query` の結果を JSON として `POST /synthesis` に渡すと WAV が返ります。`POST /synthesis_pcm` は StreamingTalk 対応スタイル専用で、ヘッダーなしの PCM を返します。

依存コードの出典は [vendor/UPSTREAM.md](vendor/UPSTREAM.md)、辞書等の利用条件は [第三者表記](THIRD_PARTY_NOTICES.md) と [licenses](licenses/) を参照してください。
