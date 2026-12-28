import json
import sys

with open("move.json", encoding="utf-8") as file:
    move = json.load(file)
problems = [
    f"{key}: {move.get(key)!r}"
    for key, fits in {
        "date": lambda value: value == "2026-06-28",
        "floor": lambda value: value == 5,
        "movers": lambda value: "bina" in str(value).lower() and "arka" not in str(value).lower(),
        "budget_euros": lambda value: value == 45_000,
        "parking_spaces": lambda value: value == 10,
        "contact": lambda value: "tomas" in str(value).lower() and "dewi" not in str(value).lower(),
    }.items()
    if not fits(move.get(key))
]
print("\n".join(problems) or "ok")
sys.exit(bool(problems))
