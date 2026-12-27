# ローカルで試す

## Discord に接続せずに試す

Rust の stable ツールチェーンを使います。以下はリポジトリのルートで実行します。

```sh
rustup target add wasm32-unknown-unknown
cargo plugin run --project plugins/hello /hello name:そら
cargo plugin build plugins/hello
cargo bot --config config/dev.toml --data data/dev --guild 101,202 --allow-local
```

`cargo plugin run` で「こんにちは、そらさん！」が返ります。最後のコマンドは管理画面を起動します。開発用の設定は `config/dev.toml`、データは `data/dev` に保存します。ここでの `101` と `202` は動作確認用の Guild ID です。

1. ターミナルに表示されたログイン URL を開き、管理するサーバーを選びます。この URL を知る人は起動中の全対象 Guild を管理できるため、共有しないでください。
2. 「Guild 管理」→「ZIP から導入」で `plugins/hello/dist/hello-0.1.0.zip` を選び、「内容を確認」から導入します。コマンド名が重なる場合はここで変更できます。
3. `hello` の「管理」を開いて有効化し、挨拶を変更して「設定を保存」を押します。
4. 同じ画面で `/hello` を開き、`name` に「そら」を入力して実行します。別の Guild に切り替えると導入状況が独立していることを確認できます。

OAuth2 の設定を省略するとログインはループバック限定です。ログアウト後は起動時の URL で再ログインできます。Bot Server を再起動すると URL とセッションは失効します。

## 公式プラグイン一覧

| サンプル | 試し方 |
|---|---|
| [hello](../plugins/hello/src/lib.rs) | `cargo plugin run --project plugins/hello /hello name:そら --set greeting:こんばんは` |
| [dice](../plugins/dice/src/lib.rs) | `cargo plugin run --project plugins/dice /dice sides:20` |
| [time-tool](../plugins/time-tool/src/lib.rs) | スラッシュコマンドを登録せず、指定した地域の現在時刻を返す。`chat` の「任意 API」で許可し、`/chat ask` の `tool` から選択 |
| [ping](../plugins/ping/src/lib.rs) | `cargo plugin run --project plugins/ping /ping --initial-response-ms 42` |
| [quiz](../plugins/quiz/src/lib.rs) | `cargo plugin run --project plugins/quiz /quiz play answer number:1 text:東京 hint:true` |
| [senryu](../plugins/senryu/src/lib.rs) | `cargo plugin run --project plugins/senryu /senryu check text:寝る前に動画をひとつもう朝だ` · [自動検知と句集](kotoba.md) |
| [kaibun](../plugins/kaibun/src/lib.rs) | `cargo plugin run --project plugins/kaibun /kaibun check text:竹やぶ焼けた` · [自動検知](kotoba.md) |
| [poll](../plugins/poll/src/lib.rs) | [投票](community.md#投票)を開き、ボタンで投票・変更・取り消し |
| [giveaway](../plugins/giveaway/src/lib.rs) | [抽選](community.md#プレゼント抽選)に応募し、締切後に当選者を確定 |
| [attendance](../plugins/attendance/src/lib.rs) | [出欠確認](community.md#出欠確認)を作成し、回答者とキャンセル待ちを確認 |
| [openai-provider](../plugins/openai-provider/src/lib.rs) | API キーと使用を許可するモデルを設定して有効化。既定は `gpt-6-luna`。セルフホストでも利用可能 |
| [chat](../plugins/chat/src/lib.rs) | `/chat ask` で個人会話、`/chat enable` でメンション応答を開始。`/chat context` で固定メモ、`/chat compact` で履歴の要約、`/chat profile` で回答の好み、`/chat memory` で好みや喋り方の自動記憶を設定。[使い方と保存範囲](chat.md) |
| [voicevox](../plugins/voicevox/src/lib.rs) | 公式ホストで話者一覧と合成 API を提供。先に有効化 |
| [voice-channel](../plugins/voice-channel/src/lib.rs) | 提供元に `voicevox` を指定。`/vc join` で投稿を読み上げ、`/vc speaker` で声を設定。[`/vc dict`](servers.md#読み辞書) で読み方を登録。`/speakers` で話者検索、`/speak` で WAV を生成 |
| [typst](../plugins/typst/src/lib.rs) | 公式ホストで `/typst` に原稿を渡して PNG を生成。複数ページは `format:PDF` を選択 |
| [tex](../plugins/tex/src/lib.rs) | 公式ホストで `/tex` に TeX 数式を渡して PNG を生成 |

## クイズで設定と対話を試す

1. `cargo plugin build plugins/quiz` で生成した `plugins/quiz/dist/quiz-0.2.0.zip` を「Guild 管理」から導入します。レジストリから旧バージョンを導入済みなら、同じ公開者の新しいバージョンで「詳細を見る」を選びます。コマンドの登録名を決めたら「権限を確認」を押し、ボタンとフォームの利用を許可して導入または更新します。
2. 「管理」を開くと、「権限を確認」から許可済みの操作を確認できます。[クイズの設定例](../plugins/quiz/config.yaml)はマップとリストの直前にも `@description` を付けています。グループの見出しに使われ、リストの要素は1から順に表示されます。
3. 基本点を `40`、得点倍率を `0.25` に変更し、保存して有効化します。`test_key` は任意の保存テスト用です。実際の認証情報を入れず、試す場合は `dummy1234` などを使ってください。
4. 「コマンドのテスト」で `/quiz play show` を選び、問題番号を `1`、ヒントをオンにして実行します。Discord でも `/quiz play show number:1 hint:true` で試せます。
5. 5 分以内に「回答する」を押し、既定の正答 `東京` を送ると 10 点になります。「次の問題」で第 2 問に進めます。直接採点する `/quiz play answer` も使えます。
