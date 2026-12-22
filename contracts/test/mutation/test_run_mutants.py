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
            mutated = source = (run_mutants.CONTRACTS / file).read_text()
            edits = [edit] if isinstance(edit, tuple) else edit
            with self.subTest(name):
                self.assertTrue(edits)
                for old, new in edits:
                    self.assertEqual(mutated.count(old), 1)
                    mutated = mutated.replace(old, new)
                self.assertNotEqual(mutated, source)


if __name__ == "__main__":
    outcome = unittest.main(exit=False).result
    sys.exit(0 if outcome.wasSuccessful() and not outcome.skipped and outcome.testsRun else 1)
