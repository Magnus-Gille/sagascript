import { readFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";
import references from "../test-audio/saga-587-iphone-references.json" with { type: "json" };

const languages = ["sv", "en", "mixed"];
const cacheStates = ["cold", "warm"];
const qualityFields = ["name", "number", "negation", "meaning"];
const trialsPerClip = 3;
const clipLanguages = new Map(references.map(({ id, language }) => [id, language]));

function summarizeGroup(runs, expected) {
  const ready = runs.filter((run) => run.result === "ready");
  const times = ready.map((run) => run.elapsedMs).sort((a, b) => a - b);
  const upperMiddle = Math.floor(times.length / 2);
  let medianMs = null;
  if (times.length % 2 === 1) medianMs = times[upperMiddle];
  else if (times.length > 0) medianMs = times[upperMiddle - 1] + (times[upperMiddle] - times[upperMiddle - 1]) / 2;

  return {
    expected,
    ready: ready.length,
    failed: runs.length - ready.length,
    missing: expected - runs.length,
    medianMs,
    correct: Object.fromEntries(qualityFields.map((field) => [field, ready.filter((run) => run.quality[field]).length])),
    allCorrect: ready.filter((run) => qualityFields.every((field) => run.quality[field])).length,
  };
}

function validateRun(run, index) {
  const reject = (message) => {
    throw new Error(`Run ${index + 1}: ${message}`);
  };

  if (!run || typeof run !== "object" || Array.isArray(run)) reject("expected a run object");
  if (typeof run.model !== "string" || !/^[\w.+-]+@[\w.+-]+$/.test(run.model)) {
    reject("expected model in name@revision form");
  }
  if (!clipLanguages.has(run.clip)) reject("unknown clip");
  if (typeof run.audioSha256 !== "string" || !/^[a-f0-9]{64}$/.test(run.audioSha256)) {
    reject("expected a lowercase audio SHA-256");
  }
  if (!cacheStates.includes(run.cache)) reject("cache must be cold or warm");
  if (!Number.isInteger(run.trial) || run.trial < 1 || run.trial > trialsPerClip) {
    reject(`trial must be between 1 and ${trialsPerClip}`);
  }
  if (run.result === "failed") {
    if ("elapsedMs" in run || "quality" in run) reject("failed runs omit elapsedMs and quality");
    return;
  }
  if (run.result !== "ready") reject("result must be ready or failed");
  if (!Number.isSafeInteger(run.elapsedMs) || run.elapsedMs < 0) {
    reject("elapsedMs must be a nonnegative integer");
  }
  if (!qualityFields.every((field) => typeof run.quality?.[field] === "boolean")) {
    reject("quality must contain a boolean for name, number, negation and meaning");
  }
}

export function summarizePilot(rows) {
  if (!Array.isArray(rows) || rows.length === 0) throw new Error("Expected a nonempty run array");

  const models = new Map();
  const hashes = new Map();
  const clipsByHash = new Map();
  const seen = new Set();
  for (const [index, run] of rows.entries()) {
    validateRun(run, index);
    const key = `${run.model}/${run.clip}/${run.cache}/${run.trial}`;
    if (seen.has(key)) throw new Error(`Run ${index + 1}: duplicate trial ${key}`);
    seen.add(key);

    if (hashes.has(run.clip) && hashes.get(run.clip) !== run.audioSha256) {
      throw new Error(`Run ${index + 1}: audio differs for ${run.clip}`);
    }
    const previousClip = clipsByHash.get(run.audioSha256);
    if (previousClip && previousClip !== run.clip) {
      throw new Error(`Run ${index + 1}: audio reused for ${previousClip} and ${run.clip}`);
    }
    hashes.set(run.clip, run.audioSha256);
    clipsByHash.set(run.audioSha256, run.clip);

    if (!models.has(run.model)) models.set(run.model, []);
    models.get(run.model).push(run);
  }

  const summaries = [...models.keys()].sort().map((model) => ({
    model,
    languages: Object.fromEntries(
      languages.map((language) => {
        const expected = references.filter((clip) => clip.language === language).length * trialsPerClip;
        const runs = models.get(model).filter((run) => clipLanguages.get(run.clip) === language);
        return [
          language,
          Object.fromEntries(
            cacheStates.map((cache) => [
              cache,
              summarizeGroup(
                runs.filter((run) => run.cache === cache),
                expected,
              ),
            ]),
          ),
        ];
      }),
    ),
  }));
  const complete = summaries.every(({ languages: groups }) =>
    Object.values(groups).every((group) => cacheStates.every((cache) => group[cache].missing === 0)),
  );
  return { schemaVersion: 1, complete, models: summaries };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    const [file, ...rest] = process.argv.slice(2);
    if (!file || rest.length > 0) throw new Error("Usage: node scripts/iphone-pilot-benchmark.mjs RUNS.json");
    const report = summarizePilot(JSON.parse(await readFile(file, "utf8")));
    process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
    if (!report.complete) process.exitCode = 2;
  } catch (error) {
    process.stderr.write(`${error.message}\n`);
    process.exitCode = 1;
  }
}
