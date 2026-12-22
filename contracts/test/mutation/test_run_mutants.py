"""The runner's verdicts, from forge's exit and report alone. Run as a script: it fails when a
test is skipped or none ran, which `python3 -m unittest` would report as a pass."""

import json
import pathlib
import sys
import tempfile
import types
import unittest

import run_mutants

BASELINE = {"S a": ("Success", None), "S b": ("Success", 256)}


def result(status, runs=None, reason=None):
    kind = {"Fuzz": {"runs": runs}} if runs is not None else {"Unit": {"gas": 1}}
    return {"status": status, "reason": reason, "kind": kind}


INTERRUPTED = result("Skipped", reason="interrupted")


def report(results, suite="S"):
    return json.dumps({suite: {"test_results": results}})


class Verdicts(unittest.TestCase):
    def verdict(self, returncode, results, suite="S"):
        def forge(args, cwd):
            out = "" if args[0] == "build" or results is None else report(results, suite)
            return types.SimpleNamespace(returncode=0 if args[0] == "build" else returncode, stdout=out, stderr="")

        run_mutants.forge = forge
        with tempfile.TemporaryDirectory() as tmp:
            (pathlib.Path(tmp) / "f.sol").write_text("x")
            return run_mutants.run_mutant(("m", "f.sol", ("x", "y")), pathlib.Path(tmp), {"f.sol": "x"}, BASELINE)[1]

    def test_survives_only_when_the_run_matches_the_baseline(self):
        ok = {"a": result("Success"), "b": result("Success", 256)}
        self.assertEqual(self.verdict(0, ok), "survived")
        self.assertEqual(self.verdict(0, {**ok, "b": result("Success", 1)}), "error")
        self.assertEqual(self.verdict(0, {**ok, "b": result("Skipped")}), "error")
        self.assertEqual(self.verdict(0, {"a": result("Success")}), "error")
        self.assertEqual(self.verdict(0, {**ok, "c": result("Success")}), "error")
        self.assertEqual(self.verdict(0, {}), "error")
        self.assertEqual(self.verdict(0, None), "error")

    def test_kills_only_on_a_baseline_test_failing(self):
        self.assertEqual(self.verdict(1, {"a": result("Failure")}), "killed")
        self.assertEqual(self.verdict(1, {"a": result("Success"), "b": result("Failure", 3)}), "killed")
        self.assertEqual(self.verdict(1, {"setUp()": result("Failure")}), "killed")
        self.assertEqual(self.verdict(1, {"setUp()": result("Failure")}, suite="T"), "error")
        self.assertEqual(self.verdict(1, {"a": result("Failure"), "setUp()": result("Success")}), "error")
        self.assertEqual(self.verdict(1, {"setUp()": result("Skipped")}), "error")
        self.assertEqual(self.verdict(1, {"a": result("Failure"), "c": result("Success")}), "error")
        self.assertEqual(self.verdict(1, {"a": result("Failure"), "b": result("Skipped")}), "error")
        # `--fail-fast` cuts the tests still running when one fails short, and forge 1.9
        # reports them skipped as "interrupted": the failure settles it.
        self.assertEqual(self.verdict(1, {"a": result("Failure"), "b": INTERRUPTED}), "killed")
        self.assertEqual(self.verdict(1, {"setUp()": result("Failure"), "b": INTERRUPTED}), "killed")
        self.assertEqual(self.verdict(1, {"a": result("Success"), "b": INTERRUPTED}), "error")
        self.assertEqual(self.verdict(0, {"a": result("Success"), "b": INTERRUPTED}), "error")
        # Only that reason: a test skipped for any other is a skip, and no kill.
        skipped = result("Skipped", reason="vm.skip")
        self.assertEqual(self.verdict(1, {"a": result("Failure"), "b": skipped}), "error")
        self.assertEqual(self.verdict(-9, {"a": result("Failure")}), "error")
        self.assertEqual(self.verdict(101, {"a": result("Failure")}), "error")
        self.assertEqual(self.verdict(1, {"a": result("Success")}), "error")
        self.assertEqual(self.verdict(1, None), "error")

    def test_a_baseline_has_to_pass_and_run_something(self):
        statuses = lambda results: run_mutants.test_statuses(report(results))
        self.assertIsNone(run_mutants.baseline_error(0, statuses({"a": result("Success")})))
        self.assertIsNotNone(run_mutants.baseline_error(0, statuses({"a": result("Success"), "b": result("Skipped")})))
        self.assertIsNotNone(run_mutants.baseline_error(0, statuses({"a": result("Success"), "b": INTERRUPTED})))
        self.assertIsNotNone(run_mutants.baseline_error(0, statuses({})))
        self.assertIsNotNone(run_mutants.baseline_error(0, None))
        self.assertIsNotNone(run_mutants.baseline_error(1, statuses({"a": result("Success")})))


class Catalogue(unittest.TestCase):
    def test_every_mutant_finds_its_text_once_in_the_contracts(self):
        self.assertTrue(run_mutants.MUTANTS)
        for name, file, edit in run_mutants.MUTANTS:
            with self.subTest(name):
                _, refused = run_mutants.mutate(edit, file, (run_mutants.CONTRACTS / file).read_text())
                self.assertIsNone(refused)

    def test_a_mutant_is_refused_unless_each_edit_finds_its_text_once(self):
        mutate = lambda edit, source="a b c": run_mutants.mutate(edit, "f.sol", source)
        self.assertEqual(mutate(("b", "x")), ("a x c", None))
        self.assertEqual(mutate([("b", "x"), ("x", "y")]), ("a y c", None))
        refusals = {
            # Each edit reads what the ones before it left, not the source.
            "an edit of text an earlier one replaced": [("b", "x"), ("b", "y")],
            "text not found": ("z", "x"),
            "text found twice": ("a", "x"),
            "no edit": [],
            "an empty tuple": (),
            "an edit to the same text": ("b", "b"),
            "a no-op edit beside a real one": [("a", "a"), ("b", "x")],
            "edits that cancel out": [("b", "x"), ("x", "b")],
            "a bare string": "bx",
            "a tuple of three": ("b", "x", "y"),
            "an edit that is not a pair": [("b", "x"), "cy"],
        }
        for case, edit in refusals.items():
            with self.subTest(case):
                source = "a a" if case == "text found twice" else "a b c"
                mutated, refused = mutate(edit, source)
                self.assertIsNone(mutated)
                self.assertIsInstance(refused, str)
                self.assertTrue(refused)
                # And the runner refuses it before building anything: its workdir is None.
                self.assertEqual(
                    run_mutants.run_mutant(("m", "f.sol", edit), None, {"f.sol": source}, {})[1:],
                    ("error", refused),
                )


if __name__ == "__main__":
    outcome = unittest.main(exit=False).result
    sys.exit(0 if outcome.wasSuccessful() and not outcome.skipped and outcome.testsRun else 1)
