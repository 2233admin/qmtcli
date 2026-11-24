"""Published exchange calendars for bounded queries that must work without QMT."""

from datetime import date

from qmtcli.gateway import QMTGateway

# Both exchanges published the same 2026 closures. Only weekdays are listed here.
# SH: https://www.sse.com.cn/disclosure/announcement/general/c/c_20251222_10802507.shtml
# SZ: https://www.szse.cn/disclosure/notice/general/t20251222_618087.html
_CLOSED = {
    2026: frozenset(
        "0101 0102 0216 0217 0218 0219 0220 0223 0406 0501 0504 0505 "
        "0619 0925 1001 1002 1005 1006 1007".split()
    ),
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
        if market in ("SH", "SZ"):
            first_day, last_day = first.toordinal(), last.toordinal()
            weekday = first.weekday()
            if weekday >= 5 and last_day - first_day <= 6 - weekday:
                return []
            if all(year in _CLOSED for year in range(first.year, last.year + 1)):
                days = []
                for ordinal in range(first_day, last_day + 1):
                    day = date.fromordinal(ordinal)
                    if day.weekday() < 5 and day.strftime("%m%d") not in _CLOSED[day.year]:
                        days.append(day.strftime("%Y%m%d"))
                return days
    if xtdc:
        QMTGateway.init_xtdc(*xtdc)
    return QMTGateway.call_data("get_trading_calendar", market, start_time=start, end_time=end)
