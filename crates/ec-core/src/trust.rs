//! Paired devices this device trusts, keyed by certificate fingerprint.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, RwLock};

use ec_proto::{Fingerprint, fingerprint_hex};

use crate::Result;

#[derive(Clone, Default)]
pub struct TrustStore(Arc<RwLock<HashMap<Fingerprint, String>>>);

impl TrustStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&self, fp: Fingerprint, name: &str) {
        self.0.write().expect("trust lock").insert(fp, name.to_string());
    }

    pub fn remove(&self, fp: &Fingerprint) -> bool {
        self.0.write().expect("trust lock").remove(fp).is_some()
    }

    pub fn contains(&self, fp: &Fingerprint) -> bool {
        self.0.read().expect("trust lock").contains_key(fp)
    }

    pub fn name(&self, fp: &Fingerprint) -> Option<String> {
        self.0.read().expect("trust lock").get(fp).cloned()
    }

    /// Every paired device with its name, sorted by name.
    pub fn entries(&self) -> Vec<(Fingerprint, String)> {
        let mut all: Vec<_> =
            self.0.read().expect("trust lock").iter().map(|(fp, name)| (*fp, name.clone())).collect();
        all.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        all
    }

    pub fn len(&self) -> usize {
        self.0.read().expect("trust lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One `<hex fingerprint> <name>` per line.
    pub fn save(&self, path: &Path) -> Result<()> {
        let map = self.0.read().expect("trust lock");
        let mut lines: Vec<String> = map
            .iter()
            .map(|(fp, name)| format!("{} {}", fingerprint_hex(fp), name.replace('\n', " ")))
            .collect();
        lines.sort();
        fs::write(path, lines.join("\n") + "\n")?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let store = Self::new();
        for line in fs::read_to_string(path)?.lines() {
            let Some((hex, name)) = line.split_once(' ') else { continue };
            if let Some(fp) = parse_hex(hex) {
                store.add(fp, name);
            }
        }
        Ok(store)
    }
}

/// A fingerprint from its 64 hex digits.
pub fn parse_hex(s: &str) -> Option<Fingerprint> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let t = TrustStore::new();
        t.add([1; 32], "mac mini");
        t.add([2; 32], "pc");
        let p = dir.path().join("trusted");
        t.save(&p).unwrap();
        let back = TrustStore::load(&p).unwrap();
        assert_eq!(back.name(&[1; 32]).as_deref(), Some("mac mini"));
        assert_eq!(back.len(), 2);
    }
}
