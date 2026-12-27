"""Loopback HTTP front end for the isolated Typst and MathText workers."""

import argparse
import json
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SERVICES = {"typst": 50022, "tex": 50023}
MAX_OUTPUT = 16 * 1024 * 1024


def render(directory, source, pdf):
    with tempfile.TemporaryDirectory() as work, tempfile.TemporaryFile() as output:
        result = subprocess.run(
            [
                "/usr/bin/prlimit", "--cpu=12", "--as=1073741824",
                f"--fsize={MAX_OUTPUT}", "--core=0", "--",
                directory / ".venv/bin/python", "-I", directory / "renderer.py",
                *(["--pdf"] if pdf else []),
            ],
            cwd=work,
            env={"HOME": work, "MPLCONFIGDIR": work, "OPENBLAS_NUM_THREADS": "1",
                 "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8"},
            input=source,
            stdout=output,
            stderr=subprocess.DEVNULL,
            timeout=18,
        )
        if output.tell() >= MAX_OUTPUT:
            return 413, b""
        if result.returncode == 3:
            return 409, b""
        if result.returncode:
            return (422 if result.returncode == 1 else 500), b""
        output.seek(0)
        return 200, output.read()


class Server(ThreadingHTTPServer):
    daemon_threads = False

    def __init__(self, service, port):
        self.service = service
        self.directory = Path(__file__).resolve().parent / service
        if not (self.directory / ".venv/bin/python").is_file():
            raise SystemExit(f"Missing virtual environment in {self.directory}")
        self.slots = threading.BoundedSemaphore(2)
        super().__init__(("127.0.0.1", SERVICES[service] if port is None else port), Handler)

    def process_request(self, request, client_address):
        request.settimeout(5)
        if self.slots.acquire(blocking=False):
            super().process_request(request, client_address)
        else:
            try:
                request.sendall(b"HTTP/1.0 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n")
            finally:
                self.shutdown_request(request)

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.slots.release()


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        pdf = self.path == "/pdf" and self.server.service == "typst"
        if self.path != "/render" and not pdf:
            return self.reply(404)
        if self.headers.get_content_type() != "application/json":
            return self.reply(415)
        lengths = self.headers.get_all("Content-Length", [])
        if len(lengths) != 1 or "Transfer-Encoding" in self.headers:
            return self.reply(400)
        try:
            length = int(lengths[0])
            if length <= 0:
                return self.reply(400)
            if length > 65536:
                return self.reply(413)
            body = self.rfile.read(length)
            if len(body) != length:
                return self.reply(400)
            source = json.loads(body.decode("utf-8"))["source"]
            if not isinstance(source, str) or not source.strip():
                return self.reply(400)
            if len(source) > 6000:
                return self.reply(413)
            data = source.encode("utf-8")
        except (KeyError, TypeError, ValueError, RecursionError):
            return self.reply(400)

        try:
            status, output = render(self.server.directory, data, pdf)
        except subprocess.TimeoutExpired:
            return self.reply(504)
        except OSError:
            return self.reply(500)
        self.reply(status, output)

    def reply(self, status, body=b""):
        self.send_response(status)
        if status == 200:
            self.send_header("Content-Type", "application/pdf" if self.path == "/pdf" else "image/png")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("service", choices=SERVICES)
    parser.add_argument("--port", type=int)
    args = parser.parse_args()
    with Server(args.service, args.port) as server:
        server.serve_forever()
