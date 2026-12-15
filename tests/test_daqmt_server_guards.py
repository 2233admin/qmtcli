"""Orders must fail locally with a reason, not at the broker on an order that exists.

`_order_guard` runs before `passorder`. Every check here is a rejection path:
without them a fat-fingered price or size reaches the exchange and comes back
as a broker rejection on a live order.
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import sys
import types
from pathlib import Path

import pytest

_SERVER = Path(__file__).resolve().parents[1] / "bridge" / "daqmt_server.py"


class _HTTPError(Exception):
    def __init__(self, status_code, *, reason=None):
        super().__init__(reason)
        self.status_code = status_code


def _load_server():
    """Import the in-strategy server outside QMT.

    The module subclasses `tornado.web.RequestHandler` at import time and the
    embedded QMT runtime has no pip, so a host test stubs the three names the
    import needs and nothing more.
    """
    tornado = types.ModuleType("tornado")
    web = types.ModuleType("tornado.web")
    web.RequestHandler = object
    web.HTTPError = _HTTPError
    iostream = types.ModuleType("tornado.iostream")
    ioloop = types.ModuleType("tornado.ioloop")
    ioloop.IOLoop = object
    tornado.web = web
    tornado.iostream = iostream
    sys.modules.setdefault("tornado", tornado)
    sys.modules.setdefault("tornado.web", web)
    sys.modules.setdefault("tornado.iostream", iostream)
    sys.modules.setdefault("tornado.ioloop", ioloop)

    spec = importlib.util.spec_from_file_location("daqmt_server_under_test", _SERVER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.fixture(scope="module")
def server():
    return _load_server()


class _Context:
    def __init__(self, detail):
        self._detail = detail

    def get_instrument_detail(self, stock):
        return self._detail


class _Handler:
    def __init__(self, detail):
        self._context = _Context(detail)

    def _ctx(self):
        return self._context


DETAIL = {
    "UpStopPrice": 471.84,
    "DownStopPrice": 314.56,
    "PriceTick": 0.01,
}


def _guard(
    server, *, detail=DETAIL, price=396.24, volume=100, price_type=11, cap=0, stock="300308.SZ"
):
    server._SDK_CONFIG = {"max_order_amount": cap}
    server._order_guard(_Handler(detail), stock, price, volume, price_type)


def test_a_price_above_the_upper_limit_is_rejected(server):
    with pytest.raises(ValueError, match="above the upper limit"):
        _guard(server, price=471.85)


def test_a_price_below_the_lower_limit_is_rejected(server):
    with pytest.raises(ValueError, match="below the lower limit"):
        _guard(server, price=314.55)


def test_a_price_off_the_tick_grid_is_rejected(server):
    with pytest.raises(ValueError, match="tick size"):
        _guard(server, price=396.245)


def test_an_amount_above_the_cap_is_rejected(server):
    with pytest.raises(ValueError, match="exceeds max_order_amount"):
        _guard(server, price=396.24, volume=2000, cap=500000)


def test_a_volume_off_the_lot_size_is_rejected(server):
    with pytest.raises(ValueError, match="multiple of 100"):
        _guard(server, volume=150)


def test_a_market_order_skips_the_price_band(server):
    _guard(server, price=0.0, price_type=42)


def test_a_valid_limit_order_passes(server):
    _guard(server)


def test_a_missing_contract_detail_refuses_the_order(server):
    with pytest.raises(ValueError, match="contract detail"):
        _guard(server, detail=None)


def test_the_cap_is_off_when_it_is_zero(server):
    _guard(server, price=396.24, volume=100000, cap=0)


def test_a_star_market_order_below_200_shares_is_rejected(server):
    with pytest.raises(ValueError, match="at least 200 shares"):
        _guard(server, stock="688001.SH", volume=150)


def test_a_star_market_order_accepts_one_share_above_the_minimum(server):
    _guard(server, stock="688001.SH", volume=201)


def test_a_beijing_order_accepts_one_share_steps(server):
    _guard(server, stock="430001.BJ", volume=150)


def test_a_beijing_order_below_100_shares_is_rejected(server):
    with pytest.raises(ValueError, match="at least 100 shares"):
        _guard(server, stock="430001.BJ", volume=50)


def test_a_main_board_order_off_the_lot_size_is_rejected(server):
    with pytest.raises(ValueError, match="multiple of 100"):
        _guard(server, stock="600519.SH", volume=150)


@pytest.mark.parametrize("band", [{}, {"DownStopPrice": 314.56, "UpStopPrice": float("nan")}])
def test_a_contract_detail_with_an_invalid_price_band_refuses(server, band):
    with pytest.raises(ValueError, match="no price band"):
        _guard(server, detail={"PriceTick": 0.01, **band})


def test_a_contract_detail_without_a_tick_refuses(server):
    with pytest.raises(ValueError, match="no tick size"):
        _guard(server, detail={"UpStopPrice": 471.84, "DownStopPrice": 314.56})


class _FakeOrder:
    """The fields _order_to_dict reads, so a read-back can succeed outside QMT."""

    def __init__(self, user_order_id):
        self.m_strOrderSysID = "143327"
        self.m_strRemark = user_order_id
        self.m_strInstrumentID = "300308"
        self.m_strExchangeID = "SZ"
        self.m_dLimitPrice = 396.24
        self.m_nVolumeTotalOriginal = 100
        self.m_nVolumeTraded = 0
        self.m_nVolumeTotal = 100
        self.m_nOrderStatus = 54
        self.m_strInsertDateTime = ""
        self.m_nOffsetFlag = 48


class _OrderRoute:
    """A buy handler with its JSON body, so the route can be driven without tornado."""

    DIRECTION_CODE = 23

    def __init__(self, body, *, dry_run=False):
        self.request = type("Request", (), {"body": json.dumps(body).encode()})()
        self.application = type("App", (), {"dry_run": dry_run})()
        self.replies = []

    def _ctx(self):
        return _Context(DETAIL)

    def _account(self):
        return "603010000249"

    def write_json(self, payload, status=None):
        self.replies.append((status, payload))


def _route(server, body, *, dry_run=False, accepted=True, config=None):
    route = _OrderRoute(body, dry_run=dry_run)
    server._SDK_CONFIG = config or {"max_order_amount": 0}
    key = body.get("user_order_id") or ""
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(
            server,
            "_query_orders",
            lambda accountID, account_type: [_FakeOrder(key)] if key and accepted else [],
        )
        server._PlaceOrderMixin._do_order(route)
    return route


def test_the_buy_route_refuses_a_price_type_other_than_a_limit(server, monkeypatch):
    monkeypatch.setattr(
        server, "passorder", lambda *args: pytest.fail("passorder reached"), raising=False
    )

    route = _route(server, {"stock": "300308.SZ", "price": 0.0, "volume": 100, "prType": 5})

    assert route.replies == [
        (
            400,
            {
                "status": "error",
                "message": "dedicated endpoints accept only prType=11 (limit orders)",
            },
        )
    ]


def test_the_buy_route_rejects_an_unpriced_band_before_passorder(server, monkeypatch):
    monkeypatch.setattr(
        server, "passorder", lambda *args: pytest.fail("passorder reached"), raising=False
    )

    route = _route(server, {"stock": "300308.SZ", "price": 900.0, "volume": 100})

    assert route.replies[0][0] == 400
    assert "above the upper limit" in route.replies[0][1]["message"]


def test_a_dry_run_answers_without_reaching_passorder(server, monkeypatch):
    monkeypatch.setattr(
        server, "passorder", lambda *args: pytest.fail("passorder reached"), raising=False
    )

    route = _route(server, {"stock": "300308.SZ", "price": 396.24, "volume": 100}, dry_run=True)

    assert route.replies[0][1]["status"] == "dry_run"


@pytest.mark.parametrize("handler_name", ["BuyHandler", "SellHandler"])
def test_put_forces_preview_even_when_body_requests_live(server, monkeypatch, handler_name):
    monkeypatch.setattr(server, "_SDK_CONFIG", {"max_order_amount": 0})
    monkeypatch.setattr(
        server, "passorder", lambda *args: pytest.fail("passorder reached"), raising=False
    )
    route = _OrderRoute({"stock": "300308.SZ", "price": 396.24, "volume": 100, "dry_run": False})
    route._do_order = lambda **options: server._PlaceOrderMixin._do_order(route, **options)

    getattr(server, handler_name).put(route)

    assert route.replies[0][1]["status"] == "dry_run"
    assert route.replies[0][1]["broker_accepted"] is None


def test_a_resubmitted_key_answers_duplicate_without_passorder(server, monkeypatch):
    monkeypatch.setattr(server, "passorder", lambda *args: 0, raising=False)
    server._ORDER_RESERVATIONS.clear()
    body = {"stock": "300308.SZ", "price": 396.24, "volume": 100, "user_order_id": "abc123"}

    first = _route(server, body)
    assert first.replies[0][1]["status"] == "submitted"
    assert first.replies[0][1]["broker_accepted"] is True
    assert first.replies[0][1]["order_id"] == "143327"
    second = _route(server, body)

    assert second.replies == [
        (
            200,
            {
                "status": "duplicate",
                "user_order_id": "abc123",
                "message": "order already submitted with this user_order_id",
            },
        )
    ]


def test_a_reused_key_with_other_terms_answers_conflict(server, monkeypatch):
    monkeypatch.setattr(server, "passorder", lambda *args: 0, raising=False)
    server._ORDER_RESERVATIONS.clear()

    _route(
        server, {"stock": "300308.SZ", "price": 396.24, "volume": 100, "user_order_id": "abc123"}
    )
    changed = _route(
        server, {"stock": "300308.SZ", "price": 396.24, "volume": 200, "user_order_id": "abc123"}
    )

    assert changed.replies[0][0] == 409
    assert changed.replies[0][1]["status"] == "conflict"


def test_an_order_the_broker_never_accepted_answers_unknown(server, monkeypatch):
    monkeypatch.setattr(server, "passorder", lambda *args: 0, raising=False)
    server._ORDER_RESERVATIONS.clear()
    body = {"stock": "300308.SZ", "price": 396.24, "volume": 100, "user_order_id": "ghost1"}

    route = _route(server, body, accepted=False)

    assert route.replies[0][0] == 502
    assert route.replies[0][1]["status"] == "unknown"
    assert route.replies[0][1]["retry_safe"] is False
    assert server._ORDER_RESERVATIONS["ghost1"]["status"] == "outcome_unknown"


def test_an_unknown_outcome_is_not_reported_as_a_duplicate(server, monkeypatch):
    monkeypatch.setattr(server, "passorder", lambda *args: 0, raising=False)
    server._ORDER_RESERVATIONS.clear()
    body = {"stock": "300308.SZ", "price": 396.24, "volume": 100, "user_order_id": "ghost2"}

    _route(server, body, accepted=False)
    retry = _route(server, body, accepted=False)

    assert retry.replies[0][0] == 409
    assert retry.replies[0][1]["status"] == "unknown"


@pytest.mark.parametrize("form", ["no_key", "minimal"])
def test_a_short_form_cannot_submit_live_without_an_identity_key(server, monkeypatch, form):
    monkeypatch.setattr(
        server, "passorder", lambda *args: pytest.fail("passorder reached"), raising=False
    )
    body = {"stock": "300308.SZ", "price": 396.24, "volume": 100, "user_order_id": "short"}
    config = {"max_order_amount": 0, "passorder_form": form}

    assert _route(server, body, config=config).replies[0][0] >= 400
    assert _route(server, body, config=config, dry_run=True).replies[0][1]["status"] == "dry_run"


def test_the_full_form_carries_the_idempotency_key(server, monkeypatch):
    seen = []
    monkeypatch.setattr(server, "passorder", lambda *args: seen.append(args) or 0, raising=False)
    server._ORDER_RESERVATIONS.clear()

    _route(
        server,
        {"stock": "300308.SZ", "price": 396.24, "volume": 100, "user_order_id": "form2"},
        config={"max_order_amount": 0, "passorder_form": "full"},
    )

    assert seen[0][9] == "form2"


@pytest.mark.parametrize(
    ("keys", "price", "system_id"),
    [
        (("foreign-key",), 396.24, "143327"),
        (("exact-key", "exact-key"), 396.24, "143327"),
        (("exact-key",), 396.25, "143327"),
        (("exact-key",), 396.24, ""),
    ],
)
def test_full_form_only_confirms_one_exact_order(server, monkeypatch, keys, price, system_id):
    monkeypatch.setattr(server, "passorder", lambda *args: 0, raising=False)
    monkeypatch.setattr(server.time, "sleep", lambda _: None)
    monkeypatch.setattr(server, "_ORDER_RESERVATIONS", {})
    rows = [_FakeOrder(key) for key in keys]
    for row in rows:
        row.m_strOrderSysID = system_id
        row.m_dLimitPrice = price
    monkeypatch.setattr(server, "_query_orders", lambda *_: rows)
    body = {"stock": "300308.SZ", "price": 396.24, "volume": 100, "user_order_id": "exact-key"}
    request = _OrderRoute(body)

    server._PlaceOrderMixin._do_order(request)

    code, reply = request.replies[0]
    assert (code, reply.get("status"), reply.get("retry_safe")) == (502, "unknown", False)


def test_a_rejected_order_does_not_reserve_the_submission_key(server, monkeypatch):
    monkeypatch.setattr(server, "_ORDER_RESERVATIONS", {})
    monkeypatch.setattr(
        server, "passorder", lambda *args: pytest.fail("passorder reached"), raising=False
    )
    body = {"stock": "300308.SZ", "price": 900.0, "volume": 100, "user_order_id": "rejected"}
    replies = [_route(server, body).replies[0] for _ in range(2)]
    assert [(code, data["status"]) for code, data in replies] == [(400, "rejected")] * 2


@pytest.mark.parametrize(
    ("sent", "code", "status"),
    [
        (False, 502, "cancel_not_confirmed"),
        (True, 200, "cancel_requested"),
    ],
)
def test_cancel_by_id_reports_signal_not_final_state(server, monkeypatch, sent, code, status):
    monkeypatch.setattr(server, "cancel", lambda *args: sent, raising=False)
    request = _OrderRoute({"order_sys_id": "143327", "account": "stock"})
    request.get_argument = lambda name, default: default

    server.CancelByIdHandler.post(request)

    http, result = request.replies[0]
    assert (http or 200, result["status"]) == (code, status)


@pytest.mark.parametrize("name", ["CancelByIdHandler", "CancelOrderHandler", "CancelAllHandler"])
def test_preview_refuses_ordinary_cancellation(server, monkeypatch, name):
    monkeypatch.setattr(server, "_BRIDGE_SECRET", "fixture-secret")
    monkeypatch.setattr(server, "_validate_account_context", lambda *_: None)
    route_type = getattr(server, name)
    route = object.__new__(route_type)
    route.request = type(
        "Request", (), {"headers": {"X-Bridge-Secret": "fixture-secret"}, "method": "POST"}
    )()
    route.application = type(
        "App",
        (),
        {
            "dry_run": True,
            "trading_enabled": True,
            "stopping": False,
            "ContextInfo": None,
            "accountID": "OFFLINE",
        },
    )()
    replies = []
    route.write_json = lambda _payload, status: replies.append(status)
    route.finish = lambda: None

    route.prepare()

    assert replies == [403]


@pytest.mark.parametrize(
    ("route_name", "response_key"),
    [("CancelOrderHandler", "canceled_sys_ids"), ("CancelAllHandler", "canceled_orders")],
)
def test_bulk_cancel_only_lists_ids_whose_signal_was_sent(
    server, monkeypatch, route_name, response_key
):
    rows = [_FakeOrder("confirmed"), _FakeOrder("refused")]
    for row, order_id in zip(rows, ("A", "B")):
        row.m_strOrderSysID = order_id
        row.m_nOrderStatus = 0
    monkeypatch.setattr(server, "_query_orders", lambda *_: rows)
    monkeypatch.setattr(server, "can_cancel_order", lambda *_: True, raising=False)
    monkeypatch.setattr(server, "cancel", lambda order_id, *_: order_id == "A", raising=False)
    route = _OrderRoute({"stock": "300308.SZ", "volume": 100})
    route.get_argument = lambda _, default: default

    getattr(server, route_name).post(route)

    assert route.replies[0][1][response_key] == ["A"]


@pytest.mark.parametrize("status,expected", [(50, "已报"), (54, "已撤"), (56, "已成交")])
def test_a_verified_status_reports_its_name(server, status, expected):
    order = _FakeOrder("status-name")
    order.m_nOrderStatus = status

    assert server._order_to_dict(order)["status_name"] == expected


def test_an_unverified_status_reports_null_not_a_guess(server):
    order = _FakeOrder("status-unknown")
    order.m_nOrderStatus = 57

    record = server._order_to_dict(order)

    assert record["status"] == 57
    assert record["status_name"] is None


def test_health_reports_the_digest_of_the_running_bridge(server, monkeypatch):
    """A host compares this with the digest on disk to see whether a restart is due."""
    monkeypatch.setattr(server, "BRIDGE_SHA256", "a" * 64)

    class _Health:
        def __init__(self):
            self.application = type("App", (), {"trading_enabled": True})()
            self.payload = None

        def _ctx(self):
            return type("Ctx", (), {"get_full_tick": staticmethod(lambda: None)})()

        def write_json(self, payload, status=None):
            self.payload = payload

    handler = _Health()
    server.HealthHandler.get(handler)

    assert handler.payload["bridge_sha256"] == "a" * 64


def test_the_running_digest_comes_from_the_pinned_asset(server, tmp_path):
    """QMT gives a strategy no __file__, so the pinned asset carries the build id."""
    payload = b"print(1)\n"
    (tmp_path / "daqmt_server.py").write_bytes(payload)

    assert (
        server._build_digest({"resource_dir": str(tmp_path)}) == hashlib.sha256(payload).hexdigest()
    )
    assert server._build_digest({}) is None
    assert server._build_digest({"resource_dir": str(tmp_path / "absent")}) is None


def _attach_published_calendar(server, route, resource, condition):
    name = "exchange_calendar.json"
    data = (_SERVER.parent / name).read_bytes()
    if condition != "missing_calendar":
        (resource / name).write_bytes(data)
    if condition != "unpinned_calendar":
        server._SDK_CONFIG["assets"] = {name: hashlib.sha256(data).hexdigest()}
    route.application.order_calendar = server._load_order_calendar(server._SDK_CONFIG)


@pytest.mark.parametrize(
    ("enabled", "algorithm", "side", "readback", "expected", "calls"),
    [
        (False, "VWAP", "buy", "exact", 403, 0),
        (None, "VWAP", "buy", "exact", 403, 0),
        (True, "VWAP", "buy", "missing_account", 403, 0),
        (True, "VWAP", "buy", "bridge_dry_run", 403, 0),
        (True, "VWAP", "buy", "exact", 202, 1),
        (True, "TWAP", "sell", "exact", 202, 1),
        (True, "TWAP", "sell", "not_visible", 502, 1),
        (True, "TWAP", "sell", "read_fails", 503, 0),
        (True, "TWAP", "sell", "wrong_terms", 502, 1),
        (True, "TWAP", "sell", "ambiguous", 502, 1),
        (True, "VWAP", "buy", "exception", 502, 1),
        (True, "VWAP", "buy", "old", 409, 0),
        (True, "VWAP", "buy", "too_large", 400, 0),
        (True, "VWAP", "buy", "dry_run", 400, 0),
        (True, "TWAP", "sell", "sell_upper_cap", 400, 0),
        (True, "VWAP", "buy", "missing_metadata", 400, 0),
        (True, "VWAP", "buy", "holiday", 400, 0),
        (True, "TWAP", "sell", "unknown_year", 400, 0),
        (True, "TWAP", "sell", "crosses_into_holiday", 400, 0),
        (True, "TWAP", "sell", "crosses_into_next_open", 400, 0),
        (True, "TWAP", "sell", "missing_calendar", 400, 0),
    ],
)
def test_smart_order_never_confuses_a_task_with_order_acceptance(
    server, monkeypatch, tmp_path, enabled, algorithm, side, readback, expected, calls
):
    key = "isolated-smart-order"
    typed_code = {"VWAP": 11, "TWAP": 12}[algorithm]
    direction = {"buy": (23, 18), "sell": (24, 19)}[side]
    body = {
        "stock": "300308.SZ",
        "price": 396.24,
        "volume": 100,
        "prType": 11,
        "dry_run": readback == "dry_run",
        "user_order_id": key,
        "side": side,
        "algorithm": algorithm,
        "start_time": "10:00:00",
        "end_time": "11:00:00",
        "participation_pct": 25,
        "min_order_amount": 100,
    }
    route = _OrderRoute(body, dry_run=readback == "bridge_dry_run")
    route.application.trading_enabled = True
    route.request.headers = (
        {} if readback == "missing_account" else {"X-Bridge-Account": route._account()}
    )
    monkeypatch.setattr(server, "_ORDER_RESERVATIONS", {})
    monkeypatch.setattr(
        server,
        "_SDK_CONFIG",
        {
            **({"smart_trading_enabled": enabled} if enabled is not None else {}),
            "resource_dir": str(tmp_path),
            "account_type": "STOCK",
            "max_order_amount": {"too_large": 100, "sell_upper_cap": 40_000}.get(readback, 200_000),
        },
    )
    _attach_published_calendar(server, route, tmp_path, readback)
    now = {
        "holiday": 1790816400,  # 2026-10-01 09:00 Shanghai
        "unknown_year": 1799024400,  # 2027-01-04 09:00 Shanghai
        "crosses_into_holiday": 1790730000,  # 2026-09-30 09:00 Shanghai
    }.get(readback, 1791421200)  # 2026-10-08 09:00 Shanghai
    monkeypatch.setattr(server.time, "time", lambda: now)
    observed = types.SimpleNamespace(
        m_nTaskId="9007199254740993",
        m_strRemark=key,
        m_strAccountID=route._account(),
        m_stockCode="300308.SZ",
        m_eOperationType=direction[1],
        m_eOrderType=typed_code,
        m_ePriceType=11,
        m_dFixPrice=396.25 if readback == "wrong_terms" else 396.24,
        m_nNum=100,
        m_startTime=now + 3600,
        m_endTime=now + 7200,
        m_eStatus=3,
    )
    native = []

    def submit(*args):
        native.append(args)
        if readback == "exception":
            raise RuntimeError("fixture interrupted")

    def tasks(account, account_type, kind):
        nonlocal now
        if kind == "DEAL":
            if readback == "crosses_into_holiday":
                now = 1790816400
            elif readback == "crosses_into_next_open":
                now = 1791507600
        assert (account, account_type) == (route._account(), "STOCK")
        assert kind in ("TASK", "ORDER", "DEAL")
        if kind != "TASK" or readback == "not_visible":
            return []
        if readback == "read_fails":
            raise RuntimeError("task book unavailable")
        return (
            [observed] * (2 if readback == "ambiguous" else 1)
            if native or readback == "old"
            else []
        )

    monkeypatch.setattr(server, "get_trade_detail_data", tasks, raising=False)
    monkeypatch.setattr(
        server,
        "get_smart_algo_param",
        lambda _: {
            algorithm: [
                {"key": "m_dLimitOverRate", "unit": "%", "valueRange": "0.00-100.00"},
                {"key": "m_dMinAmountPerOrder", "unit": "", "valueRange": "0-100000"},
                {"key": "m_nStopTradeForOwnHiLow", "enumValue": "0,1"},
                *([] if readback == "missing_metadata" else [{"key": "m_strCmdRemark"}]),
            ]
        },
        raising=False,
    )
    monkeypatch.setattr(server, "smart_algo_passorder", submit, raising=False)
    monkeypatch.setattr(
        server, "passorder", lambda *_: pytest.fail("ordinary order fallback"), raising=False
    )
    server.SmartOrderHandler.post(route)
    code, reply = route.replies[-1]
    assert code == expected, reply
    assert len(native) == calls
    if calls:
        assert native[0][:-1] == (
            direction[0],
            1101,
            route._account(),
            "300308.SZ",
            11,
            396.24,
            100,
            "qmt",
            2,
            key,
            algorithm,
            "10:00:00",
            "11:00:00",
            {
                "m_dLimitOverRate": 0.25,
                "m_dMinAmountPerOrder": 100,
                "m_nStopTradeForOwnHiLow": 1,
                "m_strCmdRemark": key,
            },
        )
        assert reply["broker_accepted"] is None
        assert reply["retry_safe"] is False
        if expected == 202:
            assert (reply["status"], reply["task_id"], reply["task_status_code"]) == (
                "task_observed",
                "9007199254740993",
                3,
            )
        else:
            assert reply["status"] == "unknown"
        server.SmartOrderHandler.post(route)
        assert route.replies[-1][0] == 409
        assert len(native) == 1
        if readback == "not_visible":
            # A new bridge process has no in-memory reservation and an empty task book.
            server._ORDER_RESERVATIONS.clear()
            server.SmartOrderHandler.post(route)
            assert route.replies[-1][0] == 409
            server._ORDER_RESERVATIONS.clear()
            server._PlaceOrderMixin._do_order(route)
            assert route.replies[-1][0] == 409
            assert len(native) == 1


@pytest.mark.parametrize(
    ("mode", "condition", "status", "calls"),
    [
        ("rule", "match", 202, 1),
        ("random", "match", 202, 1),
        ("rule", "disabled", 403, 0),
        ("random", "dry_run", 400, 0),
        ("rule", "too_large_at_upper_band", 400, 0),
        ("random", "crosses_close", 400, 0),
        ("random", "precheck_runs_past_cutoff", 400, 0),
        ("rule", "missing_account", 403, 0),
        ("rule", "unknown", 502, 1),
        ("random", "wrong_type", 502, 1),
        ("rule", "holiday", 400, 0),
        ("random", "unknown_year", 400, 0),
        ("random", "crosses_into_holiday", 400, 0),
        ("random", "crosses_into_next_open", 400, 0),
        ("rule", "unknown_market", 400, 0),
        ("random", "unpinned_calendar", 400, 0),
    ],
)
def test_split_submission_has_a_separate_gate_and_never_replays(
    server, monkeypatch, tmp_path, mode, condition, status, calls
):
    is_rule = mode == "rule"
    price_type, kind = (14, 1) if is_rule else (11, 2)
    key = "isolated-split"
    body = {
        "mode": mode,
        "stock": "430001.BJ" if condition == "unknown_market" else "300308.SZ",
        "price": 396.24,
        "volume": 1000,
        "user_order_id": key,
        "dry_run": condition == "dry_run",
        "side": "buy" if is_rule else "sell",
        "interval_seconds": 60,
        "price_band_pct": 5,
        "max_orders": 10,
        "duration_seconds": 600,
        **(
            {"premium_pct": 1, "base_volume_pct": 20}
            if is_rule
            else {"min_child_shares": 100, "max_child_shares": 300}
        ),
    }
    route = _OrderRoute(body)
    route.application.trading_enabled = True
    route.request.headers = (
        {} if condition == "missing_account" else {"X-Bridge-Account": route._account()}
    )
    now = {
        "holiday": 1790820000,  # 2026-10-01 10:00 Shanghai
        "unknown_year": 1799028000,  # 2027-01-04 10:00 Shanghai
        "crosses_into_holiday": 1790733600,  # 2026-09-30 10:00 Shanghai
    }.get(condition, 1791424800)  # 2026-10-08 10:00 Shanghai
    if condition == "crosses_close":
        now += 294 * 60  # 14:54; ten minutes would overrun
    monkeypatch.setattr(server.time, "time", lambda: now)
    monkeypatch.setattr(server, "_ORDER_RESERVATIONS", {})
    monkeypatch.setattr(
        server,
        "_SDK_CONFIG",
        {
            "algo_trading_enabled": condition != "disabled",
            "smart_trading_enabled": True,
            "resource_dir": str(tmp_path),
            "account_type": "STOCK",
            "max_order_amount": 400_000 if condition == "too_large_at_upper_band" else 500_000,
        },
    )
    _attach_published_calendar(server, route, tmp_path, condition)
    native = []
    task = types.SimpleNamespace(
        m_nTaskId="9007199254740993",
        m_strRemark=key,
        m_strAccountID=route._account(),
        m_stockCode="300308.SZ",
        m_eOperationType=18 if is_rule else 19,
        m_eOrderType=0 if condition == "wrong_type" else kind,
        m_ePriceType=price_type,
        m_dFixPrice=0.0 if is_rule else 396.24,
        m_nNum=1000,
        m_eStatus=3,
        m_startTime=now,
        m_endTime=now + 600,
    )
    monkeypatch.setattr(server, "algo_passorder", lambda *args: native.append(args), raising=False)
    monkeypatch.setattr(
        server, "passorder", lambda *_: pytest.fail("ordinary fallback"), raising=False
    )
    monkeypatch.setattr(
        server, "smart_algo_passorder", lambda *_: pytest.fail("smart fallback"), raising=False
    )

    def tasks(_account, _type, book):
        nonlocal now
        if not native and book == "TASK" and condition == "precheck_runs_past_cutoff":
            now += 294 * 60
        if book == "DEAL":
            if condition == "crosses_into_holiday":
                now = 1790820000
            elif condition == "crosses_into_next_open":
                now = 1791511200
        return [task] if native and book == "TASK" and condition != "unknown" else []

    monkeypatch.setattr(server, "get_trade_detail_data", tasks, raising=False)
    server.SplitOrderHandler.post(route)
    http_status, receipt = route.replies[-1]
    assert http_status == status, receipt
    assert len(native) == calls
    if not calls:
        return
    assert native[0][:-2] == (
        23 if is_rule else 24,
        1101,
        route._account(),
        "300308.SZ",
        price_type,
        0.0 if is_rule else 396.24,
        1000,
        "qmt",
        2,
        key,
    )
    assert native[0][-2] == {
        "OrderType": kind,
        "PriceType": price_type,
        "PlaceOrderInterval": 60,
        "SinglePriceRange": 0,
        "PriceRangeType": 0,
        "PriceRangeRate": 0.05,
        "UseTrigger": 0,
        "ValidTimeType": 0,
        "ValidTimeElapse": 600,
        "MaxOrderCount": 10,
        **(
            {"SuperPriceType": 0, "SuperPriceRate": 0.01, "VolumeType": 10, "VolumeRate": 0.2}
            if is_rule
            else {
                "SingleNumMin": 100,
                "SingleNumMax": 300,
                "SuperPriceType": 0,
                "SuperPriceRate": 0.0,
            }
        ),
    }
    assert receipt["broker_accepted"] is None and receipt["retry_safe"] is False
    assert receipt["status"] == ("task_observed" if status == 202 else "unknown")
    if status == 202:
        assert receipt["task_id"] == "9007199254740993"
    server._ORDER_RESERVATIONS.clear()
    server.SplitOrderHandler.post(route)
    assert route.replies[-1][0] == 409
    assert len(native) == 1


@pytest.mark.parametrize(
    "handler_name,outcome",
    [
        ("AssetHandler", []),
        ("AssetHandler", None),
        ("AssetHandler", ConnectionError("broker link down")),
        ("HoldingHandler", ConnectionError("broker link down")),
        ("HoldingHandler", TimeoutError("broker read timed out")),
        ("HoldingHandler", None),
    ],
)
def test_native_account_read_unavailability_is_retryable(
    server, monkeypatch, handler_name, outcome
):
    def read_detail(*_args):
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    monkeypatch.setattr(server, "get_trade_detail_data", read_detail, raising=False)
    replies = []
    handler = types.SimpleNamespace(
        _account=lambda: "fixture",
        get_argument=lambda _name, default: default,
        write_json=replies.append,
    )
    with pytest.raises(server.tornado.web.HTTPError) as caught:
        getattr(server, handler_name).get(handler)
    assert caught.value.status_code == 503
    assert replies == []


def test_native_account_read_does_not_confuse_flat_positions_and_program_errors(
    server, monkeypatch
):
    def read_detail(_account, _type, datatype, _strategy):
        if datatype == "account":
            raise ValueError("unclassified SDK failure")
        return []

    monkeypatch.setattr(server, "get_trade_detail_data", read_detail, raising=False)
    replies = []
    handler = types.SimpleNamespace(
        _account=lambda: "fixture",
        get_argument=lambda _name, default: default,
        write_json=replies.append,
    )
    server.HoldingHandler.get(handler)
    assert replies == [{}]
    with pytest.raises(ValueError, match="unclassified SDK failure"):
        server.AssetHandler.get(handler)
