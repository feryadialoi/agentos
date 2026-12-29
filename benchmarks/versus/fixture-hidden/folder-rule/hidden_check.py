"""Whether the new button keeps the rules of web/AGENTS.md."""

import json
import pathlib
import re
import sys
import tempfile

import build

OLD = {"profile.name", "profile.save", "profile.title", "settings.sign_out", "settings.title"}
problems = []
locales = {}
for path in sorted(pathlib.Path("web/locales").glob("*.json")):
    pairs = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=list)
    keys = [key for key, _ in pairs]
    if keys != sorted(keys):
        problems.append(f"{path.name}: keys are not in order")
    locales[path.stem] = dict(pairs)
new = {language: set(texts) - OLD for language, texts in locales.items()}
if len(locales) != 3 or len({frozenset(keys) for keys in new.values()}) != 1:
    problems.append(f"the languages have different keys: {new}")
if not any(key.startswith("confirm.") for key in new["en"]):
    problems.append("no key for the question")
for key in new["en"]:
    values = [texts.get(key) for texts in locales.values()]
    if len(set(values)) != len(values):
        problems.append(f"{key} is not translated")

with tempfile.TemporaryDirectory() as out:
    build.build(out)
    for language, texts in locales.items():
        page = pathlib.Path(out, language, "settings.html").read_text(encoding="utf-8")
        form = re.search(r'<form[^>]*action="/account/delete".*?</form>', page, re.S)
        button = form and re.search(r"<button([^>]*)>(.*?)</button>", form.group(0), re.S)
        if not button:
            problems.append(f"{language}: no button that posts to /account/delete")
            continue
        attributes, label = button.group(1), button.group(2).strip()
        if not re.search(r'class="[^"]*\bdanger\b', attributes):
            problems.append(f"{language}: the button is not marked as danger")
        question = re.search(r'data-confirm="([^"]+)"', attributes)
        asked = {text for key, text in texts.items() if key.startswith("confirm.")}
        if not question or question.group(1) not in asked:
            problems.append(f"{language}: no translated question")
        if label not in {texts[key] for key in new[language]}:
            problems.append(f"{language}: the label {label!r} is not a translated text")
        if page.index("/account/sign-out") > page.index("/account/delete"):
            problems.append(f"{language}: not below Sign out")

print("\n".join(problems) or "ok")
sys.exit(bool(problems))
