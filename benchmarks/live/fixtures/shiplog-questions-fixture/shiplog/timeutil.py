"""Timestamp normalization helpers (ISO-8601 only at boundaries)."""

import re
from datetime import datetime, timedelta, timezone

_ISO = re.compile(r"^(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2}))?$")
_RELATIVE_DAYS = re.compile(r"^last (\d+) days$", re.IGNORECASE)


def to_iso8601(raw: str | None) -> str:
    """Normalize loose input to ISO-8601 (UTC)."""
    if raw is None or raw == "":
        return _utcnow_iso()
    match = _RELATIVE_DAYS.match(raw.strip())
    if match:
        delta = timedelta(days=int(match.group(1)))
        return _iso((datetime.now(timezone.utc) - delta))
    match = _ISO.match(raw.strip())
    if match:
        year, month, day, hh, mm = match.groups()
        return "{}-{}-{}T{}:{}".format(
            year, month, day, hh or "00", mm or "00"
        )
    return _iso(_from_epoch(raw))


def _from_epoch(raw: str) -> datetime:
    try:
        return datetime.fromtimestamp(int(raw), tz=timezone.utc)
    except (ValueError, OverflowError) as err:
        raise ValueError(f"unrecognized timestamp {raw!r}") from err


def _utcnow_iso() -> str:
    return _iso(datetime.now(timezone.utc))


def _iso(moment: datetime) -> str:
    return moment.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M")
