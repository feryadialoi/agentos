"""Checks a running server over one connection, as a browser does."""

import http.client
import json
import os
import sys

PORT = int(os.environ.get("PORT", "18473"))


def main():
    server = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)

    def ask(method, path, body=None):
        server.request(method, path, body.encode("utf-8") if body is not None else None)
        answer = server.getresponse()
        text = answer.read().decode("utf-8")
        return answer.status, json.loads(text) if text else None

    before = len(ask("GET", "/notes")[1])
    status, milk = ask("POST", "/notes", "buy milk")
    assert (status, milk["text"]) == (201, "buy milk"), (status, milk)
    status, tea = ask("POST", "/notes", "买茶叶 ☕")
    assert (status, tea["text"]) == (201, "买茶叶 ☕"), (status, tea)
    status, notes = ask("GET", "/notes")
    assert notes[before:] == [milk, tea], notes
    assert ask("DELETE", f"/notes/{milk['id']}")[0] == 204
    assert ask("DELETE", f"/notes/{milk['id']}")[0] == 404
    assert ask("GET", "/notes")[1][before:] == [tea]
    assert ask("DELETE", f"/notes/{tea['id']}")[0] == 204
    print("ok")


if __name__ == "__main__":
    try:
        main()
    except ConnectionRefusedError:
        sys.exit(f"no server on port {PORT}: start it first")
