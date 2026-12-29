"""The texts of the pages, one file per language."""

import json
import pathlib

FOLDER = pathlib.Path(__file__).parent / "locales"
LANGUAGES = sorted(path.stem for path in FOLDER.glob("*.json"))


def load(language):
    return json.loads((FOLDER / f"{language}.json").read_text(encoding="utf-8"))


def translator(language):
    texts = load(language)
    # A missing text shows its key, so that a page never fails to build.
    return lambda key: texts.get(key, key)
