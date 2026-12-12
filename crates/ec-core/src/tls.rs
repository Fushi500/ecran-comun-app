//! TLS 1.3 with mutual authentication by pinned certificate fingerprints.
//!
//! There is no CA. Each side presents its self-signed device certificate and
//! accepts the peer only if the certificate's fingerprint is pinned (or, on
//! a host with an open pairing window, routes the unknown peer into pairing
//! only). The handshake signature is always verified with the presented key,
//! so presenting a pinned certificate without its private key fails.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ec_proto::{ALPN, Fingerprint};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};

use crate::identity::{Identity, fingerprint_of};
use crate::trust::TrustStore;
use crate::{Error, Result};

/// The ring crypto provider (no C toolchain beyond a C compiler, no aws-lc).
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Which peer certificates a verifier accepts.
#[derive(Clone)]
pub enum Policy {
    /// Any pinned device; unknown devices only while `allow_unknown` is set
    /// (host pairing window). Used by the host for client certificates.
    Trusted { trust: TrustStore, allow_unknown: Arc<AtomicBool> },
    /// Exactly this device. Used by a client connecting to a known host.
    Exactly(Fingerprint),
    /// Any device. Only for the pairing connection, which must then pass
    /// the PIN-authenticated key exchange before anything is trusted.
    AnyForPairing,
}

#[derive(Debug)]
struct PeerVerifier {
    policy: PolicyDebug,
    algs: WebPkiSupportedAlgorithms,
    /// A host also accepts its own identity: the station on the same machine shares it and
    /// keeps a control link to this host (setups and the devices list, no video).
    own: Option<Fingerprint>,
}

// `TrustStore` holds a lock, so wrap the policy for Debug.
struct PolicyDebug(Policy);
impl std::fmt::Debug for PolicyDebug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Policy")
    }
}

impl PeerVerifier {
    fn new(policy: Policy) -> Self {
        Self { policy: PolicyDebug(policy), algs: provider().signature_verification_algorithms, own: None }
    }

    fn check(&self, end_entity: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        let fp = fingerprint_of(end_entity);
        let ok = self.own == Some(fp)
            || match &self.policy.0 {
                Policy::Trusted { trust, allow_unknown } => {
                    trust.contains(&fp) || allow_unknown.load(Ordering::SeqCst)
                }
                Policy::Exactly(want) => *want == fp,
                Policy::AnyForPairing => true,
            };
        if ok {
            Ok(())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    fn tls13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }
}

impl ServerCertVerifier for PeerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check(end_entity).map(|()| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls13RequiredForQuic))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for PeerVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity).map(|()| ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls13RequiredForQuic))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// rustls server config for a host. Besides what `policy` accepts, the host accepts its own
/// identity (the station on the same machine).
pub fn server_crypto(id: &Identity, policy: Policy) -> Result<rustls::ServerConfig> {
    let verifier = PeerVerifier { own: Some(id.fingerprint), ..PeerVerifier::new(policy) };
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(vec![id.cert()], id.key())?;
    cfg.alpn_protocols = vec![ALPN.to_vec()];
    Ok(cfg)
}

/// rustls client config for a station or extender.
pub fn client_crypto(id: &Identity, policy: Policy) -> Result<rustls::ClientConfig> {
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PeerVerifier::new(policy)))
        .with_client_auth_cert(vec![id.cert()], id.key())?;
    cfg.alpn_protocols = vec![ALPN.to_vec()];
    Ok(cfg)
}

/// Fingerprint of the certificate the peer presented on this connection.
pub fn peer_fingerprint(conn: &quinn::Connection) -> Result<Fingerprint> {
    let any = conn.peer_identity().ok_or_else(|| Error::Protocol("peer sent no certificate".into()))?;
    let certs = any
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| Error::Protocol("unexpected peer identity type".into()))?;
    let first = certs.first().ok_or_else(|| Error::Protocol("empty certificate chain".into()))?;
    Ok(fingerprint_of(first))
}
