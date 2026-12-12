use std::fs::{self, File};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use ec_core::identity::Identity;
use ec_core::proto::Fingerprint;
use ec_core::trust::TrustStore;
use ecran_comun::Result;
use serde::{Deserialize, Serialize};

pub struct State {
    dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub struct KnownHost {
    pub name: String,
    pub addr: SocketAddr,
    pub fingerprint: Fingerprint,
}

impl State {
    pub fn open(dir: Option<PathBuf>) -> Result<Self> {
        let dir = match dir {
            Some(dir) => dir,
            None => default_dir()?,
        };
        fs::create_dir_all(dir.join("incoming"))?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn pairing_pin_path(&self) -> PathBuf {
        self.dir.join("pairing-pin")
    }

    pub fn incoming(&self) -> PathBuf {
        self.dir.join("incoming")
    }

    pub fn identity(&self) -> Result<Identity> {
        self.identity_in("identity", "")
    }

    /// The extender's own identity (a host keeps one connection per device, so a machine
    /// that is a station and an extender at once connects as two devices).
    pub fn extender_identity(&self) -> Result<Identity> {
        self.identity_in("identity-extender", " extender")
    }

    fn identity_in(&self, folder: &str, suffix: &str) -> Result<Identity> {
        Ok(ec_client::own_host::load_or_create_identity(&self.dir.join(folder), || {
            let name = ec_platform::device_info::machine_name().unwrap_or_else(|| "ecran-comun".to_string());
            format!("{name}{suffix}")
        })?)
    }

    pub fn trust(&self) -> Result<TrustStore> {
        match TrustStore::load(&self.dir.join("trusted")) {
            Ok(trust) => Ok(trust),
            Err(ec_core::Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                Ok(TrustStore::new())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn save_trust(&self, fingerprint: Fingerprint, name: &str) -> Result<()> {
        let trust = self.trust()?;
        trust.add(fingerprint, name);
        let staging = tempfile::NamedTempFile::new_in(&self.dir)?;
        trust.save(staging.path())?;
        staging.as_file().sync_all()?;
        staging.persist(self.dir.join("trusted"))?;
        Ok(())
    }

    pub fn remember_peer(&self, fingerprint: Fingerprint, name: &str) -> Result<()> {
        let _lock = self.lock()?;
        self.save_trust(fingerprint, name)
    }

    /// Takes a device out of the trust file (a host's Revoke). True when it was there.
    pub fn forget_peer(&self, fingerprint: &Fingerprint) -> Result<bool> {
        let _lock = self.lock()?;
        let trust = self.trust()?;
        if !trust.remove(fingerprint) {
            return Ok(false);
        }
        let staging = tempfile::NamedTempFile::new_in(&self.dir)?;
        trust.save(staging.path())?;
        staging.as_file().sync_all()?;
        staging.persist(self.dir.join("trusted"))?;
        Ok(true)
    }

    pub fn remember_host(&self, host: KnownHost) -> Result<()> {
        let _lock = self.lock()?;
        self.save_trust(host.fingerprint, &host.name)?;
        let mut hosts = self.known_hosts()?;
        hosts.retain(|known| known.addr != host.addr);
        hosts.push(host);
        let mut staging = tempfile::NamedTempFile::new_in(&self.dir)?;
        serde_json::to_writer_pretty(staging.as_file_mut(), &hosts)?;
        writeln!(staging)?;
        staging.as_file().sync_all()?;
        staging.persist(self.dir.join("known-hosts.json"))?;
        Ok(())
    }

    pub fn find_host(&self, target: &str) -> Result<KnownHost> {
        let addr = super::host_runner::parse_address(target).ok();
        let mut matches = self.known_hosts()?.into_iter().filter(|host| match addr {
            Some(addr) => host.addr == addr,
            None => host.name == target,
        });
        let host = matches.next().ok_or_else(|| format!("unknown host {target:?}; pair with it first"))?;
        if matches.next().is_some() {
            return Err(format!("multiple hosts named {target:?}; use a paired address").into());
        }
        if !self.trust()?.contains(&host.fingerprint) {
            return Err(format!("host {target:?} is no longer trusted; pair with it again").into());
        }
        Ok(host)
    }

    fn known_hosts(&self) -> Result<Vec<KnownHost>> {
        match File::open(self.dir.join("known-hosts.json")) {
            Ok(file) => Ok(serde_json::from_reader(io::BufReader::new(file))?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn lock(&self) -> io::Result<File> {
        ec_client::own_host::lock_state(&self.dir)
    }
}

pub fn default_dir() -> Result<PathBuf> {
    ec_client::config::default_dir().map_err(Into::into)
}
