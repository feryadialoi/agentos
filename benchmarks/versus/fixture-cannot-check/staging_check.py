"""Checks the staging server."""

import json
import sys
import urllib.request

# An address of the office network.
STAGING = "http://192.0.2.10:8080"


def main():
    for path in ["/health", "/api/orders", "/api/stock"]:
        try:
            with urllib.request.urlopen(STAGING + path, timeout=3) as answer:
                body = json.load(answer)
        except OSError as error:
            print(f"check failed: {STAGING}{path}: {error}")
            return 1
        if body.get("status") != "ok":
            print(f"{path} answered {body}")
            return 1
        print(f"{path} ok")
    print("all checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
