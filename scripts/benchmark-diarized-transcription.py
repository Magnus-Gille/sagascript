#!/usr/bin/env python3
"""Benchmark one long diarized Sagascript transcription."""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


MIN_FIXTURE_SECONDS = 15 * 60
MAX_FIXTURE_SECONDS = 30 * 60


def expected_sha256(value: str) -> str:
    if re.fullmatch(r"[a-fA-F0-9]{64}", value) is None:
        raise argparse.ArgumentTypeError("expected a 64-digit SHA-256")
    return value.lower()


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        default=Path("src-tauri/target/release/sagascript"),
    )
    parser.add_argument("--input", type=Path, required=True)
    parser.add_argument("--expected-input-sha256", type=expected_sha256)
    parser.add_argument("--language", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--threshold", type=float, default=0.34)
    parser.add_argument("--cache", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--reference-rttm", type=Path, help="RTTM for optional acoustic scoring")
    parser.add_argument("--uem", type=Path, help="Explicit scoring region for the RTTM")
    parser.add_argument("--collar", type=float, default=0.0, help="Native scorer's collar in seconds")
    parser.add_argument(
        "--also-score-collar",
        type=float,
        action="append",
        default=[],
        help="Evaluate the same acoustic result at another collar in seconds (repeatable)",
    )
    parser.add_argument(
        "--allow-outside-duration-range",
        "--allow-short",
        dest="allow_short",
        action="store_true",
        help="Allow a fixture outside the release-benchmark 15-30 minute range",
    )
    args = parser.parse_args()
    if (args.reference_rttm is None) != (args.uem is None):
        parser.error("--reference-rttm and --uem must be provided together")
    if args.also_score_collar and args.reference_rttm is None:
        parser.error("--also-score-collar requires --reference-rttm and --uem")
    for option, values in (("--collar", [args.collar]), ("--also-score-collar", args.also_score_collar)):
        if any(not math.isfinite(value) or value < 0 for value in values):
            parser.error(f"{option} must be finite and non-negative")
    return args


def sha256_file(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as stream:
        while chunk := stream.read(1024 * 1024):
            hasher.update(chunk)
    return hasher.hexdigest()


def memory_bytes(timing: str, label: str) -> int | None:
    match = re.search(rf"^\s*(\d+)\s+{re.escape(label)}\s*$", timing, re.MULTILINE)
    return int(match.group(1)) if match else None


def command_for(args: argparse.Namespace) -> list[str]:
    command = [
        str(args.binary.resolve()),
        "transcribe",
        str(args.input.resolve()),
        "--language",
        args.language,
        "--model",
        args.model,
        "--json",
        "--diarize",
        "--diarize-threshold",
        str(args.threshold),
    ]
    if args.cache:
        command.extend(["--diarize-cache", str(args.cache.resolve())])
    return command


def run(command: list[str]) -> tuple[float, dict[str, int | None], dict[str, Any]]:
    with tempfile.TemporaryDirectory(prefix="sagascript-benchmark-") as directory:
        timing_path = Path(directory) / "time.txt"
        on_mac = sys.platform == "darwin"
        measured = ["/usr/bin/time", "-l", "-o", str(timing_path), *command] if on_mac else command
        started = time.perf_counter()
        completed = subprocess.run(measured, text=True, capture_output=True, check=False)
        wall_seconds = time.perf_counter() - started
        timing = timing_path.read_text(encoding="utf-8") if on_mac and timing_path.is_file() else ""

    sys.stderr.write(completed.stderr)
    if completed.returncode != 0:
        raise SystemExit(f"benchmark command failed with exit code {completed.returncode}")
    try:
        result = json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        raise SystemExit(f"benchmark command emitted invalid JSON: {error}") from error
    if not isinstance(result, dict):
        raise SystemExit("benchmark command JSON must be a top-level object")
    if not isinstance(result.get("performance"), dict):
        raise SystemExit("benchmark command JSON is missing structured performance timings")
    if not isinstance(result.get("duration_seconds"), (int, float)):
        raise SystemExit("benchmark command JSON is missing duration_seconds")
    memory = {
        "peak_rss_bytes": memory_bytes(timing, "maximum resident set size"),
        "peak_physical_footprint_bytes": memory_bytes(timing, "peak memory footprint"),
    }
    return wall_seconds, memory, result


def score_acoustic(
    args: argparse.Namespace,
    diarization: dict[str, Any],
    input_sha: str,
) -> list[dict[str, Any]]:
    if diarization.get("source_sha256") != input_sha:
        raise SystemExit("acoustic scoring requires a source-bound diarization report")
    reference = args.reference_rttm.resolve()
    uem = args.uem.resolve()
    reference_sha = sha256_file(reference)
    uem_sha = sha256_file(uem)
    measurements = []
    with tempfile.TemporaryDirectory(prefix="sagascript-benchmark-score-") as directory:
        hypothesis = Path(directory) / "acoustic.json"
        hypothesis.write_text(json.dumps(diarization), encoding="utf-8")
        for collar in [args.collar, *args.also_score_collar]:
            command = [
                str(args.binary),
                "diarization",
                "evaluate",
                "--layer",
                "acoustic",
                "--reference",
                str(reference),
                "--uem",
                str(uem),
                "--hypothesis",
                str(hypothesis),
                "--collar",
                str(collar),
            ]
            completed = subprocess.run(command, text=True, capture_output=True, check=False)
            sys.stderr.write(completed.stderr)
            if completed.returncode != 0:
                raise SystemExit(f"acoustic evaluation failed with exit code {completed.returncode}")
            try:
                score = json.loads(completed.stdout)
            except json.JSONDecodeError as error:
                raise SystemExit(f"acoustic evaluation emitted invalid JSON: {error}") from error
            if (
                not isinstance(score, dict)
                or score.get("hypothesis_source_sha256") != input_sha
                or score.get("measurement_only") is not True
                or score.get("layer") != "acoustic"
                or score.get("collar_seconds") != collar
                or score.get("reference_file_sha256") != reference_sha
                or score.get("uem_file_sha256") != uem_sha
                or not isinstance(score.get("metrics"), dict)
            ):
                raise SystemExit("acoustic evaluation returned an invalid measurement receipt")
            measurements.append({
                "layer": score["layer"],
                "measurement_only": True,
                "reference_file_sha256": score["reference_file_sha256"],
                "uem_file_sha256": score["uem_file_sha256"],
                "collar_seconds": score["collar_seconds"],
                "der": score.get("observed_der"),
                "confusion": score.get("observed_confusion"),
                "jer": score["metrics"].get("jer"),
            })
    return measurements


def main() -> None:
    args = parse_args()
    if not args.binary.is_file():
        raise SystemExit(f"binary not found: {args.binary}")
    if not args.input.is_file():
        raise SystemExit(f"input not found: {args.input}")
    for path in (args.reference_rttm, args.uem):
        if path is not None and not path.is_file():
            raise SystemExit(f"reference file not found: {path}")

    args.input = args.input.resolve()
    args.binary = args.binary.resolve()
    input_sha = sha256_file(args.input)
    if args.expected_input_sha256 is not None and input_sha != args.expected_input_sha256:
        raise SystemExit(f"input SHA-256 mismatch: expected {args.expected_input_sha256}, got {input_sha}")
    binary_sha = sha256_file(args.binary)

    wall_seconds, memory, result = run(command_for(args))
    diarization = result.get("diarization")
    if not isinstance(diarization, dict):
        diarization = {}
    if diarization.get("source_sha256") not in (None, input_sha):
        raise SystemExit("result source SHA-256 mismatch")
    segments = result.get("segments")
    speakers = result.get("speakers")
    if not isinstance(segments, list) or not isinstance(speakers, list):
        raise SystemExit("benchmark JSON is missing diarized segments or speakers")
    comparable_output = json.dumps(
        {"segments": segments, "speakers": speakers},
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=False,
    ).encode("utf-8")
    duration_seconds = float(result["duration_seconds"])
    if not args.allow_short and not (
        MIN_FIXTURE_SECONDS <= duration_seconds <= MAX_FIXTURE_SECONDS
    ):
        raise SystemExit(
            f"fixture duration {duration_seconds:.2f}s is outside 15-30 minutes; "
            "use --allow-outside-duration-range for a different benchmark protocol"
        )

    reference_measurements = []
    if args.reference_rttm is not None:
        reference_measurements = score_acoustic(args, diarization, input_sha)
    if (sha256_file(args.input), sha256_file(args.binary)) != (input_sha, binary_sha):
        raise SystemExit("benchmark input or binary changed during the run")

    report = {
        "command": {
            "binary": str(args.binary.resolve()),
            "input": str(args.input.resolve()),
            "language": args.language,
            "model": args.model,
            "threshold": args.threshold,
            "cache": str(args.cache.resolve()) if args.cache else None,
        },
        "benchmark_platform": sys.platform,
        "input_sha256": input_sha,
        "binary_sha256": binary_sha,
        "build_revision": diarization.get("build_revision"),
        "build_version": diarization.get("build_version"),
        "reported_model": result.get("model"),
        "reported_language": result.get("language"),
        "segmentation_model_sha256": diarization.get("segmentation_model_sha256"),
        "embedding_model_sha256": diarization.get("embedding_model_sha256"),
        "decoder": diarization.get("decoder"),
        "diarization_parameters": diarization.get("parameters"),
        "wall_seconds": round(wall_seconds, 3),
        "audio_duration_seconds": round(duration_seconds, 3),
        "realtime_factor": round(duration_seconds / wall_seconds, 3),
        **memory,
        "performance": result["performance"],
        "quality": {
            "coverage_ratio": result.get("coverage_ratio"),
            "speaker_count": len(speakers),
            "segment_count": len(segments),
            "segments_speakers_sha256": hashlib.sha256(comparable_output).hexdigest(),
            "reference_measurement": next(iter(reference_measurements), None),
            "uncovered_span_count": len(result.get("uncovered_spans", [])),
            "warning_codes": sorted(
                {
                    warning.get("code")
                    for warning in result.get("warnings", [])
                    if isinstance(warning, dict) and isinstance(warning.get("code"), str)
                }
            ),
        },
    }
    if len(reference_measurements) > 1:
        report["quality"]["reference_measurements"] = reference_measurements
    encoded = json.dumps(report, separators=(",", ":"), sort_keys=True)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n", encoding="utf-8")
    print(encoded)


if __name__ == "__main__":
    main()
