"""Writes every page in every language to out/."""

import pathlib

from web import texts
from web.pages import profile, settings

PAGES = {"profile": profile.render, "settings": settings.render}


def build(out="out"):
    for language in texts.LANGUAGES:
        for name, render in PAGES.items():
            path = pathlib.Path(out, language, f"{name}.html")
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(render(texts.translator(language)), encoding="utf-8")


if __name__ == "__main__":
    build()
    print("built")
