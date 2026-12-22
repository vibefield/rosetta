from __future__ import annotations

import argparse
import sys
from datetime import datetime, timezone

from .book import stamp
from .generate import ROOT, PricingError, build


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="python3 -m tools.pricing",
        description="Generate the price book (crates/pricing/src/generated.rs and prices.json) from the vendored catalog.",
    )
    commands = parser.add_subparsers(dest="command", required=True)
    generate = commands.add_parser("generate", help="write the generated Rust table and the same book as a file")
    generate.add_argument(
        "--check",
        action="store_true",
        help="fail if either committed file is stale instead of writing them",
    )
    args = parser.parse_args(argv)
    try:
        for path, text in build(stamp(datetime.now(timezone.utc))).items():
            name = path.relative_to(ROOT)
            if not args.check:
                path.write_text(text)
                print(f"wrote {name}")
            elif not path.exists() or path.read_text() != text:
                print(f"{name} is stale; run `python3 -m tools.pricing generate`", file=sys.stderr)
                return 1
            else:
                print(f"{name} is current")
    except PricingError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
