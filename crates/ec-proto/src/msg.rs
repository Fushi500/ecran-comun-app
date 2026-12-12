//! Messages carried on reliable streams (control, input, clipboard transfers).
//!
//! Each message type has a fixed `type_id`. Payloads are postcard-encoded
//! structs. Compatibility rules (see `docs/protocol.md`):
//! - A new message gets a new `type_id`; receivers skip ids they do not know.
//! - A struct may grow only by appending fields at the end. Older receivers
//!   ignore the trailing bytes. A sender only fills appended fields when the
//!   peer's announced minor version knows them.
//! - Anything else is a major version bump (new ALPN).

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::input::InputEvent;
use crate::{Fingerprint, frame};

/// Device role announced in `Hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Host,
    Station,
    Extender,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    /// Synthetic frames used by tests and the loopback benchmark.
    Synthetic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    Opus,
    /// Synthetic audio used by tests.
    Synthetic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u8,
    pub name: String,
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
    /// True when the host created this display for an extender (virtual display).
    pub is_virtual: bool,
}

/// Bit set of input kinds a device can produce (client) or inject (host).
pub mod input_kind {
    pub const KEYBOARD: u32 = 1 << 0;
    pub const MOUSE: u32 = 1 << 1;
    pub const SCROLL: u32 = 1 << 2;
    pub const TEXT: u32 = 1 << 3;
    pub const TOUCH: u32 = 1 << 4;
    pub const PEN: u32 = 1 << 5;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardCaps {
    pub text: bool,
    pub image: bool,
    pub files: bool,
    pub max_file_bytes: u64,
}

/// What a device can do. Hosts list displays and encoders; clients list
/// decoders, the screen sizes they can show, and their input devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub displays: Vec<DisplayInfo>,
    pub video_codecs: Vec<Codec>,
    pub audio_codecs: Vec<AudioCodec>,
    pub input_kinds: u32,
    /// Host: plays audio out. Client: can play audio.
    pub audio_out: bool,
    /// Host: accepts a microphone stream. Client: can send one.
    pub microphone: bool,
    pub clipboard: ClipboardCaps,
    /// Host: accepts a camera stream from a client (`CameraStart` and camera datagrams).
    /// Appended at minor 3 (`CAMERA_INPUT_MINOR`): a host fills it only for peers that know
    /// it, and a decoder reads a shorter, older struct as `false`.
    pub camera_input: bool,
}

/// The struct as it was before `camera_input` was appended (minor 2 and earlier).
#[derive(Deserialize)]
struct CapabilitiesV2 {
    displays: Vec<DisplayInfo>,
    video_codecs: Vec<Codec>,
    audio_codecs: Vec<AudioCodec>,
    input_kinds: u32,
    audio_out: bool,
    microphone: bool,
    clipboard: ClipboardCaps,
}

impl From<CapabilitiesV2> for Capabilities {
    fn from(c: CapabilitiesV2) -> Self {
        Capabilities {
            displays: c.displays,
            video_codecs: c.video_codecs,
            audio_codecs: c.audio_codecs,
            input_kinds: c.input_kinds,
            audio_out: c.audio_out,
            microphone: c.microphone,
            clipboard: c.clipboard,
            camera_input: false,
        }
    }
}

/// A client starts sending a camera. Client to host, type 19. Frames follow as datagrams of
/// kind `Camera` with `stream = camera_id`. A host that does not know type 19 skips it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraStart {
    pub camera_id: u8,
    pub codec: Codec,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
}

/// Which side of the host's main display an extra screen goes (`docs/setups.md` section 2).
/// Right-side screens chain to the right of the main display in place order, left-side
/// screens to the left of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    #[default]
    Right,
    Left,
}

/// What one device does in a setup. The set cannot grow: a new action is a new minor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupAction {
    /// Show the device's own desktop.
    Desktop,
    /// Be a station of this host: its main display, audio.
    View { host: Fingerprint },
    /// Show this host's main display beside its owner. When `follow` is set, the device
    /// follows the main station's host from now on.
    Mirror { host: Fingerprint, follow: bool },
    /// Be an extra screen of this host; `place >= 2`, on `side` of its main display. When
    /// `follow` is set, the device follows the main station's host from now on. `side` travels
    /// after the assignments on the wire (see [`Setup`]); `None` when the sender did not send
    /// it (an older peer, or a host that relayed the setup without it): the receiver keeps
    /// the side it has.
    Extend { host: Fingerprint, place: u8, follow: bool, side: Option<Side> },
}

/// One device's part of a setup. `device` is the device's name in setups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub device: String,
    pub action: SetupAction,
}

/// What each portable device does at once (`docs/setups.md`). Client to host, forwarded by
/// the host to the other sessions, type 21. A peer below minor 4 skips it.
///
/// On the wire: the minor-4 struct (`issued_ms`, `nonce`, `label`, the assignments without
/// a side), then one byte with bit `i` set when assignment `i` is an `Extend` on the left.
/// An older peer stops reading before that byte. The byte is sent when any `Extend` has a
/// side; a payload without it reads as every side not given (`None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setup {
    /// The picker's wall clock, Unix ms.
    pub issued_ms: u64,
    /// Random per pick; with `issued_ms` it identifies the setup.
    pub nonce: u32,
    /// The menu entry, for notifications only.
    pub label: String,
    pub assignments: Vec<Assignment>,
}

/// One left-side bit per assignment fits in the byte after them.
const _: () = assert!(MAX_SETUP_ASSIGNMENTS <= 8);

/// `SetupAction` as minor 4 encodes it (no side).
#[derive(Serialize, Deserialize)]
enum SetupActionV4 {
    Desktop,
    View { host: Fingerprint },
    Mirror { host: Fingerprint, follow: bool },
    Extend { host: Fingerprint, place: u8, follow: bool },
}

#[derive(Serialize, Deserialize)]
struct AssignmentV4 {
    device: String,
    action: SetupActionV4,
}

/// `Setup` as minor 4 encodes it; the left-side byte follows it.
#[derive(Serialize, Deserialize)]
struct SetupV4 {
    issued_ms: u64,
    nonce: u32,
    label: String,
    #[serde(deserialize_with = "bounded_assignments")]
    assignments: Vec<AssignmentV4>,
}

impl Setup {
    fn encode_wire(&self) -> Result<Vec<u8>, MsgError> {
        let mut left = 0u8;
        let mut given = false;
        let assignments = self
            .assignments
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let action = match a.action {
                    SetupAction::Desktop => SetupActionV4::Desktop,
                    SetupAction::View { host } => SetupActionV4::View { host },
                    SetupAction::Mirror { host, follow } => SetupActionV4::Mirror { host, follow },
                    SetupAction::Extend { host, place, follow, side } => {
                        given |= side.is_some();
                        if side == Some(Side::Left) && i < 8 {
                            left |= 1 << i;
                        }
                        SetupActionV4::Extend { host, place, follow }
                    }
                };
                AssignmentV4 { device: a.device.clone(), action }
            })
            .collect();
        let v4 =
            SetupV4 { issued_ms: self.issued_ms, nonce: self.nonce, label: self.label.clone(), assignments };
        let mut out = pc(&v4)?;
        if given {
            out.push(left);
        }
        Ok(out)
    }

    /// Reads the minor-4 struct and the left-side byte after it when there is one. Bytes after
    /// that are left for a later minor.
    fn decode_wire(payload: &[u8]) -> Result<Setup, MsgError> {
        let (v4, rest) = postcard::take_from_bytes::<SetupV4>(payload)?;
        let left = rest.first().copied();
        let assignments = v4
            .assignments
            .into_iter()
            .enumerate()
            .map(|(i, a)| {
                let action = match a.action {
                    SetupActionV4::Desktop => SetupAction::Desktop,
                    SetupActionV4::View { host } => SetupAction::View { host },
                    SetupActionV4::Mirror { host, follow } => SetupAction::Mirror { host, follow },
                    SetupActionV4::Extend { host, place, follow } => {
                        let side =
                            left.map(|left| if left & (1 << i) != 0 { Side::Left } else { Side::Right });
                        SetupAction::Extend { host, place, follow, side }
                    }
                };
                Assignment { device: a.device, action }
            })
            .collect();
        Ok(Setup { issued_ms: v4.issued_ms, nonce: v4.nonce, label: v4.label, assignments })
    }
}

/// Reads at most `MAX_SETUP_ASSIGNMENTS` assignments. A longer list is refused after the
/// first element over the limit, so a crafted count cannot make the decoder allocate much.
fn bounded_assignments<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<AssignmentV4>, D::Error> {
    struct Bounded;
    impl<'de> serde::de::Visitor<'de> for Bounded {
        type Value = Vec<AssignmentV4>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {MAX_SETUP_ASSIGNMENTS} assignments")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            // No capacity from the declared length: it is untrusted.
            let mut out = Vec::new();
            while let Some(a) = seq.next_element::<AssignmentV4>()? {
                if out.len() == MAX_SETUP_ASSIGNMENTS {
                    return Err(serde::de::Error::custom("too many assignments"));
                }
                out.push(a);
            }
            Ok(out)
        }
    }
    d.deserialize_seq(Bounded)
}

/// Longest `Setup::label` in bytes.
pub const MAX_SETUP_LABEL: usize = 64;
/// Most assignments in one `Setup`.
pub const MAX_SETUP_ASSIGNMENTS: usize = 8;
/// Longest device name in bytes.
pub const MAX_SETUP_DEVICE: usize = 16;

impl Setup {
    /// Checks the size and name rules of untrusted input. `Message::decode` calls it.
    pub fn validate(&self) -> Result<(), MsgError> {
        if self.label.len() > MAX_SETUP_LABEL {
            return Err(MsgError::BadSetup(format!(
                "label is {} bytes, most {MAX_SETUP_LABEL}",
                self.label.len()
            )));
        }
        if self.assignments.len() > MAX_SETUP_ASSIGNMENTS {
            return Err(MsgError::BadSetup(format!(
                "{} assignments, most {MAX_SETUP_ASSIGNMENTS}",
                self.assignments.len()
            )));
        }
        for a in &self.assignments {
            if !valid_device_name(&a.device) {
                return Err(MsgError::BadSetup("device name must be 1 to 16 bytes of a-z, 0-9, -".into()));
            }
            if let SetupAction::Extend { place, .. } = a.action
                && place < 2
            {
                return Err(MsgError::BadSetup(format!("extend place is {place}, must be at least 2")));
            }
        }
        Ok(())
    }
}

/// Operating system codes of `DeviceInfo::os`. A code this build does not know reads as
/// `OTHER` through `os_or_other`.
pub mod os_code {
    pub const OTHER: u8 = 0;
    pub const MACOS: u8 = 1;
    pub const WINDOWS: u8 = 2;
    pub const LINUX: u8 = 3;
    pub const ANDROID: u8 = 4;
    pub const IOS: u8 = 5;
}

/// Product codes of `DeviceInfo::product`. A code this build does not know reads as
/// `UNKNOWN` through `product_or_unknown`.
pub mod product_code {
    pub const UNKNOWN: u8 = 0;
    pub const LAPTOP: u8 = 1;
    pub const TABLET: u8 = 2;
    pub const PHONE: u8 = 3;
    pub const DESKTOP: u8 = 4;
}

/// Bits of `DeviceInfo::caps`. Unknown bits are kept.
pub mod device_caps {
    /// The device has a screen of its own.
    pub const OWN_SCREEN: u8 = 1;
    /// The device can be a host.
    pub const HOST: u8 = 2;
    /// The device can be an extra screen of a host.
    pub const EXTEND: u8 = 4;
    /// The device can be the station.
    pub const STATION: u8 = 8;
}

/// Most entries in one `Devices`.
pub const MAX_DEVICES: usize = 32;

/// What a device says about itself (`docs/setups.md` section 1). Client to host, type 22,
/// right after `Hello`. A host below minor 4 skips it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// The device's name in setups, same rule as `Assignment::device`.
    pub name: String,
    /// `os_code`; unknown codes read as other.
    pub os: u8,
    /// `product_code`; unknown codes read as unknown.
    pub product: u8,
    /// `device_caps` bit set.
    pub caps: u8,
    /// False when the detection was a guess.
    pub sure: bool,
}

impl DeviceInfo {
    /// `os`, with a code this build does not know read as `os_code::OTHER`.
    pub fn os_or_other(&self) -> u8 {
        match self.os {
            os_code::MACOS | os_code::WINDOWS | os_code::LINUX | os_code::ANDROID | os_code::IOS => self.os,
            _ => os_code::OTHER,
        }
    }

    /// `product`, with a code this build does not know read as `product_code::UNKNOWN`.
    pub fn product_or_unknown(&self) -> u8 {
        match self.product {
            product_code::LAPTOP | product_code::TABLET | product_code::PHONE | product_code::DESKTOP => {
                self.product
            }
            _ => product_code::UNKNOWN,
        }
    }

    pub fn has_cap(&self, bit: u8) -> bool {
        self.caps & bit != 0
    }

    /// Checks the name rule of untrusted input. `Message::decode` calls it.
    pub fn validate(&self) -> Result<(), MsgError> {
        if valid_device_name(&self.name) {
            Ok(())
        } else {
            Err(MsgError::BadDevices("device name must be 1 to 16 bytes of a-z, 0-9, -".into()))
        }
    }
}

/// One connected device and the fingerprint it proved in TLS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceEntry {
    pub fingerprint: Fingerprint,
    pub info: DeviceInfo,
}

/// Every device a host knows right now, itself first. Host to client, type 23, sent on
/// connect and on every change. Live state, never replayed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Devices {
    #[serde(deserialize_with = "bounded_devices")]
    pub devices: Vec<DeviceEntry>,
}

impl Devices {
    pub fn validate(&self) -> Result<(), MsgError> {
        if self.devices.len() > MAX_DEVICES {
            return Err(MsgError::BadDevices(format!("{} devices, most {MAX_DEVICES}", self.devices.len())));
        }
        self.devices.iter().try_for_each(|d| d.info.validate())
    }
}

/// Reads at most `MAX_DEVICES` entries, like `bounded_assignments`.
fn bounded_devices<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<DeviceEntry>, D::Error> {
    struct Bounded;
    impl<'de> serde::de::Visitor<'de> for Bounded {
        type Value = Vec<DeviceEntry>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {MAX_DEVICES} devices")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(e) = seq.next_element::<DeviceEntry>()? {
                if out.len() == MAX_DEVICES {
                    return Err(serde::de::Error::custom("too many devices"));
                }
                out.push(e);
            }
            Ok(out)
        }
    }
    d.deserialize_seq(Bounded)
}

fn valid_device_name(name: &str) -> bool {
    (1..=MAX_SETUP_DEVICE).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub proto_major: u16,
    pub proto_minor: u16,
    pub role: Role,
    pub device_name: String,
    pub software: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscribe {
    pub display_id: u8,
    pub codec: Codec,
    pub max_fps: u16,
    /// Reed-Solomon parity as a percentage of data shards (0 disables FEC).
    pub fec_percent: u8,
    /// Subscribe as a mirror beside the display's owner. Appended at minor 4 (`SETUP_MINOR`):
    /// a client sends a mirror subscription only to a minor-4 or higher host, and a decoder
    /// reads a shorter, older struct as `false`.
    pub mirror: bool,
}

/// The struct as it was before `mirror` was appended (minor 3 and earlier).
#[derive(Serialize, Deserialize)]
struct SubscribeV3 {
    display_id: u8,
    codec: Codec,
    max_fps: u16,
    fec_percent: u8,
}

impl From<SubscribeV3> for Subscribe {
    fn from(s: SubscribeV3) -> Self {
        Subscribe {
            display_id: s.display_id,
            codec: s.codec,
            max_fps: s.max_fps,
            fec_percent: s.fec_percent,
            mirror: false,
        }
    }
}

/// The largest picture and bitrate a client wants for one display. Sent before
/// `Subscribe` and applied when the host starts that display's stream; 0 means no limit.
/// A host that does not know this message skips it and streams the display as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoLimits {
    pub display_id: u8,
    pub max_width: u16,
    pub max_height: u16,
    pub max_kbps: u32,
}

/// Who draws the mouse cursor on one display. Sent before `Subscribe` and applied when the
/// host starts that display's stream. With `client_side` set, a host that knows this message
/// and can read the cursor stops drawing it into the video and sends `CursorShape` and
/// `CursorState` instead. A host that does not know it skips it and keeps drawing the cursor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorMode {
    pub display_id: u8,
    pub client_side: bool,
}

/// Which side of the host's main display an extender's virtual display goes. Client to
/// host, type 24, sent before `Subscribe` next to `VideoLimits` and applied when the host
/// makes that display; without it the display goes on the right. A host that does not know
/// it skips it and makes the display on the right.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplaySide {
    pub display_id: u8,
    pub side: Side,
}

/// Largest cursor image side in pixels.
pub const MAX_CURSOR_SIDE: u16 = 256;

/// One cursor image, sent once per new shape; the station keeps shapes by `id`.
/// `rgba` is straight (not premultiplied) RGBA8, row-major, `width * height * 4` bytes.
/// `hot_x` and `hot_y` are the click point inside the image; a station clamps them into it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShape {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

impl CursorShape {
    /// Checks the size rules of untrusted input: 1 to 256 pixels per side and exactly
    /// `width * height * 4` bytes of pixels.
    pub fn validate(&self) -> Result<(), MsgError> {
        let side_ok = |v: u16| (1..=MAX_CURSOR_SIDE).contains(&v);
        if !side_ok(self.width) || !side_ok(self.height) {
            return Err(MsgError::BadCursorShape(format!(
                "{}x{} is outside 1..={MAX_CURSOR_SIDE} pixels per side",
                self.width, self.height
            )));
        }
        let want = usize::from(self.width) * usize::from(self.height) * 4;
        if self.rgba.len() != want {
            return Err(MsgError::BadCursorShape(format!(
                "{} pixel bytes for {}x{}, expected {want}",
                self.rgba.len(),
                self.width,
                self.height
            )));
        }
        Ok(())
    }
}

/// Where the host's cursor is on one display. The position is in the display scaled to
/// `ref_width` x `ref_height`, exactly like `Input::MousePosition`. Sent when anything
/// changed, at most every 8 ms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorState {
    pub display_id: u8,
    pub x: u16,
    pub y: u16,
    pub ref_width: u16,
    pub ref_height: u16,
    /// The `CursorShape::id` to draw. A station that does not have it keeps its last shape.
    pub shape_id: u32,
    pub visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubscribeResult {
    Ok { display_id: u8 },
    Refused { display_id: u8, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    NotSubscribed,
    BadMessage,
    TooLarge,
    Refused,
    /// A display's capture ended on the host (the system stopped it). The assignment is
    /// gone; subscribe again.
    StreamEnded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorMsg {
    pub code: ErrorCode,
    pub detail: String,
}

/// Header of a clipboard transfer stream. Exactly `size` raw bytes follow on
/// the same stream, then the 32-byte SHA-256 of those bytes (so the sender
/// hashes while it streams and reads a large file only once).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferOffer {
    pub kind: TransferKind,
    /// File name only (no directories); the receiver sanitizes it again.
    pub name: String,
    pub mime: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferKind {
    File,
    Image,
    ClipboardFile { batch: u32, index: u32, count: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferReply {
    Accept,
    Reject {
        reason: String,
    },
    /// Sent after the last byte: the hash matched and the file is stored.
    Done,
    Failed {
        reason: String,
    },
}

/// The base name and size of a file on a peer's clipboard.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
}

impl std::fmt::Debug for FileEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileEntry").field("size", &self.size).finish_non_exhaustive()
    }
}

impl std::fmt::Debug for TransferOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferOffer")
            .field("kind", &self.kind)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Every message type. `Unknown` stands for a type id this build does not know.
#[derive(Clone, PartialEq)]
pub enum Message {
    Hello(Hello),
    Capabilities(Capabilities),
    Subscribe(Subscribe),
    SubscribeResult(SubscribeResult),
    VideoLimits(VideoLimits),
    CameraStart(CameraStart),
    CameraStop {
        camera_id: u8,
    },
    Setup(Setup),
    DeviceInfo(DeviceInfo),
    Devices(Devices),
    CursorMode(CursorMode),
    DisplaySide(DisplaySide),
    CursorShape(CursorShape),
    CursorState(CursorState),
    Unsubscribe {
        display_id: u8,
    },
    /// Station makes this host active: audio out and clipboard follow it.
    Activate,
    Deactivate,
    KeyframeRequest {
        display_id: u8,
        last_good_frame: u32,
    },
    Ping {
        seq: u32,
        ts_us: u64,
    },
    Pong {
        seq: u32,
        ts_us: u64,
    },
    ClipboardText {
        ts_us: u64,
        text: String,
    },
    ClipboardFiles {
        seq: u32,
        files: Vec<FileEntry>,
        folders: u32,
    },
    ClipboardFetch {
        seq: u32,
    },
    Error(ErrorMsg),
    Input(InputEvent),
    TransferOffer(TransferOffer),
    TransferReply(TransferReply),
    PairStart {
        client_name: String,
        spake: Vec<u8>,
    },
    PairReply {
        host_name: String,
        spake: Vec<u8>,
        confirm: [u8; 32],
    },
    PairConfirm {
        confirm: [u8; 32],
    },
    PairResult {
        ok: bool,
        host_fingerprint: Fingerprint,
    },
    Unknown {
        type_id: u16,
    },
}

/// Stable type ids. Never reuse a retired id.
pub mod type_id {
    pub const HELLO: u16 = 1;
    pub const CAPABILITIES: u16 = 2;
    pub const SUBSCRIBE: u16 = 3;
    pub const SUBSCRIBE_RESULT: u16 = 4;
    pub const UNSUBSCRIBE: u16 = 5;
    pub const ACTIVATE: u16 = 6;
    pub const DEACTIVATE: u16 = 7;
    pub const KEYFRAME_REQUEST: u16 = 8;
    pub const PING: u16 = 9;
    pub const PONG: u16 = 10;
    pub const CLIPBOARD_TEXT: u16 = 11;
    pub const ERROR: u16 = 12;
    pub const VIDEO_LIMITS: u16 = 13;
    pub const CLIPBOARD_FILES: u16 = 14;
    pub const CLIPBOARD_FETCH: u16 = 15;
    pub const CURSOR_MODE: u16 = 16;
    pub const CURSOR_SHAPE: u16 = 17;
    pub const CURSOR_STATE: u16 = 18;
    pub const CAMERA_START: u16 = 19;
    pub const CAMERA_STOP: u16 = 20;
    pub const SETUP: u16 = 21;
    pub const DEVICE_INFO: u16 = 22;
    pub const DEVICES: u16 = 23;
    pub const DISPLAY_SIDE: u16 = 24;
    pub const INPUT: u16 = 32;
    pub const TRANSFER_OFFER: u16 = 48;
    pub const TRANSFER_REPLY: u16 = 49;
    pub const PAIR_START: u16 = 64;
    pub const PAIR_REPLY: u16 = 65;
    pub const PAIR_CONFIRM: u16 = 66;
    pub const PAIR_RESULT: u16 = 67;
}

#[derive(Debug, thiserror::Error)]
pub enum MsgError {
    #[error("postcard: {0}")]
    Postcard(#[from] postcard::Error),
    #[error(transparent)]
    Frame(#[from] frame::FrameError),
    #[error("cannot encode Message::Unknown")]
    EncodeUnknown,
    #[error("bad cursor shape: {0}")]
    BadCursorShape(String),
    #[error("bad setup: {0}")]
    BadSetup(String),
    #[error("bad devices: {0}")]
    BadDevices(String),
}

#[derive(Serialize, Deserialize)]
struct KeyframeReq {
    display_id: u8,
    last_good_frame: u32,
}
#[derive(Serialize, Deserialize)]
struct PingBody {
    seq: u32,
    ts_us: u64,
}
#[derive(Serialize, Deserialize)]
struct ClipText {
    ts_us: u64,
    text: String,
}
#[derive(Serialize, Deserialize)]
struct ClipFiles<F> {
    seq: u32,
    files: F,
    folders: u32,
}
#[derive(Serialize, Deserialize)]
struct PairStartBody {
    client_name: String,
    spake: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
struct PairReplyBody {
    host_name: String,
    spake: Vec<u8>,
    confirm: [u8; 32],
}
#[derive(Serialize, Deserialize)]
struct PairResultBody {
    ok: bool,
    host_fingerprint: Fingerprint,
}

fn pc<T: Serialize>(v: &T) -> Result<Vec<u8>, MsgError> {
    Ok(postcard::to_stdvec(v)?)
}

fn de<T: DeserializeOwned>(b: &[u8]) -> Result<T, MsgError> {
    Ok(postcard::from_bytes(b)?)
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Message").field("type_id", &self.type_id()).finish_non_exhaustive()
    }
}

impl Message {
    pub fn type_id(&self) -> u16 {
        match self {
            Self::Hello(..) => type_id::HELLO,
            Self::Capabilities(..) => type_id::CAPABILITIES,
            Self::Subscribe(..) => type_id::SUBSCRIBE,
            Self::SubscribeResult(..) => type_id::SUBSCRIBE_RESULT,
            Self::VideoLimits(..) => type_id::VIDEO_LIMITS,
            Self::CameraStart(..) => type_id::CAMERA_START,
            Self::CameraStop { .. } => type_id::CAMERA_STOP,
            Self::Setup(..) => type_id::SETUP,
            Self::DeviceInfo(..) => type_id::DEVICE_INFO,
            Self::Devices(..) => type_id::DEVICES,
            Self::CursorMode(..) => type_id::CURSOR_MODE,
            Self::DisplaySide(..) => type_id::DISPLAY_SIDE,
            Self::CursorShape(..) => type_id::CURSOR_SHAPE,
            Self::CursorState(..) => type_id::CURSOR_STATE,
            Self::Unsubscribe { .. } => type_id::UNSUBSCRIBE,
            Self::Activate => type_id::ACTIVATE,
            Self::Deactivate => type_id::DEACTIVATE,
            Self::KeyframeRequest { .. } => type_id::KEYFRAME_REQUEST,
            Self::Ping { .. } => type_id::PING,
            Self::Pong { .. } => type_id::PONG,
            Self::ClipboardText { .. } => type_id::CLIPBOARD_TEXT,
            Self::ClipboardFiles { .. } => type_id::CLIPBOARD_FILES,
            Self::ClipboardFetch { .. } => type_id::CLIPBOARD_FETCH,
            Self::Error(..) => type_id::ERROR,
            Self::Input(..) => type_id::INPUT,
            Self::TransferOffer(..) => type_id::TRANSFER_OFFER,
            Self::TransferReply(..) => type_id::TRANSFER_REPLY,
            Self::PairStart { .. } => type_id::PAIR_START,
            Self::PairReply { .. } => type_id::PAIR_REPLY,
            Self::PairConfirm { .. } => type_id::PAIR_CONFIRM,
            Self::PairResult { .. } => type_id::PAIR_RESULT,
            Self::Unknown { type_id } => *type_id,
        }
    }

    /// Encode to `(type_id, payload)`.
    pub fn encode_parts(&self) -> Result<(u16, Vec<u8>), MsgError> {
        use type_id as t;
        Ok(match self {
            Message::Hello(m) => (t::HELLO, pc(m)?),
            Message::Capabilities(m) => (t::CAPABILITIES, pc(m)?),
            Message::Subscribe(m) => (t::SUBSCRIBE, pc(m)?),
            Message::VideoLimits(m) => (t::VIDEO_LIMITS, pc(m)?),
            Message::CameraStart(m) => (t::CAMERA_START, pc(m)?),
            Message::CameraStop { camera_id } => (t::CAMERA_STOP, pc(camera_id)?),
            Message::Setup(m) => (t::SETUP, m.encode_wire()?),
            Message::DeviceInfo(m) => (t::DEVICE_INFO, pc(m)?),
            Message::Devices(m) => (t::DEVICES, pc(m)?),
            Message::CursorMode(m) => (t::CURSOR_MODE, pc(m)?),
            Message::DisplaySide(m) => (t::DISPLAY_SIDE, pc(m)?),
            Message::CursorShape(m) => {
                m.validate()?;
                (t::CURSOR_SHAPE, pc(m)?)
            }
            Message::CursorState(m) => (t::CURSOR_STATE, pc(m)?),
            Message::SubscribeResult(m) => (t::SUBSCRIBE_RESULT, pc(m)?),
            Message::Unsubscribe { display_id } => (t::UNSUBSCRIBE, pc(display_id)?),
            Message::Activate => (t::ACTIVATE, Vec::new()),
            Message::Deactivate => (t::DEACTIVATE, Vec::new()),
            Message::KeyframeRequest { display_id, last_good_frame } => (
                t::KEYFRAME_REQUEST,
                pc(&KeyframeReq { display_id: *display_id, last_good_frame: *last_good_frame })?,
            ),
            Message::Ping { seq, ts_us } => (t::PING, pc(&PingBody { seq: *seq, ts_us: *ts_us })?),
            Message::Pong { seq, ts_us } => (t::PONG, pc(&PingBody { seq: *seq, ts_us: *ts_us })?),
            Message::ClipboardText { ts_us, text } => {
                (t::CLIPBOARD_TEXT, pc(&ClipText { ts_us: *ts_us, text: text.clone() })?)
            }
            Message::ClipboardFiles { seq, files, folders } => {
                (t::CLIPBOARD_FILES, pc(&ClipFiles { seq: *seq, files, folders: *folders })?)
            }
            Message::ClipboardFetch { seq } => (t::CLIPBOARD_FETCH, pc(seq)?),
            Message::Error(m) => (t::ERROR, pc(m)?),
            Message::Input(m) => (t::INPUT, pc(m)?),
            Message::TransferOffer(m) => (t::TRANSFER_OFFER, pc(m)?),
            Message::TransferReply(m) => (t::TRANSFER_REPLY, pc(m)?),
            Message::PairStart { client_name, spake } => (
                t::PAIR_START,
                pc(&PairStartBody { client_name: client_name.clone(), spake: spake.clone() })?,
            ),
            Message::PairReply { host_name, spake, confirm } => (
                t::PAIR_REPLY,
                pc(&PairReplyBody { host_name: host_name.clone(), spake: spake.clone(), confirm: *confirm })?,
            ),
            Message::PairConfirm { confirm } => (t::PAIR_CONFIRM, pc(confirm)?),
            Message::PairResult { ok, host_fingerprint } => {
                (t::PAIR_RESULT, pc(&PairResultBody { ok: *ok, host_fingerprint: *host_fingerprint })?)
            }
            Message::Unknown { .. } => return Err(MsgError::EncodeUnknown),
        })
    }

    /// Encode to `(type_id, payload)` for a peer that announced `peer_minor`.
    /// Appended fields the peer does not know (such as `Subscribe::mirror` below
    /// `SETUP_MINOR`) are omitted so the payload matches the older struct exactly.
    pub fn encode_parts_for(&self, peer_minor: u16) -> Result<(u16, Vec<u8>), MsgError> {
        if let Message::Subscribe(m) = self
            && peer_minor < crate::SETUP_MINOR
        {
            return Ok((
                type_id::SUBSCRIBE,
                pc(&SubscribeV3 {
                    display_id: m.display_id,
                    codec: m.codec,
                    max_fps: m.max_fps,
                    fec_percent: m.fec_percent,
                })?,
            ));
        }
        self.encode_parts()
    }

    /// Encode to a complete frame (header plus payload).
    pub fn to_frame(&self) -> Result<Vec<u8>, MsgError> {
        let (id, payload) = self.encode_parts()?;
        Ok(frame::encode_frame(id, &payload)?)
    }

    /// Encode small, high-frequency control/input messages directly into a caller-supplied
    /// stack buffer (`frame::HEADER_LEN` header + postcard payload) with zero heap
    /// allocations. Returns `Ok(Some(total_len))` if written, or `Ok(None)` if the caller
    /// should fall back to [`Self::to_frame`].
    pub fn write_frame_into(&self, buf: &mut [u8]) -> Result<Option<usize>, MsgError> {
        use type_id as t;
        if buf.len() < frame::HEADER_LEN {
            return Ok(None);
        }
        let body = &mut buf[frame::HEADER_LEN..];
        let encoded = match self {
            Message::Input(m) => (t::INPUT, postcard::to_slice(m, body)),
            Message::CursorState(m) => (t::CURSOR_STATE, postcard::to_slice(m, body)),
            Message::Ping { seq, ts_us } => {
                (t::PING, postcard::to_slice(&PingBody { seq: *seq, ts_us: *ts_us }, body))
            }
            Message::Pong { seq, ts_us } => {
                (t::PONG, postcard::to_slice(&PingBody { seq: *seq, ts_us: *ts_us }, body))
            }
            Message::Activate => (t::ACTIVATE, Ok(&mut body[..0])),
            Message::Deactivate => (t::DEACTIVATE, Ok(&mut body[..0])),
            Message::KeyframeRequest { display_id, last_good_frame } => (
                t::KEYFRAME_REQUEST,
                postcard::to_slice(
                    &KeyframeReq { display_id: *display_id, last_good_frame: *last_good_frame },
                    body,
                ),
            ),
            Message::Unsubscribe { display_id } => (t::UNSUBSCRIBE, postcard::to_slice(display_id, body)),
            Message::CameraStop { camera_id } => (t::CAMERA_STOP, postcard::to_slice(camera_id, body)),
            Message::ClipboardFetch { seq } => (t::CLIPBOARD_FETCH, postcard::to_slice(seq, body)),
            _ => return Ok(None),
        };
        let (type_id, slice) = match encoded {
            (id, Ok(s)) => (id, s),
            (_, Err(postcard::Error::SerializeBufferFull)) => return Ok(None),
            (_, Err(e)) => return Err(e.into()),
        };
        let len = slice.len();
        let len_u32 = u32::try_from(len).map_err(|_| frame::FrameError::TooLarge(u32::MAX))?;
        if len_u32 > frame::MAX_FRAME_LEN {
            return Err(frame::FrameError::TooLarge(len_u32).into());
        }
        let hdr = frame::FrameHeader { type_id, len: len_u32 }.to_bytes();
        buf[..frame::HEADER_LEN].copy_from_slice(&hdr);
        Ok(Some(frame::HEADER_LEN + len))
    }

    /// Encode to a complete frame (header plus payload) for a peer that announced `peer_minor`.
    pub fn to_frame_for(&self, peer_minor: u16) -> Result<Vec<u8>, MsgError> {
        let (id, payload) = self.encode_parts_for(peer_minor)?;
        Ok(frame::encode_frame(id, &payload)?)
    }

    /// Decode a payload. Unknown type ids decode to `Message::Unknown` so the
    /// caller can skip them; a known id with a malformed payload is an error.
    pub fn decode(id: u16, payload: &[u8]) -> Result<Message, MsgError> {
        use type_id as t;
        Ok(match id {
            t::HELLO => Message::Hello(de(payload)?),
            // A host below minor 3 sends the struct without `camera_input`.
            t::CAPABILITIES => Message::Capabilities(
                de::<Capabilities>(payload).or_else(|_| de::<CapabilitiesV2>(payload).map(Into::into))?,
            ),
            // A client below minor 4 sends the struct without `mirror`.
            t::SUBSCRIBE => {
                Message::Subscribe(de::<Subscribe>(payload).or_else(
                    |err| match postcard::take_from_bytes::<SubscribeV3>(payload) {
                        Ok((old, [])) => Ok(old.into()),
                        _ => Err(err),
                    },
                )?)
            }
            t::VIDEO_LIMITS => Message::VideoLimits(de(payload)?),
            t::CAMERA_START => Message::CameraStart(de(payload)?),
            t::CAMERA_STOP => Message::CameraStop { camera_id: de(payload)? },
            t::SETUP => {
                let setup = Setup::decode_wire(payload)?;
                setup.validate()?;
                Message::Setup(setup)
            }
            t::DEVICE_INFO => {
                let info: DeviceInfo = de(payload)?;
                info.validate()?;
                Message::DeviceInfo(info)
            }
            t::DEVICES => {
                let devices: Devices = de(payload)?;
                devices.validate()?;
                Message::Devices(devices)
            }
            t::CURSOR_MODE => Message::CursorMode(de(payload)?),
            t::DISPLAY_SIDE => Message::DisplaySide(de(payload)?),
            t::CURSOR_SHAPE => {
                let shape: CursorShape = de(payload)?;
                shape.validate()?;
                Message::CursorShape(shape)
            }
            t::CURSOR_STATE => Message::CursorState(de(payload)?),
            t::SUBSCRIBE_RESULT => Message::SubscribeResult(de(payload)?),
            t::UNSUBSCRIBE => Message::Unsubscribe { display_id: de(payload)? },
            t::ACTIVATE => Message::Activate,
            t::DEACTIVATE => Message::Deactivate,
            t::KEYFRAME_REQUEST => {
                let b: KeyframeReq = de(payload)?;
                Message::KeyframeRequest { display_id: b.display_id, last_good_frame: b.last_good_frame }
            }
            t::PING => {
                let b: PingBody = de(payload)?;
                Message::Ping { seq: b.seq, ts_us: b.ts_us }
            }
            t::PONG => {
                let b: PingBody = de(payload)?;
                Message::Pong { seq: b.seq, ts_us: b.ts_us }
            }
            t::CLIPBOARD_TEXT => {
                let b: ClipText = de(payload)?;
                Message::ClipboardText { ts_us: b.ts_us, text: b.text }
            }
            t::CLIPBOARD_FILES => {
                let b: ClipFiles<Vec<FileEntry>> = de(payload)?;
                Message::ClipboardFiles { seq: b.seq, files: b.files, folders: b.folders }
            }
            t::CLIPBOARD_FETCH => Message::ClipboardFetch { seq: de(payload)? },
            t::ERROR => Message::Error(de(payload)?),
            t::INPUT => Message::Input(de(payload)?),
            t::TRANSFER_OFFER => Message::TransferOffer(de(payload)?),
            t::TRANSFER_REPLY => Message::TransferReply(de(payload)?),
            t::PAIR_START => {
                let b: PairStartBody = de(payload)?;
                Message::PairStart { client_name: b.client_name, spake: b.spake }
            }
            t::PAIR_REPLY => {
                let b: PairReplyBody = de(payload)?;
                Message::PairReply { host_name: b.host_name, spake: b.spake, confirm: b.confirm }
            }
            t::PAIR_CONFIRM => Message::PairConfirm { confirm: de(payload)? },
            t::PAIR_RESULT => {
                let b: PairResultBody = de(payload)?;
                Message::PairResult { ok: b.ok, host_fingerprint: b.host_fingerprint }
            }
            other => Message::Unknown { type_id: other },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{Input, KeyAction};

    fn roundtrip(m: Message) {
        let (id, p) = m.encode_parts().unwrap();
        assert_eq!(Message::decode(id, &p).unwrap(), m);
    }

    #[test]
    fn all_messages_roundtrip() {
        roundtrip(Message::Hello(Hello {
            proto_major: 0,
            proto_minor: 1,
            role: Role::Station,
            device_name: "pc".into(),
            software: "ecran-comun 0.1.0".into(),
        }));
        roundtrip(Message::Subscribe(Subscribe {
            display_id: 1,
            codec: Codec::Hevc,
            max_fps: 60,
            fec_percent: 20,
            mirror: false,
        }));
        roundtrip(Message::Subscribe(Subscribe {
            display_id: 0,
            codec: Codec::H264,
            max_fps: 30,
            fec_percent: 10,
            mirror: true,
        }));
        roundtrip(Message::VideoLimits(VideoLimits {
            display_id: 0,
            max_width: 1920,
            max_height: 1080,
            max_kbps: 20_000,
        }));
        roundtrip(Message::CursorMode(CursorMode { display_id: 2, client_side: true }));
        roundtrip(Message::CursorShape(CursorShape {
            id: 7,
            width: 2,
            height: 3,
            hot_x: 1,
            hot_y: 0,
            rgba: (0..24).collect(),
        }));
        roundtrip(Message::CursorState(CursorState {
            display_id: 1,
            x: 640,
            y: 360,
            ref_width: 1280,
            ref_height: 720,
            shape_id: 7,
            visible: true,
        }));
        roundtrip(Message::SubscribeResult(SubscribeResult::Refused {
            display_id: 1,
            reason: "taken".into(),
        }));
        roundtrip(Message::CameraStart(CameraStart {
            camera_id: 0,
            codec: Codec::H264,
            width: 1280,
            height: 720,
            fps: 30,
        }));
        roundtrip(Message::CameraStop { camera_id: 2 });
        roundtrip(Message::Setup(sample_setup()));
        roundtrip(Message::Unsubscribe { display_id: 3 });
        roundtrip(Message::Activate);
        roundtrip(Message::KeyframeRequest { display_id: 0, last_good_frame: 99 });
        roundtrip(Message::Ping { seq: 1, ts_us: 2 });
        roundtrip(Message::ClipboardText { ts_us: 5, text: "ă î ș ț".into() });
        roundtrip(Message::ClipboardFiles {
            seq: 9,
            files: vec![FileEntry { name: "sample.bin".into(), size: 4096 }],
            folders: 1,
        });
        roundtrip(Message::ClipboardFetch { seq: 9 });
        roundtrip(Message::TransferOffer(TransferOffer {
            kind: TransferKind::ClipboardFile { batch: 9, index: 0, count: 3 },
            name: "sample.bin".into(),
            mime: "application/octet-stream".into(),
            size: 4096,
        }));
        roundtrip(Message::Input(InputEvent {
            display_id: 1,
            ts_us: 9,
            input: Input::Key { key_code: 0x41, action: KeyAction::Down, modifiers: 0 },
        }));
        roundtrip(Message::PairResult { ok: true, host_fingerprint: [7; 32] });
    }

    fn caps(camera_input: bool) -> Capabilities {
        Capabilities {
            displays: vec![DisplayInfo {
                id: 0,
                name: "main".into(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                is_virtual: false,
            }],
            video_codecs: vec![Codec::H264],
            audio_codecs: vec![AudioCodec::Opus],
            input_kinds: input_kind::KEYBOARD,
            audio_out: true,
            microphone: true,
            clipboard: ClipboardCaps { text: true, image: false, files: false, max_file_bytes: 7 },
            camera_input,
        }
    }

    fn shape(width: u16, height: u16, len: usize) -> CursorShape {
        CursorShape { id: 1, width, height, hot_x: 0, hot_y: 0, rgba: vec![0x80; len] }
    }

    #[test]
    fn largest_cursor_shape_fits_one_frame() {
        let m = Message::CursorShape(shape(256, 256, 256 * 256 * 4));
        let (id, p) = m.encode_parts().unwrap();
        assert!(p.len() < frame::MAX_FRAME_LEN as usize);
        assert_eq!(Message::decode(id, &p).unwrap(), m);
    }

    #[test]
    fn cursor_shape_with_wrong_sizes_is_refused_on_decode_and_encode() {
        let bad = [
            shape(2, 2, 15),               // one byte short
            shape(2, 2, 17),               // one byte over
            shape(0, 4, 0),                // empty
            shape(4, 0, 0),                // empty
            shape(257, 1, 257 * 4),        // too wide
            shape(1, 257, 257 * 4),        // too tall
            shape(u16::MAX, u16::MAX, 16), // the product overflows a u32
        ];
        for s in bad {
            let payload = postcard::to_stdvec(&s).unwrap();
            assert!(
                matches!(Message::decode(type_id::CURSOR_SHAPE, &payload), Err(MsgError::BadCursorShape(_))),
                "{}x{} with {} bytes was accepted",
                s.width,
                s.height,
                s.rgba.len()
            );
            assert!(Message::CursorShape(s).encode_parts().is_err());
        }
    }

    fn sample_setup() -> Setup {
        Setup {
            issued_ms: 1_700_000_000_000,
            nonce: 7,
            label: "Only the tablet shows X".into(),
            assignments: vec![
                Assignment { device: "laptop".into(), action: SetupAction::Desktop },
                Assignment { device: "tablet".into(), action: SetupAction::View { host: [1; 32] } },
                Assignment {
                    device: "box-a".into(),
                    action: SetupAction::Mirror { host: [1; 32], follow: false },
                },
                Assignment {
                    device: "box-b".into(),
                    action: SetupAction::Extend {
                        host: [2; 32],
                        place: 2,
                        follow: true,
                        side: Some(Side::Right),
                    },
                },
            ],
        }
    }

    #[test]
    fn setup_id_is_stable_and_valid_setup_passes() {
        assert_eq!(Message::Setup(sample_setup()).type_id(), 21);
        sample_setup().validate().unwrap();
    }

    #[test]
    fn setup_follow_flag_roundtrips() {
        let setup = Setup {
            issued_ms: 1_700_000_000_001,
            nonce: 9,
            label: "Follow flags".into(),
            assignments: vec![
                Assignment {
                    device: "box-a".into(),
                    action: SetupAction::Mirror { host: [1; 32], follow: false },
                },
                Assignment {
                    device: "box-b".into(),
                    action: SetupAction::Mirror { host: [1; 32], follow: true },
                },
                Assignment {
                    device: "box-c".into(),
                    action: SetupAction::Extend {
                        host: [2; 32],
                        place: 2,
                        follow: false,
                        side: Some(Side::Right),
                    },
                },
                Assignment {
                    device: "box-d".into(),
                    action: SetupAction::Extend {
                        host: [2; 32],
                        place: 3,
                        follow: true,
                        side: Some(Side::Right),
                    },
                },
            ],
        };
        setup.validate().unwrap();
        roundtrip(Message::Setup(setup));
    }

    #[test]
    fn setup_sides_roundtrip_after_the_assignments() {
        let mut s = sample_setup();
        s.assignments[2].action =
            SetupAction::Extend { host: [2; 32], place: 3, follow: false, side: Some(Side::Left) };
        s.assignments.push(Assignment {
            device: "box-c".into(),
            action: SetupAction::Extend { host: [2; 32], place: 4, follow: true, side: Some(Side::Left) },
        });
        roundtrip(Message::Setup(s.clone()));
        let (_, p) = Message::Setup(s).encode_parts().unwrap();
        // Assignments 2 and 4 are on the left; the byte comes last.
        assert_eq!(p.last(), Some(&0b1_0100));
    }

    #[test]
    fn a_setup_without_sides_reads_as_not_given_and_an_older_reader_skips_them() {
        // What a minor-4 peer sends: the struct alone, no side byte.
        let v4 = SetupV4 {
            issued_ms: 5,
            nonce: 6,
            label: "old".into(),
            assignments: vec![AssignmentV4 {
                device: "tab".into(),
                action: SetupActionV4::Extend { host: [3; 32], place: 2, follow: true },
            }],
        };
        let old = postcard::to_stdvec(&v4).unwrap();
        let Message::Setup(read) = Message::decode(type_id::SETUP, &old).unwrap() else { panic!() };
        assert_eq!(
            read.assignments[0].action,
            SetupAction::Extend { host: [3; 32], place: 2, follow: true, side: None }
        );
        // Relayed on as it came: still no side byte, so the next reader keeps its own side too.
        let (_, relayed) = Message::Setup(read.clone()).encode_parts().unwrap();
        assert_eq!(relayed, old);

        // What a minor-4 peer reads from a new one: its own struct, the side byte ignored.
        let mut left = read.clone();
        left.assignments[0].action =
            SetupAction::Extend { host: [3; 32], place: 2, follow: true, side: Some(Side::Left) };
        let (_, new) = Message::Setup(left).encode_parts().unwrap();
        assert_eq!(new.len(), old.len() + 1);
        let seen: SetupV4 = postcard::from_bytes(&new).unwrap();
        assert_eq!(postcard::to_stdvec(&seen).unwrap(), old);

        // Bytes a later minor appends after the side byte are left alone.
        let mut later = new.clone();
        later.extend([9, 9]);
        assert_eq!(
            Message::decode(type_id::SETUP, &later).unwrap(),
            Message::decode(type_id::SETUP, &new).unwrap()
        );
    }

    #[test]
    fn display_side_roundtrips_with_a_stable_id() {
        let m = Message::DisplaySide(DisplaySide { display_id: 16, side: Side::Left });
        assert_eq!(m.type_id(), 24);
        roundtrip(m);
        roundtrip(Message::DisplaySide(DisplaySide { display_id: 17, side: Side::Right }));
    }

    #[test]
    fn setup_validation_rejects_bad_sizes_names_and_places() {
        let mut s = sample_setup();
        s.label = "x".repeat(65);
        assert!(s.validate().is_err());
        s.label = "x".repeat(64);
        assert!(s.validate().is_ok());

        let mut s = sample_setup();
        s.assignments =
            (0..9).map(|i| Assignment { device: format!("d{i}"), action: SetupAction::Desktop }).collect();
        assert!(s.validate().is_err());
        s.assignments.pop();
        assert!(s.validate().is_ok());

        for bad in ["", "Laptop", "a b", "tab_let", "ț", "abcdefghijklmnopq"] {
            let mut s = sample_setup();
            s.assignments[0].device = bad.into();
            assert!(s.validate().is_err(), "{bad:?} should be rejected");
        }
        let mut s = sample_setup();
        s.assignments[0].device = "abcdefghijklmnop".into();
        assert!(s.validate().is_ok());

        for bad_place in [0u8, 1] {
            let mut s = sample_setup();
            s.assignments[3].action = SetupAction::Extend {
                host: [2; 32],
                place: bad_place,
                follow: false,
                side: Some(Side::Right),
            };
            assert!(matches!(s.validate(), Err(MsgError::BadSetup(_))), "place {bad_place} should fail");
            let (id, p) = Message::Setup(s).encode_parts().unwrap();
            assert!(matches!(Message::decode(id, &p), Err(MsgError::BadSetup(_))));
        }
        for ok_place in [2u8, 3, u8::MAX] {
            let mut s = sample_setup();
            s.assignments[3].action =
                SetupAction::Extend { host: [2; 32], place: ok_place, follow: true, side: Some(Side::Right) };
            s.validate().unwrap();
            roundtrip(Message::Setup(s));
        }
    }

    #[test]
    fn an_invalid_setup_is_a_decode_error() {
        let mut s = sample_setup();
        s.label = "x".repeat(100);
        let (id, p) = Message::Setup(s).encode_parts().unwrap();
        assert!(matches!(Message::decode(id, &p), Err(MsgError::BadSetup(_))));
        let mut s = sample_setup();
        s.assignments[1].device = "Tablet".into();
        let (id, p) = Message::Setup(s).encode_parts().unwrap();
        assert!(Message::decode(id, &p).is_err());
    }

    #[test]
    fn a_crafted_assignment_count_is_refused_without_a_large_allocation() {
        // label "", then a count of ~524k empty assignments (device "" + Desktop = 2 bytes
        // each) that fit in one 1 MiB frame.
        let n = 524_000usize;
        let mut p = postcard::to_stdvec(&(1u64, 1u32, "")).unwrap();
        p.extend(postcard::to_stdvec(&n).unwrap());
        p.extend(std::iter::repeat_n(0u8, n * 2));
        assert!(p.len() < frame::MAX_FRAME_LEN as usize);
        assert!(Message::decode(type_id::SETUP, &p).is_err());
        // The same shape with a count the declared length cannot back is an error too.
        let mut p = postcard::to_stdvec(&(1u64, 1u32, "")).unwrap();
        p.extend(postcard::to_stdvec(&u32::MAX).unwrap());
        assert!(Message::decode(type_id::SETUP, &p).is_err());
    }

    fn sample_info(name: &str) -> DeviceInfo {
        DeviceInfo {
            name: name.into(),
            os: os_code::LINUX,
            product: product_code::LAPTOP,
            caps: 0x0f,
            sure: true,
        }
    }

    #[test]
    fn device_messages_roundtrip_with_stable_ids() {
        let info = Message::DeviceInfo(sample_info("box-a"));
        assert_eq!(info.type_id(), 22);
        roundtrip(info);
        let list = Devices {
            devices: vec![
                DeviceEntry { fingerprint: [1; 32], info: sample_info("box-a") },
                DeviceEntry { fingerprint: [2; 32], info: sample_info("box-b") },
            ],
        };
        assert_eq!(Message::Devices(list.clone()).type_id(), 23);
        roundtrip(Message::Devices(list));
        roundtrip(Message::Devices(Devices { devices: vec![] }));
    }

    #[test]
    fn unknown_codes_read_as_other_and_unknown_and_caps_bits_are_kept() {
        let mut i = sample_info("box-a");
        i.os = 200;
        i.product = 99;
        i.caps = 0xf0 | device_caps::HOST;
        roundtrip(Message::DeviceInfo(i.clone()));
        assert_eq!(i.os_or_other(), os_code::OTHER);
        assert_eq!(i.product_or_unknown(), product_code::UNKNOWN);
        assert!(i.has_cap(device_caps::HOST) && !i.has_cap(device_caps::EXTEND));
        assert_eq!(sample_info("x").os_or_other(), os_code::LINUX);
        assert_eq!(sample_info("x").product_or_unknown(), product_code::LAPTOP);
    }

    #[test]
    fn a_bad_device_name_is_a_decode_error() {
        for bad in ["", "Box", "a b", "abcdefghijklmnopq"] {
            let (id, p) = Message::DeviceInfo(sample_info(bad)).encode_parts().unwrap();
            assert!(matches!(Message::decode(id, &p), Err(MsgError::BadDevices(_))), "{bad:?}");
            let list =
                Devices { devices: vec![DeviceEntry { fingerprint: [0; 32], info: sample_info(bad) }] };
            let (id, p) = Message::Devices(list).encode_parts().unwrap();
            assert!(Message::decode(id, &p).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_device_list_is_bounded_while_decoding() {
        let entry = |i: usize| DeviceEntry { fingerprint: [i as u8; 32], info: sample_info("box-a") };
        let ok = Devices { devices: (0..32).map(entry).collect() };
        roundtrip(Message::Devices(ok));
        let over = Devices { devices: (0..33).map(entry).collect() };
        let (id, p) = Message::Devices(over).encode_parts().unwrap();
        assert!(Message::decode(id, &p).is_err());
        // A count the payload cannot back.
        let p = postcard::to_stdvec(&u32::MAX).unwrap();
        assert!(Message::decode(type_id::DEVICES, &p).is_err());
    }

    #[test]
    fn camera_ids_are_stable_and_clear_of_the_cursor_ids() {
        let start = CameraStart { camera_id: 0, codec: Codec::H264, width: 1, height: 2, fps: 3 };
        assert_eq!(Message::CameraStart(start).type_id(), 19);
        assert_eq!(Message::CameraStop { camera_id: 0 }.type_id(), 20);
    }

    #[test]
    fn capabilities_without_camera_input_decode_as_false() {
        // A minor-2 host: the struct ends after `clipboard`.
        let old = postcard::to_stdvec(&(
            vec![DisplayInfo {
                id: 0,
                name: "main".into(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                is_virtual: false,
            }],
            vec![Codec::H264],
            vec![AudioCodec::Opus],
            input_kind::KEYBOARD,
            true,
            true,
            ClipboardCaps { text: true, image: false, files: false, max_file_bytes: 7 },
        ))
        .unwrap();
        assert_eq!(Message::decode(type_id::CAPABILITIES, &old).unwrap(), Message::Capabilities(caps(false)));
        let (id, new) = Message::Capabilities(caps(true)).encode_parts().unwrap();
        assert_eq!(new.len(), old.len() + 1);
        assert_eq!(Message::decode(id, &new).unwrap(), Message::Capabilities(caps(true)));
        // The older decoder (the struct without the field) still reads the new bytes.
        assert!(postcard::from_bytes::<CapabilitiesV2>(&new).is_ok());
    }

    #[test]
    fn subscribe_without_mirror_decodes_as_false() {
        // A minor-3 client: the struct ends after `fec_percent`.
        let old = postcard::to_stdvec(&(0u8, Codec::Hevc, 60u16, 20u8)).unwrap();
        let expected_false =
            Subscribe { display_id: 0, codec: Codec::Hevc, max_fps: 60, fec_percent: 20, mirror: false };
        let expected_true = Subscribe { mirror: true, ..expected_false.clone() };
        assert_eq!(Message::decode(type_id::SUBSCRIBE, &old).unwrap(), Message::Subscribe(expected_false));
        let (id, new) = Message::Subscribe(expected_true.clone()).encode_parts().unwrap();
        assert_eq!(new.len(), old.len() + 1);
        assert_eq!(Message::decode(id, &new).unwrap(), Message::Subscribe(expected_true.clone()));
        // The older decoder (the struct without the field) still reads the new bytes.
        assert!(postcard::from_bytes::<SubscribeV3>(&new).is_ok());
        // Encoding for a minor-3 peer produces the exact four-field payload (no mirror byte).
        let (id_v3, v3_payload) = Message::Subscribe(Subscribe { mirror: false, ..expected_true.clone() })
            .encode_parts_for(3)
            .unwrap();
        assert_eq!(id_v3, type_id::SUBSCRIBE);
        assert_eq!(v3_payload, old);
        let (id_v4, v4_payload) =
            Message::Subscribe(expected_true.clone()).encode_parts_for(crate::SETUP_MINOR).unwrap();
        assert_eq!(id_v4, type_id::SUBSCRIBE);
        assert_eq!(v4_payload, new);
        // A malformed trailing bool byte is not silently read as false.
        let mut bad = old;
        bad.push(2);
        assert!(Message::decode(type_id::SUBSCRIBE, &bad).is_err());
    }

    #[test]
    fn truncated_cursor_state_is_an_error() {
        assert!(Message::decode(type_id::CURSOR_STATE, &[1, 2]).is_err());
    }

    #[test]
    fn unknown_type_is_skippable() {
        assert_eq!(Message::decode(60000, b"whatever").unwrap(), Message::Unknown { type_id: 60000 });
    }

    #[test]
    fn known_type_with_garbage_is_an_error() {
        assert!(Message::decode(type_id::HELLO, &[0xff; 3]).is_err());
    }

    /// An older receiver must accept a struct that a newer sender extended by
    /// appending a field: postcard ignores trailing bytes.
    #[test]
    fn appended_field_is_ignored_by_older_decoder() {
        #[derive(Serialize)]
        struct HelloV2 {
            proto_major: u16,
            proto_minor: u16,
            role: Role,
            device_name: String,
            software: String,
            new_field: Vec<u32>,
        }
        let newer = HelloV2 {
            proto_major: 0,
            proto_minor: 2,
            role: Role::Host,
            device_name: "mac".into(),
            software: "x".into(),
            new_field: vec![1, 2, 3],
        };
        let bytes = postcard::to_stdvec(&newer).unwrap();
        let Message::Hello(h) = Message::decode(type_id::HELLO, &bytes).unwrap() else {
            panic!("expected Hello")
        };
        assert_eq!(h.proto_minor, 2);
        assert_eq!(h.device_name, "mac");
    }

    #[test]
    fn installed_windows_os_code_and_vk_keyboard_codes_stay_wire_compatible() {
        use crate::input::{Input, InputEvent, KeyAction};
        // Installed Windows peers identify as os_code::WINDOWS (2) and all platforms speak Windows VK codes.
        let win_device = DeviceInfo {
            name: "desk-pc".into(),
            os: os_code::WINDOWS,
            product: product_code::DESKTOP,
            caps: device_caps::HOST | device_caps::STATION,
            sure: true,
        };
        assert_eq!(win_device.os, 2);
        let (tid, bytes) = Message::DeviceInfo(win_device.clone()).encode_parts().unwrap();
        assert_eq!(tid, type_id::DEVICE_INFO);
        assert_eq!(Message::decode(tid, &bytes).unwrap(), Message::DeviceInfo(win_device.clone()));

        let list = Message::Devices(Devices {
            devices: vec![DeviceEntry { fingerprint: [0x22; 32], info: win_device }],
        });
        let (ltid, lbytes) = list.encode_parts().unwrap();
        assert_eq!(Message::decode(ltid, &lbytes).unwrap(), list);

        for vk in [0x0Du16, 0x10, 0x11, 0x41, 0x5B, 0xA0] {
            let ev = Message::Input(InputEvent {
                display_id: 0,
                ts_us: 1234,
                input: Input::Key { key_code: vk, action: KeyAction::Down, modifiers: 0 },
            });
            let (itid, ibytes) = ev.encode_parts().unwrap();
            assert_eq!(Message::decode(itid, &ibytes).unwrap(), ev);
        }
    }

    #[test]
    fn stack_write_frame_into_matches_to_frame_byte_for_byte() {
        use crate::input::{Input, InputEvent, KeyAction};
        let msgs = [
            Message::Activate,
            Message::Deactivate,
            Message::Ping { seq: 42, ts_us: 123_456_789 },
            Message::Pong { seq: 42, ts_us: 123_456_789 },
            Message::KeyframeRequest { display_id: 2, last_good_frame: 999 },
            Message::Unsubscribe { display_id: 1 },
            Message::CameraStop { camera_id: 0 },
            Message::ClipboardFetch { seq: 77 },
            Message::CursorState(CursorState {
                display_id: 0,
                x: 1280,
                y: 720,
                ref_width: 2560,
                ref_height: 1440,
                shape_id: 5,
                visible: true,
            }),
            Message::Input(InputEvent {
                display_id: 0,
                ts_us: 99_999,
                input: Input::Key { key_code: 0x41, action: KeyAction::Down, modifiers: 3 },
            }),
        ];
        let mut buf = [0u8; 256];
        for msg in &msgs {
            let n = msg.write_frame_into(&mut buf).unwrap().expect("fast-path message");
            assert_eq!(&buf[..n], msg.to_frame().unwrap().as_slice());
        }
        // Buffer too small falls back cleanly without erroring.
        let mut tiny = [0u8; 4];
        assert_eq!(msgs[2].write_frame_into(&mut tiny).unwrap(), None);
    }
}
