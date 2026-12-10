#!/usr/bin/env python3
"""Exit 1 when 3ds/romfs/cacert.pem is missing or its Mozilla bundle is older than a year."""

import datetime
import pathlib
import re
import sys

STAMP = re.compile(r"^## Certificate data from Mozilla as of: (.+)$")
MAX_AGE_DAYS = 365


def main() -> int:
    path = pathlib.Path(__file__).resolve().parent / "romfs" / "cacert.pem"
    if not path.is_file():
        print(f"{path}: no CA bundle", file=sys.stderr)
        return 1

    stamp = None
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        match = STAMP.match(line)
        if match:
            stamp = match.group(1).strip()
            break
    if stamp is None:
        print(f"{path}: no 'Certificate data from Mozilla as of:' line", file=sys.stderr)
        return 1

    try:
        date = datetime.datetime.strptime(stamp, "%a %b %d %H:%M:%S %Y %Z")
    except ValueError:
        print(f"{path}: cannot parse the bundle date '{stamp}'", file=sys.stderr)
        return 1

    now = datetime.datetime.now(datetime.timezone.utc)
    age_days = (now - date.replace(tzinfo=datetime.timezone.utc)).days
    print(f"CA bundle dated {stamp} ({age_days} days old)")

    if age_days > MAX_AGE_DAYS:
        print(f"{path}: older than {MAX_AGE_DAYS} days", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())