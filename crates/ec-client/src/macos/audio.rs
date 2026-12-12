//! Low-latency CoreAudio (AudioUnit HAL/DefaultOutput) playback and device discovery
//! for the macOS station.
//!
//! Runs inside the shared epoch-isolated [`crate::audio_worker::AudioWorker`]. The
//! CoreAudio render callback is strictly real-time safe: it reads from a lock-free
//! SPSC ring buffer with zero allocations and zero mutexes.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2_core_audio::{
    AudioObjectAddPropertyListenerBlock, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
    AudioObjectID, AudioObjectPropertyAddress, AudioObjectRemovePropertyListenerBlock,
    kAudioDevicePropertyDeviceNameCFString, kAudioDevicePropertyStreamConfiguration,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
    kAudioObjectUnknown,
};
use objc2_core_audio_types::{AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp};
use objc2_core_foundation::{CFRetained, CFString};

use crate::audio_worker::{AudioOutput, AudioWorker};
use crate::jitter::{Jitter, Verdict};
use crate::network::Wake;

/// CoreAudio system object ID (`kAudioObjectSystemObject` typed as `AudioObjectID`).
const SYSTEM_OBJECT: AudioObjectID = kAudioObjectSystemObject as AudioObjectID;

/// CoreAudio scopes.
const SCOPE_INPUT: u32 = 0x696e_7074; // 'inpt'
const SCOPE_OUTPUT: u32 = 0x6f75_7470; // 'outp'

/// AudioUnit / AudioComponent constants (AudioToolbox).
const K_AUDIO_UNIT_TYPE_OUTPUT: u32 = 0x6175_6f75; // 'auou'
const K_AUDIO_UNIT_SUBTYPE_DEFAULT_OUTPUT: u32 = 0x6465_6620; // 'def '
const K_AUDIO_UNIT_SUBTYPE_HAL_OUTPUT: u32 = 0x6168_616c; // 'ahal'
const K_AUDIO_UNIT_MANUFACTURER_APPLE: u32 = 0x6170_706c; // 'appl'

const K_AUDIO_UNIT_SCOPE_GLOBAL: u32 = 0;
const K_AUDIO_UNIT_SCOPE_INPUT: u32 = 1;

const K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT: u32 = 8;
const K_AUDIO_UNIT_PROPERTY_SET_RENDER_CALLBACK: u32 = 23;
const K_AUDIO_OUTPUT_UNIT_PROPERTY_CURRENT_DEVICE: u32 = 2000;

const K_AUDIO_FORMAT_LINEAR_PCM: u32 = 0x6c70_636d; // 'lpcm'
const K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
const K_AUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;

/// 48 kHz stereo i16: 96 samples (192 bytes) per millisecond.
const SAMPLES_PER_MS: usize = 48 * 2;
/// Ring capacity in i16 samples (power of 2): 32768 samples = ~341 ms at 48 kHz stereo.
const RING_CAP: usize = 32_768;
const RING_MASK: usize = RING_CAP - 1;

#[repr(C)]
struct AudioComponentDescription {
    component_type: u32,
    component_sub_type: u32,
    component_manufacturer: u32,
    component_flags: u32,
    component_flags_mask: u32,
}

type AudioComponent = *mut c_void;
type AudioUnit = *mut c_void;
type AudioUnitRenderActionFlags = u32;

type AURenderCallback = unsafe extern "C-unwind" fn(
    in_ref_con: *mut c_void,
    io_action_flags: *mut AudioUnitRenderActionFlags,
    in_time_stamp: *const AudioTimeStamp,
    in_bus_number: u32,
    in_number_frames: u32,
    io_data: *mut AudioBufferList,
) -> i32;

#[repr(C)]
struct AURenderCallbackStruct {
    input_proc: AURenderCallback,
    input_proc_ref_con: *mut c_void,
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C-unwind" {
    fn AudioComponentFindNext(
        in_component: AudioComponent,
        in_desc: *const AudioComponentDescription,
    ) -> AudioComponent;
    fn AudioComponentInstanceNew(in_component: AudioComponent, out_instance: *mut AudioUnit) -> i32;
    fn AudioComponentInstanceDispose(in_instance: AudioUnit) -> i32;
    fn AudioUnitInitialize(in_unit: AudioUnit) -> i32;
    fn AudioUnitUninitialize(in_unit: AudioUnit) -> i32;
    fn AudioUnitSetProperty(
        in_unit: AudioUnit,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        in_data: *const c_void,
        in_data_size: u32,
    ) -> i32;
    fn AudioOutputUnitStart(ci: AudioUnit) -> i32;
    fn AudioOutputUnitStop(ci: AudioUnit) -> i32;
}

/// Lock-free single-producer / single-consumer ring buffer for interleaved 48 kHz stereo `i16`.
///
/// Producer: `AudioWorker` thread (`push`, `clear`). Only writes `write` and `flush_to`.
/// Consumer: CoreAudio real-time render callback (`pop_into`). Only writes `read`.
struct PcmRing {
    buf: Box<[UnsafeCell<i16>; RING_CAP]>,
    read: AtomicUsize,
    write: AtomicUsize,
    /// Producer-set logical read floor: samples before `flush_to` are discarded by the consumer
    /// before reading, without the producer ever mutating `read` concurrently with the callback.
    flush_to: AtomicUsize,
}

// SAFETY: Single producer owns `write`/`flush_to` and slots `[write..read+CAP)`; single consumer
// owns `read` and slots `[read..write)`. Synchronized by Acquire/Release atomics.
unsafe impl Sync for PcmRing {}
unsafe impl Send for PcmRing {}

impl PcmRing {
    fn new() -> Self {
        let vec: Vec<UnsafeCell<i16>> = (0..RING_CAP).map(|_| UnsafeCell::new(0)).collect();
        let boxed: Box<[UnsafeCell<i16>; RING_CAP]> =
            vec.into_boxed_slice().try_into().unwrap_or_else(|_| unreachable!());
        Self {
            buf: boxed,
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
            flush_to: AtomicUsize::new(0),
        }
    }

    /// Unflushed readable samples currently waiting in the ring.
    fn len(&self) -> usize {
        let w = self.write.load(Ordering::Acquire);
        let r = self.read.load(Ordering::Acquire);
        let f = self.flush_to.load(Ordering::Acquire);
        let from_r = w.wrapping_sub(r);
        let from_f = w.wrapping_sub(f);
        from_r.min(from_f)
    }

    /// Logically discards all currently queued samples without mutating `read` from the producer.
    fn clear(&self) {
        let w = self.write.load(Ordering::Relaxed);
        self.flush_to.store(w, Ordering::Release);
    }

    /// Pushes interleaved stereo samples. Never overwrites unread slots (`r..w`).
    fn push(&self, samples: &[i16]) -> usize {
        let r = self.read.load(Ordering::Acquire);
        let w = self.write.load(Ordering::Relaxed);
        let used = w.wrapping_sub(r);
        let free = RING_CAP.saturating_sub(used);
        let n = samples.len().min(free);
        for (i, &s) in samples[..n].iter().enumerate() {
            let idx = w.wrapping_add(i) & RING_MASK;
            // SAFETY: exclusive producer owns `[w, w + n)` because `n <= RING_CAP - (w - r)`.
            unsafe {
                *self.buf[idx].get() = s;
            }
        }
        self.write.store(w.wrapping_add(n), Ordering::Release);
        n
    }

    /// Consumer-only: drains any pending flush without outputting samples (called when paused).
    fn drain_flush(&self) {
        // Load `flush_to` BEFORE `write`: producer always publishes `write` (Release) before
        // `flush_to = write` (Release), so Acquire on `flush_to` followed by Acquire on `write`
        // guarantees `w >= f` (no modular underflow that could skip a flush).
        let f = self.flush_to.load(Ordering::Acquire);
        let w = self.write.load(Ordering::Acquire);
        let mut r = self.read.load(Ordering::Relaxed);
        if w.wrapping_sub(f) < w.wrapping_sub(r) {
            r = f;
            self.read.store(r, Ordering::Release);
        }
    }

    /// Consumer pop: applies any pending flush, copies up to `out.len()` samples, and zero-fills remainder.
    fn pop_into(&self, out: &mut [i16]) -> usize {
        // Load `flush_to` BEFORE `write` so `w` is always at least `f`.
        let f = self.flush_to.load(Ordering::Acquire);
        let w = self.write.load(Ordering::Acquire);
        let mut r = self.read.load(Ordering::Relaxed);
        if w.wrapping_sub(f) < w.wrapping_sub(r) {
            r = f;
        }
        let avail = w.wrapping_sub(r);
        let n = out.len().min(avail);
        for (i, dst) in out[..n].iter_mut().enumerate() {
            let idx = r.wrapping_add(i) & RING_MASK;
            // SAFETY: consumer owns `[r, r + n)` because `n <= w - r`.
            *dst = unsafe { *self.buf[idx].get() };
        }
        if n < out.len() {
            out[n..].fill(0);
        }
        self.read.store(r.wrapping_add(n), Ordering::Release);
        n
    }
}

struct CallbackState {
    ring: PcmRing,
    playing: AtomicBool,
}

unsafe extern "C-unwind" fn render_callback(
    in_ref_con: *mut c_void,
    _io_action_flags: *mut AudioUnitRenderActionFlags,
    _in_time_stamp: *const AudioTimeStamp,
    _in_bus_number: u32,
    in_number_frames: u32,
    io_data: *mut AudioBufferList,
) -> i32 {
    if in_ref_con.is_null() || io_data.is_null() {
        return 0;
    }
    // SAFETY: `in_ref_con` is kept alive by `CoreAudioStream` until after `AudioOutputUnitStop`
    // and `AudioComponentInstanceDispose`; `io_data` is provided by CoreAudio for this callback.
    unsafe {
        let state = &*in_ref_con.cast::<CallbackState>();
        let list = &mut *io_data;
        if list.mNumberBuffers == 0 {
            return 0;
        }
        let buf = &mut list.mBuffers[0];
        if buf.mData.is_null() || buf.mDataByteSize == 0 {
            return 0;
        }
        let requested_samples =
            (in_number_frames as usize * 2).min(buf.mDataByteSize as usize / std::mem::size_of::<i16>());
        let out = std::slice::from_raw_parts_mut(buf.mData.cast::<i16>(), requested_samples);
        if !state.playing.load(Ordering::Acquire) {
            state.ring.drain_flush();
            out.fill(0);
        } else {
            state.ring.pop_into(out);
        }
    }
    0
}

struct CoreAudioStream {
    unit: AudioUnit,
    started: bool,
    initialized: bool,
    state: Arc<CallbackState>,
    jitter: Jitter,
    unmuted: bool,
    bound_device: u32,
}

// SAFETY: `CoreAudioStream` is owned exclusively by the single `AudioWorker` thread.
unsafe impl Send for CoreAudioStream {}

impl CoreAudioStream {
    fn open(device_id: u32) -> Result<Self, String> {
        let subtype = if device_id == 0 {
            K_AUDIO_UNIT_SUBTYPE_DEFAULT_OUTPUT
        } else {
            K_AUDIO_UNIT_SUBTYPE_HAL_OUTPUT
        };
        let desc = AudioComponentDescription {
            component_type: K_AUDIO_UNIT_TYPE_OUTPUT,
            component_sub_type: subtype,
            component_manufacturer: K_AUDIO_UNIT_MANUFACTURER_APPLE,
            component_flags: 0,
            component_flags_mask: 0,
        };
        // SAFETY: AudioToolbox calls with valid pointers; `stream` handles cleanup on any error path.
        unsafe {
            let comp = AudioComponentFindNext(ptr::null_mut(), &desc);
            if comp.is_null() {
                return Err("AudioComponentFindNext found no output AudioUnit".into());
            }
            let mut unit: AudioUnit = ptr::null_mut();
            let status = AudioComponentInstanceNew(comp, &mut unit);
            if status != 0 || unit.is_null() {
                return Err(format!("AudioComponentInstanceNew failed: OSStatus {status}"));
            }
            let state = Arc::new(CallbackState { ring: PcmRing::new(), playing: AtomicBool::new(false) });
            let mut stream = Self {
                unit,
                started: false,
                initialized: false,
                state,
                jitter: Jitter::new(Instant::now()),
                unmuted: false,
                bound_device: device_id,
            };

            if device_id != 0 {
                let dev: AudioObjectID = device_id;
                let status = AudioUnitSetProperty(
                    stream.unit,
                    K_AUDIO_OUTPUT_UNIT_PROPERTY_CURRENT_DEVICE,
                    K_AUDIO_UNIT_SCOPE_GLOBAL,
                    0,
                    ptr::from_ref(&dev).cast::<c_void>(),
                    std::mem::size_of::<AudioObjectID>() as u32,
                );
                if status != 0 {
                    return Err(format!("AudioUnitSetProperty(CurrentDevice={device_id}) failed: {status}"));
                }
            }

            let asbd = AudioStreamBasicDescription {
                mSampleRate: 48_000.0,
                mFormatID: K_AUDIO_FORMAT_LINEAR_PCM,
                mFormatFlags: K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER | K_AUDIO_FORMAT_FLAG_IS_PACKED,
                mBytesPerPacket: 4,
                mFramesPerPacket: 1,
                mBytesPerFrame: 4,
                mChannelsPerFrame: 2,
                mBitsPerChannel: 16,
                mReserved: 0,
            };
            let status = AudioUnitSetProperty(
                stream.unit,
                K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT,
                K_AUDIO_UNIT_SCOPE_INPUT,
                0,
                ptr::from_ref(&asbd).cast::<c_void>(),
                std::mem::size_of::<AudioStreamBasicDescription>() as u32,
            );
            if status != 0 {
                return Err(format!("AudioUnitSetProperty(StreamFormat) failed: OSStatus {status}"));
            }

            let cb = AURenderCallbackStruct {
                input_proc: render_callback,
                input_proc_ref_con: Arc::as_ptr(&stream.state).cast_mut().cast::<c_void>(),
            };
            let status = AudioUnitSetProperty(
                stream.unit,
                K_AUDIO_UNIT_PROPERTY_SET_RENDER_CALLBACK,
                K_AUDIO_UNIT_SCOPE_INPUT,
                0,
                ptr::from_ref(&cb).cast::<c_void>(),
                std::mem::size_of::<AURenderCallbackStruct>() as u32,
            );
            if status != 0 {
                return Err(format!("AudioUnitSetProperty(SetRenderCallback) failed: OSStatus {status}"));
            }

            let status = AudioUnitInitialize(stream.unit);
            if status != 0 {
                return Err(format!("AudioUnitInitialize failed: OSStatus {status}"));
            }
            stream.initialized = true;

            let status = AudioOutputUnitStart(stream.unit);
            if status != 0 {
                return Err(format!("AudioOutputUnitStart failed: OSStatus {status}"));
            }
            stream.started = true;
            Ok(stream)
        }
    }

    fn mute(&mut self, muted: bool) {
        self.state.playing.store(false, Ordering::Release);
        self.state.ring.clear();
        self.jitter.restart();
        self.unmuted = !muted;
    }

    fn play(&mut self, pcm: &[i16]) {
        if !self.unmuted {
            return;
        }
        let packet_ms = (pcm.len() / SAMPLES_PER_MS) as u32;
        let queued_samples = self.state.ring.len();
        let queued_ms = queued_samples.div_ceil(SAMPLES_PER_MS) as u32;
        let resume = match self.jitter.arrive(queued_ms, packet_ms, Instant::now()) {
            Verdict::Drop => return,
            Verdict::Refill => {
                self.state.playing.store(false, Ordering::Release);
                false
            }
            Verdict::Play { resume } => resume,
        };
        // Push before resuming playback so the real-time callback never pulls an under-filled buffer.
        self.state.ring.push(pcm);
        if resume {
            self.state.playing.store(true, Ordering::Release);
        }
    }

    fn jitter(&self) -> (u32, u32) {
        (self.jitter.target_ms(), self.jitter.underruns())
    }
}

impl Drop for CoreAudioStream {
    fn drop(&mut self) {
        self.state.playing.store(false, Ordering::Release);
        // SAFETY: Stop and dispose the AudioUnit before `self.state` drops.
        unsafe {
            if self.started {
                let _ = AudioOutputUnitStop(self.unit);
            }
            if self.initialized {
                let _ = AudioUnitUninitialize(self.unit);
            }
            if !self.unit.is_null() {
                let _ = AudioComponentInstanceDispose(self.unit);
            }
        }
    }
}

#[derive(Default)]
struct CoreAudioOutput {
    stream: Option<CoreAudioStream>,
}

impl AudioOutput for CoreAudioOutput {
    fn default_device_id(&self) -> u32 {
        0
    }

    fn open(&mut self, device_id: u32) -> Result<u32, String> {
        self.stream = None;
        let stream = CoreAudioStream::open(device_id)?;
        let bound = stream.bound_device;
        self.stream = Some(stream);
        Ok(bound)
    }

    fn close(&mut self) {
        self.stream = None;
    }

    fn is_open(&self) -> bool {
        self.stream.is_some()
    }

    fn mute(&mut self, muted: bool) {
        if let Some(stream) = &mut self.stream {
            stream.mute(muted);
        }
    }

    fn play(&mut self, pcm: &[i16]) -> Result<(), String> {
        if let Some(stream) = &mut self.stream {
            stream.play(pcm);
        }
        Ok(())
    }

    fn jitter(&self) -> Option<(u32, u32)> {
        self.stream.as_ref().map(CoreAudioStream::jitter)
    }
}

/// Starts the dedicated macOS CoreAudio playback worker thread.
pub fn start_audio_worker() -> AudioWorker {
    AudioWorker::start_with(CoreAudioOutput::default())
}

fn prop_addr(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn device_has_channels(device: AudioObjectID, scope: u32) -> bool {
    let addr = prop_addr(kAudioDevicePropertyStreamConfiguration, scope);
    let mut bytes = 0u32;
    // SAFETY: querying CoreAudio stream configuration size for a live AudioObjectID.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            device,
            NonNull::from(&addr),
            0,
            ptr::null(),
            NonNull::from(&mut bytes),
        )
    };
    if status != 0 || (bytes as usize) < std::mem::size_of::<AudioBufferList>() {
        return false;
    }
    let mut storage = vec![0u64; (bytes as usize).div_ceil(8)];
    let mut size = bytes;
    // SAFETY: `storage` is 8-byte aligned and holds at least `size` bytes.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            NonNull::from(&addr),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::new_unchecked(storage.as_mut_ptr().cast::<c_void>()),
        )
    };
    if status != 0 {
        return false;
    }
    // SAFETY: CoreAudio populated `AudioBufferList` into `storage`.
    unsafe {
        let list = &*storage.as_ptr().cast::<AudioBufferList>();
        let buffers = std::slice::from_raw_parts(list.mBuffers.as_ptr(), list.mNumberBuffers as usize);
        buffers.iter().any(|b| b.mNumberChannels > 0)
    }
}

fn device_name(device: AudioObjectID) -> Option<String> {
    let addr = prop_addr(kAudioDevicePropertyDeviceNameCFString, kAudioObjectPropertyScopeGlobal);
    let mut cf_ptr: *const CFString = ptr::null();
    let mut size = std::mem::size_of::<*const CFString>() as u32;
    // SAFETY: reading CFStringRef property owned (+1 retained) by caller.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            NonNull::from(&addr),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut cf_ptr).cast::<c_void>(),
        )
    };
    if status != 0 || cf_ptr.is_null() {
        return None;
    }
    // SAFETY: CoreAudio GetPropertyData returns +1 retained CFString.
    let s = unsafe { CFRetained::from_raw(NonNull::new_unchecked(cf_ptr.cast_mut())) };
    let text = s.to_string();
    (!text.is_empty()).then_some(text)
}

fn devices_with_ids(recording: bool) -> Vec<(AudioObjectID, String)> {
    let addr = prop_addr(kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
    let mut bytes = 0u32;
    // SAFETY: querying device list size on `kAudioObjectSystemObject`.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            SYSTEM_OBJECT,
            NonNull::from(&addr),
            0,
            ptr::null(),
            NonNull::from(&mut bytes),
        )
    };
    if status != 0 || bytes == 0 {
        return Vec::new();
    }
    let count = bytes as usize / std::mem::size_of::<AudioObjectID>();
    let mut ids = vec![kAudioObjectUnknown; count];
    let mut size = bytes;
    // SAFETY: `ids` holds `count` `AudioObjectID`s.
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            NonNull::from(&addr),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::new_unchecked(ids.as_mut_ptr().cast::<c_void>()),
        )
    };
    if status != 0 {
        return Vec::new();
    }
    let scope = if recording { SCOPE_INPUT } else { SCOPE_OUTPUT };
    ids.into_iter()
        .filter(|&id| id != kAudioObjectUnknown && device_has_channels(id, scope))
        .filter_map(|id| device_name(id).map(|name| (id, name)))
        .collect()
}

/// Names of macOS CoreAudio playback (`recording = false`) or recording (`recording = true`) devices.
pub fn audio_devices(recording: bool) -> Vec<String> {
    devices_with_ids(recording).into_iter().map(|(_, name)| name).collect()
}

/// Resolves an optional configured output device name to a CoreAudio `AudioObjectID` (or `0` for default).
pub fn resolve_output_device(device: Option<&str>) -> (u32, Option<String>) {
    match device {
        None => (0, None),
        Some(name) => match devices_with_ids(false).into_iter().find(|(_, n)| n == name) {
            Some((id, _)) => (id, None),
            None => (0, Some(format!("audio output {name:?} is not available; using the default"))),
        },
    }
}

/// Watches CoreAudio hardware device list and default output device changes, setting `changed`
/// and invoking `wake` so the station refreshes devices / follows hotplug cleanly.
pub struct AudioHotplugWatcher {
    changed: Arc<AtomicBool>,
    block: RcBlock<dyn Fn(u32, NonNull<AudioObjectPropertyAddress>)>,
    devices_addr: AudioObjectPropertyAddress,
    default_addr: AudioObjectPropertyAddress,
    installed_devices: bool,
    installed_default: bool,
}

impl AudioHotplugWatcher {
    pub fn start(wake: Wake) -> Self {
        let changed = Arc::new(AtomicBool::new(false));
        let flag = changed.clone();
        let block = RcBlock::new(move |_num: u32, _addrs: NonNull<AudioObjectPropertyAddress>| {
            flag.store(true, Ordering::Release);
            wake();
        });
        let devices_addr = prop_addr(kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
        let default_addr =
            prop_addr(kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal);
        let queue = DispatchQueue::global_queue(dispatch2::GlobalQueueIdentifier::Priority(
            dispatch2::DispatchQueueGlobalPriority::Default,
        ));
        // SAFETY: `block` stays owned by `self` until `Drop` removes both listeners.
        let installed_devices = unsafe {
            AudioObjectAddPropertyListenerBlock(
                SYSTEM_OBJECT,
                NonNull::from(&devices_addr),
                Some(&queue),
                &*block as *const _ as *mut _,
            ) == 0
        };
        let installed_default = unsafe {
            AudioObjectAddPropertyListenerBlock(
                SYSTEM_OBJECT,
                NonNull::from(&default_addr),
                Some(&queue),
                &*block as *const _ as *mut _,
            ) == 0
        };
        Self { changed, block, devices_addr, default_addr, installed_devices, installed_default }
    }

    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }
}

impl Drop for AudioHotplugWatcher {
    fn drop(&mut self) {
        let queue = DispatchQueue::global_queue(dispatch2::GlobalQueueIdentifier::Priority(
            dispatch2::DispatchQueueGlobalPriority::Default,
        ));
        // SAFETY: removing the exact listener block registered in `start`.
        unsafe {
            if self.installed_devices {
                let _ = AudioObjectRemovePropertyListenerBlock(
                    SYSTEM_OBJECT,
                    NonNull::from(&self.devices_addr),
                    Some(&queue),
                    &*self.block as *const _ as *mut _,
                );
            }
            if self.installed_default {
                let _ = AudioObjectRemovePropertyListenerBlock(
                    SYSTEM_OBJECT,
                    NonNull::from(&self.default_addr),
                    Some(&queue),
                    &*self.block as *const _ as *mut _,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_ring_handles_wraparound_partial_reads_and_clear() {
        let ring = PcmRing::new();
        assert_eq!(ring.len(), 0);
        let chunk: Vec<i16> = (0..1000).map(|i| i as i16).collect();
        let mut out = vec![0i16; 1000];
        // Wrap around the 32768-sample ring multiple times.
        for round in 0..50 {
            assert_eq!(ring.push(&chunk), 1000, "round {round}");
            assert_eq!(ring.len(), 1000);
            assert_eq!(ring.pop_into(&mut out), 1000);
            assert_eq!(out, chunk);
            assert_eq!(ring.len(), 0);
        }
        // Underrun fills trailing samples with zero.
        ring.push(&[11, 22, 33]);
        let mut bigger = vec![99i16; 6];
        assert_eq!(ring.pop_into(&mut bigger), 3);
        assert_eq!(bigger, [11, 22, 33, 0, 0, 0]);
        // Clear drops queued audio immediately.
        ring.push(&chunk);
        ring.clear();
        assert_eq!(ring.len(), 0);
        let mut zeroed = vec![7i16; 8];
        assert_eq!(ring.pop_into(&mut zeroed), 0);
        assert_eq!(zeroed, [0; 8]);
    }

    #[test]
    fn enumerates_coreaudio_devices_without_error() {
        let outputs = audio_devices(false);
        let inputs = audio_devices(true);
        eprintln!("macOS CoreAudio outputs: {outputs:?}, inputs: {inputs:?}");
        assert_eq!(resolve_output_device(None), (0, None));
        let (id, note) = resolve_output_device(Some("NoSuchAudioDevice-99999"));
        assert_eq!(id, 0);
        assert!(note.is_some());
    }
}
