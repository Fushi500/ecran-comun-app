//! Downloads over HTTPS (`ureq` with rustls). Plain HTTP is allowed only for a loopback
//! address, which the tests use; no redirects, no proxy from the environment.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::Result;

/// The release folder URL, with a trailing slash, after the scheme check.
#[derive(Debug, Clone)]
pub struct BaseUrl(String);

impl BaseUrl {
    pub fn parse(url: &str) -> Result<Self> {
        let url = url.trim();
        let rest = if let Some(rest) = url.strip_prefix("https://") {
            rest
        } else if let Some(rest) = url.strip_prefix("http://") {
            if !is_loopback(rest) {
                return Err(
                    format!("the update URL must use https (plain http only for loopback): {url}").into()
                );
            }
            rest
        } else {
            return Err(format!("the update URL must start with https://: {url}").into());
        };
        if rest.is_empty() || rest.starts_with('/') || rest.contains(['?', '#', '@', ' ']) {
            return Err(format!("bad update URL: {url}").into());
        }
        let mut base = url.to_owned();
        if !base.ends_with('/') {
            base.push('/');
        }
        Ok(Self(base))
    }

    /// `relative` must already be checked (`Artifact::checked_path`).
    pub fn join(&self, relative: &str) -> String {
        format!("{}{relative}", self.0)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn is_https(&self) -> bool {
        self.0.starts_with("https://")
    }
}

/// `rest` is the URL after `http://`.
fn is_loopback(rest: &str) -> bool {
    let authority = rest.split('/').next().unwrap_or_default();
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// The archive itself is wrong (a size or sha256 mismatch, or it failed the self-test), as
/// opposed to a network failure: downloading it again would give the same result.
#[derive(Debug)]
pub struct Rejected(String);

impl Rejected {
    pub fn error(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(Self(message.into()))
    }
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

pub struct Client {
    agent: ureq::Agent,
}

impl Client {
    /// `timeout` bounds each whole request, body included.
    pub fn new(base: &BaseUrl, timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .https_only(base.is_https())
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(true)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(timeout))
            .user_agent(concat!("ecran-comun/", env!("CARGO_PKG_VERSION")))
            .build();
        Self { agent: config.into() }
    }

    /// The whole body, at most `limit` bytes.
    pub fn get_bytes(&self, url: &str, limit: u64) -> Result<Vec<u8>> {
        let mut response = self.agent.get(url).call().map_err(|e| format!("{url}: {e}"))?;
        response.body_mut().with_config().limit(limit).read_to_vec().map_err(|e| format!("{url}: {e}").into())
    }

    /// Streams the body into `out` and checks its size and sha256. On any error `out` may
    /// hold a partial file; the caller removes it.
    pub fn download(&self, url: &str, out: &Path, size: u64, sha256: &[u8; 32]) -> Result<()> {
        let response = self.agent.get(url).call().map_err(|e| format!("{url}: {e}"))?;
        // No body limit from ureq (`into_with_config` starts unlimited, unlike the 10 MB of
        // the convenience readers); `take` stops one byte past the manifest's size.
        let mut body = response.into_body().into_with_config().reader().take(size + 1);
        write_checked(&mut body, out, size, sha256).map_err(|e| {
            if e.is::<Rejected>() {
                Rejected::error(format!("{url}: {e}"))
            } else {
                format!("{url}: {e}").into()
            }
        })
    }
}

/// Copies at most `size + 1` bytes of `reader` into a new file at `out`, then compares the
/// size and the sha256 with the manifest's. A body larger than the manifest's size or with
/// another hash is [`Rejected`]; a shorter one is not (the connection may have dropped).
pub fn write_checked(reader: &mut impl Read, out: &Path, size: u64, sha256: &[u8; 32]) -> Result<()> {
    let mut file = File::create(out)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > size {
            return Err(Rejected::error(format!("the download is larger than the manifest's {size} bytes")));
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])?;
    }
    if total != size {
        return Err(format!("the download has {total} bytes, the manifest says {size}").into());
    }
    if hasher.finalize().as_slice() != sha256 {
        return Err(Rejected::error("the download's sha256 does not match the manifest"));
    }
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_or_loopback_http_is_accepted() {
        assert!(BaseUrl::parse("https://releases.example.invalid:8446/").is_ok());
        assert!(BaseUrl::parse("http://127.0.0.1:9000/").is_ok());
        assert!(BaseUrl::parse("http://localhost:9000").is_ok());
        assert!(BaseUrl::parse("http://[::1]:9000/").is_ok());
        for bad in [
            "http://releases.example.invalid/",
            "http://127.0.0.1.example.invalid/",
            "http://localhost@evil.example.invalid/",
            "ftp://x/",
            "file:///tmp/x",
            "https:///x",
            "",
        ] {
            assert!(BaseUrl::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_base_url_gets_a_trailing_slash() {
        let base = BaseUrl::parse("https://releases.example.invalid:8446").unwrap();
        assert_eq!(base.join("manifest.json"), "https://releases.example.invalid:8446/manifest.json");
    }

    #[test]
    fn a_download_must_match_size_and_hash() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.partial");
        let data = b"hello";
        let hash: [u8; 32] = Sha256::digest(data).into();
        write_checked(&mut &data[..], &out, 5, &hash).unwrap();
        assert!(write_checked(&mut &data[..], &out, 4, &hash).is_err());
        assert!(write_checked(&mut &data[..], &out, 6, &hash).is_err());
        assert!(write_checked(&mut &b"hellO"[..], &out, 5, &hash).is_err());
    }
}
