//! Platform-neutral local JSON control endpoint types, framing, and pure state updates
//! (`docs/setups.md` sections 2 and 6).
//!
//! One JSON object per line, bounded to [`MAX_LINE_BYTES`] bytes (including the trailing
//! newline). Unknown fields are rejected on every request and response type.

use std::io::{BufRead, Read};
use std::net::{IpAddr, SocketAddr};

use ec_core::proto::msg::{DeviceInfo, MAX_SETUP_DEVICE, Setup, device_caps, product_code};
use ec_core::proto::{Fingerprint, fingerprint_hex};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::{DeviceOverride, LOCAL, STATION_SLOTS};
use crate::setups::{
    Arrangement, FIRST_PLACE, Roster, Screen, ScreenMode, Side, Stamp, Target, setup_for_screens, show_setup,
    update_arrangement,
};

/// Largest JSON line accepted on the local control endpoint (64 KiB, including `\n`).
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Default port when `pair_host.address` omits one.
pub const DEFAULT_HOST_PORT: u16 = 47900;

const fn default_place() -> u8 {
    FIRST_PLACE
}

fn is_right(side: &Side) -> bool {
    *side == Side::Right
}

/// Which host the station shows as its primary display (`"this"` or a 64-hex fingerprint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryTarget {
    /// This device's own desktop.
    This,
    /// The configured host with this TLS certificate fingerprint.
    Host(Fingerprint),
}

impl Serialize for PrimaryTarget {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::This => s.serialize_str("this"),
            Self::Host(fp) => s.serialize_str(&fingerprint_hex(fp)),
        }
    }
}

impl<'de> Deserialize<'de> for PrimaryTarget {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        if text == "this" {
            return Ok(Self::This);
        }
        parse_fingerprint(&text)
            .map(Self::Host)
            .ok_or_else(|| serde::de::Error::custom("expected \"this\" or a 64-hex fingerprint"))
    }
}

/// One JSON-line request sent to a running station's control endpoint.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", from = "RawRequest")]
pub enum Request {
    /// Read the station's current state.
    State,
    /// Connect to configured hosts (reloads `station.json`).
    Start,
    /// Disconnect and show the local desktop.
    Stop,
    /// Switch the primary display to `"this"` or a host fingerprint.
    Primary { host: PrimaryTarget },
    /// Update one placed screen's arrangement and broadcast a `Setup` to connected hosts.
    Screen {
        name: String,
        mode: ScreenMode,
        #[serde(default = "default_place")]
        place: u8,
        #[serde(default)]
        target: Target,
        /// Which side of the host's main display an Extend screen goes (`"left"` or
        /// `"right"`, default right). Right is left out when encoded, so a station on an
        /// older build, which refuses unknown fields, still takes the request.
        #[serde(default, skip_serializing_if = "is_right")]
        side: Side,
    },
    /// Update several placed screens at once and broadcast one `Setup` naming all of them.
    Screens { screens: Vec<ScreenChange> },
    /// Show `host` full screen on device `name` (`docs/setups.md` section 0): `View` of the
    /// host, or `Mirror` when the main station already shows it.
    Show {
        name: String,
        #[serde(with = "hex_fp")]
        host: Fingerprint,
    },
    /// Override this device's name in setups (`[a-z0-9-]`, 1..=16 bytes).
    Rename { name: String },
    /// Override a device's product (`product_code::*`) and mark it certain.
    ChangeProduct { name: String, product: u8 },
    /// Pair with a host at `address` using its 6-digit `pin` and add it to `station.json`.
    PairHost { address: String, pin: String },
    /// Use this device as a second screen for an already paired host.
    ExtendHere {
        #[serde(with = "hex_fp")]
        host: Fingerprint,
    },
    /// Pair this desktop's separate extender identity to a configured host.
    PairExtender {
        #[serde(with = "hex_fp")]
        host: Fingerprint,
        pin: String,
    },
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::State => f.write_str("State"),
            Self::Start => f.write_str("Start"),
            Self::Stop => f.write_str("Stop"),
            Self::Primary { host } => f.debug_struct("Primary").field("host", host).finish(),
            Self::Screen { name, mode, place, target, side } => f
                .debug_struct("Screen")
                .field("name", name)
                .field("mode", mode)
                .field("place", place)
                .field("target", target)
                .field("side", side)
                .finish(),
            Self::Screens { screens } => f.debug_struct("Screens").field("screens", screens).finish(),
            Self::Show { name, host } => {
                f.debug_struct("Show").field("name", name).field("host", host).finish()
            }
            Self::Rename { name } => f.debug_struct("Rename").field("name", name).finish(),
            Self::ChangeProduct { name, product } => {
                f.debug_struct("ChangeProduct").field("name", name).field("product", product).finish()
            }
            Self::PairHost { address, pin: _ } => {
                f.debug_struct("PairHost").field("address", address).field("pin", &"<redacted>").finish()
            }
            Self::ExtendHere { host } => f.debug_struct("ExtendHere").field("host", host).finish(),
            Self::PairExtender { host, pin: _ } => {
                f.debug_struct("PairExtender").field("host", host).field("pin", &"<redacted>").finish()
            }
        }
    }
}

/// Wire deserializer for [`Request`]: uses empty struct variants (`State {}`, etc.) because
/// serde's internally tagged unit variants do not reject unknown fields.
#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
enum RawRequest {
    State {},
    Start {},
    Stop {},
    Primary {
        host: PrimaryTarget,
    },
    Screen {
        name: String,
        mode: ScreenMode,
        #[serde(default = "default_place")]
        place: u8,
        #[serde(default)]
        target: Target,
        /// Which side of the host's main display an Extend screen goes (`"left"` or
        /// `"right"`, default right).
        #[serde(default)]
        side: Side,
    },
    Screens {
        screens: Vec<ScreenChange>,
    },
    Show {
        name: String,
        #[serde(with = "hex_fp")]
        host: Fingerprint,
    },
    Rename {
        name: String,
    },
    ChangeProduct {
        name: String,
        product: u8,
    },
    PairHost {
        address: String,
        #[serde(deserialize_with = "pin_string")]
        pin: String,
    },
    ExtendHere {
        #[serde(with = "hex_fp")]
        host: Fingerprint,
    },
    PairExtender {
        #[serde(with = "hex_fp")]
        host: Fingerprint,
        #[serde(deserialize_with = "pairing_pin")]
        pin: String,
    },
}

// Never echo an invalid PIN (including a number submitted instead of a string)
// in an error returned to the page or logged by a caller.
fn pin_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(pin) => Ok(pin),
        _ => Err(serde::de::Error::custom("Enter a six-digit PIN.")),
    }
}

fn pairing_pin<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let pin = pin_string(d)?;
    if valid_pin(&pin) { Ok(pin) } else { Err(serde::de::Error::custom("Enter a six-digit PIN.")) }
}

impl From<RawRequest> for Request {
    fn from(raw: RawRequest) -> Self {
        match raw {
            RawRequest::State {} => Self::State,
            RawRequest::Start {} => Self::Start,
            RawRequest::Stop {} => Self::Stop,
            RawRequest::Primary { host } => Self::Primary { host },
            RawRequest::Screen { name, mode, place, target, side } => {
                Self::Screen { name, mode, place, target, side }
            }
            RawRequest::Screens { screens } => Self::Screens { screens },
            RawRequest::Show { name, host } => Self::Show { name, host },
            RawRequest::Rename { name } => Self::Rename { name },
            RawRequest::ChangeProduct { name, product } => Self::ChangeProduct { name, product },
            RawRequest::PairHost { address, pin } => Self::PairHost { address, pin },
            RawRequest::ExtendHere { host } => Self::ExtendHere { host },
            RawRequest::PairExtender { host, pin } => Self::PairExtender { host, pin },
        }
    }
}

/// One screen of a `screens` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenChange {
    pub name: String,
    pub mode: ScreenMode,
    #[serde(default = "default_place")]
    pub place: u8,
    #[serde(default)]
    pub target: Target,
    #[serde(default, skip_serializing_if = "is_right")]
    pub side: Side,
}

/// One configured host slot in `station.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawHostSlot")]
pub struct HostSlot {
    pub slot: u8,
    pub name: String,
    pub address: SocketAddr,
    #[serde(with = "hex_fp")]
    pub fingerprint: Fingerprint,
    pub connected: bool,
    /// Where the connection stands, for the menus' host rows. A state from a station that
    /// does not send it reads as online or offline from `connected`.
    pub status: HostStatus,
    /// When this device last had a session with the host (Unix ms), if ever since start.
    #[serde(default)]
    pub last_seen_ms: Option<u64>,
    /// Plain words for a refusal or a failed switch toward this host.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Wire form of [`HostSlot`]: `status`, `last_seen_ms` and `reason` may be missing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHostSlot {
    slot: u8,
    name: String,
    address: SocketAddr,
    #[serde(with = "hex_fp")]
    fingerprint: Fingerprint,
    connected: bool,
    #[serde(default)]
    status: Option<HostStatus>,
    #[serde(default)]
    last_seen_ms: Option<u64>,
    #[serde(default)]
    reason: Option<String>,
}

impl From<RawHostSlot> for HostSlot {
    fn from(raw: RawHostSlot) -> Self {
        let fallback = if raw.connected { HostStatus::Online } else { HostStatus::Offline };
        HostSlot {
            slot: raw.slot,
            name: raw.name,
            address: raw.address,
            fingerprint: raw.fingerprint,
            connected: raw.connected,
            status: raw.status.unwrap_or(fallback),
            last_seen_ms: raw.last_seen_ms,
            reason: raw.reason,
        }
    }
}

/// Where a host's connection stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostStatus {
    /// A session is open.
    Online,
    /// Trying to connect, with no failed attempt yet.
    Connecting,
    /// Not reachable (or the station is stopped).
    #[default]
    Offline,
    /// The host answered and refused this device.
    Refused,
    /// The host left the shared account (set by the account code).
    SignedOut,
}

/// What a host link went through since the station started, for its [`HostStatus`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkHealth {
    /// Failed attempts since the last session (0: still trying the first time).
    pub failures: u32,
    /// The last attempt ended because the host does not trust this device.
    pub refused: bool,
    /// When the last session ended or was last seen open (Unix ms).
    pub last_seen_ms: Option<u64>,
}

impl LinkHealth {
    /// A session opened.
    pub fn connected(&mut self, now_ms: u64) {
        *self = LinkHealth { failures: 0, refused: false, last_seen_ms: Some(now_ms) };
    }

    /// An attempt or a session ended with `reason` (`was_connected`: a session was open).
    pub fn disconnected(&mut self, was_connected: bool, reason: &str, now_ms: u64) {
        if was_connected {
            self.last_seen_ms = Some(now_ms);
        }
        self.failures = self.failures.saturating_add(1);
        self.refused = ec_core::client::is_not_trusted(reason);
    }

    /// Online while `connected`, else refused when the host refused this device, else
    /// connecting until the first attempt failed, else offline.
    pub fn status(&self, connected: bool) -> HostStatus {
        if connected {
            HostStatus::Online
        } else if self.refused {
            HostStatus::Refused
        } else if self.failures == 0 {
            HostStatus::Connecting
        } else {
            HostStatus::Offline
        }
    }
}

/// The row text for a host that refused this device: its station connection (`extender`
/// false) or its extra screen.
pub fn refusal_text(extender: bool) -> &'static str {
    if extender {
        "Refused the extra screen. This device's extender is not trusted there."
    } else {
        "Refused the connection. This device is not trusted there."
    }
}

/// Now as Unix milliseconds (0 before 1970).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A problem or news the menus show where it happens: a failed switch in the top card and
/// the quick menu, an update in the banner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    pub kind: NoticeKind,
    /// Plain words, one line.
    pub message: String,
    /// The host it is about, if any (for "Try again").
    #[serde(default, with = "hex_fp_opt")]
    pub host: Option<Fingerprint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    SwitchFailed,
    Update,
}

/// Snapshot of the station's state returned in [`Response::State`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StationState {
    pub device: DeviceInfo,
    pub roster: Roster,
    pub arrangement: Arrangement,
    pub primary: PrimaryTarget,
    pub running: bool,
    pub local_slot: u8,
    pub hosts: Vec<HostSlot>,
    /// The latest problem or news to show, until it no longer holds.
    #[serde(default)]
    pub notice: Option<Notice>,
}

/// One JSON-line response from the station's control endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", from = "RawResponse")]
pub enum Response {
    Ok,
    Error { message: String },
    State(StationState),
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RawResponse {
    Ok {},
    Error { message: String },
    State(StationState),
}

impl From<RawResponse> for Response {
    fn from(raw: RawResponse) -> Self {
        match raw {
            RawResponse::Ok {} => Self::Ok,
            RawResponse::Error { message } => Self::Error { message },
            RawResponse::State(state) => Self::State(state),
        }
    }
}

impl Response {
    pub fn error(message: impl Into<String>) -> Self {
        Self::Error { message: message.into() }
    }
}

/// Parses one JSON request line (with or without a trailing `\n` / `\r\n`).
/// Refuses oversized lines, embedded newlines, malformed JSON, and unknown fields.
pub fn parse_request(line: &str) -> Result<Request, String> {
    let trimmed = check_line(line)?;
    serde_json::from_str(trimmed).map_err(|e| format!("bad request: {e}"))
}

/// Encodes one request as a single JSON line terminated by `\n`.
pub fn encode_request(request: &Request) -> Result<String, String> {
    let mut line = serde_json::to_string(request).map_err(|e| e.to_string())?;
    line.push('\n');
    if line.len() > MAX_LINE_BYTES {
        return Err(format!("request exceeds {MAX_LINE_BYTES} bytes"));
    }
    Ok(line)
}

/// Parses one JSON response line (with or without a trailing `\n` / `\r\n`).
pub fn parse_response(line: &str) -> Result<Response, String> {
    let trimmed = check_line(line)?;
    serde_json::from_str(trimmed).map_err(|e| format!("bad response: {e}"))
}

/// Encodes one response as a single JSON line terminated by `\n`.
pub fn encode_response(response: &Response) -> Result<String, String> {
    let mut line = serde_json::to_string(response).map_err(|e| e.to_string())?;
    line.push('\n');
    if line.len() > MAX_LINE_BYTES {
        return Err(format!("response exceeds {MAX_LINE_BYTES} bytes"));
    }
    Ok(line)
}

/// Encodes an error response line, truncating the message if needed so it always fits.
pub fn encode_error_line(message: &str) -> String {
    let clean = message.replace(['\r', '\n'], " ");
    if let Ok(line) = encode_response(&Response::error(clean.clone())) {
        return line;
    }
    let truncated: String = clean.chars().take(1024).collect();
    encode_response(&Response::error(truncated))
        .unwrap_or_else(|_| "{\"kind\":\"error\",\"message\":\"internal error\"}\n".to_owned())
}

/// Checks an outgoing raw line (from CLI) before adding `\n` and sending it.
pub fn validate_outgoing_line(line: &str) -> Result<String, String> {
    let trimmed = line.strip_suffix('\n').unwrap_or(line);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    if trimmed.is_empty() {
        return Err("request cannot be empty".into());
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err("request must be a single line".into());
    }
    let mut out = String::with_capacity(trimmed.len() + 1);
    out.push_str(trimmed);
    out.push('\n');
    if out.len() > MAX_LINE_BYTES {
        return Err(format!("request exceeds {MAX_LINE_BYTES} bytes"));
    }
    Ok(out)
}

/// Reads one `\n`-delimited UTF-8 line without ever buffering more than `MAX_LINE_BYTES + 1` bytes.
/// Returns `Ok(None)` on immediate EOF.
pub fn read_line_bounded<R: BufRead>(reader: &mut R) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let mut limited = reader.by_ref().take((MAX_LINE_BYTES + 1) as u64);
    let n = limited.read_until(b'\n', &mut buf).map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE_BYTES {
        return Err(format!("line exceeds {MAX_LINE_BYTES} bytes"));
    }
    String::from_utf8(buf).map(Some).map_err(|_| "line is not valid UTF-8".to_owned())
}

fn check_line(line: &str) -> Result<&str, String> {
    if line.len() > MAX_LINE_BYTES {
        return Err(format!("line exceeds {MAX_LINE_BYTES} bytes"));
    }
    let trimmed = line.strip_suffix('\n').unwrap_or(line);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    if trimmed.is_empty() {
        return Err("empty line".into());
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err("line must not contain embedded newlines".into());
    }
    Ok(trimmed)
}

/// Parses 64 ASCII hex digits into a [`Fingerprint`].
pub fn parse_fingerprint(text: &str) -> Option<Fingerprint> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut fp = [0u8; 32];
    for (i, byte) in fp.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(fp)
}

/// Whether `name` is a valid device name in setups (`1..=16` bytes of `[a-z0-9-]`).
pub fn valid_device_name(name: &str) -> bool {
    (1..=MAX_SETUP_DEVICE).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `product` is a known concrete product code (valid for a user "Change" choice).
pub fn valid_product(product: u8) -> bool {
    matches!(
        product,
        product_code::LAPTOP | product_code::TABLET | product_code::PHONE | product_code::DESKTOP
    )
}

/// Whether `pin` is six ASCII digits.
pub fn valid_pin(pin: &str) -> bool {
    pin.len() == 6 && pin.bytes().all(|b| b.is_ascii_digit())
}

/// Parses a host address (`IP:port` or bare `IP`, defaulting to [`DEFAULT_HOST_PORT`]) and
/// verifies it is on the Tailscale range or loopback with a non-zero port.
pub fn parse_host_address(raw: &str) -> Result<SocketAddr, String> {
    let raw = raw.trim();
    let addr = if let Ok(addr) = raw.parse::<SocketAddr>() {
        addr
    } else {
        let ip = raw
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .map_err(|_| format!("invalid host address {raw:?}; use IP or IP:port"))?;
        SocketAddr::new(ip, DEFAULT_HOST_PORT)
    };
    if !ec_core::transport::allowed_peer(addr.ip()) || addr.port() == 0 {
        return Err(format!(
            "host address {addr} must be a private (LAN), Tailscale or loopback address with a port"
        ));
    }
    Ok(addr)
}

/// Applies persisted overrides from `station.json` onto auto-detected [`DeviceInfo`].
pub fn effective_device_info(mut detected: DeviceInfo, overrides: &DeviceOverride) -> DeviceInfo {
    if let Some(name) = &overrides.name
        && valid_device_name(name)
    {
        detected.name = name.clone();
    }
    if let Some(product) = overrides.product
        && valid_product(product)
    {
        detected.product = product;
        detected.sure = true;
        detected.caps &= !device_caps::OWN_SCREEN;
        if ec_platform::device_info::has_own_screen(product) {
            detected.caps |= device_caps::OWN_SCREEN;
        }
    }
    detected
}

/// Why `screen` and `screens` refuse `mode: view`: a screen shows a host through `show`.
const VIEW_BY_SHOW: &str = "mode view is set with the show command";

/// Updates `arrangement` for a `screen` command (the screen `name` set to `screen`) and builds
/// the `Setup` to send to connected hosts (if any). Returns `Ok(None)` only when the screen
/// follows the primary and no primary fingerprint is known yet.
pub fn apply_screen(
    arrangement: &mut Arrangement,
    name: &str,
    screen: Screen,
    primary: Option<Fingerprint>,
    stamp: Stamp,
) -> Result<Option<Setup>, String> {
    let Screen { mode, place, target, .. } = screen;
    if !valid_device_name(name) {
        return Err("device name must be 1 to 16 bytes of a-z, 0-9, -".into());
    }
    if place < FIRST_PLACE {
        return Err(format!("place must be at least {FIRST_PLACE}"));
    }
    if mode == ScreenMode::View {
        return Err(VIEW_BY_SHOW.into());
    }
    arrangement.insert(name.to_owned(), screen);
    let primary_fp = match (mode, target) {
        (ScreenMode::Off | ScreenMode::View, _) | (_, Target::Stay(_)) => primary.unwrap_or([0; 32]),
        (_, Target::Follow) => match primary {
            Some(fp) => fp,
            None => return Ok(None),
        },
    };
    Ok(setup_for_screens(arrangement, [name], primary_fp, stamp))
}

/// Updates `arrangement` for a `screens` command and builds one `Setup` naming every changed
/// screen. Screens that follow the primary are left out of the setup while no primary
/// fingerprint is known (their arrangement is still saved). `Ok(None)` when no screen can be
/// sent yet. The arrangement is left untouched on error.
pub fn apply_screens(
    arrangement: &mut Arrangement,
    changes: &[ScreenChange],
    primary: Option<Fingerprint>,
    stamp: Stamp,
) -> Result<Option<Setup>, String> {
    if changes.is_empty() {
        return Err("screens must name at least one screen".into());
    }
    if changes.len() > ec_core::proto::msg::MAX_SETUP_ASSIGNMENTS {
        return Err(format!(
            "at most {} screens can change at once",
            ec_core::proto::msg::MAX_SETUP_ASSIGNMENTS
        ));
    }
    for (i, change) in changes.iter().enumerate() {
        if !valid_device_name(&change.name) {
            return Err("device name must be 1 to 16 bytes of a-z, 0-9, -".into());
        }
        if change.place < FIRST_PLACE {
            return Err(format!("place must be at least {FIRST_PLACE}"));
        }
        if change.mode == ScreenMode::View {
            return Err(VIEW_BY_SHOW.into());
        }
        if changes[..i].iter().any(|c| c.name == change.name) {
            return Err(format!("screen {:?} is named twice", change.name));
        }
    }
    for change in changes {
        arrangement.insert(
            change.name.clone(),
            Screen { mode: change.mode, place: change.place, target: change.target, side: change.side },
        );
    }
    let sendable = changes
        .iter()
        .filter(|c| primary.is_some() || c.mode == ScreenMode::Off || c.target != Target::Follow)
        .map(|c| c.name.as_str());
    Ok(setup_for_screens(arrangement, sendable, primary.unwrap_or([0; 32]), stamp))
}

/// Applies a `show` command: builds the setup that shows `host` full screen on device `name`
/// (`Mirror` when `main_shown` is that host, `View` otherwise) and records it in
/// `arrangement` as a received setup would be: `View` of `host` (or `Mirror`) staying on
/// `host`, keeping the screen's place.
pub fn apply_show(
    arrangement: &mut Arrangement,
    name: &str,
    host: Fingerprint,
    main_shown: Option<Fingerprint>,
    stamp: Stamp,
) -> Result<Setup, String> {
    if !valid_device_name(name) {
        return Err("device name must be 1 to 16 bytes of a-z, 0-9, -".into());
    }
    let setup = show_setup(name, host, main_shown, stamp);
    update_arrangement(arrangement, &setup);
    Ok(setup)
}

/// Applies a `rename` command to this device's info and overrides. Returns whether anything changed.
pub fn apply_rename(
    this_device: &mut DeviceInfo,
    overrides: &mut DeviceOverride,
    name: &str,
) -> Result<bool, String> {
    if !valid_device_name(name) {
        return Err("device name must be 1 to 16 bytes of a-z, 0-9, -".into());
    }
    let changed = this_device.name != name || overrides.name.as_deref() != Some(name);
    overrides.name = Some(name.to_owned());
    this_device.name = name.to_owned();
    Ok(changed)
}

/// Result of [`apply_change_product`]: which persisted sections changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProductChange {
    pub own_device: bool,
    pub roster_changed: bool,
}

/// Applies a `change_product` command: updates this device (if `name` matches it) and/or the roster.
pub fn apply_change_product(
    this_device: &mut DeviceInfo,
    overrides: &mut DeviceOverride,
    roster: &mut Roster,
    name: &str,
    product: u8,
) -> Result<ProductChange, String> {
    if !valid_device_name(name) {
        return Err("device name must be 1 to 16 bytes of a-z, 0-9, -".into());
    }
    if !valid_product(product) {
        return Err(format!("unknown product code {product}; expected 1..=4"));
    }
    if name == this_device.name {
        overrides.product = Some(product);
        this_device.product = product;
        this_device.sure = true;
        this_device.caps &= !device_caps::OWN_SCREEN;
        if ec_platform::device_info::has_own_screen(product) {
            this_device.caps |= device_caps::OWN_SCREEN;
        }
        let roster_changed = roster.set_product(name, product);
        Ok(ProductChange { own_device: true, roster_changed })
    } else if roster.set_product(name, product) {
        Ok(ProductChange { own_device: false, roster_changed: true })
    } else {
        Err(format!("unknown device {name:?}"))
    }
}

pub(crate) const FULL_STATION: &str = "This viewer already has eight computers. To pair a new address, remove an unused computer from station.json first.";

/// Inserts or updates a paired host in a `station.json` object, returning its assigned slot.
pub fn upsert_host_in_config(
    file: &mut serde_json::Map<String, serde_json::Value>,
    address: SocketAddr,
    fingerprint: Fingerprint,
    name: &str,
) -> Result<u8, String> {
    let local_slot =
        file.get("local_slot").and_then(|v| v.as_u64()).and_then(|v| u8::try_from(v).ok()).unwrap_or(LOCAL);
    if !STATION_SLOTS.contains(&local_slot) {
        return Err("local_slot must be from 1 through 9".into());
    }
    let fp_hex = fingerprint_hex(&fingerprint);
    let addr_str = address.to_string();
    let clean_name = if name.trim().is_empty() || name.contains('\0') { "Host" } else { name.trim() };

    let hosts_val = file.entry("hosts").or_insert_with(|| serde_json::Value::Array(Vec::new()));
    let hosts = hosts_val.as_array_mut().ok_or("hosts in station.json is not an array")?;

    let mut matched = None;
    let mut reuse_display_id: Option<u64> = None;
    let mut kept = Vec::with_capacity(hosts.len() + 1);
    for entry in hosts.iter() {
        let same_fp = entry
            .get("fingerprint")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case(&fp_hex));
        let same_addr =
            entry.get("address").and_then(|v| v.as_str()?.parse::<SocketAddr>().ok()) == Some(address);
        if same_fp || same_addr {
            if matched.replace(entry).is_some() {
                return Err("This address belongs to a different saved computer. Check both addresses in station.json before pairing again.".into());
            }
            // A reinstalled host can keep the address's shortcut, but display IDs
            // only make sense for the computer that originally advertised them.
            if same_fp {
                reuse_display_id = entry.get("display_id").and_then(|v| v.as_u64());
            }
        } else {
            kept.push(entry.clone());
        }
    }

    let used_slots: Vec<u8> = kept
        .iter()
        .filter_map(|e| e.get("slot").and_then(|v| v.as_u64()).and_then(|v| u8::try_from(v).ok()))
        .collect();
    let mut available = STATION_SLOTS;
    let slot = matched
        .and_then(|entry| entry.get("slot")?.as_u64()?.try_into().ok())
        .filter(|&s| STATION_SLOTS.contains(&s) && s != local_slot && !used_slots.contains(&s))
        .or_else(|| available.find(|&s| s != local_slot && !used_slots.contains(&s)))
        .ok_or(FULL_STATION)?;

    let mut obj = serde_json::Map::new();
    obj.insert("slot".into(), slot.into());
    obj.insert("name".into(), clean_name.into());
    obj.insert("address".into(), addr_str.into());
    obj.insert("fingerprint".into(), fp_hex.into());
    if let Some(display_id) = reuse_display_id {
        obj.insert("display_id".into(), display_id.into());
    }
    kept.push(serde_json::Value::Object(obj));
    *hosts = kept;
    Ok(slot)
}

/// Finds the configured slot for `fingerprint` in `config.hosts`.
pub fn host_slot_by_fingerprint(config: &crate::config::Config, fp: Fingerprint) -> Option<u8> {
    config.hosts.values().find(|h| h.fingerprint == fp).map(|h| h.slot)
}

/// The currently shown primary target from `audible_host()` and `config.hosts`.
pub fn shown_primary(config: &crate::config::Config, audible_host: Option<u8>) -> PrimaryTarget {
    audible_host
        .and_then(|slot| config.hosts.get(&slot))
        .map_or(PrimaryTarget::This, |host| PrimaryTarget::Host(host.fingerprint))
}

/// Runs SPAKE2 pairing with `addr` using `pin`, adds the host to `dir/trusted` atomically,
/// and returns `(fingerprint, host_name)`.
pub async fn pair_and_save_trust(
    dir: &std::path::Path,
    identity: &ec_core::identity::Identity,
    addr: SocketAddr,
    pin: &str,
) -> Result<(Fingerprint, String), String> {
    let trust_path = dir.join("trusted");
    let trust = load_trust(&trust_path)?;
    let (fingerprint, name) =
        ec_core::pairing::pair_with_host(identity, &trust, addr, pin).await.map_err(|e| e.to_string())?;
    add_trust(dir, fingerprint, &name)?;
    Ok((fingerprint, name))
}

fn load_trust(path: &std::path::Path) -> Result<ec_core::trust::TrustStore, String> {
    match ec_core::trust::TrustStore::load(path) {
        Ok(t) => Ok(t),
        Err(ec_core::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(ec_core::trust::TrustStore::new())
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Adds one entry to `dir/trusted`: under the `state.lock` file lock the CLI also takes, it
/// reloads the file, so entries written meanwhile are kept, and replaces it through a temporary
/// file with a unique name.
fn add_trust(dir: &std::path::Path, fingerprint: Fingerprint, name: &str) -> Result<(), String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let _lock =
        crate::own_host::lock_state(dir).map_err(|e| format!("{}: {e}", dir.join("state.lock").display()))?;

    let trust_path = dir.join("trusted");
    let trust = load_trust(&trust_path)?;
    trust.add(fingerprint, name);
    let nanos =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".trusted.{}.{nanos}.{n}.tmp", std::process::id()));
    let written = trust
        .save(&tmp)
        .map_err(|e| e.to_string())
        .and_then(|()| {
            // Write access: on Windows `sync_all` (FlushFileBuffers) fails on a read-only handle.
            std::fs::OpenOptions::new()
                .write(true)
                .open(&tmp)
                .and_then(|f| f.sync_all())
                .map_err(|e| e.to_string())
        })
        .map_err(|e| format!("{}: {e}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, &trust_path).map_err(|e| format!("{}: {e}", trust_path.display()))
        });
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Sends one raw JSON request line to the running station's local control endpoint and
/// returns its JSON response line (without the trailing newline).
pub fn send_raw(line: &str) -> Result<String, String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::station_control::send_json(line)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = validate_outgoing_line(line)?;
        Err("the station control endpoint requires Linux or macOS".into())
    }
}

/// Sends one typed [`Request`] to the running station and decodes its [`Response`].
pub fn send(request: &Request) -> Result<Response, String> {
    let encoded = encode_request(request)?;
    let reply = send_raw(&encoded)?;
    parse_response(&reply)
}

mod hex_fp {
    use ec_core::proto::{Fingerprint, fingerprint_hex};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(fp: &Fingerprint, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&fingerprint_hex(fp))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Fingerprint, D::Error> {
        let text = String::deserialize(d)?;
        super::parse_fingerprint(&text).ok_or_else(|| D::Error::custom("fingerprint must have 64 hex digits"))
    }
}

mod hex_fp_opt {
    use ec_core::proto::{Fingerprint, fingerprint_hex};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    #[allow(clippy::ref_option)] // serde's `with` passes the field by reference.
    pub fn serialize<S: Serializer>(fp: &Option<Fingerprint>, s: S) -> Result<S::Ok, S::Error> {
        match fp {
            Some(fp) => s.serialize_str(&fingerprint_hex(fp)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Fingerprint>, D::Error> {
        match Option::<String>::deserialize(d)? {
            None => Ok(None),
            Some(text) => super::parse_fingerprint(&text)
                .map(Some)
                .ok_or_else(|| D::Error::custom("fingerprint must have 64 hex digits")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use ec_core::proto::msg::{DeviceEntry, SetupAction, os_code};
    use std::io::Cursor;

    const FP_A: Fingerprint = [0x11; 32];
    const FP_B: Fingerprint = [0x22; 32];

    fn sample_device() -> DeviceInfo {
        DeviceInfo {
            name: "box-a".into(),
            os: os_code::LINUX,
            product: product_code::LAPTOP,
            caps: device_caps::OWN_SCREEN | device_caps::STATION | device_caps::EXTEND,
            sure: true,
        }
    }

    #[test]
    fn every_request_variant_round_trips_as_a_json_line() {
        let requests = [
            Request::State,
            Request::Start,
            Request::Stop,
            Request::Primary { host: PrimaryTarget::This },
            Request::Primary { host: PrimaryTarget::Host(FP_A) },
            Request::Screen {
                name: "tablet".into(),
                mode: ScreenMode::Extend,
                place: 2,
                target: Target::Follow,
                side: Side::Left,
            },
            Request::Screen {
                name: "laptop".into(),
                mode: ScreenMode::Mirror,
                place: 3,
                target: Target::Stay(FP_B),
                side: Side::Right,
            },
            Request::Screen {
                name: "tablet".into(),
                mode: ScreenMode::Off,
                place: 2,
                target: Target::Follow,
                side: Side::Right,
            },
            Request::Screens {
                screens: vec![
                    ScreenChange {
                        name: "laptop".into(),
                        mode: ScreenMode::Extend,
                        place: 2,
                        target: Target::Follow,
                        side: Side::Right,
                    },
                    ScreenChange {
                        name: "tablet".into(),
                        mode: ScreenMode::Off,
                        place: 3,
                        target: Target::Stay(FP_A),
                        side: Side::Right,
                    },
                ],
            },
            Request::Show { name: "tablet".into(), host: FP_B },
            Request::Rename { name: "desk-pc".into() },
            Request::ChangeProduct { name: "desk-pc".into(), product: product_code::DESKTOP },
            Request::PairHost { address: "100.64.1.2:47900".into(), pin: "123456".into() },
            Request::ExtendHere { host: FP_A },
            Request::PairExtender { host: FP_B, pin: "012345".into() },
        ];
        for req in requests {
            let line = encode_request(&req).unwrap();
            assert!(line.ends_with('\n'));
            assert!(!line[..line.len() - 1].contains('\n'));
            let back = parse_request(&line).unwrap();
            assert_eq!(back, req);
        }
    }

    #[test]
    fn a_right_side_is_left_out_of_an_encoded_request() {
        let screen = |side| Request::Screen {
            name: "tablet".into(),
            mode: ScreenMode::Extend,
            place: 2,
            target: Target::Follow,
            side,
        };
        let right = encode_request(&screen(Side::Right)).unwrap();
        assert!(!right.contains("side"), "{right}");
        assert!(encode_request(&screen(Side::Left)).unwrap().contains(r#""side":"left""#));
        let change = ScreenChange {
            name: "tablet".into(),
            mode: ScreenMode::Extend,
            place: 2,
            target: Target::Follow,
            side: Side::Right,
        };
        let line = encode_request(&Request::Screens { screens: vec![change] }).unwrap();
        assert!(!line.contains("side"), "{line}");
    }

    #[test]
    fn screen_side_is_left_or_right_and_defaults_to_right() {
        let req = parse_request(r#"{"cmd":"screen","name":"tablet","mode":"extend","side":"left"}"#).unwrap();
        assert!(matches!(req, Request::Screen { side: Side::Left, .. }));
        let req = parse_request(r#"{"cmd":"screens","screens":[{"name":"tablet","mode":"extend","side":"left"},{"name":"laptop","mode":"extend"}]}"#).unwrap();
        let Request::Screens { screens } = req else { panic!("not screens") };
        assert_eq!((screens[0].side, screens[1].side), (Side::Left, Side::Right));
        assert!(parse_request(r#"{"cmd":"screen","name":"tablet","mode":"extend","side":"up"}"#).is_err());

        // The side is saved in the arrangement and sent in the setup.
        let mut arr = Arrangement::new();
        let setup = apply_screen(
            &mut arr,
            "tablet",
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Left },
            Some(FP_A),
            Stamp { issued_ms: 1, nonce: 1 },
        )
        .unwrap()
        .unwrap();
        assert_eq!(arr["tablet"].side, Side::Left);
        assert_eq!(
            setup.assignments[0].action,
            SetupAction::Extend { host: FP_A, place: 2, follow: true, side: Some(Side::Left) }
        );
        let json = serde_json::to_string(&arr["tablet"]).unwrap();
        assert!(json.contains(r#""side":"left""#), "{json}");
    }

    #[test]
    fn screen_request_defaults_place_and_target_when_omitted() {
        let req = parse_request(r#"{"cmd":"screen","name":"tablet","mode":"off"}"#).unwrap();
        assert_eq!(
            req,
            Request::Screen {
                name: "tablet".into(),
                mode: ScreenMode::Off,
                place: 2,
                target: Target::Follow,
                side: Side::Right,
            }
        );
    }

    #[test]
    fn every_response_variant_round_trips_as_a_json_line() {
        let mut roster = Roster::default();
        roster.merge(&[DeviceEntry { fingerprint: FP_A, info: sample_device() }]);
        let mut arrangement = Arrangement::new();
        arrangement.insert(
            "box-b".into(),
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Right },
        );

        let responses = [
            Response::Ok,
            Response::error("something failed"),
            Response::State(StationState {
                device: sample_device(),
                roster,
                arrangement,
                primary: PrimaryTarget::Host(FP_B),
                running: true,
                local_slot: 4,
                hosts: vec![
                    HostSlot {
                        slot: 2,
                        name: "Host B".into(),
                        address: "100.64.1.2:47900".parse().unwrap(),
                        fingerprint: FP_B,
                        connected: false,
                        status: HostStatus::Refused,
                        last_seen_ms: Some(1_700_000_000_000),
                        reason: Some("the host does not trust this device".into()),
                    },
                    HostSlot {
                        slot: 3,
                        name: "Host A".into(),
                        address: "100.64.1.3:47900".parse().unwrap(),
                        fingerprint: FP_A,
                        connected: true,
                        status: HostStatus::Online,
                        last_seen_ms: None,
                        reason: None,
                    },
                ],
                notice: Some(Notice {
                    kind: NoticeKind::SwitchFailed,
                    message: "Couldn't switch to Host B".into(),
                    host: Some(FP_B),
                }),
            }),
        ];
        for resp in responses {
            let line = encode_response(&resp).unwrap();
            assert!(line.ends_with('\n'));
            assert!(!line[..line.len() - 1].contains('\n'));
            let back = parse_response(&line).unwrap();
            assert_eq!(back, resp);
        }
    }

    #[test]
    fn host_status_follows_the_link() {
        let mut health = LinkHealth::default();
        assert_eq!(health.status(false), HostStatus::Connecting);
        health.disconnected(false, "timed out", 10);
        assert_eq!((health.status(false), health.last_seen_ms), (HostStatus::Offline, None));
        health.connected(20);
        assert_eq!(health.status(true), HostStatus::Online);
        health.disconnected(true, ec_core::client::NOT_TRUSTED, 30);
        assert_eq!((health.status(false), health.last_seen_ms), (HostStatus::Refused, Some(30)));
        // Connected wins over an older refusal.
        assert_eq!(health.status(true), HostStatus::Online);
        health.disconnected(false, "timed out", 40);
        assert_eq!((health.status(false), health.last_seen_ms), (HostStatus::Offline, Some(30)));
    }

    #[test]
    fn a_state_without_status_or_notice_still_parses() {
        let fp = fingerprint_hex(&FP_B);
        let line = format!(
            r#"{{"kind":"state","device":{{"name":"box-a","os":1,"product":4,"caps":8,"sure":true}},"roster":[],"arrangement":{{}},"primary":"this","running":true,"local_slot":1,"hosts":[{{"slot":1,"name":"b","address":"127.0.0.1:47900","fingerprint":"{fp}","connected":true}}]}}"#
        );
        let Response::State(state) = parse_response(&line).unwrap() else { panic!() };
        // An older station: a connected host reads as online, so the menus do not show it
        // offline.
        assert_eq!(state.hosts[0].status, HostStatus::Online);
        assert_eq!(state.notice, None);
        let offline = line.replace(r#""connected":true"#, r#""connected":false"#);
        let Response::State(state) = parse_response(&offline).unwrap() else { panic!() };
        assert_eq!(state.hosts[0].status, HostStatus::Offline);
    }

    #[test]
    fn unknown_fields_and_malformed_lines_are_refused() {
        let fp = fingerprint_hex(&FP_A);
        let bad_requests = [
            "",
            "\n",
            "not json",
            "{}",
            r#"{"cmd":"unknown"}"#,
            r#"{"cmd":"state","extra":1}"#,
            r#"{"cmd":"start","extra":true}"#,
            r#"{"cmd":"stop","extra":null}"#,
            r#"{"cmd":"primary","host":"this","extra":1}"#,
            r#"{"cmd":"primary","host":"not-a-fp"}"#,
            r#"{"cmd":"primary","host":"zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"}"#,
            r#"{"cmd":"screen","name":"a","mode":"extend","place":2,"target":"follow","extra":1}"#,
            r#"{"cmd":"screen","name":"a","mode":"bogus"}"#,
            &format!(r#"{{"cmd":"screen","name":"a","mode":"mirror","target":{{"stay":"{fp}","extra":1}}}}"#),
            r#"{"cmd":"rename","name":"a","extra":1}"#,
            r#"{"cmd":"screens","screens":[{"name":"a","mode":"off","extra":1}]}"#,
            r#"{"cmd":"screens"}"#,
            r#"{"cmd":"show","name":"a","host":"this"}"#,
            &format!(r#"{{"cmd":"show","name":"a","host":"{fp}","extra":1}}"#),
            r#"{"cmd":"change_product","name":"a","product":1,"extra":1}"#,
            r#"{"cmd":"pair_host","address":"100.64.1.2:47900","pin":"123456","extra":1}"#,
            "{\"cmd\":\"state\"}\n{\"cmd\":\"start\"}\n",
        ];
        for bad in bad_requests {
            assert!(parse_request(bad).is_err(), "expected error for {bad:?}");
        }

        let bad_responses = [
            "",
            "oops",
            r#"{"kind":"ok","extra":1}"#,
            r#"{"kind":"error","message":"x","extra":1}"#,
            r#"{"kind":"state","device":{"name":"a","os":3,"product":1,"caps":1,"sure":true},"roster":[],"arrangement":{},"primary":"this","running":false,"local_slot":1,"hosts":[],"extra":1}"#,
        ];
        for bad in bad_responses {
            assert!(parse_response(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn oversized_lines_are_refused_by_parser_and_bounded_reader() {
        let big = format!("{{\"cmd\":\"rename\",\"name\":\"{}\"}}\n", "a".repeat(MAX_LINE_BYTES));
        assert!(big.len() > MAX_LINE_BYTES);
        assert!(parse_request(&big).is_err());

        let mut cursor = Cursor::new(big.as_bytes());
        assert!(read_line_bounded(&mut cursor).is_err());

        // Exact limit works (valid JSON under limit; oversized error message over limit).
        let ok_line = "{\"cmd\":\"state\"}\n";
        let mut cursor = Cursor::new(ok_line.as_bytes());
        assert_eq!(read_line_bounded(&mut cursor).unwrap().as_deref(), Some(ok_line));
        assert_eq!(read_line_bounded(&mut cursor).unwrap(), None);

        // Encoding an oversized request is also refused.
        let req = Request::Rename { name: "a".repeat(MAX_LINE_BYTES) };
        assert!(encode_request(&req).is_err());
    }

    #[test]
    fn a_line_of_exactly_max_line_bytes_is_accepted_and_one_more_byte_is_refused() {
        let line_of = |len: usize| {
            let frame = "{\"cmd\":\"rename\",\"name\":\"\"}\n".len();
            format!("{{\"cmd\":\"rename\",\"name\":\"{}\"}}\n", "a".repeat(len - frame))
        };
        let exact = line_of(MAX_LINE_BYTES);
        assert_eq!(exact.len(), MAX_LINE_BYTES);
        assert!(matches!(parse_request(&exact), Ok(Request::Rename { .. })));
        assert!(validate_outgoing_line(&exact).is_ok());
        let mut cursor = Cursor::new(exact.as_bytes());
        assert_eq!(read_line_bounded(&mut cursor).unwrap().as_deref(), Some(exact.as_str()));

        let over = line_of(MAX_LINE_BYTES + 1);
        assert_eq!(over.len(), MAX_LINE_BYTES + 1);
        assert!(parse_request(&over).is_err());
        assert!(validate_outgoing_line(&over).is_err());
        let mut cursor = Cursor::new(over.as_bytes());
        assert!(read_line_bounded(&mut cursor).is_err());
    }

    #[test]
    fn pure_screen_rename_product_and_host_upsert_helpers_work() {
        let mut arr = Arrangement::new();
        let stamp = Stamp { issued_ms: 100, nonce: 7 };
        assert!(
            apply_screen(
                &mut arr,
                "Bad",
                Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Right },
                Some(FP_A),
                stamp
            )
            .is_err()
        );
        assert!(
            apply_screen(
                &mut arr,
                "box-b",
                Screen { mode: ScreenMode::Extend, place: 1, target: Target::Follow, side: Side::Right },
                Some(FP_A),
                stamp
            )
            .is_err()
        );
        let setup = apply_screen(
            &mut arr,
            "box-b",
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Right },
            Some(FP_A),
            stamp,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            setup.assignments[0].action,
            SetupAction::Extend { host: FP_A, place: 2, follow: true, side: Some(Side::Right) }
        );
        assert_eq!(
            arr["box-b"],
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Right }
        );

        // Following with no known primary still saves arrangement and returns None.
        let none = apply_screen(
            &mut arr,
            "box-c",
            Screen { mode: ScreenMode::Mirror, place: 3, target: Target::Follow, side: Side::Right },
            None,
            stamp,
        )
        .unwrap();
        assert!(none.is_none());
        assert_eq!(arr["box-c"].mode, ScreenMode::Mirror);

        // Off or Stay works even when primary is None.
        let stay = apply_screen(
            &mut arr,
            "box-c",
            Screen { mode: ScreenMode::Mirror, place: 3, target: Target::Stay(FP_B), side: Side::Right },
            None,
            stamp,
        )
        .unwrap()
        .unwrap();
        assert_eq!(stay.assignments[0].action, SetupAction::Mirror { host: FP_B, follow: false });
        let off = apply_screen(
            &mut arr,
            "box-b",
            Screen { mode: ScreenMode::Off, place: 2, target: Target::Follow, side: Side::Right },
            None,
            stamp,
        )
        .unwrap()
        .unwrap();
        assert_eq!(off.assignments[0].action, SetupAction::Desktop);

        // Several screens at once: one setup naming all of them.
        let mut arr = Arrangement::new();
        let change = |name: &str, mode, place, target| ScreenChange {
            name: name.into(),
            mode,
            place,
            target,
            side: Side::Right,
        };
        let both = [
            change("box-a", ScreenMode::Extend, 2, Target::Follow),
            change("box-b", ScreenMode::Extend, 3, Target::Stay(FP_B)),
        ];
        let setup = apply_screens(&mut arr, &both, Some(FP_A), stamp).unwrap().unwrap();
        let got: Vec<_> = setup.assignments.iter().map(|a| (a.device.as_str(), a.action)).collect();
        assert_eq!(
            got,
            [
                (
                    "box-a",
                    SetupAction::Extend { host: FP_A, place: 2, follow: true, side: Some(Side::Right) }
                ),
                (
                    "box-b",
                    SetupAction::Extend { host: FP_B, place: 3, follow: false, side: Some(Side::Right) }
                ),
            ]
        );
        assert_eq!(arr.len(), 2);
        // Without a primary the followers are saved but not sent.
        let mut arr2 = Arrangement::new();
        let only_stay = apply_screens(&mut arr2, &both, None, stamp).unwrap().unwrap();
        assert_eq!(only_stay.assignments.len(), 1);
        assert_eq!(arr2.len(), 2);
        // Errors leave the arrangement untouched.
        let mut arr3 = Arrangement::new();
        assert!(apply_screens(&mut arr3, &[], Some(FP_A), stamp).is_err());
        let dup = [both[0].clone(), both[0].clone()];
        assert!(apply_screens(&mut arr3, &dup, Some(FP_A), stamp).is_err());
        let bad = [both[0].clone(), change("Bad", ScreenMode::Off, 2, Target::Follow)];
        assert!(apply_screens(&mut arr3, &bad, Some(FP_A), stamp).is_err());
        let nine: Vec<_> =
            (0..9).map(|i| change(&format!("d{i}"), ScreenMode::Off, 2, Target::Follow)).collect();
        assert!(apply_screens(&mut arr3, &nine, Some(FP_A), stamp).is_err());
        assert!(arr3.is_empty());

        // Show: View of another host, Mirror of the host the main station shows.
        let mut arr4 = Arrangement::new();
        arr4.insert(
            "box-a".into(),
            Screen { mode: ScreenMode::Extend, place: 3, target: Target::Follow, side: Side::Right },
        );
        let view = apply_show(&mut arr4, "box-a", FP_B, Some(FP_A), stamp).unwrap();
        assert_eq!(view.assignments[0].action, SetupAction::View { host: FP_B });
        assert_eq!(
            arr4["box-a"],
            Screen { mode: ScreenMode::View, place: 3, target: Target::Stay(FP_B), side: Side::Right }
        );
        // A switch of the primary leaves the shown screen alone.
        assert_eq!(crate::setups::follow_setup(&arr4, FP_A, stamp), None);
        // `screen` and `screens` never set View; the arrangement stays as it was.
        let before = arr4.clone();
        assert!(
            apply_screen(
                &mut arr4,
                "box-a",
                Screen { mode: ScreenMode::View, place: 3, target: Target::Follow, side: Side::Right },
                Some(FP_A),
                stamp
            )
            .is_err()
        );
        assert!(
            apply_screens(
                &mut arr4,
                &[change("box-a", ScreenMode::View, 3, Target::Follow)],
                Some(FP_A),
                stamp
            )
            .is_err()
        );
        assert_eq!(arr4, before);
        let mirror = apply_show(&mut arr4, "box-a", FP_A, Some(FP_A), stamp).unwrap();
        assert_eq!(mirror.assignments[0].action, SetupAction::Mirror { host: FP_A, follow: false });
        assert_eq!(
            arr4["box-a"],
            Screen { mode: ScreenMode::Mirror, place: 3, target: Target::Stay(FP_A), side: Side::Right }
        );
        assert!(apply_show(&mut arr4, "Bad", FP_A, None, stamp).is_err());

        // Rename & product overrides.
        let detected = DeviceInfo {
            name: "old-name".into(),
            os: os_code::WINDOWS,
            product: product_code::DESKTOP,
            caps: device_caps::STATION,
            sure: false,
        };
        let mut overrides = DeviceOverride::default();
        let mut dev = effective_device_info(detected.clone(), &overrides);
        assert!(apply_rename(&mut dev, &mut overrides, "BadName").is_err());
        assert!(apply_rename(&mut dev, &mut overrides, "new-name").unwrap());
        assert!(!apply_rename(&mut dev, &mut overrides, "new-name").unwrap());
        assert_eq!(dev.name, "new-name");

        let mut roster = Roster::default();
        roster.merge(&[DeviceEntry { fingerprint: FP_A, info: sample_device() }]);
        let own =
            apply_change_product(&mut dev, &mut overrides, &mut roster, "new-name", product_code::LAPTOP)
                .unwrap();
        assert!(own.own_device && !own.roster_changed);
        assert!(dev.sure && dev.product == product_code::LAPTOP && dev.has_cap(device_caps::OWN_SCREEN));
        // Recomputing from detected + overrides yields the same result.
        assert_eq!(effective_device_info(detected, &overrides), dev);

        let peer = apply_change_product(&mut dev, &mut overrides, &mut roster, "box-a", product_code::TABLET)
            .unwrap();
        assert!(!peer.own_device && peer.roster_changed);
        assert_eq!(roster.get("box-a").unwrap().product, product_code::TABLET);
        assert!(
            apply_change_product(&mut dev, &mut overrides, &mut roster, "missing", product_code::TABLET)
                .is_err()
        );
        assert!(apply_change_product(&mut dev, &mut overrides, &mut roster, "box-a", 99).is_err());

        // Host address parsing and PIN validation.
        assert_eq!(parse_host_address("100.64.1.2").unwrap(), "100.64.1.2:47900".parse().unwrap());
        assert_eq!(parse_host_address("127.0.0.1:48000").unwrap(), "127.0.0.1:48000".parse().unwrap());
        assert!(parse_host_address("8.8.8.8:47900").is_err());
        assert!(parse_host_address("100.64.1.2:0").is_err());
        assert!(valid_pin("012345") && !valid_pin("12345") && !valid_pin("12345a"));

        // Host upsert into station.json map.
        let mut map = serde_json::json!({"local_slot": 4, "hosts": []}).as_object().unwrap().clone();
        let s1 = upsert_host_in_config(&mut map, "100.64.1.2:47900".parse().unwrap(), FP_A, "Mac").unwrap();
        assert_eq!(s1, 1);
        let s2 = upsert_host_in_config(&mut map, "100.64.1.3:47900".parse().unwrap(), FP_B, "PC").unwrap();
        assert_eq!(s2, 2);
        // Updating existing fingerprint reuses its slot.
        let s1_again =
            upsert_host_in_config(&mut map, "100.64.1.9:47900".parse().unwrap(), FP_A, "Mac2").unwrap();
        assert_eq!(s1_again, 1);
        let cfg = Config::parse(&serde_json::Value::Object(map.clone()).to_string()).unwrap();
        assert_eq!(host_slot_by_fingerprint(&cfg, FP_A), Some(1));
        assert_eq!(cfg.hosts[&1].name, "Mac2");
        assert_eq!(shown_primary(&cfg, None), PrimaryTarget::This);
        assert_eq!(shown_primary(&cfg, Some(2)), PrimaryTarget::Host(FP_B));
    }

    #[test]
    fn a_reassigned_address_cannot_merge_two_saved_computers_in_either_order() {
        let a = serde_json::json!({"slot": 2, "name": "A", "address": "127.0.0.1:47001",
            "fingerprint": fingerprint_hex(&FP_A), "display_id": 11});
        let b = serde_json::json!({"slot": 9, "name": "B", "address": "127.0.0.1:47002",
            "fingerprint": fingerprint_hex(&FP_B), "display_id": 22});
        let address = "127.0.0.1:47002".parse().unwrap();
        for hosts in [[&a, &b], [&b, &a]] {
            let mut file = serde_json::json!({"hosts": hosts}).as_object().unwrap().clone();
            let before = file.clone();
            assert!(upsert_host_in_config(&mut file, address, FP_A, "A").is_err());
            assert_eq!(file, before);
            assert_eq!(upsert_host_in_config(&mut file, address, FP_B, "B"), Ok(9));
            assert_eq!(file["hosts"][1]["display_id"], 22);
            assert_eq!(upsert_host_in_config(&mut file, address, [42; 32], "new"), Ok(9));
            assert_eq!(file["hosts"][0], a);
            assert!(file["hosts"][1].get("display_id").is_none());
        }
    }

    #[test]
    fn eight_hosts_preserve_the_local_slot_and_a_full_list_can_update_a_known_computer() {
        let mut file =
            serde_json::json!({"local_slot":4,"hotkeys":{"1":"Ctrl+Alt+5"}}).as_object().unwrap().clone();
        for (i, slot) in [1, 2, 3, 5, 6, 7, 8, 9].into_iter().enumerate() {
            let addr = SocketAddr::from(([127, 0, 0, 1], 47000 + i as u16));
            assert_eq!(upsert_host_in_config(&mut file, addr, [i as u8; 32], "PC"), Ok(slot));
        }
        let full = file.clone();
        let other = "127.0.0.1:47999".parse().unwrap();
        assert_eq!(upsert_host_in_config(&mut file, other, [42; 32], "extra"), Err(FULL_STATION.into()));
        assert_eq!(file, full);
        assert_eq!(upsert_host_in_config(&mut file, other, [7; 32], "renamed"), Ok(9));
        let cfg = Config::parse(&serde_json::Value::Object(file).to_string()).unwrap();
        assert_eq!(cfg.hosts.len(), 8);
        assert_eq!(cfg.hosts[&9].address, other);
        assert_eq!(cfg.hotkeys[&1].label(), "Ctrl+Alt+5");
    }

    #[test]
    fn request_debug_redacts_pairing_pin() {
        let req = Request::PairHost { address: "192.168.1.20:47900".into(), pin: "847291".into() };
        let rendered = format!("{req:?}");
        assert!(!rendered.contains("847291"), "Debug output leaked PIN: {rendered}");
        assert!(rendered.contains("192.168.1.20:47900"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
        let req = Request::PairExtender { host: FP_A, pin: "847291".into() };
        let rendered = format!("{req:?}");
        assert!(!rendered.contains("847291"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn numeric_pin_errors_never_echo_the_pin() {
        for request in [
            serde_json::json!({"cmd":"pair_host", "address":"192.168.1.20", "pin":847291}),
            serde_json::json!({"cmd":"pair_extender", "host":fingerprint_hex(&FP_A), "pin":847291}),
        ] {
            assert!(!parse_request(&request.to_string()).unwrap_err().contains("847291"));
        }
    }

    #[test]
    fn extender_requests_require_a_fingerprint_and_cannot_override_the_address() {
        let host = fingerprint_hex(&FP_A);
        for bad in [
            serde_json::json!({"cmd":"extend_here", "host":"this"}),
            serde_json::json!({"cmd":"pair_extender", "host":host, "address":"127.0.0.1:1234", "pin":"847291"}),
            serde_json::json!({"cmd":"pair_extender", "host":host, "pin":"8472911"}),
            serde_json::json!({"cmd":"pair_extender", "host":host, "pin":"€€"}),
        ] {
            let error = parse_request(&bad.to_string()).unwrap_err();
            assert!(!error.contains("847291"));
        }
    }
}
