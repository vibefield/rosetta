"""Bring the published price file up to date: the script of the scheduled job.

Three public lists say what models cost. A price changes here when two of them
say the same, so a mistake in one changes nothing. What no two of them agree on
is a question for a person.

The published file is on a branch of its own: the book of this checkout and
what the job has found since. It never loses a name or a price, because a
daemon refuses a file that has (`Book::replaces` in crates/pricing).
"""

from __future__ import annotations

import json
import re
import subprocess
import tomllib
from datetime import date, timedelta
from decimal import Decimal
from itertools import combinations
from pathlib import Path
from typing import Any, Iterator

from . import book, generate

# A price as the file writes it: a number, or `{"base": …, "above": [[start, price], …]}`.
Rate = int | dict[str, Any]
# A price as a list writes it, and what it is above each prompt size.
Listed = dict[str, tuple[Any, list[tuple[int, Any]]]]
# What each list says of a creator's model, unit by unit.
Said = dict[tuple[str, str], dict[str, dict[str, Rate]]]

# Each unit in genai-prices, in models.dev and in LiteLLM.
UNITS = {
    "input": ("input_mtok", "input", "input_cost_per_token"),
    "output": ("output_mtok", "output", "output_cost_per_token"),
    "cache_read": ("cache_read_mtok", "cache_read", "cache_read_input_token_cost"),
    "cache_write": ("cache_write_mtok", "cache_write", "cache_creation_input_token_cost"),
    "cache_write_1h": ("cache_write_1h_mtok", None, "cache_creation_input_token_cost_above_1hr"),
}

# Each creator in models.dev and in LiteLLM (genai-prices names them as the
# book does), and how its own models are named: a list also has what a creator
# resells, at a price that is not the model's own.
CREATORS = {
    "anthropic": ("anthropic", "anthropic", "claude"),
    "openai": ("openai", "openai", ""),
    "x-ai": ("xai", "xai", "grok"),
    "google": ("google", "gemini", "gemini|gemma"),
    "moonshotai": ("moonshotai", "moonshot", "kimi|moonshot"),
    "deepseek": ("deepseek", "deepseek", "deepseek"),
    "mistral": ("mistral", "mistral", ".*[sx]tral"),
    "zai": ("zai", "zai", "glm"),
    "minimax": ("minimax", "minimax", r"minimax|m\d"),
    "alibaba": ("alibaba", "dashscope", "qwen"),
}


def _genai(file: Any, now: str) -> Iterator[tuple[str, str, Listed]]:
    for creator in file:
        for model in creator["models"] if creator["id"] in CREATORS else []:
            periods = model["prices"] if isinstance(model["prices"], list) else [{"prices": model["prices"]}]
            prices: dict[str, Any] = {}
            for period in periods:
                window = period.get("constraint") or {}
                if "start_time" in window:
                    prices = {}  # a price by the hour, which no other list can say
                    break
                if window.get("start_date", "") <= now[:10]:
                    prices = period["prices"]
            listed: Listed = {}
            for unit, (key, _, _) in UNITS.items():
                if isinstance(price := prices.get(key), dict):
                    listed[unit] = price["base"], [(step["start"], step["price"]) for step in price["tiers"]]
                elif price:
                    listed[unit] = price, []
            yield creator["id"], model["id"], listed


def _models_dev(file: Any, _now: str) -> Iterator[tuple[str, str, Listed]]:
    for creator, (theirs, _, _) in CREATORS.items():
        for model in file[theirs]["models"].values():
            cost = model.get("cost") or {}
            steps = [step for step in cost.get("tiers", []) if step["tier"]["type"] == "context"]
            yield creator, model["id"], {
                unit: (cost[key], [(step["tier"]["size"], step[key]) for step in steps if step.get(key)])
                for unit, (_, key, _) in UNITS.items()
                if cost.get(key)
            }


def _litellm(file: Any, now: str) -> Iterator[tuple[str, str, Listed]]:
    creators = {theirs: creator for creator, (_, theirs, _) in CREATORS.items()}
    for path, row in file.items():
        theirs = row.get("litellm_provider")
        if theirs not in creators:
            continue
        for step in row.get("scheduled_pricing", []):
            if step["effective_at"] <= now:
                row = row | step
        # OpenAI's long cache write lasts 12 hours. The book has one long write.
        row = {field.replace("_above_12hr", "_above_1hr"): price for field, price in row.items()}
        listed: Listed = {}
        for unit, (_, _, key) in UNITS.items():
            if row.get(key):
                sizes = {re.fullmatch(rf"{key}_above_(\d+)k_tokens", field): price for field, price in row.items()}
                listed[unit] = row[key], sorted((int(size[1]) * 1000, sizes[size]) for size in sizes if size)
        yield creators[theirs], path.removeprefix(f"{theirs}/"), listed


# Each list: how it is read, what a dollar in it is per token, and where it is.
LISTS = {
    "genai-prices": (_genai, 10**6, "https://github.com/pydantic/genai-prices"),
    "models.dev": (_models_dev, 10**6, "https://models.dev/api.json"),
    "LiteLLM": (_litellm, 10**12, "https://github.com/BerriAI/litellm"),
}


def _rate(creator: str, base: Any, steps: list[tuple[int, Any]], scale: int) -> Rate:
    """A listed price in whole pico-USD per token, as the file writes it."""
    # The book's step begins above its start. xAI's begins at 200,000 tokens,
    # so it starts at 199,999, as genai-prices has it already.
    shift = creator == "x-ai"
    above = [[start - 1 if shift and start % 1000 == 0 else start, round(price * scale)] for start, price in steps]
    return {"base": round(base * scale), "above": above} if above else round(base * scale)


def read(folder: Path, now: str) -> Said:
    """What each list says now of each creator's own models."""
    said: Said = {}
    for source, (reader, scale, _) in LISTS.items():
        file = json.loads((folder / f"{source}.json").read_text(), parse_float=Decimal)
        for creator, name, listed in reader(file, now):
            if listed and re.match(CREATORS[creator][2], name.lower()):
                rates = {unit: _rate(creator, base, steps, scale) for unit, (base, steps) in listed.items()}
                said.setdefault((creator, name.lower()), {})[source] = rates
    return said


def _voices(rows: dict[str, dict[str, Rate]], unit: str) -> dict[str, Rate]:
    return {source: rates[unit] for source, rates in rows.items() if unit in rates}


def _agreed(voices: dict[str, Rate]) -> Rate | None:
    """What two of the lists say. Three lists cannot hold two such pairs."""
    return next((one for one, other in combinations(voices.values(), 2) if one == other), None)


def _base(rate: Rate) -> int:
    return rate["base"] if isinstance(rate, dict) else rate


def _dollars(rate: Rate) -> str:
    """A price per million tokens."""
    steps = rate["above"] if isinstance(rate, dict) else []
    above = [f" (${Decimal(price) / 10**6:f} above {start:,})" for start, price in steps]
    return f"${Decimal(_base(rate)) / 10**6:f}" + "".join(above)


def _question(model: str, asked: dict[str, dict[str, Rate]]) -> str:
    units = [f"{unit} " + ", ".join(f"{who} {_dollars(rate)}" for who, rate in said.items()) for unit, said in asked.items()]
    return f"- `{model}`: " + "; ".join(units)


def _period(start: str | None, prices: dict[str, Any]) -> dict[str, Any]:
    units = (*generate.TOKEN_FIELDS, "web_search_call", "request")
    return ({"from": start} if start else {}) | {unit: prices[unit] for unit in units if unit in prices}


def settle(held: dict[str, Any], ours: dict[str, Any], said: Said, now: str, questions: list[str]) -> Iterator[str]:
    """Brings `held` to what two lists agree on, one model at a time, and says each change."""
    today = now[:10]
    week_ago = (date.fromisoformat(today) - timedelta(days=7)).isoformat()
    # The latest steps that this repository dated ahead. A list may take days
    # to notice one, and until then it still says the price before.
    ahead = {
        (model["id"], period["from"])
        for model in ours["models"]
        for period in model["periods"]
        if period.get("from", "") > week_ago
    }
    for model in list(held["models"]):
        rows, periods = said.get((model["provider"], model["id"].lower())), model["periods"]
        begun = [index for index, period in enumerate(periods) if period.get("from", "") <= today]
        if not rows or not begun or any("daily_s" in period for period in periods):
            continue
        at = begun[-1]
        last, moves, asked = periods[at], {}, {}
        for unit in UNITS:
            voices, old = _voices(rows, unit), last.get(unit)
            new = _agreed(voices)
            everyone = ({"ours": old} if old is not None else {}) | voices
            if new is None:
                ask = any(one != other for one, other in combinations(everyone.values(), 2))
            else:
                late = (model["id"], last.get("from")) in ahead and new == periods[at - 1].get(unit)
                tenfold = old is not None and not _base(old) < 10 * _base(new) < 100 * _base(old)
                ask = new != old and (late or tenfold)
            if ask:
                asked[unit] = everyone
            elif new is not None and new != old:
                moves[unit] = new
        if asked:
            questions.append(_question(model["id"], asked))
        if not moves:
            continue
        # A price that moved is new from today; one nobody knew was so before.
        start = today if any(unit in last for unit in moves) else last.get("from")
        periods[at if start == last.get("from") else at + 1 : at + 1] = [_period(start, last | moves)]
        yield f"{model['id']}: " + "; ".join(
            f"{unit} " + (f"{_dollars(last[unit])} -> " if unit in last else "") + _dollars(rate)
            for unit, rate in moves.items()
        )

    names = {name for model in held["models"] for name in model["names"]}
    for (creator, name), rows in sorted(said.items()):
        undated = re.sub(r"-(\d{8}|\d{4}-\d{2}-\d{2})$", "", name)
        rows = {source: rates for source, rates in rows.items() if "input" in rates and "output" in rates}
        known = names & {name, undated} or (creator, name) in generate.EXCLUDED_UPSTREAM
        if known or len(rows) < 2 or not generate.is_plain_id(name):
            continue
        voices = {unit: _voices(rows, unit) for unit in UNITS}
        prices = {unit: rate for unit in UNITS if (rate := _agreed(voices[unit])) is not None}
        if asked := {unit: voices[unit] for unit in ("input", "output") if unit not in prices}:
            questions.append(_question(name, asked))
            continue
        names.add(name)
        held["models"].append(
            {"provider": creator, "id": name, "name": name, "names": [name], "periods": [_period(None, prices)]}
        )
        yield f"{name}, new: " + "; ".join(f"{unit} {_dollars(rate)}" for unit, rate in prices.items())


def carry(ours: dict[str, Any], held: dict[str, Any]) -> dict[str, Any]:
    """This checkout's book, with what the published one knows beyond it."""
    # What the job found before this checkout last took genai-prices is for
    # this checkout to say.
    taken = tomllib.loads(generate.UPSTREAM_SOURCE.read_text())["retrieved"]
    models = {(model["provider"], model["id"]): model for model in ours["models"]}
    names = {name for model in ours["models"] for name in model["names"]}
    for theirs in held["models"]:
        spare = [name for name in theirs["names"] if name not in names]
        model = models.get((theirs["provider"], theirs["id"]))
        if model is None:
            if spare:
                ours["models"].append(theirs | {"names": spare})
            continue
        model["names"] += spare
        known = {unit for period in model["periods"] for unit in period}
        first = {unit: rate for period in reversed(theirs["periods"]) for unit, rate in period.items()}
        for period in model["periods"]:
            period |= {unit: first[unit] for unit in UNITS if unit in first and unit not in known}
        since = max(taken, model["periods"][-1].get("from", ""))
        model["periods"] += [period for period in theirs["periods"] if period.get("from", "") > since]
    lists = [("rosetta price book", "crates/pricing/src/prices.json", ours["date"], ours["hash"], "rosetta")]
    lists += [(name, url, "", "", "MIT") for name, (_, _, url) in LISTS.items()]
    ours["sources"] += [dict(zip(("name", "url", "revision", "sha256", "license"), row)) for row in lists]
    return ours


def update(lists: Path, published: Path, now: str) -> list[str]:
    """Commits each change to the published file, and returns the questions nobody has been asked yet."""

    def commit(path: Path, text: str, message: str) -> None:
        path.write_text(text)
        for command in (["add", path.name], ["commit", "--quiet", "--message", message]):
            subprocess.run(["git", "-C", str(published), *command], check=True)

    file, asked = published / "prices.json", published / "questions.md"
    ours = book.load(generate.BOOK.read_text())
    held = book.load((file if file.exists() else generate.BOOK).read_text())
    if all(source["sha256"] != ours["hash"] for source in held["sources"]):
        held = carry(book.load(generate.BOOK.read_text()), held)
        commit(file, book.dump(held, now), f"The price book of this repository, {ours['date']}")
    questions: list[str] = []
    for change in settle(held, ours, read(lists, now), now, questions):
        commit(file, book.dump(held, now), change)
    before = asked.read_text().splitlines() if asked.exists() else []
    if questions != before:
        commit(asked, "".join(f"{line}\n" for line in questions), "What no two of the lists agree on")
    return [line for line in questions if line not in before]
