//! Setups on the tablet (`docs/setups.md`): the same JSON control requests as the desktop
//! station's endpoint, served to the app's web menu through JNI, and the setups other
//! devices send. [`state`] is the pure part, [`handover`] the connect-before-leave rule,
//! and [`Controller`] runs them over real connections.

mod bridge;
mod controller;
pub mod handover;
pub mod state;

pub use self::controller::{Controller, detected_device};
