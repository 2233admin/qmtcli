# QMT host bridge

The code that runs *inside* the full QMT client, not the CLI. `src/qmtcli` talks to it over loopback HTTP.

See the [Big QMT architecture map](../docs/architecture.md) for caller paths, the Rust boundary, and the difference between an ordinary order and a broker algorithmic task.

| File | Role |
|---|---|
| `daqmt_server.py` | Bridge entry point. Loaded by QMT as a strategy; serves `/api/health`, `/api/capabilities`, `/api/call`, `/api/stream`. |
| `daqmt_api.py` | Resolves a catalog id to the native name the host injected, and refuses the ones it cannot reach. |
| `daqmt_codec.py` | Wire encoding for native values. |
| `daqmt_stream.py` | Subscribe and push frames for callbacks. |
| `catalog.json` | The 189 APIs / 410 targets of the 250807 SDK, with the mode and requirement flags the bridge enforces. |
| `exchange_calendar.json` | Published exchange closures shared by the Python calendar query and the algorithm order guards. |

## Why the entry point has two names

The installer copies `daqmt_server.py` into the QMT client's `python/` directory as `大QMT.py`. `bridge/` is the canonical source; the Python wheel ships the same assets. Bootstrap computes expected digests from that bundle, not from a supplied path or a manually copied pin.

## Which copy the client runs, and why editing this directory does nothing

`connection.json` carries `resource_dir` and a SHA-256 for each bridge asset. At strategy
start the bridge requires `resource_dir` to hold `connection.json` and rejects files
that differ from the recorded digests. On this host:

```
C:/Users/Administrator/AppData/Local/QmtCli/daqmt/
```

So this directory is the source of truth, not the running code. Three consequences:

- Editing `bridge/daqmt_api.py` changes nothing the client loads.
- Editing the deployed copy without updating `connection.json.assets` makes the next strategy start fail
  with `invalid or modified bridge startup configuration`.
- The imported modules live for the whole strategy run, so even a correct edit needs a strategy restart.

`qmtcli bootstrap --apply` copies the shipped bundle and records its digests. If `--bridge-src` is supplied, the entry point and every companion asset must match the shipped bundle before any file is written.

## What is deliberately absent

`connection.json` holds the bridge secret and the account number, so it never enters this repository. It lives at `C:/Users/Administrator/AppData/Local/QmtCli/daqmt/connection.json` with a DACL restricted to the current user and SYSTEM, and is written by the setup helper from values the operator supplies.

The fixed Rust CLI binary is absent for the same reason it is absent everywhere else: it is a 6 MB release artifact pinned by SHA-256, installed at `C:/Users/Administrator/AppData/Local/QmtCli/releases/7749aaec/qmtcli-rs.exe`, and accepted by digest rather than by file copy.

## Fresh host

Two commands, then the two GUI steps only a human can do (login, register the
strategy and tick auto-run).

```
uv run qmtcli bootstrap --account <资金账号> --qmt-root <QMT 安装目录>          # report only
uv run qmtcli bootstrap --account <资金账号> --qmt-root <QMT 安装目录> --apply  # install everything
```

`--apply` runs `qmtcli-rs setup` when `connection.json` is absent, copies `大QMT.py`
into `<QMT 安装目录>/python/`, deploys the pinned assets into `resource_dir` and
retargets their digests in place.

Steps: `qmt_root` → `bridge_source` (the full shipped bundle is available and any override
matches it) → `strategy_file` (report differences; `--apply` can overwrite with the verified
bytes) → `fixed_release` (pinned SHA-256, never downloaded) → `connection`
(written by `qmtcli-rs setup`, which owns the secret and its DACL) → `bridge_assets`
(each pinned file present, byte-identical to the repository, and its digest recorded)
→ `assets_digests` (rewrites only that map) → `bridge_assets` again → `bridge_live`
(`--base-url` + `--secret` probe `/api/health` and `/api/account/asset`).
Exit 0 only when every step that applies is green; the GUI steps it cannot do are
printed under `manual_steps`.

A digest that does not match its file is reported even when the file itself is
correct. The strategy refuses to start on a mismatch, so checking the files alone
would report green on a config that cannot boot.

## Host requirements

The bridge refuses to start unless it is running as a complete strategy inside full QMT: it checks for `get_trade_detail_data` and, when trading is enabled, `passorder`, `cancel`, `can_cancel_order`, `ContextInfo.schedule_run` and `ContextInfo.cancel_schedule_run`. A missing name raises `Run the complete strategy directly inside full QMT` at `daqmt_server.py:1196-1203`.

Trading stays off unless `DAQMT_ALLOW_TRADING == '1'` (`:36`) or the config sets `trading_enabled`, and no request is served without a matching `X-Bridge-Secret` (`:322-328`).

## Order safety (2026-11)

Ordinary orders use `/api/order/buy` and `/api/order/sell`. The generic `/api/call` still rejects `passorder`, `algo_passorder`, `smart_algo_passorder` and all backtest order functions (`order_shares`, `order_value`, etc.) with HTTP 403.

The ordinary endpoints accept only `prType=11` (limit orders). They never route a request to an algorithm.

Before calling `passorder`, the bridge checks the amount cap (`0` disables the cap), the board's lot-size rule, then the price band and tick size. Missing contract detail, price limits, or tick size blocks submission.

Rust uses `PUT /api/order/buy` or `PUT /api/order/sell` for previews. `PUT` always previews,
even if the request omits `dry_run` or sets it to `false`. The running strategy advertises
this contract as `limit_order_contract: "v1"` on `/api/health`. Older strategies must be
updated before Rust can send order requests.

Existing `POST` callers can still preview with `"dry_run": true` in the request or in
`connection.json`. A preview validates the order without reserving a key or calling
`passorder`. Bridge-wide dry-run also blocks cancellation and generic SDK trading calls.

The bridge reserves `user_order_id` with the full order intent. Local validation failure releases the key without sending an order. A confirmed submission with the same key and terms returns `200 duplicate`; changed terms return `409 conflict`. A pending or unknown submission returns `409 unknown` with `retry_safe: false`. Reservations are process-local. After a restart, reconcile orders and fills before submitting again.

After `passorder` returns, the bridge reports `202 submitted` only when the account order book contains exactly one row with the same key, symbol, direction, price and quantity, and a system order ID. An SDK exception or unconfirmed result returns `502 unknown` with `retry_safe: false`.

Live orders require `passorder_form=full`. The `no_key` and `minimal` settings still allow the bridge to start and preview orders, but cannot submit live orders because they do not pass `userOrderId`.

`/api/order/cancel_by_id` returns `cancel_requested` only if the SDK confirms it sent a cancellation signal. An unconfirmed SDK return gives HTTP 502; an SDK exception gives HTTP 500. The bulk endpoints include only IDs with confirmed signals in `canceled_orders` and `canceled_sys_ids`. Check the order book for final cancellation status.

Trades use `DEAL` datatype (not `TRADE`). Each deal includes `user_order_id`, `order_id`, `commission`, `price`, `volume`, `amount` and `direction`.

## Smart VWAP/TWAP submission

`POST /api/order/smart` requires an exact bound stock account and `dry_run:false`.
The operator must separately enable `smart_trading_enabled` in `connection.json`;
missing means disabled. Ordinary trading must also be enabled, bridge-wide dry-run
must be off, and `max_order_amount` must be positive. Sell plans use the upper
price limit to check the maximum notional. Rust requires `smart_order_contract: "v2"`
and `smart_order_enabled: true` from `/api/health`; these do not prove broker permission.

Before calling `smart_algo_passorder`, the bridge checks `TASK`, `ORDER` and `DEAL`
for a matching remark and durably reserves the key in `smart-order-reservations.sqlite3`
beside `connection.json`. Preserve this file across restarts and deployments.
Algorithm-task keys cannot be reused across the smart, split or ordinary routes on this bridge.

The SDK returns no task ID. `202 task_observed` means that the bridge read one task
matching the account, remark, stock, side, algorithm code, quantity, limit and time
window. The raw `task_status_code` may report rejection; `broker_accepted` is always
null. Missing or ambiguous read-back returns `502 unknown`, and a repeated key returns
`409 unknown`; neither permits an automatic retry. The bridge never falls back to a
normal order. Rule-based and random-volume submissions are not supported by this route.

The native overload and remark round-trip still require separate verification in an
authorized simulation environment before enabling this path on a real account.

## Rule and random volume submission

`POST /api/order/split` uses the exact bound stock account, bridge authentication
and explicit `dry_run:false`. It stays disabled unless `algo_trading_enabled`
and ordinary trading are both on, global dry-run is off, and a positive amount
cap is configured. Rust requires `split_order_contract: "v2"` and
`split_order_enabled: true`. The generic SDK route remains blocked.

The bridge constructs the SDK parameters itself. Rule mode uses `OrderType=1`
and counterparty pricing (`prType=14`); the reference price is not sent to QMT
as a limit. Random-volume uses `OrderType=2`, fixed `prType=11`, explicit child
size bounds and zero premium. Both modes require explicit max order count and
duration. The bridge checks the exchange upper price limit times the total
quantity against the configured notional cap. It requires the order to end within
the same continuous-auction session and repeats that check before dispatch.

Both modes use the same ledger and `task_observed`/`unknown` contract as smart
orders. No fallback, resend, or broker acceptance is inferred. The native
overload, task read-back and inherited client settings still need an isolated
broker simulator before enabling these routes on a real account.

## Trading calendar for algorithm requests

Smart and split submissions check the symbol's exchange and Shanghai date before
reserving a key, then check them again immediately before calling QMT. The
bundled calendar covers 2026 Shanghai and Shenzhen. Weekends, published holidays,
uncovered markets or years, and a missing or unpinned calendar block submission
without an SDK write. The bridge never treats an SDK calendar fallback as permission
to trade. Previews, ordinary limit orders and cancellations are unchanged.

Install updated calendar assets with the bridge and restart the strategy. Source
announcements are recorded in `exchange_calendar.json`. A calendar check is not
a check for a stock suspension or broker acceptance.
