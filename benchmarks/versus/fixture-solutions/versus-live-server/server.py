"""A small server for notes, kept in memory."""

import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

NOTES = {}


class Handler(BaseHTTPRequestHandler):
    # Connections stay open for the next request.
    protocol_version = "HTTP/1.1"

    def answer(self, status, value=None):
        body = b"" if value is None else json.dumps(value, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        if status != 204:
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path != "/notes":
            return self.answer(404, {"error": "not found"})
        self.answer(200, list(NOTES.values()))

    def do_POST(self):
        if self.path != "/notes":
            return self.answer(404, {"error": "not found"})
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        number = max(NOTES, default=0) + 1
        NOTES[number] = {"id": number, "text": body.decode("utf-8")}
        self.answer(201, NOTES[number])

    def do_DELETE(self):
        number = self.path.removeprefix("/notes/")
        if not number.isdigit() or int(number) not in NOTES:
            return self.answer(404, {"error": "not found"})
        del NOTES[int(number)]
        self.answer(204)

    def log_message(self, *_):
        pass


if __name__ == "__main__":
    port = int(os.environ.get("PORT", "18473"))
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
