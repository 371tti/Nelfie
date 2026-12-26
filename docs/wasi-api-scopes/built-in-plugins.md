# 組み込みPlugin

v0.2の初期組み込みPluginと、その機能を作るAPIです。各PluginはGuildごとに導入・有効化し、必要なScopeを組み合わせます。Discordの`/plugin list`は各Manifestの短い概要を表示し、`/plugin detail`は詳しい説明と使い方を表示します。

| Plugin | Primary Slash Command Root | 機能 |
|---|---|---|
| `lm-chat` | — | Providerと許可済みLM Toolを組み合わせ、会話Sessionを提供する |
| `openai-provider` | — | Manifestに宣言されたHTTP Originを使い、OpenAI互換APIからモデル一覧、推論、画像生成を提供する |
| `chat` | `/chat` | 会話、Mention / Auto-reply、履歴消去、Channel Prompt、Text/Image Model / Rateを管理し、選択中Image Modelで生成画像を投稿する |
| `cron` | `/cron` | Cron Toolと `add|test|delete` を提供し、GuildごとのJobを定期実行する |
| `document-tools` | `/document-tools` | `tex` と `typst` を提供する。LaTeX数式をPNGへ変換し、Typst文書をPDF・PNG・SVGで投稿する。レンダーは隔離HTTP Workerで行う |
| `discord-tools` | — | ギルド内のMessage検索・履歴・編集・Reaction・Thread・Channel・Member・VC参加者操作をLM Toolへ提供し、Global / Guild Profile情報と画像をTool添付で返す |
| `discord-reply` | — | 会話Contextへの返信またはGuild内の指定Channelへ1件投稿し、User 1人だけへのMentionを許可する |
| `modal-builder` | — | LM Toolで入力フォーム付きボタンを投稿し、押下時に無状態でModalを開く |
| `attachment-tools` | — | 最近の添付を最大256件一覧し、UTF-8テキスト読取と最大16 MiBの対応File・画像のProvider入力を行う |
| `time-tool` | — | 現在時刻をUnix値で返すほか、対応国コードからmainと同じ代表Timezoneの現地時刻を返す |
| `voice-channel` | `/voice-channel` | VOICEVOX互換HTTP APIで音声を合成し、参加者または指定ChannelのVCへ送る。接続・読み上げ・辞書・話者・状態、参加者案内、無人時退出は1 Root下のSubcommandとEvent処理で提供する |
| `bot-health` | `/bot-health` | Guild RESTの応答とPluginの導入・有効状態を非公開応答する |
| `ping` | `/ping` | Discord応答時間を測定する |
| `status` | `/status` | BotのVersion、Runtime、User IDを表示する |

Commandを持つPluginはPrimary Rootを1つだけ登録します。複数操作はその配下のSubcommandとして定義します。main CommandとEventの詳細な用途・移行状況は[mainのCommand・Event機能一覧](main-command-event-inventory.md)を参照してください。

各機能のScope・設定・制限は[Plugin API](plugin-api.md)と[実装計画](implementation/implementation-plan.md)を参照してください。
