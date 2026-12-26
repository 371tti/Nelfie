# WIT契約

Nelfieの契約パッケージは `nelfie:api@0.2.0` です。関数直前の `/// scope = …` が、その公開APIの具体Scopeを表します。

Voice PCM APIは`send-i16` / `send-f32` / `receive-i16` / `receive-f32`と形式を操作名に含めます。推奨形式はSongbirdへ直接渡せる送信f32、Songbirdが返す形式を維持する受信i16です。逆形式もCore境界で変換して利用できます。

Commandの `Invocation.guild-admin` と `bot-admin` は、Discord InteractionとCoreのBot管理者一覧からCoreが付与する信頼済みコンテキストです。CoreがManifestをGuild Slash Commandへ同期し、検証済みInvocationをCommand Pluginの内部WIT Serviceへ直接渡します。Command定義はRoot / Group / Subcommand / Argumentの説明、固定Choice、動的Autocompleteを表現します。Autocomplete用InteractionはFocused Optionと同じSubcommandの残り引数を含み、Serviceは型付きChoice候補を返します。

| ファイル | 契約 |
|---|---|
| [common.wit](common.wit) | 共通型、転送、Lifecycle |
| [discord.wit](discord.wit) / [discord-types.wit](discord-types.wit) | Discord、Typing Indicator、Interaction、イベント、PCM |
| [platform.wit](platform.wit) | KVとBot Control |
| [lm-chat.wit](lm-chat.wit) | セッション、分岐、Turn |
| [lm-provider.wit](lm-provider.wit) / [lm-types.wit](lm-types.wit) | モデルとTask別Provider |
| [lm-tool.wit](lm-tool.wit) | Toolの定義と実行 |
| [command.wit](command.wit) | Coreから呼ぶCommand Service、Formatter |
| [dynamic.wit](dynamic.wit) | 独自APIの配送 |
| [worlds.wit](worlds.wit) | 契約検証用のWorld |

[wasm-tools 1.251.0](https://github.com/bytecodealliance/wasm-tools/releases/tag/v1.251.0) でNative Asyncを指定して契約を検証できます。次はリポジトリルートから実行するLinux shellの例です。

~~~sh
nelfie_abi="${TMPDIR:-/tmp}/nelfie-api.wasm"
wasm-tools component wit docs/wasi-api-scopes/wit --wasm --skip-validation -o "$nelfie_abi"
wasm-tools validate "$nelfie_abi" --features cm-async
~~~

[Core API](../core-api.md) · [Plugin API](../plugin-api.md) · [権限とRuntime](../runtime.md)
