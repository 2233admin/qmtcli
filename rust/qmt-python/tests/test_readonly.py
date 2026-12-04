from pathlib import Path

import pytest


def test_invalid_read_never_opens_installation(tmp_path: Path) -> None:
    from qmtcli_rs import BigQmt

    client = BigQmt(tmp_path / "missing")
    with pytest.raises(ValueError):
        client.instrument_detail("600519")
    with pytest.raises(ValueError):
        client.daily_bars(["600519.SH"], count=0)
    with pytest.raises(ValueError):
        client.full_tick(["600519.SH", "600519.SH"])
    with pytest.raises(FileNotFoundError):
        client.full_tick(["600519.SH"])


def test_generic_commands_are_not_callable() -> None:
    from qmtcli_rs import BigQmt

    client = BigQmt("unused")
    for name in ("buy", "sell", "cancel", "trade_call", "sdk_call", "rpc"):
        with pytest.raises(AttributeError):
            getattr(client, name)
