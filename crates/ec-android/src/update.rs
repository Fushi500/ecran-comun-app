//! Whether the release manifest offers this app a newer APK. Kotlin fetches
//! `manifest.json` and `manifest.json.sig` and passes the raw bytes here; the signature is
//! checked with the key compiled into the library (the same key as the desktop updater,
//! `assets/release-key.pub`) before anything is parsed.

use ec_core::release::{Manifest, PublicKey};
use serde::Serialize;

/// The manifest's key for the APK.
pub const PLATFORM: &str = "android";

/// A newer APK the app may offer. Every field was checked: the path stays inside the
/// release folder and `sha256` is 64 hex characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AndroidUpdate {
    pub build: u32,
    #[serde(rename = "versionCode")]
    pub version_code: u32,
    pub commit: String,
    /// Relative to the manifest's folder.
    pub path: String,
    /// Lowercase hex.
    pub sha256: String,
    pub size: u64,
}

/// Verifies `manifest` against `signature` with `key` and returns the APK entry when its
/// `versionCode` is above `installed` (the running app's `versionCode`). `Ok(None)`: no
/// APK in the manifest, or not newer. `Err`: a bad signature, a bad manifest, or a broken
/// APK entry (no `versionCode`, an unsafe path, a bad sha256, size 0).
pub fn newer_apk(
    key: &PublicKey,
    manifest: &[u8],
    signature: &[u8],
    installed: u32,
) -> Result<Option<AndroidUpdate>, String> {
    let signature =
        std::str::from_utf8(signature).map_err(|_| "the signature file is not text".to_owned())?;
    let manifest = Manifest::verify_and_parse(key, manifest, signature)?;
    let Some(apk) = manifest.platforms.get(PLATFORM) else { return Ok(None) };
    let version_code = apk.version_code.ok_or("the manifest's android entry has no versionCode")?;
    if version_code <= installed {
        return Ok(None);
    }
    let path = apk.checked_path()?.to_owned();
    apk.sha256_bytes()?;
    if apk.size == 0 {
        return Err("the manifest's android entry has size 0".into());
    }
    Ok(Some(AndroidUpdate {
        build: apk.build,
        version_code,
        commit: apk.commit.clone(),
        path,
        sha256: apk.sha256.to_ascii_lowercase(),
        size: apk.size,
    }))
}

/// [`newer_apk`] with the release key compiled into this library.
pub fn newer_apk_compiled(
    manifest: &[u8],
    signature: &[u8],
    installed: u32,
) -> Result<Option<AndroidUpdate>, String> {
    newer_apk(&PublicKey::compiled()?, manifest, signature, installed)
}

#[cfg(test)]
mod tests {
    use ec_core::release::{generate_key, sign};

    use super::*;

    fn manifest(android: &str) -> Vec<u8> {
        format!(
            r#"{{"schema":1,"created":"2026-11-25T18:00:00Z","platforms":{{"linux-x86_64":{{"build":420,"commit":"abc1234","path":"builds/420/ecran-comun-linux-x86_64.tar.gz","sha256":"{zero}","size":3}}{android}}}}}"#,
            zero = "00".repeat(32),
        )
        .into_bytes()
    }

    fn apk_entry(version_code: u32) -> String {
        format!(
            r#","android":{{"build":{version_code},"commit":"abc1234","path":"builds/{version_code}/ecran-comun.apk","sha256":"{}","size":1234,"versionCode":{version_code}}}"#,
            "AB".repeat(32)
        )
    }

    fn signed(bytes: &[u8]) -> (PublicKey, Vec<u8>) {
        let (private, public) = generate_key().unwrap();
        (public, sign(&private, bytes).unwrap().into_bytes())
    }

    #[test]
    fn a_newer_signed_apk_is_offered() {
        let bytes = manifest(&apk_entry(412));
        let (key, signature) = signed(&bytes);
        let update = newer_apk(&key, &bytes, &signature, 411).unwrap().unwrap();
        assert_eq!(
            update,
            AndroidUpdate {
                build: 412,
                version_code: 412,
                commit: "abc1234".into(),
                path: "builds/412/ecran-comun.apk".into(),
                sha256: "ab".repeat(32),
                size: 1234,
            }
        );
        // A developer build (versionCode 1) takes any release.
        assert!(newer_apk(&key, &bytes, &signature, 1).unwrap().is_some());
    }

    #[test]
    fn the_same_or_an_older_apk_is_not_offered() {
        let bytes = manifest(&apk_entry(412));
        let (key, signature) = signed(&bytes);
        assert_eq!(newer_apk(&key, &bytes, &signature, 412).unwrap(), None);
        assert_eq!(newer_apk(&key, &bytes, &signature, 500).unwrap(), None);
    }

    #[test]
    fn a_manifest_without_an_apk_offers_nothing() {
        let bytes = manifest("");
        let (key, signature) = signed(&bytes);
        assert_eq!(newer_apk(&key, &bytes, &signature, 1).unwrap(), None);
    }

    #[test]
    fn a_tampered_or_foreign_manifest_is_refused() {
        let bytes = manifest(&apk_entry(412));
        let (key, signature) = signed(&bytes);
        let tampered = manifest(&apk_entry(413));
        let error = newer_apk(&key, &tampered, &signature, 1).unwrap_err();
        assert!(error.contains("does not match"), "{error}");

        let (other, _) = generate_key().unwrap();
        let other = ec_core::release::public_of(&other).unwrap();
        assert!(newer_apk(&other, &bytes, &signature, 1).is_err());
        assert!(newer_apk(&key, &bytes, b"", 1).is_err());
        assert!(newer_apk(&key, &bytes, &[0xff, 0xfe], 1).is_err());
    }

    #[test]
    fn a_broken_apk_entry_is_refused() {
        let zero = "00".repeat(32);
        for entry in [
            format!(r#","android":{{"build":412,"commit":"abc1234","path":"builds/412/ecran-comun.apk","sha256":"{zero}","size":1}}"#),
            format!(r#","android":{{"build":412,"commit":"abc1234","path":"../ecran-comun.apk","sha256":"{zero}","size":1,"versionCode":412}}"#),
            r#","android":{"build":412,"commit":"abc1234","path":"builds/412/ecran-comun.apk","sha256":"xyz","size":1,"versionCode":412}"#.to_owned(),
            format!(r#","android":{{"build":412,"commit":"abc1234","path":"builds/412/ecran-comun.apk","sha256":"{zero}","size":0,"versionCode":412}}"#),
        ] {
            let bytes = manifest(&entry);
            let (key, signature) = signed(&bytes);
            assert!(newer_apk(&key, &bytes, &signature, 1).is_err(), "{entry}");
        }
    }

    #[test]
    fn the_placeholder_key_turns_updates_off() {
        // The repository ships a placeholder until the release key is committed.
        if PublicKey::compiled().is_err() {
            let bytes = manifest(&apk_entry(412));
            let error = newer_apk_compiled(&bytes, b"", 1).unwrap_err();
            assert!(error.contains("updates are off"), "{error}");
        }
    }
}
