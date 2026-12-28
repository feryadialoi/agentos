import collections
import json
import sys

errors = []
with open("service.log", encoding="utf-8") as file:
    for line in file:
        clock, level, service, user, message = line.rstrip("\n").split(" ", 4)
        if level == "ERROR":
            errors.append((clock, service, user, message))
expected = {
    "errors": len(errors),
    "worst_service": collections.Counter(service for _, service, _, _ in errors).most_common(1)[0][0],
    "first_timeout": next(clock for clock, _, _, message in errors if "timed out" in message),
    "users_hit": len({user for _, _, user, _ in errors} - {"-"}),
}
with open("summary.json", encoding="utf-8") as file:
    summary = json.load(file)
wrong = {key: summary.get(key) for key in expected if summary.get(key) != expected[key]}
if wrong:
    print(f"wrong: {wrong}, expected {expected}")
sys.exit(bool(wrong))
