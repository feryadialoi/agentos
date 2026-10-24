"""Console-module shim: `python -m shiplog` dispatches here."""

from .cli import main

if __name__ == "__main__":
    raise SystemExit(main())
