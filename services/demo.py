"""Run the official API integration locally, with real workers and no Discord token."""
import argparse
import hashlib
import http.cookiejar
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
import tempfile
import time
import tomllib
import urllib.error
import urllib.request

BOT = "http://127.0.0.1:8083"
REGISTRY = "http://127.0.0.1:8081"
GATEWAY = "http://127.0.0.1:8082"
WORKERS = dict(VOICEVOX_URL="http://127.0.0.1:50021", TYPST_URL="http://127.0.0.1:50022",
               TEX_URL="http://127.0.0.1:50023")
BINARY = Path("target/debug/nelfie")
PACKAGES = ("voicevox", "voice-channel", "typst", "tex", "ping", "dice", "time-tool")
GRANTS = {"voicevox": ["official.voice.speakers", "official.voice.synthesize"],
          "voice-channel": ["voicevox/speech@1.speakers", "voicevox/speech@1.synthesize",
                            "user.settings", "storage.channel", "discord.voice", "discord.voice.announcements", "discord.messages.read"],
          "typst": ["discord.files", "official.typst.render", "official.typst.pdf"], "tex": ["official.tex.render"], "ping": [],
          "dice": [], "time-tool": []}


def exercise(login, output, check):
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}),
                                        urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
    client.open(login, timeout=5).close()
    base = BOT + "/api/guilds/42"

    def post(path, **values):
        with client.open(base, timeout=5) as result:
            revision = json.load(result)["revision"]
        request = urllib.request.Request(base + path, json.dumps(values).encode(), {
            "X-Nelfie": "1", "Content-Type": "application/json", "If-Match": f'"{revision}"'})
        try:
            return client.open(request, timeout=45)
        except urllib.error.HTTPError as error:
            raise RuntimeError(f"{path} {error.code} {error.read().decode()}") from None

    with client.open(BOT + "/api/registry", timeout=10) as result:
        catalog = {item["id"]: item for item in json.load(result)}
        for plugin in PACKAGES:
            item = catalog[plugin]
            providers = {"voicevox/speech@1": "voicevox"} if plugin == "voice-channel" else {}
            post("/install", **{k: item[k] for k in ("id", "version", "digest", "publisher")},
                 grants=GRANTS[plugin], providers=providers).close()
            post(f"/plugins/{plugin}/enable").close()

    if check:
        def install_chat_package(name, grants, providers):
            item = catalog[name]
            post("/install", **{k: item[k] for k in ("id", "version", "digest", "publisher")},
                 grants=grants, providers=providers).close()

        install_chat_package("openai-provider", ["http.openai.responses"], {})
        post("/plugins/openai-provider/settings",
             values={"api_key": "test-only-secret", "models": "example-small, example-medium"}).close()
        post("/plugins/openai-provider/enable").close()
        install_chat_package("chat", ["discord.mentions", "discord.messages.history", "discord.files", "files.exchange", "discord.context", "discord.attachments.urls", "discord.progress", "discord.typing", "api.optional", "storage.personal", "storage.channel", "user.settings",
                                      "openai-provider/text@4.models", "openai-provider/text@4.generate"],
                             {"openai-provider/text@4": "openai-provider"})
        post("/plugins/chat/enable").close()
        tools = {"typst/document@2.render", "tex/math@1.render", "dice/random@1.roll", "dice/random@1.roll-many", "time-tool/time@1.current-time",
                 "voice-channel/voice@1.speakers", "voicevox/speech@1.synthesize"}
        post("/plugins/chat/apis", values={name: catalog[name.split("/")[0]]["digest"] for name in tools}).close()
        with client.open(base, timeout=5) as result:
            chat = next(p for p in json.load(result)["plugins"] if p["id"] == "chat")
            assert set(chat["available_apis"]) == set(chat["api_grants"]) == tools
        with post("/complete", command="chat ask", focused="tool", arguments={"tool": "typst"}) as res:
            assert json.load(res) == [["typst/document@2.render", "typst/document@2.render"]]
        print("OK chat tools", sorted(tools))
        with post("/complete", command="chat model set", focused="model", arguments={"model": "medium"}) as res:
            assert json.load(res) == [["example-medium", "example-medium"]]
        with post("/run", command="chat status", arguments={}) as res:
            assert "example-small" in json.load(res)["content"]
        print("OK /chat status, /chat model set")

    with post("/complete", command="vc speaker", focused="style",
              arguments={"speaker": "ずんだもん", "style": "あま"}) as options:
        choices = json.load(options)
        assert ["あまあま", "あまあま"] in choices, choices
        print("OK /vc speaker", choices[0][0])

    with post("/run", command="speakers", arguments={"name": "ずんだもん"}) as speakers:
        text = json.load(speakers)["content"]
        assert "ずんだもん" in text, text
        print("OK /speakers", text.splitlines()[0])

    output.mkdir(parents=True, exist_ok=True)
    for name, arguments, filename, mime, signature in [
        ("speak", {"text": "こんにちは。ネルフィーの音声合成テストです。", "speaker": "1"},
         "voice.wav", "audio/wav", b"RIFF"),
        ("typst", {"source": '= Nelfie\n\n日本語と数式のテスト。\n\n$ sum_(k=1)^n k = (n(n+1))/2 $'},
         "document.png", "image/png", b"\x89PNG\r\n\x1a\n"),
        ("typst", {"source": '= Nelfie\n\n日本語と数式のテスト。\n\n$ sum_(k=1)^n k = (n(n+1))/2 $', "format": "pdf"},
         "document.pdf", "application/pdf", b"%PDF-"),
        ("tex", {"source": r"\int_0^1 x^2\,dx = \frac{1}{3}"}, "formula.png", "image/png", b"\x89PNG\r\n\x1a\n"),
    ]:
        with post("/run", command=name, arguments=arguments) as response:
            data = response.read()
            assert response.headers.get_content_type() == mime
            assert response.headers.get_filename() == filename
            assert data.startswith(signature)
            (output / filename).write_bytes(data)
            print(f"OK /{name} {output / filename} ({len(data)} bytes)")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--voice-data", type=Path, help="start all three workers using this prepared Lite data directory")
    parser.add_argument("--check", action="store_true", help="exit after integration checks")
    parser.add_argument("--output", type=Path, default=Path("target/official-demo"))
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    processes = []
    key = secrets.token_hex(32)
    publish = secrets.token_hex(32)

    def start(server, *command, **env):
        child = subprocess.Popen(
            [BINARY.with_name("nelfie-" + server), "--config", root / f"{server}.toml", *command],
            env=env, stderr=subprocess.PIPE, text=True,
        )
        processes.append(child)
        return child

    def wait_for(child, url, headers=None, attempts=200):
        for _ in range(attempts):
            if child.poll() is not None:
                raise RuntimeError(child.stderr.read() if child.stderr else f"Service stopped at {url}")
            try:
                with urllib.request.urlopen(urllib.request.Request(url, headers=headers or {}), timeout=2) as res:
                    return res.read()
            except urllib.error.URLError:
                time.sleep(.1)
        raise TimeoutError(url)

    with tempfile.TemporaryDirectory(dir="target") as tmp:
        root = Path(tmp)
        try:
            if args.voice_data:
                lite = subprocess.Popen([
                    "services/voicevox-lite/target/debug/voicevox-engine-lite-http", "--host", "127.0.0.1",
                    "--data-dir", args.voice_data.resolve(), "--cpu-threads", "3", "--max-concurrent-inference", "2",
                ], env={"PATH": os.environ["PATH"], "RUST_LOG": "warn"})
                processes.append(lite)
                for worker in ("tex", "typst"):
                    child = subprocess.Popen([
                        f"services/render/target/debug/nelfie-{worker}", "--config", root / f"{worker}.toml",
                    ], env={})
                    processes.append(child)
                    wait_for(child, WORKERS[worker.upper() + "_URL"] + "/health")
                wait_for(lite, WORKERS["VOICEVOX_URL"] + "/speakers", attempts=1800)
            registry = start("registry", "--data", root / "registry",
                             NELFIE_REGISTRY_PUBLISHERS=json.dumps({"nelfie": publish}))
            wait_for(registry, REGISTRY + "/v1/packages")
            host = start("official", NELFIE_OFFICIAL_TOKEN=key, **WORKERS)
            wait_for(host, GATEWAY + "/v1/operations", {"Authorization": "Bearer " + key})
            approvals = []
            for name in (*PACKAGES, "openai-provider", "chat"):
                project = Path("plugins") / name
                version = tomllib.loads((project / "Cargo.toml").read_text())["package"]["version"]
                zip_path = project / "dist" / f"{name}-{version}.zip"
                digest = hashlib.sha256(zip_path.read_bytes()).hexdigest()
                subprocess.run([BINARY, "publish", zip_path, "--registry", REGISTRY, "--github", "https://github.com/371tti/Nelfie"], check=True,
                               env={"NELFIE_PUBLISH_TOKEN": publish})
                approvals.append(dict(registry=REGISTRY + "/", publisher="nelfie", digest=digest))
            approved = root / "approvals.json"
            approved.write_text(json.dumps(approvals))
            bot = start("bot", "--addr", BOT[7:], "--guild", "42", "--data", root / "bot",
                        "--registry", REGISTRY, "--official-api", GATEWAY, "--approvals", approved,
                        NELFIE_OFFICIAL_TOKEN=key)
            line = bot.stderr.readline()
            if line.startswith("設定ファイルを作成しました"):
                line = bot.stderr.readline()
            login = line.strip().split()[-1]
            if not login.startswith(BOT + "/auth/login?key="):
                raise RuntimeError(line)
            exercise(login, args.output, args.check)
            if not args.check:
                print("ローカルログイン URL（共有禁止）", login, flush=True)
                for line in bot.stderr:
                    print(line, end="", flush=True)
        except KeyboardInterrupt:
            if args.check:
                raise
        finally:
            for child in reversed(processes):
                child.terminate()
                child.wait()


if __name__ == "__main__":
    main()
