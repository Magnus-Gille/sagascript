use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::SampleFormat;
use tracing::{error, info, warn};

use super::follow::{self, Segment, StreamHealth};
use super::resample::TARGET_SAMPLE_RATE;
use crate::error::DictationError;
use crate::recording::capture::mic::{describe, CpalProbe, DeviceSnapshot, DeviceWatch};
use crate::sync::lock_or_recover;

/// Maximum recording length: 15 minutes. Capped in device-rate samples while
/// recording (the buffer holds raw mono at the device rate), then resampled to
/// 16 kHz on stop.
const MAX_BUFFER_SECONDS: usize = 60 * 15;
const STREAM_NOT_READY: u64 = u64::MAX;

/// Longest `start_capture` waits for the input to deliver live signal
/// before it returns. The wait ends as soon as the first audio arrives or the
/// thread fails, so a built-in microphone costs a few milliseconds. A slow
/// device (a Bluetooth headset switching profile calls back within 0.3 s but stays silent for 0.5 s or more) loses
/// whatever is said before its first audio, so the caller must not show
/// "recording" earlier; this bound only keeps a stuck device from hanging the
/// hotkey, and the stream keeps opening in the background past it.
const STARTUP_WAIT: Duration = Duration::from_millis(1500);

// Poisoned capture locks are recovered as-is (ADR 0005): each critical section
// is one push/extend/clear/take of a sample `Vec`, a `bool` store or an
// `Option` swap, so the data is valid whatever a panic interrupted, and every
// capture starts by clearing the buffer, stop signal and worker error. A panic
// here instead would kill the realtime audio callback or the next recording.
const BUFFER_LOCK: &str = "audio_capture.buffer";
const STOP_SIGNAL_LOCK: &str = "audio_capture.stop_signal";
const WORKER_ERROR_LOCK: &str = "audio_capture.worker_error";
const SEGMENTS_LOCK: &str = "audio_capture.segments";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioCaptureMetrics {
    /// Time from the capture request until `stream.play()` returns. A slow
    /// Bluetooth profile switch is visible here without recording a device
    /// name or any audio content.
    pub stream_play_return_ms: Option<u64>,
    /// Time from the capture request until the first input callback runs.
    /// This can be later than `stream_play_return_ms` when the audio backend
    /// takes time to deliver the first buffer.
    pub first_callback_ms: Option<u64>,
    /// When the input first delivered more than digital silence.
    pub first_signal_ms: Option<u64>,
    pub device_sample_rate_hz: Option<u32>,
}

/// Audio capture service using cpal
/// The cpal::Stream is !Send, so we spawn a dedicated thread to own it.
/// Communication happens through shared buffers and a stop signal.
pub struct AudioCaptureService {
    /// Raw mono samples at the device sample rate (resampled to 16 kHz on stop).
    buffer: Arc<Mutex<Vec<f32>>>,
    /// Closed streams of this capture; `buffer` belongs to the running one.
    segments: Arc<Mutex<Vec<Segment>>>,
    stop_signal: Arc<Mutex<bool>>,
    /// Device sample rate published by the capture thread once the input opens
    /// (0 until known). Read by `stop_capture` to resample the whole buffer.
    device_sample_rate: Arc<AtomicU32>,
    /// Time published by the capture thread after `stream.play()` returns.
    stream_play_return_ms: Arc<AtomicU64>,
    /// Time published by the first input callback.
    first_callback_ms: Arc<AtomicU64>,
    first_signal_ms: Arc<AtomicU64>,
    /// First initialization or stream-processing error from the capture
    /// thread for the current capture, if any.
    worker_error: Arc<Mutex<Option<DictationError>>>,
    capture_thread: Option<thread::JoinHandle<()>>,
    stop_timings: (Duration, Duration),
    /// Name of the input to open (empty = the system default), set before each capture.
    input_device: String,
}

// The `cpal::Stream` is !Send and lives on the capture thread, never in this
// struct. What the struct holds (`Arc`s of mutexes and atomics, a `JoinHandle`,
// durations) is Send + Sync by composition, so nothing is asserted by hand; this
// stops compiling here if a field ever loses either trait.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AudioCaptureService>();
};

impl Default for AudioCaptureService {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioCaptureService {
    pub fn new() -> Self {
        Self {
            buffer: Arc::new(Mutex::new(Vec::new())),
            segments: Arc::new(Mutex::new(Vec::new())),
            stop_signal: Arc::new(Mutex::new(false)),
            device_sample_rate: Arc::new(AtomicU32::new(0)),
            stream_play_return_ms: Arc::new(AtomicU64::new(STREAM_NOT_READY)),
            first_callback_ms: Arc::new(AtomicU64::new(STREAM_NOT_READY)),
            first_signal_ms: Arc::new(AtomicU64::new(STREAM_NOT_READY)),
            worker_error: Arc::new(Mutex::new(None)),
            capture_thread: None,
            stop_timings: (Duration::ZERO, Duration::ZERO),
            input_device: String::new(),
        }
    }

    /// Choose the input for the next capture by the name `sagascript devices`
    /// prints; empty = the system default. A name that is not connected falls
    /// back to the default.
    pub fn use_input_device(&mut self, name: &str) {
        self.input_device = name.trim().to_string();
    }

    /// Start capturing audio from the input chosen with `use_input_device`
    /// (the system default input when none is set)
    pub fn start_capture(&mut self) -> Result<(), DictationError> {
        let permission = super::permission::microphone_permission();
        info!(status = ?permission.status, in_app_bundle = permission.in_app_bundle, "Microphone permission preflight");
        let effective = super::permission::capture_permission_status(permission.status)?;
        info!(status = ?effective, "Microphone permission capture decision");
        self.start_capture_with_permission(effective)
    }

    fn start_capture_with_permission(
        &mut self,
        permission: super::permission::MicrophonePermissionStatus,
    ) -> Result<(), DictationError> {
        // Never enter CPAL after an explicit platform denial. This shared gate
        // covers the desktop controller and CLI record alike.
        if permission.capture_denied() {
            return Err(DictationError::MicrophonePermissionDenied);
        }
        // Clear previous buffer and stop signal
        {
            let mut buf = lock_or_recover(&self.buffer, BUFFER_LOCK);
            buf.clear();
        }
        lock_or_recover(&self.segments, SEGMENTS_LOCK).clear();
        {
            let mut stop = lock_or_recover(&self.stop_signal, STOP_SIGNAL_LOCK);
            *stop = false;
        }

        let buffer = Arc::clone(&self.buffer);
        let segments = Arc::clone(&self.segments);
        let stop_signal = Arc::clone(&self.stop_signal);
        let device_sample_rate = Arc::clone(&self.device_sample_rate);
        let stream_play_return_ms = Arc::clone(&self.stream_play_return_ms);
        let first_callback_ms = Arc::clone(&self.first_callback_ms);
        let first_signal_ms = Arc::clone(&self.first_signal_ms);
        let input_device = self.input_device.clone();
        clear_worker_error(&self.worker_error);
        let worker_error = Arc::clone(&self.worker_error);
        device_sample_rate.store(0, Ordering::SeqCst);
        stream_play_return_ms.store(STREAM_NOT_READY, Ordering::SeqCst);
        first_callback_ms.store(STREAM_NOT_READY, Ordering::SeqCst);
        first_signal_ms.store(STREAM_NOT_READY, Ordering::SeqCst);
        let capture_requested_at = Instant::now();

        // The capture thread reports on this channel once the input plays, or
        // drops its end after recording a startup error.
        let (startup_tx, startup_rx) = mpsc::channel::<()>();

        // Spawn a thread that owns the cpal::Stream
        let handle = thread::spawn(move || {
            if let Err(e) = run_capture(
                buffer,
                segments,
                stop_signal,
                device_sample_rate,
                stream_play_return_ms,
                first_callback_ms,
                first_signal_ms,
                capture_requested_at,
                &startup_tx,
                &input_device,
            ) {
                record_first_worker_error(&worker_error, e.clone());
                error!("Audio capture thread error: {e}");
            }
            // Dropped only after the error above is recorded, so a waiting
            // `start_capture` never reads the error slot too early.
            drop(startup_tx);
        });

        self.capture_thread = Some(handle);

        // Wait for the capture thread to initialize, but not a fixed time:
        // a built-in microphone is usually ready within a few milliseconds.
        let startup_wait = await_startup(&startup_rx, STARTUP_WAIT);
        info!("Audio capture startup wait: {}ms", startup_wait.as_millis());
        if startup_wait >= STARTUP_WAIT {
            warn!(
                "The input had not delivered live signal after {STARTUP_WAIT:?}; recording anyway"
            );
        }

        // Initialization failures are often known by now. Return them to the
        // caller while retaining the error for stop_capture as well.
        let startup_error = { lock_or_recover(&self.worker_error, WORKER_ERROR_LOCK).clone() };
        if let Some(error) = startup_error {
            if let Some(handle) = self.capture_thread.take() {
                let _ = handle.join();
            }
            return Err(error);
        }

        info!("Audio capture started");
        Ok(())
    }

    /// Stop capturing and return the captured 16 kHz samples.
    ///
    /// On resample failure this returns `Err` (finding 4) rather than an empty
    /// `Vec` — an empty buffer means genuine silence, so masking a device/format
    /// error as empty made a real failure indistinguishable from silence (and
    /// surfaced the misleading "No audio captured" to the user).
    pub fn stop_capture(&mut self) -> Result<Vec<f32>, DictationError> {
        let started = Instant::now();
        // Signal the capture thread to stop
        {
            let mut stop = lock_or_recover(&self.stop_signal, STOP_SIGNAL_LOCK);
            *stop = true;
        }

        // Wait for the capture thread to finish
        if let Some(handle) = self.capture_thread.take() {
            handle.thread().unpark();
            handle.join().map_err(|_| {
                DictationError::AudioCaptureError(
                    "Microphone capture thread stopped unexpectedly".into(),
                )
            })?;
        }
        self.stop_timings.0 = started.elapsed();
        let conversion_started = Instant::now();

        if let Some(error) = lock_or_recover(&self.worker_error, WORKER_ERROR_LOCK).take() {
            error!("Audio capture failed: {error}");
            return Err(error);
        }

        let mut segments = std::mem::take(&mut *lock_or_recover(&self.segments, SEGMENTS_LOCK));
        let device_rate = self.device_sample_rate.load(Ordering::SeqCst);
        let rest = std::mem::take(&mut *lock_or_recover(&self.buffer, BUFFER_LOCK));
        if !rest.is_empty() {
            segments.push(Segment {
                samples: rest,
                rate: device_rate,
            });
        }

        // Resample each stream's recording to 16 kHz in a single pass. Doing it
        // here (rather than per-callback) keeps the realtime audio thread cheap
        // and avoids the filter-restart transient that a per-callback resampler
        // injects at every chunk boundary. An empty buffer or unknown device
        // rate is genuine silence — Ok(empty); a resample failure is a real
        // error and is propagated.
        let samples = follow::assemble(segments, MAX_BUFFER_SECONDS).map_err(|e| {
            error!("Resample failed: {e}");
            DictationError::AudioCaptureError(format!("Resample failed: {e}"))
        })?;

        let duration = samples.len() as f64 / TARGET_SAMPLE_RATE as f64;
        info!(
            "Audio capture stopped: {} samples ({:.2}s) [device {} Hz]",
            samples.len(),
            duration,
            device_rate
        );

        self.stop_timings.1 = conversion_started.elapsed();

        Ok(samples)
    }

    /// Durations for the most recent successful capture stop and conversion.
    pub fn stop_timings(&self) -> (Duration, Duration) {
        self.stop_timings
    }

    pub fn metrics(&self) -> AudioCaptureMetrics {
        let stream_play_return_ms = self.stream_play_return_ms.load(Ordering::SeqCst);
        let first_callback_ms = self.first_callback_ms.load(Ordering::SeqCst);
        let first_signal_ms = self.first_signal_ms.load(Ordering::SeqCst);
        let device_sample_rate_hz = self.device_sample_rate.load(Ordering::SeqCst);
        AudioCaptureMetrics {
            stream_play_return_ms: (stream_play_return_ms != STREAM_NOT_READY)
                .then_some(stream_play_return_ms),
            first_callback_ms: (first_callback_ms != STREAM_NOT_READY).then_some(first_callback_ms),
            first_signal_ms: (first_signal_ms != STREAM_NOT_READY).then_some(first_signal_ms),
            device_sample_rate_hz: (device_sample_rate_hz != 0).then_some(device_sample_rate_hz),
        }
    }
}

/// Run audio capture on a dedicated thread (owns the !Send cpal::Stream)
#[allow(clippy::too_many_arguments)] // one shared handle per published value
fn run_capture(
    buffer: Arc<Mutex<Vec<f32>>>,
    segments: Arc<Mutex<Vec<Segment>>>,
    stop_signal: Arc<Mutex<bool>>,
    device_sample_rate_out: Arc<AtomicU32>,
    stream_play_return_ms_out: Arc<AtomicU64>,
    first_callback_ms_out: Arc<AtomicU64>,
    first_signal_ms_out: Arc<AtomicU64>,
    capture_requested_at: Instant,
    startup_done: &mpsc::Sender<()>,
    input_device: &str,
) -> Result<(), DictationError> {
    let mut input = CpalInput {
        buffer: Arc::clone(&buffer),
        device_sample_rate_out,
        first_callback_ms_out,
        first_signal_ms_out,
        capture_requested_at,
        input_device,
    };
    follow::record(
        &mut input,
        &buffer,
        &segments,
        follow::Timing::LIVE,
        Duration::from_secs(MAX_BUFFER_SECONDS as u64),
        || {
            let stream_play_return_ms = elapsed_ms(capture_requested_at);
            stream_play_return_ms_out.store(stream_play_return_ms, Ordering::SeqCst);
            info!("Audio input stream play returned after {stream_play_return_ms}ms");
        },
        || {
            info!(
                "Audio input delivered live signal after {}ms",
                elapsed_ms(capture_requested_at)
            );
            // The receiver may already have stopped waiting; that is fine.
            let _ = startup_done.send(());
        },
        // Wait for the stop signal (the stream callback fills the buffer)
        || {
            thread::park_timeout(Duration::from_millis(10));
            *lock_or_recover(&stop_signal, STOP_SIGNAL_LOCK)
        },
    )
}

/// `cpal`'s disconnect listener keeps a handle to its stream, so dropping ours
/// alone may leave it running.
struct PauseOnDrop(cpal::Stream);

impl Drop for PauseOnDrop {
    fn drop(&mut self) {
        // A removed device cannot be paused, and needs no pausing.
        let _ = self.0.pause();
    }
}

/// The `cpal` input the capture records from.
struct CpalInput<'a> {
    buffer: Arc<Mutex<Vec<f32>>>,
    /// The rate of the first stream of the capture.
    device_sample_rate_out: Arc<AtomicU32>,
    first_callback_ms_out: Arc<AtomicU64>,
    first_signal_ms_out: Arc<AtomicU64>,
    capture_requested_at: Instant,
    input_device: &'a str,
}

impl follow::Input for CpalInput<'_> {
    fn open(&mut self, room: Duration) -> Result<follow::Opened, DictationError> {
        let (device, choice) = super::devices::resolve_input_device(self.input_device);
        if let super::devices::InputChoice::FallbackToDefault { .. } = choice {
            warn!("Configured input device is not connected; using the system default input");
        }
        let device = device.ok_or(DictationError::MicrophonePermissionDenied)?;

        // One read of the configuration: the stream is built with it and the
        // watch compares against it.
        let opened = describe(&device).ok_or_else(|| {
            let why = device
                .default_input_config()
                .err()
                .map(|e| format!(": {e}"))
                .unwrap_or_default();
            DictationError::AudioCaptureError(format!("Failed to get input config{why}"))
        })?;
        let snapshot: DeviceSnapshot = opened.snapshot;
        let sample_format = opened.sample_format;
        let config: cpal::StreamConfig = opened.config.into();

        let device_sample_rate = config.sample_rate.0;
        let device_channels = config.channels;
        let max_samples = (f64::from(device_sample_rate) * room.as_secs_f64()) as usize;

        // Publish the rate so stop_capture can report it.
        let _ = self.device_sample_rate_out.compare_exchange(
            0,
            device_sample_rate,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );

        info!(
            "Audio input: {} Hz, {} ch, {:?}",
            device_sample_rate, device_channels, sample_format
        );

        let health = Arc::new(StreamHealth::new());
        let health_for_error = Arc::clone(&health);
        let err_fn = move |err: cpal::StreamError| {
            error!("Audio stream error: {err}");
            health_for_error.fail(err.to_string());
        };

        let buffer = Arc::clone(&self.buffer);
        let first_callback_ms = Arc::clone(&self.first_callback_ms_out);
        let first_signal_ms = Arc::clone(&self.first_signal_ms_out);
        let health_for_data = Arc::clone(&health);
        let capture_requested_at = self.capture_requested_at;
        let heard = move |peak: f32| {
            publish_first_callback_ms(&first_callback_ms, elapsed_ms(capture_requested_at));
            health_for_data.heard_peak(peak);
            if health_for_data.has_signal() {
                publish_first_callback_ms(&first_signal_ms, elapsed_ms(capture_requested_at));
            }
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                &config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    heard(peak_f32(data));
                    process_samples(data, device_channels, max_samples, &buffer);
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                &config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    heard(peak_i16(data));
                    process_samples_i16(data, device_channels, max_samples, &buffer);
                },
                err_fn,
                None,
            ),
            format => {
                return Err(DictationError::AudioCaptureError(format!(
                    "Unsupported sample format: {format:?}"
                )));
            }
        }
        .map_err(|e| DictationError::AudioCaptureError(format!("Failed to build stream: {e}")))?;

        stream.play().map_err(|e| {
            DictationError::AudioCaptureError(format!("Failed to start stream: {e}"))
        })?;

        // A device chosen by name reports its own removal; the default does not.
        let watch = (!matches!(choice, super::devices::InputChoice::Named(_)))
            .then(|| DeviceWatch::new(Box::new(CpalProbe), snapshot, (1, 2)));

        Ok(follow::Opened {
            stream: Box::new(PauseOnDrop(stream)),
            rate: device_sample_rate,
            health,
            watch,
        })
    }

    fn current_rate(&mut self) -> Option<u32> {
        let (device, _) = super::devices::resolve_input_device(self.input_device);
        describe(&device?).map(|opened| opened.snapshot.format.sample_rate)
    }
}

/// Blocks until the capture thread reports that the input delivers, drops its end
/// (it failed or exited), or `max` has passed. Returns how long it waited.
fn await_startup(startup_rx: &mpsc::Receiver<()>, max: Duration) -> Duration {
    let started = Instant::now();
    // Ready, failed (sender dropped) and timed out all end the wait; the caller
    // reads the worker error slot to tell them apart.
    let _ = startup_rx.recv_timeout(max);
    started.elapsed()
}

fn clear_worker_error(error: &Arc<Mutex<Option<DictationError>>>) {
    *lock_or_recover(error, WORKER_ERROR_LOCK) = None;
}

fn record_first_worker_error(
    error_slot: &Arc<Mutex<Option<DictationError>>>,
    error: DictationError,
) {
    let mut first_error = lock_or_recover(error_slot, WORKER_ERROR_LOCK);
    if first_error.is_none() {
        *first_error = Some(error);
    }
}

fn elapsed_ms(since: Instant) -> u64 {
    since.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn publish_first_callback_ms(output: &AtomicU64, elapsed_ms: u64) {
    let _ = output.compare_exchange(
        STREAM_NOT_READY,
        elapsed_ms,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
}

/// Largest absolute sample of a callback. Realtime-safe: no allocation.
fn peak_f32(data: &[f32]) -> f32 {
    data.iter()
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()))
}

fn peak_i16(data: &[i16]) -> f32 {
    let peak = data
        .iter()
        .fold(0_i32, |peak, &sample| peak.max(i32::from(sample).abs()));
    peak as f32 / f32::from(i16::MAX)
}

fn process_samples(data: &[f32], channels: u16, max_samples: usize, buffer: &Arc<Mutex<Vec<f32>>>) {
    // Realtime-safe hot path: downmix to mono and append raw device-rate samples
    // with a length cap. No resampling and no per-callback allocation here —
    // resampling to 16 kHz happens once on stop (see stop_capture).
    let channels = channels.max(1) as usize;

    let mut buf = lock_or_recover(buffer, BUFFER_LOCK);
    if buf.len() >= max_samples {
        return;
    }

    if channels == 1 {
        let take = (max_samples - buf.len()).min(data.len());
        buf.extend_from_slice(&data[..take]);
    } else {
        // Average channels into mono, pushing directly to avoid a temporary Vec.
        for frame in data.chunks(channels) {
            if buf.len() >= max_samples {
                break;
            }
            buf.push(frame.iter().sum::<f32>() / channels as f32);
        }
    }
}

/// Like `process_samples` but for i16 input — converts to f32 and downmixes
/// directly into the buffer, staying allocation-free on the realtime callback
/// (no intermediate `Vec<f32>`).
fn process_samples_i16(
    data: &[i16],
    channels: u16,
    max_samples: usize,
    buffer: &Arc<Mutex<Vec<f32>>>,
) {
    let channels = channels.max(1) as usize;

    let mut buf = lock_or_recover(buffer, BUFFER_LOCK);
    if buf.len() >= max_samples {
        return;
    }

    if channels == 1 {
        for &s in data {
            if buf.len() >= max_samples {
                break;
            }
            buf.push(s as f32 / i16::MAX as f32);
        }
    } else {
        for frame in data.chunks(channels) {
            if buf.len() >= max_samples {
                break;
            }
            let avg = frame
                .iter()
                .map(|&s| s as f32 / i16::MAX as f32)
                .sum::<f32>()
                / channels as f32;
            buf.push(avg);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn peaks_are_absolute_and_normalised() {
        assert_eq!(peak_f32(&[0.0, -0.5, 0.25]), 0.5);
        assert_eq!(peak_f32(&[]), 0.0);
        assert_eq!(peak_i16(&[0, 0]), 0.0);
        assert_eq!(peak_i16(&[i16::MIN, 3]), 32768.0 / f32::from(i16::MAX));
        assert!(peak_i16(&[1]) >= crate::audio::follow::SIGNAL_FLOOR);
    }

    use super::*;

    fn buf() -> Arc<Mutex<Vec<f32>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    #[test]
    fn startup_wait_ends_as_soon_as_the_input_plays() {
        let (tx, rx) = mpsc::channel();
        tx.send(()).unwrap();
        let waited = await_startup(&rx, Duration::from_secs(5));
        assert!(waited < Duration::from_secs(1), "waited {waited:?}");
    }

    #[test]
    fn startup_wait_ends_when_the_capture_thread_fails() {
        let (tx, rx) = mpsc::channel::<()>();
        drop(tx);
        let waited = await_startup(&rx, Duration::from_secs(5));
        assert!(waited < Duration::from_secs(1), "waited {waited:?}");
    }

    #[test]
    fn startup_wait_is_bounded_for_a_slow_device() {
        let (_tx, rx) = mpsc::channel::<()>();
        let waited = await_startup(&rx, Duration::from_millis(20));
        assert!(waited >= Duration::from_millis(20), "waited {waited:?}");
        assert!(waited < Duration::from_secs(2), "waited {waited:?}");
    }

    #[test]
    fn f32_mono_appends_raw() {
        let b = buf();
        process_samples(&[0.1, 0.2, 0.3], 1, 16_000, &b);
        assert_eq!(*b.lock().unwrap(), vec![0.1, 0.2, 0.3]);
    }

    #[test]
    fn f32_stereo_downmixes_to_mono() {
        let b = buf();
        process_samples(&[1.0, 0.0, 0.0, 1.0], 2, 16_000, &b);
        let out = b.lock().unwrap();
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn i16_mono_converts_to_unit_range() {
        let b = buf();
        process_samples_i16(&[i16::MAX, 0, i16::MIN], 1, 16_000, &b);
        let out = b.lock().unwrap();
        assert_eq!(out.len(), 3);
        assert!((out[0] - 1.0).abs() < 1e-4);
        assert!(out[1].abs() < 1e-6);
        assert!((out[2] - (-1.0)).abs() < 1e-3); // MIN/MAX ≈ -1.00003
    }

    #[test]
    fn i16_stereo_downmix_averages_channels() {
        let b = buf();
        process_samples_i16(&[i16::MAX, 0, 0, i16::MAX], 2, 16_000, &b);
        let out = b.lock().unwrap();
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-4);
        assert!((out[1] - 0.5).abs() < 1e-4);
    }

    #[test]
    fn cap_enforced_f32() {
        let b = buf();
        let cap = 1_000;
        process_samples(&vec![0.0f32; cap + 100], 1, cap, &b);
        assert_eq!(b.lock().unwrap().len(), cap);
    }

    #[test]
    fn cap_enforced_i16() {
        let b = buf();
        let cap = 1_000;
        process_samples_i16(&vec![0i16; cap + 100], 1, cap, &b);
        assert_eq!(b.lock().unwrap().len(), cap);
    }

    // Finding 4: stop_capture returns a Result so a real device/resample failure
    // is distinguishable from silence. With no capture ever started the buffer is
    // empty and the device rate unknown (0), so genuine silence must be
    // Ok(empty) — NOT an error and NOT indistinguishable from a failure.
    #[test]
    fn stop_capture_silence_is_ok_empty() {
        let mut svc = AudioCaptureService::new();
        let out = svc
            .stop_capture()
            .expect("silence should be Ok(empty), not Err");
        assert!(out.is_empty());
    }

    #[test]
    fn capture_metrics_are_unknown_before_a_stream_opens() {
        let svc = AudioCaptureService::new();
        assert_eq!(
            svc.metrics(),
            AudioCaptureMetrics {
                stream_play_return_ms: None,
                first_callback_ms: None,
                first_signal_ms: None,
                device_sample_rate_hz: None,
            }
        );
    }

    #[test]
    fn capture_metrics_preserve_zero_latency_and_known_sample_rate() {
        let svc = AudioCaptureService::new();
        svc.stream_play_return_ms.store(0, Ordering::SeqCst);
        svc.first_callback_ms.store(0, Ordering::SeqCst);
        svc.device_sample_rate.store(48_000, Ordering::SeqCst);

        assert_eq!(
            svc.metrics(),
            AudioCaptureMetrics {
                stream_play_return_ms: Some(0),
                first_callback_ms: Some(0),
                first_signal_ms: None,
                device_sample_rate_hz: Some(48_000),
            }
        );
    }

    #[test]
    fn capture_metrics_keep_zero_sample_rate_unknown() {
        let svc = AudioCaptureService::new();
        svc.stream_play_return_ms.store(0, Ordering::SeqCst);
        svc.first_callback_ms.store(3, Ordering::SeqCst);

        assert_eq!(
            svc.metrics(),
            AudioCaptureMetrics {
                stream_play_return_ms: Some(0),
                first_callback_ms: Some(3),
                first_signal_ms: None,
                device_sample_rate_hz: None,
            }
        );
    }

    #[test]
    fn first_callback_metric_records_only_the_first_callback() {
        let output = AtomicU64::new(STREAM_NOT_READY);
        publish_first_callback_ms(&output, 0);
        publish_first_callback_ms(&output, 0);
        publish_first_callback_ms(&output, 12);

        assert_eq!(output.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn first_worker_error_is_retained_and_taken_once() {
        let error_slot = Arc::new(Mutex::new(None));
        record_first_worker_error(&error_slot, DictationError::MicrophonePermissionDenied);
        record_first_worker_error(
            &error_slot,
            DictationError::AudioCaptureError("later error".into()),
        );

        assert!(matches!(
            error_slot.lock().unwrap().take(),
            Some(DictationError::MicrophonePermissionDenied)
        ));
        assert!(error_slot.lock().unwrap().is_none());
    }

    #[test]
    fn stop_capture_returns_worker_error_and_consumes_it() {
        let mut svc = AudioCaptureService::new();
        *svc.worker_error.lock().unwrap() =
            Some(DictationError::AudioCaptureError("stream stopped".into()));

        let err = svc
            .stop_capture()
            .expect_err("worker error should not become silence");
        assert_eq!(err.to_string(), "Audio capture error: stream stopped");
        assert!(svc
            .stop_capture()
            .expect("error should be consumed")
            .is_empty());
    }

    #[test]
    fn stop_capture_propagates_worker_device_failure() {
        let mut svc = AudioCaptureService::new();
        let worker_error = Arc::clone(&svc.worker_error);
        svc.capture_thread = Some(thread::spawn(move || {
            record_first_worker_error(
                &worker_error,
                DictationError::AudioCaptureError("device disconnected".into()),
            );
        }));
        assert!(
            matches!(svc.stop_capture(), Err(DictationError::AudioCaptureError(message)) if message == "device disconnected")
        );
    }

    #[test]
    fn stop_capture_propagates_worker_panic() {
        let mut svc = AudioCaptureService::new();
        svc.capture_thread = Some(thread::spawn(|| panic!("test capture worker failure")));
        assert!(matches!(
            svc.stop_capture(),
            Err(DictationError::AudioCaptureError(_))
        ));
    }

    #[test]
    fn stop_capture_unparks_parked_worker_and_updates_timings() {
        use std::sync::mpsc;

        let mut svc = AudioCaptureService::new();
        let previous_timings = (Duration::from_secs(7), Duration::from_secs(11));
        svc.stop_timings = previous_timings;

        let stop_signal = Arc::clone(&svc.stop_signal);
        let (parked_sender, parked_receiver) = mpsc::channel();
        let parked_thread = Arc::new(Mutex::new(None));
        let parked_thread_for_worker = Arc::clone(&parked_thread);
        svc.capture_thread = Some(thread::spawn(move || {
            *parked_thread_for_worker.lock().unwrap() = Some(thread::current());
            parked_sender.send(()).unwrap();
            loop {
                thread::park();
                if *stop_signal.lock().unwrap() {
                    break;
                }
            }
        }));

        parked_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("fake capture worker should be ready to park");

        let (result_sender, result_receiver) = mpsc::channel();
        let stopper = thread::spawn(move || {
            let result = svc.stop_capture();
            let timings = svc.stop_timings();
            result_sender.send((result, timings)).unwrap();
        });

        let (result, timings) = match result_receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result,
            Err(error) => {
                if let Some(worker) = parked_thread.lock().unwrap().take() {
                    worker.unpark();
                }
                let _ = stopper.join();
                panic!("stop_capture did not release parked worker: {error}");
            }
        };
        stopper.join().expect("stopper should finish");

        assert!(result.is_ok());
        assert_ne!(timings, previous_timings);
        assert!(timings.0 < previous_timings.0);
        assert!(timings.1 < previous_timings.1);
    }

    fn poison<T: Send>(mutex: &Mutex<T>) {
        thread::scope(|scope| {
            let panicked = scope
                .spawn(|| {
                    let _guard = mutex.lock().unwrap();
                    panic!("injected panic while holding the lock (#359)");
                })
                .join();
            assert!(panicked.is_err());
        });
        assert!(mutex.is_poisoned());
    }

    /// A panic while a capture lock was held must not make every later
    /// recording (or the realtime audio callback) panic.
    #[test]
    fn capture_recovers_locks_poisoned_by_an_earlier_panic() {
        let mut svc = AudioCaptureService::new();
        poison(&svc.buffer);
        poison(&svc.stop_signal);
        poison(&svc.worker_error);

        // The realtime callback path appends to the recovered buffer.
        process_samples(&[0.25, 0.5], 1, 16_000, &svc.buffer);
        process_samples_i16(&[0], 1, 16_000, &svc.buffer);
        clear_worker_error(&svc.worker_error);

        let samples = svc
            .stop_capture()
            .expect("a poisoned capture lock must be recovered");
        assert_eq!(samples, vec![0.25, 0.5, 0.0]);
    }

    #[test]
    fn clearing_worker_error_removes_stale_capture_failure() {
        let svc = AudioCaptureService::new();
        *svc.worker_error.lock().unwrap() = Some(DictationError::MicrophonePermissionDenied);

        clear_worker_error(&svc.worker_error);

        assert!(svc.worker_error.lock().unwrap().is_none());
    }
}

#[cfg(test)]
mod permission_regression_tests {
    use super::*;
    use crate::audio::permission::MicrophonePermissionStatus;
    #[test]
    fn denied_capture_never_starts_worker_or_clears_previous_buffer() {
        for permission in [
            MicrophonePermissionStatus::Denied,
            MicrophonePermissionStatus::Restricted,
        ] {
            let mut capture = AudioCaptureService::new();
            lock_or_recover(&capture.buffer, BUFFER_LOCK).push(0.25);
            assert!(matches!(
                capture.start_capture_with_permission(permission),
                Err(DictationError::MicrophonePermissionDenied)
            ));
            assert!(capture.capture_thread.is_none());
            assert_eq!(*lock_or_recover(&capture.buffer, BUFFER_LOCK), vec![0.25]);
        }
    }
}
