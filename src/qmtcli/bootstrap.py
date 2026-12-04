"""From a broker QMT install to a verified bridge, on a fresh host.

Every step here is a fact with a digest or a path attached, so a new machine can
be brought up by one command plus the two things no program may do for the
operator (broker installer, GUI login):

    uv run qmtcli bootstrap --account 12345678          # report only
    uv run qmtcli bootstrap --account 12345678 --apply  # copy the bridge in

What it deliberately does not do: download QMT, download the fixed release,
write the bridge secret (``qmtcli-rs setup`` owns that file and its DACL), or
start a strategy inside the client.
"""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import urllib.request
from pathlib import Path

BRIDGE_ENTRY = "daqmt_server.py"
STRATEGY_FILENAME = "大QMT.py"

# The release artifact k-atana's gateway accepts by digest (qmtcli_transport.FIXED_SHA256).
FIXED_RELEASE_SHA256 = "7749aaece5b71f697cb0e6ebc5bf91d655d5353b94cfc7f66f5b64eb323e16d1"

# Every file connection.json pins by sha256. The strategy refuses to start when one
# is missing or differs, so deploying only the entry point leaves a half-installed bridge.
PINNED_ASSETS = (
    BRIDGE_ENTRY,
    "daqmt_api.py",
    "daqmt_codec.py",
    "daqmt_stream.py",
    "catalog.json",
    "exchange_calendar.json",
)

# Order-safety keys an older connection file predates. The bridge defaults an absent one
# to off, so this only makes the current values visible in the report.
TRADING_DEFAULTS = {
    "dry_run": False,
    "max_order_amount": 500000,
    "passorder_form": "full",
}

MANUAL_STEPS = [
    "在客户端里登录资金账号 (图形界面, 程序不能代做)",
    "把 strategy 文件加载为策略, 勾选『自动运行』: {root}/python/" + STRATEGY_FILENAME,
    "登录后重跑 qmtcli bootstrap, 所有 step 全绿才算部署完成",
]


def _sha256(path: Path) -> str:
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def _step(name: str, ok: bool, detail: str) -> dict:
    return {"name": name, "ok": ok, "detail": detail}


def _ensure_trading_config(connection: Path) -> list[str]:
    """Add the order-safety keys an older connection file predates."""
    try:
        config = json.loads(connection.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return []
    missing = [key for key in TRADING_DEFAULTS if key not in config]
    if not missing:
        return []
    config.update({key: TRADING_DEFAULTS[key] for key in missing})
    connection.write_text(json.dumps(config, indent=2, ensure_ascii=False), encoding="utf-8")
    return ["added " + ", ".join(missing)]


def _pinned_assets(connection: Path) -> dict | None:
    """The assets map connection.json pins, or None when it cannot be read."""
    try:
        config = json.loads(connection.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    assets = config.get("assets")
    return assets if isinstance(assets, dict) else None


def _asset_states(resource: Path, expected: dict[str, str], pinned: dict | None) -> dict[str, dict]:
    """Check the deployment and connection pin against the shipped artifact, not each other."""
    states: dict[str, dict] = {}
    for name, wanted in expected.items():
        dst = resource / name
        if not dst.is_file():
            states[name] = _step(name, False, "not deployed")
            continue
        digest = _sha256(dst)
        if digest != wanted:
            states[name] = _step(name, False, "DIFFERS from the shipped bridge bundle")
        elif pinned is None or pinned.get(name) != wanted:
            states[name] = _step(name, False, "digest not pinned in connection.json")
        else:
            states[name] = _step(name, True, "current")
    return states


def _asset_step(states: dict[str, dict]) -> dict:
    """Collapse the per-asset states into one reported step."""
    stale = [name for name, state in states.items() if not state["ok"]]
    detail = (
        "all current"
        if not stale
        else "; ".join(f"{name}: {states[name]['detail']}" for name in stale)
    )
    return _step("bridge_assets", not stale, detail)


def _retarget_assets(connection: Path, expected: dict[str, str]) -> dict:
    """Update only the assets map, using the canonical bundle's digests."""
    try:
        config = json.loads(connection.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return _step("assets_digests", False, f"cannot read {connection}")
    assets = config.get("assets")
    if not isinstance(assets, dict):
        return _step("assets_digests", False, "connection.json has no assets map")
    changed = []
    for name, digest in expected.items():
        if assets.get(name) != digest:
            assets[name] = digest
            changed.append(name)
    if changed:
        connection.write_text(
            json.dumps(config, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
    detail = "updated " + ", ".join(changed) if changed else "digests already match"
    return _step("assets_digests", True, detail)


def _run_setup(exe: Path, account: str, port: int) -> dict:
    """Create connection.json through the pinned binary that owns the secret."""
    try:
        result = subprocess.run(
            [str(exe), "setup", "--account", account, "--port", str(port)],
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        return _step("setup", False, f"{type(exc).__name__}: {exc}")
    output = (result.stdout + result.stderr).strip()[:200]
    return _step("setup", result.returncode == 0, f"exit {result.returncode} {output}".strip())


def release_path(host_dir: Path) -> Path:
    return host_dir / "releases" / FIXED_RELEASE_SHA256[:8] / "qmtcli-rs.exe"


def _shipped_source() -> Path:
    package = Path(__file__).resolve().parent
    # The wheel bundles the same source tree; it must not search unrelated ancestor directories.
    if package.parent.name == "src" and (package.parent.parent / "pyproject.toml").is_file():
        return package.parent.parent / "bridge" / BRIDGE_ENTRY
    return package / BRIDGE_ENTRY


def shipped_bridge_sha256() -> str | None:
    """The digest doctor must see from the running bridge, never from an override."""
    try:
        return _sha256(_shipped_source())
    except OSError:
        return None


def _verified_bundle(explicit: str | None) -> tuple[dict[str, bytes], dict[str, str]]:
    source = _shipped_source()
    bundle = {name: (source.parent / name).read_bytes() for name in PINNED_ASSETS}
    expected = {name: hashlib.sha256(data).hexdigest() for name, data in bundle.items()}
    if explicit and (candidate := Path(explicit).resolve()) != source.resolve():
        for name, digest in expected.items():
            path = candidate if name == BRIDGE_ENTRY else candidate.parent / name
            if _sha256(path) != digest:
                raise ValueError(f"{path} does not match shipped {name}")
    return bundle, expected


def _connection_target(connection: Path) -> tuple[str, str] | None:
    """Endpoint and secret from connection.json, so the probe needs no flags."""
    try:
        config = json.loads(connection.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(config, dict):
        return None
    endpoint = str(config.get("endpoint") or "").rstrip("/")
    if not endpoint:
        return None
    return endpoint, str(config.get("secret") or "")


def _probe(base_url: str | None, secret: str, target: tuple[str, str] | None = None) -> dict | None:
    """Health of a running bridge, from --base-url or from connection.json."""
    endpoint = base_url.rstrip("/") if base_url else (target[0] if target else "")
    if not endpoint:
        return None
    key = secret or (target[1] if target else "")

    def get(path: str):
        request = urllib.request.Request(f"{endpoint}{path}", headers={"X-Bridge-Secret": key})
        with urllib.request.urlopen(request, timeout=5) as response:  # noqa: S310 - loopback
            return json.loads(response.read())

    try:
        health = get("/api/health")
        asset = get("/api/account/asset")
    except Exception as exc:  # noqa: BLE001 - an unreachable bridge is a reported step
        return {"reachable": False, "detail": f"{type(exc).__name__}: {exc}"}
    return {
        "reachable": bool(health.get("bridge_running")),
        "bridge_running": health.get("bridge_running"),
        "trading_enabled": health.get("trading_enabled"),
        "cash": asset.get("cash"),
        "bridge_sha256": health.get("bridge_sha256"),
    }


def run(
    *,
    qmt_root: str | None,
    account: str,
    port: int,
    host_dir: str | None = None,
    bridge_src: str | None = None,
    apply: bool = False,
    base_url: str | None = None,
    secret: str = "",
) -> dict:
    host = (
        Path(host_dir)
        if host_dir
        else Path(os.environ.get("LOCALAPPDATA", str(Path.home()))) / "QmtCli"
    )
    steps: list[dict] = []
    root = Path(qmt_root) if qmt_root else None
    steps.append(
        _step(
            "qmt_root",
            bool(root and (root / "python").is_dir()),
            str(root) if root else "pass --qmt-root (client install dir)",
        )
    )

    report = {
        "ok": False,
        "host_dir": str(host),
        "account": account,
        "applied": apply,
        "steps": steps,
        "manual_steps": [step.format(root=root or "<qmt-root>") for step in MANUAL_STEPS],
    }
    try:
        bundle, expected = _verified_bundle(bridge_src)
    except (OSError, ValueError) as exc:
        steps.append(_step("bridge_source", False, f"bridge bundle not verified: {exc}"))
        return report
    digest = expected[BRIDGE_ENTRY]
    steps.append(_step("bridge_source", True, f"{bridge_src or _shipped_source()} sha256={digest}"))

    if root is not None and (root / "python").is_dir():
        target = root / "python" / STRATEGY_FILENAME
        if target.is_file() and _sha256(target) == digest:
            steps.append(_step("strategy_file", True, f"{target} already current"))
        elif apply:
            existed = target.is_file()
            target.write_bytes(bundle[BRIDGE_ENTRY])
            steps.append(
                _step(
                    "strategy_file",
                    _sha256(target) == digest,
                    f"{target} {'overwritten' if existed else 'copied'}",
                )
            )
        elif target.is_file():
            steps.append(
                _step("strategy_file", False, f"{target} DIFFERS (rerun with --apply to overwrite)")
            )
        else:
            steps.append(
                _step("strategy_file", False, f"{target} absent (rerun with --apply to copy)")
            )
    elif root is None:
        steps.append(_step("strategy_file", False, "unknown: no qmt_root"))

    exe = release_path(host)
    exe_ok = exe.is_file() and _sha256(exe) == FIXED_RELEASE_SHA256
    steps.append(
        _step(
            "fixed_release",
            exe_ok,
            f"{exe} expected sha256 {FIXED_RELEASE_SHA256}" if not exe_ok else str(exe),
        )
    )

    resource = host / "daqmt"
    connection = resource / "connection.json"
    if not connection.is_file() and apply and exe_ok:
        steps.append(_run_setup(exe, account, port))
    steps.append(
        _step(
            "connection",
            connection.is_file(),
            str(connection)
            if connection.is_file()
            else f"run: {exe} setup --account {account} --port {port}",
        )
    )
    if connection.is_file() and apply:
        added = _ensure_trading_config(connection)
        steps.append(
            _step(
                "trading_config",
                True,
                ", ".join(added) or "trading keys present: " + ", ".join(TRADING_DEFAULTS),
            )
        )
    pinned = _pinned_assets(connection)
    states = _asset_states(resource, expected, pinned)
    if apply and pinned is not None and any(not state["ok"] for state in states.values()):
        resource.mkdir(parents=True, exist_ok=True)
        for name, state in states.items():
            if not state["ok"]:
                (resource / name).write_bytes(bundle[name])
        steps.append(_retarget_assets(connection, expected))
        states = _asset_states(resource, expected, _pinned_assets(connection))
    steps.append(_asset_step(states))

    probe = _probe(base_url, secret, _connection_target(connection))
    if probe is not None:
        running = probe.get("bridge_sha256")
        fresh = running == digest
        detail = str(probe)
        if probe.get("reachable") and not fresh:
            detail = "running %s, shipped %s: restart the strategy in the client" % (
                running[:12] if running else "an unknown build",
                digest[:12],
            )
        steps.append(_step("bridge_live", bool(probe.get("reachable")) and fresh, detail))

    report["ok"] = all(step["ok"] for step in steps)
    return report
