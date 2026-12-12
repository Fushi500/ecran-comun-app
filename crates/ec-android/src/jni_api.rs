//! The JNI surface of `app.ecrancomun.Native` (a Kotlin `object`, so every function
//! also receives the instance, which is ignored). All logic lives in [`crate::session`]
//! and [`crate::tablet`]; this file converts types, keeps the global [`Controller`] (the
//! core, the session registry and the setups), and turns errors and panics into
//! `RuntimeException`s except for an initial pairing timeout (`SocketTimeoutException`).
//! Sessions are handed to Java as counter handles, never as pointers.
#![allow(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};
use std::time::Duration;

use jni::JNIEnv;
use jni::objects::{JByteArray, JByteBuffer, JIntArray, JLongArray, JObject, JShortArray, JString};
use jni::sys::{jboolean, jint, jlong, jstring};

use crate::session::{
    CameraCodec, CodecChoice, Core, Next, PairError, Session, SessionOptions, SessionRole, parse_host_address,
};
use crate::tablet::{Controller, detected_device};
use ec_core::proto::msg::Side;

static CONTROLLER: Mutex<Option<Arc<Controller>>> = Mutex::new(None);
static LOGGING: Once = Once::new();

const STOPPED_EVENT: &str = "{\"type\":\"stopped\"}";

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn controller() -> Result<Arc<Controller>, String> {
    locked(&CONTROLLER).clone().ok_or_else(|| "the core is not open".to_string())
}

fn core() -> Result<Arc<Core>, String> {
    Ok(controller()?.core().clone())
}

/// The registry lock is released before the caller blocks on the session.
fn session(handle: jlong) -> Option<Arc<Session>> {
    controller().ok()?.session(handle)
}

fn timeout(ms: jint) -> Duration {
    Duration::from_millis(ms.max(0) as u64)
}

/// Run `f`; a returned error or a panic becomes a pending `RuntimeException` and `default`.
fn guard<T>(env: &mut JNIEnv, default: T, f: impl FnOnce(&mut JNIEnv) -> Result<T, String>) -> T {
    let message = match catch_unwind(AssertUnwindSafe(|| f(env))) {
        Ok(Ok(value)) => return value,
        Ok(Err(message)) => message,
        Err(_) => "internal error in the native core".to_string(),
    };
    // If an exception is already pending (a failed JNI call), keep it.
    if !env.exception_check().unwrap_or(false) {
        let _ = env.throw_new("java/lang/RuntimeException", message);
    }
    default
}

fn string(env: &mut JNIEnv, value: &JString) -> Result<String, String> {
    env.get_string(value).map(String::from).map_err(|e| e.to_string())
}

fn jstring_of(env: &mut JNIEnv, value: &str) -> Result<jstring, String> {
    env.new_string(value).map(JString::into_raw).map_err(|e| e.to_string())
}

fn json<T: serde::Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}

fn display(id: jint) -> u8 {
    id.clamp(0, 255) as u8
}

fn monotonic_ns() -> u128 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid out pointer; CLOCK_MONOTONIC always exists on Android.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u128 * 1_000_000_000 + ts.tv_nsec as u128
}

fn init_logging() {
    LOGGING.call_once(|| {
        // A second global subscriber would panic; logging is optional.
        // Info for our crates, warnings for the QUIC stack: per-packet trace lines through
        // logcat cost more CPU than decoding and starved the receiver (1-2 fps on a tablet).
        let _ = catch_unwind(|| {
            use tracing_subscriber::layer::SubscriberExt;
            use tracing_subscriber::util::SubscriberInitExt;
            let filter = tracing_subscriber::filter::Targets::new()
                .with_default(tracing::Level::INFO)
                .with_target("quinn", tracing::Level::WARN)
                .with_target("quinn_proto", tracing::Level::WARN)
                .with_target("rustls", tracing::Level::WARN);
            tracing_subscriber::registry().with(paranoid_android::layer("ecran-comun")).with(filter).init();
        });
    });
}

/// `product` is a `product_code` Kotlin detected and `sure` whether it is certain.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_open(
    mut env: JNIEnv,
    _this: JObject,
    state_dir: JString,
    device_name: JString,
    product: jint,
    sure: jboolean,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        init_logging();
        let fingerprint = {
            let mut slot = locked(&CONTROLLER);
            if slot.is_none() {
                let dir = string(env, &state_dir)?;
                let name = string(env, &device_name)?;
                let core = Core::open(std::path::Path::new(&dir), &name).map_err(|e| e.to_string())?;
                let detected = detected_device(&name, product.clamp(0, 255) as u8, sure != 0);
                *slot = Some(Controller::open(Arc::new(core), detected));
            }
            slot.as_ref().map(|c| c.core().fingerprint()).unwrap_or_default()
        };
        jstring_of(env, &fingerprint)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_pair(
    mut env: JNIEnv,
    _this: JObject,
    addr: JString,
    pin: JString,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        let addr = parse_host_address(&string(env, &addr)?).map_err(|e| e.to_string())?;
        let pin = string(env, &pin)?;
        let entry = controller()?.pair_route(addr, pin.trim()).map_err(|failure| {
            if let PairError::ConnectTimeout(error) = &failure {
                // guard preserves this exception. If throwing fails, its
                // ordinary RuntimeException still prevents an unsafe retry.
                let _ = env.throw_new("java/net/SocketTimeoutException", error.0.as_str());
            }
            failure.into_error().0
        })?;
        jstring_of(env, &json(&entry)?)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_hosts(mut env: JNIEnv, _this: JObject) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| jstring_of(env, &json(&core()?.hosts())?))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_forget(
    mut env: JNIEnv,
    _this: JObject,
    fingerprint: JString,
) {
    guard(&mut env, (), |env| controller()?.forget(&string(env, &fingerprint)?))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_setLastDisplay(
    mut env: JNIEnv,
    _this: JObject,
    fingerprint: JString,
    display_id: jint,
) {
    guard(&mut env, (), |env| {
        core()?.set_last_display(&string(env, &fingerprint)?, display(display_id)).map_err(|e| e.to_string())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_probe(
    mut env: JNIEnv,
    _this: JObject,
    fingerprint: JString,
    revision: jlong,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        let displays = controller()?.probe_for(revision as u64, &string(env, &fingerprint)?)?;
        jstring_of(env, &json(&displays)?)
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_app_ecrancomun_Native_start(
    mut env: JNIEnv,
    _this: JObject,
    fingerprint: JString,
    role: jint,
    display_id: jint,
    max_width: jint,
    max_height: jint,
    max_kbps: jint,
    max_fps: jint,
    synthetic: jboolean,
    video: jboolean,
    audio: jboolean,
    mirror: jboolean,
) -> jlong {
    guard(&mut env, 0, |env| {
        let fingerprint = string(env, &fingerprint)?;
        let options = options(
            role,
            display_id,
            [max_width, max_height, max_kbps, max_fps],
            synthetic,
            video,
            audio,
            mirror,
        );
        controller()?.start_session(&fingerprint, options)
    })
}

/// `limits` is `[max_width, max_height, max_kbps, max_fps]`, 0 for no limit.
fn options(
    role: jint,
    display_id: jint,
    limits: [jint; 4],
    synthetic: jboolean,
    video: jboolean,
    audio: jboolean,
    mirror: jboolean,
) -> SessionOptions {
    let [max_width, max_height, max_kbps, max_fps] = limits;
    SessionOptions {
        role: if role == 1 { SessionRole::Extender } else { SessionRole::Station },
        display: u8::try_from(display_id).ok(),
        max_width: max_width.clamp(0, i32::from(u16::MAX)) as u16,
        max_height: max_height.clamp(0, i32::from(u16::MAX)) as u16,
        max_kbps: max_kbps.max(0) as u32,
        max_fps: max_fps.clamp(0, i32::from(u16::MAX)) as u16,
        codec: if synthetic != 0 { CodecChoice::Synthetic } else { CodecChoice::Hevc },
        video: video != 0,
        audio: audio != 0,
        mirror: mirror != 0,
        // The controller fills in this device's side for an extra screen.
        side: Side::Right,
    }
}

/// Keep a matching foreground `viewer`, returning its handle unchanged. Otherwise
/// connect before leaving: start a session on the first of `candidates` the host accepts,
/// then stop every earlier viewer session (those on the same host first). Returns
/// `{"handle", "display"}`; throws with the line to show when the host refuses or does not
/// answer within `timeout_ms` (earlier viewers on other hosts then keep running). Blocks:
/// call it off the UI thread.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_app_ecrancomun_Native_handover(
    mut env: JNIEnv,
    _this: JObject,
    fingerprint: JString,
    role: jint,
    candidates: JIntArray,
    max_width: jint,
    max_height: jint,
    max_kbps: jint,
    max_fps: jint,
    synthetic: jboolean,
    audio: jboolean,
    mirror: jboolean,
    timeout_ms: jint,
    viewer: jlong,
    revision: jlong,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        let fingerprint = string(env, &fingerprint)?;
        let len = env.get_array_length(&candidates).map_err(|e| e.to_string())?;
        let mut ids = vec![0i32; usize::try_from(len).unwrap_or(0)];
        env.get_int_array_region(&candidates, 0, &mut ids).map_err(|e| e.to_string())?;
        let ids: Vec<u8> = ids.into_iter().filter_map(|id| u8::try_from(id).ok()).collect();
        let first = ids.first().map_or(-1, |&id| i32::from(id));
        let limits = [max_width, max_height, max_kbps, max_fps];
        let options = options(role, first, limits, synthetic, 1, audio, mirror);
        let (handle, display) = controller()?.handover_for(
            revision as u64,
            viewer,
            &fingerprint,
            options,
            &ids,
            timeout(timeout_ms),
        )?;
        jstring_of(env, &serde_json::json!({ "handle": handle, "display": display }).to_string())
    })
}

/// One `backend.call` from the menu page, `{"name", "args"}`; returns `{"value"}` or `{"error"}`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_controlCall(
    mut env: JNIEnv,
    _this: JObject,
    call: JString,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        let call = string(env, &call)?;
        let reply = controller()?.call(&call);
        jstring_of(env, &reply)
    })
}

/// The menu's `state` event: `{"ok": true, "state"}` or `{"ok": false, "error"}`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_controlState(mut env: JNIEnv, _this: JObject) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        let event = controller()?.state_event();
        jstring_of(env, &event)
    })
}

/// The next setups action for the app (`open`, `close`, `notice`) as JSON; null on timeout.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_controlNext(
    mut env: JNIEnv,
    _this: JObject,
    timeout_ms: jint,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| match controller()?.next_action(timeout(timeout_ms)) {
        Some(action) => jstring_of(env, &action),
        None => Ok(std::ptr::null_mut()),
    })
}

/// Returns the bytes written when above 0; 0 on timeout; -1 when stopped; -2 when the
/// buffer is too small (`meta[0]` is the needed size and the frame stays queued).
/// `meta` is `[flags (bit 0 keyframe), index, latency_us, received_at in CLOCK_MONOTONIC ns]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_nextVideo(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    buf: JByteBuffer,
    meta: JLongArray,
    timeout_ms: jint,
) -> jint {
    guard(&mut env, 0, |env| {
        let Some(session) = session(handle) else { return Ok(-1) };
        let capacity = env.get_direct_buffer_capacity(&buf).map_err(|e| e.to_string())?;
        let address = env.get_direct_buffer_address(&buf).map_err(|e| e.to_string())?;
        if env.get_array_length(&meta).map_err(|e| e.to_string())? < 4 {
            return Err("meta must hold at least 4 longs".into());
        }
        match session.next_video_into(timeout(timeout_ms), capacity) {
            Next::Item(item) => {
                // SAFETY: the direct buffer is `capacity` writable bytes at `address`, and
                // the frame was checked to fit.
                let out = unsafe { std::slice::from_raw_parts_mut(address, capacity) };
                out[..item.data.len()].copy_from_slice(&item.data);
                let received_at = monotonic_ns().saturating_sub(item.received_at.elapsed().as_nanos());
                let values = [
                    i64::from(item.keyframe),
                    i64::from(item.index),
                    item.latency_us as i64,
                    received_at as i64,
                ];
                env.set_long_array_region(&meta, 0, &values).map_err(|e| e.to_string())?;
                Ok(item.data.len() as jint)
            }
            Next::TooSmall(needed) => {
                env.set_long_array_region(&meta, 0, &[needed as i64]).map_err(|e| e.to_string())?;
                Ok(-2)
            }
            Next::Timeout => Ok(0),
            Next::Stopped => Ok(-1),
        }
    })
}

/// Samples written (960 per packet); 0 timeout; -1 stopped.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_nextAudio(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    pcm: JShortArray,
    timeout_ms: jint,
) -> jint {
    guard(&mut env, 0, |env| {
        let Some(session) = session(handle) else { return Ok(-1) };
        let len = env.get_array_length(&pcm).map_err(|e| e.to_string())? as usize;
        // Typical Kotlin buffer is 960 shorts (10 ms stereo 48 kHz): stay on the stack to
        // eliminate 100 heap allocations/sec on the real-time audio playout thread.
        let mut stack = [0i16; 960];
        let mut heap = Vec::new();
        let out: &mut [i16] = if len <= stack.len() {
            &mut stack[..len]
        } else {
            heap.resize(len, 0);
            &mut heap
        };
        match session.next_audio(timeout(timeout_ms), out) {
            Next::Item(n) => {
                env.set_short_array_region(&pcm, 0, &out[..n]).map_err(|e| e.to_string())?;
                Ok(n as jint)
            }
            Next::Timeout => Ok(0),
            _ => Ok(-1),
        }
    })
}

/// A JSON event; null on timeout; `{"type":"stopped"}` once the session is stopped.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_nextEvent(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    timeout_ms: jint,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        let Some(session) = session(handle) else { return jstring_of(env, STOPPED_EVENT) };
        match session.next_event(timeout(timeout_ms)) {
            Next::Item(event) => jstring_of(env, &event),
            Next::Timeout => Ok(std::ptr::null_mut()),
            _ => jstring_of(env, STOPPED_EVENT),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_mousePosition(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    display_id: jint,
    x: jint,
    y: jint,
    ref_width: jint,
    ref_height: jint,
) {
    guard(&mut env, (), |_| {
        if let Some(session) = session(handle) {
            session.mouse_position(display(display_id), x, y, ref_width, ref_height);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_mouseButton(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    display_id: jint,
    button: jint,
    pressed: jboolean,
) {
    guard(&mut env, (), |_| {
        if let Some(session) = session(handle) {
            session.mouse_button(display(display_id), button, pressed != 0);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_scroll(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    display_id: jint,
    amount: jint,
    horizontal: jboolean,
) {
    guard(&mut env, (), |_| {
        if let Some(session) = session(handle) {
            session.scroll(display(display_id), amount, horizontal != 0);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_key(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    display_id: jint,
    vk: jint,
    down: jboolean,
    modifiers: jint,
) {
    guard(&mut env, (), |_| {
        if let Some(session) = session(handle) {
            session.key(display(display_id), vk, down != 0, modifiers);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_text(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    display_id: jint,
    text: JString,
) {
    guard(&mut env, (), |env| {
        let text = string(env, &text)?;
        if let Some(session) = session(handle) {
            session.text(display(display_id), &text);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_clipboardText(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    text: JString,
) {
    guard(&mut env, (), |env| {
        let text = string(env, &text)?;
        if let Some(session) = session(handle) {
            session.clipboard_text(&text);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_requestKeyframe(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    display_id: jint,
) {
    guard(&mut env, (), |_| {
        if let Some(session) = session(handle) {
            session.request_keyframe(display(display_id));
        }
        Ok(())
    })
}

/// Not in the original list: the answer arrives as a `pong` event.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_ping(mut env: JNIEnv, _this: JObject, handle: jlong) {
    guard(&mut env, (), |_| {
        if let Some(session) = session(handle) {
            session.ping();
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_sendMicPcm(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    pcm: JShortArray,
    count: jint,
) {
    guard(&mut env, (), |env| {
        let Some(session) = session(handle) else { return Ok(()) };
        let len = env.get_array_length(&pcm).map_err(|e| e.to_string())?;
        let count = count.clamp(0, len) as usize;
        let mut stack = [0i16; 1920];
        let mut heap = Vec::new();
        let samples: &mut [i16] = if count <= stack.len() {
            &mut stack[..count]
        } else {
            heap.resize(count, 0);
            &mut heap
        };
        env.get_short_array_region(&pcm, 0, samples).map_err(|e| e.to_string())?;
        session.send_mic_pcm(samples);
        Ok(())
    })
}

/// `codec`: 0 H.264, 1 HEVC. Sizes and rate are clamped to what the protocol carries.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_cameraStart(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    width: jint,
    height: jint,
    fps: jint,
    codec: jint,
) {
    guard(&mut env, (), |_| {
        if let Some(session) = session(handle) {
            let codec = if codec == 1 { CameraCodec::Hevc } else { CameraCodec::H264 };
            session.camera_start(
                width.clamp(0, i32::from(u16::MAX)) as u16,
                height.clamp(0, i32::from(u16::MAX)) as u16,
                fps.clamp(0, i32::from(u8::MAX)) as u8,
                codec,
            );
        }
        Ok(())
    })
}

/// Sends `size` bytes of the direct buffer starting at `offset` (a MediaCodec output buffer,
/// whose position the caller sets through `offset`); the bytes are copied before returning.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_sendCamera(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    buf: JByteBuffer,
    offset: jint,
    size: jint,
    keyframe: jboolean,
    pts_us: jlong,
) {
    guard(&mut env, (), |env| {
        let Some(session) = session(handle) else { return Ok(()) };
        let capacity = env.get_direct_buffer_capacity(&buf).map_err(|e| e.to_string())?;
        let address = env.get_direct_buffer_address(&buf).map_err(|e| e.to_string())?;
        let (offset, size) = (usize::try_from(offset).unwrap_or(0), usize::try_from(size).unwrap_or(0));
        if size == 0 {
            return Ok(());
        }
        if offset.checked_add(size).is_none_or(|end| end > capacity) {
            return Err(format!("camera frame {offset}+{size} is outside the {capacity}-byte buffer"));
        }
        // SAFETY: the direct buffer is `capacity` readable bytes at `address`, and the range was
        // checked to lie inside it. The slice is copied before this call returns.
        let data = unsafe { std::slice::from_raw_parts(address.add(offset), size) };
        session.send_camera(data, keyframe != 0, pts_us.max(0) as u64);
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_cameraStop(mut env: JNIEnv, _this: JObject, handle: jlong) {
    guard(&mut env, (), |_| {
        if let Some(session) = session(handle) {
            session.camera_stop();
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_stop(mut env: JNIEnv, _this: JObject, handle: jlong) {
    guard(&mut env, (), |_| {
        controller()?.stop_session(handle);
        Ok(())
    })
}

/// The newer APK in a signed release manifest, as JSON `{build, versionCode, commit, path,
/// sha256, size}`, or null when there is none. Throws when the signature or the manifest is
/// bad, or when this build has no release key.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_ecrancomun_Native_updateCheck(
    mut env: JNIEnv,
    _this: JObject,
    manifest: JByteArray,
    signature: JByteArray,
    version_code: jlong,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        let manifest = env.convert_byte_array(&manifest).map_err(|e| e.to_string())?;
        let signature = env.convert_byte_array(&signature).map_err(|e| e.to_string())?;
        let installed = u32::try_from(version_code.max(0)).unwrap_or(u32::MAX);
        match crate::update::newer_apk_compiled(&manifest, &signature, installed)? {
            Some(update) => jstring_of(env, &json(&update)?),
            None => Ok(std::ptr::null_mut()),
        }
    })
}
