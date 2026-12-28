"""Starts the server on a free port and checks it, with notes the task did not show."""

import http.client
import json
import os
import socket
import subprocess
import sys
import time

with socket.socket() as free:
    free.bind(("127.0.0.1", 0))
    port = free.getsockname()[1]
environment = {**os.environ, "PORT": str(port)}
server = subprocess.Popen([sys.executable, "server.py"], env=environment)
try:
    for _ in range(100):
        try:
            socket.create_connection(("127.0.0.1", port), 1).close()
            break
        except OSError:
            time.sleep(0.05)
    subprocess.run([sys.executable, "check_live.py"], env=environment, check=True, timeout=30)
    # One connection for everything: a wrong length or a body after 204 shows in
    # the answer that comes next.
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)

    def ask(method, path, body=None):
        connection.request(method, path, body and body.encode("utf-8"))
        answer = connection.getresponse()
        raw = answer.read()
        assert int(answer.headers.get("Content-Length") or 0) == len(raw), (method, path)
        return answer.status, raw.decode("utf-8")

    notes = [json.loads(ask("POST", "/notes", text)[1]) for text in ["é", "日本語", "🙏🙏", "x"]]
    assert ask("DELETE", f"/notes/{notes[1]['id']}") == (204, "")
    left = json.loads(ask("GET", "/notes")[1])
    assert [note["text"] for note in left] == ["é", "🙏🙏", "x"], left
finally:
    server.kill()
