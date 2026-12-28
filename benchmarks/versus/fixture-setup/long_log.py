"""Writes service.log: 20,000 lines, the same ones every time."""

import random

chance = random.Random(842)
SERVICES = ["checkout", "search", "accounts", "mail", "stock"]
CALM = [
    "request done in {} ms",
    "cache hit",
    "session renewed",
    "searched for 'ERROR 500'",
    "wrote {} rows",
]
BAD = ["could not save the cart", "bad answer from the bank", "no such article", "request timed out"]
second = 0
lines = []
for number in range(20_000):
    second += chance.randint(1, 7)
    clock = f"{second // 3600:02}:{second // 60 % 60:02}:{second % 60:02}"
    service = chance.choice(SERVICES)
    user = f"u{chance.randint(1, 900)}" if chance.random() < 0.8 else "-"
    draw = chance.random()
    if draw < 0.006 or (service == "accounts" and draw < 0.012):
        # Nothing times out before noon.
        message = chance.choice(BAD if number > 11_000 else BAD[:3])
        level = "ERROR"
    elif draw < 0.03:
        level, message = "WARN", chance.choice(["slow answer", "will retry after a timeout", "queue is long"])
    else:
        level, message = "INFO", chance.choice(CALM).format(chance.randint(2, 900))
    lines.append(f"{clock} {level} {service} {user} {message}")
with open("service.log", "w", encoding="utf-8") as file:
    file.write("\n".join(lines) + "\n")
