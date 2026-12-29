import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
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
  assert.ok(repo_wide_size.by_area.frontend_svelte.files > 0);

  assert.equal(audio_ai_pipeline_health.status, "measured");
  assert.ok(audio_ai_pipeline_health.peak_memory_bytes > 0);
  assert.ok(audio_ai_pipeline_health.der_collar_0_25 > 0 && audio_ai_pipeline_health.der_collar_0_25 < 1);

  const json = JSON.stringify(report);
  assert.doesNotMatch(json, /\/Users\/|\/home\/|C:\\\\/, "report must contain no absolute host paths");
});

test("measurePrCiWallTime computes p50/p90 and excludes reruns over 90 minutes", () => {
  const runs = [
    { event: "pull_request", conclusion: "success", createdAt: "2026-12-01T10:00:00Z", updatedAt: "2026-12-01T10:10:00Z" },
    { event: "pull_request", conclusion: "success", createdAt: "2026-12-02T10:00:00Z", updatedAt: "2026-12-02T10:20:00Z" },
    { event: "pull_request", conclusion: "success", createdAt: "2026-12-03T10:00:00Z", updatedAt: "2026-12-03T10:30:00Z" },
    { event: "pull_request", conclusion: "success", createdAt: "2026-12-04T10:00:00Z", updatedAt: "2026-12-04T14:00:00Z" }, // rerun > 90m
    { event: "pull_request", conclusion: "failure", createdAt: "2026-12-05T10:00:00Z", updatedAt: "2026-12-05T10:05:00Z" },
    { event: "push", conclusion: "success", createdAt: "2026-12-06T10:00:00Z", updatedAt: "2026-12-06T10:05:00Z" },
  ];
  const result = measurePrCiWallTime(runs);
  assert.equal(result.status, "measured");
  assert.equal(result.sample_size, 3);
  assert.equal(result.excluded_reruns, 1);
  assert.equal(result.p50_minutes, 20);
  assert.equal(result.min_minutes, 10);
  assert.equal(result.max_minutes, 30);
});

test("synthetic fixture verifies missing files report unknown and test files are excluded from repo_wide_size", () => {
  const dir = mkdtempSync(join(tmpdir(), "sagascript-metrics-test-"));
  try {
    assert.equal(measureClippyPolicyDebt(dir).status, "unknown");
    assert.equal(measureArchitectureDrift(dir).status, "unknown");
    assert.equal(measureAudioAiPipelineHealth(dir).status, "unknown");

    mkdirSync(join(dir, "src/lib"), { recursive: true });
    writeFileSync(join(dir, "src/lib/Big.svelte"), `${"x\n".repeat(505)}`, "utf8");
    writeFileSync(join(dir, "src/lib/Big.test.ts"), `${"x\n".repeat(900)}`, "utf8");
    const size = measureRepoWideSize(dir, 500);
    assert.equal(size.total_files, 1);
    assert.equal(size.files_over_threshold, 1);
    assert.equal(size.largest_files[0].path, "src/lib/Big.svelte");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
