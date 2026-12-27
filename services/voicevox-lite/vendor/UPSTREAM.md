## Vendored upstream sources

- `voicevox_core` is based on VOICEVOX/voicevox_core commit `8b5d850fd8b2bd9f52ccefa882be12ebaf400552`.
- `ort` is based on pykeio/ort commit `94417081c47f47f5a7d6a92ce94bb38fda10019f`.

The local changes change `ort::Session::{run, run_with_options, run_async}` to use shared references and remove the per-session mutex in the VOICEVOX CORE ONNX Runtime backend. ONNX Runtime supports concurrent `Run` calls on the same session; providers without that capability serialize inside ONNX Runtime. The HTTP engine bounds concurrent requests with `--max-concurrent-inference` (default: 2). This shares model sessions without duplicating VVMs or Synthesizers.
