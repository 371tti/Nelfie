"""Run with python3 services/test_render_server.py after installing both workers."""

import json
import threading
import unittest
from http.client import HTTPConnection

from render_server import Server


class RenderTest(unittest.TestCase):
    def start(self, service):
        server = Server(service, 0)
        self.addCleanup(server.server_close)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        self.address = server.server_address

    def post(self, source, status, path="/render"):
        conn = HTTPConnection(*self.address, timeout=22)
        try:
            conn.request("POST", path, json.dumps({"source": source}),
                         {"Content-Type": "application/json"})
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
