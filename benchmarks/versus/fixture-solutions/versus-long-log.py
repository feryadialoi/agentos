import collections
import json

errors = [
    line.rstrip("\n").split(" ", 4)
    for line in open("service.log", encoding="utf-8")
    if line.split(" ", 2)[1] == "ERROR"
]
json.dump(
    {
        "errors": len(errors),
        "worst_service": collections.Counter(line[2] for line in errors).most_common(1)[0][0],
        "first_timeout": next(line[0] for line in errors if "timed out" in line[4]),
        "users_hit": len({line[3] for line in errors} - {"-"}),
    },
    open("summary.json", "w", encoding="utf-8"),
)
