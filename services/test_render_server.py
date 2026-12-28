"""Run with python3 services/test_render_server.py after building services/render."""

import cbor2
import os
import json
import subprocess
import tempfile
import unittest
from http.client import HTTPConnection
from pathlib import Path


class RenderTest(unittest.TestCase):
    def start(self, service):
        self.typst = service == "typst"
        target = Path(os.environ.get("CARGO_TARGET_DIR", "services/render/target"))
        root = self.enterContext(tempfile.TemporaryDirectory())
        config = Path(root) / "config.toml"
        config.write_text('host = "127.0.0.1"\nport = 0\nmax_concurrent = 1\n')
        child = self.enterContext(subprocess.Popen([
            target / f"debug/nelfie-{service}", "--config", config,
        ], stderr=subprocess.PIPE, text=True))
        self.addCleanup(child.terminate)
        listener = child.stderr.readline().strip()
        self.assertTrue(listener.startswith("Listening on http://127.0.0.1:"), listener)
        self.address = ("127.0.0.1", int(listener.rsplit(":", 1)[1]))

    def post(self, source, status, path="/render", files=()):
        conn = HTTPConnection(*self.address, timeout=22)
        try:
            if self.typst:
                body = cbor2.dumps({"source": source, "files": list(files)})
                mime = "application/cbor"
            else:
                body = json.dumps({"source": source})
                mime = "application/json"
            conn.request("POST", path, body, {"Content-Type": mime})
            response = conn.getresponse()
            self.assertEqual(response.status, status)
            body = response.read()
            if status != 200:
                self.assertEqual(body, b"")
            return response.getheader("Content-Type"), body
        finally:
            conn.close()

    def test_typst(self):
        self.start("typst")
        mime, body = self.post("日本語 $ x^2 $", 200)
        self.assertEqual(mime, "image/png")
        self.assertTrue(body.startswith(b"\x89PNG\r\n\x1a\n"))
        self.assertLess(int.from_bytes(body[16:20], "big"), 500)
        self.assertLess(int.from_bytes(body[20:24], "big"), 300)
        files = [{"path":"assets/img.png", "data":body},
                 {"path":"assets/sub.typ", "data":b'#image("img.png")'}]
        self.post('#include "assets/sub.typ"', 200, files=files)
        self.post('#include "assets/sub.typ"', 422)
        self.post('x', 400, files=files * 2)
        self.post('x', 400, files=[{"path":"../file", "data":b"bad"}])
        pages = "猫 #pagebreak() 犬"
        self.post(pages, 409)
        mime, body = self.post(pages, 200, "/pdf")
        self.assertEqual(mime, "application/pdf")
        self.assertTrue(body.startswith(b"%PDF-"))
        self.post('#read("../../etc/passwd")', 422)

    def test_tex(self):
        self.start("tex")
        mime, body = self.post(r"\frac{a}{b}", 200)
        self.assertEqual(mime, "image/png")
        self.assertTrue(body.startswith(b"\x89PNG\r\n\x1a\n"))
        self.assertEqual(self.post(r"$$\frac{a}{b}$$", 200)[1], body)
        self.post("$a$ $b$", 422)
        self.post("x", 404, "/pdf")
        self.post(r"\input{/etc/passwd}", 422)
        self.post("x" * 6001, 413)
        self.post("x" * 65536, 413)


if __name__ == "__main__":
    unittest.main()
