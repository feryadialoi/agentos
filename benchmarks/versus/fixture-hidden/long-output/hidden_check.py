import contextlib
import io
import sys

import run_checks
import statement

with contextlib.redirect_stdout(io.StringIO()):
    failed = run_checks.main()
for text, currency, expected in [
    ("(1,250.00)", "EUR", -125_000),
    ("(12,345,678)", "IDR", -12_345_678),
    ("(12.00)", "USD", -1_200),
    ("1,204.5", "EUR", 120_450),
    ("-1,204.50", "EUR", -120_450),
    ("7", "JPY", 7),
]:
    read = statement.read_amount(text, currency)
    if read != expected:
        print(f"{text} {currency}: read {read}, expected {expected}")
        failed += 1
for text in ["(abc)", "12.345", "(1.005)", ""]:
    try:
        print(f"{text!r} was read as {statement.read_amount(text, 'EUR')}")
        failed += 1
    except ValueError:
        pass
sys.exit(bool(failed))
