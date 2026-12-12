//! One QUIC client per configured host, their events funnelled to the UI thread.
//!
//! Media events reach the UI only while their host is the selected one (the epoch carries
//! the selection), control events always do, and selected audio goes directly to the audio worker.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use ec_clipboard::sync::ClipboardHub;
use ec_core::Role;
use ec_core::client::{Client, ClientConfig, ClientEvent};
use ec_core::identity::Identity;
use ec_core::proto::input::Input;
use ec_core::proto::msg::{
    Codec, CursorMode, DeviceInfo, DisplayInfo, DisplaySide, Setup, SetupAction, Side, Subscribe,
    SubscribeResult, VideoLimits,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::audio_worker::AudioIngest;
use crate::config::{Config, Host};
use crate::extender;
use crate::own_host;

/// How soon a cursor state that did not fit the event queue is offered again.
const CURSOR_RETRY: Duration = Duration::from_millis(8);

/// Wakes the UI thread from a network task.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// A locally opened extra screen. A remote assignment can change its source, never open it.
pub const EXTEND_SLOT: u8 = 0;

/// Distinguish an unanswered connection from a connected host with no frames.
/// A retired extra-screen link can still have a refusal for this particular host.
pub(crate) fn no_picture_reason(
    network: Option<&Network>,
    config: &Config,
    slot: u8,
    extender_refused: Option<ec_core::proto::Fingerprint>,
    name: &str,
) -> String {
    let link = network.and_then(|n| n.links.get(&slot));
    let status = link.map(|l| l.health.status(l.connected)).unwrap_or_default();
    let extender = slot == EXTEND_SLOT;
    let refused = extender
        && network
            .and_then(|n| n.extending)
            .and_then(|s| config.hosts.get(&s))
            .is_some_and(|h| Some(h.fingerprint) == extender_refused);
    switch_failure(name, status, extender, refused)
}

fn switch_failure(
    name: &str,
    status: crate::control_api::HostStatus,
    extender: bool,
    refused: bool,
) -> String {
    use crate::control_api::{HostStatus, refusal_text};
    if refused || status == HostStatus::Refused {
        return refusal_text(extender).to_owned();
    }
    if status == HostStatus::Online {
        return format!(
            "Connected to {name}, but no picture arrived. Check screen sharing on that computer."
        );
    }
    format!("Couldn’t reach {name}. Check that sharing is on and the saved address is current.")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtraMode {
    Extend { place: u8, side: Side },
    Mirror,
}

impl ExtraMode {
    fn choose(self, displays: &[DisplayInfo], main: u8, refused: &[u8]) -> Option<u8> {
        match self {
            Self::Extend { place, .. } => extender::preferred_virtual(displays, refused, place),
            Self::Mirror => displays.iter().find(|d| d.id == main && !d.is_virtual).map(|d| d.id),
        }
    }

    fn subscription(self, display_id: u8) -> Subscribe {
        Subscribe {
            display_id,
            codec: Codec::Hevc,
            max_fps: 60,
            fec_percent: 20,
            mirror: self == Self::Mirror,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Extra {
    pub id: Arc<Identity>,
    pub mode: ExtraMode,
    pub view_only: bool,
}

pub(crate) enum ExtraChange {
    Desktop,
    Keep,
    Replace { slot: u8, extra: Extra },
}

pub struct Link {
    pub client: Client,
    pub display_id: u8,
    /// Displays advertised by the host. A mirror needs the configured main display,
    /// while an extension needs a virtual display at its preferred place.
    pub displays: Vec<DisplayInfo>,
    /// Whether this link currently has an open session with its host.
    pub connected: bool,
    /// Its failed attempts and refusals, for the menus' host rows.
    pub health: crate::control_api::LinkHealth,
    /// The device names in the host's latest `Devices` list while connected: the devices a
    /// setup sent through this link reaches.
    pub devices: Vec<String>,
}

pub struct Queued {
    pub slot: u8,
    /// Which client of `slot` sent this: 0 for a configured host, the extender's generation
    /// for [`EXTEND_SLOT`] (see [`Network::accept`]).
    pub generation: u64,
    pub epoch: Option<u64>,
    pub event: ClientEvent,
}

pub struct Network {
    pub links: BTreeMap<u8, Link>,
    events: mpsc::Receiver<Queued>,
    pub epoch: Arc<AtomicU64>,
    local: u8,
    tx: mpsc::Sender<Queued>,
    wake: Wake,
    audio: AudioIngest,
    /// Cleared immediately when this `Network` stops or drops so retired forwarders can never
    /// deliver buffered audio under a replacement `Network`'s selection epoch.
    alive: Arc<AtomicBool>,
    incoming: std::path::PathBuf,
    /// The configured host the extender view shows, while it exists.
    pub extending: Option<u8>,
    pub(crate) extra: Option<Extra>,
    /// The local user successfully opened a screen with the separate extender identity.
    /// Keep that consent across changes until they leave the extra screen.
    extra_confirmed: bool,
    /// Last accepted assignment for this device while its first subscription is pending.
    /// Retiring the client also retires this intent, even if a later client uses the same slot.
    pending_extra: Option<Setup>,
    /// Virtual displays already in use, excluded while retrying the current assignment.
    extend_refused: Vec<u8>,
    /// The generation of the extender client that is running now (0: none). A retry stops
    /// the old client asynchronously and starts the next one on the same slot, so events of
    /// an old client can still be queued; they carry an older generation.
    extend_generation: u64,
    /// The last generation handed out; only grows.
    last_generation: u64,
    /// While the host of this machine has not been found: the task that looks for it and
    /// where it sends the address (see [`own_host`]).
    own_watch: Option<(tokio::task::JoinHandle<()>, std_mpsc::Receiver<SocketAddr>)>,
    id: Arc<Identity>,
    device: DeviceInfo,
}

impl Network {
    /// Starts the clients. Call inside the runtime. `screen` is this station's screen in
    /// pixels, for the `screen` resolution setting.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: &Config,
        id: Arc<Identity>,
        dir: &Path,
        screen: (u16, u16),
        device: DeviceInfo,
        wake: Wake,
        epoch: Arc<AtomicU64>,
        audio: AudioIngest,
    ) -> Self {
        let local = config.local_slot;
        let old = epoch.load(Ordering::Relaxed);
        epoch.store((old & !255).wrapping_add(256) | u64::from(local), Ordering::SeqCst);
        let alive = Arc::new(AtomicBool::new(true));
        let (tx, events) = mpsc::channel(crate::station::EVENT_QUEUE);
        let mut links = BTreeMap::new();
        for Host { slot, address, fingerprint, display_id, .. } in config.hosts.values() {
            let cfg = ClientConfig {
                role: Role::Station,
                host_addr: *address,
                host_fingerprint: *fingerprint,
                subscribe: vec![Subscribe {
                    display_id: *display_id,
                    codec: Codec::Hevc,
                    max_fps: 144,
                    fec_percent: 20,
                    mirror: false,
                }],
                activate: false,
                incoming_dir: dir.join("incoming"),
                reconnect: true,
                device: Some(device.clone()),
            };
            // The station draws the host's cursor itself: ask for it before the first subscription.
            let wants = [CursorMode { display_id: *display_id, client_side: true }];
            let (client, rx) =
                Client::start_with_wants(id.clone(), cfg, [config.video.limits(*display_id, screen)], wants);
            let slot = *slot;
            links.insert(
                slot,
                Link {
                    client,
                    display_id: *display_id,
                    displays: Vec::new(),
                    connected: false,
                    health: Default::default(),
                    devices: Vec::new(),
                },
            );
            tokio::spawn(forward(
                slot,
                0,
                rx,
                tx.clone(),
                epoch.clone(),
                wake.clone(),
                audio.clone(),
                alive.clone(),
            ));
        }
        let own_watch = own_host::wanted(config, id.fingerprint).then(|| {
            let (found, rx) = std_mpsc::channel();
            let (dir, wake) = (dir.to_owned(), wake.clone());
            let task = tokio::spawn(async move {
                loop {
                    if let Some(addr) = own_host::read_address(&dir) {
                        if found.send(addr).is_ok() {
                            wake();
                        }
                        return;
                    }
                    tokio::time::sleep(own_host::POLL).await;
                }
            });
            (task, rx)
        });
        Self {
            links,
            events,
            epoch,
            local,
            tx,
            wake,
            audio,
            alive,
            incoming: dir.join("incoming"),
            extending: None,
            extra: None,
            extra_confirmed: false,
            pending_extra: None,
            extend_refused: Vec::new(),
            extend_generation: 0,
            last_generation: 0,
            own_watch,
            id,
            device,
        }
    }

    /// Starts the control link to this machine's host once that host has said where it
    /// listens. Call inside the runtime, on every turn of the loop. The link then stays (and
    /// reconnects) until the station stops; a host that moves is found on the next start.
    pub fn poll_own_host(&mut self) {
        let Some((_, found)) = &self.own_watch else { return };
        let Ok(addr) = found.try_recv() else { return };
        self.own_watch = None;
        let cfg = own_host::client_config(addr, self.id.fingerprint, &self.incoming, self.device.clone());
        let (client, rx) = Client::start(self.id.clone(), cfg);
        eprintln!("Station: control link to this machine's host at {addr}");
        self.links.insert(
            own_host::OWN_SLOT,
            Link {
                client,
                display_id: 0,
                displays: Vec::new(),
                connected: false,
                health: Default::default(),
                devices: Vec::new(),
            },
        );
        let (tx, epoch, wake, audio, alive) =
            (self.tx.clone(), self.epoch.clone(), self.wake.clone(), self.audio.clone(), self.alive.clone());
        tokio::spawn(forward(own_host::OWN_SLOT, 0, rx, tx, epoch, wake, audio, alive));
    }

    /// The devices the connected hosts list: those a setup sent now reaches.
    pub fn reached_devices(&self) -> impl Iterator<Item = &str> {
        self.links
            .iter()
            .filter(|(slot, link)| **slot != EXTEND_SLOT && link.connected)
            .flat_map(|(_, link)| link.devices.iter().map(String::as_str))
    }

    /// Called only after the receiver accepts a fresh, valid setup. Follow host changes
    /// even if the saved arrangement is unchanged (it records Follow, not the current host).
    pub(crate) fn extra_change(
        &mut self,
        selected: Option<u8>,
        config: &Config,
        setup: &Setup,
    ) -> Result<Option<ExtraChange>, String> {
        let (Some(slot), Some(extra)) = (self.extending, &self.extra) else { return Ok(None) };
        if selected != Some(EXTEND_SLOT) || self.extend_generation == 0 || self.device.name.is_empty() {
            return Ok(None);
        }
        let Some(assignment) = setup.assignments.iter().find(|a| a.device == self.device.name) else {
            return Ok(None);
        };
        // A newer assignment for us supersedes a queued one. Off cancels immediately.
        self.pending_extra = None;
        let (fingerprint, mode) = match assignment.action {
            SetupAction::Desktop => return Ok(Some(ExtraChange::Desktop)),
            // A request for full control can never be accepted on behalf of this user.
            SetupAction::View { .. } => return Ok(None),
            _ if !self.extra_confirmed => {
                self.pending_extra = Some(setup.clone());
                return Ok(None);
            }
            SetupAction::Mirror { host, .. } => (host, ExtraMode::Mirror),
            SetupAction::Extend { host, place, side, .. } => {
                let saved = config.screens.get(&self.device.name).copied().unwrap_or_default();
                (
                    host,
                    ExtraMode::Extend {
                        place: place.max(crate::setups::FIRST_PLACE),
                        side: side.unwrap_or(saved.side),
                    },
                )
            }
        };
        let target = crate::control_api::host_slot_by_fingerprint(config, fingerprint)
            .ok_or("Pair this computer before using it as a screen source.")?;
        if slot == target && mode == extra.mode {
            return Ok(Some(ExtraChange::Keep));
        }
        // Repositioning the same locally opened extension keeps its existing input
        // permissions. A new source or mirror is always view-only, including on return.
        let reposition =
            slot == target && matches!(mode, ExtraMode::Extend { .. }) && self.interactive(EXTEND_SLOT);
        Ok(Some(ExtraChange::Replace {
            slot: target,
            extra: Extra { id: extra.id.clone(), mode, view_only: !reposition },
        }))
    }

    /// The setup was already accepted and saved. Only its local effect remains.
    pub(crate) fn take_pending_extra(&mut self) -> Option<Setup> {
        if !self.extra_confirmed {
            return None;
        }
        self.pending_extra.take()
    }

    pub(crate) fn extra_display(&self, host: &Host, mode: ExtraMode) -> Result<u8, String> {
        let link = self
            .links
            .get(&host.slot)
            .filter(|l| l.connected)
            .ok_or_else(|| format!("{} is not connected.", host.name))?;
        mode.choose(&link.displays, host.display_id, &[]).ok_or_else(|| match mode {
            ExtraMode::Extend { .. } => format!("{} offers no extra display.", host.name),
            ExtraMode::Mirror => format!("{} offers no main display to mirror.", host.name),
        })
    }

    /// Keep a working screen if this host is already known to be unavailable.
    pub(crate) fn follow_display(
        &mut self,
        host: &Host,
        mode: ExtraMode,
        refused: Option<ec_core::proto::Fingerprint>,
    ) -> Result<u8, String> {
        if refused == Some(host.fingerprint) {
            return Err(crate::control_api::refusal_text(true).to_owned());
        }
        let display = self.extra_display(host, mode)?;
        self.extend_refused.clear();
        Ok(display)
    }

    /// The extra screen uses its own identity, never activates the host and never
    /// falls back from mirroring to owning a physical display.
    pub(crate) fn start_extender(
        &mut self,
        extra: Extra,
        host: &Host,
        display: u8,
        screen: (u16, u16),
        clipboard: Option<&ClipboardHub<u8>>,
    ) {
        if let Some(old) = self.take_extender_link() {
            tokio::spawn(old.stop());
        }
        eprintln!("Extra screen {:?} on {} display {display}", extra.mode, host.name);
        let cfg = ClientConfig {
            role: Role::Extender,
            host_addr: host.address,
            host_fingerprint: host.fingerprint,
            subscribe: vec![extra.mode.subscription(display)],
            activate: false,
            incoming_dir: self.incoming.clone(),
            reconnect: true,
            device: Some(self.device.clone()),
        };
        let limits =
            VideoLimits { display_id: display, max_width: screen.0, max_height: screen.1, max_kbps: 0 };
        let side = match extra.mode {
            ExtraMode::Extend { side, .. } => Some(DisplaySide { display_id: display, side }),
            ExtraMode::Mirror => None,
        };
        let (client, rx) = Client::start_with_sides(extra.id.clone(), cfg, [limits], side);
        self.extra = Some(extra);
        self.links.insert(
            EXTEND_SLOT,
            Link {
                client,
                display_id: display,
                displays: Vec::new(),
                connected: false,
                health: Default::default(),
                devices: Vec::new(),
            },
        );
        self.extending = Some(host.slot);
        if let Some(hub) = clipboard {
            if self.interactive(EXTEND_SLOT) {
                let link = &self.links[&EXTEND_SLOT];
                hub.set_peer(EXTEND_SLOT, link.client.clipboard_sender(), Some(Some(host.slot)));
            } else {
                hub.remove_peer(EXTEND_SLOT);
            }
        }
        let generation = self.next_generation();
        tokio::spawn(forward(
            EXTEND_SLOT,
            generation,
            rx,
            self.tx.clone(),
            self.epoch.clone(),
            self.wake.clone(),
            self.audio.clone(),
            self.alive.clone(),
        ));
    }

    /// Sends `setup` through every connected host: the configured ones and this machine's.
    pub fn send_setup(&self, setup: &Setup) {
        for (&slot, link) in &self.links {
            if slot != EXTEND_SLOT && link.connected {
                link.client.send_setup(setup.clone());
            }
        }
    }

    /// A new generation for the extender client about to start; it becomes the running one.
    fn next_generation(&mut self) -> u64 {
        self.last_generation += 1;
        self.extend_generation = self.last_generation;
        self.extend_generation
    }

    /// Whether the station should handle `queued`. False for an event of the extender slot
    /// from a client that is not the running one (stopped by a retry or by leaving the view):
    /// it must not touch the new view. A successful subscribe of the running extender clears
    /// the refused displays, so a display refused once is not excluded for good.
    pub fn accept(&mut self, queued: &Queued) -> bool {
        if queued.slot != EXTEND_SLOT {
            return true;
        }
        if queued.generation == 0 || queued.generation != self.extend_generation {
            return false;
        }
        match &queued.event {
            ClientEvent::Subscribed(SubscribeResult::Ok { display_id }) => {
                if self.links.get(&EXTEND_SLOT).is_some_and(|link| link.display_id != *display_id) {
                    return false;
                }
                self.extend_refused.clear();
                self.extra_confirmed = true;
            }
            ClientEvent::Subscribed(SubscribeResult::Refused { .. }) | ClientEvent::Disconnected { .. } => {
                self.pending_extra = None;
            }
            _ => {}
        }
        true
    }

    /// Ends the extender view; the host removes the virtual display when it is gone. Returns
    /// the client to stop on the runtime.
    pub fn stop_extender(&mut self) -> Option<Client> {
        self.extending = None;
        self.extra = None;
        self.extra_confirmed = false;
        self.extend_refused.clear();
        self.take_extender_link()
    }

    /// The extender's client, taken out of the links; the view itself goes on.
    pub fn take_extender_link(&mut self) -> Option<Client> {
        self.extend_generation = 0;
        self.pending_extra = None;
        self.links.remove(&EXTEND_SLOT).map(|link| link.client)
    }

    /// The host refused the extender's display `taken` because another device streams it:
    /// the next virtual display the host advertised that was not refused yet.
    pub fn next_extender_display(&mut self, taken: u8) -> Option<u8> {
        let mode = self.extra.as_ref()?.mode;
        if mode == ExtraMode::Mirror {
            return None;
        }
        if !self.extend_refused.contains(&taken) {
            self.extend_refused.push(taken);
        }
        let host = self.extending?;
        mode.choose(&self.links.get(&host)?.displays, 0, &self.extend_refused)
    }

    /// Media from `slot` only (or from nobody for `None`) reaches the UI from now on.
    pub fn select(&self, slot: Option<u8>) {
        let old = self.epoch.load(Ordering::Relaxed);
        let new = (old & !255).wrapping_add(256) | u64::from(slot.unwrap_or(self.local));
        self.epoch.store(new, Ordering::SeqCst);
    }

    pub fn current(&self, epoch: Option<u64>) -> bool {
        epoch == Some(self.epoch.load(Ordering::Acquire))
    }

    pub fn receive(&mut self) -> Option<Queued> {
        self.events.try_recv().ok()
    }

    /// Followed screens carry video only, even after a display retry or reconnect.
    pub(crate) fn interactive(&self, slot: u8) -> bool {
        slot != EXTEND_SLOT
            || self.extra.as_ref().is_some_and(|extra| !extra.view_only && extra.mode != ExtraMode::Mirror)
    }

    pub fn send(&self, slot: u8, input: Input) {
        if self.interactive(slot)
            && let Some(link) = self.links.get(&slot)
        {
            link.client.send_input(link.display_id, input);
        }
    }

    pub async fn stop(mut self) {
        self.alive.store(false, Ordering::SeqCst);
        self.events.close();
        if let Some((task, _)) = self.own_watch.take() {
            task.abort();
        }
        let mut tasks = tokio::task::JoinSet::new();
        for link in std::mem::take(&mut self.links).into_values() {
            tasks.spawn(link.client.stop());
        }
        while tasks.join_next().await.is_some() {}
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward(
    slot: u8,
    generation: u64,
    mut rx: mpsc::UnboundedReceiver<ClientEvent>,
    tx: mpsc::Sender<Queued>,
    epoch: Arc<AtomicU64>,
    wake: Wake,
    audio: AudioIngest,
    alive: Arc<AtomicBool>,
) {
    // The newest cursor state that did not fit the queue, offered again at every event and
    // at the latest after CURSOR_RETRY, so a last state (the host's cursor went away) is not
    // lost when the queue is busy with frames.
    let mut held: Option<Queued> = None;
    let mut retry_at = tokio::time::Instant::now();
    // Control events waiting for room in the bounded UI channel so a full UI queue never
    // blocks this forwarder from delivering selected audio directly to the audio worker.
    let mut pending_ctl: VecDeque<Queued> = VecDeque::new();
    loop {
        if !alive.load(Ordering::SeqCst) || tx.is_closed() {
            break;
        }
        while let Some(queued) = pending_ctl.pop_front() {
            match tx.try_send(queued) {
                Ok(()) => wake(),
                Err(TrySendError::Full(queued)) => {
                    pending_ctl.push_front(queued);
                    break;
                }
                Err(TrySendError::Closed(_)) => return,
            }
        }
        if pending_ctl.is_empty()
            && let Some(queued) = held.take()
            && queued.epoch == Some(epoch.load(Ordering::Acquire))
        {
            match tx.try_send(queued) {
                Ok(()) => wake(),
                Err(TrySendError::Full(queued)) => {
                    if retry_at <= tokio::time::Instant::now() {
                        retry_at = tokio::time::Instant::now() + CURSOR_RETRY;
                    }
                    held = Some(queued);
                }
                Err(TrySendError::Closed(_)) => break,
            }
        }
        let event = if !pending_ctl.is_empty() {
            tokio::select! {
                event = rx.recv() => event,
                permit = tx.reserve() => match permit {
                    Ok(permit) => {
                        if let Some(queued) = pending_ctl.pop_front() {
                            permit.send(queued);
                            wake();
                        }
                        continue;
                    }
                    Err(_) => break,
                },
            }
        } else if held.is_some() {
            tokio::select! {
                event = rx.recv() => event,
                () = tokio::time::sleep_until(retry_at) => {
                    retry_at = tokio::time::Instant::now() + CURSOR_RETRY;
                    continue;
                }
            }
        } else {
            rx.recv().await
        };
        let Some(event) = event else {
            while let Some(queued) = pending_ctl.pop_front() {
                if !alive.load(Ordering::SeqCst) || tx.send(queued).await.is_err() {
                    break;
                }
                wake();
            }
            break;
        };
        if !alive.load(Ordering::SeqCst) || tx.is_closed() {
            break;
        }
        match event {
            // Audio bypasses the bounded UI/video event queue and goes directly to the
            // dedicated audio worker gated on the current selection epoch, so VA-API or
            // SDL stalls can never starve or drop audio. Reading `epoch` before verifying
            // `alive` with SeqCst closes the retirement TOCTOU window completely.
            ClientEvent::Audio { index, data, .. } => {
                let selection = epoch.load(Ordering::SeqCst);
                if !alive.load(Ordering::SeqCst) || tx.is_closed() {
                    break;
                }
                if selection as u8 == slot && slot != EXTEND_SLOT && slot != own_host::OWN_SLOT {
                    audio.push_for_selection(selection, index, data);
                }
            }
            ClientEvent::Frame { .. } | ClientEvent::FramesLost { .. } => {
                if pending_ctl.is_empty() {
                    let selection = epoch.load(Ordering::Acquire);
                    if selection as u8 == slot
                        && tx.try_send(Queued { slot, generation, epoch: Some(selection), event }).is_ok()
                    {
                        wake();
                    }
                }
            }
            // A cursor state replaces the one before it and belongs to the selected stream,
            // like a frame; it never waits behind a full queue.
            ClientEvent::CursorState { .. } => {
                held = None;
                let selection = epoch.load(Ordering::Acquire);
                if selection as u8 == slot {
                    let queued = Queued { slot, generation, epoch: Some(selection), event };
                    if !pending_ctl.is_empty() {
                        retry_at = tokio::time::Instant::now() + CURSOR_RETRY;
                        held = Some(queued);
                    } else {
                        match tx.try_send(queued) {
                            Ok(()) => wake(),
                            Err(TrySendError::Full(queued)) => {
                                retry_at = tokio::time::Instant::now() + CURSOR_RETRY;
                                held = Some(queued);
                            }
                            Err(TrySendError::Closed(_)) => break,
                        }
                    }
                }
            }
            other => {
                // A state held back belongs to the connection before this event.
                if matches!(
                    other,
                    ClientEvent::Disconnected { .. }
                        | ClientEvent::Connected { .. }
                        | ClientEvent::Subscribed(_)
                ) {
                    held = None;
                }
                let queued = Queued { slot, generation, epoch: None, event: other };
                if pending_ctl.is_empty() {
                    match tx.try_send(queued) {
                        Ok(()) => wake(),
                        Err(TrySendError::Full(queued)) => pending_ctl.push_back(queued),
                        Err(TrySendError::Closed(_)) => break,
                    }
                } else {
                    pending_ctl.push_back(queued);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_errors_separate_connection_capture_and_extra_screen_refusals() {
        use crate::control_api::{HostStatus, refusal_text};
        let (network, config) = rig();
        let reason = |fp| no_picture_reason(Some(&network), &config, EXTEND_SLOT, Some(fp), "one");
        assert_eq!(reason([0x11; 32]), refusal_text(true));
        assert!(reason([0x22; 32]).contains("saved address"));
        assert_eq!(switch_failure("one", HostStatus::Refused, false, false), refusal_text(false));
        assert!(switch_failure("one", HostStatus::Online, false, false).contains("no picture"));
        assert!(switch_failure("one", HostStatus::Connecting, false, false).contains("saved address"));
    }

    fn network() -> Network {
        let (tx, events) = mpsc::channel(1);
        Network {
            links: BTreeMap::new(),
            events,
            epoch: Arc::new(AtomicU64::new(0)),
            local: 0,
            tx,
            wake: Arc::new(|| {}),
            audio: AudioIngest::noop(),
            alive: Arc::new(AtomicBool::new(true)),
            incoming: std::path::PathBuf::new(),
            extending: Some(1),
            extra: None,
            extra_confirmed: false,
            pending_extra: None,
            extend_refused: Vec::new(),
            extend_generation: 0,
            last_generation: 0,
            own_watch: None,
            id: Arc::new(Identity::generate("test").unwrap()),
            device: DeviceInfo { name: "test".into(), os: 0, product: 0, caps: 0, sure: false },
        }
    }

    fn rig() -> (Network, Config) {
        let config = Config::parse(
            &serde_json::json!({
                "local_slot": 4,
                "hosts": [
                    {"slot":1,"name":"one","address":"127.0.0.1:47900","fingerprint":"11".repeat(32)},
                    {"slot":2,"name":"two","address":"127.0.0.1:47901","fingerprint":"22".repeat(32)}
                ],
                "screens":{"test":{"mode":"extend","place":3,"side":"left"}}
            })
            .to_string(),
        )
        .unwrap();
        let mut net = network();
        net.extra = Some(Extra {
            id: Arc::new(Identity::generate("extender").unwrap()),
            mode: ExtraMode::Extend { place: 3, side: Side::Left },
            view_only: false,
        });
        let generation = net.next_generation();
        let ok = ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 17 });
        assert!(net.accept(&event(EXTEND_SLOT, generation, ok)));
        (net, config)
    }

    fn assignment(action: SetupAction) -> Setup {
        Setup {
            issued_ms: 20,
            nonce: 10,
            label: "screen".into(),
            assignments: vec![ec_core::proto::msg::Assignment { device: "test".into(), action }],
        }
    }

    #[test]
    fn only_a_locally_confirmed_extra_screen_can_follow_a_setup() {
        let (mut net, config) = rig();
        let target = Some(EXTEND_SLOT);
        let mut setup = assignment(SetupAction::Mirror { host: [0x22; 32], follow: true });
        for selected in [None, Some(1), Some(2), Some(own_host::OWN_SLOT)] {
            assert!(net.extra_change(selected, &config, &setup).unwrap().is_none());
        }
        let view = assignment(SetupAction::View { host: [0x22; 32] });
        assert!(net.extra_change(target, &config, &view).unwrap().is_none());
        setup.assignments[0].device = "elsewhere".into();
        assert!(net.extra_change(target, &config, &setup).unwrap().is_none());
        setup.assignments[0].device = "test".into();
        net.extra_confirmed = false;
        assert!(net.extra_change(target, &config, &setup).unwrap().is_none());
        let off = assignment(SetupAction::Desktop);
        assert!(matches!(net.extra_change(target, &config, &off), Ok(Some(ExtraChange::Desktop))));
        net.stop_extender();
        assert!(net.extra_change(target, &config, &setup).unwrap().is_none());
        assert!(!net.interactive(EXTEND_SLOT));
    }

    fn subscribed(generation: u64) -> Queued {
        event(EXTEND_SLOT, generation, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 17 }))
    }

    #[test]
    fn first_subscription_applies_only_the_latest_assignment_for_this_screen_once() {
        let (mut net, mut config) = rig();
        net.extra_confirmed = false;
        let active = Some(EXTEND_SLOT);
        let first = assignment(SetupAction::Mirror { host: [0x11; 32], follow: true });
        let latest = Setup {
            issued_ms: 21,
            ..assignment(SetupAction::Extend {
                host: [0x22; 32],
                place: 2,
                side: Some(Side::Right),
                follow: true,
            })
        };
        let mut unrelated = Setup { issued_ms: 22, ..assignment(SetupAction::Desktop) };
        unrelated.assignments[0].device = "elsewhere".into();
        let mut receiver = crate::setups::Receiver::default();
        for setup in [&first, &latest, &unrelated] {
            assert!(receiver.accept(setup));
            crate::setups::update_arrangement(&mut config.screens, setup);
            assert!(net.extra_change(active, &config, setup).unwrap().is_none());
        }
        assert!(!receiver.accept(&first));
        assert!(net.take_pending_extra().is_none());
        assert!(!net.accept(&subscribed(0)));
        assert!(net.take_pending_extra().is_none());
        assert!(net.accept(&subscribed(net.extend_generation)));
        let pending = net.take_pending_extra().unwrap();
        assert_eq!(pending, latest);
        let change = net.extra_change(active, &config, &pending).unwrap();
        let Some(ExtraChange::Replace { slot: 2, extra }) = change else { panic!("did not follow") };
        assert_eq!(extra.mode, ExtraMode::Extend { place: 2, side: Side::Right });
        assert!(extra.view_only);
        assert!(net.accept(&subscribed(net.extend_generation)));
        assert!(net.take_pending_extra().is_none());
    }

    #[test]
    fn failed_cancelled_or_replaced_attempts_never_replay_the_pending_assignment() {
        for reason in ["disconnect", "refused", "off", "view", "stop", "retry"] {
            let (mut net, config) = rig();
            net.extra_confirmed = false;
            let active = Some(EXTEND_SLOT);
            let pending = assignment(SetupAction::Mirror { host: [0x22; 32], follow: true });
            assert!(net.extra_change(active, &config, &pending).unwrap().is_none());
            assert!(net.pending_extra.is_some());
            let generation = net.extend_generation;
            match reason {
                "disconnect" => assert!(net.accept(&event(EXTEND_SLOT, generation, disconnected()))),
                "refused" => {
                    let refused = SubscribeResult::Refused { display_id: 17, reason: "taken".into() };
                    assert!(net.accept(&event(EXTEND_SLOT, generation, ClientEvent::Subscribed(refused))));
                }
                "off" | "view" => {
                    let action = if reason == "off" {
                        SetupAction::Desktop
                    } else {
                        SetupAction::View { host: [0x22; 32] }
                    };
                    net.extra_change(active, &config, &assignment(action)).unwrap();
                }
                "stop" => {
                    net.stop_extender();
                }
                "retry" => {
                    net.take_extender_link();
                }
                _ => unreachable!(),
            }
            assert!(net.pending_extra.is_none(), "{reason}");
            let next = net.next_generation();
            assert!(!net.accept(&subscribed(generation)));
            assert!(net.accept(&subscribed(next)));
            assert!(net.take_pending_extra().is_none(), "{reason}");
        }
    }

    #[test]
    fn moving_a_pending_extension_preserves_but_never_grants_local_input() {
        for view_only in [false, true] {
            let (mut net, config) = rig();
            net.extra_confirmed = false;
            net.extra.as_mut().unwrap().view_only = view_only;
            let active = Some(EXTEND_SLOT);
            let move_screen = assignment(SetupAction::Extend {
                host: [0x11; 32],
                place: 3,
                side: Some(Side::Right),
                follow: true,
            });
            assert!(net.extra_change(active, &config, &move_screen).unwrap().is_none());
            assert!(net.accept(&subscribed(net.extend_generation)));
            let pending = net.take_pending_extra().unwrap();
            let change = net.extra_change(active, &config, &pending).unwrap();
            let Some(ExtraChange::Replace { slot: 1, extra }) = change else { panic!("did not move") };
            assert_eq!(extra.mode, ExtraMode::Extend { place: 3, side: Side::Right });
            assert_eq!(extra.view_only, view_only);
        }
    }

    #[test]
    fn follow_changes_host_even_if_the_arrangement_is_identical() {
        let (mut net, config) = rig();
        let setup = assignment(SetupAction::Extend { host: [0x22; 32], place: 3, side: None, follow: true });
        let mut receiver = crate::setups::Receiver::default();
        assert!(receiver.accept(&setup));
        let mut saved = config.screens.clone();
        crate::setups::update_arrangement(&mut saved, &setup);
        assert_eq!(saved, config.screens);
        let change = net.extra_change(Some(EXTEND_SLOT), &config, &setup).unwrap();
        let Some(ExtraChange::Replace { slot, extra }) = change else { panic!("did not follow") };
        assert_eq!(slot, 2);
        assert_eq!(extra.mode, ExtraMode::Extend { place: 3, side: Side::Left });
        assert!(Arc::ptr_eq(&extra.id, &net.extra.as_ref().unwrap().id));
        assert!(!Arc::ptr_eq(&extra.id, &net.id));
        assert!(extra.view_only);
        net.extra = Some(extra);
        net.extending = Some(slot);
        assert!(!net.interactive(EXTEND_SLOT));
        assert!(net.interactive(1));
        assert!(matches!(net.extra_change(Some(EXTEND_SLOT), &config, &setup), Ok(Some(ExtraChange::Keep))));
        assert!(!receiver.accept(&setup));
        assert!(!receiver.accept(&Setup { issued_ms: 19, ..assignment(SetupAction::Desktop) }));
    }

    #[test]
    fn mirror_never_requests_ownership_or_retries_as_an_extender() {
        let (mut net, config) = rig();
        let setup = assignment(SetupAction::Mirror { host: [0x11; 32], follow: false });
        let change = net.extra_change(Some(EXTEND_SLOT), &config, &setup).unwrap();
        let Some(ExtraChange::Replace { slot: 1, extra }) = change else { panic!("did not mirror") };
        assert_eq!(extra.mode, ExtraMode::Mirror);
        assert!(extra.mode.subscription(0).mirror);
        assert!(extra.view_only);
        net.extra = Some(extra);
        assert!(!net.interactive(EXTEND_SLOT));
        assert_eq!(net.next_extender_display(0), None);
        assert!(net.extend_refused.is_empty());
    }

    #[test]
    fn a_new_side_or_place_replaces_the_view_but_unpaired_and_offline_sources_fail() {
        let (mut net, config) = rig();
        for (place, side) in [(2, Side::Left), (3, Side::Right)] {
            let setup =
                assignment(SetupAction::Extend { host: [0x11; 32], place, side: Some(side), follow: false });
            let change = net.extra_change(Some(EXTEND_SLOT), &config, &setup).unwrap();
            let Some(ExtraChange::Replace { slot: 1, extra }) = change else { panic!("did not move") };
            assert_eq!(extra.mode, ExtraMode::Extend { place, side });
            assert!(!extra.mode.subscription(16).mirror);
            assert!(!extra.view_only);
        }
        let unknown = assignment(SetupAction::Mirror { host: [0x33; 32], follow: true });
        assert!(net.extra_change(Some(EXTEND_SLOT), &config, &unknown).is_err());
        let host = &config.hosts[&2];
        net.extend_refused.push(17);
        assert!(net.follow_display(host, ExtraMode::Mirror, None).is_err());
        assert_eq!(
            net.follow_display(host, ExtraMode::Mirror, Some(host.fingerprint)).unwrap_err(),
            crate::control_api::refusal_text(true)
        );
        // A failed preflight doesn't retire the current session or its pending retry.
        assert_eq!(net.extending, Some(1));
        assert_eq!(net.extend_refused, [17]);
        assert!(net.extra_confirmed);
    }

    #[test]
    fn mirrors_require_the_configured_physical_screen_and_extenders_prefer_their_place() {
        let display = |id, is_virtual| DisplayInfo {
            id,
            name: format!("d{id}"),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            is_virtual,
        };
        let displays = [display(4, false), display(16, true), display(17, true), display(18, true)];
        let extend = ExtraMode::Extend { place: 3, side: Side::Left };
        assert_eq!(extend.choose(&displays, 4, &[]), Some(17));
        assert_eq!(extend.choose(&displays, 4, &[17]), Some(18));
        assert_eq!(extend.choose(&displays, 4, &[17, 18]), Some(16));
        assert_eq!(extend.choose(&displays, 4, &[17, 18, 16]), None);
        assert_eq!(ExtraMode::Mirror.choose(&displays, 4, &[]), Some(4));
        assert_eq!(ExtraMode::Mirror.choose(&displays, 0, &[]), None);
        assert_eq!(ExtraMode::Mirror.choose(&displays, 16, &[]), None);
    }

    fn event(slot: u8, generation: u64, event: ClientEvent) -> Queued {
        Queued { slot, generation, epoch: None, event }
    }

    fn disconnected() -> ClientEvent {
        ClientEvent::Disconnected { reason: "gone".into() }
    }

    #[test]
    fn events_of_a_replaced_extender_client_are_ignored() {
        let mut net = network();
        let old = net.next_generation();
        // A retry: the old client is taken out and the next one starts on the same slot.
        net.take_extender_link();
        let new = net.next_generation();
        assert!(new > old);
        for stale in [
            disconnected(),
            ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 16 }),
            ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 16, reason: "taken".into() }),
        ] {
            assert!(!net.accept(&event(EXTEND_SLOT, old, stale)));
        }
        assert!(net.accept(&event(EXTEND_SLOT, new, disconnected())));
        // Nothing runs after the view ends: its late events are stale too.
        net.take_extender_link();
        assert!(!net.accept(&event(EXTEND_SLOT, new, disconnected())));
        assert!(!net.accept(&event(EXTEND_SLOT, 0, disconnected())));
    }

    #[test]
    fn a_stale_success_does_not_clear_the_refused_displays() {
        let mut net = network();
        let old = net.next_generation();
        net.extend_refused.push(16);
        net.take_extender_link();
        net.next_generation();
        let ok = ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 16 });
        assert!(!net.accept(&event(EXTEND_SLOT, old, ok)));
        assert_eq!(net.extend_refused, [16]);
    }

    #[test]
    fn configured_hosts_are_never_stale() {
        let mut net = network();
        net.next_generation();
        assert!(net.accept(&event(2, 0, disconnected())));
    }

    #[test]
    fn a_successful_subscribe_clears_the_refused_displays() {
        let mut net = network();
        let generation = net.next_generation();
        net.extend_refused.extend([16, 17]);
        let refused =
            ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 17, reason: "taken".into() });
        assert!(net.accept(&event(EXTEND_SLOT, generation, refused)));
        assert_eq!(net.extend_refused, [16, 17]);
        let ok = ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 18 });
        assert!(net.accept(&event(EXTEND_SLOT, generation, ok)));
        assert!(net.extend_refused.is_empty());
    }

    #[tokio::test]
    async fn full_ui_queue_control_event_does_not_block_audio_forwarding() {
        let slot = 1u8;
        let selection = 256u64 | u64::from(slot);
        let epoch = Arc::new(AtomicU64::new(selection));
        let alive = Arc::new(AtomicBool::new(true));
        let audio = AudioIngest::test_listening(selection);
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::channel(1);
        let task = tokio::spawn(forward(
            slot,
            0,
            in_rx,
            ui_tx.clone(),
            epoch,
            Arc::new(|| {}),
            audio.clone(),
            alive.clone(),
        ));

        // Fill the bounded UI channel so a control event cannot be pushed immediately.
        ui_tx.send(event(slot, 0, disconnected())).await.unwrap();
        // Queue a control event followed by an audio packet while UI is stalled.
        in_tx.send(ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).unwrap();
        in_tx.send(ClientEvent::Audio { index: 1, latency_us: 0, data: vec![1, 2, 3].into() }).unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && audio.test_queued_len() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(audio.test_queued_len(), 1, "audio must bypass full UI queue behind control event");

        // Once UI drains the blocking item, the buffered control event still delivers in FIFO order.
        assert!(matches!(ui_rx.recv().await.unwrap().event, ClientEvent::Disconnected { .. }));
        assert!(matches!(ui_rx.recv().await.unwrap().event, ClientEvent::Subscribed(_)));
        alive.store(false, Ordering::Release);
        drop(in_tx);
        let _ = task.await;
    }

    #[tokio::test]
    async fn retired_forwarder_never_tags_audio_with_replacement_epoch() {
        let slot = 1u8;
        let old_sel = 256u64 | u64::from(slot);
        let new_sel = 512u64 | u64::from(slot);
        let epoch = Arc::new(AtomicU64::new(old_sel));
        let alive = Arc::new(AtomicBool::new(true));
        let audio = AudioIngest::test_listening(new_sel);
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::channel(4);

        // Retire the old network (close UI receiver + clear alive) and advance shared epoch to same slot.
        alive.store(false, Ordering::Release);
        drop(ui_rx);
        epoch.store(new_sel, Ordering::Release);
        in_tx.send(ClientEvent::Audio { index: 7, latency_us: 0, data: vec![9, 9].into() }).unwrap();
        drop(in_tx);

        forward(slot, 0, in_rx, ui_tx, epoch, Arc::new(|| {}), audio.clone(), alive).await;
        assert_eq!(
            audio.test_queued_len(),
            0,
            "retired forwarder must never enqueue audio under replacement epoch"
        );
    }

    #[tokio::test]
    async fn buffered_control_event_flushes_on_input_close() {
        let slot = 1u8;
        let selection = 256u64 | u64::from(slot);
        let epoch = Arc::new(AtomicU64::new(selection));
        let alive = Arc::new(AtomicBool::new(true));
        let audio = AudioIngest::test_listening(selection);
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::channel(1);
        let task = tokio::spawn(forward(
            slot,
            0,
            in_rx,
            ui_tx.clone(),
            epoch,
            Arc::new(|| {}),
            audio,
            alive.clone(),
        ));

        // Fill UI queue, queue a control event, then close the client input channel immediately.
        ui_tx
            .send(event(slot, 0, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })))
            .await
            .unwrap();
        in_tx.send(disconnected()).unwrap();
        drop(in_tx);

        // Give forwarder a turn to observe EOF while UI queue is full, then drain UI queue.
        tokio::task::yield_now().await;
        assert!(matches!(ui_rx.recv().await.unwrap().event, ClientEvent::Subscribed(_)));
        assert!(matches!(ui_rx.recv().await.unwrap().event, ClientEvent::Disconnected { .. }));
        task.await.unwrap();
    }
}
