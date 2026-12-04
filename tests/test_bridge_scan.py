"""Tests for scripts/bridge_scan.py, the daily trend screen.

The report is only useful if it exists: a run that exits 0 without writing
scan-YYYYMMDD.md is how a trading day silently disappears from .git/pstack, so
the bridge-down and zero-pass paths are pinned here, together with the
需人工核对 section that replaces the caller's by-eye price/volume screen.
"""

from __future__ import annotations

import importlib.util
import json
import sys
import urllib.error
import urllib.parse
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
BARS = 26
STAMP = "20261124151015"

HOT = [4.0 + 0.3 * i for i in range(BARS)]
TREND = [8.0 + 0.05 * i for i in range(BARS)]
CHEAP = [3.4 + 0.03 * i for i in range(BARS)]
GREEDY = [9.5 + 0.02 * i for i in range(BARS)]
FLAT = [9.0] * BARS

STEADY_VOLUMES = [1000] * (BARS - 5) + [2000] * 5
GREEDY_VOLUMES = [500] * (BARS - 5) + [5000] * 5

SERIES = {
    "600001.SH": (HOT, STEADY_VOLUMES, 11.0),
    "600002.SH": (TREND, STEADY_VOLUMES, 9.0),
    "600003.SH": (CHEAP, STEADY_VOLUMES, 4.1),
    "600004.SH": (GREEDY, GREEDY_VOLUMES, 9.98),
}


def _load_scan():
    path = REPO_ROOT / "scripts" / "bridge_scan.py"
    spec = importlib.util.spec_from_file_location("bridge_scan_under_test", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _bars(closes, volumes):
    return {
        "columns": ["close", "high", "volume"],
        "data": [[close, close, volume] for close, volume in zip(closes, volumes)],
    }


def _ticks(series):
    return {
        symbol: {"lastPrice": last, "lastClose": closes[-1], "timetag": STAMP}
        for symbol, (closes, _, last) in series.items()
    }


def _fake_bridge(series):
    ticks = _ticks(series)
    bars = {symbol: _bars(closes, volumes) for symbol, (closes, volumes, _) in series.items()}

    def fake(config, path):
        if path.startswith("/api/market/tick"):
            return {"ticks": ticks}
        requested = urllib.parse.parse_qs(path.partition("?")[2])["symbols"][0].split(",")
        return {"bars": {symbol: bars[symbol] for symbol in requested}}

    return fake


def _run(scan, monkeypatch, tmp_path, series, argv=()):
    connection = tmp_path / "connection.json"
    connection.write_text(
        json.dumps({"endpoint": "http://127.0.0.1:9001", "secret": "s3cr3t"}), encoding="utf-8"
    )
    monkeypatch.setattr(scan, "CONNECTION", connection)
    monkeypatch.setattr(scan, "get", _fake_bridge(series))
    out = tmp_path / "pstack"
    monkeypatch.setattr(sys, "argv", ["bridge_scan.py", "--out", str(out), *argv])
    code = scan.main()
    return code, out


def test_flag_section_replaces_the_by_eye_price_volume_screen(monkeypatch, tmp_path, capsys):
    scan = _load_scan()

    code, out = _run(scan, monkeypatch, tmp_path, SERIES)

    assert code == 0
    report = (out / f"scan-{STAMP[:8]}.md").read_text(encoding="utf-8")
    flagged = report.split("## 需人工核对", 1)[1]
    assert "| 600003.SH | 4.150 | 1.60 | 前20、稳健 |" in flagged
    assert "| 600004.SH | 10.000 | 3.08 | 前20 |" in flagged
    assert "600001.SH" not in flagged
    assert "600002.SH" not in flagged
    capsys.readouterr()


def test_bridge_down_exits_nonzero_and_writes_nothing(monkeypatch, tmp_path, capsys):
    scan = _load_scan()
    connection = tmp_path / "connection.json"
    connection.write_text(
        json.dumps({"endpoint": "http://127.0.0.1:9001", "secret": "s3cr3t"}), encoding="utf-8"
    )
    monkeypatch.setattr(scan, "CONNECTION", connection)

    def refuse(config, path):
        raise urllib.error.URLError(ConnectionRefusedError())

    monkeypatch.setattr(scan, "get", refuse)
    out = tmp_path / "pstack"
    monkeypatch.setattr(sys, "argv", ["bridge_scan.py", "--out", str(out)])

    code = scan.main()

    assert code == 2
    assert not out.exists()
    assert "skipped: bridge not listening" in capsys.readouterr().out


def test_zero_pass_still_writes_the_report(monkeypatch, tmp_path, capsys):
    scan = _load_scan()
    flat = {"600001.SH": (FLAT, STEADY_VOLUMES, 9.0)}

    code, out = _run(scan, monkeypatch, tmp_path, flat)

    assert code == 0
    report = (out / f"scan-{STAMP[:8]}.md").read_text(encoding="utf-8")
    assert "No symbol passed." in report
    capsys.readouterr()


def test_digest_prints_only_the_summary(monkeypatch, tmp_path, capsys):
    scan = _load_scan()

    code, _ = _run(scan, monkeypatch, tmp_path, SERIES, argv=("--digest",))

    printed = capsys.readouterr().out
    assert code == 0
    assert f"行情时点 {STAMP}；通过 4 只" in printed
    assert "稳健前五 600003.SH 600002.SH" in printed
    assert "600003.SH 4.15 量比1.60" in printed
    assert "## 全市场前 20" not in printed
