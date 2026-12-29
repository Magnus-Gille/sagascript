use std::fmt::Write;

use super::pianissimo::{CountStats, EncodeOutlierReport, PianissimoGroupStats};
use super::{Group, LengthBucket, MetricStats, Report};

pub(crate) struct BudgetSummary {
    pub(crate) length: LengthBucket,
    pub(crate) threshold: f64,
    pub(crate) min_samples: usize,
    pub(crate) passed: bool,
    pub(crate) excluded_warm: usize,
    pub(crate) excluded_debug: usize,
}

pub(crate) fn format_human_report(report: &Report, budget: Option<&BudgetSummary>) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Latency report (schema v{}, boundary: {})",
        report.schema_version, report.metric_boundary
    );
    let _ = writeln!(
        out,
        "Input records: {} | Phase records: {} | Captures without phases: {}",
        report.input_records, report.phase_records, report.capture_without_phases
    );

    if report.groups.is_empty() {
        let _ = writeln!(out, "\nNo dictation_phase_timings groups found.");
    } else {
        for group in &report.groups {
            let _ = writeln!(out);
            write_group(&mut out, group);
        }
    }

    if let Some(budget) = budget {
        let _ = writeln!(
            out,
            "\nBudget ({}, max warm p95={}, min_samples={}): {} (excluded warm={}, excluded debug={})",
            bucket_label(budget.length),
            fmt_ms(budget.threshold),
            budget.min_samples,
            if budget.passed { "PASS" } else { "FAIL" },
            budget.excluded_warm,
            budget.excluded_debug
        );
    }

    out
}

fn write_group(out: &mut String, group: &Group) {
    let _ = writeln!(
        out,
        "Group: engine={} model={} language={} profile={} warm={} beam={} fallback={} vad={} outcome={} paste={} length={} (n={})",
        group.engine.as_deref().unwrap_or("legacy"),
        group.model.as_deref().unwrap_or("none"),
        group.language.as_deref().unwrap_or("none"),
        group.build_profile.as_deref().unwrap_or("unknown"),
        fmt_opt_bool(group.model_was_warm),
        group
            .beam_size
            .map_or_else(|| "none".to_string(), |v| v.to_string()),
        fmt_opt_bool(group.temperature_fallback),
        fmt_opt_bool(group.vad_enabled),
        group.outcome,
        group.paste_outcome.as_deref().unwrap_or("none"),
        bucket_label(group.length_bucket),
        group.samples,
    );

    write_metric_line(
        out,
        "keyUpToCaptureStoppedMs",
        &group.phases.key_up_to_capture_stopped_ms,
    );
    write_metric_line(out, "modelLoadMs", &group.phases.model_load_ms);
    write_metric_line(
        out,
        "keyUpToModelReadyMs",
        &group.phases.key_up_to_model_ready_ms,
    );
    write_metric_line(out, "whisperMs", &group.phases.whisper_ms);
    write_metric_line(
        out,
        "keyUpToWhisperCompleteMs",
        &group.phases.key_up_to_whisper_complete_ms,
    );
    write_metric_line(
        out,
        "keyUpToPasteCompletedMs",
        &group.phases.key_up_to_paste_completed_ms,
    );
    write_metric_line(out, "totalMs", &group.phases.total_ms);

    if let Some(pianissimo) = &group.pianissimo {
        write_pianissimo_section(out, pianissimo, group.samples);
    }
}

fn write_pianissimo_section(out: &mut String, stats: &PianissimoGroupStats, total_samples: usize) {
    let _ = writeln!(
        out,
        "  pianissimo (with breakdown: {}/{total_samples}):",
        stats.sessions_with_breakdown
    );
    let _ = writeln!(
        out,
        "    encode_ms: sum {} | max {}",
        fmt_metric_inline(&stats.encode_ms_sum),
        fmt_metric_inline(&stats.encode_ms_max)
    );
    let _ = writeln!(
        out,
        "    decode_ms: sum {} | max {}",
        fmt_metric_inline(&stats.decode_ms_sum),
        fmt_metric_inline(&stats.decode_ms_max)
    );
    let _ = writeln!(
        out,
        "    round_trip_ms: sum {} | max {}",
        fmt_metric_inline(&stats.round_trip_ms_sum),
        fmt_metric_inline(&stats.round_trip_ms_max)
    );
    let _ = writeln!(
        out,
        "    wait_beyond_longest_window_ms: {}",
        fmt_metric_inline(&stats.wait_beyond_longest_window_ms)
    );
    let _ = writeln!(
        out,
        "    preprocess_ms: {}",
        fmt_metric_inline(&stats.preprocess_ms)
    );
    let _ = writeln!(
        out,
        "    windows: {} | tokens: {}",
        fmt_count_summary(&stats.windows),
        fmt_count_summary(&stats.tokens)
    );
    let _ = writeln!(
        out,
        "    load_count_delta: {} nonzero={}/{}",
        fmt_count_summary(&stats.load_count_delta),
        stats.load_count_delta.nonzero_count,
        stats.load_count_delta.numeric_count
    );
    let _ = writeln!(
        out,
        "    spawn_count_delta: {} nonzero={}/{}",
        fmt_count_summary(&stats.spawn_count_delta),
        stats.spawn_count_delta.nonzero_count,
        stats.spawn_count_delta.numeric_count
    );
    write_outliers(out, &stats.encode_outliers);
}

fn write_outliers(out: &mut String, outliers: &EncodeOutlierReport) {
    match (outliers.median_encode_ms_max, outliers.threshold_ms) {
        (Some(median), Some(threshold)) => {
            let _ = writeln!(
                out,
                "    encode outliers: {} flagged (median={}, threshold={}, >={}x median and >={})",
                outliers.count,
                fmt_ms(median),
                fmt_ms(threshold),
                outliers.median_multiplier,
                fmt_ms(outliers.min_encode_ms),
            );
            for session in &outliers.sessions {
                let ratio = session
                    .ratio_to_median
                    .map_or_else(|| "n/a".to_string(), |r| format!("{r:.1}x"));
                let _ = writeln!(
                    out,
                    "      - encode_ms_max={} ({ratio} median, +{}) decode_ms_max={} round_trip_ms_max={} wait_beyond_longest_window_ms={} total_ms={} windows={} load_count_delta={} spawn_count_delta={}",
                    fmt_ms(session.encode_ms_max),
                    fmt_ms(session.delta_from_median_ms),
                    fmt_opt_ms(session.decode_ms_max),
                    fmt_opt_ms(session.round_trip_ms_max),
                    fmt_opt_ms(session.wait_beyond_longest_window_ms),
                    fmt_opt_ms(session.total_ms),
                    fmt_opt_u64(session.windows),
                    fmt_opt_u64(session.load_count_delta),
                    fmt_opt_u64(session.spawn_count_delta),
                );
            }
        }
        _ => {
            let _ = writeln!(
                out,
                "    encode outliers: baseline too small ({}/{} samples required)",
                outliers.baseline_samples, outliers.min_baseline_samples
            );
        }
    }
}

fn write_metric_line(out: &mut String, label: &str, stats: &MetricStats) {
    let _ = writeln!(
        out,
        "  {label}: {} (n={}, null={}, missing={})",
        fmt_metric_inline(stats),
        stats.numeric_count,
        stats.null_count,
        stats.missing_count
    );
}

fn fmt_metric_inline(stats: &MetricStats) -> String {
    format!(
        "p50={} p95={}",
        fmt_opt_ms(stats.p50_ms),
        fmt_opt_ms(stats.p95_ms)
    )
}

fn fmt_count_summary(stats: &CountStats) -> String {
    format!("sum={} max={}", stats.sum, fmt_opt_u64(stats.max))
}

fn fmt_ms(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}ms")
    } else {
        format!("{value:.1}ms")
    }
}

fn fmt_opt_ms(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".to_string(), fmt_ms)
}

fn fmt_opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "n/a".to_string(), |v| v.to_string())
}

fn fmt_opt_bool(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "true",
        Some(false) => "false",
        None => "none",
    }
}

fn bucket_label(bucket: LengthBucket) -> &'static str {
    match bucket {
        LengthBucket::Short => "short",
        LengthBucket::Medium => "medium",
        LengthBucket::Long => "long",
        LengthBucket::Unknown => "unknown",
    }
}
