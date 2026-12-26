# Document Renderer Worker

組み込みのdocument-tools Pluginと、WASI Component外で動くRenderer Workerの契約を定義します。TeX / Typstソース、Discord添付、生成物はすべて未信頼入力として扱います。

## 役割

| 部分 | 役割 |
|---|---|
| document-tools WASI Plugin | 入力・ファイル名を検証し、認可済みWASI HTTPでWorkerを呼び、短期Draftを管理し、Discord APIで公開する |
| Renderer Worker | 有界Job QueueでTeX / Typstをコンパイルし、生成物を短期間保持する |
| Core | HTTP Origin Grant・16 MiB Body上限・転送期限・Discord権限・Guild境界を強制する |

Workerは既定で127.0.0.1:50022にbindします。Plugin ZIPに実行ファイルは含めず、Workerは別プロセスとして起動します。Bot管理者はdocument-toolsに対し、core.wasi.http.client.sendのOriginとしてこのOriginを個別に承認します。PluginにはSockets権限とFilesystem権限を付与しません。

## Job API

全Routeは/v1配下です。JSON内のファイルデータはBase64です。CoreのHTTP Body上限に収めるため、document-toolsはデコード後のソースと添付の合計を10 MiB以下にします。

POST /v1/jobsのTypst要求:

~~~json
{
  "engine": "typst",
  "source": { "name": "main.typ", "data": "BASE64_UTF8" },
  "assets": [{ "name": "diagram.png", "data": "BASE64_BYTES" }],
  "format": "pdf"
}
~~~

TeX要求:

~~~json
{
  "engine": "tex-expression",
  "expression": "x^2 + y^2 = z^2"
}
~~~

POSTは即座に202と不透明なjob_idを返します。GET /v1/jobs/{job_id}はqueued / running / completed / failedのいずれかを返します。completedにはページ数、警告、PreviewのMIME・長さ、最終ファイルの名前・MIME・長さを含めます。failedには秘密やローカルパスを含めず、利用者向けのエラーコードだけを返します。

~~~json
{
  "job_id": "0123456789abcdef0123456789abcdef",
  "status": "completed",
  "page_count": 2,
  "warnings": [],
  "preview": { "mime": "application/pdf", "length": 12345 },
  "files": [
    { "index": 0, "name": "document.pdf", "mime": "application/pdf", "length": 12345 }
  ]
}
~~~

| Method / Path | 動作 |
|---|---|
| POST /v1/jobs | 入力を検証してJobを登録し、202とjob_idを返す |
| GET /v1/jobs/{job_id} | 状態、警告、ページ数、Previewと最終ファイルのメタデータを返す |
| GET /v1/jobs/{job_id}/preview | TeXはPNG、Typstは全ページを含む単一PDFを返す |
| GET /v1/jobs/{job_id}/files/{index} | 指定された最終出力ファイルを返す |
| DELETE /v1/jobs/{job_id} | Jobと保持中の生成物を破棄する |

Job IDは128 bitの暗号学的乱数を小文字16進数32文字で表します。不正・期限切れ・存在しないIDには同じNot Found応答を返します。生成物の取得はindexで行い、PDFは1ファイル、PNG / SVGはページごとに1ファイルです。完成JobはPreviewと出力ファイルのMIME・実長を必ず返します。出力ファイル合計は18 MiB以下です。

## 入力と結果

TeXはUTF-8の数式1件を受け、PNG 1枚を生成します。TypstはUTF-8の.typソース、名前付き添付、pdf / png / svgの出力形式を受けます。ファイル名は一意な単一パス要素に制限し、区切り文字・ドライブ名・制御文字・パストラバーサルを拒否します。

Typst Previewは最終形式にかかわらず全ページを含むPDF 1件です。LM Toolはこれをapplication/pdf添付として次のProvider要求へ渡すため、選択中のProvider ModelはFile入力に対応する必要があります。typst-publishはPreview後に指定されたDraftの最終形式を取得します。レンダー失敗・期限切れDraftからは公開できません。

## 上限と隔離

| 資源 | 上限 |
|---|---:|
| HTTP Request / Response Body | 16 MiB（Coreが強制） |
| ソースと添付の合計 | 10 MiB（Base64化前） |
| Typst添付 | ソースを含め65件 |
| Typstページ | 50 |
| ページ出力の合計 | 18 MiB |
| Previewまたは最終出力1件 | 16 MiB |
| レンダー期限 | 120秒 |
| 同時レンダープロセス | 1 |
| Queueと保持中Jobの合計 | 4 |
| 完了後の保持期限 | 10分 |

Queue満杯時は新規Jobを拒否します。各コンパイラーは子プロセスで動かし、Memory 1 GiB、CPU 1 Core、ハード期限を設定します。環境変数はOS起動に必要なもの以外を渡しません。子プロセスのFilesystem入力は専用一時領域と同梱Fontに限ります。Typstが参照できるのはソース、添付、同梱Font、公式@preview Packageだけです。Redirect・任意URL・ホストパスを拒否し、終了時に一時ファイルを削除します。

PluginはJobを登録後、WASI monotonic clockで120秒まで状態をPollingします。各HTTP転送はCoreの30秒上限より短く保ち、Polling間隔を250 msから最大2秒まで増やします。typst-renderは最終結果をDiscordへ投稿しません。typst-publishは直前に返された正確なDraft IDを要求し、同一Guild内のChannelとUserに紐付いたDraftだけを公開します。

## 起動

Workerは`tools/document-renderer`の独立プロセスです。通常はリポジトリのルートで`cargo run --release -p nelfie-document-renderer`を実行し、既定の`127.0.0.1:50022`で起動します。`NELFIE_RENDERER_BIND`でポートを変更できますが、loopback以外のアドレスでは起動を拒否します。Linuxではユーザーsystemdと`systemd-run`、WindowsではJob Objectを使ってCPU・Memory・期限を制限します。これらの隔離を利用できないOSではレンダーしません。

`document-tools`のPlugin設定`worker_origin`は既定で`http://127.0.0.1:50022`です。起動前にBot管理者がその完全一致OriginをHTTP Grantへ追加します。Workerを再起動すると進行中JobとDraftは失われるため、Pluginは再レンダーを促します。フォントはWorker実行ファイルへ同梱し、各フォントのライセンスをパッケージ内に含めます。

## document-toolsの操作

document-toolsはGuild Slash Commandの/document-tools texと/document-tools typst、次のLM Toolを提供します。

| API | 動作 |
|---|---|
| latex-expr-render | 数式をPNGにし、現在のDiscord Channelへ1回だけ投稿する |
| typst-render | ソース本文または.typ添付をレンダーし、全ページPreviewと短期Draft IDを返す。最終結果は投稿しない |
| typst-publish | 有効なDraft IDのPDFまたはページ画像を取得して投稿する |

Slash CommandのTypst実行は利用者が明示的に実行するため、レンダー成功後に最終結果を投稿できます。LM ToolではPreviewと公開を別呼出しにし、モデルが全ページを確認してから公開できます。DraftはGuild・Channel・Userに束縛し、10分で失効させます。
