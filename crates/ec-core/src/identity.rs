//! Device identity: a long-lived self-signed certificate per device. Its
//! SHA-256 fingerprint is the device id that peers pin after pairing.

use std::fs;
use std::path::Path;

use ec_proto::Fingerprint;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

use crate::Result;

pub struct Identity {
    pub name: String,
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    pub fingerprint: Fingerprint,
}

impl Identity {
    /// Make a new identity (ECDSA P-256 key, self-signed certificate).
    pub fn generate(name: &str) -> Result<Self> {
        let ck = rcgen::generate_simple_self_signed(vec!["ecran-comun".to_string()])?;
        let cert = ck.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der());
        Ok(Self { name: name.to_string(), fingerprint: fingerprint_of(&cert), cert, key })
    }

    /// Build from existing parts (for loading from other stores). The key is
    /// not checked against the certificate here; a mismatch fails the TLS handshake.
    pub fn from_parts(name: &str, cert: CertificateDer<'static>, key: PrivatePkcs8KeyDer<'static>) -> Self {
        Self { name: name.to_string(), fingerprint: fingerprint_of(&cert), cert, key }
    }

    pub fn key_pkcs8(&self) -> PrivatePkcs8KeyDer<'static> {
        self.key.clone_key()
    }

    pub fn cert(&self) -> CertificateDer<'static> {
        self.cert.clone()
    }

    pub fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }

    /// Store as `cert.der` and `key.der` in `dir` (key readable by the owner only on Unix).
    pub fn save(&self, dir: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("cert.der"), self.cert.as_ref())?;
        let key_path = dir.join("key.der");
        fs::write(&key_path, self.key.secret_pkcs8_der())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))?;
        }
        fs::write(dir.join("name"), &self.name)?;
        Ok(())
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let cert = CertificateDer::from(fs::read(dir.join("cert.der"))?);
        let key = PrivatePkcs8KeyDer::from(fs::read(dir.join("key.der"))?);
        let name = fs::read_to_string(dir.join("name"))?;
        Ok(Self { name, fingerprint: fingerprint_of(&cert), cert, key })
    }
}

/// SHA-256 of a certificate's DER bytes.
pub fn fingerprint_of(cert_der: &[u8]) -> Fingerprint {
    Sha256::digest(cert_der).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load_keep_the_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let id = Identity::generate("test-station").unwrap();
        id.save(dir.path()).unwrap();
        let back = Identity::load(dir.path()).unwrap();
        assert_eq!(back.fingerprint, id.fingerprint);
        assert_eq!(back.name, "test-station");
    }

    #[test]
    fn identities_differ() {
        assert_ne!(
            Identity::generate("a").unwrap().fingerprint,
            Identity::generate("a").unwrap().fingerprint
        );
    }
}
