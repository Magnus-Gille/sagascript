use serde::Serialize;
use serde_json::{Map, Value};

use super::percentile::percentile_ms;
use super::{MetricAccumulator, MetricStats, MetricValue};

/// Minimum number of numeric `encode_ms_max` samples in a group before outlier
/// detection computes a baseline median.
pub(crate) const MIN_OUTLIER_BASELINE_SAMPLES: usize = 3;

/// Minimum `encode_ms_max` in milliseconds for a session to be flagged as an
/// encode outlier, suppressing noise on very short clips.
pub(crate) const ENCODE_OUTLIER_MIN_MS: f64 = 1_000.0;

/// Multiplier over the group median `encode_ms_max` above which a session is
/// flagged as an encode outlier (e.g. a Neural Engine recompile).
pub(crate) const ENCODE_OUTLIER_MEDIAN_MULTIPLIER: f64 = 5.0;

const DURATION_FIELDS: [PianissimoDurationField; 8] = [
    PianissimoDurationField::PreprocessMs,
    PianissimoDurationField::EncodeMsSum,
    PianissimoDurationField::EncodeMsMax,
    PianissimoDurationField::DecodeMsSum,
    PianissimoDurationField::DecodeMsMax,
    PianissimoDurationField::RoundTripMsSum,
    PianissimoDurationField::RoundTripMsMax,
    PianissimoDurationField::WaitBeyondLongestWindowMs,
];

const COUNT_FIELDS: [PianissimoCountField; 4] = [
    PianissimoCountField::Windows,
    PianissimoCountField::Tokens,
    PianissimoCountField::LoadCountDelta,
    PianissimoCountField::SpawnCountDelta,
];

#[derive(Debug, Clone, Copy)]
enum PianissimoDurationField {
    PreprocessMs,
    EncodeMsSum,
    EncodeMsMax,
    DecodeMsSum,
    DecodeMsMax,
    RoundTripMsSum,
    RoundTripMsMax,
    WaitBeyondLongestWindowMs,
}

impl PianissimoDurationField {
    const fn key(self) -> &'static str {
        match self {
            Self::PreprocessMs => "preprocess_ms",
            Self::EncodeMsSum => "encode_ms_sum",
            Self::EncodeMsMax => "encode_ms_max",
            Self::DecodeMsSum => "decode_ms_sum",
            Self::DecodeMsMax => "decode_ms_max",
            Self::RoundTripMsSum => "round_trip_ms_sum",
            Self::RoundTripMsMax => "round_trip_ms_max",
            Self::WaitBeyondLongestWindowMs => "wait_beyond_longest_window_ms",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum PianissimoCountField {
    Windows,
    Tokens,
    LoadCountDelta,
    SpawnCountDelta,
}

impl PianissimoCountField {
    const fn key(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Tokens => "tokens",
            Self::LoadCountDelta => "load_count_delta",
            Self::SpawnCountDelta => "spawn_count_delta",
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct CountStats {
    pub count: usize,
    #[serde(rename = "numericCount")]
    pub numeric_count: usize,
    #[serde(rename = "nullCount")]
    pub null_count: usize,
    #[serde(rename = "missingCount")]
    pub missing_count: usize,
    pub sum: u64,
    pub max: Option<u64>,
    #[serde(rename = "nonzeroCount")]
    pub nonzero_count: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PianissimoGroupStats {
    #[serde(rename = "sessionsWithBreakdown")]
    pub sessions_with_breakdown: usize,
    pub windows: CountStats,
    pub tokens: CountStats,
    #[serde(rename = "preprocessMs")]
    pub preprocess_ms: MetricStats,
    #[serde(rename = "encodeMsSum")]
    pub encode_ms_sum: MetricStats,
    #[serde(rename = "encodeMsMax")]
    pub encode_ms_max: MetricStats,
    #[serde(rename = "decodeMsSum")]
    pub decode_ms_sum: MetricStats,
    #[serde(rename = "decodeMsMax")]
    pub decode_ms_max: MetricStats,
    #[serde(rename = "roundTripMsSum")]
    pub round_trip_ms_sum: MetricStats,
    #[serde(rename = "roundTripMsMax")]
    pub round_trip_ms_max: MetricStats,
    #[serde(rename = "waitBeyondLongestWindowMs")]
    pub wait_beyond_longest_window_ms: MetricStats,
    #[serde(rename = "loadCountDelta")]
    pub load_count_delta: CountStats,
    #[serde(rename = "spawnCountDelta")]
    pub spawn_count_delta: CountStats,
    #[serde(rename = "encodeOutliers")]
    pub encode_outliers: EncodeOutlierReport,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct EncodeOutlierReport {
    #[serde(rename = "baselineSamples")]
    pub baseline_samples: usize,
    #[serde(rename = "medianEncodeMsMax")]
    pub median_encode_ms_max: Option<f64>,
    #[serde(rename = "thresholdMs")]
    pub threshold_ms: Option<f64>,
    #[serde(rename = "medianMultiplier")]
    pub median_multiplier: f64,
    #[serde(rename = "minEncodeMs")]
    pub min_encode_ms: f64,
    #[serde(rename = "minBaselineSamples")]
    pub min_baseline_samples: usize,
    pub count: usize,
    pub sessions: Vec<EncodeOutlier>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct EncodeOutlier {
    #[serde(rename = "encodeMsMax")]
    pub encode_ms_max: f64,
    #[serde(rename = "encodeMsSum")]
    pub encode_ms_sum: Option<f64>,
    #[serde(rename = "decodeMsMax")]
    pub decode_ms_max: Option<f64>,
    #[serde(rename = "roundTripMsMax")]
    pub round_trip_ms_max: Option<f64>,
    #[serde(rename = "waitBeyondLongestWindowMs")]
    pub wait_beyond_longest_window_ms: Option<f64>,
    #[serde(rename = "totalMs")]
    pub total_ms: Option<f64>,
    pub windows: Option<u64>,
    #[serde(rename = "loadCountDelta")]
    pub load_count_delta: Option<u64>,
    #[serde(rename = "spawnCountDelta")]
    pub spawn_count_delta: Option<u64>,
    #[serde(rename = "ratioToMedian")]
    pub ratio_to_median: Option<f64>,
    #[serde(rename = "deltaFromMedianMs")]
    pub delta_from_median_ms: f64,
}

#[derive(Debug, Clone)]
pub(crate) enum CountValue {
    Missing,
    Null,
    Numeric(u64),
}

impl CountValue {
    fn as_numeric(&self) -> Option<u64> {
        match self {
            Self::Numeric(value) => Some(*value),
            Self::Missing | Self::Null => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PianissimoSample {
    durations: [MetricValue; 8],
    counts: [CountValue; 4],
}

impl PianissimoSample {
    fn missing() -> Self {
        Self {
            durations: [
                MetricValue::Missing,
                MetricValue::Missing,
                MetricValue::Missing,
                MetricValue::Missing,
                MetricValue::Missing,
                MetricValue::Missing,
                MetricValue::Missing,
                MetricValue::Missing,
            ],
            counts: [
                CountValue::Missing,
                CountValue::Missing,
                CountValue::Missing,
                CountValue::Missing,
            ],
        }
    }
}

#[derive(Debug, Clone)]
struct OutlierCandidate {
    encode_ms_max: f64,
    encode_ms_sum: Option<f64>,
    decode_ms_max: Option<f64>,
    round_trip_ms_max: Option<f64>,
    wait_beyond_longest_window_ms: Option<f64>,
    total_ms: Option<f64>,
    windows: Option<u64>,
    load_count_delta: Option<u64>,
    spawn_count_delta: Option<u64>,
}

#[derive(Debug, Default)]
struct CountAccumulator {
    count: usize,
    numeric_count: usize,
    null_count: usize,
    missing_count: usize,
    sum: u64,
    max: Option<u64>,
    nonzero_count: usize,
}

impl CountAccumulator {
    fn add(&mut self, value: &CountValue) {
        self.count += 1;
        match value {
            CountValue::Missing => self.missing_count += 1,
            CountValue::Null => self.null_count += 1,
            CountValue::Numeric(value) => {
                self.numeric_count += 1;
                self.sum = self.sum.saturating_add(*value);
                self.max = Some(self.max.map_or(*value, |current| current.max(*value)));
                if *value > 0 {
                    self.nonzero_count += 1;
                }
            }
        }
    }

    fn finish(self) -> CountStats {
        CountStats {
            count: self.count,
            numeric_count: self.numeric_count,
            null_count: self.null_count,
            missing_count: self.missing_count,
            sum: self.sum,
            max: self.max,
            nonzero_count: self.nonzero_count,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct PianissimoAccumulator {
    sessions_with_breakdown: usize,
    durations: [MetricAccumulator; 8],
    counts: [CountAccumulator; 4],
    candidates: Vec<OutlierCandidate>,
}

impl PianissimoAccumulator {
    pub(crate) fn add(&mut self, sample: Option<&PianissimoSample>, total_ms: Option<f64>) {
        if let Some(sample) = sample {
            self.sessions_with_breakdown += 1;
            for (index, value) in sample.durations.iter().enumerate() {
                self.durations[index].add(value);
            }
            for (index, value) in sample.counts.iter().enumerate() {
                self.counts[index].add(value);
            }
            if let MetricValue::Numeric(encode_ms_max) = sample.durations[2] {
                self.candidates.push(OutlierCandidate {
                    encode_ms_max,
                    encode_ms_sum: metric_numeric(&sample.durations[1]),
                    decode_ms_max: metric_numeric(&sample.durations[4]),
                    round_trip_ms_max: metric_numeric(&sample.durations[6]),
                    wait_beyond_longest_window_ms: metric_numeric(&sample.durations[7]),
                    total_ms,
                    windows: sample.counts[0].as_numeric(),
                    load_count_delta: sample.counts[2].as_numeric(),
                    spawn_count_delta: sample.counts[3].as_numeric(),
                });
            }
        } else {
            let missing = PianissimoSample::missing();
            for (index, value) in missing.durations.iter().enumerate() {
                self.durations[index].add(value);
            }
            for (index, value) in missing.counts.iter().enumerate() {
                self.counts[index].add(value);
            }
        }
    }

    pub(crate) fn should_emit(&self, engine: Option<&str>) -> bool {
        engine == Some("pianissimo") || self.sessions_with_breakdown > 0
    }

    pub(crate) fn finish(self) -> Result<PianissimoGroupStats, String> {
        let mut durations = self.durations.into_iter();
        let preprocess_ms = durations.next().expect("fixed duration count").finish()?;
        let encode_ms_sum = durations.next().expect("fixed duration count").finish()?;
        let encode_ms_max = durations.next().expect("fixed duration count").finish()?;
        let decode_ms_sum = durations.next().expect("fixed duration count").finish()?;
        let decode_ms_max = durations.next().expect("fixed duration count").finish()?;
        let round_trip_ms_sum = durations.next().expect("fixed duration count").finish()?;
        let round_trip_ms_max = durations.next().expect("fixed duration count").finish()?;
        let wait_beyond_longest_window_ms =
            durations.next().expect("fixed duration count").finish()?;

        let mut counts = self.counts.into_iter();
        let windows = counts.next().expect("fixed count field").finish();
        let tokens = counts.next().expect("fixed count field").finish();
        let load_count_delta = counts.next().expect("fixed count field").finish();
        let spawn_count_delta = counts.next().expect("fixed count field").finish();

        let encode_outliers = detect_encode_outliers(self.candidates)?;

        Ok(PianissimoGroupStats {
            sessions_with_breakdown: self.sessions_with_breakdown,
            windows,
            tokens,
            preprocess_ms,
            encode_ms_sum,
            encode_ms_max,
            decode_ms_sum,
            decode_ms_max,
            round_trip_ms_sum,
            round_trip_ms_max,
            wait_beyond_longest_window_ms,
            load_count_delta,
            spawn_count_delta,
            encode_outliers,
        })
    }
}

pub(crate) fn optional_engine(
    data: &Map<String, Value>,
    line: usize,
) -> Result<Option<String>, String> {
    match data.get("engine") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if matches!(value.as_str(), "whisper" | "pianissimo") => {
            Ok(Some(value.clone()))
        }
        Some(_) => Err(format!(
            "line {line}: field engine has an unsupported value"
        )),
    }
}

pub(crate) fn optional_pianissimo(
    data: &Map<String, Value>,
    line: usize,
) -> Result<Option<PianissimoSample>, String> {
    let Some(value) = data.get("pianissimo") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(map) = value.as_object() else {
        return Err(format!("line {line}: field pianissimo must be an object"));
    };

    let mut sample = PianissimoSample::missing();
    for (target, field) in sample.durations.iter_mut().zip(DURATION_FIELDS) {
        *target = parse_optional_duration(map, field.key(), line)?;
    }
    for (target, field) in sample.counts.iter_mut().zip(COUNT_FIELDS) {
        *target = parse_optional_count(map, field.key(), line)?;
    }
    Ok(Some(sample))
}

fn parse_optional_duration(
    map: &Map<String, Value>,
    field: &str,
    line: usize,
) -> Result<MetricValue, String> {
    let Some(value) = map.get(field) else {
        return Ok(MetricValue::Missing);
    };
    if value.is_null() {
        return Ok(MetricValue::Null);
    }
    let Some(number) = value.as_f64() else {
        return Err(format!(
            "line {line}: field pianissimo.{field} must be a finite non-negative number"
        ));
    };
    if !number.is_finite() || number < 0.0 {
        return Err(format!(
            "line {line}: field pianissimo.{field} must be a finite non-negative number"
        ));
    }
    Ok(MetricValue::Numeric(if number == 0.0 {
        0.0
    } else {
        number
    }))
}

fn parse_optional_count(
    map: &Map<String, Value>,
    field: &str,
    line: usize,
) -> Result<CountValue, String> {
    let Some(value) = map.get(field) else {
        return Ok(CountValue::Missing);
    };
    if value.is_null() {
        return Ok(CountValue::Null);
    }
    let Some(number) = value.as_u64() else {
        return Err(format!(
            "line {line}: field pianissimo.{field} must be a non-negative integer"
        ));
    };
    Ok(CountValue::Numeric(number))
}

fn metric_numeric(value: &MetricValue) -> Option<f64> {
    match value {
        MetricValue::Numeric(number) => Some(*number),
        MetricValue::Missing | MetricValue::Null => None,
    }
}

fn detect_encode_outliers(
    candidates: Vec<OutlierCandidate>,
) -> Result<EncodeOutlierReport, String> {
    let baseline_samples = candidates.len();
    let (median, threshold_ms) = if baseline_samples >= MIN_OUTLIER_BASELINE_SAMPLES {
        let values: Vec<f64> = candidates.iter().map(|c| c.encode_ms_max).collect();
        let median = percentile_ms(&values, 50).map_err(|_| "invalid percentile input")?;
        let threshold_ms =
            median.map(|m| (m * ENCODE_OUTLIER_MEDIAN_MULTIPLIER).max(ENCODE_OUTLIER_MIN_MS));
        (median, threshold_ms)
    } else {
        (None, None)
    };

    let mut sessions = Vec::new();
    if let (Some(median_ms), Some(threshold)) = (median, threshold_ms) {
        for candidate in candidates {
            if candidate.encode_ms_max >= threshold {
                let ratio_to_median = if median_ms > 0.0 {
                    Some(candidate.encode_ms_max / median_ms)
                } else {
                    None
                };
                sessions.push(EncodeOutlier {
                    encode_ms_max: candidate.encode_ms_max,
                    encode_ms_sum: candidate.encode_ms_sum,
                    decode_ms_max: candidate.decode_ms_max,
                    round_trip_ms_max: candidate.round_trip_ms_max,
                    wait_beyond_longest_window_ms: candidate.wait_beyond_longest_window_ms,
                    total_ms: candidate.total_ms,
                    windows: candidate.windows,
                    load_count_delta: candidate.load_count_delta,
                    spawn_count_delta: candidate.spawn_count_delta,
                    ratio_to_median,
                    delta_from_median_ms: candidate.encode_ms_max - median_ms,
                });
            }
        }
    }

    sessions.sort_by(|a, b| {
        b.encode_ms_max
            .total_cmp(&a.encode_ms_max)
            .then_with(|| cmp_opt_f64_desc(a.total_ms, b.total_ms))
            .then_with(|| cmp_opt_f64_desc(a.round_trip_ms_max, b.round_trip_ms_max))
            .then_with(|| cmp_opt_f64_desc(a.decode_ms_max, b.decode_ms_max))
            .then_with(|| {
                cmp_opt_f64_desc(
                    a.wait_beyond_longest_window_ms,
                    b.wait_beyond_longest_window_ms,
                )
            })
            .then_with(|| cmp_opt_f64_desc(a.encode_ms_sum, b.encode_ms_sum))
            .then_with(|| b.load_count_delta.cmp(&a.load_count_delta))
            .then_with(|| b.spawn_count_delta.cmp(&a.spawn_count_delta))
            .then_with(|| b.windows.cmp(&a.windows))
    });

    Ok(EncodeOutlierReport {
        baseline_samples,
        median_encode_ms_max: median,
        threshold_ms,
        median_multiplier: ENCODE_OUTLIER_MEDIAN_MULTIPLIER,
        min_encode_ms: ENCODE_OUTLIER_MIN_MS,
        min_baseline_samples: MIN_OUTLIER_BASELINE_SAMPLES,
        count: sessions.len(),
        sessions,
    })
}

fn cmp_opt_f64_desc(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(av), Some(bv)) => bv.total_cmp(&av),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}
