"""The price book's file: how it is laid out, hashed and read.

`generate` writes the book the binary is built with; `update` writes the newer
ones the scheduled job publishes. `rosetta_pricing::Book` reads both.

Every price period is one line, so a changed price is a one-line diff. A token
price is in micro-USD per million tokens, which is pico-USD per token; a price
per search or per request is in pico-USD.
"""

from __future__ import annotations

import hashlib
import json
from datetime import datetime, timezone
from typing import Any

FORMAT = 1


def stamp(at: datetime) -> str:
    """The one form a book's date takes, so that two of them compare as text."""
    return at.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def dump(book: dict[str, Any], date: str) -> str:
    """The file's text. Its hash is the SHA-256 of that text with the hash left empty."""

    def line(value: Any) -> str:
        return json.dumps(value, ensure_ascii=False)

    def rows(key: str) -> str:
        return f'  "{key}": [\n' + ",\n".join(f"    {line(row)}" for row in book[key]) + "\n  ]"

    models = []
    for model in book["models"]:
        head = {key: value for key, value in model.items() if key != "periods"}
        periods = ",\n".join(f"      {line(period)}" for period in model["periods"])
        models.append(f'    {line(head)[:-1]}, "periods": [\n{periods}\n    ]}}')
    parts = [
        f'  "format": {FORMAT}',
        f'  "date": {line(date)}',
        '  "hash": ""',
        rows("sources"),
        '  "models": [\n' + ",\n".join(models) + "\n  ]",
        rows("tiers"),
        rows("routes"),
    ]
    text = "{\n" + ",\n".join(parts) + "\n}\n"
    digest = hashlib.sha256(text.encode()).hexdigest()
    return text.replace('"hash": ""', f'"hash": "{digest}"', 1)


def load(text: str) -> dict[str, Any]:
    return json.loads(text)
