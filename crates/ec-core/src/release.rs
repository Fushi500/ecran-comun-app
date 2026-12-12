//! The release manifest and its Ed25519 signature, shared by the desktop updater
//! (`ecran-comun update`) and the Android app (through `ec-android`).
//!
//! The release machine writes `manifest.json` and signs its exact bytes into
//! `manifest.json.sig` (base64, one line). A device checks the signature over the bytes it
//! downloaded before it parses anything, with the public key compiled into the binary
//! (`assets/release-key.pub`). Nothing at run time can replace that key.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

/// Errors are readable messages.
pub type Result<T> = std::result::Result<T, String>;

/// The public key of the release machine, as committed in `assets/release-key.pub`.
const COMPILED_KEY: &str = include_str!("../../../assets/release-key.pub");

/// The largest manifest a device reads (it lists one artifact per platform).
pub const MAX_MANIFEST: u64 = 64 * 1024;
/// The largest signature file a device reads.
pub const MAX_SIGNATURE: u64 = 1024;

/// An Ed25519 public key that signs releases.
#[derive(Clone, PartialEq, Eq)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    /// Reads the text of a `.pub` file: base64 of the 32 key bytes. Lines starting with `#`
    /// and blank lines are comments.
    pub fn parse(text: &str) -> Result<Self> {
        let encoded: String =
            text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
        if encoded.is_empty() {
            return Err("no key in the file".into());
        }
        let bytes = BASE64.decode(encoded.as_bytes()).map_err(|e| format!("the key is not base64: {e}"))?;
        let bytes: [u8; 32] =
            bytes.try_into().map_err(|_| "an Ed25519 public key has 32 bytes".to_owned())?;
        Ok(Self(bytes))
    }

    /// The key compiled into this binary. The repository ships a placeholder until the real
    /// release key is committed; with it, every update is refused with this error.
    pub fn compiled() -> Result<Self> {
        Self::parse(COMPILED_KEY).map_err(|_| {
            "updates are off in this build: assets/release-key.pub holds no release key yet \
             (see docs/updates.md, \"Release machine\")"
                .into()
        })
    }

    pub fn to_base64(&self) -> String {
        BASE64.encode(self.0)
    }

    /// Checks `signature` (the text of `manifest.json.sig`) over `message`.
    pub fn verify(&self, message: &[u8], signature: &str) -> Result<()> {
        let signature = BASE64
            .decode(signature.trim().as_bytes())
            .map_err(|_| "the manifest signature is not base64".to_owned())?;
        UnparsedPublicKey::new(&ED25519, &self.0)
            .verify(message, &signature)
            .map_err(|_| "the manifest signature does not match the release key".into())
    }
}

/// A new release key pair: the private key as PKCS#8 bytes, and its public key.
pub fn generate_key() -> Result<(Vec<u8>, PublicKey)> {
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| "could not generate a key".to_owned())?;
    let public = public_of(pkcs8.as_ref())?;
    Ok((pkcs8.as_ref().to_vec(), public))
}

/// The public key of a PKCS#8 private key.
pub fn public_of(pkcs8: &[u8]) -> Result<PublicKey> {
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8).map_err(|_| "not an Ed25519 PKCS#8 key".to_owned())?;
    let bytes: [u8; 32] =
        pair.public_key().as_ref().try_into().map_err(|_| "unexpected public key length".to_owned())?;
    Ok(PublicKey(bytes))
}

/// Signs `message` with a PKCS#8 private key; returns the text of the `.sig` file.
pub fn sign(pkcs8: &[u8], message: &[u8]) -> Result<String> {
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8).map_err(|_| "not an Ed25519 PKCS#8 key".to_owned())?;
    Ok(format!("{}\n", BASE64.encode(pair.sign(message).as_ref())))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub created: String,
    pub platforms: BTreeMap<String, Artifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub build: u32,
    pub commit: String,
    /// Relative to the manifest's folder, for example `builds/412/ecran-comun-linux-x86_64.tar.gz`.
    pub path: String,
    pub sha256: String,
    pub size: u64,
    /// Android only: the APK's `versionCode`.
    #[serde(rename = "versionCode", default, skip_serializing_if = "Option::is_none")]
    pub version_code: Option<u32>,
}

impl Manifest {
    /// Checks the signature over the raw bytes, then parses them.
    pub fn verify_and_parse(key: &PublicKey, bytes: &[u8], signature: &str) -> Result<Self> {
        key.verify(bytes, signature)?;
        let manifest: Self = serde_json::from_slice(bytes).map_err(|e| format!("bad manifest: {e}"))?;
        if manifest.schema != 1 {
            return Err(format!("manifest schema {} is not known to this build", manifest.schema));
        }
        Ok(manifest)
    }
}

impl Artifact {
    /// The path is relative and stays inside the release folder: no scheme, no `..`, no
    /// backslash, no leading slash.
    pub fn checked_path(&self) -> Result<&str> {
        let path = self.path.as_str();
        let fine = !path.is_empty()
            && !path.starts_with('/')
            && !path.contains(['\\', ':', '?', '#'])
            && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..");
        if fine { Ok(path) } else { Err(format!("unsafe artifact path {path:?} in the manifest")) }
    }

    /// The expected sha256 as bytes.
    pub fn sha256_bytes(&self) -> Result<[u8; 32]> {
        let bytes = hex_decode(&self.sha256).ok_or_else(|| format!("bad sha256 {:?}", self.sha256))?;
        bytes.try_into().map_err(|_| format!("bad sha256 {:?}", self.sha256))
    }
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_bytes(build: u32) -> Vec<u8> {
        format!(
            r#"{{"schema":1,"created":"2026-11-25T18:00:00Z","platforms":{{"linux-x86_64":{{"build":{build},"commit":"abc1234","path":"builds/{build}/ecran-comun-linux-x86_64.tar.gz","sha256":"{}","size":3}}}}}}"#,
            "00".repeat(32)
        )
        .into_bytes()
    }

    #[test]
    fn a_signed_manifest_is_accepted() {
        let (private, public) = generate_key().unwrap();
        let bytes = manifest_bytes(412);
        let signature = sign(&private, &bytes).unwrap();
        let manifest = Manifest::verify_and_parse(&public, &bytes, &signature).unwrap();
        assert_eq!(manifest.platforms["linux-x86_64"].build, 412);
    }

    #[test]
    fn a_tampered_manifest_is_refused() {
        let (private, public) = generate_key().unwrap();
        let signature = sign(&private, &manifest_bytes(412)).unwrap();
        let error = Manifest::verify_and_parse(&public, &manifest_bytes(413), &signature).unwrap_err();
        assert!(error.to_string().contains("does not match"), "{error}");
    }

    #[test]
    fn a_manifest_signed_by_another_key_is_refused() {
        let (other, _) = generate_key().unwrap();
        let (_, public) = generate_key().unwrap();
        let bytes = manifest_bytes(412);
        let signature = sign(&other, &bytes).unwrap();
        assert!(Manifest::verify_and_parse(&public, &bytes, &signature).is_err());
    }

    #[test]
    fn a_garbage_signature_is_refused() {
        let (_, public) = generate_key().unwrap();
        assert!(Manifest::verify_and_parse(&public, &manifest_bytes(1), "not base64!").is_err());
        assert!(Manifest::verify_and_parse(&public, &manifest_bytes(1), "").is_err());
    }

    #[test]
    fn a_public_key_round_trips_through_its_file_text() {
        let (private, public) = generate_key().unwrap();
        let text = format!("# release key\n{}\n", public.to_base64());
        assert!(PublicKey::parse(&text).unwrap() == public);
        assert!(public_of(&private).unwrap() == public);
    }

    #[test]
    fn the_placeholder_key_file_is_not_a_key() {
        assert!(PublicKey::parse("# placeholder\n\n").is_err());
        assert!(PublicKey::parse("aGVsbG8=").is_err());
    }

    #[test]
    fn artifact_paths_must_stay_inside_the_release_folder() {
        let mut artifact = Artifact {
            build: 1,
            commit: "abc1234".into(),
            path: "builds/1/a.tar.gz".into(),
            sha256: "00".repeat(32),
            size: 1,
            version_code: None,
        };
        assert!(artifact.checked_path().is_ok());
        for bad in ["", "/etc/passwd", "../x", "builds/../../x", "https://evil/x", "a\\b", "a//b", "./a"] {
            artifact.path = bad.into();
            assert!(artifact.checked_path().is_err(), "{bad:?}");
        }
    }
}
