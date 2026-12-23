from __future__ import annotations

import hashlib
import unittest
from decimal import Decimal
from unittest import mock

from tools.pricing import book, generate

NOW = "2099-01-01T00:00:00Z"


class GenerateTests(unittest.TestCase):
    def test_committed_files_are_current(self) -> None:
        for path, text in generate.build(NOW).items():
            self.assertTrue(path.read_text() == text, f"{path.name} is stale")

    def test_the_book_is_dated_when_it_changes_and_only_then(self) -> None:
        committed = book.load(generate.BOOK.read_text())
        catalog = generate.load()
        catalog.models[0].periods[0].prices["input"] = generate.Rate(1)
        with mock.patch.object(generate, "load", return_value=catalog):
            changed = generate.build(NOW)
        self.assertEqual(book.load(changed[generate.BOOK])["date"], NOW)
        self.assertIn(f'DATE: &str = "{NOW}"', changed[generate.GENERATED])
        self.assertNotEqual(committed["date"], NOW)

    def test_the_file_carries_the_hash_of_its_own_text(self) -> None:
        text = generate.BOOK.read_text()
        digest = book.load(text)["hash"]
        self.assertEqual(hashlib.sha256(text.replace(digest, "").encode()).hexdigest(), digest)

    def test_prices_convert_exactly_or_fail(self) -> None:
        self.assertEqual(generate._exact(Decimal("3.75"), generate.MTOK, "t"), 3_750_000)
        self.assertEqual(generate._exact(Decimal("0.0375"), generate.MTOK, "t"), 37_500)
        with self.assertRaises(generate.PricingError):
            generate._exact(Decimal("0.0000001"), generate.MTOK, "t")
        with self.assertRaises(generate.PricingError):
            generate._exact(0.075, generate.MTOK, "t")
        # A zero is a price nobody knows, never a free one.
        with self.assertRaises(generate.PricingError):
            generate._exact(Decimal(0), generate.MTOK, "t")

    def test_prefix_literals_are_exact_aliases_only(self) -> None:
        clause = {"or": [{"starts_with": "claude-opus-5"}, {"regex": "^x$"}, {"contains": "opus"}]}
        self.assertEqual(generate._match_aliases(clause), ["claude-opus-5"])
        self.assertFalse(generate.is_plain_id("claude-sonnet-4@"))
        self.assertFalse(generate.is_plain_id("ft:gpt-3.5-turbo-"))
        self.assertTrue(generate.is_plain_id("gpt-5.6-sol"))

    def test_constraints_and_tiers(self) -> None:
        self.assertEqual(generate._constraint({"start_date": "1970-01-11"}, "t"), ("from_day", 10))
        self.assertEqual(
            generate._constraint({"start_time": "16:30:00Z", "end_time": "00:30:00+08:00"}, "t"),
            ("time_of_day", (59_400, 59_400)),
        )
        rate = generate._rate({"base": Decimal("2.5"), "tiers": [{"start": 271999, "price": Decimal("5")}]}, generate.MTOK, "t")
        self.assertEqual(rate, generate.Rate(2_500_000, ((271_999, 5_000_000),)))
        with self.assertRaises(generate.PricingError):
            generate._constraint({"start_date": "2026-01-01", "start_time": "00:00:00Z"}, "t")

    def test_catalog_invariants(self) -> None:
        catalog = generate.load()
        by_alias = {alias: catalog.models[index] for alias, index in catalog.aliases.items()}
        self.assertEqual(by_alias["claude-opus-5"].id, "claude-opus-5")
        # Exact matching: Opus 5.5 is its own upstream model, never Opus 5.
        self.assertEqual(by_alias["claude-opus-5-5"].id, "claude-opus-5-5")
        self.assertEqual(by_alias["claude-opus-5.5"].id, "claude-opus-5-5")
        self.assertEqual(by_alias["k3"].id, "kimi-k3")
        self.assertEqual(by_alias["grok-4.7-build"].id, "grok-4.7")
        # Vertex's partner-model Claude entries never shadow Anthropic's own.
        self.assertEqual(by_alias["claude-opus-4-6"].provider, "anthropic")
        self.assertTrue(all(rule["source"] for rule in catalog.tier_rules))
        # A [[patch]] completes an upstream model's rates in every period.
        kimi = by_alias["kimi-k3"]
        for period in kimi.periods:
            self.assertEqual(period.prices["cache_write_1h"], generate.Rate(6_000_000))
            self.assertEqual(period.prices["input"], generate.Rate(3_000_000))
        # `tiers = [...]` expands to one rule per spelling, dates carried along.
        fast = [rule for rule in catalog.tier_rules if rule["model"] == "gpt-5.5"]
        self.assertEqual({rule["tier"] for rule in fast}, {"priority", "fast"})
        self.assertTrue(all(rule["numerator"] == 5 and rule["denominator"] == 2 for rule in fast))
        dated = next(rule for rule in catalog.tier_rules if rule["model"] == "claude-opus-4-6")
        self.assertEqual(dated["from_day"], generate._day("2026-05-29", "t"))
        self.assertIsNone(dated["until_day"])
        route = next(rule for rule in catalog.route_rules if rule["route"] == "anthropic/us")
        self.assertIn("claude-opus-5-5", route["models"])
        self.assertNotIn("claude-haiku-4-5", route["models"])

    def test_rule_windows_and_days(self) -> None:
        self.assertEqual(generate._day("1970-01-11", "t"), 10)
        self.assertEqual(generate._rule_window({"from": "2026-05-29"}, "t"), (20_602, None))
        with self.assertRaises(generate.PricingError):
            generate._rule_window({"from": "2026-05-29", "until": "2026-05-29"}, "t")
        with self.assertRaises(generate.PricingError):
            generate._day(20_602, "t")


if __name__ == "__main__":
    unittest.main()
