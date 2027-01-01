use std::collections::VecDeque;

use super::*;
use crate::recording::capture::mic::{DeviceFormat, DeviceProbe, DeviceSnapshot};

struct Probe(Arc<Mutex<u64>>);

impl DeviceProbe for Probe {
    fn default_input(&mut self) -> Option<DeviceSnapshot> {
        Some(device(*self.0.lock().unwrap()))
    }
}

fn device(id: u64) -> DeviceSnapshot {
    DeviceSnapshot {
        id: Some(id),
        name: None,
        format: DeviceFormat {
            sample_rate: 48_000,
            channels: 1,
        },
    }
}

/// Hands out one scripted stream per `open`; each writes its samples at once.
struct Fake {
    buffer: Arc<Mutex<Vec<f32>>>,
    default: Arc<Mutex<u64>>,
    /// `Some((rate, samples))` opens, `None` fails.
    script: VecDeque<Option<(u32, usize)>>,
    healths: Vec<Arc<StreamHealth>>,
    /// The room each successful open was given.
    rooms: Vec<Duration>,
    max: Duration,
}

impl Fake {
    fn new(script: &[Option<(u32, usize)>]) -> Self {
        Self {
            buffer: Arc::new(Mutex::new(Vec::new())),
            default: Arc::new(Mutex::new(1)),
            script: script.iter().copied().collect(),
            healths: Vec::new(),
            rooms: Vec::new(),
            max: Duration::from_secs(900),
        }
    }
}

impl Input for Fake {
    fn open(&mut self, room: Duration) -> Result<Opened, DictationError> {
        let (rate, samples) = self
            .script
            .pop_front()
            .flatten()
            .ok_or_else(|| DictationError::AudioCaptureError("no input".into()))?;
        self.rooms.push(room);
        self.buffer.lock().unwrap().extend(vec![0.0; samples]);
        let health = Arc::new(StreamHealth::new());
        if samples > 0 {
            health.signal_at(Duration::ZERO);
        }
        self.healths.push(Arc::clone(&health));
        let id = *self.default.lock().unwrap();
        Ok(Opened {
            stream: Box::new(()),
            rate,
            health,
            watch: Some(DeviceWatch::new(
                Box::new(Probe(Arc::clone(&self.default))),
                device(id),
                (1, 2),
            )),
        })
    }

    fn current_rate(&mut self) -> Option<u32> {
        None
    }
}

/// Runs `record` for `steps` waits, calling `at` before each.
fn run(
    fake: &mut Fake,
    steps: usize,
    mut at: impl FnMut(usize, &Arc<Mutex<u64>>, Option<Arc<StreamHealth>>),
) -> (Result<(), DictationError>, Vec<Segment>) {
    let buffer = Arc::clone(&fake.buffer);
    let default = Arc::clone(&fake.default);
    let closed = Mutex::new(Vec::new());
    let latest = Arc::new(Mutex::new(None));
    struct Seen<'a>(&'a mut Fake, Arc<Mutex<Option<Arc<StreamHealth>>>>);
    impl Input for Seen<'_> {
        fn open(&mut self, room: Duration) -> Result<Opened, DictationError> {
            let opened = self.0.open(room)?;
            *self.1.lock().unwrap() = Some(Arc::clone(&opened.health));
            Ok(opened)
        }
        fn current_rate(&mut self) -> Option<u32> {
            self.0.current_rate()
        }
    }
    let mut step = 0;
    let max = fake.max;
    let result = record(
        &mut Seen(fake, Arc::clone(&latest)),
        &buffer,
        &closed,
        Timing {
            poll: Duration::ZERO,
            grace: Duration::MAX,
            signal_wait: Duration::MAX,
        },
        max,
        || {},
        || {},
        || {
            let health = latest.lock().unwrap().clone();
            at(step, &default, health);
            step += 1;
            step > steps
        },
    );
    (result, closed.into_inner().unwrap())
}

fn shape(segments: &[Segment]) -> Vec<(u32, usize)> {
    segments.iter().map(|s| (s.rate, s.samples.len())).collect()
}

#[test]
fn a_new_default_input_is_recorded_at_its_own_rate() {
    let mut fake = Fake::new(&[Some((24_000, 24_000)), Some((48_000, 48_000))]);
    let (result, segments) = run(&mut fake, 6, |step, default, _| {
        if step == 1 {
            *default.lock().unwrap() = 2;
        }
    });
    result.unwrap();
    assert_eq!(shape(&segments), [(24_000, 24_000), (48_000, 48_000)]);

    // One second on each device is two seconds of audio, not three.
    let samples = assemble(segments, 60).unwrap();
    assert!(
        samples.len().abs_diff(32_000) < 800,
        "{} samples",
        samples.len()
    );
}

#[test]
fn a_failed_stream_is_replaced_and_its_audio_kept() {
    let mut fake = Fake::new(&[Some((24_000, 100)), None, Some((48_000, 200))]);
    let (result, segments) = run(&mut fake, 6, |step, _, health| {
        if step == 1 {
            health.unwrap().fail("device gone".into());
        }
    });
    result.unwrap();
    assert_eq!(shape(&segments), [(24_000, 100), (48_000, 200)]);
}

#[test]
fn audio_is_kept_when_no_other_input_can_be_opened() {
    let mut fake = Fake::new(&[Some((24_000, 100))]);
    let (result, segments) = run(&mut fake, 4, |step, _, health| {
        if step == 1 {
            health.unwrap().fail("device gone".into());
        }
    });
    result.unwrap();
    assert_eq!(shape(&segments), [(24_000, 100)]);
}

#[test]
fn all_streams_share_one_length_limit() {
    let mut fake = Fake::new(&[
        Some((24_000, 24_000)),
        Some((48_000, 48_000)),
        Some((48_000, 1)),
    ]);
    fake.max = Duration::from_secs(2);
    let (result, segments) = run(&mut fake, 12, |step, default, _| {
        *default.lock().unwrap() = 1 + (step / 4) as u64;
    });
    result.unwrap();
    // The second stream got what the first left; nothing is left for a third.
    assert_eq!(fake.rooms, [Duration::from_secs(2), Duration::from_secs(1)]);
    assert_eq!(shape(&segments), [(24_000, 24_000), (48_000, 48_000)]);
}

#[test]
fn stopping_while_the_input_changes_does_not_open_another() {
    let mut fake = Fake::new(&[Some((24_000, 100)), Some((48_000, 200))]);
    // The key is released on the wait that follows the failure.
    let (result, segments) = run(&mut fake, 1, |step, _, health| {
        if step == 0 {
            health.unwrap().fail("device gone".into());
        }
    });
    result.unwrap();
    assert_eq!(shape(&segments), [(24_000, 100)]);
}

#[test]
fn a_failure_with_no_audio_is_reported() {
    let mut fake = Fake::new(&[Some((24_000, 0))]);
    let (result, segments) = run(&mut fake, 4, |step, _, health| {
        if step == 1 {
            health.unwrap().fail("device gone".into());
        }
    });
    assert!(segments.is_empty());
    assert_eq!(
        result.unwrap_err().to_string(),
        "Audio capture error: Audio stream error: device gone"
    );
}

#[test]
fn a_device_that_keeps_changing_stops_being_reopened() {
    let mut fake = Fake::new(&[Some((48_000, 1)); 30]);
    let (result, segments) = run(&mut fake, 100, |step, default, _| {
        *default.lock().unwrap() = 1 + (step / 4) as u64;
    });
    result.unwrap();
    assert_eq!(segments.len(), 1 + MAX_REOPENS as usize);
}

/// The dictation this was found in: AirPods at 24 kHz for 14.7 s, then 7.3 s
/// delivered at 48 kHz by the same stream.
#[test]
fn samples_delivered_at_the_replacements_rate_are_relabelled() {
    let samples = 24_000 * 147 / 10 + 48_000 * 73 / 10;
    let span = Duration::from_secs(22);
    let tail = mislabelled_tail(samples, span, 24_000, 48_000);
    assert!(tail.abs_diff(48_000 * 73 / 10) < 100, "tail {tail}");

    let buffer = Mutex::new(vec![0.0; samples]);
    let closed = Mutex::new(Vec::new());
    let health = Arc::new(StreamHealth::new());
    health.heard_at(Duration::ZERO);
    health.heard_at(span);
    let opened = Opened {
        stream: Box::new(()),
        rate: 24_000,
        health,
        watch: None,
    };
    close(opened, || Some(48_000), &buffer, &closed);
    let audio = assemble(closed.into_inner().unwrap(), 60).unwrap();
    assert!(
        audio.len().abs_diff(22 * 16_000) < 1_600,
        "{} samples",
        audio.len()
    );
}

#[test]
fn jitter_and_slower_replacements_are_left_alone() {
    let span = Duration::from_secs(10);
    // One callback buffer more than the span holds.
    assert_eq!(mislabelled_tail(241_000, span, 24_000, 48_000), 0);
    // A slower or equal replacement cannot have produced extra samples.
    assert_eq!(mislabelled_tail(600_000, span, 48_000, 24_000), 0);
    assert_eq!(mislabelled_tail(600_000, span, 48_000, 48_000), 0);
}

#[test]
fn the_joined_audio_is_capped() {
    let segment = Segment {
        samples: vec![0.0; 16_000],
        rate: 16_000,
    };
    let audio = assemble(vec![segment.clone(), segment.clone(), segment], 2).unwrap();
    assert_eq!(audio.len(), 32_000);
}

/// A stream that plays but has not delivered yet (a Bluetooth headset
/// switching profile) is neither probed nor reported ready; once it delivers,
/// `ready` fires exactly once.
#[test]
fn a_starting_input_is_not_probed_and_ready_waits_for_its_first_audio() {
    let mut fake = Fake::new(&[Some((24_000, 0))]);
    let buffer = Arc::clone(&fake.buffer);
    let default = Arc::clone(&fake.default);
    let closed = Mutex::new(Vec::new());
    let max = fake.max;
    let readied = std::cell::Cell::new(0);
    let health_seen = Arc::new(Mutex::new(None::<Arc<StreamHealth>>));
    struct Seen<'a>(&'a mut Fake, Arc<Mutex<Option<Arc<StreamHealth>>>>);
    impl Input for Seen<'_> {
        fn open(&mut self, room: Duration) -> Result<Opened, DictationError> {
            let opened = self.0.open(room)?;
            *self.1.lock().unwrap() = Some(Arc::clone(&opened.health));
            Ok(opened)
        }
        fn current_rate(&mut self) -> Option<u32> {
            None
        }
    }
    let mut step = 0;
    record(
        &mut Seen(&mut fake, Arc::clone(&health_seen)),
        &buffer,
        &closed,
        Timing {
            poll: Duration::ZERO,
            grace: Duration::MAX,
            signal_wait: Duration::MAX,
        },
        max,
        || {},
        || readied.set(readied.get() + 1),
        || {
            step += 1;
            match step {
                // The default flickers while the stream is still starting: it
                // is not looked at (and so not reopened for), and is back by
                // the time the stream delivers.
                1 => *default.lock().unwrap() = 2,
                2 => {
                    assert_eq!(readied.get(), 0, "ready before any audio");
                    *default.lock().unwrap() = 1;
                }
                // Calls back, but only digital silence: a headset switching
                // profile. Not ready yet.
                3 => {
                    let health = health_seen.lock().unwrap().clone().unwrap();
                    health.heard_at(Duration::ZERO);
                }
                4 => assert_eq!(readied.get(), 0, "ready on silence alone"),
                5 => {
                    let health = health_seen.lock().unwrap().clone().unwrap();
                    health.signal_at(Duration::ZERO);
                }
                _ => {}
            }
            step > 7
        },
    )
    .unwrap();
    assert_eq!(readied.get(), 1);
}

/// A stream that never delivers is still probed once the grace has passed, so
/// a device switched away during startup is reopened.
#[test]
fn a_stream_that_never_delivers_is_reopened_after_the_grace() {
    let mut fake = Fake::new(&[Some((24_000, 0)), Some((48_000, 48_000))]);
    let buffer = Arc::clone(&fake.buffer);
    let default = Arc::clone(&fake.default);
    let closed = Mutex::new(Vec::new());
    let max = fake.max;
    let mut step = 0;
    record(
        &mut fake,
        &buffer,
        &closed,
        Timing {
            poll: Duration::ZERO,
            grace: Duration::ZERO,
            signal_wait: Duration::MAX,
        },
        max,
        || {},
        || {},
        || {
            step += 1;
            if step == 1 {
                *default.lock().unwrap() = 2;
            }
            step > 6
        },
    )
    .unwrap();
    assert_eq!(shape(&closed.into_inner().unwrap()), [(48_000, 48_000)]);
}

/// A microphone that only ever delivers digital silence (muted, or a noise
/// gated interface) is called ready once `signal_wait` has passed, so it
/// cannot hold the hotkey for ever.
#[test]
fn a_silent_input_is_ready_after_the_signal_wait() {
    let mut fake = Fake::new(&[Some((48_000, 0))]);
    let buffer = Arc::clone(&fake.buffer);
    let closed = Mutex::new(Vec::new());
    let max = fake.max;
    let readied = std::cell::Cell::new(0);
    let health_seen = Arc::new(Mutex::new(None::<Arc<StreamHealth>>));
    struct Seen<'a>(&'a mut Fake, Arc<Mutex<Option<Arc<StreamHealth>>>>);
    impl Input for Seen<'_> {
        fn open(&mut self, room: Duration) -> Result<Opened, DictationError> {
            let opened = self.0.open(room)?;
            *self.1.lock().unwrap() = Some(Arc::clone(&opened.health));
            Ok(opened)
        }
        fn current_rate(&mut self) -> Option<u32> {
            None
        }
    }
    let mut step = 0;
    record(
        &mut Seen(&mut fake, Arc::clone(&health_seen)),
        &buffer,
        &closed,
        Timing {
            poll: Duration::from_secs(60),
            grace: Duration::MAX,
            signal_wait: Duration::ZERO,
        },
        max,
        || {},
        || readied.set(readied.get() + 1),
        || {
            step += 1;
            if step == 2 {
                health_seen
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap()
                    .heard_at(Duration::ZERO);
            }
            step > 4
        },
    )
    .unwrap();
    assert_eq!(readied.get(), 1);
}

#[test]
fn only_a_peak_above_the_floor_is_signal() {
    let quiet = StreamHealth::new();
    quiet.heard_peak(0.0);
    assert!(quiet.has_heard() && !quiet.has_signal());
    let live = StreamHealth::new();
    live.heard_peak(SIGNAL_FLOOR);
    // One click is not yet a live input; two callbacks in a row are.
    assert!(!live.has_signal());
    live.heard_peak(0.0);
    live.heard_peak(SIGNAL_FLOOR);
    assert!(!live.has_signal());
    live.heard_peak(SIGNAL_FLOOR);
    assert!(live.has_signal());
}

/// Ready is withheld while the input is silent and `signal_wait` has not passed.
#[test]
fn a_silent_input_is_not_ready_before_the_signal_wait() {
    let mut fake = Fake::new(&[Some((48_000, 0))]);
    let buffer = Arc::clone(&fake.buffer);
    let closed = Mutex::new(Vec::new());
    let max = fake.max;
    let readied = std::cell::Cell::new(0);
    let mut step = 0;
    record(
        &mut fake,
        &buffer,
        &closed,
        Timing {
            poll: Duration::from_secs(60),
            grace: Duration::MAX,
            signal_wait: Duration::from_secs(3600),
        },
        max,
        || {},
        || readied.set(readied.get() + 1),
        || {
            step += 1;
            step > 4
        },
    )
    .unwrap();
    assert_eq!(readied.get(), 0);
}
