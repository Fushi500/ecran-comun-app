//! Wire protocol for ecran-comun. The design is in `docs/protocol.md`.
//!
//! This crate is pure (no I/O, no async) so that every client, including a
//! future Android or iPhone app through FFI, shares the same encoder and
//! decoder.

pub mod frame;
pub mod input;
pub mod media;
pub mod msg;

/// Protocol major version. Peers with a different major version refuse each other.
pub const PROTOCOL_MAJOR: u16 = 0;
/// Protocol minor version. Minor additions are gated by the peer version.
pub const PROTOCOL_MINOR: u16 = 4;

/// First minor version with clipboard announcements and batched file transfers.
pub const CLIPBOARD_BATCH_MINOR: u16 = 2;

/// First minor version with `Capabilities::camera_input` and the client camera
/// (`CameraStart`, `CameraStop`, media kind `Camera`).
pub const CAMERA_INPUT_MINOR: u16 = 3;

/// First minor version with `Setup` (`docs/setups.md`).
pub const SETUP_MINOR: u16 = 4;

/// ALPN identifier negotiated in the QUIC/TLS handshake. Carries the major version.
pub const ALPN: &[u8] = b"ecran-comun/0";

/// Largest QUIC datagram payload we ever send. Tailscale's MTU is 1280; minus
/// IPv6 (40) and UDP (8) leaves 1232 for QUIC, and QUIC short header plus
/// AEAD tag and DATAGRAM frame overhead take up to ~60 more. 1100 leaves margin.
pub const MAX_DATAGRAM: usize = 1100;

/// Largest clipboard text sent as one control message (below the 1 MiB frame
/// limit). Longer text is skipped by clipboard sync.
pub const MAX_CLIPBOARD_TEXT: usize = 1_000_000;

/// Largest file (or image) a clipboard transfer may carry: 1 GiB.
pub const MAX_CLIPBOARD_FILE: u64 = 1 << 30;

/// Maximum number of file entries in one clipboard batch.
pub const MAX_CLIPBOARD_FILES: usize = 4096;

/// Device identity: SHA-256 of the device's self-signed certificate (DER).
pub type Fingerprint = [u8; 32];

/// Lowercase hex of a fingerprint, for logs and trust files.
pub fn fingerprint_hex(fp: &Fingerprint) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_pre_release() {
        assert_eq!(super::PROTOCOL_MAJOR, 0);
        assert!(super::ALPN.ends_with(b"/0"));
    }

    #[test]
    fn fingerprint_hex_is_64_chars() {
        assert_eq!(super::fingerprint_hex(&[0xab; 32]).len(), 64);
    }
}
