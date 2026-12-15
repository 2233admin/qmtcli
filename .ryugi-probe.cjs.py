#!/usr/bin/env python3
"""Run one local ryugi CLI verb; argv comes from the command line, never a shell."""

from __future__ import annotations

import pathlib
import subprocess
import sys

APP = pathlib.Path(
    r"C:\Users\Administrator\.omp\plugins\cache\plugins\ryugi-dev___ryugi___1.105.8"
    r"\skills\artifacts\app"
)
CLI = APP / "ryugi.cjs"

if len(sys.argv) < 2:
    sys.exit("usage: ryugi.py <verb> [args...]")

proc = subprocess.run(
    ["node.exe", str(CLI), *sys.argv[1:]],
    cwd=APP,
    capture_output=True,
    text=True,
    timeout=90,
    check=False,
)
print(f"exit={proc.returncode}")
print(proc.stdout)
if proc.stderr:
    print("--- stderr ---")
    print(proc.stderr)
