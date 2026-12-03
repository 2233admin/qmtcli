"""Published exchange calendars for bounded queries that must work without QMT."""

import json
from datetime import date
from functools import cache
from importlib.resources import files
from pathlib import Path

from qmtcli.gateway import QMTGateway


@cache
def _published_calendar() -> tuple[frozenset[str], dict[int, frozenset[str]]]:
    path = files("qmtcli") / "exchange_calendar.json"
    if not path.is_file():
        path = Path(__file__).resolve().parents[2] / "bridge" / "exchange_calendar.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    return frozenset(data["markets"]), {
        int(year): frozenset(days) for year, days in data["closed_weekdays"].items()
    }


def _bound(value: str, name: str) -> date | None:
    if value == "":
        return None
    if isinstance(value, str) and len(value) == 8 and value.isascii() and value.isdigit():
        try:
            return date.fromisoformat(value)
        except ValueError:
            pass
    raise ValueError(f"calendar {name} must be a valid YYYYMMDD date")


def trading_days(
    market: str, start: str = "", end: str = "", *, xtdc: tuple[str, int] | None = None
) -> list[str]:
    if not market:
        raise ValueError("calendar requires market")
    first, last = _bound(start, "start"), _bound(end, "end")
    if first is not None and last is not None:
        if first > last:
            raise ValueError("calendar start must not be after end")
        markets, closed_weekdays = _published_calendar()
        if market in markets:
            first_day, last_day = first.toordinal(), last.toordinal()
            weekday = first.weekday()
            if weekday >= 5 and last_day - first_day <= 6 - weekday:
                return []
            if all(year in closed_weekdays for year in range(first.year, last.year + 1)):
                days = []
                for ordinal in range(first_day, last_day + 1):
                    day = date.fromordinal(ordinal)
                    if day.weekday() < 5 and day.strftime("%m%d") not in closed_weekdays[day.year]:
                        days.append(day.strftime("%Y%m%d"))
                return days
    if xtdc:
        QMTGateway.init_xtdc(*xtdc)
    return QMTGateway.call_data("get_trading_calendar", market, start_time=start, end_time=end)
