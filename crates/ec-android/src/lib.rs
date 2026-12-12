//! The Android app core. Kotlin renders, plays audio and reads touch; everything else
//! (pairing, the host list, connecting, frame and audio queues, input) lives in
//! [`session`] and the setups menu's requests in [`tablet`] (neither has JNI; both are tested on
//! Linux), and the update check in [`update`]. The JNI surface is compiled on Android only.

pub mod session;
pub mod tablet;
pub mod update;

#[cfg(target_os = "android")]
mod jni_api;
