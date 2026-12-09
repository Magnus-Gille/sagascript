"""Synthetic native-receipt cases for the SAGA-329 numerical checks."""

from copy import deepcopy
from decimal import Decimal
import json
from pathlib import Path
import tempfile
import unittest

from compare_quality_receipts import main, summarize


def receipt(*, der=0.1, confusion=0.03, collar=0.25, held_out=False, build="baseline"):
    value = {
        "schema_version": 1,
        "measurement_only": True,
        "source_sha256": "a" * 64 if held_out else None,
        "hypothesis_source_sha256": "a" * 64,
        "hypothesis_file_sha256": ("2" if build == "baseline" else "3") * 64,
        "reference_file_sha256": "b" * 64,
        "uem_file_sha256": None if held_out else "c" * 64,
        "reference_recording_id": None if held_out else "Public sample",
        "source_binding": "native_source_sha256" if held_out else "rttm_recording_id_and_uem",
        "build_version": "1.4.10",
        "build_revision": "evaluator",
        "hypothesis_producer": {"build_version": "1.4.10", "build_revision": build},
        "layer": "acoustic",
        "collar_seconds": collar,
        "strata": {"uem": [{"start": 0.0, "end": 30.0}]},
        "observed_der": der,
        "observed_confusion": confusion,
        "metrics": {"jer": 0.2},
    }
    if held_out:
        value.update(
            manifest_file_sha256="d" * 64,
            selected_split="eval",
            minimum_coverage=0.9,
            reference_qualification_ready=True,
            reference_qualification={
                "selected_split": "eval",
                "minimum_coverage": 0.9,
                "reference_identity": {"sha256": "e" * 64},
                "frozen_split_identity": {"sha256": "f" * 64},
                "frozen_policy_identity": {"sha256": "0" * 64},
            },
        )
    return value


class CompareQualityReceiptsTest(unittest.TestCase):
    def test_exactly_one_percentage_point_is_allowed(self):
        before = receipt(der=Decimal("0.12"), confusion=Decimal("0.04"))
        after = receipt(der=Decimal("0.13"), confusion=Decimal("0.05"), build="candidate")
        report = summarize([(before, after)], [])
        self.assertEqual(report["status"], "pass")
        self.assertEqual(report["public"]["pairs"][0]["delta"]["der"], 0.01)
        self.assertFalse(report["quality_adoption_ready"])

    def test_improvement_on_one_case_cannot_offset_a_regression_on_another(self):
        better = receipt(der=0.01, build="candidate")
        worse = receipt(confusion=0.0401, build="candidate")
        second_base = receipt()
        for value in (second_base, worse):
            value["hypothesis_source_sha256"] = "1" * 64
            value["reference_recording_id"] = "Other public sample"
        report = summarize([(receipt(), better), (second_base, worse)], [])
        self.assertEqual(report["status"], "fail")
        bad = report["public"]["pairs"][1]
        self.assertEqual(bad["status"], "fail")
        self.assertEqual(bad["delta"]["confusion"], 0.0101)

    def test_mismatched_comparison_inputs_cannot_pass(self):
        for key, changed in (
            ("reference_file_sha256", "9" * 64),
            ("uem_file_sha256", "9" * 64),
            ("hypothesis_source_sha256", "9" * 64),
            ("layer", "transcript"),
            ("collar_seconds", 0.0),
            ("build_revision", "different scorer"),
            ("strata", {"uem": [{"start": 1.0, "end": 30.0}]}),
        ):
            with self.subTest(key=key):
                after = receipt()
                after[key] = changed
                report = summarize([(receipt(), after)], [])
                self.assertEqual(report["status"], "inconclusive")
                self.assertIn(key, report["public"]["pairs"][0]["reason"])

    def test_missing_or_malformed_metrics_are_inconclusive(self):
        for der in (None, float("nan"), True, -0.01):
            with self.subTest(der=der):
                report = summarize([(receipt(), receipt(der=der))], [])
                self.assertEqual(report["status"], "inconclusive")

    def test_held_out_targets_and_uncollared_breakdown_stay_separate(self):
        pairs = [
            (receipt(held_out=True), receipt(held_out=True, der=0.1, confusion=0.05)),
            (receipt(held_out=True, collar=0), receipt(held_out=True, collar=0, der=0.3)),
        ]
        report = summarize([], pairs)
        self.assertEqual(report["held_out"]["status"], "pass")
        self.assertIsNone(report["held_out"]["pairs"][1]["targets_met"])
        self.assertFalse(report["quality_adoption_ready"])

        pairs[0][1]["observed_confusion"] = 0.0501
        self.assertEqual(summarize([], pairs)["status"], "fail")

    def test_held_out_requires_both_collars_on_the_same_frozen_eval(self):
        collared = (receipt(held_out=True), receipt(held_out=True))
        uncollared = (receipt(held_out=True, collar=0), receipt(held_out=True, collar=0))
        self.assertEqual(summarize([], [collared])["status"], "inconclusive")
        for value in uncollared:
            value["manifest_file_sha256"] = "8" * 64
            value["reference_qualification"]["frozen_split_identity"]["sha256"] = "8" * 64
        self.assertEqual(summarize([], [collared, uncollared])["status"], "inconclusive")

    def test_held_out_collar_pair_must_score_the_same_hypothesis_files(self):
        collared = (receipt(held_out=True), receipt(held_out=True, build="candidate"))
        uncollared = (receipt(held_out=True, collar=0), receipt(held_out=True, collar=0, build="candidate"))
        uncollared[1]["hypothesis_file_sha256"] = "9" * 64
        report = summarize([], [collared, uncollared])
        self.assertEqual(report["held_out"]["status"], "inconclusive")

    def test_unqualified_or_calibration_receipts_cannot_satisfy_held_out(self):
        good = receipt(held_out=True)
        for key, value in (("selected_split", "dev"), ("reference_qualification_ready", False)):
            with self.subTest(key=key):
                bad = deepcopy(good)
                bad[key] = value
                result = summarize([], [(bad, bad)])
                self.assertEqual(result["status"], "inconclusive")

    def test_cli_writes_aggregate_receipt_without_speaker_labels_or_paths(self):
        from contextlib import redirect_stdout
        import io

        with tempfile.TemporaryDirectory() as temp:
            before, after = Path(temp) / "base.json", Path(temp) / "candidate.json"
            before.write_text(json.dumps(receipt()), encoding="utf-8")
            after.write_text(json.dumps(receipt(build="candidate")), encoding="utf-8")
            out = io.StringIO()
            with redirect_stdout(out):
                code = main(["--public", str(before), str(after)])
            report = json.loads(out.getvalue())

        self.assertEqual(code, 0)
        self.assertEqual(report["status"], "pass")
        self.assertNotIn("Public sample", out.getvalue())
        self.assertNotIn("candidate.json", out.getvalue())


if __name__ == "__main__":
    unittest.main()
