//! Polling, terminal signals and Stop-time draining for Windows loopback capture.
//! The packet reader and endpoint probe are passed in so the queue behavior
//! can be verified without a WASAPI device.

use super::loopback_idle::IdleTimeline;
use super::{host_now_ns, BlockSink, SourceSignal};
use crate::recording::RecordingError;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

pub(super) enum DrainProgress {
    Empty,
    Drained,
    BatchLimit,
}

pub(super) enum Command {
    Start(BlockSink, SyncSender<Result<(), RecordingError>>),
    Stop,
}

pub(super) fn run_loopback(
    receiver: &Receiver<Command>,
    sink: &mut BlockSink,
    mut timeline: IdleTimeline,
    mut drain: impl FnMut(&mut BlockSink, &mut IdleTimeline) -> Result<DrainProgress, RecordingError>,
    output_changed: impl Fn() -> bool,
) {
    let signal = sink.handle();
    let mut last_probe = Instant::now();
    let mut previous_changed = false;
    loop {
        match receiver.recv_timeout(Duration::from_millis(10)) {
            Ok(Command::Stop) => {
                // Drain the driver before stopping the stream, clipping any
                // packet that crosses the requested end of the recording.
                // Keep shutdown bounded if the endpoint keeps yielding packets.
                for _ in 0..8 {
                    match drain(sink, &mut timeline) {
                        Ok(DrainProgress::BatchLimit) => continue,
                        Ok(DrainProgress::Empty | DrainProgress::Drained) => {
                            // Include the grace interval and the time since
                            // the last poll, in two bounded blocks of silence.
                            for _ in 0..2 {
                                let Some((host_ns, frames)) = timeline.final_silence() else {
                                    break;
                                };
                                sink.push_with(frames, host_ns, |_, out| out[0] = 0.0);
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "Draining the Windows loopback at Stop failed");
                        }
                    }
                    return;
                }
                tracing::warn!("Windows loopback reached the final packet drain limit");
                return;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Ok(Command::Start(unused_sink, ready)) => {
                drop(unused_sink);
                let _ = ready.send(Err(RecordingError::InvalidInput {
                    reason: "system-audio capture is already running",
                }));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if last_probe.elapsed() >= Duration::from_millis(500) {
            last_probe = Instant::now();
            let changed = output_changed();
            if changed && previous_changed {
                signal.signal(SourceSignal::DeviceChanged);
                return;
            }
            previous_changed = changed;
        }
        match drain(sink, &mut timeline) {
            Ok(DrainProgress::Empty) => {
                if let Some((host_ns, frames)) = timeline.silence(host_now_ns()) {
                    sink.push_with(frames, host_ns, |_, out| out[0] = 0.0);
                }
            }
            Ok(DrainProgress::Drained | DrainProgress::BatchLimit) => {}
            Err(error) => {
                tracing::warn!(%error, "Windows loopback terminated after a read failure");
                // This worker exits permanently. A recoverable loss can be
                // cleared by older packets that the writer has yet to drain.
                signal.signal(SourceSignal::DeviceChanged);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::loopback_idle::StopTime;
    use super::*;
    use crate::recording::capture::{track_channel, ChannelConfig, NativeFormat, TrackReceiver};

    fn test_track() -> (BlockSink, TrackReceiver) {
        track_channel(
            NativeFormat {
                sample_rate: 48_000,
                channels: 1,
            },
            ChannelConfig {
                block_frames: 2_048,
                blocks: 8,
            },
        )
    }

    #[test]
    fn terminal_read_failure_keeps_a_queued_packet_and_reports_a_device_change() {
        let (_commands, receiver) = mpsc::sync_channel(1);
        let (mut sink, mut audio) = test_track();
        run_loopback(
            &receiver,
            &mut sink,
            IdleTimeline::new(48_000, 1, StopTime::default()),
            |sink, _| {
                sink.push(&[0.5], 1);
                Err(RecordingError::SourceUnavailable {
                    reason: "endpoint was invalidated",
                })
            },
            || false,
        );
        let signal = audio.take_signals();
        assert!(signal.device_changed);
        assert!(!signal.device_lost);
        assert_eq!(audio.pop().unwrap().samples(), &[0.5]);
    }

    #[test]
    fn stop_drains_buffered_audio_before_filling_the_quiet_tail() {
        let (commands, receiver) = mpsc::sync_channel(1);
        let (mut sink, mut audio) = test_track();
        let start = 1;
        let stop_time = StopTime::default();
        let mut timeline = IdleTimeline::new(48_000, start, stop_time.clone());
        assert_eq!(timeline.silence(start + 500_000_000), Some((start, 12_000)));
        stop_time.request(start + 300_000_000);
        commands.send(Command::Stop).unwrap();

        let mut pending = true;
        run_loopback(
            &receiver,
            &mut sink,
            timeline,
            |sink, timeline| {
                if !std::mem::take(&mut pending) {
                    return Ok(DrainProgress::Drained);
                }
                let (host, _, kept) = timeline.packet(start + 250_000_000, 480);
                sink.push_with(kept, host, |_, out| out[0] = 0.5);
                Ok(DrainProgress::BatchLimit)
            },
            || false,
        );
        assert!(!pending);
        let packet = audio.pop().unwrap();
        assert_eq!(packet.host_ns(), start + 250_000_000);
        assert_eq!(packet.samples(), &[0.5; 480]);
        let tail = audio.pop().unwrap();
        assert_eq!(tail.host_ns(), start + 260_000_000);
        assert_eq!(tail.samples(), &[0.0; 1_920]);
        assert!(audio.pop().is_none());
    }

    #[test]
    fn rejects_a_second_start_while_recording() {
        let (commands, receiver) = mpsc::sync_channel(2);
        let (mut sink, _) = test_track();
        let (other, _) = test_track();
        let (reply, result) = mpsc::sync_channel(1);
        commands.send(Command::Start(other, reply)).unwrap();
        commands.send(Command::Stop).unwrap();
        run_loopback(
            &receiver,
            &mut sink,
            IdleTimeline::new(48_000, 1, StopTime::default()),
            |_, _| Ok(DrainProgress::Empty),
            || false,
        );
        assert!(matches!(
            result.recv().unwrap(),
            Err(RecordingError::InvalidInput { .. })
        ));
    }

    #[test]
    fn stop_requested_during_a_normal_read_clips_a_straddling_packet() {
        let (commands, receiver) = mpsc::sync_channel(1);
        let (mut sink, mut audio) = test_track();
        let stop_time = StopTime::default();
        let mut pending = true;
        run_loopback(
            &receiver,
            &mut sink,
            IdleTimeline::new(48_000, 1, stop_time.clone()),
            |sink, timeline| {
                if !std::mem::take(&mut pending) {
                    return Ok(DrainProgress::Empty);
                }
                stop_time.request(15_000_001);
                commands.send(Command::Stop).unwrap();
                let (host, _, kept) = timeline.packet(10_000_001, 480);
                sink.push_with(kept, host, |_, out| out[0] = 0.5);
                Ok(DrainProgress::Drained)
            },
            || false,
        );
        assert_eq!(audio.pop().unwrap().samples(), &[0.5; 240]);
        assert!(audio.pop().is_none());
    }

    #[test]
    fn stop_in_silence_fills_the_grace_interval_and_one_poll() {
        let (commands, receiver) = mpsc::sync_channel(1);
        let (mut sink, mut audio) = track_channel(
            NativeFormat {
                sample_rate: 48_000,
                channels: 1,
            },
            ChannelConfig {
                block_frames: 2_048,
                blocks: 16,
            },
        );
        let stop_time = StopTime::default();
        let start = 1;
        let mut timeline = IdleTimeline::new(48_000, start, stop_time.clone());
        assert_eq!(timeline.silence(start + 300_000_000), Some((start, 2_400)));
        stop_time.request(start + 305_000_000);
        commands.send(Command::Stop).unwrap();
        run_loopback(
            &receiver,
            &mut sink,
            timeline,
            |_, _| Ok(DrainProgress::Empty),
            || false,
        );
        let mut frames = 0;
        while let Some(block) = audio.pop() {
            assert!(block.samples().iter().all(|sample| *sample == 0.0));
            frames += block.samples().len();
        }
        assert_eq!(frames, 12_240);
    }
}
