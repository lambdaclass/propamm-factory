"""The runner's verdicts, from forge's exit and report alone: `python3 -m unittest` in this folder."""

import json
import pathlib
import tempfile
import types
import unittest

import run_mutants

BASELINE = {"S a": "Success", "S b": "Success"}


def report(statuses):
    return json.dumps({"S": {"test_results": {test: {"status": s} for test, s in statuses.items()}}})


class Verdicts(unittest.TestCase):
    def verdict(self, returncode, statuses):
        def forge(args, cwd):
            out = "" if args[0] == "build" or statuses is None else report(statuses)
            return types.SimpleNamespace(returncode=0 if args[0] == "build" else returncode, stdout=out, stderr="")

        run_mutants.forge = forge
        with tempfile.TemporaryDirectory() as tmp:
            (pathlib.Path(tmp) / "f.sol").write_text("x")
            return run_mutants.run_mutant(("m", "f.sol", ("x", "y")), pathlib.Path(tmp), {"f.sol": "x"}, BASELINE)[1]

    def test_survives_only_when_every_baseline_test_passed(self):
        self.assertEqual(self.verdict(0, {"a": "Success", "b": "Success"}), "survived")
        self.assertEqual(self.verdict(0, {"a": "Success", "b": "Skipped"}), "error")
        self.assertEqual(self.verdict(0, {"a": "Success", "b": "Timeout"}), "error")
        self.assertEqual(self.verdict(0, {"a": "Success"}), "error")
        self.assertEqual(self.verdict(0, {"a": "Success", "c": "Success"}), "error")
        self.assertEqual(self.verdict(0, {}), "error")
        self.assertEqual(self.verdict(0, None), "error")

    def test_kills_only_on_a_test_failure_exit(self):
        self.assertEqual(self.verdict(1, {"a": "Failure"}), "killed")
        self.assertEqual(self.verdict(1, {"a": "Success", "b": "Failure"}), "killed")
        self.assertEqual(self.verdict(-9, {"a": "Failure"}), "error")
        self.assertEqual(self.verdict(101, {"a": "Failure"}), "error")
        self.assertEqual(self.verdict(1, {"a": "Success"}), "error")
        self.assertEqual(self.verdict(1, None), "error")


if __name__ == "__main__":
    unittest.main()
