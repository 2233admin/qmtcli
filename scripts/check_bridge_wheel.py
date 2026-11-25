"""Verify the built wheel ships the same bridge bytes bootstrap checks in a checkout."""

from pathlib import Path
import sys
from zipfile import ZipFile

from qmtcli.bootstrap import PINNED_ASSETS


def main(directory: Path) -> int:
    wheels = list(directory.glob("qmtcli-*.whl"))
    if len(wheels) != 1:
        print(f"expected one qmtcli wheel in {directory}, found {len(wheels)}", file=sys.stderr)
        return 1
    source = Path(__file__).resolve().parents[1] / "bridge"
    with ZipFile(wheels[0]) as wheel:
        entries = set(wheel.namelist())
        issues = []
        for name in PINNED_ASSETS:
            member = f"qmtcli/{name}"
            if member not in entries:
                issues.append(f"{member} is missing from the wheel")
            elif wheel.read(member) != (source / name).read_bytes():
                issues.append(f"{member} differs from bridge/{name}")
        if any(Path(entry).name == "connection.json" for entry in entries):
            issues.append("a local connection.json must never be packaged")
    for issue in issues:
        print(issue, file=sys.stderr)
    if issues:
        return 1
    print(f"{wheels[0].name}: {len(PINNED_ASSETS)} bridge assets match the checkout")
    return 0


if __name__ == "__main__":
    sys.exit(main(Path(sys.argv[1])))
