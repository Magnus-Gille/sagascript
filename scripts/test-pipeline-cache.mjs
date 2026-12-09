import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  REPO_ROOT,
  actionInput,
  actionNames,
  allSteps,
  loadAction,
  loadWorkflow,
  readRepoFile,
  workflowFiles,
} from "./lib/ci-workflow.mjs";

const rustCacheRef = "Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6";

const [testBuildWorkflow, windowsWorkflow] = await Promise.all([
  readFile(new URL("../.github/workflows/test-build.yml", import.meta.url), "utf8"),
  readFile(new URL("../.github/workflows/windows-package.yml", import.meta.url), "utf8"),
]);

function section(content, startMarker, endMarker) {
  const start = content.indexOf(startMarker);
  const end = content.indexOf(endMarker, start + startMarker.length);
  assert.ok(start >= 0 && end > start, `section exists: ${startMarker}`);
  return content.slice(start, end);
}

test("CI rust caches use the reviewed immutable action revision", () => {
  const cacheUses = (steps) => steps.map((step) => step.uses).filter((uses) => uses?.startsWith("Swatinem/rust-cache@"));
  // The cache is part of the setup action (#358), the one place that names the revision; ci.yml's
  // six Rust lanes (test-macos, build-macos, test-linux, msrv-linux #353, test-windows, build-windows)
  // reach it through the action, which scripts/test-ci-parallel-gates.mjs checks lane by lane;
  // frontend-linux installs no Rust and skips it (SAGA-546).
  assert.deepEqual(cacheUses(loadAction("setup").steps), [rustCacheRef]);
  assert.deepEqual(
    cacheUses(allSteps(loadWorkflow()).map(({ step }) => step)),
    [],
    "a ci.yml lane that names its own rust-cache would bypass the shared setup",
  );
});

// SAGA-546: the release, signed test and Windows package builds saved Rust caches of 1.2 to 1.6 GB that
// no later run restored (the version bump, the runner image or eviction always came first), and saved
// after main's CI entries on the same push they made GitHub evict those. They compile cold.
test("only the setup action keeps a Rust cache: no other workflow saves or restores one (SAGA-546)", () => {
  for (const file of workflowFiles()) {
    for (const { job, step } of allSteps(loadWorkflow(file))) {
      const where = `${file} job ${job.id} step "${step.name}"`;
      assert.ok(!step.uses?.startsWith("Swatinem/rust-cache@"), `${where} must not keep a Rust cache of its own`);
      if (step.uses?.startsWith("actions/cache")) {
        assert.doesNotMatch(String(step.with.path ?? ""), /target/, `${where} must not cache a Cargo target directory`);
      }
    }
  }
  assert.doesNotMatch(windowsWorkflow, /name: Identify Windows runner image|steps\.windows-image\./);
  assert.doesNotMatch(testBuildWorkflow, /name: Cache Rust dependencies/);
});

test("Windows candidates cache only verified models with a candidate primary key", () => {
  const modelCacheStart = windowsWorkflow.indexOf("name: Cache downloaded models");
  const identityStart = windowsWorkflow.indexOf("name: Pin validated Windows build identity");
  const nodeStart = windowsWorkflow.indexOf("name: Install Node.js");
  assert.ok(nodeStart >= 0 && modelCacheStart > nodeStart && identityStart > modelCacheStart);

  const cache = section(windowsWorkflow, "name: Cache downloaded models", "name: Pin validated Windows build identity");
  // SHA-pinned (#354); the trailing comment names the v6 release it resolves to. Restore only (SAGA-546):
  // the last step of the job saves the cache, on main.
  assert.match(cache, /uses: actions\/cache\/restore@[0-9a-f]{40} # v6\.\d+\.\d+$/m);
  assert.match(cache, /id: models-cache/);
  assert.match(cache, /path: ~\\AppData\\Roaming\\Sagascript\\Models/);
  assert.equal((cache.match(/^\s*path:/gm) ?? []).length, 1, "cache must contain one exact model path");
  assert.equal(
    cache.match(/^\s*path:\s*(.+)$/m)?.[1],
    "~\\AppData\\Roaming\\Sagascript\\Models",
    "cache must exclude settings and logs from the model path",
  );
  assert.match(
    cache,
    /key: windows-models-package-\$\{\{ matrix\.architecture \}\}-\$\{\{ hashFiles\('src-tauri\/crates\/sagascript-core\/src\/models\/sources\.rs', 'src-tauri\/crates\/sagascript-core\/src\/transcription\/pianissimo_model\.rs', 'src-tauri\/crates\/sagascript-core\/src\/transcription\/model\.rs', 'src-tauri\/crates\/sagascript-core\/src\/diarization\/model\.rs'\) \}\}/,
  );
  assert.match(cache, /restore-keys:[\s\S]*windows-models-package-\$\{\{ matrix\.architecture \}\}-[\s\S]*windows-models-/);
  const saveStart = windowsWorkflow.indexOf("name: Save downloaded models cache");
  const save = windowsWorkflow.slice(saveStart);
  assert.ok(saveStart > windowsWorkflow.indexOf("name: Upload internal Windows candidate"), "the models save must be the last step");
  assert.match(save, /uses: actions\/cache\/save@[0-9a-f]{40} # v6\.\d+\.\d+$/m);
  assert.match(save, /key: \$\{\{ steps\.models-cache\.outputs\.cache-primary-key \}\}/);
  assert.equal(save.match(/^\s*path:\s*(.+)$/m)?.[1], "~\\AppData\\Roaming\\Sagascript\\Models");
  assert.match(save, /if: success\(\) && github\.ref == 'refs\/heads\/main' && steps\.models-cache\.outputs\.cache-hit != 'true'/);
  const nativeGate = windowsWorkflow.indexOf("name: Gate real Windows transcription");
  const englishGate = windowsWorkflow.indexOf("name: Gate repeated English dictation");
  assert.ok(nativeGate > modelCacheStart && englishGate > nativeGate);
  assert.ok(
    windowsWorkflow.indexOf("& $binary download-model nb-whisper-tiny", nativeGate) > modelCacheStart,
    "native smoke must verify restored models after cache restore",
  );
  assert.ok(
    windowsWorkflow.indexOf("& $binary download-model base.en", englishGate) > modelCacheStart,
    "English benchmark must verify restored base.en after cache restore",
  );
});

// SAGA-546: a cache saved from refs/pull/N/merge or refs/tags/vX is scoped to that ref and can never be
// read by another run, yet it counts against the repository's 10 GB limit and evicts what main saved.
test("only main saves Actions caches (SAGA-546)", () => {
  const mainOnly = "github.ref == 'refs/heads/main'";
  const units = [
    ...workflowFiles().map((file) => ({
      label: `.github/workflows/${file}`,
      steps: allSteps(loadWorkflow(file)).map(({ step }) => step),
    })),
    ...actionNames().map((name) => ({ label: `.github/actions/${name}`, steps: loadAction(name).steps })),
  ];
  let rustCaches = 0;
  let saves = 0;
  for (const { label, steps } of units) {
    for (const step of steps) {
      const where = `${label} step "${step.name}"`;
      if (step.uses?.startsWith("Swatinem/rust-cache@")) {
        rustCaches += 1;
        assert.equal(step.with["save-if"], `\${{ ${mainOnly} }}`, `${where} must save the Rust cache only on main`);
      }
      if (step.uses?.startsWith("actions/cache/save@")) {
        saves += 1;
        assert.ok(step.condition?.includes(mainOnly), `${where} must save only on main, got: ${step.condition}`);
      }
      if (step.uses?.startsWith("actions/cache@")) {
        assert.fail(`${where} uses the combined actions/cache, which saves on every ref; split it into restore + save`);
      }
    }
  }
  assert.ok(rustCaches === 1 && saves >= 6, `the scan must find the cache steps (rust ${rustCaches}, save ${saves})`);
});

// SAGA-546: the setup action restores the native build lanes' models; a composite action has no post-job
// step, so each native build lane saves them itself, last, on main, under the key and path it restored.
test("the native build lanes save the models the setup action restored, on main and last (SAGA-546)", () => {
  const setup = loadAction("setup");
  const restore = setup.steps.find((step) => step.name === "Cache downloaded models");
  assert.match(restore.uses, /^actions\/cache\/restore@[0-9a-f]{40}$/);
  assert.equal(restore.id, "models-cache");
  assert.equal(setup.doc.outputs["models-cache-hit"].value, "${{ steps.models-cache.outputs.cache-hit }}");
  assert.equal(setup.doc.outputs["models-cache-key"].value, "${{ steps.models-cache.outputs.cache-primary-key }}");
  const restorePath = { macOS: "~/Library/Application Support/Sagascript/Models", Windows: "~\\AppData\\Roaming\\Sagascript\\Models" };
  assert.equal(restore.with.path, `\${{ runner.os == 'Windows' && '${restorePath.Windows}' || '${restorePath.macOS}' }}`);
  const lanes = [];
  for (const file of workflowFiles()) {
    for (const job of loadWorkflow(file).jobs) {
      const setupStep = job.steps.find((step) => step.uses === "./.github/actions/setup");
      if (!setupStep || actionInput(setup, setupStep, "native-build") !== "true") continue;
      const where = `${file} job ${job.id}`;
      lanes.push(where);
      const save = job.steps.at(-1);
      assert.equal(save.name, "Save downloaded models cache", `${where} must save the models as its last step`);
      assert.match(save.uses, /^actions\/cache\/save@[0-9a-f]{40}$/);
      assert.equal(
        save.condition,
        `\${{ success() && github.ref == 'refs/heads/main' && steps.${setupStep.id}.outputs.models-cache-hit != 'true' }}`,
      );
      assert.equal(save.with.key, `\${{ steps.${setupStep.id}.outputs.models-cache-key }}`);
      const os = String(job.runsOn).startsWith("windows-") ? "Windows" : "macOS";
      assert.equal(save.with.path, restorePath[os], `${where} must save the path the setup action restores on ${os}`);
    }
  }
  assert.deepEqual(lanes, ["ci.yml job build-macos", "ci.yml job build-windows"]);
});

// SAGA-546: the repository's Actions cache holds 10 GB, and GitHub evicts the least recently used entries
// first. Every cache that saves therefore has its measured size here. The regular CI entries (every one
// not marked `bestEffort`, plus npm) must leave 10% headroom under the limit, or the Rust entries every
// pull request compiles from are the ones evicted; with the best-effort entries, everything must still fit
// the limit. This is a steady-state budget: eviction goes by last access, so it makes the CI entries'
// retention likely, not guaranteed. Sizes in MB
// as `gh cache list` reports them on 2026-11-09 (the Rust entries evicted before then: the restore logs of
// main's CI run 42484311483). `rows` is the job's matrix size: a saving step in a matrix job saves once
// per row, so a new row needs a new measurement. A new cache, or a lane that installs Rust through the
// setup action in any workflow, fails this test until it has an entry.
//
// Which entries survive: the CI lanes read their entries on every pull request and every main push, so
// they are always among the most recently used. `bestEffort` entries are read only by the release prebuild
// and Windows package runs; when a lockfile change starts a new Rust generation, they are older than the
// previous generation (read at the start of that push's runs) and are evicted first. That costs a download.
const CACHE_LIMIT_MB = 9536; // 10 GB, conservatively in bytes
const CACHE_BUDGET = {
  // The setup action's Rust cache, one entry per lane that installs Rust (key: cache-key and OS).
  // The four gate lanes (test-*, msrv-linux) are measured from main's first saves after cargo-gates.mjs
  // started overriding Cargo.toml's dev-profile `opt-level = 3` for dependencies (SAGA-399) to 0 in CI
  // (SAGA-546), on 2026-11-15 (main CI run 43765401320). Without the override they were 2980, 2095, 1991
  // and 1175.
  "ci.yml job test-macos Rust cache": { mb: 1110 }, // sagascript-ci-checks, Darwin
  "ci.yml job build-macos Rust cache": { mb: 640 }, // sagascript-ci-native, Darwin
  "ci.yml job test-linux Rust cache": { mb: 2149 }, // sagascript-ci, Linux (both workspaces)
  "ci.yml job msrv-linux Rust cache": { mb: 662 }, // sagascript-msrv, Linux
  "ci.yml job test-windows Rust cache": { mb: 1073 }, // sagascript-ci-checks, Windows
  "ci.yml job build-windows Rust cache": { mb: 635 }, // sagascript-ci-native, Windows
  // Steps that save.
  '.github/actions/setup step "Save apt packages cache"': { mb: 59 }, // one key for every Linux lane
  // macos-models restores from the release model set through its `macos-models-` restore key, so it saves 131.
  'ci.yml job build-macos step "Save downloaded models cache"': { mb: 131 },
  'ci.yml job build-windows step "Save downloaded models cache"': { mb: 22 },
  'release-quality-gate.yml job quality-gate step "Save downloaded models cache"': { mb: 131, bestEffort: true },
  'release-quality-gate.yml job quality-gate step "Save diarization fixture cache"': { mb: 1, bestEffort: true },
  // Saves on the arm64 row only.
  'windows-package.yml job build-windows-candidate step "Save pinned LLVM cache"': { mb: 807, rows: 2, bestEffort: true },
  'windows-package.yml job build-windows-candidate step "Save downloaded models cache"': { mb: 837, rows: 2, bestEffort: true }, // arm64 688, x64 149
};
// setup-node's npm caches are outside the main-only rule: it saves on any ref whose lockfile hash main
// has no entry for. Measured: main 191 (45 to 55 per OS), pull request refs 306 (6 entries).
const NPM_MB = 500;

// The number of rows a job's matrix runs. Only the shapes in use are supported; extend for others.
function matrixRows(job) {
  const matrix = job.strategy?.matrix;
  if (matrix === undefined) return 1;
  assert.equal(typeof matrix, "object", `job ${job.id}: a matrix expression cannot be counted here`);
  const { include = [], exclude = [], ...axes } = matrix;
  const sizes = Object.values(axes);
  if (sizes.length === 0) return include.length;
  assert.ok(include.length === 0, `job ${job.id}: count matrix axes plus include by hand`);
  assert.ok(sizes.every(Array.isArray), `job ${job.id}: every matrix axis must be a literal list`);
  return sizes.reduce((rows, axis) => rows * axis.length, 1) - exclude.length;
}

test("every cache that saves has a measured size; the regular CI caches leave 10% headroom and all fit the 10 GB limit (SAGA-546)", () => {
  const setup = loadAction("setup");
  const found = {};
  for (const file of workflowFiles()) {
    for (const job of loadWorkflow(file).jobs) {
      const rows = matrixRows(job);
      for (const step of job.steps) {
        if (step.uses === "./.github/actions/setup" && actionInput(setup, step, "rust") !== "false") {
          found[`${file} job ${job.id} Rust cache`] = rows;
        }
        if (step.uses?.startsWith("actions/cache/save@") || step.uses?.startsWith("actions/cache@")) {
          found[`${file} job ${job.id} step "${step.name}"`] = rows;
        }
      }
    }
  }
  for (const name of actionNames()) {
    for (const step of loadAction(name).steps) {
      if (step.uses?.startsWith("actions/cache/save@") || step.uses?.startsWith("actions/cache@")) {
        found[`.github/actions/${name} step "${step.name}"`] = 1;
      }
    }
  }
  assert.deepEqual(Object.keys(found).sort(), Object.keys(CACHE_BUDGET).sort(), "every cache that saves needs a measured budget entry");
  for (const [unit, rows] of Object.entries(found)) {
    assert.equal(CACHE_BUDGET[unit].rows ?? 1, rows, `${unit} saves once per matrix row: measure ${rows} entries`);
  }
  // The headroom covers the regular CI entries. `bestEffort` entries are read only by release and package
  // runs, so they are usually the least recently used and need not fit inside the 90%; everything together
  // must still fit the limit, or something would be evicted on every run, not only when a new Rust
  // generation is saved.
  const sumOf = (entries) => entries.reduce((sum, { mb }) => sum + mb, 0);
  const entries = Object.values(CACHE_BUDGET);
  const protectedMb = sumOf(entries.filter(({ bestEffort }) => !bestEffort)) + NPM_MB;
  const totalMb = sumOf(entries) + NPM_MB;
  assert.ok(
    protectedMb <= CACHE_LIMIT_MB * 0.9,
    `the regular CI caches total ${protectedMb} MB, more than 90% of the ${CACHE_LIMIT_MB} MB limit`,
  );
  assert.ok(totalMb <= CACHE_LIMIT_MB, `all caches total ${totalMb} MB, more than the ${CACHE_LIMIT_MB} MB limit`);
});

// SAGA-546: the Linux apt step restores cached .deb files, and only main saves them.
test("the setup action caches apt packages on Linux, restore-only off main (SAGA-546)", () => {
  const steps = loadAction("setup").steps;
  const at = (name) => steps.findIndex((step) => step.name === name);
  const keyStep = steps[at("Compute the apt cache key")];
  const restore = steps[at("Restore apt packages cache")];
  const install = steps[at("Install Tauri system dependencies")];
  const save = steps[at("Save apt packages cache")];
  assert.ok(keyStep && restore && install && save, "the apt cache steps exist");
  assert.ok(keyStep.index < restore.index && restore.index < install.index && install.index < save.index);
  for (const step of [keyStep, restore, install, save]) {
    assert.match(step.condition, /inputs\.linux-deps == 'true'/, `${step.name} runs only for linux-deps`);
  }
  assert.match(restore.uses, /^actions\/cache\/restore@[0-9a-f]{40}$/);
  assert.equal(restore.continueOnError, true, "a failed restore must fall back to downloading");
  assert.match(save.uses, /^actions\/cache\/save@[0-9a-f]{40}$/);
  assert.equal(save.continueOnError, true);
  for (const part of ["success()", "github.ref == 'refs/heads/main'", "steps.apt-cache.outputs.cache-hit != 'true'"]) {
    assert.ok(save.condition.includes(part), `save condition must include ${part}: ${save.condition}`);
  }
  assert.equal(restore.with.key, save.with.key);
  assert.equal(restore.with.path, save.with.path);
  assert.match(keyStep.run, /\$\{RUNNER_OS\}/);
  assert.match(keyStep.run, /\$\{ImageOS:-unknown\}/);
  assert.match(keyStep.run, /\$\{ImageVersion:-unknown\}/);
  assert.match(keyStep.run, /\$\{PACKAGES_HASH\}/);
  assert.equal(keyStep.env.PACKAGES_HASH, "${{ hashFiles('scripts/ci/apt-install-tauri-deps.sh') }}");
  assert.equal(install.env.APT_DEB_CACHE_DIR, "${{ steps.apt-key.outputs.dir }}");

  const script = readRepoFile("scripts/ci/apt-install-tauri-deps.sh");
  assert.doesNotMatch(script, /allow-unauthenticated|AllowInsecure|--force-yes|allow-insecure|trusted=yes|--no-check/i);
  assert.match(script, /sudo apt-get "\$\{APT_OPTS\[@\]\}" install -y --no-download/, "the retry/timeout structure stays");
  assert.match(script, /timeout "\$ATTEMPT_SECONDS" sudo apt-get/);
});

// Runs the real script with stubbed sudo/apt/dpkg: only a cached .deb whose SHA-256 the (signed) index
// lists for its package and version reaches apt's archive, and caching problems never fail the step.
test(
  "the apt script seeds only index-verified cached packages and never fails on the cache (SAGA-546)",
  { skip: process.platform === "win32" && "bash script" },
  () => {
    const root = mkdtempSync(join(tmpdir(), "apt-cache-"));
    try {
      const bin = join(root, "bin");
      const archive = join(root, "archive");
      const cache = join(root, "cache");
      for (const dir of [bin, archive, cache]) mkdirSync(dir);
      writeFileSync(join(cache, "good_1.0_amd64.deb"), "good package bytes");
      writeFileSync(join(cache, "tampered_1.0_amd64.deb"), "tampered bytes");
      symlinkSync(join(cache, "good_1.0_amd64.deb"), join(cache, "link_1.0_amd64.deb"));
      const goodSum = createHash("sha256").update("good package bytes").digest("hex");
      const stub = (name, body) => {
        writeFileSync(join(bin, name), `#!/usr/bin/env bash\n${body}\n`);
        chmodSync(join(bin, name), 0o755);
      };
      stub("sudo", 'exec "$@"');
      stub("timeout", 'shift; exec "$@"');
      stub("apt-get", "exit 0");
      // dpkg-deb -f FILE Package Version: the file name says which package the stub claims to be.
      stub("dpkg-deb", 'n=$(basename "$2"); echo "Package: ${n%%_*}"; echo "Version: 1.0"');
      // The index lists the good file's hash for every package, so the tampered one cannot match.
      stub("apt-cache", `echo "Package: $2"; echo "SHA256: ${goodSum}"`);
      stub("sha256sum", 'shasum -a 256 "$@" 2>/dev/null || command -p sha256sum "$@"');
      const run = (cacheDir) =>
        spawnSync("bash", [join(REPO_ROOT, "scripts/ci/apt-install-tauri-deps.sh")], {
          env: {
            ...process.env,
            PATH: `${bin}:${process.env.PATH}`,
            APT_ARCHIVE_DIR: archive,
            APT_DEB_CACHE_DIR: cacheDir,
            APT_SOURCES_DIR: root,
          },
          encoding: "utf8",
        });
      const seeded = run(cache);
      assert.equal(seeded.status, 0, seeded.stderr);
      assert.deepEqual(readdirSync(archive).sort(), ["good_1.0_amd64.deb"], "only the verified file is seeded");
      assert.match(seeded.stdout, /Seeded apt with 1 verified cached packages \(2 discarded\)/);
      // A cache directory that cannot be created (a file is in the way) is only a warning.
      const blocked = join(root, "blocked");
      writeFileSync(blocked, "not a directory");
      const failedExport = run(blocked);
      assert.equal(failedExport.status, 0, failedExport.stderr);
      assert.match(failedExport.stderr, /could not create the apt cache directory/);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
);

// A mirror that stalls twice in a row must not exhaust the retries: the second retry drops the
// mirror list for the canonical archive host (main's CI failed on a crawling regional mirror).
test(
  "the apt script leaves the mirror list for archive.ubuntu.com from the third attempt on",
  // The script edits sources with GNU `sed -i` and only ever runs on the Ubuntu CI runners; on
  // macOS (the release quality gate) BSD sed rejects it.
  { skip: process.platform !== "linux" && "Ubuntu CI script (GNU sed)" },
  () => {
    const root = mkdtempSync(join(tmpdir(), "apt-mirror-"));
    try {
      const bin = join(root, "bin");
      mkdirSync(bin);
      const sources = join(root, "sources.list");
      writeFileSync(sources, "deb mirror+file:/etc/apt/apt-mirrors.txt noble main\n");
      const log = join(root, "seen.log");
      const stub = (name, body) => {
        writeFileSync(join(bin, name), `#!/usr/bin/env bash\n${body}\n`);
        chmodSync(join(bin, name), 0o755);
      };
      stub("sudo", 'exec "$@"');
      stub("timeout", 'shift; exec "$@"');
      // `update` fails until the sources no longer name the mirror list; each call records them.
      stub(
        "apt-get",
        `case " $* " in *" update "*) cat "${sources}" >> "${log}"; grep -q 'mirror+file' "${sources}" && exit 1;; esac; exit 0`,
      );
      const result = spawnSync("bash", [join(REPO_ROOT, "scripts/ci/apt-install-tauri-deps.sh")], {
        env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, APT_SOURCES_DIR: root, APT_ARCHIVE_DIR: root },
        encoding: "utf8",
      });
      assert.equal(result.status, 0, result.stderr);
      const seen = readFileSync(log, "utf8").trim().split("\n");
      assert.equal(seen.length, 3, "two failures on the mirror list, then success on the plain host");
      assert.match(seen[0], /mirror\+file/);
      assert.match(seen[1], /mirror\+file/);
      assert.match(seen[2], /http:\/\/archive\.ubuntu\.com\/ubuntu\//);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
);
