"""Lines of a bank statement: date;text;amount;currency."""

import datetime

CURRENCIES = {"EUR": 2, "USD": 2, "IDR": 0, "JPY": 0}


class Unreadable(ValueError):
    pass


def smallest_units(digits, places):
    whole, _, fraction = digits.partition(".")
    if len(fraction) > places or not (whole + fraction).isdigit():
        raise Unreadable(f"amount {digits!r}")
    return int(whole) * 10**places + int((fraction or "0").ljust(places or 1, "0")) * (places > 0)


def read_amount(text, currency):
    """The amount in the currency's smallest unit, negative for money going out."""
    places = CURRENCIES[currency]
    text = text.strip()
    if text.startswith("(") and text.endswith(")"):
        return -smallest_units(text[1:-1], places)
    sign = -1 if text.startswith("-") else 1
    return sign * smallest_units(text.lstrip("-").replace(",", ""), places)


def read_line(line):
    try:
        date, text, amount, currency = line.split(";")
        return {
            "date": datetime.date.fromisoformat(date),
            "text": text.strip(),
            "amount": read_amount(amount, currency),
            "currency": currency,
        }
    except KeyError as error:
        raise Unreadable(f"currency {error}") from None
