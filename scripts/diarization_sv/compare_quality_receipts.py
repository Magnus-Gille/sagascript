#!/usr/bin/env python3
"""Check SAGA-329's numerical criteria on paired native evaluation receipts."""

from __future__ import annotations

import argparse
from decimal import Decimal
import json
from pathlib import Path
import re
import sys
from typing import Any


MAX_PUBLIC_INCREASE = Decimal("0.01")
HELD_OUT_COLLAR = Decimal("0.25")
HELD_OUT_DER = Decimal("0.10")
HELD_OUT_CONFUSION = Decimal("0.05")
MINIMUM_REVIEWED_COVERAGE = Decimal("0.90")
MAX_NATIVE_NUMBER = Decimal(str(sys.float_info.max))

MATCHED_FIELDS = (
    "build_version", "build_revision", "source_binding", "source_sha256",
    "hypothesis_source_sha256", "reference_file_sha256", "reference_recording_id",
    "uem_file_sha256", "selected_split", "manifest_file_sha256", "reference_qualification",
    "reference_qualification_ready", "minimum_coverage", "layer", "collar_seconds",
)


def sha256(value: Any) -> bool:
    return isinstance(value, str) and re.fullmatch(r"[a-f0-9]{64}", value) is not None


def number(value: Any, label: str) -> Decimal:
    if isinstance(value, bool) or not isinstance(value, (int, float, Decimal)):
        raise ValueError(f"{label} is undefined or invalid")
    result = Decimal(str(value))
    if not result.is_finite() or not 0 <= result <= MAX_NATIVE_NUMBER:
        raise ValueError(f"{label} is undefined or invalid")
    return result


def nonempty_string(value: Any) -> bool:
    return isinstance(value, str) and bool(value.strip())


def validate_receipt(receipt: Any, held_out: bool) -> None:
    if (
        not isinstance(receipt, dict)
        or type(receipt.get("schema_version")) is not int
        or receipt["schema_version"] != 1
        or receipt.get("measurement_only") is not True
    ):
        raise ValueError("expected a schema 1 native evaluation receipt")
    for key in ("build_version", "build_revision"):
        if not nonempty_string(receipt.get(key)):
            raise ValueError(f"missing evaluator {key}")
    producer = receipt.get("hypothesis_producer")
    if not isinstance(producer, dict) or not all(
        nonempty_string(producer.get(key)) for key in ("build_version", "build_revision")
    ):
        raise ValueError("missing hypothesis producer identity")
    for key in ("hypothesis_source_sha256", "hypothesis_file_sha256", "reference_file_sha256"):
        if not sha256(receipt.get(key)):
            raise ValueError(f"invalid {key}")
    uem_sha = receipt.get("uem_file_sha256")
    if uem_sha is not None and not sha256(uem_sha):
        raise ValueError("invalid uem_file_sha256")
    strata = receipt.get("strata")
    if not isinstance(strata, dict) or not isinstance(strata.get("uem"), list) or not strata["uem"]:
        raise ValueError("missing strata.uem scoring regions")
    if receipt.get("layer") not in ("acoustic", "transcript"):
        raise ValueError("invalid evaluation layer")
    collar = number(receipt.get("collar_seconds"), "collar_seconds")
    binding = receipt.get("source_binding")
    if binding == "rttm_recording_id_and_uem":
        if uem_sha is None or not nonempty_string(receipt.get("reference_recording_id")):
            raise ValueError("RTTM comparison requires a reference recording ID and explicit UEM")
    elif binding == "native_source_sha256":
        if receipt.get("source_sha256") != receipt["hypothesis_source_sha256"]:
            raise ValueError("native reference and hypothesis source hashes differ")
    else:
        raise ValueError("invalid source_binding")
    if not held_out:
        return

    qualification = receipt.get("reference_qualification")
    if (
        binding != "native_source_sha256"
        or receipt.get("selected_split") != "eval"
        or receipt.get("reference_qualification_ready") is not True
        or not sha256(receipt.get("manifest_file_sha256"))
        or receipt.get("uem_file_sha256") is not None
        or not isinstance(qualification, dict)
        or qualification.get("selected_split") != "eval"
    ):
        raise ValueError("held-out comparison requires a qualified native eval split")
    coverage = number(receipt.get("minimum_coverage"), "minimum_coverage")
    if not MINIMUM_REVIEWED_COVERAGE <= coverage <= 1 or number(
        qualification.get("minimum_coverage"), "qualification minimum_coverage"
    ) != coverage:
        raise ValueError("held-out comparison requires at least 90% reviewed speech coverage")
    for key in ("reference_identity", "frozen_split_identity", "frozen_policy_identity"):
        identity = qualification.get(key)
        if not isinstance(identity, dict) or not sha256(identity.get("sha256")):
            raise ValueError(f"missing qualification {key} hash")
    if collar not in (0, HELD_OUT_COLLAR):
        raise ValueError("held-out comparison expects a 0 or 0.25 second collar")


def measurements(receipt: dict[str, Any]) -> dict[str, Decimal | None]:
    metrics = receipt.get("metrics")
    if not isinstance(metrics, dict) or "jer" not in metrics:
        raise ValueError("missing JER report")
    return {
        "der": number(receipt.get("observed_der"), "observed_der"),
        "confusion": number(receipt.get("observed_confusion"), "observed_confusion"),
        "jer": None if metrics["jer"] is None else number(metrics["jer"], "metrics.jer"),
    }


def compare_pair(before: Any, after: Any, held_out: bool) -> dict[str, Any]:
    validate_receipt(before, held_out)
    validate_receipt(after, held_out)
    mismatches = [key for key in MATCHED_FIELDS if before.get(key) != after.get(key)]
    if before["strata"]["uem"] != after["strata"]["uem"]:
        mismatches.append("strata.uem")
    if mismatches:
        raise ValueError("different comparison inputs: " + ", ".join(mismatches))

    baseline, candidate = measurements(before), measurements(after)
    deltas = {
        key: None if old is None or candidate[key] is None else candidate[key] - old
        for key, old in baseline.items()
    }
    collar = number(after["collar_seconds"], "collar_seconds")
    targets_met = None
    if held_out:
        if collar == HELD_OUT_COLLAR:
            targets_met = candidate["der"] <= HELD_OUT_DER and candidate["confusion"] <= HELD_OUT_CONFUSION
        failed = targets_met is False
    else:
        failed = any(deltas[key] > MAX_PUBLIC_INCREASE for key in ("der", "confusion"))

    result = {
        "status": "fail" if failed else "pass",
        "source_sha256": after["hypothesis_source_sha256"],
        "source_binding": after["source_binding"],
        "reference_file_sha256": after["reference_file_sha256"],
        "manifest_file_sha256": after.get("manifest_file_sha256"),
        "uem_file_sha256": after.get("uem_file_sha256"),
        "layer": after["layer"],
        "collar_seconds": float(collar),
        "evaluator_revision": after["build_revision"],
        "evaluator_version": after["build_version"],
        "baseline_hypothesis_sha256": before["hypothesis_file_sha256"],
        "candidate_hypothesis_sha256": after["hypothesis_file_sha256"],
        "baseline_producer_revision": before["hypothesis_producer"]["build_revision"],
        "candidate_producer_revision": after["hypothesis_producer"]["build_revision"],
        "targets_met": targets_met,
    }
    for key, values in (("baseline", baseline), ("candidate", candidate), ("delta", deltas)):
        result[key] = {name: None if value is None else float(value) for name, value in values.items()}
    return result


def summarize_group(pairs: list[tuple[Any, Any]], held_out: bool) -> dict[str, Any]:
    if not pairs:
        return {"status": "not_supplied", "pairs": []}

    results = []
    collars_by_sample: dict[tuple[Any, ...], set[float]] = {}
    for before, after in pairs:
        try:
            result = compare_pair(before, after, held_out)
        except ValueError as error:
            results.append({"status": "inconclusive", "reason": str(error)})
            continue
        results.append(result)
        if held_out:
            sample = tuple(result[key] for key in (
                "source_sha256", "reference_file_sha256", "manifest_file_sha256", "layer",
                "evaluator_revision", "evaluator_version", "baseline_hypothesis_sha256",
                "candidate_hypothesis_sha256",
            ))
            collars_by_sample.setdefault(sample, set()).add(result["collar_seconds"])

    report = {"pairs": results}
    statuses = {result["status"] for result in results}
    missing_collar = held_out and any(found != {0, 0.25} for found in collars_by_sample.values())
    if missing_collar:
        report["reason"] = "held-out results require both collars for the same frozen comparison"
    if "fail" in statuses:
        report["status"] = "fail"
    elif "inconclusive" in statuses or missing_collar:
        report["status"] = "inconclusive"
    else:
        report["status"] = "pass"
    return report


def summarize(public_pairs: list[tuple[Any, Any]], held_out_pairs: list[tuple[Any, Any]]) -> dict[str, Any]:
    public = summarize_group(public_pairs, held_out=False)
    held_out = summarize_group(held_out_pairs, held_out=True)
    statuses = {public["status"], held_out["status"]} - {"not_supplied"}
    status = "pass"
    if "fail" in statuses:
        status = "fail"
    elif "inconclusive" in statuses or not statuses:
        status = "inconclusive"
    return {
        "schema_version": 1,
        "status": status,
        "measurement_only": True,
        "quality_adoption_ready": False,
        "public": public,
        "held_out": held_out,
    }


def read_pairs(pairs: list[list[Path]]) -> list[tuple[Any, Any]]:
    def read(path: Path) -> Any:
        with path.open(encoding="utf-8") as file:
            return json.load(file, parse_float=Decimal)

    return [(read(before), read(after)) for before, after in pairs]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--public", type=Path, action="append", nargs=2, default=[], metavar=("BASELINE", "CANDIDATE"))
    parser.add_argument("--held-out", type=Path, action="append", nargs=2, default=[], metavar=("BASELINE", "CANDIDATE"))
    args = parser.parse_args(argv)
    if not (args.public or args.held_out):
        parser.error("provide at least one --public or --held-out pair")
    try:
        report = summarize(read_pairs(args.public), read_pairs(args.held_out))
    except (OSError, UnicodeError, json.JSONDecodeError):
        print("could not read an evaluation receipt as JSON", file=sys.stderr)
        return 2
    print(json.dumps(report, indent=2, sort_keys=True, allow_nan=False))
    return {"pass": 0, "fail": 1, "inconclusive": 2}[report["status"]]


if __name__ == "__main__":
    raise SystemExit(main())
