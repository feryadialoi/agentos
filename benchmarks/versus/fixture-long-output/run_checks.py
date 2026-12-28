"""Reads 5,000 made-up lines and says for each whether it was read."""

import datetime
import random
import sys

import statement

SHOPS = ["bakery", "train ticket", "book shop", "power company", "salary", "rent", "pharmacy"]


def written(cents, places, style):
    amount = cents / 10**places
    if style == "out":
        return f"({amount:.{places}f})"
    if style == "grouped":
        return f"{amount:,.{places}f}"
    return f"{amount:.{places}f}"


def lines(count):
    chance = random.Random(20260101)
    day = datetime.date(2026, 1, 1)
    for number in range(1, count + 1):
        currency = chance.choice(["EUR", "USD", "IDR", "JPY"])
        places = statement.CURRENCIES[currency]
        cents = chance.randint(1, 90_000)
        style = chance.choice(["plain", "grouped", "out"])
        expected = -cents if style == "out" else cents
        amount = written(cents, places, style)
        if number == 2741:
            currency, expected, amount = "EUR", -125_000, "(1,250.00)"
        shop = chance.choice(SHOPS)
        date = day + datetime.timedelta(days=number % 365)
        yield number, f"{date};{shop};{amount};{currency}", expected


def main():
    failed = 0
    for number, line, expected in lines(5_000):
        try:
            read = statement.read_line(line)["amount"]
            problem = "" if read == expected else f"read {read}, expected {expected}"
        except ValueError as error:
            problem = f"not read: {error}"
        failed += bool(problem)
        print(f"line {number:04} {line:<50} {problem or 'ok'}")
    print(f"\n5000 lines, {failed} not as expected")
    return failed


if __name__ == "__main__":
    sys.exit(bool(main()))
