//! Default-output WASAPI loopback, adapted from the prototype in PR #300.
//! The COM interfaces stay on their capture thread.

use super::loopback_idle::IdleTimeline;
use super::{host_now_ns, BlockSink, CaptureSource, NativeFormat, SourceSignal};
use crate::recording::RecordingError;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::GUID;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioClock, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

const PCM_SUBTYPE: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const FLOAT_SUBTYPE: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

fn unavailable(reason: &'static str) -> RecordingError {
    RecordingError::SourceUnavailable { reason }
}

fn audio_result<T>(
    result: windows::core::Result<T>,
    reason: &'static str,
) -> Result<T, RecordingError> {
    result.map_err(|error| {
        tracing::warn!(code = error.code().0, reason, "WASAPI loopback error");
        unavailable(reason)
    })
}

struct Apartment;

impl Apartment {
    fn enter() -> Result<Self, RecordingError> {
        // SAFETY: this is a fresh, dedicated thread; Drop balances this call.
        audio_result(
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() },
            "could not initialize audio on the Windows capture thread",
        )?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: all the thread's capture objects have already been dropped.
        unsafe { CoUninitialize() };
    }
}

#[derive(Clone, Copy)]
enum Encoding {
    Pcm16,
    Float32,
}

impl Encoding {
    fn byte_width(self) -> usize {
        match self {
            Self::Pcm16 => 2,
            Self::Float32 => 4,
        }
    }

    fn sample(self, bytes: &[u8]) -> f32 {
        match self {
            Self::Pcm16 => f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32768.0,
            Self::Float32 => {
                let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                if value.is_finite() {
                    value
                } else {
                    0.0
                }
            }
        }
    }
}

struct InputFormat {
    channels: usize,
    rate: u32,
    encoding: Encoding,
}

impl InputFormat {
    // SAFETY for the caller: mix is a nonnull GetMixFormat result that is
    // still valid, including the extension if cbSize describes one.
    unsafe fn read(mix: *const WAVEFORMATEX) -> Result<Self, RecordingError> {
        if mix.is_null() {
            return Err(unavailable("the Windows output device has no mix format"));
        }
        // SAFETY: copied from the GetMixFormat allocation; no references to packed fields.
        let format = unsafe { *mix };
        let subtype = match format.wFormatTag {
            1 => PCM_SUBTYPE,
            3 => FLOAT_SUBTYPE,
            // SAFETY: extensible formats report 22 extra bytes after WAVEFORMATEX.
            0xfffe if format.cbSize >= 22 => unsafe {
                (*mix.cast::<WAVEFORMATEXTENSIBLE>()).SubFormat
            },
            _ => {
                return Err(unavailable(
                    "the Windows output device uses an unsupported sample format",
                ))
            }
        };
        let encoding = match (subtype, format.wBitsPerSample) {
            (PCM_SUBTYPE, 16) => Encoding::Pcm16,
            (FLOAT_SUBTYPE, 32) => Encoding::Float32,
            _ => {
                return Err(unavailable(
                    "the Windows output device uses an unsupported sample format",
                ))
            }
        };
        let channels = usize::from(format.nChannels);
        if !(1..=64).contains(&channels)
            || !(8_000..=192_000).contains(&{ format.nSamplesPerSec })
            || usize::from(format.nBlockAlign) != channels * encoding.byte_width()
        {
            return Err(unavailable(
                "the Windows output device reports an invalid audio format",
            ));
        }
        Ok(Self {
            channels,
            rate: format.nSamplesPerSec,
            encoding,
        })
    }
}

fn default_output(enumerator: &IMMDeviceEnumerator) -> Result<IMMDevice, RecordingError> {
    // SAFETY: called on the initialized COM thread.
    audio_result(
        unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) },
        "there is no default Windows audio output device",
    )
}

fn endpoint_id(device: &IMMDevice) -> Result<String, RecordingError> {
    // SAFETY: GetId allocates a terminated string using the COM task allocator.
    let id = audio_result(
        unsafe { device.GetId() },
        "could not identify the Windows audio output device",
    )?;
    let value = unsafe { id.to_string() };
    unsafe { CoTaskMemFree(Some(id.as_ptr().cast())) };
    value.map_err(|_| unavailable("the Windows audio output device has an invalid identifier"))
}

struct Loopback {
    enumerator: IMMDeviceEnumerator,
    endpoint: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    clock: IAudioClock,
    format: InputFormat,
}

impl Loopback {
    fn open() -> Result<Self, RecordingError> {
        // SAFETY: the capture thread has entered an MTA.
        let enumerator: IMMDeviceEnumerator = audio_result(
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) },
            "could not find Windows audio devices",
        )?;
        let device = default_output(&enumerator)?;
        let endpoint = endpoint_id(&device)?;
        let client: IAudioClient = audio_result(
            unsafe { device.Activate(CLSCTX_ALL, None) },
            "could not open the Windows audio output device",
        )?;
        let mix = audio_result(
            unsafe { client.GetMixFormat() },
            "could not read the Windows mix format",
        )?;
        // SAFETY: mix is owned until CoTaskMemFree, even if format checking or Initialize fails.
        let initialized = (|| {
            let format = unsafe { InputFormat::read(mix) }?;
            audio_result(
                unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        2_000_000,
                        0,
                        mix,
                        None,
                    )
                },
                "could not initialize Windows loopback capture",
            )?;
            Ok::<_, RecordingError>(format)
        })();
        unsafe { CoTaskMemFree(Some(mix.cast())) };
        let format = initialized?;
        let capture = audio_result(
            unsafe { client.GetService() },
            "Windows loopback capture is unavailable",
        )?;
        let clock = audio_result(
            unsafe { client.GetService() },
            "Windows loopback clock is unavailable",
        )?;
        Ok(Self {
            enumerator,
            endpoint,
            client,
            capture,
            clock,
            format,
        })
    }

    fn drain(
        &self,
        sink: &mut BlockSink,
        timeline: &mut IdleTimeline,
    ) -> Result<bool, RecordingError> {
        let mut received = false;
        for _ in 0..8 {
            let queued = audio_result(
                unsafe { self.capture.GetNextPacketSize() },
                "could not read Windows loopback packets",
            )?;
            if queued == 0 {
                break;
            }
            let (mut data, mut frames, mut flags, mut captured_qpc) =
                (std::ptr::null_mut(), 0, 0, 0);
            // SAFETY: all out-pointers are valid; ReleaseBuffer is called on every success.
            audio_result(
                unsafe {
                    self.capture.GetBuffer(
                        &mut data,
                        &mut frames,
                        &mut flags,
                        None,
                        Some(&mut captured_qpc),
                    )
                },
                "could not open a Windows loopback packet",
            )?;
            received = true;
            let written = self.packet(sink, timeline, data, frames, flags, captured_qpc);
            let released = audio_result(
                unsafe { self.capture.ReleaseBuffer(frames) },
                "could not release a Windows loopback packet",
            );
            written?;
            released?;
        }
        Ok(received)
    }

    fn packet(
        &self,
        sink: &mut BlockSink,
        timeline: &mut IdleTimeline,
        data: *const u8,
        frames: u32,
        flags: u32,
        captured_qpc: u64,
    ) -> Result<(), RecordingError> {
        if captured_qpc == 0 || flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
            timeline.note_loss(frames);
            sink.drop_frames(u64::from(frames));
            return Ok(());
        }
        let (mut positions, mut now_qpc) = (0, 0);
        audio_result(
            unsafe { self.clock.GetPosition(&mut positions, Some(&mut now_qpc)) },
            "could not timestamp Windows loopback audio",
        )?;
        let host_ns = capture_host_ns(host_now_ns(), now_qpc, captured_qpc);
        let (host_ns, skipped) = timeline.packet(host_ns, frames);
        let kept = frames as usize - skipped;
        if kept == 0 {
            return Ok(());
        }
        if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
            sink.push_with(kept, host_ns, |_, out| out[0] = 0.0);
            return Ok(());
        }
        if data.is_null() {
            return Err(unavailable(
                "Windows loopback returned an empty audio buffer",
            ));
        }
        let width = self.format.encoding.byte_width();
        let stride = width * self.format.channels;
        let size = (frames as usize)
            .checked_mul(stride)
            .filter(|size| *size <= isize::MAX as usize)
            .ok_or_else(|| {
                unavailable("Windows loopback returned a buffer beyond its supported size")
            })?;
        // SAFETY: GetBuffer's non-silent allocation contains frames * nBlockAlign
        // bytes and remains owned by WASAPI until the caller releases it.
        let bytes = unsafe { std::slice::from_raw_parts(data, size) };
        sink.push_with(kept, host_ns, |frame, out| {
            let frame = frame + skipped;
            let frame = &bytes[frame * stride..(frame + 1) * stride];
            let sum: f32 = frame
                .chunks_exact(width)
                .map(|sample| self.format.encoding.sample(sample))
                .sum();
            out[0] = sum / self.format.channels as f32;
        });
        Ok(())
    }

    fn output_changed(&self) -> bool {
        default_output(&self.enumerator)
            .and_then(|device| endpoint_id(&device))
            .map_or(true, |endpoint| endpoint != self.endpoint)
    }
}

/// WASAPI pairs buffer and clock positions in units of 100 ns; their difference
/// is a capture delay in the same underlying clock as Windows host timestamps.
fn capture_host_ns(now_ns: u64, now_qpc: u64, capture_qpc: u64) -> u64 {
    now_ns.saturating_sub(now_qpc.saturating_sub(capture_qpc).saturating_mul(100))
}

enum Command {
    Start(BlockSink, SyncSender<Result<(), RecordingError>>),
    Stop,
}

pub(super) struct WindowsSource {
    format: NativeFormat,
    commands: SyncSender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl WindowsSource {
    pub(super) fn open() -> Result<Self, RecordingError> {
        let (commands, receiver) = mpsc::sync_channel(1);
        let (ready, opened) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("recording-system-windows".into())
            .spawn(move || control(receiver, ready))
            .map_err(|_| unavailable("could not start the Windows system-audio thread"))?;
        match opened.recv() {
            Ok(Ok(format)) => Ok(Self {
                format,
                commands,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(unavailable(
                    "the Windows system-audio thread stopped during setup",
                ))
            }
        }
    }
}

impl CaptureSource for WindowsSource {
    fn format(&self) -> NativeFormat {
        self.format
    }

    fn device_name(&self) -> Option<String> {
        None
    }

    fn start(&mut self, sink: BlockSink) -> Result<(), RecordingError> {
        let (ready, started) = mpsc::sync_channel(1);
        let early_exit =
            || unavailable("the Windows system-audio thread stopped during capture setup");
        self.commands
            .send(Command::Start(sink, ready))
            .map_err(|_| early_exit())?;
        started.recv().map_err(|_| early_exit())?
    }

    fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = self.commands.send(Command::Stop);
            if thread.join().is_err() {
                tracing::warn!("Windows system-audio thread stopped unexpectedly");
            }
        }
    }
}

impl Drop for WindowsSource {
    fn drop(&mut self) {
        self.stop();
    }
}

fn control(receiver: Receiver<Command>, ready: SyncSender<Result<NativeFormat, RecordingError>>) {
    let _apartment = match Apartment::enter() {
        Ok(apartment) => apartment,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let loopback = match Loopback::open() {
        Ok(loopback) => loopback,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if ready
        .send(Ok(NativeFormat {
            sample_rate: loopback.format.rate,
            channels: 1,
        }))
        .is_err()
    {
        return;
    }
    let Ok(Command::Start(mut sink, started)) = receiver.recv() else {
        return;
    };
    let started_at = host_now_ns();
    let result = audio_result(
        unsafe { loopback.client.Start() },
        "could not start Windows loopback capture",
    );
    let running = result.is_ok();
    let acknowledged = started.send(result).is_ok();
    if !running {
        return;
    }
    if acknowledged {
        run_loopback(
            &receiver,
            &loopback,
            &mut sink,
            IdleTimeline::new(loopback.format.rate, started_at),
        );
    }
    if unsafe { loopback.client.Stop() }.is_err() {
        tracing::warn!("could not stop Windows system audio");
    }
}

fn run_loopback(
    receiver: &Receiver<Command>,
    loopback: &Loopback,
    sink: &mut BlockSink,
    mut timeline: IdleTimeline,
) {
    let signal = sink.handle();
    let mut last_probe = Instant::now();
    let mut previous_changed = false;
    loop {
        match receiver.recv_timeout(Duration::from_millis(10)) {
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Ok(Command::Start(_, ready)) => {
                let _ = ready.send(Err(RecordingError::InvalidInput {
                    reason: "system-audio capture is already running",
                }));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if last_probe.elapsed() >= Duration::from_millis(500) {
            last_probe = Instant::now();
            let changed = loopback.output_changed();
            if changed && previous_changed {
                signal.signal(SourceSignal::DeviceChanged);
                return;
            }
            previous_changed = changed;
        }
        match loopback.drain(sink, &mut timeline) {
            Ok(false) => {
                if let Some((host_ns, frames)) = timeline.silence(host_now_ns()) {
                    sink.push_with(frames, host_ns, |_, out| out[0] = 0.0);
                }
            }
            Ok(true) => {}
            Err(_) => {
                signal.signal(SourceSignal::DeviceLost);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_timestamps_subtract_qpc_latency_in_nanoseconds() {
        assert_eq!(capture_host_ns(8_000, 400, 390), 7_000);
        assert_eq!(capture_host_ns(8_000, 400, 401), 8_000);
        assert_eq!(capture_host_ns(1, u64::MAX, 1), 0);
    }

    #[test]
    fn decodes_little_endian_pcm_and_rejects_nonfinite_float() {
        assert_eq!(Encoding::Pcm16.sample(&i16::MIN.to_le_bytes()), -1.0);
        assert_eq!(Encoding::Float32.sample(&0.5f32.to_le_bytes()), 0.5);
        assert_eq!(Encoding::Float32.sample(&f32::NAN.to_le_bytes()), 0.0);
    }
}
