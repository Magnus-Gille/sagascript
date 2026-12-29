import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  METRIC_SET,
  SCHEMA_VERSION,
  collectSagascriptMetrics,
  measureArchitectureDrift,
  measureAudioAiPipelineHealth,
  measureClippyPolicyDebt,
  measurePrCiWallTime,
  measureRepoWideSize,
} from "./code-health-sagascript-metrics.mjs";

test("collectSagascriptMetrics produces all 5 repo metrics without absolute paths", () => {
  const report = collectSagascriptMetrics();
  assert.equal(report.schema_version, SCHEMA_VERSION);
  assert.equal(report.metric_set, METRIC_SET);
  assert.match(report.generated_at_utc, /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$/);

  const { clippy_policy_debt, architecture_drift, pr_ci_wall_time_p50, repo_wide_size, audio_ai_pipeline_health } = report.metrics;
  assert.equal(clippy_policy_debt.status, "measured");
  assert.ok(clippy_policy_debt.total >= 0);
  assert.ok("unwrap_used" in clippy_policy_debt.by_lint);

  assert.equal(architecture_drift.status, "measured");
  assert.ok(architecture_drift.commands_without_caller_count > 0);
  assert.ok(architecture_drift.known_drift_bullets > 0);

  // Without a supplied CI runs file, PR-CI p50 must report not_collected (never 0).
  assert.equal(pr_ci_wall_time_p50.status, "not_collected");

  assert.equal(repo_wide_size.status, "measured");
  assert.ok(repo_wide_size.total_files > 50);
  assert.ok(repo_wide_size.by_area.rust_core.files > 0);
  assert.ok(repo_wide_size.by_area.rust_ort_host.files > 0);
  assert.ok(repo_wide_size.by_area.frontend_svelte.files > 0);
  assert.ok(
    repo_wide_size.largest_files.every((f) => !f.path.endsWith("/tests.rs") && !f.path.includes("test_support")),
    "production file inventory must exclude tests.rs and test_support modules",
  );

  assert.equal(audio_ai_pipeline_health.status, "measured");
  assert.ok(audio_ai_pipeline_health.peak_memory_bytes > 0);
  assert.ok(audio_ai_pipeline_health.der_collar_0_25 > 0 && audio_ai_pipeline_health.der_collar_0_25 < 1);

  const json = JSON.stringify(report);
  assert.doesNotMatch(json, /\/Users\/|\/home\/|\/cache\/|C:\\\\/, "report must contain no absolute host paths");
});

test("measurePrCiWallTime computes p50/p90 and excludes in-progress, failed, and >90m rerun runs", () => {
  const runs = [
    {
      event: "pull_request",
      status: "completed",
      conclusion: "success",
      createdAt: "2026-12-01T10:00:00Z",
      updatedAt: "2026-12-01T10:10:00Z",
    },
    {
      event: "pull_request",
      status: "completed",
      conclusion: "success",
      createdAt: "2026-12-02T10:00:00Z",
      updatedAt: "2026-12-02T10:20:00Z",
    },
    {
      event: "pull_request",
      status: "completed",
      conclusion: "success",
      createdAt: "2026-12-03T10:00:00Z",
      updatedAt: "2026-12-03T10:30:00Z",
    },
    // In-progress run with null conclusion must be excluded.
    {
      event: "pull_request",
      status: "in_progress",
      conclusion: null,
      createdAt: "2026-12-04T10:00:00Z",
      updatedAt: "2026-12-04T10:01:00Z",
    },
    // Rerun > 90m must be excluded.
    {
      event: "pull_request",
      status: "completed",
      conclusion: "success",
      createdAt: "2026-12-04T10:00:00Z",
      updatedAt: "2026-12-04T14:00:00Z",
    },
    {
      event: "pull_request",
      status: "completed",
      conclusion: "failure",
      createdAt: "2026-12-05T10:00:00Z",
      updatedAt: "2026-12-05T10:05:00Z",
    },
    {
      event: "push",
      status: "completed",
      conclusion: "success",
      createdAt: "2026-12-06T10:00:00Z",
      updatedAt: "2026-12-06T10:05:00Z",
    },
  ];
  const result = measurePrCiWallTime(runs);
  assert.equal(result.status, "measured");
  assert.equal(result.sample_size, 3);
  assert.equal(result.excluded_reruns, 1);
  assert.equal(result.p50_minutes, 20);
  assert.equal(result.p90_minutes, 28);
  assert.equal(result.min_minutes, 10);
  assert.equal(result.max_minutes, 30);
});

test("path safety, line counting, test exclusions, unsupported receipts, and missing markers", () => {
  const dir = mkdtempSync(join(tmpdir(), "sagascript-metrics-test-"));
  const outside = mkdtempSync(join(tmpdir(), "sagascript-metrics-outside-"));
  try {
    // Missing files -> unknown.
    assert.equal(measureClippyPolicyDebt(dir).status, "unknown");
    assert.equal(measureArchitectureDrift(dir).status, "unknown");
    assert.equal(measureAudioAiPipelineHealth(dir).status, "unknown");

    // Path traversal outside repoRoot -> rejected (unknown).
    writeFileSync(join(outside, "leak.json"), JSON.stringify({ wall_seconds: 10, max_rss_kb: 100 }), "utf8");
    assert.equal(measureAudioAiPipelineHealth(dir, "../leak.json").status, "unknown");
    assert.equal(measureAudioAiPipelineHealth(dir, join(outside, "leak.json")).status, "unknown");

    // Unsupported receipt shape -> unknown (not measured with nulls).
    writeFileSync(join(dir, "unsupported.json"), JSON.stringify({ meetings: [] }), "utf8");
    assert.equal(measureAudioAiPipelineHealth(dir, "unsupported.json").status, "unknown");

    // Single-run receipt with absolute ort_lib_location -> sanitized to basename.
    writeFileSync(
      join(dir, "m5.json"),
      JSON.stringify({
        wall_seconds: 612.5,
        max_rss_kb: 1330940,
        ort_lib_location: "/cache/native/onnxruntime-ortsys-2.0.0-rc.12",
      }),
      "utf8",
    );
    const m5 = measureAudioAiPipelineHealth(dir, "m5.json");
    assert.equal(m5.status, "measured");
    assert.equal(m5.onnx_runtime, "onnxruntime-ortsys-2.0.0-rc.12");

    // Missing parser markers -> unknown (never fake zero).
    mkdirSync(join(dir, "src-tauri"), { recursive: true });
    writeFileSync(join(dir, "src-tauri/clippy-policy-baseline.json"), JSON.stringify({}), "utf8");
    assert.equal(measureClippyPolicyDebt(dir).status, "unknown");

    mkdirSync(join(dir, "src/lib"), { recursive: true });
    mkdirSync(join(dir, "docs"), { recursive: true });
    writeFileSync(join(dir, "src/lib/api.test.ts"), "export const x = 1;\n", "utf8");
    writeFileSync(join(dir, "docs/ARCHITECTURE.md"), "# Arch\n", "utf8");
    assert.equal(measureArchitectureDrift(dir).status, "unknown");

    // Exactly 500 newline-terminated lines must NOT be flagged as >500; 501 lines MUST be flagged.
    writeFileSync(join(dir, "src/lib/Exact500.svelte"), `${"x\n".repeat(500)}`, "utf8");
    writeFileSync(join(dir, "src/lib/Over500.svelte"), `${"x\n".repeat(501)}`, "utf8");
    writeFileSync(join(dir, "src/lib/Big.test.ts"), `${"x\n".repeat(900)}`, "utf8");
    // Rust tests.rs and test_support.rs must be excluded, and symlinks escaping repo must be skipped.
    mkdirSync(join(dir, "src-tauri/crates/sagascript-core/src"), { recursive: true });
    writeFileSync(join(dir, "src-tauri/crates/sagascript-core/src/tests.rs"), `${"x\n".repeat(600)}`, "utf8");
    writeFileSync(join(dir, "src-tauri/crates/sagascript-core/src/test_support.rs"), `${"x\n".repeat(600)}`, "utf8");
    writeFileSync(join(outside, "escape.svelte"), `${"x\n".repeat(600)}`, "utf8");
    symlinkSync(join(outside, "escape.svelte"), join(dir, "src/lib/Escape.svelte"));

    const size = measureRepoWideSize(dir, 500);
    assert.equal(size.by_area.rust_core.files, 0);
    assert.equal(size.by_area.frontend_svelte.files, 2);
    assert.equal(size.files_over_threshold, 1);
    assert.equal(size.largest_files[0].path, "src/lib/Over500.svelte");
    assert.equal(size.largest_files[0].lines, 501);
  } finally {
    rmSync(dir, { recursive: true, force: true });
    rmSync(outside, { recursive: true, force: true });
  }
});
