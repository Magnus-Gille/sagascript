//! Keeps a dictation recording when its microphone changes under it.
//!
//! A stream is opened at one rate, and `cpal` says nothing when the system
//! default input is switched, or the default device is removed (headphones put
//! back in their case). The capture thread therefore watches the input while it
//! records. On a change it closes the stream, keeps what was recorded as a
//! [`Segment`] with the rate it was recorded at, and opens the input that is
//! now current. Each segment is resampled on its own when the capture stops.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{info, warn};

use super::resample::{resample_to_16khz, TARGET_SAMPLE_RATE};
use crate::error::DictationError;
use crate::recording::capture::mic::DeviceWatch;
use crate::sync::lock_or_recover;

const SAMPLES_LOCK: &str = "audio.capture.segments";
const BUFFER_LOCK: &str = "audio.capture.buffer";
const ERROR_LOCK: &str = "audio.capture.stream_error";

/// How often the input is looked at. A change must be seen twice in a row.
pub(crate) const INPUT_POLL: Duration = Duration::from_millis(150);
/// A device that keeps changing is not reopened for ever.
/// How long a stream that has not delivered is left unprobed. After that a
/// stream that never delivers (its device removed or the default switched while
/// it started) is probed like any other, so it can be reopened.
pub(crate) const STARTUP_GRACE: Duration = Duration::from_secs(2);
/// How long after its first callback an input may deliver nothing but digital
/// silence before it is called ready anyway (one logged headset was silent for
/// over half a second after calling back). A Bluetooth headset switching
/// profile calls back at once with all-zero buffers, and speech then is lost;
/// a microphone that is silent for good (muted, or a noise-gated interface)
/// must not hold the hotkey for ever.
pub(crate) const SIGNAL_WAIT: Duration = Duration::from_millis(700);
/// The smallest peak that counts as a live microphone: anything but the exact
/// zeros a starting headset delivers (about -120 dBFS; one 16-bit step is -90).
pub(crate) const SIGNAL_FLOOR: f32 = 1e-6;
/// Consecutive callbacks above the floor before the input counts as live, so a
/// single click while the headset switches profile does not.
const SIGNAL_RUN: u32 = 2;

/// The waits `record` works to.
#[derive(Clone, Copy)]
pub(crate) struct Timing {
    /// How often the input is looked at.
    pub(crate) poll: Duration,
    /// How long a stream that has not delivered is left unprobed.
    pub(crate) grace: Duration,
    /// How long after its first callback an input may stay silent and still be ready.
    pub(crate) signal_wait: Duration,
}

impl Timing {
    pub(crate) const LIVE: Timing = Timing {
        poll: INPUT_POLL,
        grace: STARTUP_GRACE,
        signal_wait: SIGNAL_WAIT,
    };
}
const MAX_REOPENS: u32 = 8;
/// Failed opens in a row before giving up (3 s: a new default takes a moment).
const MAX_FAILED_OPENS: u32 = 20;
/// More audio than this beyond what the elapsed time holds is not jitter.
const EXCESS_TOLERANCE: Duration = Duration::from_millis(100);
const NEVER: u64 = u64::MAX;

/// Mono samples at the rate they were recorded at.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Segment {
    pub(crate) samples: Vec<f32>,
    pub(crate) rate: u32,
}

/// What a stream's callbacks report about it.
pub(crate) struct StreamHealth {
    origin: Instant,
    first_us: AtomicU64,
    signal_us: AtomicU64,
    live_run: AtomicU32,
    last_us: AtomicU64,
    error: Mutex<Option<String>>,
}

impl StreamHealth {
    pub(crate) fn new() -> Self {
        Self {
            origin: Instant::now(),
            first_us: AtomicU64::new(NEVER),
            signal_us: AtomicU64::new(NEVER),
            live_run: AtomicU32::new(0),
            last_us: AtomicU64::new(NEVER),
            error: Mutex::new(None),
        }
    }

    fn heard_at(&self, at: Duration) {
        let at = u64::try_from(at.as_micros()).unwrap_or(NEVER - 1);
        let _ = self
            .first_us
            .compare_exchange(NEVER, at, Ordering::SeqCst, Ordering::SeqCst);
        self.last_us.store(at, Ordering::SeqCst);
    }

    /// Like `heard`, for a callback whose largest sample is `peak`.
    pub(crate) fn heard_peak(&self, peak: f32) {
        let at = self.origin.elapsed();
        self.heard_at(at);
        if peak < SIGNAL_FLOOR {
            self.live_run.store(0, Ordering::SeqCst);
            return;
        }
        if self.live_run.fetch_add(1, Ordering::SeqCst) + 1 >= SIGNAL_RUN {
            let at = u64::try_from(at.as_micros()).unwrap_or(NEVER - 1);
            let _ = self
                .signal_us
                .compare_exchange(NEVER, at, Ordering::SeqCst, Ordering::SeqCst);
        }
    }

    #[cfg(test)]
    fn signal_at(&self, at: Duration) {
        self.heard_at(at);
        let at = u64::try_from(at.as_micros()).unwrap_or(NEVER - 1);
        let _ = self
            .signal_us
            .compare_exchange(NEVER, at, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// Whether the stream has delivered anything but digital silence yet.
    pub(crate) fn has_signal(&self) -> bool {
        self.signal_us.load(Ordering::SeqCst) != NEVER
    }

    /// How long ago the stream first called back.
    pub(crate) fn since_first_heard(&self) -> Option<Duration> {
        let first = self.first_us.load(Ordering::SeqCst);
        (first != NEVER).then(|| {
            self.origin
                .elapsed()
                .saturating_sub(Duration::from_micros(first))
        })
    }

    /// Whether the stream has delivered any audio yet.
    #[cfg(test)]
    pub(crate) fn has_heard(&self) -> bool {
        self.first_us.load(Ordering::SeqCst) != NEVER
    }

    pub(crate) fn fail(&self, message: String) {
        lock_or_recover(&self.error, ERROR_LOCK).get_or_insert(message);
    }

    fn failure(&self) -> Option<String> {
        lock_or_recover(&self.error, ERROR_LOCK).clone()
    }

    /// Time from the first callback to the last one.
    fn span(&self) -> Duration {
        let first = self.first_us.load(Ordering::SeqCst);
        let last = self.last_us.load(Ordering::SeqCst);
        if first == NEVER {
            return Duration::ZERO;
        }
        Duration::from_micros(last.saturating_sub(first))
    }
}

/// An input that is recording into the capture buffer.
pub(crate) struct Opened {
    /// Dropping it stops the stream.
    pub(crate) stream: Box<dyn std::any::Any>,
    pub(crate) rate: u32,
    pub(crate) health: Arc<StreamHealth>,
    /// `None` for a device chosen by name, which reports its own removal.
    pub(crate) watch: Option<DeviceWatch>,
}

/// Where the capture thread gets its streams from.
pub(crate) trait Input {
    /// The stream must keep no more than `room` of audio.
    fn open(&mut self, room: Duration) -> Result<Opened, DictationError>;
    /// The rate of the input that would be opened now.
    fn current_rate(&mut self) -> Option<u32>;
}

/// Whether there are more samples than `rate` fits into the time the stream ran.
fn holds_excess(samples: usize, span: Duration, rate: u32) -> bool {
    !span.is_zero()
        && samples as f64 > f64::from(rate) * (span.as_secs_f64() + EXCESS_TOLERANCE.as_secs_f64())
}

/// How many samples at the end of a segment were in fact recorded at
/// `next_rate`. A device that is replaced under a running stream can go on
/// delivering at the replacement's rate before the change is seen; the segment
/// then holds more samples than `rate` fits into the time it ran.
fn mislabelled_tail(samples: usize, span: Duration, rate: u32, next_rate: u32) -> usize {
    if next_rate <= rate || !holds_excess(samples, span, rate) {
        return 0;
    }
    let excess = samples as f64 - f64::from(rate) * span.as_secs_f64();
    let seconds = excess / f64::from(next_rate - rate);
    ((seconds * f64::from(next_rate)) as usize).min(samples)
}

/// Stop the stream and move what it recorded into `closed`.
fn close(
    opened: Opened,
    // Asked only when the segment holds too much, to keep stopping fast.
    next_rate: impl FnOnce() -> Option<u32>,
    buffer: &Mutex<Vec<f32>>,
    closed: &Mutex<Vec<Segment>>,
) {
    let Opened {
        stream,
        rate,
        health,
        ..
    } = opened;
    drop(stream);
    let mut samples = std::mem::take(&mut *lock_or_recover(buffer, BUFFER_LOCK));
    if samples.is_empty() {
        return;
    }
    let span = health.span();
    let next_rate = if holds_excess(samples.len(), span, rate) {
        next_rate().unwrap_or(rate)
    } else {
        rate
    };
    let tail = mislabelled_tail(samples.len(), span, rate, next_rate);
    let tail = samples.split_off(samples.len() - tail);
    let mut closed = lock_or_recover(closed, SAMPLES_LOCK);
    closed.push(Segment { samples, rate });
    if !tail.is_empty() {
        warn!(
            "{} samples labelled {rate} Hz were delivered at {next_rate} Hz",
            tail.len()
        );
        closed.push(Segment {
            samples: tail,
            rate: next_rate,
        });
    }
}

/// How much audio the closed segments hold.
fn recorded(closed: &Mutex<Vec<Segment>>) -> Duration {
    let seconds = lock_or_recover(closed, SAMPLES_LOCK)
        .iter()
        .filter(|segment| segment.rate > 0)
        .map(|segment| segment.samples.len() as f64 / f64::from(segment.rate))
        .sum();
    Duration::from_secs_f64(seconds)
}

/// Records from `input` until `stopped` says so, reopening it when it changes
/// or fails. `started` is called once the first stream plays and `ready` once
/// it has delivered live signal (a slow input, such as a Bluetooth headset
/// switching profile, plays well before it delivers: speech in between is
/// lost, so callers show "recording" only at `ready`). An error is
/// returned only when there is no audio to give back. All streams together
/// keep at most `max` of audio.
#[allow(clippy::too_many_arguments)] // the callers' hooks, named at the call
pub(crate) fn record(
    input: &mut dyn Input,
    buffer: &Mutex<Vec<f32>>,
    closed: &Mutex<Vec<Segment>>,
    timing: Timing,
    max: Duration,
    started: impl FnOnce(),
    ready: impl FnOnce(),
    mut stopped: impl FnMut() -> bool,
) -> Result<(), DictationError> {
    let Timing {
        poll,
        grace,
        signal_wait,
    } = timing;
    let mut current = Some(input.open(max)?);
    started();
    let mut ready = Some(ready);
    let mut failure = None;
    let mut reopens = 0;
    let mut failed_opens = 0;
    let mut looked = Instant::now();
    let mut opened_at = Instant::now();

    while !stopped() {
        if ready.is_some()
            && current.as_ref().is_some_and(|opened| {
                opened.health.has_signal()
                    || opened
                        .health
                        .since_first_heard()
                        .is_some_and(|since| since >= signal_wait)
            })
        {
            if let Some(ready) = ready.take() {
                ready();
            }
        }
        let broken = current
            .as_ref()
            .and_then(|opened| opened.health.failure())
            .map(|message| {
                DictationError::AudioCaptureError(format!("Audio stream error: {message}"))
            });
        // A stream that is still starting is left alone for `grace`: the
        // probes compete with the device for CoreAudio.
        let settled = current
            .as_ref()
            .is_none_or(|opened| opened.health.has_signal() || opened_at.elapsed() >= grace);
        let due = settled && looked.elapsed() >= poll;
        if broken.is_none() && !due {
            continue;
        }
        looked = Instant::now();
        let changed = broken.is_some()
            || current
                .as_mut()
                .and_then(|opened| opened.watch.as_mut())
                .is_some_and(|watch| watch.check().is_some());
        if let Some(error) = broken {
            warn!("{error}; reopening the input");
            failure = Some(error);
        }
        if changed {
            if let Some(opened) = current.take() {
                info!("Audio input changed during capture");
                close(opened, || input.current_rate(), buffer, closed);
            }
        }
        if current.is_none() && reopens < MAX_REOPENS && failed_opens < MAX_FAILED_OPENS {
            // Opening a device can take a second; do not make a stop wait for it.
            if stopped() {
                break;
            }
            let room = max.saturating_sub(recorded(closed));
            if room.is_zero() {
                continue;
            }
            match input.open(room) {
                Ok(opened) => {
                    reopens += 1;
                    failed_opens = 0;
                    opened_at = Instant::now();
                    current = Some(opened);
                }
                // Tried again at the next poll: a new default can take a moment.
                Err(error) => {
                    failed_opens += 1;
                    if failed_opens == 1 || failed_opens == MAX_FAILED_OPENS {
                        warn!("Could not reopen the audio input ({failed_opens}): {error}");
                    }
                    failure.get_or_insert(error);
                }
            }
        }
    }

    if let Some(opened) = current.take() {
        if let Some(message) = opened.health.failure() {
            failure = Some(DictationError::AudioCaptureError(format!(
                "Audio stream error: {message}"
            )));
        }
        close(opened, || input.current_rate(), buffer, closed);
    }
    match failure {
        Some(error) if lock_or_recover(closed, SAMPLES_LOCK).is_empty() => Err(error),
        _ => Ok(()),
    }
}

/// Resample every segment to 16 kHz and join them, at most `max_seconds` long.
pub(crate) fn assemble(segments: Vec<Segment>, max_seconds: usize) -> Result<Vec<f32>, String> {
    let max = max_seconds.saturating_mul(TARGET_SAMPLE_RATE as usize);
    let mut out = Vec::new();
    for segment in segments {
        // An unknown rate is passed on as it is.
        let samples = if segment.samples.is_empty() || segment.rate == 0 {
            segment.samples
        } else {
            resample_to_16khz(segment.samples, segment.rate)?
        };
        if out.is_empty() {
            out = samples;
        } else {
            out.extend_from_slice(&samples);
        }
    }
    out.truncate(max);
    Ok(out)
}

#[cfg(test)]
mod tests;
