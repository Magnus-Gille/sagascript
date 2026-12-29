#!/usr/bin/env node
// Sagascript-specific code health metrics producer (SAGA-621 / HEIM-133).
//
// Emits a versioned, content-free JSON report (`sagascript-metrics-v1`) covering
// five metrics tailored to Sagascript's real operational and architectural risks:
//   1. clippy_policy_debt          (src-tauri/clippy-policy-baseline.json)
//   2. architecture_drift          (COMMANDS_WITHOUT_A_CALLER + ARCHITECTURE.md §6)
//   3. pr_ci_wall_time_p50         (rolling PR CI wall time from --ci-runs-file; unknown when omitted)
//   4. repo_wide_size              (all non-test Rust/TS/Svelte source files, >500-line offenders)
//   5. audio_ai_pipeline_health    (pinned SoU40 reference receipt: peak memory, wall time, DER)
//
// Kept separate from `docs/code-health-producer-v1.json` until HEIM-133 updates
// Heimdall's pinned contract, so existing Code Health ingestion stays green.
//
// Usage:
//   node scripts/code-health-sagascript-metrics.mjs [--output PATH] [--ci-runs-file PATH] [--pipeline-receipt PATH]

import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

export const REPO_ROOT = dirname(dirname(fileURLToPath(import.meta.url)));
export const SCHEMA_VERSION = 1;
export const METRIC_SET = "sagascript-metrics-v1";
export const LARGE_FILE_LINE_THRESHOLD = 500;
export const DEFAULT_CLIPPY_BASELINE_REL = "src-tauri/clippy-policy-baseline.json";
export const DEFAULT_API_TEST_REL = "src/lib/api.test.ts";
export const DEFAULT_ARCHITECTURE_REL = "docs/ARCHITECTURE.md";
export const DEFAULT_PIPELINE_RECEIPT_REL = "docs/coordination/2026-12-09-sprint/SoU40-ab-receipt.json";

const SOURCE_AREAS = [
  { key: "rust_app", dir: "src-tauri/src", extensions: [".rs"] },
  { key: "rust_core", dir: "src-tauri/crates/sagascript-core/src", extensions: [".rs"] },
  { key: "rust_cli", dir: "src-tauri/crates/sagascript-cli/src", extensions: [".rs"] },
  { key: "rust_protocol", dir: "src-tauri/crates/sagascript-engine-protocol/src", extensions: [".rs"] },
  { key: "frontend_ts", dir: "src", extensions: [".ts"] },
  { key: "frontend_svelte", dir: "src", extensions: [".svelte"] },
];

function sha256Text(text) {
  return createHash("sha256").update(text).digest("hex");
}

function toPosixRelative(repoRoot, filePath) {
  return relative(repoRoot, filePath).split("\\").join("/");
}

function isTestSourceFile(relPath) {
  return (
    relPath.endsWith("_tests.rs") ||
    relPath.endsWith(".test.ts") ||
    relPath.endsWith(".spec.ts") ||
    relPath.startsWith("src/test/") ||
    relPath.includes("/tests/")
  );
}

/**
 * 1. Clippy policy debt from `src-tauri/clippy-policy-baseline.json`.
 */
export function measureClippyPolicyDebt(repoRoot = REPO_ROOT, baselineRel = DEFAULT_CLIPPY_BASELINE_REL) {
  const fullPath = join(repoRoot, baselineRel);
  if (!existsSync(fullPath)) {
    return { status: "unknown", reason: "missing-baseline", source: baselineRel };
  }
  const raw = readFileSync(fullPath, "utf8");
  const parsed = JSON.parse(raw);
  const counts = parsed?.counts ?? {};
  const byLint = {};
  const byCrate = {};
  let total = 0;

  for (const [lint, crateMap] of Object.entries(counts)) {
    let lintTotal = 0;
    for (const [crateName, value] of Object.entries(crateMap ?? {})) {
      const n = Number(value) || 0;
      lintTotal += n;
      byCrate[crateName] = (byCrate[crateName] ?? 0) + n;
      total += n;
    }
    byLint[lint] = lintTotal;
  }

  return {
    status: "measured",
    source: baselineRel,
    source_sha256: sha256Text(raw),
    total,
    by_lint: byLint,
    by_crate: byCrate,
  };
}

/**
 * 2. Architecture drift counters from `src/lib/api.test.ts` and `docs/ARCHITECTURE.md` §6.
 */
export function measureArchitectureDrift(
  repoRoot = REPO_ROOT,
  apiTestRel = DEFAULT_API_TEST_REL,
  architectureRel = DEFAULT_ARCHITECTURE_REL,
) {
  const apiPath = join(repoRoot, apiTestRel);
  const archPath = join(repoRoot, architectureRel);
  if (!existsSync(apiPath) || !existsSync(archPath)) {
    return {
      status: "unknown",
      reason: "missing-source",
      sources: [apiTestRel, architectureRel],
    };
  }

  const apiText = readFileSync(apiPath, "utf8");
  const blockMatch = /const COMMANDS_WITHOUT_A_CALLER[^=]*=\s*\{([\s\S]*?)\n\};/.exec(apiText);
  const commandsWithoutCaller = [];
  if (blockMatch) {
    for (const line of blockMatch[1].split("\n")) {
      const entry = /^\s*([a-z0-9_]+)\s*:/.exec(line);
      if (entry) commandsWithoutCaller.push(entry[1]);
    }
  }
  commandsWithoutCaller.sort();

  const archText = readFileSync(archPath, "utf8");
  const startMatch = /^## 6\. Known drift and planned changes\s*$/m.exec(archText);
  let knownDriftBullets = 0;
  if (startMatch) {
    const rest = archText.slice(startMatch.index + startMatch[0].length);
    const nextHeading = /^## /m.exec(rest);
    const sectionBody = nextHeading ? rest.slice(0, nextHeading.index) : rest;
    for (const line of sectionBody.split("\n")) {
      if (/^- /.test(line)) knownDriftBullets += 1;
    }
  }

  return {
    status: "measured",
    sources: [apiTestRel, architectureRel],
    commands_without_caller_count: commandsWithoutCaller.length,
    commands_without_caller: commandsWithoutCaller,
    known_drift_bullets: knownDriftBullets,
  };
}

function percentile(sorted, p) {
  const idx = (sorted.length - 1) * p;
  const lo = Math.floor(idx);
  const hi = Math.min(lo + 1, sorted.length - 1);
  return sorted[lo] + (sorted[hi] - sorted[lo]) * (idx - lo);
}

/**
 * 3. PR-CI wall time p50/p90 from a JSON array of GitHub Actions workflow runs
 *    (`[{ createdAt, updatedAt, conclusion?, status?, event? }]`).
 *    Returns `status: "not_collected"` when no runs file is supplied (never 0).
 */
export function measurePrCiWallTime(runs, { maxSingleRunMinutes = 90 } = {}) {
  if (!Array.isArray(runs)) {
    return { status: "not_collected", reason: "no-ci-runs-supplied" };
  }
  const durations = [];
  let excludedReruns = 0;
  for (const run of runs) {
    if (run.event && run.event !== "pull_request") continue;
    if (run.conclusion && run.conclusion !== "success") continue;
    if (!run.createdAt || !run.updatedAt) continue;
    const startMs = Date.parse(run.createdAt);
    const endMs = Date.parse(run.updatedAt);
    if (!Number.isFinite(startMs) || !Number.isFinite(endMs) || endMs < startMs) continue;
    const minutes = (endMs - startMs) / 60_000;
    if (minutes > maxSingleRunMinutes) {
      excludedReruns += 1;
      continue;
    }
    durations.push(minutes);
  }
  if (durations.length === 0) {
    return { status: "unknown", reason: "no-eligible-runs", excluded_reruns: excludedReruns };
  }
  durations.sort((a, b) => a - b);
  return {
    status: "measured",
    sample_size: durations.length,
    excluded_reruns: excludedReruns,
    p50_minutes: Number(percentile(durations, 0.5).toFixed(2)),
    p90_minutes: Number(percentile(durations, 0.9).toFixed(2)),
    min_minutes: Number(durations[0].toFixed(2)),
    max_minutes: Number(durations[durations.length - 1].toFixed(2)),
  };
}

function walkFiles(dir, extensions, out = []) {
  if (!existsSync(dir)) return out;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === "target" || entry.name === "node_modules" || entry.name.startsWith(".")) continue;
    const full = join(dir, entry.name);
    if (entry.isDirectory()) walkFiles(full, extensions, out);
    else if (extensions.some((ext) => entry.name.endsWith(ext))) out.push(full);
  }
  return out;
}

/**
 * 4. Repo-wide non-test source size & >500-line file inventory across all areas.
 */
export function measureRepoWideSize(repoRoot = REPO_ROOT, lineThreshold = LARGE_FILE_LINE_THRESHOLD) {
  const byArea = {};
  const largeFiles = [];
  let totalFiles = 0;
  let totalLines = 0;

  for (const area of SOURCE_AREAS) {
    const rootDir = join(repoRoot, area.dir);
    const files = walkFiles(rootDir, area.extensions);
    let areaFiles = 0;
    let areaLines = 0;
    let areaOverThreshold = 0;

    for (const fullPath of files) {
      const rel = toPosixRelative(repoRoot, fullPath);
      if (isTestSourceFile(rel)) continue;
      const content = readFileSync(fullPath, "utf8");
      const lines = content.length === 0 ? 0 : content.split("\n").length;
      areaFiles += 1;
      areaLines += lines;
      totalFiles += 1;
      totalLines += lines;
      if (lines > lineThreshold) {
        areaOverThreshold += 1;
        largeFiles.push({ path: rel, area: area.key, lines });
      }
    }

    byArea[area.key] = {
      files: areaFiles,
      lines: areaLines,
      files_over_threshold: areaOverThreshold,
    };
  }

  largeFiles.sort((a, b) => b.lines - a.lines || a.path.localeCompare(b.path));

  return {
    status: "measured",
    line_threshold: lineThreshold,
    total_files: totalFiles,
    total_lines: totalLines,
    files_over_threshold: largeFiles.length,
    by_area: byArea,
    largest_files: largeFiles.slice(0, 15),
  };
}

/**
 * 5. Audio/AI pipeline health from a pinned reference receipt (aggregate numbers only, no transcript).
 */
export function measureAudioAiPipelineHealth(repoRoot = REPO_ROOT, receiptRel = DEFAULT_PIPELINE_RECEIPT_REL) {
  const fullPath = join(repoRoot, receiptRel);
  if (!existsSync(fullPath)) {
    return { status: "unknown", reason: "missing-receipt", source: receiptRel };
  }
  const raw = readFileSync(fullPath, "utf8");
  const receipt = JSON.parse(raw);

  // Support both the SoU40 A/B receipt shape and the M5 single-run receipt shape.
  if (receipt.full_recording_runs) {
    const versions = Object.keys(receipt.full_recording_runs);
    const completedVersion = versions.find((v) => receipt.full_recording_runs[v]?.status === "completed") ?? versions[versions.length - 1];
    const run = receipt.full_recording_runs[completedVersion];
    const qualityRows = receipt.measurement_only_quality?.[completedVersion] ?? [];
    const q025 = qualityRows.find((row) => row.collar_seconds === 0.25);
    const q000 = qualityRows.find((row) => row.collar_seconds === 0.0);
    return {
      status: run?.status === "completed" ? "measured" : "unknown",
      source: receiptRel,
      source_sha256: sha256Text(raw),
      source_revision: receipt.source_revision ?? null,
      platform: receipt.observed_platform ?? null,
      onnx_runtime: run?.onnx_runtime ?? completedVersion ?? null,
      wall_seconds: run?.wall_seconds ?? null,
      peak_memory_bytes: run?.observed_darwin_peak_physical_footprint_bytes ?? run?.observed_peak_rss_bytes ?? null,
      speaker_count: run?.speaker_count ?? null,
      der_collar_0_25: q025?.observed_der ?? null,
      der_collar_0_00: q000?.observed_der ?? null,
    };
  }

  return {
    status: "measured",
    source: receiptRel,
    source_sha256: sha256Text(raw),
    source_revision: receipt.source_revision ?? null,
    platform: receipt.platform ?? "linux-x86_64-cpu",
    onnx_runtime: receipt.ort_lib_location ?? null,
    wall_seconds: receipt.wall_seconds ?? null,
    peak_memory_bytes: receipt.max_rss_kb ? receipt.max_rss_kb * 1024 : (receipt.cgroup_memory_peak_bytes ?? null),
    speaker_count: receipt.speaker_count ?? null,
    der_collar_0_25: receipt.der_collar_0_25 ?? null,
    der_collar_0_00: receipt.der_collar_0_00 ?? null,
  };
}

export function collectSagascriptMetrics({ repoRoot = REPO_ROOT, ciRuns = null, pipelineReceiptRel = DEFAULT_PIPELINE_RECEIPT_REL } = {}) {
  return {
    schema_version: SCHEMA_VERSION,
    metric_set: METRIC_SET,
    generated_at_utc: new Date().toISOString().replace(/\.\d{3}Z$/, "Z"),
    metrics: {
      clippy_policy_debt: measureClippyPolicyDebt(repoRoot),
      architecture_drift: measureArchitectureDrift(repoRoot),
      pr_ci_wall_time_p50: measurePrCiWallTime(ciRuns),
      repo_wide_size: measureRepoWideSize(repoRoot),
      audio_ai_pipeline_health: measureAudioAiPipelineHealth(repoRoot, pipelineReceiptRel),
    },
  };
}

function parseCliArgs(argv) {
  const options = { output: null, ciRunsFile: null, pipelineReceipt: DEFAULT_PIPELINE_RECEIPT_REL, help: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--output" && argv[i + 1]) options.output = resolve(argv[++i]);
    else if (arg === "--ci-runs-file" && argv[i + 1]) options.ciRunsFile = resolve(argv[++i]);
    else if (arg === "--pipeline-receipt" && argv[i + 1]) options.pipelineReceipt = argv[++i];
    else if (arg === "--help" || arg === "-h") options.help = true;
    else throw new Error(`unknown or incomplete argument: ${arg}`);
  }
  return options;
}

function main(argv) {
  const options = parseCliArgs(argv);
  if (options.help) {
    console.log("Usage: node scripts/code-health-sagascript-metrics.mjs [--output PATH] [--ci-runs-file PATH] [--pipeline-receipt REL]");
    return 0;
  }
  const ciRuns = options.ciRunsFile ? JSON.parse(readFileSync(options.ciRunsFile, "utf8")) : null;
  const report = collectSagascriptMetrics({ repoRoot: REPO_ROOT, ciRuns, pipelineReceiptRel: options.pipelineReceipt });
  const serialized = `${JSON.stringify(report, null, 2)}\n`;
  if (options.output) {
    mkdirSync(dirname(options.output), { recursive: true });
    writeFileSync(options.output, serialized, "utf8");
  } else {
    process.stdout.write(serialized);
  }
  return 0;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    process.exit(main(process.argv.slice(2)));
  } catch (error) {
    console.error(error.message);
    process.exit(2);
  }
}
