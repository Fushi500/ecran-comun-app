//! Privacy permissions (TCC) the host needs.
//!
//! The `*_granted` functions only look and never prompt, so they are safe to call over
//! ssh and from `--check-permissions`. [`request_all`] prompts; it is only reachable from
//! `ecran-comun host --request-permissions`.
//!
//! Note: macOS charges a permission to the process that *launched* the program, not to
//! the binary. Started from Terminal or ssh these report (and `request_all` asks for) the
//! grants of Terminal or sshd. Only a launch through LaunchServices
//! (`open "Ecran comun.app" --args ...`) or launchd uses the app `app.ecrancomun`.
//!
//! Ported from Sunshine (GPL-3.0-only), the one-shot system-audio tap probe in
//! [`request_all`]:
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/av_audio.mm (`request_system_audio_permission`)
//!   commit 433c876056c36f762428921a8b0a7760afe3911f

use objc2_application_services::{
    AXIsProcessTrusted, AXIsProcessTrustedWithOptions, kAXTrustedCheckOptionPrompt,
};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFString};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionState {
    pub screen_capture: bool,
    pub accessibility: bool,
}

/// Screen Recording permission, without prompting.
pub fn screen_capture_granted() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Accessibility permission (needed to post CGEvents), without prompting.
pub fn accessibility_granted() -> bool {
    // SAFETY: plain query, no arguments.
    unsafe { AXIsProcessTrusted() }
}

/// System audio recording (the Core Audio process tap), without prompting: `Some(granted)`
/// from TCC's own preflight, `None` when macOS has no answer without a prompt (never asked)
/// or the private `TCCAccessPreflight` is not there. Like the other checks it reads the
/// grants of the process that launched this one.
pub fn system_audio_granted() -> Option<bool> {
    use std::ffi::{c_char, c_int, c_void};

    unsafe extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    type Preflight = unsafe extern "C" fn(service: *const c_void, options: *const c_void) -> c_int;
    const RTLD_LAZY: c_int = 0x1;
    // SAFETY: a path and a symbol name as C strings; a null handle or symbol is checked.
    let symbol = unsafe {
        let handle = dlopen(c"/System/Library/PrivateFrameworks/TCC.framework/TCC".as_ptr(), RTLD_LAZY);
        if handle.is_null() {
            return None;
        }
        dlsym(handle, c"TCCAccessPreflight".as_ptr())
    };
    if symbol.is_null() {
        return None;
    }
    // SAFETY: `TCCAccessPreflight(CFStringRef service, CFDictionaryRef options)` returns an
    // int (0 granted, 1 denied, 2 not determined); the service string lives for the call.
    let answer = unsafe {
        let preflight: Preflight = std::mem::transmute::<*mut c_void, Preflight>(symbol);
        let service = CFString::from_str("kTCCServiceAudioCapture");
        preflight((&*service as *const CFString).cast(), std::ptr::null())
    };
    match answer {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

pub fn check() -> PermissionState {
    PermissionState { screen_capture: screen_capture_granted(), accessibility: accessibility_granted() }
}

/// Asks for every permission, which makes macOS show its prompts: Screen Recording,
/// Accessibility, and system audio (one short process tap). Returns the state afterwards
/// plus whether the audio tap could be created. Only call from an explicit user action.
pub fn request_all() -> (PermissionState, bool) {
    let _ = CGRequestScreenCaptureAccess();
    // SAFETY: `kAXTrustedCheckOptionPrompt` is a valid static key; the dictionary and its
    // value are valid CF objects for the duration of the call.
    unsafe {
        let options = CFDictionary::<CFString, CFBoolean>::from_slices(
            &[kAXTrustedCheckOptionPrompt],
            &[CFBoolean::new(true)],
        );
        let _ = AXIsProcessTrustedWithOptions(Some(options.as_opaque()));
    }
    let audio = super::audio::probe_system_audio_tap();
    (check(), audio)
}
