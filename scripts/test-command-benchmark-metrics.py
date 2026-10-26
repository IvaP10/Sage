#!/usr/bin/env python3
"""Pure checks for corpus accounting and the strict verified latency budget."""
import importlib.util
from pathlib import Path
import unittest


spec = importlib.util.spec_from_file_location("metrics", Path(__file__).with_name("aggregate-command-benchmark.py"))
metrics = importlib.util.module_from_spec(spec)
spec.loader.exec_module(metrics)


class BenchmarkMetricsTests(unittest.TestCase):
    def test_current_plain_corpus_has_no_fixed_count(self):
        source = (Path(__file__).resolve().parent.parent / "Commands.txt").read_text()
        rows = metrics.corpus_rows(source)
        self.assertEqual([r["command"] for r in rows], [s.strip() for s in source.splitlines() if s.strip()])
        self.assertEqual([r["number"] for r in rows], list(range(1, len(rows) + 1)))
        for source in ["=== BASIC ===\n001. Old command", "001. Old command", ""]:
            with self.subTest(source=source), self.assertRaises(ValueError):
                metrics.corpus_rows(source)
        self.assertEqual(metrics.corpus_rows("Alpha\n\nBeta")[1]["source_line"], 3)

    def test_strict_budget_does_not_count_unexecuted_or_unverified_rows(self):
        corpus = [{"number": n, "section": "COMMANDS", "command": f"command {n}"} for n in range(1, 5)]
        raw = [{**corpus[i], "verified": i != 2, "status": "succeeded" if i != 2 else "failed", "total_us": duration}
               for i, duration in enumerate((499_999, 500_000, 1))]
        rows = metrics.execution_rows(corpus, {"corpus_rows": raw})
        result = metrics.execution_metrics("COMMANDS", rows, "fixture")
        self.assertEqual((result["succeeded"], result["failed"], result["not_run"]), (2, 1, 1))
        self.assertEqual(result["under_500ms_count"], 1)
        self.assertEqual(result["at_or_above_500ms_count"], 1)
        self.assertIsNone(result["whole_section_accuracy_percent"])
        self.assertFalse(result["all_commands_verified_under_500ms"])
        self.assertEqual(rows[-1]["latency_status"], "not_measured")
        self.assertIsNone(rows[-1]["total_us"])

    def test_identity_duplicates_and_missing_timing_are_rejected(self):
        corpus = [{"number": 1, "section": "COMMANDS", "command": "arbitrary command"}]
        good = {**corpus[0], "verified": True, "status": "succeeded", "total_us": 10}
        for invalid in ([good, good], [{**good, "command": "different"}], [{**good, "total_us": None}], [{**good, "status": "failed"}]):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                metrics.execution_rows(corpus, {"corpus_rows": invalid})

    def test_complete_measured_set_can_pass(self):
        corpus = [{"number": 1, "section": "COMMANDS", "command": "arbitrary command"}]
        rows = metrics.execution_rows(corpus, {"corpus_rows": [{**corpus[0], "verified": True, "status": "succeeded", "total_us": 10}]})
        result = metrics.execution_metrics("COMMANDS", rows, "fixture")
        self.assertEqual(result["whole_section_accuracy_percent"], 100.0)
        self.assertTrue(result["all_commands_verified_under_500ms"])

    def test_independent_answer_checks(self):
        base = {"status": "answered", "actions_created": 0, "tool_results_created": 0,
                "clock_before": "2026-10-22T10:00:00.999+05:30", "clock_after": "2026-10-22T10:00:01.005+05:30"}
        for command, answer in (("What is 19 times 13?", "The result is 247."),
                                ("What's today's date?", "Today is Thursday, 2026-10-22."),
                                ("Show current date", "Today is Thursday, 2026-10-22."),
                                ("What time is it right now?", "It is 10:00:01 local time (UTC offset +05:30).")):
            row = {**base, "command": command, "answer": answer}
            self.assertTrue(metrics.verify_direct_answer(row))
            self.assertFalse(metrics.verify_direct_answer({**row, "answer": "Incorrect"}))
            self.assertFalse(metrics.verify_direct_answer({**row, "actions_created": 1}))
        self.assertFalse(metrics.verify_direct_answer({**base, "command": "What time is it right now?", "answer": "It is 10:00:02 local time (UTC offset +05:30)."}))


if __name__ == "__main__":
    unittest.main()
