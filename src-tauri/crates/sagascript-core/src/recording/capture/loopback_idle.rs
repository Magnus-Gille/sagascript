//! Timeline coverage for a healthy output endpoint when WASAPI sends no packets.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const NS_PER_SECOND: u128 = 1_000_000_000;
// Stay behind the live clock by more than the loopback client's 200 ms buffer.
const GRACE_NS: u64 = 250_000_000;
const MAX_BATCH_NS: u64 = 250_000_000;

#[derive(Clone, Default)]
pub(super) struct StopTime(Arc<AtomicU64>);

impl StopTime {
    pub(super) fn request(&self, host_ns: u64) {
        self.0.store(host_ns, Ordering::Release);
    }

    fn requested(&self) -> Option<u64> {
        let host_ns = self.0.load(Ordering::Acquire);
        (host_ns != 0).then_some(host_ns)
    }
}

pub(super) struct IdleTimeline {
    sample_rate: u32,
    cursor_ns: u64,
    synthetic_until_ns: Option<u64>,
    stop_time: StopTime,
}

impl IdleTimeline {
    pub(super) fn new(sample_rate: u32, start_ns: u64, stop_time: StopTime) -> Self {
        Self {
            sample_rate,
            cursor_ns: start_ns,
            synthetic_until_ns: None,
            stop_time,
        }
    }

    /// Keep a buffer's worth of room for packets while recording. Once Stop
    /// is requested, padding waits until the driver queue has been drained.
    pub(super) fn silence(&mut self, now_ns: u64) -> Option<(u64, usize)> {
        if self.stop_time.requested().is_some() {
            return None;
        }
        self.silence_until(now_ns.saturating_sub(GRACE_NS))
    }

    pub(super) fn final_silence(&mut self) -> Option<(u64, usize)> {
        let stop_ns = self.stop_time.requested()?;
        self.silence_until(stop_ns)
    }

    fn silence_until(&mut self, horizon: u64) -> Option<(u64, usize)> {
        let available = horizon.saturating_sub(self.cursor_ns).min(MAX_BATCH_NS);
        let frames = self.frames_in(available);
        if frames == 0 {
            return None;
        }
        let start = self.cursor_ns;
        self.cursor_ns = start.saturating_add(self.duration_ns(frames));
        self.synthetic_until_ns = Some(self.cursor_ns);
        Some((start, frames))
    }

    /// Preserve device timestamps, skipping only leading frames that are
    /// already represented by written silence and clipping at the Stop time.
    /// Returns the timestamp, skipped prefix and number of frames to keep.
    pub(super) fn packet(&mut self, host_ns: u64, frames: u32) -> (u64, usize, usize) {
        let frames = frames as usize;
        if frames == 0 || self.sample_rate == 0 {
            return (host_ns, 0, 0);
        }
        let frontier = self.synthetic_until_ns.unwrap_or(host_ns);
        let overlap = u128::from(frontier.saturating_sub(host_ns)) * u128::from(self.sample_rate);
        let skipped = overlap.div_ceil(NS_PER_SECOND).min(frames as u128) as usize;
        let start = host_ns.saturating_add(self.duration_ns(skipped));
        let kept = self.clamp_to_stop(start, frames - skipped);
        if kept > 0 {
            self.cursor_ns = self
                .cursor_ns
                .max(start.saturating_add(self.duration_ns(kept)));
            self.synthetic_until_ns = None;
        }
        (start, skipped, kept)
    }

    /// Count frames that the driver explicitly lost without labelling the
    /// failure as a quiet output endpoint.
    pub(super) fn note_loss(&mut self, frames: u32) -> usize {
        let frames = self.clamp_to_stop(self.cursor_ns, frames as usize);
        self.cursor_ns = self.cursor_ns.saturating_add(self.duration_ns(frames));
        frames
    }

    fn clamp_to_stop(&self, start: u64, frames: usize) -> usize {
        self.stop_time.requested().map_or(frames, |stop| {
            frames.min(self.frames_in(stop.saturating_sub(start)))
        })
    }

    fn frames_in(&self, duration_ns: u64) -> usize {
        let frames = u128::from(duration_ns) * u128::from(self.sample_rate) / NS_PER_SECOND;
        frames.min(usize::MAX as u128) as usize
    }

    fn duration_ns(&self, frames: usize) -> u64 {
        if self.sample_rate == 0 {
            return 0;
        }
        ((frames as u128 * NS_PER_SECOND).div_ceil(u128::from(self.sample_rate)))
            .min(u128::from(u64::MAX)) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quiet_endpoint_primes_the_track_after_the_buffer_grace() {
        let mut timeline = IdleTimeline::new(48_000, 1, StopTime::default());
        assert_eq!(timeline.silence(250_000_001), None);
        assert_eq!(timeline.silence(260_000_001), Some((1, 480)));
        assert_eq!(timeline.silence(1_000_000_001), Some((10_000_001, 12_000)));
    }

    #[test]
    fn over_a_minute_of_inactivity_preserves_the_timeline() {
        let mut timeline = IdleTimeline::new(48_000, 1, StopTime::default());
        let mut total = 0;
        for ms in (260..=65_250).step_by(10) {
            let (start, frames) = timeline.silence(ms * 1_000_000 + 1).unwrap();
            assert_eq!(start, 1 + total * 1_000_000_000 / 48_000);
            total += frames as u64;
        }
        assert_eq!(total, 65 * 48_000);
        assert_eq!(
            timeline.packet(65_020_000_001, 480),
            (65_020_000_001, 0, 480)
        );
    }

    #[test]
    fn a_late_packet_only_loses_the_already_written_silence_prefix() {
        let mut timeline = IdleTimeline::new(48_000, 1, StopTime::default());
        assert_eq!(timeline.silence(270_000_001), Some((1, 960)));
        assert_eq!(timeline.packet(5_000_001, 240).1, 240);
        assert_eq!(timeline.packet(10_000_001, 960), (20_000_001, 480, 480));
        assert_eq!(timeline.packet(29_990_001, 480), (29_990_001, 0, 480));
    }

    #[test]
    fn driver_losses_advance_time_before_idle_silence_resumes() {
        let mut timeline = IdleTimeline::new(48_000, 1, StopTime::default());
        timeline.note_loss(960);
        assert_eq!(timeline.silence(270_000_001), None);
        assert_eq!(timeline.silence(280_000_001), Some((20_000_001, 480)));
    }

    #[test]
    fn stop_keeps_buffered_audio_before_the_deadline_and_fills_the_quiet_tail() {
        let start = 1;
        let mut timeline = IdleTimeline::new(48_000, start, StopTime::default());
        assert_eq!(timeline.silence(start + 300_000_000), Some((start, 2_400)));
        timeline.stop_time.request(start + 315_000_000);
        assert_eq!(
            timeline.packet(start + 250_000_000, 480),
            (start + 250_000_000, 0, 480)
        );
        assert_eq!(timeline.final_silence(), Some((start + 260_000_000, 2_640)));
    }

    #[test]
    fn the_final_drain_never_extends_audio_or_counted_losses_past_stop() {
        let mut timeline = IdleTimeline::new(48_000, 1, StopTime::default());
        timeline.stop_time.request(15_000_001);
        assert_eq!(timeline.packet(10_000_001, 480), (10_000_001, 0, 240));
        assert_eq!(timeline.packet(15_000_001, 480), (15_000_001, 0, 0));
        assert_eq!(timeline.note_loss(100), 0);
        assert_eq!(timeline.final_silence(), None);
    }
}
