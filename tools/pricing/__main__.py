from __future__ import annotations

import argparse
import sys
from datetime import datetime, timezone
from pathlib import Path

from .book import stamp
from .generate import ROOT, PricingError, build
from .update import update


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="python3 -m tools.pricing",
        description="Generate the price book (crates/pricing/src/generated.rs and prices.json) from the vendored catalog, "
        "or bring the published price file up to date.",
    )
    commands = parser.add_subparsers(dest="command", required=True)
    generate = commands.add_parser("generate", help="write the generated Rust table and the same book as a file")
    generate.add_argument(
        "--check",
        action="store_true",
        help="fail if either committed file is stale instead of writing them",
    )
    scheduled = commands.add_parser(
        "update",
        help="commit to the published price file what two of three public lists agree on, and print the new questions",
    )
    scheduled.add_argument("lists", type=Path, help="the folder of genai-prices.json, models.dev.json and LiteLLM.json")
    scheduled.add_argument("published", type=Path, help="a checkout of the branch the price file is on")
    args = parser.parse_args(argv)
    now = stamp(datetime.now(timezone.utc))
    if args.command == "update":
        for question in update(args.lists, args.published, now):
            print(question)
        return 0
    try:
        for path, text in build(now).items():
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
