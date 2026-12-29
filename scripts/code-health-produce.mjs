import { execFileSync, spawnSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { basename, delimiter, dirname, isAbsolute, join, relative, resolve, sep } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  assembleReportBundle,
  assertCompletePageCount,
  assertNoAbsoluteArtifactPaths,
  buildCiFirstAttemptPayload,
  classifyCiWorkflowConfiguration,
  ciCohortUnavailableReason,
  ciUnavailableMeasurement,
  normalizeCiCohort,
  parseExportedCoverage,
  parseKnipCandidates,
  parseRustComplexity,
  parseWorkflowJobIds,
  repoSourcePath,
  sha256,
  stripCustomMetrics,
  validateCustomMetrics,
  wholeSecondUtc,
} from "./lib/code-health-producer.mjs";
import { validateObjective } from "./lib/code-health-objective.mjs";
import { summarizeCohorts } from "./ci-cohort-timings.mjs";
import { summarizeRun } from "./ci-run-timings.mjs";
import { collectSagascriptMetrics, measurePrCiWallTime } from "./code-health-sagascript-metrics.mjs";
import { canonical } from "./lib/code-health-schema.mjs";

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(SCRIPT_DIR, "..");
const TEMP_BASE = process.env.RUNNER_TEMP ?? "/private/tmp";
const CONFIG_PATH = join(REPO_ROOT, "docs/code-health-producer-v1.json");
const SCHEMA_PATH = join(REPO_ROOT, "docs/code-health-objective-v1.schema.json");
const TOOL_DIR = process.env.CODE_HEALTH_TOOL_DIR ?? "";
const MAX_CAPTURE_BYTES = 128 * 1024 * 1024;
const MAX_COMMAND_MS = 15 * 60 * 1000;
export const CI_API_TOOL = Object.freeze({ name: "github-actions-rest-api", version: "2022-11-28" });
export const KNIP_ARGS = ["--reporter", "json", "--no-progress", "--no-config-hints", "--no-exit-code"];

const config = JSON.parse(readFileSync(CONFIG_PATH, "utf8"));
const schema = JSON.parse(readFileSync(SCHEMA_PATH, "utf8"));
const sourceRefs = new Map();
const evidenceRefs = {};
const evidenceFiles = {};
const measurementsByScope = Object.fromEntries(config.scopes.map((scope) => [scope.name, {}]));
const collectionStatus = { producer_version: "1.0", collectors: {} };

export function parseProducerOptions(argv) {
  const parsed = { outputDir: null, mode: "static", includeCi: false, help: false };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--output-dir" && argv[index + 1]) parsed.outputDir = resolve(argv[++index]);
    else if (arg === "--mode" && argv[index + 1]) {
      parsed.mode = argv[++index];
      if (!["static", "ci-only"].includes(parsed.mode)) throw new Error("--mode must be static or ci-only");
    } else if (arg === "--ci") parsed.includeCi = true;
    else if (arg === "--help" || arg === "-h") parsed.help = true;
    else throw new Error(`unknown or incomplete argument: ${arg}`);
  }
  if (parsed.mode === "ci-only" && parsed.includeCi) throw new Error("--mode ci-only cannot be combined with --ci");
  return parsed;
}

function toolPath(name) {
  return TOOL_DIR ? join(TOOL_DIR, name) : name;
}

export function command(commandName, args, options = {}) {
  const commandEnv = { ...process.env, ...(options.env ?? {}) };
  if (TOOL_DIR) commandEnv.PATH = `${TOOL_DIR}${delimiter}${commandEnv.PATH ?? ""}`;
  const timeout = options.timeout ?? MAX_COMMAND_MS;
  // spawnSync requires integral milliseconds; flooring cannot extend a shared deadline.
  const integerTimeout = Number.isFinite(timeout) ? Math.floor(timeout) : 0;
  if (integerTimeout < 1) {
    throw new Error("command deadline has less than one millisecond remaining");
  }
  const result = spawnSync(commandName, args, {
    cwd: options.cwd ?? REPO_ROOT,
    env: commandEnv,
    encoding: "utf8",
    maxBuffer: MAX_CAPTURE_BYTES,
    timeout: integerTimeout,
    windowsHide: true,
  });
  const capture = commandCaptureMetadata(result);
  if (result.error) {
    throw new Error(`${commandName} could not run (${result.error.code ?? "spawn-error"}); ${capture}`);
  }
  if (result.status !== 0) {
    const diagnostic = safeFailureDiagnostic(result.stdout, result.stderr) || `exit ${result.status ?? result.signal ?? "unknown"}`;
    throw new Error(`${commandName} failed (${result.status ?? result.signal ?? "unknown"}): ${diagnostic}; ${capture}`);
  }
  return result.stdout;
}

function commandCaptureMetadata(result) {
  const stdoutBytes = capturedByteLength(result.stdout);
  const stderrBytes = capturedByteLength(result.stderr);
  const childSignal = typeof result.signal === "string" && /^[A-Z0-9]+$/.test(result.signal) ? result.signal : "none";
  return `capture stdout_bytes=${stdoutBytes} stderr_bytes=${stderrBytes} child_signal=${childSignal}`;
}

function capturedByteLength(output) {
  if (typeof output === "string") return Buffer.byteLength(output, "utf8");
  return Buffer.isBuffer(output) ? output.byteLength : 0;
}

function safeDiagnostic(value, maximumLength = 1600) {
  return String(value)
    .replace(/file:\/\/[^\s"'<>]+/gi, "<file-url>")
    .replace(/https?:\/\/[^\s"'<>]+/gi, "<url>")
    .replaceAll(REPO_ROOT, "<repo>")
    .replace(/\/(?:Users|private|var|tmp|Applications|opt|Library|System|Volumes|home|usr)\/[A-Za-z0-9._/-]+/g, "<local-path>")
    .replace(/(?:gh[pousr]_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]{20,})/g, "<redacted-token>")
    .replace(/\s+/g, " ")
    .trim()
    .slice(-maximumLength);
}

export function safeFailureDiagnostic(stdout, stderr) {
  const lines = [];
  let collectingFailures = false;
  let awaitingProcessCause = false;
  for (const [stream, value] of [
    ["stdout", stdout],
    ["stderr", stderr],
  ]) {
    if (typeof value !== "string") continue;
    for (const rawLine of value.split(/\r?\n/)) {
      const line = rawLine.replace(/\u001b\[[0-?]*[ -/]*[@-~]/g, "").trim();
      if (!line) {
        collectingFailures = false;
        awaitingProcessCause = false;
        continue;
      }
      const causeLine = line.replace(/^(?:error:\s*)?(?:Caused by:\s*)?/i, "");
      const processFailureHeader = /^process didn't exit successfully:/i.test(causeLine);
      const processSignal = /^process didn't exit successfully:.*\(signal:\s*(\d+)(?:,\s*|\s+\()([A-Z][A-Z0-9]+)(?::[^)]*)?\)?\)\s*$/.exec(
        causeLine,
      );
      const processExit = /^process didn't exit successfully:.*\(exit status:\s*(\d+)\)\s*$/.exec(causeLine);
      const continuationSignal = awaitingProcessCause && /^signal:\s*(\d+)(?:,\s*|\s+\()([A-Z][A-Z0-9]+)(?::[^)]*)?\)?\s*$/.exec(line);
      const continuationExit = awaitingProcessCause && /^exit status:\s*(\d+)\s*$/.exec(line);
      const panic = /^thread '([^']+)'(?: \(\d+\))? panicked\b/.exec(line);
      const section = /^---- (.+?) (?:stdout|stderr) ----$/.exec(line);
      const rustFailedTest = /^test (.+?) \.\.\. FAILED$/.exec(line);
      const swiftFailure = /^(?:✘|X) Test (.+?)(?: recorded an issue| failed)/.exec(line);
      const swiftDiagnostic = /^.+:\d+:\d+(?::\d+)?:\s*error:\s*(.+)$/i.exec(line);
      const dyldLoader = /^dyld(?:\[\d+\])?:\s+Library not loaded:\s*(.+)$/.exec(line);
      const dyldSymbolNotFound = /^dyld(?:\[\d+\])?:\s+symbol not found(?:\b|:)/i.test(line);
      const dyldLoaderOther = /^dyld(?:\[\d+\])?:\s+\S/i.test(line);
      const rustStackOverflow = /^(?:fatal runtime error:\s*stack overflow\b|thread '.+' has overflowed its stack\b)/i.test(line);
      const rustNonUnwindingPanic = /^(?:fatal runtime error:\s*non-unwinding panic\b|thread caused non-unwinding panic\b)/i.test(line);
      const rustFatalRuntime = /^fatal runtime error:\s*/i.test(line);
      const llvmProfileError = /^LLVM Profile Error:/i.test(line);
      const llvmRuntimeFatal = /^LLVM Profile Runtime:/i.test(line);
      const llvmError = /^LLVM ERROR:/i.test(line);
      const mallocAllocatorFatal =
        /\bmalloc:\s+(?:\*\*\*\s+)?(?:error|fatal|corruption|incorrect checksum|pointer being freed|heap corruption)\b/i.test(line);
      const mallocAllocatorDiagnostic = /\bmalloc:\s+\S/i.test(line);
      const nativeAssertionAbort = /^(?:Assertion failed:|GGML_ASSERT\b|ggml_abort:)/.test(line);
      const libcxxAbiTermination = /^libc\+\+abi:/i.test(line);
      const throwingTermination = /^terminate called after throwing\b/i.test(line);
      if (panic) lines.push(`${stream} test-failed: ${safeDiagnostic(panic[1]).slice(0, 400)}`);
      else if (processSignal || continuationSignal) {
        const match = processSignal ?? continuationSignal;
        lines.push(`${stream} child-signal: ${match[2]} (${match[1]})`);
      } else if (processExit || continuationExit) {
        const match = processExit ?? continuationExit;
        lines.push(`${stream} child-exit: ${match[1]}`);
      } else if (/^Caused by:\s*$/.test(line)) awaitingProcessCause = true;
      else if (processFailureHeader) {
        // Unknown child causes must not expose argv through generic error fallbacks.
      } else if (dyldLoader) {
        lines.push(`${stream} dyld-loader: Library not loaded`);
      } else if (dyldSymbolNotFound) {
        lines.push(`${stream} dyld-loader: symbol-not-found`);
      } else if (dyldLoaderOther) {
        lines.push(`${stream} dyld-loader: other`);
      } else if (rustStackOverflow) {
        lines.push(`${stream} rust-fatal-runtime: stack-overflow`);
      } else if (rustNonUnwindingPanic) {
        lines.push(`${stream} rust-fatal-runtime: non-unwinding-panic`);
      } else if (rustFatalRuntime) {
        lines.push(`${stream} rust-fatal-runtime: other`);
      } else if (llvmProfileError) {
        lines.push(`${stream} llvm-profile: error`);
      } else if (llvmRuntimeFatal) {
        lines.push(`${stream} llvm-runtime: fatal`);
      } else if (llvmError) {
        lines.push(`${stream} llvm: error`);
      } else if (mallocAllocatorFatal) {
        lines.push(`${stream} malloc-allocator: fatal`);
      } else if (mallocAllocatorDiagnostic) {
        lines.push(`${stream} malloc-allocator: diagnostic`);
      } else if (nativeAssertionAbort) {
        lines.push(`${stream} native-assertion: failed`);
      } else if (libcxxAbiTermination) {
        lines.push(`${stream} native-termination: libcxxabi`);
      } else if (throwingTermination) {
        lines.push(`${stream} native-termination: throwing`);
      } else if (section) lines.push(`${stream} test-failed: ${safeDiagnostic(section[1]).slice(0, 400)}`);
      else if (rustFailedTest) lines.push(`${stream} failed-test: ${safeDiagnostic(rustFailedTest[1]).slice(0, 400)}`);
      else if (swiftFailure) lines.push(`${stream} test-failed: ${safeDiagnostic(swiftFailure[1]).slice(0, 400)}`);
      else if (/^failures:$/.test(line)) {
        lines.push(`${stream} failures:`);
        collectingFailures = true;
      } else if (collectingFailures && /^(?:[A-Za-z0-9_.-]+::)+[A-Za-z0-9_.-]+$/.test(line)) {
        lines.push(`${stream} failed-test: ${safeDiagnostic(line).slice(0, 400)}`);
      } else if (/^(?:test result: FAILED|Executed \d+ tests?, with \d+ failures?)/i.test(line)) {
        lines.push(`${stream} ${line}`);
      } else if (swiftDiagnostic) {
        lines.push(`${stream} swift-error: ${safeDiagnostic(swiftDiagnostic[1]).slice(0, 400)}`);
      } else if (/^(?:error(?:\[[A-Z0-9]+\])?:|fatal error:|TypeError:|ReferenceError:|SyntaxError:)/i.test(line)) {
        lines.push(`${stream} ${safeDiagnostic(line).slice(0, 400)}`);
      } else if (/\b(?:ENOENT|EACCES|EPERM|PermissionDenied|Operation not permitted|Permission denied)\b/i.test(line)) {
        lines.push(`${stream} ${safeDiagnostic(line).slice(0, 400)}`);
      }
      if (!/^Caused by:\s*$/.test(line)) awaitingProcessCause = false;
      if (lines.length >= 80) break;
    }
    if (lines.length >= 80) break;
  }
  return lines.join(" | ").slice(-6000);
}

function git(args) {
  return command("git", args);
}

function gitTracked(prefix, extensions = null) {
  const paths = git(["ls-files", "-z", "--", prefix]).split("\0").filter(Boolean);
  return paths.filter((path) => !extensions || extensions.some((extension) => path.endsWith(extension))).sort();
}

function utcNow() {
  return wholeSecondUtc(new Date().toISOString());
}

function refForSource(path, line = 1, namespace = "source") {
  const safePath = repoSourcePath(path, REPO_ROOT);
  const key = `${namespace}\0${safePath}\0${line}`;
  if (!sourceRefs.has(key)) {
    const ref = `ref:src-${createHash("sha256").update(key).digest("hex").slice(0, 40)}`;
    sourceRefs.set(key, ref);
    evidenceRefs[ref] = { kind: "source", path: safePath, line };
  }
  return sourceRefs.get(key);
}

function evidenceRef(name) {
  return `ref:evidence-${name.replace(/[^a-z0-9-]/gi, "-").toLowerCase()}`;
}

function addEvidenceFile(path, data, ref = null) {
  evidenceFiles[path] = data;
  if (ref) evidenceRefs[ref] = { kind: "artifact-file", path };
}

function recordCollector(name, actualVersion, work) {
  const start = performance.now();
  const recordFailure = (error) => {
    collectionStatus.collectors[name] = {
      status: "failed",
      actual_tool_version: actualVersion,
      elapsed_seconds: Number(((performance.now() - start) / 1000).toFixed(3)),
      error: safeDiagnostic(error?.message ?? error, 6000),
    };
    return { status: "failed", error };
  };
  const recordSuccess = (value) => {
    collectionStatus.collectors[name] = {
      status: "measured",
      actual_tool_version: actualVersion,
      elapsed_seconds: Number(((performance.now() - start) / 1000).toFixed(3)),
      error: null,
    };
    return { status: "measured", value };
  };
  try {
    const value = work();
    if (value && typeof value.then === "function") {
      return Promise.resolve(value).then(recordSuccess, recordFailure);
    }
    return recordSuccess(value);
  } catch (error) {
    return recordFailure(error);
  }
}

function toolVersion(executable, args, options = {}) {
  return safeDiagnostic(command(executable, args, options))
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, 160);
}

function setFailure(scopeName, metricName, reason = "producer-error") {
  measurementsByScope[scopeName][metricName] = { status: "failed", reason };
}

function setMeasured(scopeName, metricName, value) {
  measurementsByScope[scopeName][metricName] = { status: "measured", ...value };
}

function addSourceInventoryEvidence(name, paths) {
  const path = `evidence/inventory-${name}.json`;
  const ref = evidenceRef(`inventory-${name}`);
  addEvidenceFile(path, { inventory: paths, inventory_kind: "git-tracked-source" }, ref);
  return { path, ref };
}

function collectRustComplexity(scopeName, files, executable, actualVersion) {
  const result = recordCollector(`complexity-${scopeName}`, actualVersion, () => {
    if (!files.length) throw new Error("selected complexity source inventory is empty");
    const reports = files.map((path) => {
      const stdout = command(executable, ["-p", path, "-m", "-F", "-O", "json", "--pr"]);
      const parsed = JSON.parse(stdout);
      const roots = Array.isArray(parsed) ? parsed : [parsed];
      if (roots.length !== 1 || !roots[0] || !Array.isArray(roots[0].spaces)) {
        throw new Error(`analyzer output for ${path} is malformed`);
      }
      return { path, ast: roots[0] };
    });
    const payload = parseRustComplexity(reports, config.complexity.threshold);
    if (payload.functions.length > 1000) throw new Error("selected complexity inventory exceeds the contract reference limit");
    const refs = [...new Set(payload.functions.map((item) => refForSource(item.path, item.start_line)))];
    const inventory = addSourceInventoryEvidence(scopeName, files);
    const functionEvidencePath = `evidence/functions-${scopeName}.json`;
    addEvidenceFile(
      functionEvidencePath,
      {
        algorithm: payload.algorithm,
        threshold: payload.threshold,
        source_inventory_ref: inventory.ref,
        functions: payload.functions,
      },
      evidenceRef(`functions-${scopeName}`),
    );
    return {
      payload: {
        algorithm: payload.algorithm,
        threshold: payload.threshold,
        eligible_functions: payload.eligible_functions,
        above_threshold_functions: payload.above_threshold_functions,
      },
      included_refs: refs,
      excluded_refs: [],
      tool: { name: "rust-code-analysis-cli", version: actualVersion },
      command: "rust-code-analysis-cli -p <selected-repository-path> -m -F -O json --pr",
      scope_policy: {
        configured_paths: config.complexity.scopes[scopeName],
        parser: config.complexity.function_inventory,
        algorithm: config.complexity.algorithm,
        threshold: config.complexity.threshold,
        comparison: config.complexity.comparison,
      },
    };
  });
  if (result.status === "measured") setMeasured(scopeName, "complex_functions", result.value);
  else setFailure(scopeName, "complex_functions");
}

function collectRustCoverage(tempRoot, cargoVersion, llvmCovVersion, rustVersion, useNamedToolchain) {
  const scopeName = "rust-core";
  const packageRoot = join(REPO_ROOT, "src-tauri");
  const coveragePath = join(tempRoot, "rust-core-coverage.json");
  const isolatedTarget = join(tempRoot, "cargo-target-rust-core");
  mkdirSync(isolatedTarget, { recursive: true });
  const env = {
    ...process.env,
    CARGO_TARGET_DIR: isolatedTarget,
    CARGO_BUILD_JOBS: "2",
    LLVM_PROFILE_FILE: join(tempRoot, "rust-core-%p-%m.profraw"),
    TMPDIR: tempRoot,
  };
  delete env.CARGO_ENCODED_RUSTFLAGS;
  const result = recordCollector("coverage-rust-core", `${rustVersion}; ${cargoVersion}; ${llvmCovVersion}`, () => {
    const toolchainArgs = useNamedToolchain ? ["+1.93.1"] : [];
    command(
      "cargo",
      [
        ...toolchainArgs,
        "llvm-cov",
        "-p",
        "sagascript-core",
        "--no-default-features",
        "--lib",
        "--tests",
        "--json",
        "--output-path",
        coveragePath,
      ],
      { cwd: packageRoot, env },
    );
    const raw = JSON.parse(readFileSync(coveragePath, "utf8"));
    const inventory = [
      ...gitTracked("src-tauri/crates/sagascript-core/src/", [".rs"]),
      ...gitTracked("src-tauri/crates/sagascript-core/tests/", [".rs"]),
    ].sort();
    const profileRef = evidenceRef("profile-rust-core-no-default-inline");
    const parsed = parseExportedCoverage(raw, {
      repoRoot: REPO_ROOT,
      inventoryPaths: inventory,
      sourceRoots: ["src-tauri/crates/sagascript-core/src/", "src-tauri/crates/sagascript-core/tests/"],
      excludedPaths: ["src-tauri/crates/sagascript-core/src/generated/BuildInfo.rs"],
      includesInlineTests: true,
    });
    if (parsed.included_paths.length > 1000 || parsed.not_emitted_paths.length > 1000) {
      throw new Error("coverage path inventory exceeds the contract reference limit");
    }
    const inventoryEvidence = addSourceInventoryEvidence("rust-core-no-default", inventory);
    const includedRefs = parsed.included_paths.map((path) => refForSource(path, 1, "coverage"));
    const excludedRefs = parsed.not_emitted_paths.map((path) => refForSource(path, 1, "coverage-excluded"));
    const profilePath = "evidence/profile-rust-core-no-default-inline.json";
    addEvidenceFile(
      profilePath,
      {
        profile: "sagascript-core no-default-features; --lib --tests; inline tests included",
        tool: { rustc: rustVersion, cargo_llvm_cov: llvmCovVersion },
        inventory_ref: inventoryEvidence.ref,
        measure: parsed.measure,
        covered: parsed.covered,
        eligible: parsed.eligible,
        emitted_source_files: parsed.emitted_source_files,
        included_paths: parsed.included_paths,
        not_emitted_paths: parsed.not_emitted_paths,
        excluded_report_paths: parsed.excluded_report_paths,
      },
      profileRef,
    );
    return {
      payload: parsed,
      included_refs: includedRefs,
      excluded_refs: excludedRefs,
      profile_ref: profileRef,
      tool: { name: "cargo-llvm-cov", version: llvmCovVersion },
      command: `cargo ${useNamedToolchain ? "+1.93.1 " : ""}llvm-cov -p sagascript-core --no-default-features --lib --tests --json --output-path <task-temporary-report>`,
      scope_policy: {
        ...config.coverage.rust,
        excluded_paths: ["src-tauri/crates/sagascript-core/src/generated/BuildInfo.rs"],
        inventory_construction: "tracked paths under registered roots; exported-only coverage",
      },
    };
  });
  if (result.status === "measured") setMeasured(scopeName, "coverage", result.value);
  else setFailure(scopeName, "coverage");
}

export function collectRustCliCoverage(tempRoot, cargoVersion, llvmCovVersion, rustVersion, useNamedToolchain, runCommand = command) {
  const scopeName = "rust-cli";
  const packageRoot = join(REPO_ROOT, "src-tauri");
  const coveragePath = join(tempRoot, "rust-cli-coverage.json");
  const isolatedTarget = join(tempRoot, "cargo-target-rust-cli");
  mkdirSync(isolatedTarget, { recursive: true });
  const env = {
    ...process.env,
    CARGO_TARGET_DIR: isolatedTarget,
    CARGO_BUILD_JOBS: "2",
    LLVM_PROFILE_FILE: join(tempRoot, "rust-cli-%p-%m.profraw"),
    TMPDIR: tempRoot,
  };
  env.CARGO_ENCODED_RUSTFLAGS = "";
  const result = recordCollector("coverage-rust-cli", `${rustVersion}; ${cargoVersion}; ${llvmCovVersion}`, () => {
    const toolchainArgs = useNamedToolchain ? ["+1.93.1"] : [];
    runCommand(
      "cargo",
      [...toolchainArgs, "llvm-cov", "-p", "sagascript-cli", "--no-default-features", "--tests", "--json", "--output-path", coveragePath],
      { cwd: packageRoot, env },
    );
    const raw = JSON.parse(readFileSync(coveragePath, "utf8"));
    const inventory = [
      ...gitTracked("src-tauri/crates/sagascript-cli/src/", [".rs"]),
      ...gitTracked("src-tauri/crates/sagascript-cli/tests/", [".rs"]),
    ].sort();
    const profileRef = evidenceRef("profile-rust-cli-no-default-inline");
    const parsed = parseExportedCoverage(raw, {
      repoRoot: REPO_ROOT,
      inventoryPaths: inventory,
      sourceRoots: ["src-tauri/crates/sagascript-cli/src/", "src-tauri/crates/sagascript-cli/tests/"],
      includesInlineTests: true,
    });
    if (parsed.included_paths.length > 1000 || parsed.not_emitted_paths.length > 1000) {
      throw new Error("coverage path inventory exceeds the contract reference limit");
    }
    const inventoryEvidence = addSourceInventoryEvidence("rust-cli-no-default", inventory);
    const includedRefs = parsed.included_paths.map((path) => refForSource(path, 1, "coverage"));
    const excludedRefs = parsed.not_emitted_paths.map((path) => refForSource(path, 1, "coverage-excluded"));
    const profilePath = "evidence/profile-rust-cli-no-default-inline.json";
    addEvidenceFile(
      profilePath,
      {
        profile: "sagascript-cli no-default-features; --tests; inline tests included",
        tool: { rustc: rustVersion, cargo_llvm_cov: llvmCovVersion },
        inventory_ref: inventoryEvidence.ref,
        measure: parsed.measure,
        covered: parsed.covered,
        eligible: parsed.eligible,
        emitted_source_files: parsed.emitted_source_files,
        included_paths: parsed.included_paths,
        not_emitted_paths: parsed.not_emitted_paths,
        excluded_report_paths: parsed.excluded_report_paths,
      },
      profileRef,
    );
    return {
      payload: parsed,
      included_refs: includedRefs,
      excluded_refs: excludedRefs,
      profile_ref: profileRef,
      tool: { name: "cargo-llvm-cov", version: llvmCovVersion },
      command: `cargo ${useNamedToolchain ? "+1.93.1 " : ""}llvm-cov -p sagascript-cli --no-default-features --tests --json --output-path <task-temporary-report>`,
      scope_policy: {
        ...config.coverage.rust_cli,
        inventory_construction: "tracked paths under registered roots; exported-only coverage",
      },
    };
  });
  if (result.status === "measured") setMeasured(scopeName, "coverage", result.value);
  else setFailure(scopeName, "coverage");
  return result;
}

export function swiftCommandEnvironment(tempRoot, swiftDeveloperDir = process.env.SAGASCRIPT_CODE_HEALTH_SWIFT_DEVELOPER_DIR) {
  const env = {
    TMPDIR: tempRoot,
    CLANG_MODULE_CACHE_PATH: join(tempRoot, "clang-module-cache"),
    SWIFT_MODULECACHE_PATH: join(tempRoot, "swift-module-cache"),
  };
  if (typeof swiftDeveloperDir === "string" && swiftDeveloperDir.length > 0) env.DEVELOPER_DIR = swiftDeveloperDir;
  return env;
}

export function runSwiftCoverageSteps({ scratchPath, tempRoot, runCommand, swiftDeveloperDir } = {}) {
  if (typeof scratchPath !== "string" || typeof tempRoot !== "string" || typeof runCommand !== "function") {
    throw new TypeError("Swift coverage command input is malformed");
  }
  const cachePath = join(tempRoot, "swiftpm-cache");
  const configPath = join(tempRoot, "swiftpm-config");
  const securityPath = join(tempRoot, "swiftpm-security");
  mkdirSync(cachePath, { recursive: true });
  mkdirSync(configPath, { recursive: true });
  mkdirSync(securityPath, { recursive: true });
  const sharedArgs = [
    "--cache-path",
    cachePath,
    "--config-path",
    configPath,
    "--security-path",
    securityPath,
    "--scratch-path",
    scratchPath,
  ];
  const options = { env: swiftCommandEnvironment(tempRoot, swiftDeveloperDir) };
  runCommand(["test", "--enable-code-coverage", "--jobs", "2", ...sharedArgs], options);
  const output = runCommand(["test", "--show-codecov-path", ...sharedArgs], options);
  const codecovPath = output.trim().split(/\r?\n/).at(-1);
  if (!codecovPath || !resolve(codecovPath).startsWith(resolve(scratchPath) + sep)) {
    throw new Error("Swift reported a coverage path outside task-local scratch space");
  }
  return codecovPath;
}

function isWithinDirectory(root, path) {
  const childPath = relative(root, path);
  return childPath !== "" && childPath !== ".." && !childPath.startsWith(`..${sep}`) && !isAbsolute(childPath);
}

export function filterSwiftCoverageReport(report, { packageRoot, sourcePackageRoot } = {}) {
  if (!report || !Array.isArray(report.data) || typeof packageRoot !== "string" || typeof sourcePackageRoot !== "string") {
    throw new TypeError("Swift coverage report paths are malformed");
  }
  const resolvedPackageRoot = resolve(packageRoot);
  const resolvedSourcePackageRoot = resolve(sourcePackageRoot);
  const sourceRoot = resolve(resolvedPackageRoot, "Sources/EngineHostCore");
  const excludedPaths = [];
  const data = report.data.map((datum) => {
    if (!datum || !Array.isArray(datum.files)) throw new TypeError("Swift coverage report file list is malformed");
    const files = [];
    for (const file of datum.files) {
      if (!file || typeof file.filename !== "string" || !file.summary?.lines) {
        throw new TypeError("Swift coverage report contains a malformed file record");
      }
      const exportedPath = isAbsolute(file.filename) ? resolve(file.filename) : resolve(resolvedPackageRoot, file.filename);
      if (!isWithinDirectory(resolvedPackageRoot, exportedPath)) {
        excludedPaths.push({ path: null, reason: "outside-temporary-package" });
        continue;
      }
      const packageRelativePath = relative(resolvedPackageRoot, exportedPath).split(sep).join("/");
      if (!isWithinDirectory(sourceRoot, exportedPath)) {
        excludedPaths.push({ path: packageRelativePath, reason: "outside-source-root" });
        continue;
      }
      if (packageRelativePath === "Sources/EngineHostCore/BuildInfo.swift") {
        excludedPaths.push({ path: packageRelativePath, reason: "generated-build-info" });
        continue;
      }
      files.push({ ...file, filename: resolve(resolvedSourcePackageRoot, packageRelativePath) });
    }
    return { ...datum, files };
  });
  return { report: { ...report, data }, excludedPaths };
}

export function prepareSwiftCoverageInputs({ sourcePackageRoot, packageRoot, tempRoot, sharedFixtureRoot } = {}) {
  if ([sourcePackageRoot, packageRoot, tempRoot, sharedFixtureRoot].some((value) => typeof value !== "string" || value.length === 0)) {
    throw new TypeError("Swift coverage source input is malformed");
  }
  cpSync(sourcePackageRoot, packageRoot, {
    recursive: true,
    filter: (path) => !path.split(sep).some((part) => [".build", "recordings", "transcripts"].includes(part)),
  });
  // The tests read the shared vectors (context biasing, golden protocol transcripts) from the
  // package's sibling directory, as in the repository.
  const fixtureDestination = join(tempRoot, "test-vectors");
  cpSync(sharedFixtureRoot, fixtureDestination, { recursive: true });
  return fixtureDestination;
}

export function collectSwiftCoverage(tempRoot) {
  const sourcePackageRoot = join(REPO_ROOT, "src-tauri/engine-host/coreml");
  const packageRoot = join(tempRoot, "swift-package");
  const scratchPath = join(tempRoot, "swift-scratch");
  const swiftDeveloperDir = process.env.SAGASCRIPT_CODE_HEALTH_SWIFT_DEVELOPER_DIR;
  const result = recordCollector("coverage-swift-coreml", "runner-provided", () => {
    const versionOutput = toolVersion("swift", ["--version"], { env: swiftCommandEnvironment(tempRoot, swiftDeveloperDir) });
    const swiftVersion = /Apple Swift version\s+([0-9.]+)/.exec(versionOutput)?.[1];
    if (!swiftVersion) throw new Error("could not parse the active Swift compiler version");
    prepareSwiftCoverageInputs({
      sourcePackageRoot,
      packageRoot,
      tempRoot,
      sharedFixtureRoot: join(REPO_ROOT, "src-tauri/engine-host/test-vectors"),
    });
    const versionText = JSON.parse(readFileSync(join(REPO_ROOT, "src-tauri/tauri.conf.json"), "utf8")).version;
    const buildInfo = [
      "// Generated only in the task-temporary source copy.",
      "import Foundation",
      "public enum BuildInfo {",
      `    public static let version = ${JSON.stringify(versionText)}`,
      `    public static let gitSHA = ${JSON.stringify(git(["rev-parse", "HEAD"]).trim())}`,
      "    public static let dirty = false",
      "}",
      "",
    ].join("\n");
    writeFileSync(join(packageRoot, "Sources/EngineHostCore/BuildInfo.swift"), buildInfo);
    const codecovPath = runSwiftCoverageSteps({
      scratchPath,
      tempRoot,
      swiftDeveloperDir,
      runCommand: (args, options) => command("swift", args, { cwd: packageRoot, ...options }),
    });
    const raw = JSON.parse(readFileSync(codecovPath, "utf8"));
    const filtered = filterSwiftCoverageReport(raw, { packageRoot, sourcePackageRoot });
    const inventory = gitTracked("src-tauri/engine-host/coreml/Sources/EngineHostCore/", [".swift"]).filter(
      (path) => basename(path) !== "BuildInfo.swift",
    );
    const profileRef = evidenceRef("profile-swift-coreml-source-only");
    const parsed = parseExportedCoverage(filtered.report, {
      repoRoot: REPO_ROOT,
      inventoryPaths: inventory,
      sourceRoots: ["src-tauri/engine-host/coreml/Sources/EngineHostCore/"],
      excludedPaths: ["src-tauri/engine-host/coreml/Sources/EngineHostCore/BuildInfo.swift"],
    });
    parsed.excluded_report_paths.push(...filtered.excludedPaths);
    const inventoryEvidence = addSourceInventoryEvidence("swift-coreml-source-only", inventory);
    const includedRefs = parsed.included_paths.map((path) => refForSource(path, 1, "coverage"));
    const excludedRefs = parsed.not_emitted_paths.map((path) => refForSource(path, 1, "coverage-excluded"));
    addEvidenceFile(
      "evidence/profile-swift-coreml-source-only.json",
      {
        profile: "Swift Core ML host; source-only; generated BuildInfo and test bundle excluded",
        tool: { swift: swiftVersion },
        inventory_ref: inventoryEvidence.ref,
        measure: parsed.measure,
        covered: parsed.covered,
        eligible: parsed.eligible,
        emitted_source_files: parsed.emitted_source_files,
        included_paths: parsed.included_paths,
        not_emitted_paths: parsed.not_emitted_paths,
        excluded_report_paths: parsed.excluded_report_paths,
      },
      profileRef,
    );
    return {
      payload: parsed,
      included_refs: includedRefs,
      excluded_refs: excludedRefs,
      profile_ref: profileRef,
      tool: { name: "swift", version: swiftVersion },
      command:
        "swift test --enable-code-coverage --jobs 2 --scratch-path <task-temporary-directory>; swift test --show-codecov-path --scratch-path <task-temporary-directory>",
      scope_policy: {
        ...config.coverage.swift,
        shared_test_fixture: "src-tauri/engine-host/test-vectors/",
        inventory_construction: "tracked Swift sources under the registered source root, excluding configured generated files",
      },
    };
  });
  if (result.status === "measured") setMeasured("swift-coreml", "coverage", result.value);
  else setFailure("swift-coreml", "coverage");
  return result;
}

function collectKnip(tempRoot, knipPath) {
  const versionResult = recordCollector("unused-candidates", config.tools.knip, () => {
    const version = toolVersion(knipPath, ["--version"]);
    installPinnedToolVersion(version, config.tools.knip, "knip");
    const output = command(knipPath, KNIP_ARGS, {
      env: { ...process.env, NO_COLOR: "1" },
    });
    return { report: JSON.parse(output), version: config.tools.knip };
  });
  if (versionResult.status !== "measured") {
    setFailure("typescript", "unused_candidates");
    setFailure("svelte", "unused_candidates");
    return;
  }
  for (const language of ["typescript", "svelte"]) {
    const scopeName = language;
    const inventory = gitTracked("src/", language === "svelte" ? [".svelte"] : [".ts", ".tsx"]);
    const parsed = recordCollector(`unused-candidates-${scopeName}`, `knip ${config.tools.knip}`, () => {
      const candidates = parseKnipCandidates(versionResult.value.report, { repoRoot: REPO_ROOT, language });
      const scopedCandidates = candidates.filter((candidate) => inventory.includes(candidate.path));
      const candidatesPath = `evidence/knip-candidates-${scopeName}.json`;
      const candidateRef = evidenceRef(`knip-candidates-${scopeName}`);
      addEvidenceFile(
        candidatesPath,
        {
          tool: { name: "knip", version: versionResult.value.version },
          language,
          graph_status: "unqualified",
          candidates: scopedCandidates,
          note: "Every candidate is uncertain until owner validation; this evidence grants no deletion authority.",
        },
        candidateRef,
      );
      const inventoryEvidence = addSourceInventoryEvidence(`knip-${scopeName}`, inventory);
      return {
        payload: {
          graph_status: "unqualified",
          candidate_count: scopedCandidates.length,
          validated_count: 0,
          false_positive_count: 0,
          uncertain_count: scopedCandidates.length,
          owner_validation_refs: [],
          graph_qualification_ref: null,
        },
        included_refs: [candidateRef],
        excluded_refs: [],
        tool: { name: "knip", version: versionResult.value.version },
        command: "knip --reporter json --no-progress --no-config-hints --no-exit-code",
        scope_policy: {
          candidate_paths: config.unused_candidates.candidate_paths[language],
          graph_status: config.unused_candidates.graph_status,
          inventory_construction: "tracked source files filtered by registered language paths",
        },
      };
    });
    if (parsed.status === "measured") setMeasured(scopeName, "unused_candidates", parsed.value);
    else setFailure(scopeName, "unused_candidates");
  }
}

const CI_METADATA_BUDGET_MS = 30_000;

export function createMetadataTransport(transport, { budgetMs = CI_METADATA_BUDGET_MS, now = () => performance.now() } = {}) {
  if (typeof transport !== "function" || typeof now !== "function" || !Number.isFinite(budgetMs) || budgetMs <= 0) {
    throw new TypeError("CI metadata transport configuration is malformed");
  }
  const deadline = now() + budgetMs;
  const remainingMs = () => {
    const remaining = deadline - now();
    if (remaining <= 0) throw new Error("GitHub Actions metadata phase exceeded its 30-second budget");
    return remaining;
  };
  const request = (url) => transport(url, remainingMs());
  request.remainingMs = remainingMs;
  return request;
}

export function restJson(url, timeoutMs = CI_METADATA_BUDGET_MS, spawn = spawnSync) {
  const token = process.env.GH_TOKEN ?? process.env.GITHUB_TOKEN;
  if (!token) throw new Error("CI artifact collection requires the scoped GH_TOKEN environment value");
  if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) throw new Error("GitHub Actions metadata phase exceeded its 30-second budget");
  const curlConfig = [
    `url = "${url}"`,
    'header = "Accept: application/vnd.github+json"',
    'header = "X-GitHub-Api-Version: 2022-11-28"',
    `header = "Authorization: Bearer ${token}"`,
    "",
  ].join("\n");
  const response = spawn(
    "curl",
    ["--config", "-", "--silent", "--show-error", "--max-time", String(timeoutMs / 1000), "--write-out", "\n__HTTP_STATUS__%{http_code}"],
    { input: curlConfig, encoding: "utf8", maxBuffer: 8 * 1024 * 1024, windowsHide: true },
  );
  if (response.error || response.status !== 0) throw new Error("GitHub Actions API request failed");
  const httpResult = /\n__HTTP_STATUS__(\d{3})\s*$/.exec(response.stdout);
  if (!httpResult) throw new Error("GitHub Actions API response status is missing");
  const httpStatus = Number(httpResult[1]);
  const responseBody = response.stdout.slice(0, httpResult.index);
  if (httpStatus === 404) {
    const error = new Error("GitHub Actions API returned HTTP 404");
    error.status = 404;
    throw error;
  }
  if (httpStatus < 200 || httpStatus >= 300) throw new Error(`GitHub Actions API returned HTTP ${httpStatus}`);
  let value;
  try {
    value = JSON.parse(responseBody);
  } catch {
    throw new Error("GitHub Actions API returned invalid JSON");
  }
  return value;
}

const MAX_CI_RESPONSE_BYTES = 8 * 1024 * 1024;
const MAX_CI_REQUESTS = 8;

function assertActionsApiTarget(rawUrl) {
  let url;
  try {
    url = new URL(rawUrl);
  } catch {
    throw new Error("GitHub Actions API target is malformed");
  }
  const repoPrefix = `/repos/${config.repository.owner}/${config.repository.name}/actions/`;
  const workflowRunsPath = url.pathname === `${repoPrefix}workflows/ci.yml/runs`;
  const attemptIdentityPath = new RegExp(`^${repoPrefix}runs/[1-9]\\d*/attempts/1$`).test(url.pathname);
  const attemptJobsPath = new RegExp(`^${repoPrefix}runs/[1-9]\\d*/attempts/1/jobs$`).test(url.pathname);
  const uniqueQueryKeys = [...url.searchParams.keys()].every((key, index, keys) => keys.indexOf(key) === index);
  const validPageParameters =
    uniqueQueryKeys && url.searchParams.get("per_page") === "100" && /^[1-9]\d*$/.test(url.searchParams.get("page") ?? "");
  const paginationQuery = validPageParameters && [...url.searchParams.keys()].every((key) => ["per_page", "page"].includes(key));
  const validQuery = workflowRunsPath
    ? validPageParameters &&
      url.searchParams.get("branch") === "main" &&
      url.searchParams.get("event") === "push" &&
      /^\d{4}-\d{2}-\d{2}\.\.\d{4}-\d{2}-\d{2}$/.test(url.searchParams.get("created") ?? "") &&
      [...url.searchParams.keys()].every((key) => ["branch", "event", "created", "per_page", "page"].includes(key))
    : attemptJobsPath
      ? paginationQuery
      : attemptIdentityPath && [...url.searchParams.keys()].length === 0;
  const validPath = workflowRunsPath || attemptIdentityPath || attemptJobsPath;
  if (url.origin !== "https://api.github.com" || url.username || url.password || url.hash || !validPath || !validQuery) {
    throw new Error("GitHub Actions API target is outside the fixed read-only endpoint set");
  }
  return url;
}

async function readBoundedResponseBody(response, signal) {
  if (!response.body) return "";
  const reader = response.body.getReader();
  const chunks = [];
  let byteLength = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      byteLength += value.byteLength;
      if (byteLength > MAX_CI_RESPONSE_BYTES) {
        try {
          await reader.cancel();
        } catch {
          throw new Error("GitHub Actions API response cancellation failed");
        }
        throw new Error("GitHub Actions API response exceeds 8 MiB");
      }
      chunks.push(value);
    }
  } catch (error) {
    if (signal.aborted) throw signal.reason instanceof Error ? signal.reason : new Error("GitHub Actions API request cancelled");
    if (error?.message === "GitHub Actions API response exceeds 8 MiB") throw error;
    throw new Error("GitHub Actions API request failed", { cause: error });
  }
  const bytes = new Uint8Array(byteLength);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return new TextDecoder().decode(bytes);
}

async function cancelResponseBody(response) {
  if (!response.body) return;
  try {
    await response.body.cancel();
  } catch {
    throw new Error("GitHub Actions API response cancellation failed");
  }
}

export async function githubActionsJson(rawUrl, _timeoutMs, signal, fetchImpl = globalThis.fetch) {
  const url = assertActionsApiTarget(rawUrl);
  const token = process.env.GH_TOKEN ?? process.env.GITHUB_TOKEN;
  if (!token) throw new Error("CI artifact collection requires the scoped GH_TOKEN environment value");
  if (typeof fetchImpl !== "function") throw new Error("GitHub Actions API fetch is unavailable");
  let response;
  try {
    response = await fetchImpl(url.href, {
      method: "GET",
      headers: {
        Accept: "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        Authorization: `Bearer ${token}`,
      },
      redirect: "error",
      signal,
    });
  } catch (error) {
    if (signal.aborted) throw signal.reason instanceof Error ? signal.reason : new Error("GitHub Actions API request cancelled");
    if (error?.message === "GitHub Actions API target is outside the fixed read-only endpoint set") throw error;
    throw new Error("GitHub Actions API request failed", { cause: error });
  }
  if (response.status < 200 || response.status >= 300) {
    await cancelResponseBody(response);
    const error = new Error(`GitHub Actions API returned HTTP ${response.status}`);
    error.status = response.status;
    throw error;
  }
  const responseBody = await readBoundedResponseBody(response, signal);
  try {
    return JSON.parse(responseBody);
  } catch {
    throw new Error("GitHub Actions API returned invalid JSON");
  }
}

export function createAsyncMetadataTransport(
  transport = githubActionsJson,
  { budgetMs = CI_METADATA_BUDGET_MS, now = () => performance.now() } = {},
) {
  if (typeof transport !== "function" || typeof now !== "function" || !Number.isFinite(budgetMs) || budgetMs <= 0) {
    throw new TypeError("CI metadata transport configuration is malformed");
  }
  const deadline = now() + budgetMs;
  const deadlineError = new Error("GitHub Actions metadata phase exceeded its 30-second budget");
  const controller = new AbortController();
  let requestCount = 0;
  const timer = setTimeout(() => controller.abort(deadlineError), Math.ceil(budgetMs));
  const remainingMs = () => {
    if (controller.signal.aborted) throw controller.signal.reason instanceof Error ? controller.signal.reason : deadlineError;
    const remaining = deadline - now();
    if (remaining <= 0) {
      controller.abort(deadlineError);
      throw deadlineError;
    }
    return remaining;
  };
  const request = async (url) => {
    const timeoutMs = remainingMs();
    requestCount += 1;
    try {
      const value = await transport(url, timeoutMs, controller.signal);
      remainingMs();
      return value;
    } catch (error) {
      if (controller.signal.aborted) throw controller.signal.reason instanceof Error ? controller.signal.reason : deadlineError;
      throw error;
    }
  };
  request.remainingMs = remainingMs;
  request.abort = (reason = new Error("GitHub Actions metadata requests cancelled")) => {
    if (!controller.signal.aborted) controller.abort(reason);
  };
  request.close = () => clearTimeout(timer);
  Object.defineProperty(request, "requestCount", { get: () => requestCount });
  return request;
}

function appendPage(all, body, collectionKey, maxItems, expectedTotal) {
  if (!Number.isSafeInteger(body.total_count) || !Array.isArray(body[collectionKey])) {
    throw new Error(`GitHub Actions API ${collectionKey} inventory is malformed`);
  }
  if (expectedTotal === null) expectedTotal = body.total_count;
  if (body.total_count !== expectedTotal) throw new Error("GitHub Actions API total changed during pagination");
  all.push(...body[collectionKey]);
  if (all.length > maxItems || body.total_count > maxItems) throw new Error("GitHub Actions API inventory exceeds the configured limit");
  if (all.length >= expectedTotal) return { expectedTotal, complete: true };
  if (body[collectionKey].length !== 100) throw new Error("GitHub Actions API pagination ended before total_count");
  return { expectedTotal, complete: false };
}

export function paginate(url, collectionKey, maxItems, request = restJson) {
  let page = 1;
  let expectedTotal = null;
  const all = [];
  while (true) {
    const separator = url.includes("?") ? "&" : "?";
    const body = request(`${url}${separator}per_page=100&page=${page}`);
    const result = appendPage(all, body, collectionKey, maxItems, expectedTotal);
    expectedTotal = result.expectedTotal;
    if (result.complete) break;
    page += 1;
  }
  assertCompletePageCount(all.length, expectedTotal, maxItems);
  return all;
}

export async function paginateAsync(url, collectionKey, maxItems, request) {
  let page = 1;
  let expectedTotal = null;
  const all = [];
  while (true) {
    const separator = url.includes("?") ? "&" : "?";
    const body = await request(`${url}${separator}per_page=100&page=${page}`);
    const result = appendPage(all, body, collectionKey, maxItems, expectedTotal);
    expectedTotal = result.expectedTotal;
    if (result.complete) break;
    page += 1;
  }
  assertCompletePageCount(all.length, expectedTotal, maxItems);
  return all;
}

function ciWindow(observedAt) {
  const endMillis = Date.parse(observedAt);
  return {
    windowStart: new Date(endMillis - config.ci.window_days * 86400000).toISOString().replace(".000Z", "Z"),
    windowEnd: observedAt,
  };
}

export function firstAttemptRunContext(apiRun, request) {
  try {
    const first = request(
      `https://api.github.com/repos/${config.repository.owner}/${config.repository.name}/actions/runs/${apiRun.id}/attempts/1`,
    );
    assertFirstAttemptIdentity(apiRun, first);
    return { status: first.status ?? null, conclusion: first.conclusion ?? null };
  } catch (error) {
    if (error?.status !== 404) throw error;
    // The enumerated result is first-attempt evidence only if no rerun exists.
    return apiRun.run_attempt === 1
      ? { status: apiRun.status ?? null, conclusion: apiRun.conclusion ?? null }
      : { status: null, conclusion: null };
  }
}

function assertFirstAttemptIdentity(apiRun, first) {
  if (
    first.id !== apiRun.id ||
    first.run_attempt !== 1 ||
    first.head_sha !== apiRun.head_sha ||
    first.event !== apiRun.event ||
    first.head_branch !== apiRun.head_branch
  ) {
    throw new Error("GitHub Actions attempt-1 workflow identity does not match its enumerated run");
  }
}

async function firstAttemptRunContextAsync(apiRun, request) {
  try {
    const first = await request(
      `https://api.github.com/repos/${config.repository.owner}/${config.repository.name}/actions/runs/${apiRun.id}/attempts/1`,
    );
    assertFirstAttemptIdentity(apiRun, first);
    return { status: first.status ?? null, conclusion: first.conclusion ?? null };
  } catch (error) {
    if (error?.status !== 404) throw error;
    return apiRun.run_attempt === 1
      ? { status: apiRun.status ?? null, conclusion: apiRun.conclusion ?? null }
      : { status: null, conclusion: null };
  }
}

function safeCiMetadataReason(error) {
  const message = String(error?.message ?? "");
  if (/exceeded its 30-second budget/.test(message)) return "deadline exceeded";
  if (Number.isSafeInteger(error?.status) && error.status >= 400 && error.status <= 599) return `HTTP ${error.status}`;
  const status = /GitHub Actions API returned HTTP (\d{3})/.exec(message);
  if (status) return `HTTP ${status[1]}`;
  if (/attempt-1 workflow identity does not match/.test(message)) return "attempt-1 identity mismatch";
  if (/inventory exceeds/.test(message)) return "inventory exceeds configured limit";
  if (/pagination ended|page count does not match|total changed/.test(message)) return "pagination incomplete or changed";
  if (/malformed|invalid JSON|response status is missing/.test(message)) return "malformed API response";
  if (/response exceeds 8 MiB/.test(message)) return "response exceeds 8 MiB";
  if (/cancelled/.test(message)) return "request cancelled";
  return "request or response validation failed";
}

function ciMetadataError(stage, runId, request, error) {
  const runIdentity = Number.isSafeInteger(runId) && runId > 0 ? ` run_id=${runId}` : "";
  return new Error(
    `GitHub Actions metadata ${stage} failed${runIdentity} request_count=${request.requestCount}: ${safeCiMetadataReason(error)}`,
  );
}

async function mapMetadataWithConcurrency(items, mapper, request, concurrency = MAX_CI_REQUESTS) {
  if (!Number.isSafeInteger(concurrency) || concurrency < 1 || concurrency > MAX_CI_REQUESTS) {
    throw new RangeError("CI metadata request concurrency exceeds the configured limit");
  }
  const results = new Array(items.length);
  let nextIndex = 0;
  let firstError = null;
  const worker = async () => {
    while (!firstError) {
      const index = nextIndex;
      nextIndex += 1;
      if (index >= items.length) return;
      try {
        results[index] = await mapper(items[index], index);
      } catch (error) {
        if (!firstError) {
          firstError = error;
          request.abort(error);
        }
        return;
      }
    }
  };
  const workerCount = Math.min(items.length, concurrency);
  await Promise.all(Array.from({ length: workerCount }, () => worker()));
  if (firstError) throw firstError;
  request.remainingMs();
  return results;
}

export async function collectFirstAttemptMetadata({
  apiRuns,
  request,
  currentWorkflowDigest,
  windowStart,
  windowEnd,
  workflowPath = config.ci.workflow,
  maximumRuns = config.ci.limits.maximum_runs,
  maximumJobsPerRun = config.ci.limits.maximum_jobs_per_run,
  readHistoricalWorkflow,
  concurrency = MAX_CI_REQUESTS,
} = {}) {
  if (!Array.isArray(apiRuns) || apiRuns.length > maximumRuns || typeof readHistoricalWorkflow !== "function") {
    throw new Error("GitHub Actions workflow run inventory is malformed or exceeds the configured limit");
  }
  const workflowBytesBySha = new Map();
  const records = new Array(apiRuns.length);
  const candidates = [];
  const excludedWorkflowRuns = [];
  for (let index = 0; index < apiRuns.length; index += 1) {
    const apiRun = apiRuns[index];
    if (
      !Number.isSafeInteger(apiRun.id) ||
      !Number.isSafeInteger(apiRun.run_attempt) ||
      !/^[a-f0-9]{40}$/.test(apiRun.head_sha) ||
      typeof apiRun.created_at !== "string" ||
      !Number.isFinite(Date.parse(apiRun.created_at))
    ) {
      throw new Error("GitHub Actions workflow run inventory contains a malformed identity or timestamp");
    }
    const sha = apiRun.head_sha;
    const createdAt = Date.parse(apiRun.created_at);
    if (
      apiRun.event !== "push" ||
      apiRun.head_branch !== "main" ||
      createdAt < Date.parse(windowStart) ||
      createdAt >= Date.parse(windowEnd)
    ) {
      records[index] = {
        outsideCohort: {
          id: apiRun.id,
          head_sha: sha,
          run_attempt: apiRun.run_attempt,
          event: apiRun.event,
          head_branch: apiRun.head_branch,
          created_at: apiRun.created_at,
        },
        inventory: {
          id: apiRun.id,
          head_sha: sha,
          event: apiRun.event,
          head_branch: apiRun.head_branch,
          created_at: apiRun.created_at,
          status: apiRun.status ?? null,
          conclusion: apiRun.conclusion ?? null,
          attempt: 1,
          latest_attempt: apiRun.run_attempt,
          latest_status: apiRun.status ?? null,
          latest_conclusion: apiRun.conclusion ?? null,
          excluded_reason: "outside-declared-cohort",
        },
      };
      continue;
    }
    let historicalWorkflow = workflowBytesBySha.get(sha);
    if (!historicalWorkflow) {
      let bytes;
      try {
        bytes = await readHistoricalWorkflow(sha, request.remainingMs());
      } catch (error) {
        throw ciMetadataError("historical workflow lookup", apiRun.id, request, error);
      }
      historicalWorkflow = Buffer.isBuffer(bytes) ? bytes : Buffer.from(bytes);
      workflowBytesBySha.set(sha, historicalWorkflow);
    }
    const workflowClassification = classifyCiWorkflowConfiguration({
      runId: apiRun.id,
      commit: sha,
      historicalWorkflow,
      expectedDigest: currentWorkflowDigest,
    });
    if (!workflowClassification.included) {
      excludedWorkflowRuns.push(workflowClassification.excluded);
      records[index] = {
        inventory: {
          id: apiRun.id,
          status: apiRun.status ?? null,
          conclusion: apiRun.conclusion ?? null,
          attempt: 1,
          latest_attempt: apiRun.run_attempt,
          latest_status: apiRun.status ?? null,
          latest_conclusion: apiRun.conclusion ?? null,
          head_sha: sha,
          event: apiRun.event,
          head_branch: apiRun.head_branch,
          created_at: apiRun.created_at,
          workflow_config_digest: workflowClassification.excluded.workflow_config_digest,
          excluded_reason: workflowClassification.excluded.reason,
        },
      };
      continue;
    }
    candidates.push({ index, apiRun, workflowDigest: workflowClassification.digest });
  }

  const fetched = await mapMetadataWithConcurrency(
    candidates,
    async ({ apiRun, workflowDigest }) => {
      let firstAttempt;
      try {
        firstAttempt = await firstAttemptRunContextAsync(apiRun, request);
      } catch (error) {
        throw ciMetadataError("attempt-1 identity", apiRun.id, request, error);
      }
      let attempt1Jobs = [];
      try {
        attempt1Jobs = await paginateAsync(
          `https://api.github.com/repos/${config.repository.owner}/${config.repository.name}/actions/runs/${apiRun.id}/attempts/1/jobs`,
          "jobs",
          maximumJobsPerRun,
          request,
        );
      } catch (error) {
        if (error?.status !== 404) throw ciMetadataError("attempt-1 jobs", apiRun.id, request, error);
      }
      return { firstAttempt, attempt1Jobs, workflowDigest };
    },
    request,
    concurrency,
  );

  for (let candidateIndex = 0; candidateIndex < candidates.length; candidateIndex += 1) {
    const { index, apiRun, workflowDigest } = candidates[candidateIndex];
    const { firstAttempt, attempt1Jobs } = fetched[candidateIndex];
    const runRef = `ref:ci-run-${apiRun.id}-attempt-1`;
    records[index] = {
      normalized: {
        id: apiRun.id,
        head_sha: apiRun.head_sha,
        run_attempt: apiRun.run_attempt,
        event: apiRun.event,
        head_branch: apiRun.head_branch,
        status: firstAttempt.status,
        conclusion: firstAttempt.conclusion,
        latest_status: apiRun.status ?? null,
        latest_conclusion: apiRun.conclusion ?? null,
        created_at: apiRun.created_at,
        workflow_path: workflowPath,
        workflow_config_digest: workflowDigest,
        attempt1_jobs: attempt1Jobs.map((job) => ({
          id: job.id,
          name: job.name,
          status: job.status,
          conclusion: job.conclusion,
          started_at: job.started_at,
          completed_at: job.completed_at,
          steps: job.steps,
        })),
      },
      runEvidence: [runRef, { kind: "github-run", run_id: apiRun.id, attempt: 1 }],
      inventory: {
        id: apiRun.id,
        status: firstAttempt.status,
        conclusion: firstAttempt.conclusion,
        attempt: 1,
        latest_attempt: apiRun.run_attempt,
        latest_status: apiRun.status ?? null,
        latest_conclusion: apiRun.conclusion ?? null,
        head_sha: apiRun.head_sha,
        event: apiRun.event,
        head_branch: apiRun.head_branch,
        created_at: apiRun.created_at,
        workflow_config_digest: workflowDigest,
      },
    };
  }

  return {
    normalizedInputs: records.flatMap((record) =>
      record?.normalized || record?.outsideCohort ? [record.normalized ?? record.outsideCohort] : [],
    ),
    runInventoryRows: records.map((record) => record?.inventory).filter(Boolean),
    runEvidence: Object.fromEntries(records.flatMap((record) => (record?.runEvidence ? [record.runEvidence] : []))),
    excludedWorkflowRuns,
  };
}

async function collectCi(observedAt) {
  const scopeName = "ci-release";
  const metadataStarted = performance.now();
  const latestWorkflow = readFileSync(join(REPO_ROOT, config.ci.workflow));
  const currentWorkflowDigest = sha256(latestWorkflow);
  const expectedJobIds = config.ci.expected_job_ids;
  const request = createAsyncMetadataTransport();
  let result;
  try {
    result = await recordCollector("ci-first-attempt", "GitHub Actions REST API 2022-11-28", async () => {
      const actualJobIds = parseWorkflowJobIds(latestWorkflow.toString("utf8"));
      if (canonical(actualJobIds) !== canonical(expectedJobIds)) {
        throw new Error("CI workflow job inventory differs from the pinned cohort registry");
      }
      const { windowStart, windowEnd } = ciWindow(observedAt);
      const dateFilter = `${windowStart.slice(0, 10)}..${windowEnd.slice(0, 10)}`;
      const runsUrl = `https://api.github.com/repos/${config.repository.owner}/${config.repository.name}/actions/workflows/ci.yml/runs?branch=main&event=push&created=${encodeURIComponent(dateFilter)}`;
      let apiRuns;
      try {
        apiRuns = await paginateAsync(runsUrl, "workflow_runs", config.ci.limits.maximum_runs, request);
      } catch (error) {
        throw ciMetadataError("run inventory", null, request, error);
      }
      const metadata = await collectFirstAttemptMetadata({
        apiRuns,
        request,
        expectedJobIds,
        currentWorkflowDigest,
        windowStart,
        windowEnd,
        workflowPath: config.ci.workflow,
        maximumRuns: config.ci.limits.maximum_runs,
        maximumJobsPerRun: config.ci.limits.maximum_jobs_per_run,
        readHistoricalWorkflow: (sha, timeout) => command("git", ["show", `${sha}:${config.ci.workflow}`], { timeout }),
      });
      const cohort = normalizeCiCohort({
        runs: metadata.normalizedInputs,
        expectedJobIds,
        windowStart,
        windowEnd,
        workflowConfigDigest: currentWorkflowDigest,
        workflowPath: config.ci.workflow,
        repoRoot: REPO_ROOT,
        preExcludedRuns: metadata.excludedWorkflowRuns,
      });
      const payload = buildCiFirstAttemptPayload({
        normalizedRuns: cohort.runs,
        windowStart,
        windowEnd,
        workflowConfigDigest: currentWorkflowDigest,
        expectedJobIds,
        runInventoryRef: evidenceRef("ci-main-push-28-day-runs"),
      });
      const runInventoryPath = "evidence/ci-main-push-28-day-runs.json";
      addEvidenceFile(
        runInventoryPath,
        {
          source: "GitHub Actions REST API",
          workflow_path: config.ci.workflow,
          workflow_config_digest: currentWorkflowDigest,
          filter: { branch: "main", event: "push", window_start: windowStart, window_end: windowEnd },
          scope_version: "main-push-current-config-ci-v2",
          denominator_policy: "current-configuration included runs only; no current-configuration runs is not-collected",
          api_total_count: apiRuns.length,
          workflow_runs: metadata.runInventoryRows,
          included_run_ids: cohort.runs.map((run) => Number(run.run_ref.match(/ci-run-(\d+)-attempt-1/)[1])).sort((a, b) => a - b),
          excluded_runs: cohort.excluded_runs,
        },
        payload.run_inventory_ref,
      );
      Object.assign(evidenceRefs, metadata.runEvidence);
      const workflowRef = "ref:workflow-ci-main-push";
      const workflowPath = "evidence/ci-workflow.json";
      addEvidenceFile(workflowPath, {
        path: config.ci.workflow,
        digest: { algorithm: "sha256", value: currentWorkflowDigest },
        expected_job_ids: expectedJobIds,
      });
      for (const jobId of expectedJobIds) {
        evidenceRefs[`ref:job-ci-${jobId}`] = { kind: "artifact-file", path: "evidence/ci-job-inventory.json" };
      }
      addEvidenceFile("evidence/ci-job-inventory.json", { job_ids: expectedJobIds });
      const runRef = `ref:github-run-${process.env.GITHUB_RUN_ID}-attempt-${process.env.GITHUB_RUN_ATTEMPT ?? "1"}`;
      evidenceRefs[runRef] = {
        kind: "github-run",
        run_id: Number(process.env.GITHUB_RUN_ID),
        attempt: Number(process.env.GITHUB_RUN_ATTEMPT ?? 1),
      };
      const timingRows = cohort.timing_runs.map((run) => ({
        databaseId: run.databaseId,
        headSha: run.headSha,
        workflowName: run.workflowName,
        event: run.event,
        attempt: run.attempt,
        status: run.status,
        conclusion: run.conclusion,
        createdAt: run.createdAt,
        jobs: run.jobs.map((job) => ({
          databaseId: job.databaseId,
          name: job.name,
          status: job.status,
          conclusion: job.conclusion,
          startedAt: job.startedAt,
          completedAt: job.completedAt,
          steps: job.steps,
        })),
      }));
      const timingRunSummaries = timingRows.map((run) => summarizeRun(run));
      const timingCohorts = timingRows.length
        ? summarizeCohorts(timingRows)
        : { cohorts: [], note: "No CI runs fell in the closed cohort window." };
      addEvidenceFile("evidence/ci-attempt1-timings.json", {
        source: "scripts/ci-run-timings.mjs and scripts/ci-cohort-timings.mjs",
        attempt_policy: "attempt 1 only",
        metadata_elapsed_seconds: Number(((performance.now() - metadataStarted) / 1000).toFixed(3)),
        metadata_budget_seconds: CI_METADATA_BUDGET_MS / 1000,
        metadata_over_budget: performance.now() - metadataStarted > CI_METADATA_BUDGET_MS,
        per_run: timingRunSummaries,
        cohorts: timingCohorts,
      });
      const unavailableReason = ciCohortUnavailableReason(cohort);
      const cohortRunIds = new Set(cohort.runs.map((run) => Number(run.run_ref.match(/ci-run-(\d+)-attempt-1/)?.[1])));
      const ciWallTime = measurePrCiWallTime(
        apiRuns
          .filter((run) => cohortRunIds.has(run.id) && run.run_attempt === 1)
          .map((run) => ({
            createdAt: run.created_at,
            updatedAt: run.updated_at,
            status: run.status,
            conclusion: run.conclusion,
          })),
      );
      if (ciWallTime.status === "measured") {
        measurementsByScope[scopeName].ci_wall_time_p50 = {
          status: "measured",
          payload: {
            value: ciWallTime.p50_minutes,
            details: {
              p90_minutes: ciWallTime.p90_minutes,
              min_minutes: ciWallTime.min_minutes,
              max_minutes: ciWallTime.max_minutes,
              sample_size: ciWallTime.sample_size,
              excluded_reruns: ciWallTime.excluded_reruns,
            },
          },
          included_refs: [payload.run_inventory_ref],
          excluded_refs: [],
          tool: CI_API_TOOL,
          command: "node scripts/code-health-sagascript-metrics.mjs#measurePrCiWallTime",
          scope_policy: {
            workflow: config.ci.workflow,
            branch: config.ci.branch,
            event: config.ci.event,
            window_days: config.ci.window_days,
            attempt_policy: "attempt-1-successful-cohort",
          },
        };
      }
      if (unavailableReason) return { unavailable: true, reason: unavailableReason, incomplete_runs: cohort.incomplete_runs };
      void workflowRef;
      return {
        payload,
        included_refs: [payload.run_inventory_ref],
        excluded_refs: [],
        tool: CI_API_TOOL,
        command: "GET /repos/{owner}/{repo}/actions/workflows/ci.yml/runs and attempt-1 jobs with pagination",
        workflowRef,
        scope_policy: {
          workflow: config.ci.workflow,
          branch: config.ci.branch,
          event: config.ci.event,
          window_days: config.ci.window_days,
          expected_job_ids: config.ci.expected_job_ids,
          limits: config.ci.limits,
          attempt_policy: config.ci.attempt_policy,
          scope_version: "main-push-current-config-ci-v2",
        },
      };
    });
  } finally {
    request.close();
  }
  if (result.status === "measured" && result.value.unavailable) {
    const collector = collectionStatus.collectors["ci-first-attempt"];
    collector.status = result.value.reason === "not-collected" ? "not-collected" : "failed";
    collector.error =
      result.value.reason === "not-collected"
        ? "no current-configuration CI runs fell in the 28-day cohort"
        : "workflow failure has unresolved attempt-1 jobs";
    measurementsByScope[scopeName].ci_first_attempt = ciUnavailableMeasurement(result.value.reason);
  } else if (result.status === "measured") setMeasured(scopeName, "ci_first_attempt", result.value);
  else setFailure(scopeName, "ci_first_attempt", "incomplete-input");
}

function installPinnedToolVersion(value, expected, label) {
  if (!value) throw new Error(`${label} runtime version does not match pinned ${expected}`);
  const escaped = expected.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const match = String(value).match(new RegExp(`\\b${escaped}\\b`));
  if (!match) throw new Error(`${label} runtime version does not match pinned ${expected}`);
  return match[0];
}

function writeJson(path, value) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600 });
}

export function assertCleanCheckout(statusOutput) {
  if (typeof statusOutput !== "string") throw new TypeError("Git checkout status is malformed");
  if (statusOutput.length > 0) throw new Error("code-health collection requires a clean checkout, including no untracked files");
}

export function workflowRunContext(env, commitSha, repoRoot) {
  if (!env.GITHUB_ACTIONS) return null;
  if (env.GITHUB_ACTIONS !== "true") throw new Error("GitHub Actions identity flag is malformed");
  if (env.GITHUB_REPOSITORY !== `${config.repository.owner}/${config.repository.name}`) {
    throw new Error("GitHub repository identity does not match the configured producer repository");
  }
  if (!/^[a-f0-9]{40}$/.test(commitSha) || env.GITHUB_SHA !== commitSha) {
    throw new Error("GitHub commit identity does not match the checked-out revision");
  }
  if (
    typeof env.GITHUB_WORKSPACE !== "string" ||
    !isAbsolute(env.GITHUB_WORKSPACE) ||
    resolve(env.GITHUB_WORKSPACE) !== resolve(repoRoot)
  ) {
    throw new Error("GitHub workspace does not match the producer checkout");
  }
  const runId = typeof env.GITHUB_RUN_ID === "string" && /^[1-9]\d*$/.test(env.GITHUB_RUN_ID) ? Number(env.GITHUB_RUN_ID) : NaN;
  const attempt =
    typeof env.GITHUB_RUN_ATTEMPT === "string" && /^[1-9]\d*$/.test(env.GITHUB_RUN_ATTEMPT) ? Number(env.GITHUB_RUN_ATTEMPT) : NaN;
  if (!Number.isSafeInteger(runId) || runId < 1 || !Number.isSafeInteger(attempt) || attempt < 1) {
    throw new Error("GitHub run identity is missing or malformed");
  }
  return { runId, attempt, runRef: `ref:github-run-${runId}-attempt-${attempt}` };
}

export function newLocalCollectionRunRef() {
  return `ref:collection-run-${randomUUID()}-attempt-1`;
}

function validateCiRunContext(commitSha) {
  if (!process.env.GITHUB_ACTIONS) throw new Error("CI collection is only supported inside the standalone GitHub Actions workflow");
  const context = workflowRunContext(process.env, commitSha, REPO_ROOT);
  if (!context) throw new Error("GitHub run identity is missing");
  return context;
}

const SAGASCRIPT_METRICS_TOOL = Object.freeze({ name: "sagascript-metrics", version: "1.0" });
const SAGASCRIPT_RUST_CORE_CUSTOM_KEYS = Object.freeze([
  "clippy_policy_debt",
  "architecture_drift",
  "repo_wide_large_files",
  "audio_ai_pipeline_rss_mib",
]);

function isFiniteNumber(value) {
  return typeof value === "number" && Number.isFinite(value);
}

export function buildSagascriptCustomMeasurements(report, reportRef = "ref:sagascript-metrics-report") {
  const m = report?.metrics ?? {};
  const failed = (reason = "incomplete-input") => ({ status: "failed", reason });
  const out = {};

  if (m.clippy_policy_debt?.status === "measured" && isFiniteNumber(m.clippy_policy_debt.total)) {
    out.clippy_policy_debt = {
      status: "measured",
      payload: {
        value: m.clippy_policy_debt.total,
        details: {
          unwrap_used: isFiniteNumber(m.clippy_policy_debt.by_lint?.unwrap_used) ? m.clippy_policy_debt.by_lint.unwrap_used : 0,
          expect_used: isFiniteNumber(m.clippy_policy_debt.by_lint?.expect_used) ? m.clippy_policy_debt.by_lint.expect_used : 0,
          too_many_lines: isFiniteNumber(m.clippy_policy_debt.by_lint?.too_many_lines) ? m.clippy_policy_debt.by_lint.too_many_lines : 0,
          cognitive_complexity: isFiniteNumber(m.clippy_policy_debt.by_lint?.cognitive_complexity)
            ? m.clippy_policy_debt.by_lint.cognitive_complexity
            : 0,
        },
      },
      included_refs: [reportRef],
      excluded_refs: [],
      tool: SAGASCRIPT_METRICS_TOOL,
      command: "node scripts/code-health-sagascript-metrics.mjs#measureClippyPolicyDebt",
      scope_policy: { metric: "clippy_policy_debt", scope: "rust-clippy-baseline-v1" },
    };
  } else {
    out.clippy_policy_debt = failed();
  }

  if (
    m.architecture_drift?.status === "measured" &&
    isFiniteNumber(m.architecture_drift.commands_without_caller_count) &&
    isFiniteNumber(m.architecture_drift.known_drift_bullets)
  ) {
    const uncalled = m.architecture_drift.commands_without_caller_count;
    const bullets = m.architecture_drift.known_drift_bullets;
    out.architecture_drift = {
      status: "measured",
      payload: {
        value: uncalled + bullets,
        details: {
          commands_without_caller: uncalled,
          known_drift_bullets: bullets,
        },
      },
      included_refs: [reportRef],
      excluded_refs: [],
      tool: SAGASCRIPT_METRICS_TOOL,
      command: "node scripts/code-health-sagascript-metrics.mjs#measureArchitectureDrift",
      scope_policy: { metric: "architecture_drift", scope: "architecture-section-6-v1" },
    };
  } else {
    out.architecture_drift = failed();
  }

  if (
    m.repo_wide_size?.status === "measured" &&
    isFiniteNumber(m.repo_wide_size.files_over_threshold) &&
    isFiniteNumber(m.repo_wide_size.total_files) &&
    m.repo_wide_size.total_files > 0 &&
    isFiniteNumber(m.repo_wide_size.line_threshold) &&
    isFiniteNumber(m.repo_wide_size.total_lines)
  ) {
    out.repo_wide_large_files = {
      status: "measured",
      payload: {
        value: m.repo_wide_size.files_over_threshold,
        denominator: m.repo_wide_size.total_files,
        threshold: m.repo_wide_size.line_threshold,
        details: {
          total_files: m.repo_wide_size.total_files,
          total_lines: m.repo_wide_size.total_lines,
        },
      },
      included_refs: [reportRef],
      excluded_refs: [],
      tool: SAGASCRIPT_METRICS_TOOL,
      command: "node scripts/code-health-sagascript-metrics.mjs#measureRepoWideSize",
      scope_policy: { metric: "repo_wide_large_files", line_threshold: m.repo_wide_size.line_threshold },
    };
  } else {
    out.repo_wide_large_files = failed();
  }

  const pipe = m.audio_ai_pipeline_health;
  if (pipe?.status === "measured" && isFiniteNumber(pipe.peak_memory_bytes)) {
    const peakMib = Number((pipe.peak_memory_bytes / (1024 * 1024)).toFixed(1));
    const details = {};
    if (isFiniteNumber(pipe.wall_seconds)) details.wall_seconds = pipe.wall_seconds;
    if (isFiniteNumber(pipe.der_collar_0_25)) details.der_collar_0_25 = pipe.der_collar_0_25;
    if (isFiniteNumber(pipe.der_collar_0_00)) details.der_collar_0_00 = pipe.der_collar_0_00;
    if (isFiniteNumber(pipe.speaker_count)) details.speaker_count = pipe.speaker_count;
    out.audio_ai_pipeline_rss_mib = {
      status: "measured",
      payload: {
        value: peakMib,
        ...(Object.keys(details).length ? { details } : {}),
      },
      included_refs: [reportRef],
      excluded_refs: [],
      tool: SAGASCRIPT_METRICS_TOOL,
      command: "node scripts/code-health-sagascript-metrics.mjs#measureAudioAiPipelineHealth",
      scope_policy: { metric: "audio_ai_pipeline_rss_mib", scope: "sou40-pinned-receipt-v1" },
    };
  } else {
    out.audio_ai_pipeline_rss_mib = failed();
  }

  return out;
}

function collectSagascriptCustomMetrics() {
  const result = recordCollector("sagascript-custom-metrics", "1.0", () => {
    const report = collectSagascriptMetrics({ repoRoot: REPO_ROOT });
    const reportRef = "ref:sagascript-metrics-report";
    addEvidenceFile("evidence/sagascript-metrics.json", report, reportRef);
    return buildSagascriptCustomMeasurements(report, reportRef);
  });
  if (result.status === "measured") {
    Object.assign(measurementsByScope["rust-core"], result.value);
  } else {
    for (const key of SAGASCRIPT_RUST_CORE_CUSTOM_KEYS) {
      measurementsByScope["rust-core"][key] = { status: "failed", reason: "producer-error" };
    }
  }
}

async function main() {
  const options = parseProducerOptions(process.argv.slice(2));
  if (options.help) {
    process.stdout.write("Usage: node scripts/code-health-produce.mjs --output-dir PATH [--mode static|ci-only] [--ci]\n");
    return;
  }
  if (!options.outputDir) throw new Error("--output-dir is required; report output must be explicit");
  const commitSha = git(["rev-parse", "HEAD"]).trim();
  if (!/^[a-f0-9]{40}$/.test(commitSha)) throw new Error("checkout HEAD is not a full commit SHA");
  assertCleanCheckout(git(["status", "--porcelain=v1", "--untracked-files=all"]));
  const workflowContext = workflowRunContext(process.env, commitSha, REPO_ROOT);
  const started = performance.now();
  const observedAt = utcNow();
  mkdirSync(TEMP_BASE, { recursive: true });
  const tempRoot = mkdtempSync(join(TEMP_BASE, "sagascript-code-health-"));
  const outputDir = options.outputDir;
  const ciOnly = options.mode === "ci-only";
  const includeCi = ciOnly || options.includeCi;
  const localRunRef = newLocalCollectionRunRef();
  let runRef = workflowContext?.runRef ?? localRunRef;
  let attempt = workflowContext?.attempt ?? 1;
  try {
    collectionStatus.mode = options.mode;
    if (!ciOnly) {
      const rustVersionResult = recordCollector("toolchain-rust", config.tools.rust_toolchain, () => {
        const version = toolVersion("rustc", ["--version"]);
        return installPinnedToolVersion(version, config.tools.rust_toolchain, "rustc");
      });
      const rustVersion = rustVersionResult.status === "measured" ? rustVersionResult.value : "unknown";
      const namedToolchainInstalled = recordCollector("toolchain-rustup-name", config.tools.rust_toolchain, () => {
        const installed = command("rustup", ["toolchain", "list"]);
        const escaped = config.tools.rust_toolchain.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
        return installed.split(/\r?\n/).some((line) => new RegExp(`^${escaped}(?:[-\\s]|$)`).test(line));
      });
      const useNamedToolchain = namedToolchainInstalled.status === "measured" && namedToolchainInstalled.value;
      const cargoVersion = recordCollector("tool-cargo-llvm-cov", config.tools.cargo_llvm_cov, () => {
        const version = toolVersion("cargo", ["llvm-cov", "--version"]);
        return installPinnedToolVersion(version, config.tools.cargo_llvm_cov, "cargo-llvm-cov");
      });
      const cargoCovActual = cargoVersion.status === "measured" ? cargoVersion.value : null;
      const cargoToolchainVersion = recordCollector("tool-cargo", config.tools.rust_toolchain, () => {
        return installPinnedToolVersion(toolVersion("cargo", ["--version"]), config.tools.rust_toolchain, "cargo");
      });
      const rcaVersionResult = recordCollector("tool-rust-code-analysis", config.tools.rust_code_analysis_cli, () => {
        const version = toolVersion(toolPath("rust-code-analysis-cli"), ["--version"]);
        return installPinnedToolVersion(version, config.tools.rust_code_analysis_cli, "rust-code-analysis-cli");
      });
      const rcaActual = rcaVersionResult.status === "measured" ? rcaVersionResult.value : null;
      if (rcaActual) {
        for (const [scope, files] of Object.entries(config.complexity.scopes)) {
          collectRustComplexity(scope, files, toolPath("rust-code-analysis-cli"), rcaActual);
        }
      } else {
        for (const scope of Object.keys(config.complexity.scopes)) setFailure(scope, "complex_functions");
      }
      if (rustVersion !== "unknown" && cargoCovActual && cargoToolchainVersion.status === "measured") {
        collectRustCoverage(tempRoot, cargoToolchainVersion.value, cargoCovActual, rustVersion, useNamedToolchain);
        collectRustCliCoverage(tempRoot, cargoToolchainVersion.value, cargoCovActual, rustVersion, useNamedToolchain);
      } else {
        setFailure("rust-core", "coverage");
        setFailure("rust-cli", "coverage");
      }

      collectSwiftCoverage(tempRoot);

      const knipPath = process.env.CODE_HEALTH_KNIP ?? (TOOL_DIR ? join(TOOL_DIR, "knip") : "knip");
      collectKnip(tempRoot, knipPath);
      collectSagascriptCustomMetrics();
    }

    let ciRuntime = null;
    if (includeCi) {
      ciRuntime = validateCiRunContext(commitSha);
      runRef = ciRuntime.runRef;
      attempt = ciRuntime.attempt;
      await collectCi(observedAt);
    }
    addEvidenceFile(
      "evidence/ci-workflow.json",
      evidenceFiles["evidence/ci-workflow.json"] ?? {
        path: config.ci.workflow,
        digest: { algorithm: "sha256", value: sha256(readFileSync(join(REPO_ROOT, config.ci.workflow))) },
        expected_job_ids: config.ci.expected_job_ids,
      },
    );

    const elapsedSeconds = Number(((performance.now() - started) / 1000).toFixed(3));
    addEvidenceFile("evidence/collection-overhead.json", {
      elapsed_seconds: elapsedSeconds,
      elapsed_definition: "measurement and evidence collection phase through tool/API aggregation; excludes final serialization/upload",
      measured: true,
      local_or_ci: workflowContext ? "github-actions" : "local",
      cold_static_budget_seconds: 900,
      cold_static_over_budget: !ciOnly && elapsedSeconds > 900,
      metadata_budget_seconds: CI_METADATA_BUDGET_MS / 1000,
      metadata_elapsed_seconds: evidenceFiles["evidence/ci-attempt1-timings.json"]?.metadata_elapsed_seconds ?? null,
      metadata_over_budget: evidenceFiles["evidence/ci-attempt1-timings.json"]?.metadata_over_budget ?? false,
    });
    addEvidenceFile("evidence/collection-status.json", collectionStatus);
    evidenceRefs[runRef] ??= { kind: "artifact-file", path: "evidence/collection-overhead.json" };
    const context = { commitSha, observedAt, runRef, attempt };
    const bundle = assembleReportBundle({
      scopes: config.scopes,
      measurementsByScope,
      context,
      evidenceFiles,
      evidenceRefs,
      config,
    });
    for (const snapshot of bundle.snapshots) {
      const validation = validateObjective(schema, stripCustomMetrics(snapshot));
      const customValidation = validateCustomMetrics(snapshot);
      if (!validation.valid || !customValidation.valid)
        throw new Error(
          `objective snapshot ${snapshot.snapshot_id} failed schema or semantic conformance: ${JSON.stringify({ ...validation, customErrors: customValidation.errors })}`,
        );
    }
    assertNoAbsoluteArtifactPaths(bundle);
    mkdirSync(outputDir, { recursive: true, mode: 0o700 });
    if (readdirSync(outputDir).length > 0) throw new Error("report output directory must be empty");
    writeJson(join(outputDir, "manifest.json"), bundle.manifest);
    writeJson(join(outputDir, "evidence-index.json"), bundle.evidenceIndex);
    for (let index = 0; index < bundle.snapshots.length; index += 1) {
      writeJson(join(outputDir, bundle.snapshotFiles[index]), bundle.snapshots[index]);
    }
    for (const [path, value] of bundle.files) writeJson(join(outputDir, path), value);
    process.stdout.write(
      `${JSON.stringify({ report_dir: outputDir, snapshots: bundle.manifest.snapshots.length, elapsed_seconds: elapsedSeconds, collectors: Object.keys(collectionStatus.collectors).length })}\n`,
    );
  } finally {
    if (process.env.CODE_HEALTH_KEEP_TEMP !== "1") rmSync(tempRoot, { recursive: true, force: true });
  }
}

function isDirectEntry() {
  return process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === pathToFileURL(fileURLToPath(import.meta.url)).href;
}

if (isDirectEntry()) {
  main().catch((error) => {
    process.stderr.write(`code-health-produce: ${safeDiagnostic(error?.message ?? error)}\n`);
    process.exitCode = 1;
  });
}
