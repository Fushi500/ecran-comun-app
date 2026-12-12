use std::collections::HashSet;
use std::hash::Hash;
use std::path::PathBuf;
use std::sync::Arc;

use ec_core::client::{ClientEvent, ClipboardSender};
use ec_core::host::{Host, HostEvent};
use ec_core::transfer::{Outgoing, Source, sanitize_name};
use ec_proto::Fingerprint;
use ec_proto::msg::{FileEntry, Role, TransferKind};

use super::{Job, StationClip, StationPeer, TempImage, Watcher, inspect_paths, read_image};
use crate::{ClipContent, OsClipboard};

fn image(png: Vec<u8>) -> Outgoing {
    Outgoing {
        kind: TransferKind::Image,
        name: "clipboard.png".into(),
        mime: "image/png".into(),
        source: Source::Bytes(png),
    }
}

impl StationPeer for ClipboardSender {
    fn send_text(&self, text: &str) {
        let _ = self.send_clipboard_text(text);
    }

    fn fetch_files(&self, seq: u32) -> bool {
        self.fetch_clipboard_files(seq).is_ok()
    }

    async fn send_image(&self, png: Vec<u8>) -> bool {
        self.send_file(image(png)).await.is_ok()
    }

    async fn send_files(&self, batch: u32, paths: Vec<PathBuf>) -> bool {
        self.send_clipboard_batch(batch, paths).await.is_ok()
    }
}

impl<K: Copy + Eq + Hash> StationClip<K, ClipboardSender> {
    /// Apply a client event from a station slot. Non-clipboard events can also be passed through.
    pub async fn handle_client_event(&mut self, slot: K, event: &ClientEvent) {
        match event {
            ClientEvent::Capabilities(caps) => self.set_caps(slot, caps.clipboard.clone()),
            ClientEvent::Disconnected { .. } => self.peer_disconnected(slot),
            ClientEvent::ClipboardText { text, .. } => {
                self.receive_content(slot, ClipContent::Text(text.clone()))
            }
            ClientEvent::ClipboardFiles { seq, files, folders } => {
                self.announce_files(slot, *seq, files, *folders)
            }
            ClientEvent::FileReceived(file) if file.kind == TransferKind::Image => {
                let image = TempImage(file.path.clone());
                if self.accepts(slot)
                    && let Some(content) = read_image(&image).await
                {
                    self.receive(slot, content, Some(image));
                }
            }
            ClientEvent::ClipboardBatch { batch, files } => {
                self.receive_batch(
                    slot,
                    *batch,
                    files.iter().map(|file| (file.path.clone(), file.size)).collect(),
                );
            }
            _ => {}
        }
    }
}

struct Announcement {
    recipient: Fingerprint,
    seq: u32,
    paths: Vec<PathBuf>,
}

/// The content a host last wrote or sent, and which peers already hold it.
struct Holders {
    digest: [u8; 32],
    peers: HashSet<Fingerprint>,
}

/// Bridges the local watcher and the clipboard peers of a host: the active station and every
/// connected extender.
pub struct HostClip {
    watcher: Watcher,
    latest: Option<Announcement>,
    next_seq: u32,
    sending: Vec<Job>,
    incoming: PathBuf,
    extenders: HashSet<Fingerprint>,
    holders: Option<Holders>,
}

impl HostClip {
    pub fn new(clipboard: Box<dyn OsClipboard>, incoming: PathBuf) -> std::io::Result<Self> {
        Ok(Self {
            watcher: Watcher::start(clipboard)?,
            latest: None,
            next_seq: 0,
            sending: Vec::new(),
            incoming,
            extenders: HashSet::new(),
            holders: None,
        })
    }

    /// Wait for one local clipboard change. Pass the result to `local_change` once selected.
    pub async fn next_local(&mut self) -> Option<Option<ClipContent>> {
        self.watcher.changed().await
    }

    fn is_peer(&self, host: &Host, client: &Fingerprint) -> bool {
        host.active_client() == Some(*client) || self.extenders.contains(client)
    }

    /// The active station and the connected extenders, each once.
    fn peers(&self, host: &Host) -> Vec<Fingerprint> {
        let connected = host.connected_clients();
        let active = host.active_client();
        let mut peers: Vec<_> = active.into_iter().collect();
        peers.extend(self.extenders.iter().filter(|fp| connected.contains(fp) && Some(**fp) != active));
        peers
    }

    /// Record `content` as what the host clipboard now holds, known to `source` (none: local).
    fn hold(&mut self, content: &ClipContent, source: Option<Fingerprint>) {
        let digest = content.digest();
        if self.holders.as_ref().is_none_or(|holders| holders.digest != digest) {
            self.holders = Some(Holders { digest, peers: HashSet::new() });
        }
        if let (Some(holders), Some(source)) = (&mut self.holders, source) {
            holders.peers.insert(source);
        }
    }

    /// Send text or an image to every peer except `skip` and those that already hold it.
    fn fan_out(&mut self, host: &Arc<Host>, content: &ClipContent, skip: Option<Fingerprint>) {
        let active = host.active_client();
        for peer in self.peers(host) {
            let holders = self.holders.as_mut().expect("content was recorded");
            if Some(peer) == skip || !holders.peers.insert(peer) {
                continue;
            }
            match content {
                ClipContent::Text(text) => {
                    let _ = host.send_clipboard_text(&peer, text);
                }
                ClipContent::Image(png) => {
                    let (host, png) = (host.clone(), png.clone());
                    self.sending.push(Job::spawn(async move {
                        // The active station may have changed since the copy.
                        if (active == Some(peer) && host.active_client() != Some(peer))
                            || host.send_file(&peer, image(png)).await.is_err()
                        {
                            tracing::debug!("clipboard image send failed");
                        }
                    }));
                }
                ClipContent::Files(_) => {}
            }
        }
    }

    pub async fn local_change(&mut self, host: &Arc<Host>, content: Option<ClipContent>) {
        self.latest = None;
        self.sending.clear();
        self.holders = None;
        if !self.watcher.current() {
            return;
        }
        match content {
            Some(content @ (ClipContent::Text(_) | ClipContent::Image(_))) => {
                self.hold(&content, None);
                self.fan_out(host, &content, None);
            }
            Some(ClipContent::Files(paths)) => {
                let Some(client) = host.active_client() else { return };
                let Some(inspected) = inspect_paths(paths).await else { return };
                if !self.watcher.current() || host.active_client() != Some(client) {
                    return;
                }
                let (files, paths): (Vec<_>, Vec<_>) = inspected
                    .files
                    .into_iter()
                    .filter_map(|(path, size)| {
                        let name = sanitize_name(&path.file_name()?.to_string_lossy())?;
                        Some((FileEntry { name, size }, path))
                    })
                    .unzip();
                self.next_seq = self.next_seq.wrapping_add(1);
                let seq = self.next_seq;
                if host.send_clipboard_files(&client, seq, files, inspected.folders) {
                    self.latest = Some(Announcement { recipient: client, seq, paths });
                }
            }
            None => {}
        }
    }

    pub async fn handle_event(&mut self, host: &Arc<Host>, event: &HostEvent) {
        match event {
            HostEvent::ClientConnected { client, role, .. } => {
                if *role == Role::Extender {
                    self.extenders.insert(*client);
                } else {
                    self.extenders.remove(client);
                }
                // A connection that replaced an older one has not seen what the old one held.
                if let Some(holders) = &mut self.holders {
                    holders.peers.remove(client);
                }
            }
            HostEvent::ClipboardText { client, text, .. } => {
                self.receive(host, client, ClipContent::Text(text.clone()), None);
            }
            HostEvent::FileReceived { client, file } if file.kind == TransferKind::Image => {
                let image = TempImage(file.path.clone());
                if self.is_peer(host, client)
                    && let Some(content) = read_image(&image).await
                {
                    self.receive(host, client, content, Some(image));
                }
            }
            HostEvent::ClipboardBatch { client, files, .. } => {
                if host.active_client() == Some(*client) && self.watcher.current() {
                    self.latest = None;
                    self.sending.clear();
                    self.holders = None;
                    self.watcher.queue_write(
                        ClipContent::Files(files.iter().map(|f| f.path.clone()).collect()),
                        None,
                    );
                    super::prune_batches(&self.incoming);
                }
            }
            HostEvent::ClipboardFetch { client, seq } => {
                let Some(offer) = &self.latest else { return };
                if offer.recipient != *client
                    || offer.seq != *seq
                    || !self.watcher.current()
                    || self.sending.iter().any(|job| !job.0.is_finished())
                {
                    return;
                }
                let (host, client, seq, paths) = (host.clone(), *client, *seq, offer.paths.clone());
                let refresh = self.watcher.refresh();
                let expected = self.watcher.seen_revision;
                self.sending.push(Job::spawn(async move {
                    if refresh.await.ok().flatten() != Some(expected) {
                        return;
                    }
                    if host.send_clipboard_batch(&client, seq, paths).await.is_err() {
                        tracing::debug!("clipboard fetch refused or interrupted");
                    }
                }));
            }
            HostEvent::ClientDisconnected { client } => {
                self.extenders.remove(client);
                if let Some(holders) = &mut self.holders {
                    holders.peers.remove(client);
                }
                if self.latest.as_ref().is_some_and(|a| a.recipient == *client) {
                    self.latest = None;
                    self.sending.clear();
                }
            }
            _ => {}
        }
    }

    /// Text or an image from a peer: onto the host clipboard, and on to the other peers.
    fn receive(
        &mut self,
        host: &Arc<Host>,
        client: &Fingerprint,
        content: ClipContent,
        image: Option<TempImage>,
    ) {
        if !self.is_peer(host, client) || !self.watcher.current() {
            return;
        }
        let known = self.holders.as_ref().is_some_and(|holders| holders.digest == content.digest());
        self.hold(&content, Some(*client));
        // What the host clipboard already holds is not written again, and what is being sent
        // to the other peers keeps going.
        if !known {
            self.latest = None;
            self.sending.clear();
            let replaces_batches = !matches!(content, ClipContent::Text(_));
            self.watcher.queue_write(content.clone(), image);
            if replaces_batches {
                super::prune_batches(&self.incoming);
            }
        }
        self.fan_out(host, &content, Some(*client));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ec_core::host::HostConfig;
    use ec_core::identity::Identity;
    use ec_core::trust::TrustStore;

    use super::*;
    use crate::{Result, Snapshot};

    struct Idle;

    impl OsClipboard for Idle {
        fn change_count(&mut self) -> Result<u64> {
            Ok(0)
        }

        fn read(&mut self) -> Result<Option<Snapshot>> {
            Ok(None)
        }

        fn write(&mut self, _content: &ClipContent) -> Result<u64> {
            Ok(0)
        }
    }

    #[tokio::test]
    async fn a_copy_the_host_already_holds_leaves_uploads_to_other_peers_running() {
        let incoming = tempfile::tempdir().unwrap();
        let config = HostConfig::synthetic(Vec::new(), incoming.path().to_owned());
        let (host, _events) = Host::start(
            config,
            Identity::generate("host").unwrap(),
            TrustStore::new(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let host = Arc::new(host);
        let mut clip = HostClip::new(Box::new(Idle), incoming.path().to_owned()).unwrap();
        // The watcher's first look at the empty clipboard is a change; take it in.
        assert!(clip.next_local().await.is_some());
        let first = Identity::generate("first").unwrap().fingerprint;
        let second = Identity::generate("second").unwrap().fingerprint;
        for client in [first, second] {
            let event = HostEvent::ClientConnected {
                client,
                name: "peer".into(),
                role: Role::Extender,
                software: String::new(),
            };
            clip.handle_event(&host, &event).await;
        }
        let text = |client| HostEvent::ClipboardText { client, text: "same".into(), latency_us: 0 };
        clip.handle_event(&host, &text(first)).await;

        // An upload of that content to a third peer is still running when the second peer
        // reports the same copy.
        clip.sending.push(Job::spawn(std::future::pending()));
        clip.handle_event(&host, &text(second)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            clip.sending.first().is_some_and(|job| !job.0.is_finished()),
            "the upload to another peer was aborted"
        );
    }
}
