"""The scheduled job against rows the three lists had on 2026-12-22."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from tools.pricing import book, generate
from tools.pricing.update import LISTS, update

RECORDED = Path(__file__).parent / "recorded"
LUNA = {"models.dev": ("openai", "models", "gpt-5.6-luna", "cost"), "LiteLLM": ("gpt-5.6-luna",)}
GIT = {f"GIT_{who}_{what}": "job" for who in ("AUTHOR", "COMMITTER") for what in ("NAME", "EMAIL")}


class UpdateTests(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.published = self.root / "published"
        (self.root / "lists").mkdir()
        self.lists = {name: json.loads((RECORDED / f"{name}.json").read_text()) for name in LISTS}
        self.ours = book.load((RECORDED / "prices.json").read_text())
        self.taken = "2026-12-22"
        for patch in (
            mock.patch.dict(os.environ, GIT | {"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}),
            mock.patch.object(generate, "BOOK", self.root / "ours.json"),
            mock.patch.object(generate, "UPSTREAM_SOURCE", self.root / "SOURCE.toml"),
        ):
            patch.start()
            self.addCleanup(patch.stop)
        subprocess.run(["git", "init", "--quiet", str(self.published)], check=True)

    def run_at(self, now: str) -> tuple[list[str], list[str]]:
        """One run: the changes it committed and the questions it asked."""
        for name, rows in self.lists.items():
            (self.root / "lists" / f"{name}.json").write_text(json.dumps(rows))
        generate.BOOK.write_text(book.dump(self.ours, self.ours["date"]))
        generate.UPSTREAM_SOURCE.write_text(f'retrieved = "{self.taken}"\n')
        asked = update(self.root / "lists", self.published, now)
        log = ["git", "-C", str(self.published), "log", "--reverse", "--format=%s", "--", "prices.json"]
        subjects = subprocess.run(log, check=True, capture_output=True, text=True).stdout.splitlines()
        seen, self.seen = getattr(self, "seen", 0), len(subjects)
        return subjects[seen:], asked

    def model(self, name: str) -> dict:
        models = book.load((self.published / "prices.json").read_text())["models"]
        return next(model for model in models if model["id"] == name)

    def list_luna(self, change, *sources: str) -> None:
        """Changes GPT-5.6 Luna's row in some of the lists."""
        for source in sources:
            row = self.lists[source]
            for key in LUNA[source]:
                row = row[key]
            change(row)

    def cut_luna(self, factor: float, *sources: str) -> None:
        def cut(row: dict) -> None:
            for key, value in row.items():
                if key in ("input", "input_cost_per_token"):
                    row[key] = value * factor

        self.list_luna(cut, *sources)

    def test_a_day_on_which_little_changed(self) -> None:
        changes, asked = self.run_at("2026-12-22T06:23:00Z")
        self.assertEqual(
            changes,
            [
                "The price book of this repository, 2026-12-22T05:12:37Z",
                "qwen3.8-max: cache_read $0.25",
                "gpt-6-luna-healthcare, new: input $0.1 ($0.2 above 272,000); output $0.5 ($0.75 above 272,000); "
                "cache_read $0.01 ($0.02 above 272,000); cache_write $0.125 ($0.25 above 272,000)",
            ],
        )
        # Not: xAI's step, which two lists write as 200,000 and one as 199,999;
        # Gemini 3.8 Flash, at January's price in models.dev alone; DeepSeek
        # Flash, priced by the hour; Gemma's zero; Haiku 4.5 under its dated
        # name; Alibaba's price for a GLM model.
        self.assertEqual([line.split("`")[1] for line in asked], ["gpt-5.6-cyber"])
        self.assertIn("cache_read ours $1.25, genai-prices $1.25, LiteLLM $1.25 ($2.5 above 272,000)", asked[0])
        self.assertEqual(self.model("qwen3.8-max")["periods"], [{"input": 2_000_000, "output": 6_000_000, "cache_read": 250_000}])
        self.assertEqual(self.run_at("2026-12-22T12:23:00Z"), ([], []))

    def test_a_cut_in_two_lists_is_a_period_from_that_day(self) -> None:
        self.run_at("2026-12-22T06:23:00Z")
        before = self.model("gpt-5.6-luna")["periods"]
        self.cut_luna(0.5, "LiteLLM")
        self.assertEqual(self.run_at("2026-12-24T00:23:00Z"), ([], []))
        self.cut_luna(0.5, "models.dev")
        changes, _ = self.run_at("2026-12-24T06:23:00Z")
        self.assertEqual(changes, ["gpt-5.6-luna: input $0.2 ($0.4 above 272,000) -> $0.1 ($0.4 above 272,000)"])
        cut = before[-1] | {"from": "2026-12-24", "input": {"base": 100_000, "above": [[272_000, 400_000]]}}
        self.assertEqual(self.model("gpt-5.6-luna")["periods"], [*before, cut])
        # Again on the same day: one period, with the last price.
        self.cut_luna(0.5, "models.dev", "LiteLLM")
        self.run_at("2026-12-24T12:23:00Z")
        self.assertEqual([p.get("from") for p in self.model("gpt-5.6-luna")["periods"]], [None, "2026-07-30", "2026-12-24"])
        self.assertEqual(self.model("gpt-5.6-luna")["periods"][-1]["input"]["base"], 50_000)

    def test_a_tenfold_move_is_a_question_asked_once(self) -> None:
        self.run_at("2026-12-22T06:23:00Z")
        self.cut_luna(0.1, "models.dev", "LiteLLM")
        changes, asked = self.run_at("2026-12-22T12:23:00Z")
        self.assertEqual(changes, [])
        self.assertEqual(len(asked), 1)
        self.assertIn("`gpt-5.6-luna`: input ours $0.2 ($0.4 above 272,000), genai-prices $0.2", asked[0])
        self.assertEqual(self.run_at("2026-12-22T18:23:00Z"), ([], []))

    def test_a_list_that_dates_a_price_ahead_is_heard_on_that_day(self) -> None:
        def later(row: dict) -> None:
            row["scheduled_pricing"] = [{"effective_at": "2026-12-24T08:00:00Z", "output_cost_per_token": 1e-06}]

        self.list_luna(later, "LiteLLM")
        self.list_luna(lambda row: row.update(output=1), "models.dev")
        self.run_at("2026-12-22T06:23:00Z")
        self.assertEqual(self.run_at("2026-12-24T06:23:00Z")[0], [])
        change = "gpt-5.6-luna: output $1.2 ($1.8 above 272,000) -> $1 ($1.8 above 272,000)"
        self.assertEqual(self.run_at("2026-12-24T12:23:00Z")[0], [change])

    def test_a_price_dated_here_waits_a_week_for_the_lists(self) -> None:
        # Two lists were half a day late to GPT-5.6 Sol's announced rise, which
        # this repository had dated.
        sol = next(model for model in self.ours["models"] if model["id"] == "gpt-5.6-sol")
        rise = sol["periods"][-1]
        self.assertEqual(rise["from"], "2026-12-01")
        rise["from"] = "2026-12-23"
        genai = next(creator for creator in self.lists["genai-prices"] if creator["id"] == "openai")["models"]
        next(model for model in genai if model["id"] == "gpt-5.6-sol")["prices"].pop()
        self.lists["models.dev"]["openai"]["models"]["gpt-5.6-sol"]["cost"]["input"] = 4
        self.lists["models.dev"]["openai"]["models"]["gpt-5.6-sol"]["cost"]["tiers"][0]["input"] = 8
        self.run_at("2026-12-22T06:23:00Z")
        changes, asked = self.run_at("2026-12-23T00:23:00Z")
        self.assertEqual(changes, [])
        self.assertIn("`gpt-5.6-sol`: input ours $5 ($10 above 272,000), genai-prices $4", asked[0])
        self.assertEqual(self.run_at("2026-12-29T18:23:00Z"), ([], []))
        self.assertIn("gpt-5.6-sol: input $5", self.run_at("2026-12-30T00:23:00Z")[0][0])

    def test_a_newer_book_here_keeps_what_the_job_found_since(self) -> None:
        self.run_at("2026-12-22T06:23:00Z")
        self.cut_luna(0.5, "models.dev", "LiteLLM")
        self.run_at("2026-12-24T06:23:00Z")
        # The lists forget a model and a price. The next book here knows
        # neither, and was made before the run that found the cut.
        del self.lists["LiteLLM"]["gpt-6-luna-healthcare"]
        del self.lists["LiteLLM"]["dashscope/qwen3.8-max"]
        self.ours["date"] = "2026-12-23T00:00:00Z"
        self.ours["models"][0]["name"] = "Haiku, renamed here"
        changes, _ = self.run_at("2026-12-26T06:23:00Z")
        self.assertEqual(changes, ["The price book of this repository, 2026-12-23T00:00:00Z"])
        self.assertEqual(self.model("claude-haiku-4-5")["name"], "Haiku, renamed here")
        self.assertEqual(self.model("gpt-6-luna-healthcare")["names"], ["gpt-6-luna-healthcare"])
        self.assertEqual(self.model("qwen3.8-max")["periods"][0]["cache_read"], 250_000)
        self.assertEqual(self.model("gpt-5.6-luna")["periods"][-1]["from"], "2026-12-24")
        # Once genai-prices is taken anew, what was found before is this repository's to say.
        self.taken, self.ours["date"] = "2026-12-28", "2026-12-28T00:00:00Z"
        self.cut_luna(2, "models.dev", "LiteLLM")
        self.run_at("2026-12-28T06:23:00Z")
        self.assertEqual(self.model("gpt-5.6-luna")["periods"][-1]["from"], "2026-07-30")


if __name__ == "__main__":
    unittest.main()
