use std::io::Cursor;

use sagascript_cli::latency::summarize_reader;
use serde_json::{json, Value};

fn envelope(app_session: &str, dictation_session: &str, event: &str, data: Value) -> Value {
    json!({
        "ts": "2026-09-05T12:00:00Z",
        "level": "info",
        "appSession": app_session,
        "dictationSession": dictation_session,
        "category": "Performance",
        "event": event,
        "data": data,
    })
}

fn capture(app_session: &str, dictation_session: &str, audio_duration_ms: u64) -> Value {
    envelope(
        app_session,
        dictation_session,
        "capture_stopped",
        json!({
            "recordingDurationMs": audio_duration_ms + 100,
            "audioDurationMs": audio_duration_ms,
            "audioSamples": audio_duration_ms * 16,
            "captureRequestToStreamPlayReturnMs": 5,
            "captureRequestToFirstAudioCallbackMs": 7,
            "deviceSampleRateHz": 16000,
        }),
    )
}

fn phase(app_session: &str, dictation_session: &str, model_was_warm: bool, total_ms: u64) -> Value {
    envelope(
        app_session,
        dictation_session,
        "dictation_phase_timings",
        json!({
            "outcome": "success",
            "model": "Whisper Base",
            "language": "English",
            "modelWasWarm": model_was_warm,
            "beamSize": 5,
            "temperatureFallback": false,
            "vadEnabled": true,
            "keyUpToCaptureStoppedMs": total_ms,
            "modelLoadMs": total_ms,
            "keyUpToModelReadyMs": total_ms,
            "whisperMs": total_ms,
            "keyUpToWhisperCompleteMs": total_ms,
            "keyUpToPasteCompletedMs": total_ms,
            "totalMs": total_ms,
            "pasteOutcome": "succeeded",
        }),
    )
}

fn summarize_rows(rows: &[Value]) -> Result<Value, String> {
    let mut input = String::new();
    for row in rows {
        input.push_str(&serde_json::to_string(row).map_err(|error| error.to_string())?);
        input.push('\n');
    }
    summarize_text(&input)
}

fn summarize_text(input: &str) -> Result<Value, String> {
    let report = summarize_reader(Cursor::new(input.as_bytes()))?;
    serde_json::to_value(report).map_err(|error| error.to_string())
}

fn group<'a>(report: &'a Value, warm: bool, length_bucket: &str) -> &'a Value {
    report["groups"]
        .as_array()
        .expect("groups should be an array")
        .iter()
        .find(|candidate| {
            candidate["model"] == "base"
                && candidate["language"] == "en"
                && candidate["modelWasWarm"] == warm
                && candidate["lengthBucket"] == length_bucket
        })
        .unwrap_or_else(|| panic!("missing group {warm}/{length_bucket}: {report}"))
}

fn phase_metric<'a>(group: &'a Value, field: &str) -> &'a Value {
    &group["phases"][field]
}

#[test]
fn reports_exact_schema_and_nearest_rank_statistics_per_warm_cohort() {
    let mut rows = Vec::new();
    for index in 1..=20u64 {
        let session = format!("cold-{index}");
        rows.push(capture("app-a", &session, 5_000));
        rows.push(phase("app-a", &session, false, index));
    }
    rows.push(capture("app-a", "warm-1", 5_000));
    rows.push(phase("app-a", "warm-1", true, 999));

    let report = summarize_rows(&rows).expect("synthetic report should parse");
    assert_eq!(report["schemaVersion"], 1);
    assert_eq!(
        report["metricBoundary"],
        "paste_call_completion_not_visible_text"
    );
    assert_eq!(report["inputRecords"], 42);
    assert_eq!(report["phaseRecords"], 21);

    let cold = group(&report, false, "short");
    assert_eq!(cold["samples"], 20);
    assert_eq!(phase_metric(cold, "totalMs")["count"], 20);
    assert_eq!(phase_metric(cold, "totalMs")["numericCount"], 20);
    assert_eq!(phase_metric(cold, "totalMs")["p50Ms"], 10.0);
    assert_eq!(phase_metric(cold, "totalMs")["p95Ms"], 19.0);

    let warm = group(&report, true, "short");
    assert_eq!(warm["samples"], 1);
    assert_eq!(phase_metric(warm, "totalMs")["p50Ms"], 999.0);
    assert_eq!(phase_metric(warm, "totalMs")["p95Ms"], 999.0);
}

#[test]
fn keeps_audio_duration_boundaries_in_separate_length_buckets() {
    let rows = [("short", 5_000), ("medium", 15_000), ("long", 15_001)]
        .into_iter()
        .enumerate()
        .flat_map(|(index, (expected_bucket, duration))| {
            let session = format!("boundary-{index}");
            let rows = [
                capture("app-boundary", &session, duration),
                phase("app-boundary", &session, false, duration),
            ];
            assert!(!expected_bucket.is_empty());
            rows
        })
        .collect::<Vec<_>>();

    let report = summarize_rows(&rows).expect("boundary fixture should parse");
    for bucket in ["short", "medium", "long"] {
        assert_eq!(group(&report, false, bucket)["samples"], 1);
    }
}

#[test]
fn joins_by_both_session_keys_and_is_input_order_invariant() {
    let rows = vec![
        capture("app-a", "dict-1", 5_000),
        phase("app-b", "dict-1", false, 10),
        capture("app-b", "dict-2", 15_000),
        phase("app-b", "dict-2", false, 20),
    ];
    let forward = summarize_rows(&rows).expect("forward fixture should parse");
    let reverse_rows = rows.into_iter().rev().collect::<Vec<_>>();
    let reverse = summarize_rows(&reverse_rows).expect("reverse fixture should parse");

    assert_eq!(forward, reverse);
    assert_eq!(forward["captureWithoutPhases"], 1);
    assert_eq!(group(&forward, false, "medium")["samples"], 1);
    assert_eq!(group(&forward, false, "unknown")["samples"], 1);
}

#[test]
fn counts_unmatched_capture_and_unknown_phase_without_inventing_zeroes() {
    let rows = vec![
        capture("app-a", "capture-only", 1_000),
        phase("app-b", "phase-only", false, 25),
    ];

    let report = summarize_rows(&rows).expect("unmatched fixture should parse");
    assert_eq!(report["captureWithoutPhases"], 1);
    let unknown = group(&report, false, "unknown");
    assert_eq!(unknown["samples"], 1);
    assert_eq!(phase_metric(unknown, "totalMs")["numericCount"], 1);
    assert_eq!(phase_metric(unknown, "totalMs")["nullCount"], 0);
    assert_eq!(phase_metric(unknown, "totalMs")["missingCount"], 0);
}

#[test]
fn keeps_null_and_missing_metrics_distinct() {
    let mut row = phase("app-a", "null-missing", false, 25);
    let data = row["data"].as_object_mut().expect("phase data object");
    data.insert("modelLoadMs".to_owned(), Value::Null);
    data.remove("whisperMs");

    let report = summarize_rows(&[capture("app-a", "null-missing", 1_000), row])
        .expect("null/missing fixture should parse");
    let metrics = group(&report, false, "short");

    let null_metric = phase_metric(metrics, "modelLoadMs");
    assert_eq!(null_metric["count"], 1);
    assert_eq!(null_metric["numericCount"], 0);
    assert_eq!(null_metric["nullCount"], 1);
    assert_eq!(null_metric["missingCount"], 0);
    assert!(null_metric["p50Ms"].is_null());
    assert!(null_metric["p95Ms"].is_null());

    let missing_metric = phase_metric(metrics, "whisperMs");
    assert_eq!(missing_metric["count"], 1);
    assert_eq!(missing_metric["numericCount"], 0);
    assert_eq!(missing_metric["nullCount"], 0);
    assert_eq!(missing_metric["missingCount"], 1);
    assert!(missing_metric["p50Ms"].is_null());
    assert!(missing_metric["p95Ms"].is_null());
}

#[test]
fn rejects_duplicate_relevant_events_without_echoing_session_ids() {
    let first = phase("SECRET_APP_MARKER", "SECRET_DICT_MARKER", false, 25);
    let duplicate = first.clone();
    let error = summarize_rows(&[
        capture("SECRET_APP_MARKER", "SECRET_DICT_MARKER", 1_000),
        first,
        duplicate,
    ])
    .expect_err("duplicate phase events must fail");

    assert!(!error.contains("SECRET_APP_MARKER"));
    assert!(!error.contains("SECRET_DICT_MARKER"));
}

#[test]
fn rejects_malformed_negative_and_wrong_type_relevant_data_without_echoing_values() {
    let malformed =
        "{\"event\":\"dictation_phase_timings\",\"data\":{\"totalMs\":\"SECRET_MARKER\"}";
    let malformed_error = summarize_text(malformed).expect_err("malformed JSON must fail");
    assert!(!malformed_error.contains("SECRET_MARKER"));

    let mut negative = phase("SECRET_APP_MARKER", "SECRET_DICT_MARKER", false, 25);
    negative["data"]["totalMs"] = json!(-1);
    let negative_error = summarize_rows(&[
        capture("SECRET_APP_MARKER", "SECRET_DICT_MARKER", 1_000),
        negative,
    ])
    .expect_err("negative timing must fail");
    assert!(!negative_error.contains("SECRET_APP_MARKER"));
    assert!(!negative_error.contains("SECRET_DICT_MARKER"));

    let mut wrong_type = phase("app-a", "wrong-type", false, 25);
    wrong_type["data"]["totalMs"] = json!("SECRET_MARKER");
    let wrong_type_error = summarize_rows(&[capture("app-a", "wrong-type", 1_000), wrong_type])
        .expect_err("wrong timing type must fail");
    assert!(!wrong_type_error.contains("SECRET_MARKER"));
}

#[test]
fn ignores_unknown_events_and_fields_without_leaking_sensitive_values() {
    let mut known = phase("app-a", "known", false, 25);
    known["data"]["transcript"] = json!("TRANSCRIPT_SECRET_MARKER");
    known["data"]["path"] = json!("/private/SECRET_PATH_MARKER");
    known["data"]["unknownField"] = json!("UNKNOWN_SECRET_MARKER");
    let unknown = json!({
        "ts": "2026-09-05T12:00:00Z",
        "level": "info",
        "appSession": "UNKNOWN_SESSION_MARKER",
        "dictationSession": "UNKNOWN_DICTATION_MARKER",
        "event": "unrelated_event",
        "data": {
            "transcript": "UNKNOWN_TRANSCRIPT_MARKER",
            "path": "/private/UNKNOWN_PATH_MARKER",
            "secret": "UNKNOWN_SECRET_MARKER"
        }
    });

    let report = summarize_rows(&[capture("app-a", "known", 1_000), known, unknown])
        .expect("unknown event/field fixture should parse");
    let serialized = report.to_string();
    for marker in [
        "TRANSCRIPT_SECRET_MARKER",
        "SECRET_PATH_MARKER",
        "UNKNOWN_SECRET_MARKER",
        "UNKNOWN_SESSION_MARKER",
        "UNKNOWN_DICTATION_MARKER",
        "UNKNOWN_TRANSCRIPT_MARKER",
        "UNKNOWN_PATH_MARKER",
    ] {
        assert!(!serialized.contains(marker), "report leaked {marker}");
    }
}

fn pianissimo_phase(
    app_session: &str,
    dictation_session: &str,
    encode_ms: u64,
    decode_ms: u64,
    wait_beyond_ms: u64,
    loads: u64,
    spawns: u64,
) -> Value {
    let round_trip_ms = encode_ms + decode_ms + 25;
    let total_ms = round_trip_ms + wait_beyond_ms + 40;
    envelope(
        app_session,
        dictation_session,
        "dictation_phase_timings",
        json!({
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
            "keyUpToPasteCompletedMs": total_ms,
            "totalMs": total_ms,
            "pasteOutcome": "succeeded",
            "pianissimo": {
                "windows": 1,
                "tokens": 14,
                "preprocess_ms": 6,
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
        }),
    )
}

#[test]
fn separates_legacy_whisper_and_pianissimo_engine_groups() {
    let legacy = phase("app-a", "legacy-1", true, 120);
    let mut whisper = phase("app-a", "whisper-1", true, 130);
    whisper["data"]["engine"] = json!("whisper");
    let pianissimo = pianissimo_phase("app-a", "piani-1", 200, 50, 10, 0, 0);

    let report = summarize_rows(&[
        capture("app-a", "legacy-1", 3_000),
        legacy,
        capture("app-a", "whisper-1", 3_000),
        whisper,
        capture("app-a", "piani-1", 3_000),
        pianissimo,
    ])
    .expect("mixed engine fixture should parse");

    let groups = report["groups"].as_array().expect("groups array");
    assert_eq!(groups.len(), 3);

    let legacy_group = groups
        .iter()
        .find(|g| g["engine"].is_null())
        .expect("legacy group");
    assert!(legacy_group.get("pianissimo").is_none());

    let whisper_group = groups
        .iter()
        .find(|g| g["engine"] == "whisper")
        .expect("whisper group");
    assert!(whisper_group.get("pianissimo").is_none());

    let piani_group = groups
        .iter()
        .find(|g| g["engine"] == "pianissimo")
        .expect("pianissimo group");
    assert_eq!(piani_group["model"], "kb-whisper-base");
    assert_eq!(piani_group["language"], "sv");
    assert_eq!(piani_group["pianissimo"]["sessionsWithBreakdown"], 1);
    assert_eq!(piani_group["pianissimo"]["encodeMsMax"]["p50Ms"], 200.0);
    assert_eq!(piani_group["pianissimo"]["encodeOutliers"]["count"], 0);
    assert!(piani_group["pianissimo"]["encodeOutliers"]["medianEncodeMsMax"].is_null());
    assert!(piani_group["pianissimo"]["encodeOutliers"]["thresholdMs"].is_null());
}

#[test]
fn encode_outlier_boundaries_baseline_size_and_null_pianissimo() {
    // 2 samples: no baseline median or threshold yet.
    let mut two = Vec::new();
    for (session, enc) in [("t1", 200), ("t2", 14_000)] {
        two.push(capture("app", session, 2_000));
        two.push(pianissimo_phase("app", session, enc, 40, 5, 0, 0));
    }
    let two_report = summarize_rows(&two).expect("two-sample pianissimo report");
    let two_outliers = &two_report["groups"][0]["pianissimo"]["encodeOutliers"];
    assert_eq!(two_outliers["baselineSamples"], 2);
    assert!(two_outliers["medianEncodeMsMax"].is_null());
    assert!(two_outliers["thresholdMs"].is_null());
    assert_eq!(two_outliers["count"], 0);

    // 3 samples: baseline active, threshold = max(200 * 5, 1000) = 1000; exact 1000 is flagged.
    let mut three = Vec::new();
    for (session, enc) in [("th1", 200), ("th2", 200), ("th3", 1_000)] {
        three.push(capture("app", session, 2_000));
        three.push(pianissimo_phase("app", session, enc, 40, 5, 0, 0));
    }
    let three_report = summarize_rows(&three).expect("three-sample boundary report");
    let three_outliers = &three_report["groups"][0]["pianissimo"]["encodeOutliers"];
    assert_eq!(three_outliers["baselineSamples"], 3);
    assert_eq!(three_outliers["medianEncodeMsMax"], 200.0);
    assert_eq!(three_outliers["thresholdMs"], 1_000.0);
    assert_eq!(three_outliers["count"], 1);
    assert_eq!(three_outliers["sessions"][0]["encodeMsMax"], 1_000.0);

    // Exact 5x median boundary above the 1000 ms floor: 1499 is not flagged, 1500 is.
    let mut five_x = Vec::new();
    for (session, enc) in [
        ("f1", 300),
        ("f2", 300),
        ("f3", 300),
        ("f4", 1_499),
        ("f5", 1_500),
    ] {
        five_x.push(capture("app", session, 2_000));
        five_x.push(pianissimo_phase("app", session, enc, 40, 5, 0, 0));
    }
    let five_x_report = summarize_rows(&five_x).expect("5x boundary report");
    let five_x_outliers = &five_x_report["groups"][0]["pianissimo"]["encodeOutliers"];
    assert_eq!(five_x_outliers["medianEncodeMsMax"], 300.0);
    assert_eq!(five_x_outliers["thresholdMs"], 1_500.0);
    assert_eq!(five_x_outliers["count"], 1);
    assert_eq!(five_x_outliers["sessions"][0]["encodeMsMax"], 1_500.0);

    // `"pianissimo": null` is tolerated and counted as missing breakdown.
    let mut null_breakdown = pianissimo_phase("app", "np1", 200, 40, 5, 0, 0);
    null_breakdown["data"]["pianissimo"] = Value::Null;
    let null_report =
        summarize_rows(&[capture("app", "np1", 2_000), null_breakdown]).expect("null pianissimo");
    let p = &null_report["groups"][0]["pianissimo"];
    assert_eq!(p["sessionsWithBreakdown"], 0);
    assert_eq!(p["encodeMsMax"]["missingCount"], 1);
    assert_eq!(p["encodeMsMax"]["nullCount"], 0);
    assert!(p["encodeOutliers"]["medianEncodeMsMax"].is_null());
    assert!(p["encodeOutliers"]["thresholdMs"].is_null());
}

#[test]
fn summarizes_pianissimo_breakdown_and_flags_encode_outliers_order_invariantly() {
    let mut rows = Vec::new();
    let samples = [
        ("n1", 180, 45, 8, 0, 0),
        ("n2", 190, 50, 9, 0, 0),
        ("n3", 200, 52, 10, 0, 0),
        ("n4", 210, 48, 11, 0, 0),
        ("n5", 220, 55, 12, 0, 0),
        ("out1", 11_000, 60, 15, 1, 0),
        ("out2", 17_000, 65, 20, 0, 1),
    ];
    for (session, enc, dec, wait, loads, spawns) in samples {
        rows.push(capture("SECRET_APP", session, 4_000));
        rows.push(pianissimo_phase(
            "SECRET_APP",
            session,
            enc,
            dec,
            wait,
            loads,
            spawns,
        ));
    }

    let forward = summarize_rows(&rows).expect("forward pianissimo fixture");
    let reverse_rows: Vec<_> = rows.into_iter().rev().collect();
    let reverse = summarize_rows(&reverse_rows).expect("reverse pianissimo fixture");
    assert_eq!(forward, reverse, "report must be order invariant");
    assert!(
        !forward.to_string().contains("SECRET_APP"),
        "must not leak appSession"
    );
    assert!(
        !forward.to_string().contains("out1") && !forward.to_string().contains("out2"),
        "must not leak dictationSession"
    );

    let group = &forward["groups"][0];
    let p = &group["pianissimo"];
    assert_eq!(p["sessionsWithBreakdown"], 7);
    assert_eq!(p["windows"]["sum"], 7);
    assert_eq!(p["windows"]["max"], 1);
    assert_eq!(p["tokens"]["sum"], 98);
    assert_eq!(p["encodeMsMax"]["p50Ms"], 210.0);
    assert_eq!(p["encodeMsMax"]["p95Ms"], 17_000.0);
    assert_eq!(p["encodeMsSum"]["p50Ms"], 210.0);
    assert_eq!(p["decodeMsMax"]["p50Ms"], 52.0);
    assert_eq!(p["roundTripMsMax"]["p50Ms"], 283.0);
    assert_eq!(p["waitBeyondLongestWindowMs"]["p50Ms"], 11.0);
    assert_eq!(p["waitBeyondLongestWindowMs"]["p95Ms"], 20.0);
    assert_eq!(p["loadCountDelta"]["sum"], 1);
    assert_eq!(p["loadCountDelta"]["max"], 1);
    assert_eq!(p["loadCountDelta"]["nonzeroCount"], 1);
    assert_eq!(p["spawnCountDelta"]["sum"], 1);
    assert_eq!(p["spawnCountDelta"]["max"], 1);
    assert_eq!(p["spawnCountDelta"]["nonzeroCount"], 1);

    let outliers = &p["encodeOutliers"];
    assert_eq!(outliers["baselineSamples"], 7);
    assert_eq!(outliers["medianEncodeMsMax"], 210.0);
    assert_eq!(outliers["thresholdMs"], 1050.0);
    assert_eq!(outliers["count"], 2);
    let flagged = outliers["sessions"].as_array().expect("outliers array");
    assert_eq!(flagged[0]["encodeMsMax"], 17_000.0);
    assert_eq!(flagged[0]["spawnCountDelta"], 1);
    assert_eq!(flagged[0]["loadCountDelta"], 0);
    assert_eq!(flagged[0]["deltaFromMedianMs"], 16_790.0);
    assert_eq!(flagged[1]["encodeMsMax"], 11_000.0);
    assert_eq!(flagged[1]["loadCountDelta"], 1);
    assert_eq!(flagged[1]["spawnCountDelta"], 0);
    assert_eq!(flagged[1]["deltaFromMedianMs"], 10_790.0);
}

#[test]
fn avoids_false_positive_outliers_and_handles_zero_median() {
    // Moderate jitter and fast clips must not flag outliers.
    let mut normal = Vec::new();
    for (idx, enc) in [180, 190, 200, 210, 220, 350].into_iter().enumerate() {
        let s = format!("norm-{idx}");
        normal.push(capture("app", &s, 2_000));
        normal.push(pianissimo_phase("app", &s, enc, 40, 5, 0, 0));
    }
    let report = summarize_rows(&normal).expect("normal jitter report");
    assert_eq!(
        report["groups"][0]["pianissimo"]["encodeOutliers"]["count"],
        0
    );

    let mut fast = Vec::new();
    for (idx, enc) in [20, 22, 25, 120].into_iter().enumerate() {
        let s = format!("fast-{idx}");
        fast.push(capture("app", &s, 2_000));
        fast.push(pianissimo_phase("app", &s, enc, 10, 2, 0, 0));
    }
    let fast_report = summarize_rows(&fast).expect("fast clip report");
    assert_eq!(
        fast_report["groups"][0]["pianissimo"]["encodeOutliers"]["count"],
        0
    );

    // Zero median must not divide by zero or produce NaN.
    let mut zero_median = Vec::new();
    for (idx, enc) in [0, 0, 0, 12_000].into_iter().enumerate() {
        let s = format!("zero-{idx}");
        zero_median.push(capture("app", &s, 2_000));
        zero_median.push(pianissimo_phase("app", &s, enc, 10, 2, 0, 0));
    }
    let zero_report = summarize_rows(&zero_median).expect("zero median report");
    let outliers = &zero_report["groups"][0]["pianissimo"]["encodeOutliers"];
    assert_eq!(outliers["count"], 1);
    assert!(outliers["sessions"][0]["ratioToMedian"].is_null());
    assert_eq!(outliers["sessions"][0]["deltaFromMedianMs"], 12_000.0);
}

#[test]
fn rejects_invalid_engine_and_pianissimo_fields_without_echoing_and_ignores_unknowns() {
    let mut bad_engine = pianissimo_phase("app", "e1", 200, 40, 5, 0, 0);
    bad_engine["data"]["engine"] = json!("SECRET_ENGINE");
    let err = summarize_rows(&[bad_engine]).expect_err("invalid engine must fail");
    assert!(err.contains("engine"));
    assert!(!err.contains("SECRET_ENGINE"));

    let mut bad_shape = pianissimo_phase("app", "e2", 200, 40, 5, 0, 0);
    bad_shape["data"]["pianissimo"] = json!(["SECRET_ELEMENT"]);
    let err = summarize_rows(&[bad_shape]).expect_err("non-object pianissimo must fail");
    assert!(err.contains("pianissimo"));
    assert!(!err.contains("SECRET_ELEMENT"));

    let mut bad_count = pianissimo_phase("app", "e3", 200, 40, 5, 0, 0);
    bad_count["data"]["pianissimo"]["load_count_delta"] = json!(1.5);
    let err = summarize_rows(&[bad_count]).expect_err("float count must fail");
    assert!(err.contains("load_count_delta"));
    assert!(!err.contains("1.5"));

    let mut bad_dur = pianissimo_phase("app", "e4", 200, 40, 5, 0, 0);
    bad_dur["data"]["pianissimo"]["encode_ms_max"] = json!(-1);
    let err = summarize_rows(&[bad_dur]).expect_err("negative duration must fail");
    assert!(err.contains("encode_ms_max"));

    let mut with_unknown = pianissimo_phase("app", "ok", 200, 40, 5, 0, 0);
    with_unknown["data"]["pianissimo"]["secretNote"] = json!("PIANISSIMO_SECRET_NOTE");
    with_unknown["data"]["pianissimo"]["decode_ms_sum"] = Value::Null;
    with_unknown["data"]["pianissimo"]
        .as_object_mut()
        .expect("pianissimo object")
        .remove("spawn_count_delta");
    let report = summarize_rows(&[with_unknown]).expect("unknown field should be ignored");
    assert!(!report.to_string().contains("PIANISSIMO_SECRET_NOTE"));
    assert_eq!(
        report["groups"][0]["pianissimo"]["decodeMsSum"]["nullCount"],
        1
    );
    assert_eq!(
        report["groups"][0]["pianissimo"]["spawnCountDelta"]["missingCount"],
        1
    );
}
