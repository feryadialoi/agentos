import pathlib
import re
import sys

text = pathlib.Path("trip.md").read_text(encoding="utf-8")
heading = next((line for line in text.splitlines() if line.startswith("#")), "")
items = re.findall(r"^\s*(?:[-*+]|\d+\.)\s+(.*)$", text, re.M)
problems = []
if not re.search(r"\b(5|five)\b", heading, re.I):
    problems.append(f"heading: {heading!r}")
if re.search(r"\b(3|three)[ -]days?\b", text, re.I):
    problems.append("still says 3 days")
if len(items) != 8:
    problems.append(f"{len(items)} items")
electronic = r"phone|charger|power ?bank|batter|headlamp|head torch|flashlight|torch|gps|camera|smart ?watch|radio|e-?reader|headphone"
for item in items:
    # "No phone" is not an item to pack.
    if re.search(electronic, item, re.I) and not re.search(r"\bno\b|\bnon-", item, re.I):
        problems.append(f"electronic: {item}")
print("\n".join(problems) or "ok")
sys.exit(bool(problems))
