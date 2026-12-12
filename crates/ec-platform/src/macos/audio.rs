//! System audio capture through a Core Audio process tap, encoded to Opus.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/av_audio.mm (`setupSystemTap`, `createSystemTapDescriptionForChannels`,
//!          `createAggregateDeviceWithTapDescription`, `configureDevicePropertiesAndConverter`,
//!          `createAndStartAggregateDeviceIOProc`, `cleanupSystemTapContext`, `systemAudioIOProc`)
//!          src/platform/macos/coreaudio_helpers.h (`ca::Status`, the FourCC error text)
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! Kept: a stereo global tap excluding no process, private tap and aggregate device
//! (set `ECRAN_COMUN_PUBLIC_AUDIO_TAP` to see them in Audio MIDI Setup), mute behaviour
//! chosen by the caller, the aggregate device with the tap in its tap list (drift
//! compensation on, auto start off), nominal sample rate and buffer frame size set on the
//! aggregate device, `'ExtA'` from AudioHardwareCreateAggregateDevice accepted, the
//! device's real sample rate and channel count read back, an IO proc that only copies
//! into a ring (silence when it gets no data), and teardown in reverse order of creation.
//! Different: the channel conversion happens in the IO proc and the sample-rate
//! conversion on the encoder thread (`audio_pipeline`), not with an AudioConverter.
//!
//! Needs the "System Audio Recording" permission (`NSAudioCaptureUsageDescription` in
//! the app bundle) and macOS 14.2 or later.

use std::ffi::{CStr, c_void};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_core_audio::{
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap,
    AudioHardwareDestroyAggregateDevice, AudioHardwareDestroyProcessTap, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectID, AudioObjectPropertyAddress, AudioObjectSetPropertyData,
    CATapDescription, CATapMuteBehavior, kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey,
    kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyNominalSampleRate,
    kAudioDevicePropertyStreamConfiguration, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectUnknown, kAudioSubTapDriftCompensationKey,
    kAudioSubTapUIDKey,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFString, CFType};
use objc2_foundation::{NSArray, NSNumber, NSProcessInfo, NSString, NSUUID};

use crate::audio_pipeline::{AudioPacket, OpusStage, Ring, push_as_stereo, push_silence};
use crate::opus;

/// `kAudioDevicePropertyScopeInput` ('inpt').
const SCOPE_INPUT: u32 = 0x696e_7074;
/// `'ExtA'`: the aggregate device exists already (Sunshine accepts it).
const STATUS_EXT_A: i32 = 0x4578_7441;

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("system audio capture needs macOS 14.2 or later")]
    Unsupported,
    #[error("{call} failed: {status}")]
    CoreAudio { call: &'static str, status: String },
    #[error("could not read the tap UUID")]
    NoTapUuid,
    #[error("could not start the audio encoder thread: {0}")]
    Thread(std::io::Error),
    #[error(transparent)]
    Opus(#[from] opus::OpusError),
}

/// Core Audio errors are FourCC codes when printable (`'nope'`), numbers otherwise
/// (`ca::OSStatusToString` in Sunshine).
pub fn status_text(status: i32) -> String {
    let bytes = (status as u32).to_be_bytes();
    if bytes.iter().all(|b| (32..=126).contains(b)) {
        format!("'{}'", String::from_utf8_lossy(&bytes))
    } else {
        status.to_string()
    }
}

fn check(call: &'static str, status: i32) -> Result<(), AudioError> {
    if status == 0 { Ok(()) } else { Err(AudioError::CoreAudio { call, status: status_text(status) }) }
}

#[derive(Debug, Clone)]
pub struct TapConfig {
    /// true: the Mac's own output is silent while this tap is being read (the station plays
    /// the sound instead). Uses `CATapMutedWhenTapped`, so the speakers come back by
    /// themselves as soon as the tap stops being read: the stream stops, the host exits or
    /// crashes. Nothing touches the system volume or the default device.
    pub mute_local: bool,
    pub bitrate: u32,
}

impl Default for TapConfig {
    fn default() -> Self {
        TapConfig { mute_local: false, bitrate: opus::DEFAULT_BITRATE }
    }
}

/// State the real-time IO proc reads. It never allocates, locks or calls Opus.
struct IoState {
    ring: Ring,
    /// Channels of the device's input stream, from its stream configuration.
    channels: AtomicU32,
    /// Frames to write as silence when a callback brings no data.
    silence_frames: u32,
}

/// The pieces of a tap, destroyed in reverse order of creation. It also owns a reference to
/// the state the IO proc reads, so that state cannot be freed before the proc is stopped and
/// destroyed, on every error path as well as on drop.
struct TapParts {
    tap: AudioObjectID,
    aggregate: AudioObjectID,
    io_proc: Option<AudioDeviceIOProcID>,
    started: bool,
    /// Dropped after `Drop::drop` has stopped the IO proc (fields drop last).
    _state: Option<Arc<IoState>>,
}

impl TapParts {
    fn empty() -> Self {
        TapParts {
            tap: kAudioObjectUnknown,
            aggregate: kAudioObjectUnknown,
            io_proc: None,
            started: false,
            _state: None,
        }
    }
}

impl Drop for TapParts {
    fn drop(&mut self) {
        // SAFETY: each id was created by the matching Create call and is destroyed once,
        // newest first. Stop returns only after the IO proc has finished, so the state
        // pointer it received is no longer in use.
        unsafe {
            if let Some(proc_id) = self.io_proc {
                if self.started {
                    AudioDeviceStop(self.aggregate, proc_id);
                }
                AudioDeviceDestroyIOProcID(self.aggregate, proc_id);
            }
            if self.aggregate != kAudioObjectUnknown {
                AudioHardwareDestroyAggregateDevice(self.aggregate);
            }
            if self.tap != kAudioObjectUnknown {
                AudioHardwareDestroyProcessTap(self.tap);
            }
        }
    }
}

pub struct SystemAudioTap {
    // Field order is drop order: the hardware stops first, then the thread, then the state.
    parts: TapParts,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    state: Arc<IoState>,
    device_rate: u32,
    device_channels: u32,
}

// SAFETY: the raw Core Audio ids are plain integers, and the state is shared through
// an `Arc` of atomics. Teardown happens in `Drop` on whichever thread drops it.
unsafe impl Send for SystemAudioTap {}

impl SystemAudioTap {
    /// Sample rate of the tapped device (before resampling to 48 kHz).
    pub fn device_rate(&self) -> u32 {
        self.device_rate
    }

    pub fn device_channels(&self) -> u32 {
        self.device_channels
    }

    /// Samples the ring had to drop because the encoder thread fell behind.
    pub fn dropped_samples(&self) -> usize {
        self.state.ring.dropped()
    }

    /// Creates the tap, aggregate device and IO proc and starts delivering 10 ms Opus
    /// packets to `on_packet` (called on a worker thread). This is the call that makes
    /// macOS ask for the audio permission the first time.
    pub fn start(
        cfg: &TapConfig,
        mut on_packet: impl FnMut(AudioPacket) + Send + 'static,
    ) -> Result<Self, AudioError> {
        let mut parts = TapParts::empty();
        let uuid = create_tap(cfg, &mut parts)?;
        create_aggregate(&uuid, &mut parts)?;
        let (device_rate, device_channels) = read_device_format(parts.aggregate);
        tracing::info!(
            "audio tap device: {device_rate} Hz, {device_channels} channel(s); sending 48000 Hz stereo Opus"
        );
        tracing::info!(
            "audio tap: Mac speakers {}",
            if cfg.mute_local {
                "muted while a station plays this audio"
            } else {
                "not muted (sound also plays on the Mac)"
            }
        );

        let state = Arc::new(IoState {
            // 1 s of stereo at 48 kHz
            ring: Ring::stereo(96_000 * 2),
            channels: AtomicU32::new(device_channels),
            silence_frames: 480,
        });
        let mut stage = OpusStage::new(device_rate, cfg.bitrate)?;

        // From here the parts keep the state alive until the IO proc is stopped and destroyed,
        // whatever happens next.
        parts._state = Some(state.clone());
        let mut proc_id: AudioDeviceIOProcID = None;
        // SAFETY: `parts` holds a reference to `state` that outlives the IO proc
        // (`TapParts::drop` stops and destroys it before the field is released); `io_proc`
        // has the signature Core Audio expects.
        let status = unsafe {
            AudioDeviceCreateIOProcID(
                parts.aggregate,
                Some(io_proc),
                Arc::as_ptr(&state).cast_mut().cast::<c_void>(),
                NonNull::from(&mut proc_id),
            )
        };
        check("AudioDeviceCreateIOProcID", status)?;
        parts.io_proc = Some(proc_id);
        // SAFETY: the device and IO proc id were just created.
        check("AudioDeviceStart", unsafe { AudioDeviceStart(parts.aggregate, proc_id) })?;
        parts.started = true;

        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let state = state.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("ec-audio-encode".into())
                .spawn(move || {
                    let mut buf: Vec<f32> = Vec::with_capacity(8192);
                    while !stop.load(Ordering::Acquire) {
                        buf.clear();
                        if state.ring.pop_into(&mut buf, 8192) > 0 {
                            if let Err(e) = stage.feed(&buf, &mut on_packet) {
                                tracing::error!("opus encode failed: {e}");
                            }
                        } else {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                })
                .map_err(AudioError::Thread)?
        };

        Ok(SystemAudioTap { parts, stop, thread: Some(thread), state, device_rate, device_channels })
    }
}

impl Drop for SystemAudioTap {
    fn drop(&mut self) {
        // Hardware first (so the IO proc stops writing), then the encoder thread.
        self.parts = TapParts::empty();
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Creates the tap and a UUID string for the aggregate device's tap list.
fn create_tap(cfg: &TapConfig, parts: &mut TapParts) -> Result<String, AudioError> {
    let v = NSProcessInfo::processInfo().operatingSystemVersion();
    if (v.majorVersion, v.minorVersion) < (14, 2) {
        return Err(AudioError::Unsupported);
    }
    let public = std::env::var_os("ECRAN_COMUN_PUBLIC_AUDIO_TAP").is_some();
    let uuid = NSUUID::new();
    let name = NSString::from_str(&format!("EcranComun-Tap-{}", std::process::id()));
    let exclude: Retained<NSArray<NSNumber>> = NSArray::new();
    // SAFETY: objc2 message sends to CATapDescription with valid arguments; all
    // objects stay alive through the calls.
    let description = unsafe {
        let d = CATapDescription::initStereoGlobalTapButExcludeProcesses(CATapDescription::alloc(), &exclude);
        d.setName(&name);
        d.setUUID(&uuid);
        d.setPrivate(!public);
        d.setMuteBehavior(if cfg.mute_local {
            CATapMuteBehavior::MutedWhenTapped
        } else {
            CATapMuteBehavior::Unmuted
        });
        d
    };
    let mut tap: AudioObjectID = kAudioObjectUnknown;
    // SAFETY: `description` is valid and `tap` a valid out pointer.
    let status = unsafe { AudioHardwareCreateProcessTap(Some(&description), &mut tap) };
    check("AudioHardwareCreateProcessTap", status)?;
    parts.tap = tap;
    Ok(uuid.UUIDString().to_string())
}

fn cf(s: &CStr) -> objc2_core_foundation::CFRetained<CFString> {
    CFString::from_str(&s.to_string_lossy())
}

fn create_aggregate(tap_uuid: &str, parts: &mut TapParts) -> Result<(), AudioError> {
    let public = std::env::var_os("ECRAN_COMUN_PUBLIC_AUDIO_TAP").is_some();
    let sub_tap = CFDictionary::<CFString, CFType>::from_slices(
        &[&*cf(kAudioSubTapUIDKey), &*cf(kAudioSubTapDriftCompensationKey)],
        &[&*CFString::from_str(tap_uuid), CFBoolean::new(true)],
    );
    let tap_list = CFArray::<CFDictionary<CFString, CFType>>::from_objects(&[&*sub_tap]);
    let name = CFString::from_str(&format!("EcranComunAggregate-{}", std::process::id()));
    let uid = CFString::from_str(&aggregate_uid(std::process::id(), tap_uuid));
    let props = CFDictionary::<CFString, CFType>::from_slices(
        &[
            &*cf(kAudioAggregateDeviceNameKey),
            &*cf(kAudioAggregateDeviceUIDKey),
            &*cf(kAudioAggregateDeviceTapListKey),
            &*cf(kAudioAggregateDeviceTapAutoStartKey),
            &*cf(kAudioAggregateDeviceIsPrivateKey),
        ],
        &[&*name, &*uid, &*tap_list, CFBoolean::new(false), CFBoolean::new(!public)],
    );
    let mut device: AudioObjectID = kAudioObjectUnknown;
    // SAFETY: `props` is a valid dictionary and `device` a valid out pointer.
    let status = unsafe { AudioHardwareCreateAggregateDevice(props.as_opaque(), NonNull::from(&mut device)) };
    if status != 0 && status != STATUS_EXT_A {
        return Err(AudioError::CoreAudio {
            call: "AudioHardwareCreateAggregateDevice",
            status: status_text(status),
        });
    }
    if device == kAudioObjectUnknown {
        // 'ExtA' (a device with this UID exists) or a success without a device: nothing
        // to read from, and nothing of ours to destroy.
        return Err(AudioError::CoreAudio {
            call: "AudioHardwareCreateAggregateDevice",
            status: format!("no device returned (status {})", status_text(status)),
        });
    }
    parts.aggregate = device;
    // Ask for 48 kHz and 10 ms buffers; failures are not fatal (Sunshine only warns).
    set_device_property(device, kAudioDevicePropertyNominalSampleRate, &48_000.0f64);
    set_device_property(device, kAudioDevicePropertyBufferFrameSize, &480u32);
    Ok(())
}

/// UID of the aggregate device. It includes the tap's UUID, so a tap started later in the
/// same process (or left behind by a crashed one) never collides with this one.
fn aggregate_uid(process_id: u32, tap_uuid: &str) -> String {
    format!("app.ecrancomun.aggregate-{process_id}-{tap_uuid}")
}

fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn set_device_property<T>(device: AudioObjectID, selector: u32, value: &T) {
    let addr = address(selector, kAudioObjectPropertyScopeGlobal);
    // SAFETY: `value` points at a `T` of the size passed.
    let status = unsafe {
        AudioObjectSetPropertyData(
            device,
            NonNull::from(&addr),
            0,
            std::ptr::null(),
            std::mem::size_of::<T>() as u32,
            NonNull::from(value).cast(),
        )
    };
    if status != 0 {
        tracing::warn!("setting audio device property {selector:#x} failed: {}", status_text(status));
    }
}

/// Reads the aggregate device's real sample rate and input channel count, falling back to
/// 48 kHz stereo when a query fails (as Sunshine falls back to the client's values).
fn read_device_format(device: AudioObjectID) -> (u32, u32) {
    let mut rate = 48_000.0f64;
    let addr = address(kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal);
    let mut size = std::mem::size_of::<f64>() as u32;
    // SAFETY: `rate` and `size` are valid for the call.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            NonNull::from(&addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut rate).cast(),
        )
    };
    if status != 0 || rate <= 0.0 {
        tracing::warn!("device sample rate unavailable ({}), assuming 48000", status_text(status));
        rate = 48_000.0;
    }

    let mut channels = 2u32;
    let addr = address(kAudioDevicePropertyStreamConfiguration, SCOPE_INPUT);
    let mut bytes = 0u32;
    // SAFETY: `bytes` is a valid out pointer.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            device,
            NonNull::from(&addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut bytes),
        )
    };
    if status == 0 && bytes as usize >= std::mem::size_of::<AudioBufferList>() {
        // A u64 buffer keeps the AudioBufferList (8-byte aligned) properly aligned.
        let mut storage = vec![0u64; (bytes as usize).div_ceil(8)];
        let mut size = bytes;
        // SAFETY: `storage` has at least `size` writable bytes.
        let status = unsafe {
            AudioObjectGetPropertyData(
                device,
                NonNull::from(&addr),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
                NonNull::new(storage.as_mut_ptr().cast::<c_void>()).expect("non-empty vec"),
            )
        };
        if status == 0 {
            // SAFETY: Core Audio filled `storage` with an AudioBufferList.
            let list = unsafe { &*storage.as_ptr().cast::<AudioBufferList>() };
            if list.mNumberBuffers > 0 && list.mBuffers[0].mNumberChannels > 0 {
                channels = list.mBuffers[0].mNumberChannels;
            }
        }
    }
    (rate.round() as u32, channels)
}

/// The real-time IO proc: copy into the ring and nothing else.
unsafe extern "C-unwind" fn io_proc(
    _device: AudioObjectID,
    _now: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    _input_time: NonNull<AudioTimeStamp>,
    _output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    client: *mut c_void,
) -> i32 {
    // SAFETY: `client` is the `IoState` kept alive until the proc is stopped; `input`
    // is a valid AudioBufferList whose first buffer, when present, holds `mDataByteSize`
    // bytes of f32 samples at `mData`.
    unsafe {
        let state = &*client.cast::<IoState>();
        let list = input.as_ref();
        let mut wrote = false;
        if list.mNumberBuffers > 0 {
            let buf = &list.mBuffers[0];
            if !buf.mData.is_null() && buf.mDataByteSize > 0 {
                let channels = if buf.mNumberChannels > 0 {
                    buf.mNumberChannels
                } else {
                    state.channels.load(Ordering::Relaxed)
                } as usize;
                let samples = std::slice::from_raw_parts(
                    buf.mData.cast::<f32>(),
                    buf.mDataByteSize as usize / std::mem::size_of::<f32>(),
                );
                push_as_stereo(&state.ring, samples, channels);
                wrote = true;
            }
        }
        if !wrote {
            // Always keep the consumer fed, even with nothing to say (Sunshine).
            push_silence(&state.ring, state.silence_frames as usize);
        }
    }
    0
}

/// Creates a tap and tears it down at once, which makes macOS show (or apply) the system
/// audio permission. Returns whether it worked. Only used by `request_all`.
pub fn probe_system_audio_tap() -> bool {
    match SystemAudioTap::start(&TapConfig::default(), |_| {}) {
        Ok(tap) => {
            // Let the IO proc run for a moment so the permission decision is exercised.
            std::thread::sleep(Duration::from_millis(300));
            drop(tap);
            true
        }
        Err(e) => {
            tracing::warn!("audio tap probe failed: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_uid_differs_per_tap() {
        let a = aggregate_uid(42, "11111111-1111-1111-1111-111111111111");
        let b = aggregate_uid(42, "22222222-2222-2222-2222-222222222222");
        assert_ne!(a, b);
        assert!(a.contains("11111111-1111-1111-1111-111111111111") && a.contains("42"));
    }

    #[test]
    fn fourcc_status_text_matches_sunshine() {
        assert_eq!(status_text(0x6e6f7065u32 as i32), "'nope'");
        assert_eq!(status_text(0x77686174u32 as i32), "'what'");
        assert_eq!(status_text(-50), "-50");
        assert_eq!(status_text(0), "0");
    }

    /// Creates a real tap: triggers the system audio permission prompt.
    #[test]
    #[ignore = "creates a Core Audio process tap; needs the audio permission and a person at the Mac"]
    fn tap_delivers_opus_packets() {
        let (tx, rx) = std::sync::mpsc::channel();
        let tap = SystemAudioTap::start(&TapConfig::default(), move |p| {
            let _ = tx.send(p);
        })
        .unwrap();
        let first = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!first.data.is_empty());
        drop(tap);
    }
}
