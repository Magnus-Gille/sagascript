//! Core Audio process tap for the recording store, adapted from the prototype
//! in PR #521. The callback never allocates or waits for the writer.

use super::clock::{captured_mach_time_ns, host_now_ns, sleep_offset_ns};
use super::{BlockSink, CaptureSource, NativeFormat, SignalHandle, SourceSignal};
use crate::recording::RecordingError;
use objc2::{
    msg_send,
    rc::{autoreleasepool, Allocated, Retained},
    runtime::{AnyClass, AnyObject},
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID};
use std::cell::UnsafeCell;
use std::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const fn cc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}
#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Format {
    rate: f64,
    id: u32,
    flags: u32,
    bytes_packet: u32,
    frames_packet: u32,
    bytes_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}
#[repr(C)]
struct Buffer {
    channels: u32,
    bytes: u32,
    data: *const f32,
}
#[repr(C)]
struct BufferList {
    count: u32,
    buffers: [Buffer; 1],
}
// Keep the callback timestamp ABI tied to the SDK-generated binding. In
// particular, SMPTETime is 24 bytes and mFlags is at byte 56, not byte 48.
type Timestamp = coreaudio_sys::AudioTimeStamp;
type Proc = extern "C" fn(
    u32,
    *const Timestamp,
    *const BufferList,
    *const Timestamp,
    *mut BufferList,
    *const Timestamp,
    *mut c_void,
) -> i32;
#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyData(
        id: u32,
        addr: *const Address,
        qsize: u32,
        q: *const c_void,
        size: *mut u32,
        value: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        id: u32,
        addr: *const Address,
        qsize: u32,
        q: *const c_void,
        size: u32,
        value: *const c_void,
    ) -> i32;
    fn AudioHardwareCreateAggregateDevice(desc: *const c_void, out: *mut u32) -> i32;
    fn AudioHardwareDestroyAggregateDevice(id: u32) -> i32;
    fn AudioDeviceCreateIOProcID(
        device: u32,
        proc_: Proc,
        ctx: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn AudioDeviceDestroyIOProcID(device: u32, id: *mut c_void) -> i32;
    fn AudioDeviceStart(device: u32, id: *mut c_void) -> i32;
    fn AudioDeviceStop(device: u32, id: *mut c_void) -> i32;
}
extern "C" {
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}
type Create = unsafe extern "C" fn(*mut AnyObject, *mut u32) -> i32;
type Destroy = unsafe extern "C" fn(u32) -> i32;
fn symbol<T>(name: &CStr) -> Option<T> {
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    // SAFETY: valid symbol string, only called for the two SDK function signatures above.
    let p = unsafe { dlsym(-2isize as *mut c_void, name.as_ptr()) };
    (!p.is_null()).then(|| unsafe { std::mem::transmute_copy(&p) })
}
fn property<T: Default + Copy>(id: u32, selector: u32) -> Result<T, String> {
    let mut value = T::default();
    let mut size = std::mem::size_of::<T>() as u32;
    let addr = Address {
        selector,
        scope: cc(b"glob"),
        element: 0,
    };
    // SAFETY: address and correctly sized writable result per SDK.
    let code = unsafe {
        AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut value as *mut T).cast(),
        )
    };
    if code == 0 && size == std::mem::size_of::<T>() as u32 {
        Ok(value)
    } else {
        Err(format!("Core Audio property failed ({code})"))
    }
}
fn output_device() -> Option<u32> {
    property(1, cc(b"dOut"))
        .ok()
        .filter(|&id| id != coreaudio_sys::kAudioObjectUnknown)
}

// The process tap can start before Core Audio reports a default output.
fn output_device_changed(previous: &mut Option<u32>, current: Option<u32>) -> bool {
    match previous {
        Some(id) => current != Some(*id),
        None => {
            *previous = current;
            false
        }
    }
}
fn any<T: objc2::Message>(value: Retained<T>) -> Retained<AnyObject> {
    unsafe { Retained::cast_unchecked(value) }
}
fn dict(items: &[(&str, Retained<AnyObject>)]) -> Retained<NSDictionary<NSString, AnyObject>> {
    let keys: Vec<_> = items
        .iter()
        .map(|(key, _)| NSString::from_str(key))
        .collect();
    let refs: Vec<_> = keys.iter().map(|key| &**key).collect();
    let values: Vec<_> = items.iter().map(|(_, value)| value.clone()).collect();
    NSDictionary::from_retained_objects(&refs, &values)
}
struct Context {
    closed: AtomicBool,
    readers: AtomicUsize,
    active: AtomicBool,
    callback_collision: AtomicBool,
    data: UnsafeCell<Option<CallbackData>>,
    channels: u32,
    planar: bool,
    sleep_offset: u64,
}

struct CallbackData {
    signal: SignalHandle,
    sink: BlockSink,
}

// SAFETY: active grants only one counted callback access to the sink. Closing
// rejects new access; teardown waits for readers before dropping the sink.
unsafe impl Sync for Context {}

extern "C" fn callback(
    _device: u32,
    _now: *const Timestamp,
    input: *const BufferList,
    time: *const Timestamp,
    _output: *mut BufferList,
    _outtime: *const Timestamp,
    client: *mut c_void,
) -> i32 {
    if client.is_null() {
        return 0;
    }
    // SAFETY: initialized before registration and retained for late callbacks.
    let ctx = unsafe { &*client.cast::<Context>() };
    ctx.readers.fetch_add(1, Ordering::SeqCst);
    if !ctx.closed.load(Ordering::SeqCst) {
        if ctx.active.swap(true, Ordering::SeqCst) {
            ctx.callback_collision.store(true, Ordering::Relaxed);
        } else {
            // SAFETY: this is the only admitted active callback and is counted.
            if let Some(data) = unsafe { &mut *ctx.data.get() } {
                if ctx.callback_collision.swap(false, Ordering::Relaxed) {
                    data.signal.signal(SourceSignal::DeviceLost);
                }
                copy_input(ctx, data, input, time);
            }
            ctx.active.store(false, Ordering::SeqCst);
        }
    }
    ctx.readers.fetch_sub(1, Ordering::SeqCst);
    0
}

fn copy_input(
    ctx: &Context,
    data: &mut CallbackData,
    input: *const BufferList,
    time: *const Timestamp,
) {
    let fail = || data.signal.signal(SourceSignal::DeviceLost);
    if input.is_null() || time.is_null() {
        fail();
        return;
    }
    // SAFETY: audio and time pointers belong to Core Audio for this callback.
    let (list, time) = unsafe { (&*input, &*time) };
    if time.mFlags & coreaudio_sys::kAudioTimeStampHostTimeValid == 0 {
        fail();
        return;
    }
    if list.count == 0 {
        return;
    }
    let count = if ctx.planar { ctx.channels } else { 1 };
    if list.count != count || count > 32 {
        fail();
        return;
    }
    // SAFETY: the C trailing array contains list.count audio buffers.
    let buffers = unsafe { std::slice::from_raw_parts(list.buffers.as_ptr(), count as usize) };
    let channels = if ctx.planar { 1 } else { ctx.channels };
    if buffers
        .iter()
        .any(|b| b.channels != channels || b.bytes % 4 != 0)
    {
        fail();
        return;
    }
    if buffers.iter().all(|b| b.bytes == 0) {
        return;
    }
    if buffers
        .iter()
        .any(|b| b.data.is_null() || !b.data.is_aligned() || b.bytes != buffers[0].bytes)
    {
        fail();
        return;
    }
    let samples = buffers[0].bytes as usize / 4;
    if !samples.is_multiple_of(channels as usize) {
        fail();
        return;
    }
    let frames = samples / channels as usize;
    let host_ns = captured_mach_time_ns(time.mHostTime, ctx.sleep_offset);
    data.sink.push_with(frames, host_ns, |frame, out| {
        let mut sum = 0.0;
        for channel in 0..ctx.channels as usize {
            // SAFETY: plane counts, stride and byte sizes were checked above.
            sum += unsafe {
                if ctx.planar {
                    *buffers[channel].data.add(frame)
                } else {
                    *buffers[0].data.add(frame * ctx.channels as usize + channel)
                }
            };
        }
        out[0] = sum / ctx.channels as f32;
    });
}

struct Tap {
    tap: u32,
    description: Retained<AnyObject>,
    format: Format,
    running: bool,
    aggregate: u32,
    proc: *mut c_void,
    context: *mut Context,
    destroy: Destroy,
}

impl Tap {
    fn prepare() -> Result<Self, String> {
        let _ = host_now_ns();
        let create: Create = symbol(c"AudioHardwareCreateProcessTap")
            .ok_or("System audio needs macOS 14.2 or later")?;
        let destroy: Destroy =
            symbol(c"AudioHardwareDestroyProcessTap").ok_or("Process tap API unavailable")?;
        let class = AnyClass::get(c"CATapDescription").ok_or("Process tap class unavailable")?;
        // Exclude this process's own playback from the system track.
        let pid = std::process::id() as i32;
        let mut own = 0u32;
        let mut size = 4;
        let addr = Address {
            selector: cc(b"id2p"),
            scope: cc(b"glob"),
            element: 0,
        };
        let status = unsafe {
            AudioObjectGetPropertyData(
                1,
                &addr,
                4,
                (&pid as *const i32).cast(),
                &mut size,
                (&mut own as *mut u32).cast(),
            )
        };
        let excluded = if status == 0 && own != 0 {
            NSArray::from_retained_slice(&[NSNumber::new_u32(own)])
        } else {
            NSArray::new()
        };
        let description: Retained<AnyObject> = unsafe {
            let allocated: Allocated<AnyObject> = msg_send![class, alloc];
            msg_send![allocated,initStereoGlobalTapButExcludeProcesses:&*excluded]
        };
        let uuid = NSUUID::new();
        unsafe {
            let _: () = msg_send![&*description,setUUID:&*uuid];
            let _: () = msg_send![&*description,setName:&*NSString::from_str("Sagascript recording system audio")];
            let _: () = msg_send![&*description,setPrivate:true];
            let _: () = msg_send![&*description,setMuteBehavior:0isize];
        }
        let mut tap = 0;
        let result = unsafe { create(Retained::as_ptr(&description) as *mut AnyObject, &mut tap) };
        if result != 0 {
            return Err(format!(
                "System audio could not start ({result}). Check System Audio Recording permission."
            ));
        }
        let mut owned = Self {
            tap,
            description,
            format: Format::default(),
            running: false,
            aggregate: 0,
            proc: ptr::null_mut(),
            context: ptr::null_mut(),
            destroy,
        };
        let format: Format = property(tap, cc(b"tfmt"))?;
        if format.id != cc(b"lpcm")
            || format.bits != 32
            || format.flags & 1 == 0
            || !(8_000.0..=192_000.0).contains(&format.rate)
            || format.rate.fract() != 0.0
            || format.channels == 0
            || format.channels > 32
        {
            return Err("Unsupported system-audio format".into());
        }
        let tap_desc = dict(&[
            ("uid", any(uuid.UUIDString())),
            ("drift", any(NSNumber::new_bool(true))),
        ]);
        let aggregate_description = dict(&[
            ("uid", any(NSUUID::new().UUIDString())),
            (
                "name",
                any(NSString::from_str("Sagascript private recording tap")),
            ),
            ("private", any(NSNumber::new_bool(true))),
            ("taps", any(NSArray::from_retained_slice(&[tap_desc]))),
        ]);
        // A tap-only aggregate cannot include headset microphone inputs. No physical subdevice.
        let result = unsafe {
            AudioHardwareCreateAggregateDevice(
                Retained::as_ptr(&aggregate_description).cast(),
                &mut owned.aggregate,
            )
        };
        if result != 0 {
            return Err(format!("System audio aggregate failed ({result})"));
        }
        owned.format = format;
        Ok(owned)
    }

    fn start(&mut self, sink: BlockSink) -> Result<(), RecordingError> {
        let context = Box::new(Context {
            closed: AtomicBool::new(false),
            readers: AtomicUsize::new(0),
            active: AtomicBool::new(false),
            callback_collision: AtomicBool::new(false),
            data: UnsafeCell::new(Some(CallbackData {
                signal: sink.handle(),
                sink,
            })),
            channels: self.format.channels,
            planar: self.format.flags & 32 != 0,
            sleep_offset: sleep_offset_ns().unwrap_or_default(),
        });
        self.context = Box::into_raw(context);
        let result = unsafe {
            AudioDeviceCreateIOProcID(
                self.aggregate,
                callback,
                self.context.cast(),
                &mut self.proc,
            )
        };
        if result != 0 {
            tracing::warn!(result, "Registering system audio callback failed");
            return Err(RecordingError::SourceUnavailable {
                reason: "Core Audio could not register system audio",
            });
        }
        // A successfully created IOProc can still have no capture permission.
        // Reapplying this tap's own description exercises the permission boundary.
        let tap_description = Retained::as_ptr(&self.description);
        let address = Address {
            selector: cc(b"tdsc"),
            scope: cc(b"glob"),
            element: 0,
        };
        let permission = unsafe {
            AudioObjectSetPropertyData(
                self.tap,
                &address,
                0,
                ptr::null(),
                std::mem::size_of_val(&tap_description) as u32,
                (&tap_description as *const *const AnyObject).cast(),
            )
        };
        if permission != 0 {
            tracing::warn!(permission, "System Audio Recording permission check failed");
            return Err(RecordingError::SystemAudioPermissionDenied);
        }
        let result = unsafe { AudioDeviceStart(self.aggregate, self.proc) };
        if result != 0 {
            tracing::warn!(result, "Starting system audio failed");
            return Err(RecordingError::SourceUnavailable {
                reason: "Core Audio could not start system audio; check System Audio Recording in System Settings",
            });
        }
        self.running = true;
        Ok(())
    }
}
impl Drop for Tap {
    fn drop(&mut self) {
        // SAFETY: reverse construction order. Context remains a small inert tombstone:
        // SDK provides no callback quiescence guarantee. It never retains PCM or a sender.
        unsafe {
            if !self.context.is_null() {
                (*self.context).closed.store(true, Ordering::SeqCst);
            }
            if !self.proc.is_null() {
                let stopped = if self.running {
                    AudioDeviceStop(self.aggregate, self.proc)
                } else {
                    0
                };
                let removed = AudioDeviceDestroyIOProcID(self.aggregate, self.proc);
                if stopped != 0 || removed != 0 {
                    tracing::warn!(stopped, removed, "System audio tap stop/unregister failed");
                }
            }
            if self.aggregate != 0 {
                let status = AudioHardwareDestroyAggregateDevice(self.aggregate);
                if status != 0 {
                    tracing::warn!(status, "System audio aggregate cleanup failed");
                }
            }
            if self.tap != 0 {
                let status = (self.destroy)(self.tap);
                if status != 0 {
                    tracing::warn!(status, "System audio process tap cleanup failed");
                }
            }
            if !self.context.is_null() {
                while (*self.context).readers.load(Ordering::SeqCst) != 0 {
                    std::thread::yield_now();
                }
                drop((*(*self.context).data.get()).take());
            }
        }
    }
}

enum Command {
    Start(BlockSink, SyncSender<Result<(), RecordingError>>),
    Stop,
}

pub(super) struct MacSource {
    format: NativeFormat,
    commands: SyncSender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl MacSource {
    pub(super) fn open() -> Result<Self, RecordingError> {
        let (commands, receiver) = mpsc::sync_channel(1);
        let (ready, opened) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("recording-system-macos".into())
            .spawn(move || control(receiver, ready))
            .map_err(|_| RecordingError::SourceUnavailable {
                reason: "could not start the macOS system-audio thread",
            })?;
        match opened.recv() {
            Ok(Ok(format)) => Ok(Self {
                format,
                commands,
                thread: Some(thread),
            }),
            result => {
                let _ = thread.join();
                match result {
                    Ok(Err(error)) => Err(error),
                    _ => Err(RecordingError::SourceUnavailable {
                        reason: "the macOS system-audio thread stopped during setup",
                    }),
                }
            }
        }
    }
}

impl CaptureSource for MacSource {
    fn format(&self) -> NativeFormat {
        self.format
    }

    fn device_name(&self) -> Option<String> {
        None
    }

    fn start(&mut self, sink: BlockSink) -> Result<(), RecordingError> {
        let (ready, started) = mpsc::sync_channel(1);
        let early_exit = || RecordingError::SourceUnavailable {
            reason: "the macOS system-audio thread stopped during capture setup",
        };
        self.commands
            .send(Command::Start(sink, ready))
            .map_err(|_| early_exit())?;
        started.recv().map_err(|_| early_exit())?
    }

    fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = self.commands.send(Command::Stop);
            if thread.join().is_err() {
                tracing::warn!("macOS system-audio thread stopped unexpectedly");
            }
        }
    }
}

impl Drop for MacSource {
    fn drop(&mut self) {
        self.stop();
    }
}

fn control(receiver: Receiver<Command>, ready: SyncSender<Result<NativeFormat, RecordingError>>) {
    let mut tap = match autoreleasepool(|_| Tap::prepare()) {
        Ok(tap) => tap,
        Err(error) => {
            tracing::warn!("{error}");
            let _ = ready.send(Err(RecordingError::SourceUnavailable {
                reason: "Core Audio could not prepare system audio; check System Audio Recording in System Settings",
            }));
            return;
        }
    };
    let mut output = output_device();
    let format = NativeFormat {
        sample_rate: tap.format.rate as u32,
        channels: 1,
    };
    if ready.send(Ok(format)).is_err() {
        return;
    }
    let Ok(Command::Start(sink, started)) = receiver.recv() else {
        return;
    };
    let signal = sink.handle();
    let result = autoreleasepool(|_| tap.start(sink));
    let started_ok = result.is_ok();
    if started.send(result).is_err() || !started_ok {
        return;
    }
    loop {
        match receiver.recv_timeout(Duration::from_millis(500)) {
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Ok(Command::Start(_, ready)) => {
                let _ = ready.send(Err(RecordingError::InvalidInput {
                    reason: "system-audio capture is already running",
                }));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if output_device_changed(&mut output, output_device()) {
                    signal.signal(SourceSignal::DeviceChanged);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn watches_changes_after_the_first_available_output_device() {
        let mut output = None;
        assert!(!output_device_changed(&mut output, None));
        assert!(!output_device_changed(&mut output, Some(41)));
        assert!(!output_device_changed(&mut output, Some(41)));
        assert!(output_device_changed(&mut output, Some(94)));
    }

    #[test]
    fn reports_loss_of_a_known_output_device() {
        let mut output = Some(41);
        assert!(output_device_changed(&mut output, None));
    }

    #[test]
    fn callback_layout_matches_the_compiled_macos_sdk() {
        assert_eq!(
            size_of::<Address>(),
            size_of::<coreaudio_sys::AudioObjectPropertyAddress>()
        );
        assert_eq!(
            size_of::<Format>(),
            size_of::<coreaudio_sys::AudioStreamBasicDescription>()
        );
        assert_eq!(size_of::<Buffer>(), size_of::<coreaudio_sys::AudioBuffer>());
        assert_eq!(
            align_of::<Buffer>(),
            align_of::<coreaudio_sys::AudioBuffer>()
        );
        assert_eq!(
            offset_of!(BufferList, buffers),
            offset_of!(coreaudio_sys::AudioBufferList, mBuffers)
        );
        assert_eq!(
            offset_of!(Buffer, data),
            offset_of!(coreaudio_sys::AudioBuffer, mData)
        );
    }
}
