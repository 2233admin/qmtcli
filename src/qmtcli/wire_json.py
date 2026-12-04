"""Encode Python CLI, RPC, JSONL, and MCP payloads as strict JSON."""

from __future__ import annotations

import json
import math
from dataclasses import asdict, is_dataclass
from typing import Any

try:
    import numpy as _np
except ImportError:  # pragma: no cover - exercised only when numpy is absent
    _np = None
try:
    import pandas as _pd
except ImportError:  # pragma: no cover - exercised only when pandas is absent
    _pd = None


def _normalize(value: Any) -> Any:
    if isinstance(value, dict):
        return {key: _normalize(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_normalize(item) for item in value]
    if _pd is not None and (value is _pd.NaT or value is _pd.NA):
        return None
    if isinstance(value, float) or (_np is not None and isinstance(value, _np.floating)):
        number = float(value)
        return number if math.isfinite(number) else None
    return value


def _default(value: Any) -> Any:
    if _pd is not None and isinstance(value, _pd.DataFrame):
        if not isinstance(value.index, _pd.RangeIndex):
            value = value.reset_index()
        return _normalize(value.to_dict(orient="records"))
    if _pd is not None and isinstance(value, _pd.Series):
        return _normalize(value.to_dict())
    if _pd is not None and isinstance(value, _pd.Timestamp):
        return value.isoformat()
    if _np is not None and isinstance(value, _np.ndarray):
        return _normalize(value.tolist())
    if _np is not None and isinstance(value, _np.generic):
        return _normalize(value.item())
    if is_dataclass(value):
        return _normalize(asdict(value))
    if hasattr(value, "__dict__"):
        return _normalize(value.__dict__)
    if type(value).__module__.split(".")[0] == "xtquant":
        # SDK extension types without __dict__ expose data as public attributes.
        return _normalize(
            {
                name: attr
                for name in dir(value)
                if not name.startswith("_")
                for attr in [getattr(value, name, None)]
                if not callable(attr)
            }
        )
    return str(value)


def encode(value: Any, *, indent: int | None = None) -> str:
    """Normalize missing and non-finite values before enforcing strict JSON."""
    return json.dumps(
        _normalize(value), allow_nan=False, ensure_ascii=False, default=_default, indent=indent
    )
