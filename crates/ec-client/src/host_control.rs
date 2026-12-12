//! The host's local control socket, `host-control.sock`, for the menu app's Host panel:
//! the host's status (addresses, an open pairing window with its PIN and code, the paired
//! devices, on macOS its permissions), opening a pairing window, revoking a device, and
//! stopping the host. One JSON line each way per connection; only the current user can
//! reach it (directory `0700`, socket `0600`, see [`crate::unix_socket`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How long a pairing window from the Host panel stays open.
pub const PANEL_PAIR_SECONDS: u64 = 90;
/// The longest pairing window a request may ask for.
pub const MAX_PAIR_SECONDS: u64 = 600;
/// A host spawned by the desktop app must bind its control socket before sharing.
pub const REQUIRE_CONTROL_ENV: &str = "ECRAN_COMUN_REQUIRE_HOST_CONTROL";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostRequest {
    Status,
    /// Open a pairing window (default [`PANEL_PAIR_SECONDS`]); answers the status.
    Pair {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<u64>,
    },
    /// Forget a paired device (hex fingerprint) and close its connection now.
    Revoke {
        fingerprint: String,
    },
    /// Stop the host.
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HostStatus {
    pub name: String,
    pub fingerprint: String,
    /// Lets the local app verify that its own child answered during launch.
    /// Older hosts do not advertise their PID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The Wayland connector actually being shared. Absent on older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Where devices reach this host, LAN first, then Tailscale.
    pub addrs: Vec<String>,
    pub pairing: Option<Pairing>,
    pub devices: Vec<PairedDevice>,
    /// macOS only: the three permissions the host needs.
    pub permissions: Option<Permissions>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pairing {
    pub pin: String,
    /// The QR code's text (`ec_core::pairing::pair_uri`); empty when the host found no
    /// address to put in it.
    pub uri: String,
    pub seconds_left: u64,
}

impl std::fmt::Debug for Pairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pairing")
            .field("pin", &"<redacted>")
            .field("uri", &"<redacted>")
            .field("seconds_left", &self.seconds_left)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub fingerprint: String,
    pub name: String,
    pub connected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Granted,
    Missing,
    /// macOS gives no way to ask without a prompt (system audio before the first capture).
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    pub screen_recording: Permission,
    pub accessibility: Permission,
    pub system_audio: Permission,
}

#[derive(Debug, Serialize, Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<HostStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// `$XDG_RUNTIME_DIR/ecran-comun/host-control.sock`; on macOS, which has no
/// `XDG_RUNTIME_DIR`, the user's private `$TMPDIR/ecran-comun/host-control.sock`.
pub fn socket_path() -> Result<PathBuf, String> {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(target_os = "macos") => std::env::temp_dir(),
        None => return Err("XDG_RUNTIME_DIR is not set".into()),
    };
    Ok(dir.join("ecran-comun").join("host-control.sock"))
}

pub fn parse_request(line: &str) -> Result<HostRequest, String> {
    serde_json::from_str(line.trim_end()).map_err(|e| format!("bad request: {e}"))
}

/// One answer line, with its newline.
pub fn encode_reply(result: Result<Option<HostStatus>, String>) -> String {
    let reply = match result {
        Ok(value) => Reply { ok: true, value, error: None },
        Err(error) => Reply { ok: false, value: None, error: Some(error) },
    };
    let mut line =
        serde_json::to_string(&reply).unwrap_or_else(|_| r#"{"ok":false,"error":"encode"}"#.into());
    line.push('\n');
    line
}

fn decode_reply(line: &str) -> Result<Option<HostStatus>, String> {
    let reply: Reply = serde_json::from_str(line).map_err(|e| format!("bad answer from the host: {e}"))?;
    if reply.ok { Ok(reply.value) } else { Err(reply.error.unwrap_or_else(|| "the host refused".into())) }
}

/// Sends `request` to the socket at `path` and returns the host's answer.
pub fn send_at(path: &Path, request: &HostRequest) -> Result<Option<HostStatus>, String> {
    let line = serde_json::to_string(request).map_err(|e| e.to_string())?;
    let answer =
        crate::unix_socket::send_line(path, &line, "the host is not running", Duration::from_secs(10))?;
    decode_reply(&answer)
}

/// Sends `request` to this user's running host.
pub fn send(request: &HostRequest) -> Result<Option<HostStatus>, String> {
    send_at(&socket_path()?, request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip_and_junk_is_refused() {
        for (request, line) in [
            (HostRequest::Status, r#"{"cmd":"status"}"#),
            (HostRequest::Pair { seconds: None }, r#"{"cmd":"pair"}"#),
            (HostRequest::Pair { seconds: Some(90) }, r#"{"cmd":"pair","seconds":90}"#),
            (HostRequest::Revoke { fingerprint: "ab".into() }, r#"{"cmd":"revoke","fingerprint":"ab"}"#),
            (HostRequest::Stop, r#"{"cmd":"stop"}"#),
        ] {
            assert_eq!(serde_json::to_string(&request).unwrap(), line);
            assert_eq!(parse_request(line).unwrap(), request);
        }
        for bad in ["", "{}", r#"{"cmd":"quit"}"#, r#"{"cmd":"revoke"}"#, "status"] {
            assert!(parse_request(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn no_socket_directory_yet_means_the_host_is_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ecran-comun").join("host-control.sock");
        let error = send_at(&path, &HostRequest::Status).unwrap_err();
        assert!(error.starts_with("the host is not running"), "{error}");
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        let error = send_at(&path, &HostRequest::Status).unwrap_err();
        assert!(error.starts_with("the host is not running"), "{error}");
    }

    #[test]
    fn replies_carry_the_status_or_the_error() {
        let status = HostStatus {
            name: "mac".into(),
            addrs: vec!["192.168.1.20:47900".into()],
            pairing: Some(Pairing {
                pin: "123456".into(),
                uri: "ecrancomun://pair?x".into(),
                seconds_left: 89,
            }),
            permissions: Some(Permissions {
                screen_recording: Permission::Granted,
                accessibility: Permission::Missing,
                system_audio: Permission::Unknown,
            }),
            ..HostStatus::default()
        };
        assert_eq!(decode_reply(encode_reply(Ok(Some(status.clone()))).trim_end()), Ok(Some(status)));
        assert_eq!(decode_reply(encode_reply(Ok(None)).trim_end()), Ok(None));
        assert_eq!(decode_reply(encode_reply(Err("no".into())).trim_end()), Err("no".into()));
    }

    #[test]
    fn pairing_debug_redacts_pin_and_uri() {
        let p = Pairing {
            pin: "938172".into(),
            uri: "ecrancomun://pair?addr=192.168.1.20:47900&pin=938172".into(),
            seconds_left: 42,
        };
        let rendered = format!("{p:?}");
        assert!(!rendered.contains("938172"), "Debug output leaked PIN: {rendered}");
        assert!(!rendered.contains("ecrancomun://"), "Debug output leaked URI: {rendered}");
        assert!(rendered.contains("42"), "{rendered}");
    }
}
