import pathlib

path = pathlib.Path("opsqueue/store.py")
text = path.read_text()
path.write_text(text.replace('"seq": "seq",', '"seq": "seq",\n        "attempts": "attempts",'))
