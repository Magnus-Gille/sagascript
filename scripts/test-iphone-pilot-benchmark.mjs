import assert from "node:assert/strict";
import { test } from "node:test";
import { summarizePilot } from "./iphone-pilot-benchmark.mjs";

const clips = ["sv-01", "sv-02", "en-01", "en-02", "mixed-01", "mixed-02"];
const quality = { name: true, number: true, negation: true, meaning: true };

function matrix(model = "parakeet-v3@revision") {
  return clips.flatMap((clip, index) =>
    ["cold", "warm"].flatMap((cache) =>
      [1, 2, 3].map((trial) => ({
        model,
        clip,
        audioSha256: String(index).repeat(64),
        cache,
        trial,
        result: "ready",
        elapsedMs: 100 * trial,
        quality: { ...quality },
      })),
    ),
  );
}

test("reports coverage, critical facts and latency by language and cache state", () => {
  const rows = matrix();
  rows[0].quality.negation = false;
  const { complete, models } = summarizePilot(rows);
  assert.equal(complete, true);
  assert.deepEqual(models[0].languages.sv.cold, {
    expected: 6,
    ready: 6,
    failed: 0,
    missing: 0,
    medianMs: 200,
    correct: { name: 6, number: 6, negation: 5, meaning: 6 },
    allCorrect: 5,
  });
  assert.equal(models[0].languages.en.warm.ready, 6);
  assert.equal(models[0].languages.mixed.warm.ready, 6);
});

test("distinguishes failed runs from missing runs and keeps them out of latency", () => {
  const rows = matrix().slice(1);
  delete rows[0].elapsedMs;
  delete rows[0].quality;
  rows[0].result = "failed";
  const { complete, models } = summarizePilot(rows);
  assert.equal(complete, false);
  assert.deepEqual(models[0].languages.sv.cold, {
    expected: 6,
    ready: 4,
    failed: 1,
    missing: 1,
    medianMs: 250,
    correct: { name: 4, number: 4, negation: 4, meaning: 4 },
    allCorrect: 4,
  });
});

test("rejects duplicate runs and changes in audio across models", () => {
  const rows = matrix();
  assert.throws(() => summarizePilot([...rows, rows[0]]), /duplicate/);
  const next = matrix("pianissimo@revision");
  next[0].audioSha256 = "f".repeat(64);
  assert.throws(() => summarizePilot([...rows, ...next]), /audio differs/);
});

test("rejects the same audio assigned to independent clips", () => {
  const rows = matrix();
  for (const row of rows) row.audioSha256 = "f".repeat(64);
  assert.throws(() => summarizePilot(rows), /audio reused/);
});

test("rejects unexpected clips, trial numbers and unscored usable results", () => {
  const [row] = matrix();
  assert.throws(() => summarizePilot([{ ...row, clip: "sv-03" }]), /clip/);
  assert.throws(() => summarizePilot([{ ...row, trial: 4 }]), /trial/);
  assert.throws(() => summarizePilot([{ ...row, quality: { ...quality, meaning: null } }]), /quality/);
  assert.throws(() => summarizePilot([{ ...row, elapsedMs: -1 }]), /elapsedMs/);
});
