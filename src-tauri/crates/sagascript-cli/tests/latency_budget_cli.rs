use sagascript_testsupport::TempDir;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture {
    _root: TempDir,
    input: PathBuf,
}

fn fixture(entries: Vec<Value>) -> Fixture {
    let root = TempDir::new();
    let input = root.join("events.jsonl");
    let fixture = Fixture { _root: root, input };
    let contents = entries
        .into_iter()
        .map(|entry| serde_json::to_string(&entry).expect("serialize fixture event"))
        .collect::<Vec<_>>()
        .join("\n");
    let contents = if contents.is_empty() {
        String::new()
    } else {
        format!("{contents}\n")
    };
    fs::write(&fixture.input, contents)
        .unwrap_or_else(|error| panic!("write fixture JSONL: {:?}", error.kind()));
    fixture
}

fn sample_events(
    entries: &mut Vec<Value>,
    index: usize,
    audio_duration_ms: u64,
    latency_ms: u64,
    warm: bool,
    paste_outcome: &str,
) {
    let app_session = format!("app-budget-{index}");
    let dictation_session = format!("dict-budget-{index}");
    entries.push(json!({
        "ts": "2026-01-01T00:00:00Z",
        "level": "info",
        "appSession": app_session,
        "dictationSession": dictation_session,
        "category": "Performance",
        "event": "capture_stopped",
        "data": {
            "recordingDurationMs": audio_duration_ms,
            "audioDurationMs": audio_duration_ms,
            "audioSamples": audio_duration_ms * 16,
            "captureRequestToStreamPlayReturnMs": 1,
            "captureRequestToFirstAudioCallbackMs": 2,
            "deviceSampleRateHz": 16_000,
        },
    }));
    entries.push(json!({
        "ts": "2026-01-01T00:00:00Z",
        "level": "info",
        "appSession": app_session,
        "dictationSession": dictation_session,
        "category": "Performance",
        "event": "dictation_phase_timings",
        "data": {
            "outcome": "success",
            "model": "Whisper Base",
            "language": "English",
            "modelWasWarm": warm,
            "beamSize": 1,
            "temperatureFallback": false,
            "vadEnabled": false,
            "keyUpToCaptureStoppedMs": 10,
            "modelLoadMs": 0,
            "keyUpToModelReadyMs": 11,
            "whisperMs": latency_ms.saturating_sub(20),
            "keyUpToWhisperCompleteMs": latency_ms.saturating_sub(5),
            "pasteOutcome": paste_outcome,
            "keyUpToPasteCompletedMs": if paste_outcome == "succeeded" {
                json!(latency_ms)
            } else {
                Value::Null
            },
            "totalMs": latency_ms,
        },
    }));
}

fn run_report(input: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sagascript"))
        .arg("latency-report")
        .arg("--input")
        .arg(input)
        .args(args)
        .output()
        .expect("run sagascript latency-report")
}

fn parse_report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "latency-report did not emit JSON: {error}; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn assert_budget(output: &Output, expected: bool) -> Value {
    let report = parse_report(output);
    assert_eq!(report["budget"]["passed"], expected, "report={report}");
    report
}

#[test]
fn budget_passes_twenty_warm_successful_short_samples_at_exact_threshold() {
    let mut entries = Vec::new();
    for index in 0..20 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }
    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &["--budget-length", "short", "--max-warm-p95-ms", "100"],
    );

    assert!(output.status.success(), "stderr={:?}", output.stderr);
    assert_budget(&output, true);
}

#[test]
fn excluded_warm_success_paste_samples_are_reported_without_affecting_eligibility() {
    let mut entries = Vec::new();
    for index in 0..20 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }
    for index in 20..220 {
        sample_events(&mut entries, index, 1_000, 100, true, "timed_out");
    }
    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &[
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "100",
            "--min-samples",
            "20",
        ],
    );

    assert!(output.status.success(), "stderr={:?}", output.stderr);
    let report = assert_budget(&output, true);
    assert_eq!(report["budget"]["excludedWarmSuccessSamples"], 200);
}

#[test]
fn disabled_warm_success_sample_is_excluded_without_affecting_eligibility() {
    let mut entries = Vec::new();
    for index in 0..20 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }
    sample_events(&mut entries, 20, 1_000, 100, true, "disabled");

    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &[
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "100",
            "--min-samples",
            "20",
        ],
    );

    assert!(output.status.success(), "stderr={:?}", output.stderr);
    let report = assert_budget(&output, true);
    assert_eq!(report["budget"]["excludedWarmSuccessSamples"], 1);
}

#[test]
fn budget_failure_still_emits_json_when_p95_is_over_threshold() {
    let mut entries = Vec::new();
    for index in 0..18 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }
    for index in 18..20 {
        sample_events(&mut entries, index, 1_000, 200, true, "succeeded");
    }
    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &[
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "199",
            "--min-samples",
            "20",
        ],
    );

    assert!(!output.status.success(), "budget failure must be nonzero");
    assert_budget(&output, false);
}

#[test]
fn budget_fails_when_samples_are_below_the_requested_minimum() {
    let mut entries = Vec::new();
    for index in 0..19 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }
    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &["--budget-length", "short", "--max-warm-p95-ms", "100"],
    );

    assert!(
        !output.status.success(),
        "insufficient samples must be nonzero"
    );
    assert_budget(&output, false);
}

#[test]
fn budget_fails_with_no_eligible_warm_samples() {
    let mut entries = Vec::new();
    for index in 0..20 {
        sample_events(&mut entries, index, 1_000, 100, false, "succeeded");
    }
    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &["--budget-length", "short", "--max-warm-p95-ms", "100"],
    );

    assert!(!output.status.success(), "cold-only budget must be nonzero");
    let report = assert_budget(&output, false);
    assert_eq!(report["budget"]["excludedWarmSuccessSamples"], 0);
}

#[test]
fn selected_length_does_not_combine_other_length_samples() {
    let mut entries = Vec::new();
    for index in 0..10 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }
    for index in 10..30 {
        sample_events(&mut entries, index, 6_000, 100, true, "succeeded");
    }
    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &[
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "100",
            "--min-samples",
            "20",
        ],
    );

    assert!(
        !output.status.success(),
        "short cohort must remain under min samples"
    );
    let report = assert_budget(&output, false);
    assert_eq!(report["budget"]["excludedWarmSuccessSamples"], 0);
}

#[test]
fn slow_configuration_group_cannot_be_hidden_by_fast_group() {
    let mut entries = Vec::new();
    for index in 0..20 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }
    sample_events(&mut entries, 20, 1_000, 200, true, "succeeded");
    let slow_phase = entries.last_mut().expect("slow phase event");
    slow_phase["data"]["model"] = json!("KB-Whisper Base");
    slow_phase["data"]["beamSize"] = json!(2);

    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &[
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "150",
            "--min-samples",
            "1",
        ],
    );

    assert!(
        !output.status.success(),
        "slow configuration must fail the budget"
    );
    assert_budget(&output, false);
}

#[test]
fn incomplete_or_unsuccessful_paste_samples_cannot_pass_budget() {
    let mut entries = Vec::new();
    for index in 0..19 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }

    // A failed paste has a numeric-looking latency but must not count as a
    // successful sample toward the requested minimum.
    sample_events(&mut entries, 19, 1_000, 100, true, "failed");
    entries.last_mut().expect("failed paste phase")["data"]["keyUpToPasteCompletedMs"] = json!(100);

    // A successful phase with its endpoint metric missing is incomplete and
    // must fail closed rather than being treated as a fast zero/omitted row.
    sample_events(&mut entries, 20, 1_000, 100, true, "succeeded");
    entries.last_mut().expect("incomplete phase")["data"]
        .as_object_mut()
        .expect("phase data object")
        .remove("keyUpToPasteCompletedMs");

    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &[
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "100",
            "--min-samples",
            "20",
        ],
    );

    assert!(
        !output.status.success(),
        "incomplete eligible metrics must fail"
    );
    assert_budget(&output, false);
}

#[test]
fn invalid_budget_options_fail_closed() {
    let mut entries = Vec::new();
    sample_events(&mut entries, 0, 1_000, 100, true, "succeeded");
    let fixture = fixture(entries);
    let invalid_options = [
        vec!["--budget-length", "short"],
        vec!["--max-warm-p95-ms", "100"],
        vec!["--budget-length", "short", "--max-warm-p95-ms=-1"],
        vec!["--budget-length", "short", "--max-warm-p95-ms", "NaN"],
        vec![
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "100",
            "--min-samples",
            "0",
        ],
    ];

    for options in invalid_options {
        let output = run_report(&fixture.input, &options);
        assert!(!output.status.success(), "options should fail: {options:?}");
    }
}

#[test]
fn report_only_mode_works_without_budget_flags() {
    let mut entries = Vec::new();
    sample_events(&mut entries, 0, 1_000, 100, true, "succeeded");
    let fixture = fixture(entries);
    let output = run_report(&fixture.input, &[]);

    assert!(output.status.success(), "stderr={:?}", output.stderr);
    let report = parse_report(&output);
    assert!(report.is_object());
}

#[test]
fn empty_input_is_valid_json_but_cannot_pass_a_budget() {
    let fixture = fixture(Vec::new());
    let report_output = run_report(&fixture.input, &[]);
    assert!(
        report_output.status.success(),
        "stderr={:?}",
        report_output.stderr
    );
    let report = parse_report(&report_output);
    assert_eq!(report["inputRecords"], 0);
    assert!(report["groups"].as_array().is_some_and(Vec::is_empty));

    let budget_output = run_report(
        &fixture.input,
        &["--budget-length", "short", "--max-warm-p95-ms", "100"],
    );
    assert!(!budget_output.status.success());
    let budget_report = assert_budget(&budget_output, false);
    assert_eq!(budget_report["budget"]["excludedWarmSuccessSamples"], 0);
}

#[test]
fn missing_input_fails_without_echoing_private_path() {
    let sentinel = "PRIVATE_LATENCY_SENTINEL_9f0c";
    let root = TempDir::new();
    let missing = root.join(sentinel).join("missing-events.jsonl");
    let output = run_report(&missing, &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success());
    assert!(!stdout.contains(sentinel), "stdout echoed private sentinel");
    assert!(!stderr.contains(sentinel), "stderr echoed private sentinel");
    assert!(stdout.trim().is_empty(), "input errors must not emit JSON");
}

#[test]
fn a_failed_budget_exits_with_the_check_failed_code() {
    let mut entries = Vec::new();
    for index in 0..20 {
        sample_events(&mut entries, index, 1_000, 200, true, "succeeded");
    }
    let fixture = fixture(entries);
    let failed = run_report(
        &fixture.input,
        &["--budget-length", "short", "--max-warm-p95-ms", "100"],
    );
    assert_eq!(failed.status.code(), Some(3), "stderr={:?}", failed.stderr);
    assert_budget(&failed, false);
    assert_eq!(
        String::from_utf8_lossy(&failed.stderr),
        "Error: Settings error: latency budget check failed\n"
    );

    let root = TempDir::new();
    let missing = run_report(&root.join("missing-events.jsonl"), &[]);
    assert_eq!(
        missing.status.code(),
        Some(1),
        "input errors stay runtime failures"
    );
}

fn tag_build_profile(entries: &mut [Value], profile: &str) {
    for entry in entries {
        if entry["event"] == "dictation_phase_timings" {
            entry["data"]["buildProfile"] = json!(profile);
        }
    }
}

#[test]
fn debug_build_samples_are_excluded_from_the_budget_and_counted() {
    let mut release = Vec::new();
    for index in 0..20 {
        sample_events(&mut release, index, 1_000, 100, true, "succeeded");
    }
    tag_build_profile(&mut release, "release");
    let mut debug = Vec::new();
    for index in 20..40 {
        sample_events(&mut debug, index, 1_000, 5_000, true, "succeeded");
    }
    tag_build_profile(&mut debug, "debug");
    release.extend(debug);
    let fixture = fixture(release);
    let output = run_report(
        &fixture.input,
        &["--budget-length", "short", "--max-warm-p95-ms", "100"],
    );

    assert!(output.status.success(), "stderr={:?}", output.stderr);
    let report = assert_budget(&output, true);
    assert_eq!(report["budget"]["excludedDebugSamples"], 20);
}

#[test]
fn a_debug_only_log_has_no_eligible_group_and_fails_the_budget() {
    let mut entries = Vec::new();
    for index in 0..20 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }
    tag_build_profile(&mut entries, "debug");
    let fixture = fixture(entries);
    let output = run_report(
        &fixture.input,
        &["--budget-length", "short", "--max-warm-p95-ms", "100"],
    );

    assert_eq!(output.status.code(), Some(3));
    let report = assert_budget(&output, false);
    assert_eq!(report["budget"]["excludedDebugSamples"], 20);
}

fn pianissimo_events(
    entries: &mut Vec<Value>,
    session: &str,
    encode_ms: u64,
    loads: u64,
    spawns: u64,
) {
    let decode_ms = 50;
    let round_trip_ms = encode_ms + decode_ms + 20;
    let wait_beyond_ms = 10;
    entries.push(json!({
        "ts": "2026-12-29T12:00:00Z",
        "level": "info",
        "appSession": "SECRET_CLI_APP",
        "dictationSession": session,
        "category": "Performance",
        "event": "capture_stopped",
        "data": {
            "audioDurationMs": 3_000,
        },
    }));
    entries.push(json!({
        "ts": "2026-12-29T12:00:00Z",
        "level": "info",
        "appSession": "SECRET_CLI_APP",
        "dictationSession": session,
        "category": "Performance",
        "event": "dictation_phase_timings",
        "data": {
            "outcome": "success",
            "model": "KB-Whisper Base",
            "language": "Swedish",
            "engine": "pianissimo",
            "buildProfile": "release",
            "modelWasWarm": true,
            "beamSize": 1,
            "temperatureFallback": false,
            "vadEnabled": false,
            "keyUpToCaptureStoppedMs": 10,
            "modelLoadMs": 0,
            "keyUpToModelReadyMs": 12,
            "whisperMs": round_trip_ms + wait_beyond_ms,
            "keyUpToWhisperCompleteMs": round_trip_ms + wait_beyond_ms + 12,
            "pasteOutcome": "succeeded",
            "keyUpToPasteCompletedMs": round_trip_ms + wait_beyond_ms + 30,
            "totalMs": round_trip_ms + wait_beyond_ms + 30,
            "pianissimo": {
                "windows": 1,
                "tokens": 10,
                "preprocess_ms": 5,
                "encode_ms_sum": encode_ms,
                "encode_ms_max": encode_ms,
                "decode_ms_sum": decode_ms,
                "decode_ms_max": decode_ms,
                "round_trip_ms_sum": round_trip_ms,
                "round_trip_ms_max": round_trip_ms,
                "wait_beyond_longest_window_ms": wait_beyond_ms,
                "load_count_delta": loads,
                "spawn_count_delta": spawns,
            },
        },
    }));
}

#[test]
fn human_and_json_modes_render_pianissimo_breakdown_and_outliers() {
    let mut entries = Vec::new();
    for (session, encode_ms, loads, spawns) in [
        ("SECRET_P1", 190, 0, 0),
        ("SECRET_P2", 200, 0, 0),
        ("SECRET_P3", 210, 0, 0),
        ("SECRET_OUT", 14_000, 1, 1),
    ] {
        pianissimo_events(&mut entries, session, encode_ms, loads, spawns);
    }
    let piani_fixture = fixture(entries);

    let default_out = run_report(&piani_fixture.input, &[]);
    assert!(
        default_out.status.success(),
        "stderr={:?}",
        default_out.stderr
    );
    let default_json = parse_report(&default_out);

    let explicit_json_out = run_report(&piani_fixture.input, &["--json"]);
    assert!(
        explicit_json_out.status.success(),
        "stderr={:?}",
        explicit_json_out.stderr
    );
    let explicit_json = parse_report(&explicit_json_out);
    assert_eq!(default_json, explicit_json);
    assert_eq!(
        explicit_json["groups"][0]["pianissimo"]["encodeOutliers"]["count"],
        1
    );

    let human_out = run_report(&piani_fixture.input, &["--human"]);
    assert!(human_out.status.success(), "stderr={:?}", human_out.stderr);
    let text = String::from_utf8(human_out.stdout).expect("UTF-8 human report");
    for expected in [
        "engine=pianissimo",
        "encode_ms:",
        "decode_ms:",
        "round_trip_ms:",
        "wait_beyond_longest_window_ms:",
        "load_count_delta: sum=1 max=1 nonzero=1/4",
        "spawn_count_delta: sum=1 max=1 nonzero=1/4",
        "encode outliers: 1 flagged",
        "14000ms",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }
    for secret in ["SECRET_CLI_APP", "SECRET_P1", "SECRET_OUT"] {
        assert!(!text.contains(secret), "human report leaked {secret}");
    }

    let failing_human = run_report(
        &piani_fixture.input,
        &[
            "--human",
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "500",
            "--min-samples",
            "4",
        ],
    );
    assert_eq!(failing_human.status.code(), Some(3));
    let failing_text = String::from_utf8(failing_human.stdout).expect("UTF-8 failing report");
    assert!(failing_text.contains("FAIL"), "output:\n{failing_text}");

    let conflict = run_report(&piani_fixture.input, &["--human", "--json"]);
    assert_eq!(conflict.status.code(), Some(2));

    // Missing engine renders as `engine=none` (not `engine=legacy`).
    let mut missing_engine = Vec::new();
    sample_events(&mut missing_engine, 0, 1_000, 100, true, "succeeded");
    let missing_engine_fixture = fixture(missing_engine);
    let missing_human = run_report(&missing_engine_fixture.input, &["--human"]);
    assert!(missing_human.status.success());
    let missing_text = String::from_utf8(missing_human.stdout).expect("UTF-8 human report");
    assert!(
        missing_text.contains("engine=none"),
        "expected engine=none in:\n{missing_text}"
    );
    assert!(
        !missing_text.contains("engine=legacy"),
        "unexpected engine=legacy in:\n{missing_text}"
    );
}

#[test]
fn mixed_engine_groups_are_evaluated_independently_against_min_samples() {
    // 10 null + 10 whisper + 10 pianissimo = 30 total warm short samples,
    // which must fail `--min-samples 20` because engines are never pooled.
    let mut entries = Vec::new();
    for index in 0..10 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
    }
    for index in 10..20 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
        entries.last_mut().expect("whisper phase")["data"]["engine"] = json!("whisper");
    }
    for index in 20..30 {
        sample_events(&mut entries, index, 1_000, 100, true, "succeeded");
        entries.last_mut().expect("pianissimo phase")["data"]["engine"] = json!("pianissimo");
    }
    let mixed = fixture(entries);
    let output = run_report(
        &mixed.input,
        &[
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "200",
            "--min-samples",
            "20",
        ],
    );
    assert_eq!(output.status.code(), Some(3));
    assert_budget(&output, false);

    // 20 per engine passes when every engine group independently meets the threshold.
    let mut passing = Vec::new();
    for index in 0..20 {
        sample_events(&mut passing, index, 1_000, 100, true, "succeeded");
    }
    for index in 20..40 {
        sample_events(&mut passing, index, 1_000, 100, true, "succeeded");
        passing.last_mut().expect("whisper phase")["data"]["engine"] = json!("whisper");
    }
    for index in 40..60 {
        sample_events(&mut passing, index, 1_000, 100, true, "succeeded");
        passing.last_mut().expect("pianissimo phase")["data"]["engine"] = json!("pianissimo");
    }
    let passing_fixture = fixture(passing);
    let passing_out = run_report(
        &passing_fixture.input,
        &[
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "200",
            "--min-samples",
            "20",
        ],
    );
    assert!(
        passing_out.status.success(),
        "stderr={:?}",
        passing_out.stderr
    );
    assert_budget(&passing_out, true);
}
