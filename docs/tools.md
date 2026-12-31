# Chat からプラグイン間 API を使う

[旧 lm-chat の呼び出しループ](https://github.com/371tti/Nelfie/blob/6bcadc35d9a315b084666001c928f6096d5f3f89/plugins/lm-chat/src/lib.rs#L543-L728) と同様に、1 回の質問で複数のツールを実行し、結果を次の判断に使える。推論 API は必須。追加で使う操作は管理者が許可した任意 API から選ぶ。

## Guild で使う

1. [Chat と推論プラグイン](chat.md) を導入し、使いたいツールの提供元を有効にする。
2. Guild 管理画面から **chat → 任意 API → 任意 API の許可を変更** を開き、説明と権限を確認して保存する。初期状態はすべて未許可。
3. 例えば「東京とロンドンの現在時刻を調べ、表にして PNG で返して」と依頼する。メンションへの応答では使うツールをモデルが選ぶ。

`/chat ask` の `tool` には、利用可能な ID と以下の選択肢が補完される。入力補完中に推論やツール実行は行わない。

| 指定 | この質問での扱い |
|---|---|
| 省略・`auto` | モデルに選択を任せる |
| `off` | 一覧を推論先に渡さず、実行も禁止する |
| `required` | 初回に少なくとも 1 つ使うよう要求する |
| `typst/document@2.render` などの ID | 指定した 1 つだけを提示し、初回の使用を要求する。利用できない場合は推論前に知らせる |

Chat 0.9.0 の[自動記憶](chat.md#会話からの自動記憶)は個人用・公開用ともに既定でオンです。`auto` の初回の生成で、対象になる発言にだけ Chat 内部の `remember_user` を提示します。保存先は今回の発言者に固定します。プラグイン間 API として公開せず、補完や任意 API の一覧にも出しません。単独で使うときは記憶の変更と最終回答を一緒に返せます。ほかのツールと同時に呼び出した場合は、必ず結果を受け取ってから回答します。実行するとツールの利用枠を1回使います。

| 提供元と操作 | 受け渡すもの |
|---|---|
| [quote/card@5.render](../plugins/quote/src/lib.rs) | 同じチャンネルの投稿1〜6件から編集可能な引用画像を作成する |
| [typst-skill/guide@1.read](../plugins/typst-skill/src/lib.rs) | 目的に合わせた組版手順・実行例・確認点を読む |
| [quote/history@1.list](../plugins/quote/src/history.rs) | 今のチャンネルで保存した引用を発言者・本文で検索。元の投稿を削除した後も引用当時の内容を返す |
| [quote/discord@1.message](../plugins/quote/src/lib.rs) | このチャンネルの投稿の本文と発言者を読む |
| [quote/discord@1.profile](../plugins/quote/src/lib.rs) | Guild メンバーの表示名とユーザー名を取得する |
| [quote/discord@1.avatar](../plugins/quote/src/lib.rs) | Guild メンバーのアイコンを PNG で返す |
| [attendance/event@1.summary](../plugins/attendance/src/lib.rs) | 今のチャンネルのイベント名、開始時刻、定員、出欠別人数とキャンセル待ち人数。回答者の一覧は渡さない |
| [giveaway/draw@1.status](../plugins/giveaway/src/lib.rs) | 景品、締切、当選枠、応募人数と発表済みの当選者 ID。応募者の一覧は渡さず、抽選は実行しない |
| [poll/votes@1.results](../plugins/poll/src/lib.rs) | 質問、選択肢ごとの票数と締切。投票者の ID は渡さない |
| [quiz/questions@1.list](../plugins/quiz/src/lib.rs) | 設定された問題の一覧 |
| [quiz/questions@1.answer](../plugins/quiz/src/lib.rs) | 番号と回答を渡して採点。ヒント倍率と正答開示設定はコマンドと共通 |
| [hello/greeting@1.greet](../plugins/hello/src/lib.rs) | 名前とサーバーの挨拶設定を使った一言 |
| [ping/health@1.check](../plugins/ping/src/lib.rs) | プラグインの疎通確認。Discord の初回応答時間は `/ping` で計測 |
| [openai-provider/text@3.catalog](../plugins/openai-provider/src/lib.rs) | 許可されたモデル ID と既定のモデル。追加の推論や API キーの取得は行わない |
| [expressions/image@1.prepare](../plugins/expressions/src/lib.rs) | 絵文字・スタンプ用の PNG を作成し、本人が登録できるプレビューを返す |
| [time-tool/time@1.current-time](../plugins/time-tool/src/lib.rs) | タイムゾーン名の配列から、地域ごとの現在時刻を JSON で返す |
| [senryu/history@1.list](kotoba.md#chat-から記録を振り返る) | 今のチャンネルの川柳・短歌と発言者 ID を5件ずつ取得。任意で `author_id` と `page` を指定 |
| [kaibun/history@1.list](kotoba.md#chat-から記録を振り返る) | 同じ条件で回文と発言者 ID を取得 |
| [dice/random@1.roll](../plugins/dice/src/lib.rs) | 面数から出目を返す |
| [dice/random@1.roll-many](../plugins/dice/src/lib.rs) | 2〜1,000 面のサイコロを 1〜100 個振り、各出目と合計を返す（Dice 0.2.0 以降） |
| [typst/document@2.render](../plugins/typst/src/lib.rs) | Typst 原稿から PNG または PDF を返す |
| [tex/math@1.render](../plugins/tex/src/lib.rs) | TeX 数式から PNG を返す |
| [voice-channel/voice@1.speakers](../plugins/voice-channel/src/lib.rs) | 話者名で絞り込み、スタイル ID を返す |
| [voicevox/speech@1.synthesize](../plugins/voicevox/src/lib.rs) | テキストとスタイル ID を受けて WAV を返す。VC 接続や個人設定の読み出しは行わない |

公式 API に依存するレンダリングと VOICEVOX は公式ホストで利用する。時刻取得とサイコロはセルフホストでも使える。

出欠・抽選・投票は、質問を受けたチャンネルの最新の記録を参照し、記録がないときは `null` を返す。Chat 自身は、ほかのプラグインに `chat/channel@1.model` を提供する。使用モデルの ID だけを返し、履歴・設定したプロンプト・固定メモは含めない。Chat 自身への再帰呼び出しと、推論 API のツール経由での再実行は許可しない。

## 絵文字・スタンプを作る

Chat を使わずに作る場合は `expressions` を有効化して `/expression emoji` または `/expression sticker` に名前と画像を指定する。AI には送信されない。全体が入るように透明な余白を入れる。正方形に切り抜くなら `crop:true` を指定する。

Chat からは Chat 0.6.0 以降で `expressions/image@1.prepare` を許可する。例えば次のように依頼できる。

- 画像を添付し、`/chat ask` で「この写真の中央を切り抜いて ok_cat という絵文字にして」
- 同じチャンネルの画像付き投稿に返信し「@Nelfie これを『おつかれ』というスタンプにして」
- 描画ツールも許可して「Typst で大きく『合格』と描いて、その画像で合格スタンプを作って」。複数の操作を使うので `tool` は自動にする。

受け取る画像は PNG・JPEG・WebP で 1 枚 4 MiB、各辺 8192 px、合計 1600 万画素まで。出力は静止 PNG。[絵文字](https://docs.discord.com/developers/resources/emoji#create-guild-emoji)は 128 × 128 px、名前は半角英数字と `_` の 2〜32 文字。[スタンプ](https://docs.discord.com/developers/resources/sticker#create-guild-sticker)は 320 × 320 px、名前は日本語も使えて 2〜30 文字。スタンプの検索タグは名前と同じ。

**プレビューだけでは登録されない。** 内容と名前を確認し、依頼した本人が元のチャンネルで 5 分以内に「追加」を押す。本人と Bot の両方に Discord の「エクスプレッションを作成」権限が必要。個人用の質問から登録した場合も、登録後はサーバーで共有される。ボタンは 1 回限りで、Bot の再起動、関係するプラグインの停止・更新・設定変更でも無効になる。Bot 全体で直近 64 件をメモリに保持する。

## Chat が任意 API をツールに変換する流れ

提供側は [プラグイン間 API](plugin-api.md) の宣言に `discoverable` を付ける。Chat 固有のコードを追加する必要はない。例えば [Typst](../plugins/typst/src/lib.rs) は添付の配列を受け取る API を定義し、[時刻取得](../plugins/time-tool/src/lib.rs) はコマンドを持たない API として配列を受け取る。

1. Chat のコマンドは `uses = "api.optional"` を宣言し、`ctx.apis()?` で許可された操作を取得する。質問ごとの指定で候補を絞る。
2. 推論プラグインが操作の完全な ID をモデル向けの一時名に変換する。返された一時名はその要求の対応表で解決する。
3. Chat はその質問で提示した ID に限り、`ctx.call(&name, &arguments)?` で実行する。Core が権限、提供元の状態、API の入力と戻り値を検証する。

- Core は [許可と本人の権限](permissions.md#ai-ツールと本人の権限) に従い、同じ Guild の有効な提供元と承認時のパッケージのダイジェストを毎回確認する。自身と循環する提供元は候補から除外する。提供元の停止中は呼び出せず、削除・パッケージ更新で許可を解除する。設定変更や停止で実行中の呼び出しも中断する。
- 実行者は起点のまま、設定と API 権限は提供元のものを使う。補完中は一覧だけ取得できる。1 プラグインにつき 32 ツール、一覧の合計 32 KiB、1 回の実行で 8 呼び出しまで。[リソース上限](plugin-resources.md) も適用する。
- [Chat](../plugins/chat/src/lib.rs) は 1 ラウンドの要求を順に実行する。テキスト、JSON と公開可能なエラーを呼び出し ID ごとにまとめて推論先に返す。1 件 8 KiB を超える結果は範囲を絞るようエラーを返す。最大 4 ラウンドで、その後の生成ではツールを提示しない。
- 画像付きの結果も呼び出しごとに推論先に返す。モデルは画像とテキストを確認して再試行できる。次のファイル生成を始めると前の添付候補を破棄し、最終回答と最後の組だけを返信する。複数ファイルは同じラウンドで生成する。Web の実行テストで複数ファイルを返すときは ZIP にまとめる。履歴には添付に成功した操作の ID と引数を[再編集用の参考情報](chat.md#会話の前提と添付の再編集)として残す。
- 推論先が生成を完了し、説明文だけが空の場合は、今回の添付に「生成したファイルを添付しました。」を付けて返す。本文も添付もない場合は、利用者に再試行を案内し、履歴や個人メモを更新しない。推論が中断された場合や応答形式が不正な場合は、生成途中のファイルを送らない。

## 推論プラグインの交換

`openai-provider/text@4.generate` への入力は `model`、`instructions`、`input`（会話列）、`tools`（ツール一覧）、`require_tool`（初回のツール使用を求める真偽値）、任意の `web_search`（省略時は無効）、継続時のみ `continuation`。応答は次のいずれか。

```json
{"kind":"text","text":"回答"}
```

```json
{"kind":"tools","calls":[{"id":"a","name":"dice/random@1.roll","arguments":{"sides":6}}],"continuation":[]}
```

`input` のユーザーメッセージには任意で `images` に会話内の画像参照の配列を指定できる。ツール応答の `results` の各要素は任意で `image` に画像参照を 1 つ指定できる。`@4` はこの実行で Core から渡された画像 URL も受け取る。Provider は文字列をそのまま `input_image.image_url` に入れる。Core は URL の一致を検証し、生成画像などローカルにある参照だけを画像データに置換する。既存の `@3` の契約も提供する。

`web_search` が有効なときは Provider が Responses API の組み込みツールを追加する。検索は通常のプラグイン呼び出しと併用できる。`web_search_call` は継続データに残し、Chat からの実行結果は要求しない。検索結果の出典には `url_citation` を使う。

Chat は次の入力に `"continuation":{"items":前回の継続データ,"results":[{"id":"a","output":"4"}]}` を加える。[OpenAI 実装](../plugins/openai-provider/src/lib.rs) は [function calling](https://developers.openai.com/api/docs/guides/function-calling) の名前とツール ID を対応付け、未提示の名前、重複 ID、結果の取り違えを拒否する。推論項目はこの質問の処理中だけ保持する。

## 入力中の表示

メンション購読コマンドに `#[command(typing, uses = "discord.mentions")]` を指定すると、`discord.typing` が必要な権限に加わる。Core が起点のチャンネルだけで 500 ミリ秒後から約 8 秒ごとに [Discord の入力中表示](https://docs.discord.com/developers/resources/channel#trigger-typing-indicator) を更新し、完了・中断時に更新を止める。スラッシュコマンドは遅延応答を使う。

## Quote とファイルの連携

1. Typst 0.2.0 を有効にし、Quote 0.6.0 の必須 API `typst/document@2` の提供元に選びます。
2. Chat の任意 API で `quote/card@5.render` を許可します。会話への返信で「このやりとりの最後の3件を引用して」と依頼すると、Chat が元の投稿 ID を選び、Quote が同じチャンネルから取得して時系列で組みます。旧バージョンの許可は引き継ぎません。
3. 手動の場合は投稿の **アプリ → Quote** または `/quote message_id:` を使います。会話なら `/quote-chat messages:` に ID かリンクを空白またはカンマで区切って2〜6件指定します。本文は合計800文字・24行以内です。
4. 生成から5分間は、同じチャンネルの全員が背景・文字色・フォント・表示形式・アイコンのメニューで編集できます。文字色は「標準」「赤」「橙」「黄」「黄緑」「緑」「青緑」「水色」「青」「紫」「ピンク」「茶」「灰」「虹」です。同じ色でも背景に合わせて明るさが変わります。表示形式は「通常」「会話」「文字のみ」から選びます。再描画のたびに元の投稿を読み直します。「文字のみ」ではアイコンを取得せず、メニューも非表示にします。元の表示形式に戻すと加工の選択も復元します。
5. 作り方も参照させる場合は Typst Skill 0.1.3 を有効にして `typst-skill/guide@1.read` を許可します。自由な組版は `typst/document@2.render`、投稿本文・メンバー名・アイコンの取得は `quote/discord@1` の各操作を個別に許可します。

アイコンは既定の「モノクロ」に加え、「通常」（元の色）、「セピア」「ノイズ」「青写真」「夕焼け」「ネオン」「ポスター」「白黒2階調」「ネガ」を選べます。会話では全員に同じ加工を適用します。例えば Chat に「この発言を白背景、アイコンはセピアで引用して」と頼むと、`quote/card@5.render` に `background` を「白」、`icon` を「セピア」と指定できます。アイコンの加工は引用画像だけに反映します。

漫画を依頼すると、Chat が Typst Skill の `quote` を参照し、発言に合わせてコマ割りや吹き出しを設計します。`typst/document@2.render` で直接描画するため、Quote の編集メニューは付きません。

### Quote の履歴を振り返る

Quote 0.6.0 から、画像に載せた本文、発言者の表示名・ユーザー名・Discord ID、投稿 ID、引用時刻をチャンネルごとに直近100枚分保存します。会話は発言順にまとめて1件です。画像やアイコンは履歴に保存しません。記録は再起動後も残り、元の投稿の編集や削除、再描画では変わりません。更新前の画像は取り込みません。

- `/quote-history list` は最新の1件を本人だけに表示します。`keyword` は本文の部分一致、`author` は発言者、`page` は絞り込み後の新しい順の番号です。両条件は同じ発言に適用します。
- Chat の「任意 API」で `quote/history@1.list` を許可すると「前に引用した、そらさんが青空の話をしていた会話を探して」のように頼めます。描画の許可と履歴の参照は個別に設定します。検索結果は推論先に送られます。1回に会話を分割せず最大5件を返し、続きは `next_offset` を `offset` に渡して取得します。
- `/quote-history clear confirm:true` はチャンネルを管理できる人だけが使えます。今のチャンネルの引用履歴をすべて消去します。投稿済みの画像と Chat 自体の会話履歴は残ります。

Chat 経由では最終回答に選ばれた Quote だけを記録します。個人用の質問から生成しても、引用元の発言はチャンネルの履歴に残ります。依頼文や質問者の情報は保存しません。Typst による独自の組版は対象外です。サーバーへの導入時は、元の投稿が消えた後の保存と、履歴を読める人の範囲を参加者に案内してください。

### スキルを提供する

[Typst Skill](../plugins/typst-skill/src/lib.rs) は、ほかのプラグインと同じ `discoverable` API を使います。Chat に見せる説明には、いつ使うかと選べるトピックを書きます。呼び出されたときだけ、選んだトピックの手順・原稿例・確認点を返します。例えば `{"topic":"quote"}` は引用の組み方、`{"topic":"fonts"}` は書体選びを案内します。ガイドの参照だけでは、Discord の投稿や添付の読み取り、描画 API の実行は許可されません。

Chat は画像に `image1`、その他のファイルに `file1` などのラベルを割り当てます。画像は推論先に送信し、一般ファイルは名前・形式・サイズとラベルを提示します。ツールがファイルを読み、その内容や描画結果を推論先に返すことがあります。再利用できるのはその質問の処理中だけです。提供元を更新した場合は任意 API を再許可してください。
