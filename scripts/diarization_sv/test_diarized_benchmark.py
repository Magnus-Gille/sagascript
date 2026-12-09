"""Contract checks for the long-diarization benchmark, without an inference run."""

import argparse
from contextlib import redirect_stderr, redirect_stdout
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[1] / "benchmark-diarized-transcription.py"
SPEC = importlib.util.spec_from_file_location("benchmark_diarization", SCRIPT)
benchmark = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(benchmark)


class BenchmarkTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        audio = self.root / "fixture.m4a"
        binary = self.root / "sagascript"
        audio.write_bytes(b"synthetic audio")
        binary.write_bytes(b"synthetic binary")
        self.fixture_hash = hashlib.sha256(audio.read_bytes()).hexdigest()
        self.args = argparse.Namespace(
            input=audio,
            binary=binary,
            expected_input_sha256=self.fixture_hash,
            language="sv",
            model="kb-whisper-base",
            threshold=0.34,
            cache=None,
            output=None,
            allow_short=True,
            reference_rttm=None,
            uem=None,
            collar=0.25,
            also_score_collar=[],
        )
        self.result = {
            "duration_seconds": 4440.0,
            "performance": {"engine": "whisper"},
            "segments": [{"start": 0.1, "end": 0.2, "text": "synthetic words", "speaker": "A"}],
            "speakers": ["A"],
            "diarization": {
                "source_sha256": self.fixture_hash,
                "build_revision": "test-revision",
                "build_version": "1.4.10",
                "segmentation_model_sha256": "a" * 64,
                "embedding_model_sha256": "b" * 64,
                "decoder": {"strategy": "greedy", "vad_enabled": False},
                "parameters": {"threshold": 0.34},
            },
        }

    def test_darwin_reads_native_rss_and_physical_footprint_separately(self):
        command = ["sagascript", "transcribe"]

        def run_time(argv, **kwargs):
            self.assertEqual(argv[:3], ["/usr/bin/time", "-l", "-o"])
            self.assertEqual(argv[4:], command)
            Path(argv[3]).write_text(
                "        802816  maximum resident set size\n"
                "       1401768  peak memory footprint\n",
                encoding="utf-8",
            )
            return benchmark.subprocess.CompletedProcess(
                argv, 0, json.dumps(self.result), "  17  peak memory footprint\n"
            )

        with (
            patch.object(benchmark.sys, "platform", "darwin"),
            patch.object(benchmark.subprocess, "run", side_effect=run_time),
            redirect_stderr(io.StringIO()),
        ):
            _, memory, _ = benchmark.run(command)
        self.assertEqual(
            memory, {"peak_rss_bytes": 802816, "peak_physical_footprint_bytes": 1401768}
        )

    def test_linux_does_not_report_darwin_memory(self):
        command = ["sagascript", "transcribe"]
        completed = benchmark.subprocess.CompletedProcess(
            command, 0, json.dumps(self.result), "  17  peak memory footprint\n"
        )
        with (
            patch.object(benchmark.sys, "platform", "linux"),
            patch.object(benchmark.subprocess, "run", return_value=completed) as run,
            redirect_stderr(io.StringIO()),
        ):
            _, memory, _ = benchmark.run(command)
        self.assertEqual(run.call_args.args[0], command)
        self.assertEqual(
            memory, {"peak_rss_bytes": None, "peak_physical_footprint_bytes": None}
        )

    def receipt(self):
        output = io.StringIO()
        memory = {"peak_rss_bytes": 802816, "peak_physical_footprint_bytes": 1401768}
        with (
            patch.object(benchmark, "parse_args", return_value=self.args),
            patch.object(benchmark, "run", return_value=(196.0, memory, self.result)) as run,
            redirect_stdout(output),
        ):
            benchmark.main()
        run.assert_called_once()
        return json.loads(output.getvalue())

    def test_receipt_binds_files_and_compares_output_without_exporting_text(self):
        first = self.receipt()
        self.assertEqual(first["input_sha256"], self.fixture_hash)
        self.assertEqual(first["binary_sha256"], hashlib.sha256(b"synthetic binary").hexdigest())
        self.assertEqual(first["peak_physical_footprint_bytes"], 1401768)
        self.assertEqual(first["benchmark_platform"], benchmark.sys.platform)
        self.assertEqual(first["build_revision"], "test-revision")
        self.assertEqual(first["decoder"], self.result["diarization"]["decoder"])
        self.assertEqual(first["diarization_parameters"], {"threshold": 0.34})
        self.assertNotIn("synthetic words", json.dumps(first))
        digest = first["quality"]["segments_speakers_sha256"]

        self.result["performance"]["engine"] = "changed diagnostic"
        self.assertEqual(self.receipt()["quality"]["segments_speakers_sha256"], digest)
        self.result["segments"][0]["speaker"] = "B"
        self.assertNotEqual(self.receipt()["quality"]["segments_speakers_sha256"], digest)

    def test_unexpected_input_hash_prevents_inference(self):
        self.args.expected_input_sha256 = "0" * 64
        with (
            patch.object(benchmark, "parse_args", return_value=self.args),
            patch.object(benchmark, "run") as run,
            self.assertRaisesRegex(SystemExit, "input SHA-256 mismatch"),
        ):
            benchmark.main()
        run.assert_not_called()

    def test_optional_reference_scores_the_same_acoustic_result_outside_the_timer(self):
        reference = self.root / "fixture.rttm"
        uem = self.root / "fixture.uem"
        self.args.reference_rttm = reference
        self.args.uem = uem
        reference.write_text("synthetic reference", encoding="utf-8")
        uem.write_text("synthetic mask", encoding="utf-8")
        reference_hash = hashlib.sha256(reference.read_bytes()).hexdigest()
        mask_hash = hashlib.sha256(uem.read_bytes()).hexdigest()

        self.args.also_score_collar = [0.0]
        calls = []

        def run_evaluation(argv, **kwargs):
            self.assertEqual(argv[:3], [str(self.args.binary), "diarization", "evaluate"])
            self.assertEqual(argv[argv.index("--layer") + 1], "acoustic")
            collar = float(argv[argv.index("--collar") + 1])
            self.assertEqual(argv[argv.index("--reference") + 1], str(reference))
            self.assertEqual(argv[argv.index("--uem") + 1], str(uem))
            path = Path(argv[argv.index("--hypothesis") + 1])
            self.assertEqual(json.loads(path.read_text(encoding="utf-8")), self.result["diarization"])
            calls.append((collar, path.read_bytes()))
            return benchmark.subprocess.CompletedProcess(argv, 0, json.dumps({
                "measurement_only": True,
                "layer": "acoustic",
                "collar_seconds": collar,
                "hypothesis_source_sha256": self.fixture_hash,
                "reference_file_sha256": reference_hash,
                "uem_file_sha256": mask_hash,
                "observed_der": 0.12,
                "observed_confusion": 0.01,
                "metrics": {"jer": 0.14},
            }), "")

        with patch.object(benchmark.subprocess, "run", side_effect=run_evaluation):
            report = self.receipt()
        evaluation = report["quality"]["reference_measurement"]
        measures = report["quality"]["reference_measurements"]
        self.assertEqual([collar for collar, _ in calls], [0.25, 0.0])
        self.assertEqual(calls[0][1], calls[1][1])
        self.assertEqual([m["collar_seconds"] for m in measures], [0.25, 0.0])
        self.assertEqual(evaluation, measures[0])
        self.assertEqual(report["wall_seconds"], 196.0)
        self.assertTrue(evaluation["measurement_only"])
        self.assertEqual(evaluation["reference_file_sha256"], reference_hash)
        self.assertEqual(evaluation["uem_file_sha256"], mask_hash)
        self.assertEqual(evaluation["der"], 0.12)
        self.assertEqual(evaluation["confusion"], 0.01)
        self.assertEqual(evaluation["jer"], 0.14)

    def test_input_replaced_during_benchmark_invalidates_receipt(self):
        def replace_input(_command):
            self.args.input.write_bytes(b"replacement audio")
            return 196.0, {}, self.result

        with (
            patch.object(benchmark, "parse_args", return_value=self.args),
            patch.object(benchmark, "run", side_effect=replace_input),
            self.assertRaisesRegex(SystemExit, "input or binary changed during the run"),
        ):
            benchmark.main()

    def test_hypothesis_source_hash_must_match_local_input(self):
        self.result["diarization"]["source_sha256"] = "0" * 64
        with self.assertRaisesRegex(SystemExit, "result source SHA-256 mismatch"):
            self.receipt()


if __name__ == "__main__":
    unittest.main()
