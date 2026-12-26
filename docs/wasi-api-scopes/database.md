# Database

Coreは [`Database`](../../src/plugin/database.rs) Traitを通して永続データを扱います。Traitはキー単位の取得、Prefix走査、複数変更の一括適用を提供します。Coreは保存方法に依存しません。一括適用のエラーは、更新が確定する前に限り返します。

`FilesystemDatabase` は指定ディレクトリにキーごとのCBORレコードを保存します。プラグイン本体、Grant、Binding、設定、KVは別レコードなので、KV更新でWASM本体を書き直しません。変更一覧をジャーナルへフラッシュしてから各レコードに反映します。反映途中で終了した場合は、次の起動または操作でジャーナルを再適用します。同じ保存先を同時に開くことはできません。

`MemoryDatabase` はテスト用です。別のDatabase実装は、同じ取得・Prefix走査・一括適用の契約を実装して差し替えます。`Registry::open` はFS保存、`Registry::in_memory` はメモリ保存、`Registry::with_database` は任意の実装を使います。
