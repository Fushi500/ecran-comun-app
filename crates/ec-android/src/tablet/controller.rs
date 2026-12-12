//! The tablet's setups at run time: the state of [`super::state`] behind a lock, an idle
//! link to every paired host while running (it announces this device and hears the hosts'
//! `Devices` and `Setup`), the session registry, and the actions Kotlin carries out (open
//! or close the viewer, show a line).
//!
//! A host keeps one connection per device, so a link, a session and a probe to the same
//! host never overlap: a session or a probe *holds* its host, which stops the link, and the
//! link comes back after handover or on the next tick once nothing holds the host.
//! Calls run on plain threads, never inside the runtime.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use ec_client::control_api::{self, HostStatus, Notice, NoticeKind, Request, Response, parse_fingerprint};
use ec_client::setups::{Side, Stamp};
use ec_core::proto::msg::{DeviceInfo, DisplayInfo, Setup, device_caps};
use ec_core::proto::{Fingerprint, fingerprint_hex};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::bridge;
use super::handover::{self, Answer, Connector};
use super::state::{Effect, Origin, PairedHost, Saved, Show, Tablet};
use crate::session::queue::{Popped, Queue};
use crate::session::{
    Core, Hooks, HostEntry, Link, News, NewsSender, PairError, Session, SessionOptions, Subscription,
};

/// Pending actions for Kotlin; the oldest is dropped when nobody reads them.
const ACTIONS: usize = 32;
/// How often links are started and stopped to match the paired hosts.
const TICK: Duration = Duration::from_secs(1);
/// The longest a hold waits for links of its host that are still closing: a link stop
/// takes at most 2 s (`Client::stop_within`), plus a margin.
const LINK_STOP_WAIT: Duration = Duration::from_secs(3);

/// This device's description: `name` sanitized into a device name, the product Kotlin
/// detected, and what the app runs (a station, an extra screen).
pub fn detected_device(name: &str, product: u8, sure: bool) -> DeviceInfo {
    ec_platform::device_info::describe(name, (product, sure), device_caps::STATION | device_caps::EXTEND)
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct SessionEntry {
    session: Arc<Session>,
    host: Fingerprint,
    /// What the session shows; `None` for mic and camera only.
    shows: Option<Shown>,
}

/// How a viewer session shows its host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    View,
    Mirror,
    Extend(Side),
}

impl Shown {
    fn of(opts: &SessionOptions) -> Option<Shown> {
        if !opts.video || opts.display.is_none() {
            None
        } else if opts.role == crate::session::SessionRole::Extender {
            Some(Shown::Extend(opts.side))
        } else if opts.mirror {
            Some(Shown::Mirror)
        } else {
            Some(Shown::View)
        }
    }

    /// Whether a session showing this way already is what `show` asks for. An extra screen
    /// stays on the display it has when only its place changes; a new side opens it again,
    /// so the host makes its display on that side.
    fn matches(self, show: Show) -> bool {
        match (show, self) {
            (Show::Extend { side, .. }, Shown::Extend(shown)) => side == shown,
            (show, shown) => matches!(
                (show, shown),
                (Show::Last, _) | (Show::View, Shown::View) | (Show::Mirror, Shown::Mirror)
            ),
        }
    }
}

#[derive(Default)]
struct HostLink {
    link: Option<Link>,
    holds: u32,
    /// Links of this host taken out and still closing (each also holds the host).
    stopping: u32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ScreenChoice {
    #[default]
    Idle,
    Open(Fingerprint, Show),
    Close,
}

#[derive(Default)]
struct PendingScreen {
    choice: ScreenChoice,
    // Identify queued actions even when the user chooses the same screen again.
    revision: u64,
}

enum Action {
    Screen(u64, String),
    Notice(String),
}

const SUPERSEDED: &str = "the screen choice changed";

pub struct Controller {
    core: Arc<Core>,
    tablet: Mutex<Tablet>,
    /// Lock order: `links` before `sessions`; neither is held while `tablet` is taken.
    links: Mutex<HashMap<Fingerprint, HostLink>>,
    /// Signalled with `links` each time a link that was stopping has closed.
    link_stopped: Condvar,
    sessions: Mutex<HashMap<i64, SessionEntry>>,
    next_handle: AtomicI64,
    news: Mutex<NewsSender>,
    actions: Queue<Action>,
    /// A newer request may reverse an open while Kotlin is still probing the target,
    /// before the new session even has a handle in `sessions`.
    requested: watch::Sender<PendingScreen>,
    path: PathBuf,
    /// Hosts whose last handover failed because they do not trust this device, with the
    /// row text; cleared by a handover or a link that works.
    refused: Mutex<HashMap<Fingerprint, String>>,
}

impl Controller {
    /// Reads `setups.json` from the core's directory and starts the control thread, which
    /// applies the hosts' news and keeps the links matching the paired hosts.
    pub fn open(core: Arc<Core>, detected: DeviceInfo) -> Arc<Controller> {
        let path = core.dir().join("setups.json");
        let (news, received) = mpsc::channel();
        let controller = Arc::new(Controller {
            tablet: Mutex::new(Tablet::new(detected, load(&path))),
            core,
            links: Mutex::new(HashMap::new()),
            link_stopped: Condvar::new(),
            sessions: Mutex::new(HashMap::new()),
            next_handle: AtomicI64::new(1),
            news: Mutex::new(news),
            actions: Queue::new(ACTIONS),
            requested: watch::channel(PendingScreen::default()).0,
            path,
            refused: Mutex::new(HashMap::new()),
        });
        let weak = Arc::downgrade(&controller);
        if let Err(error) = std::thread::Builder::new()
            .name("ec-setups".into())
            .spawn(move || control_thread(&weak, &received))
        {
            tracing::warn!("setups thread: {error}");
        }
        controller
    }

    pub fn core(&self) -> &Arc<Core> {
        &self.core
    }

    fn hooks(&self) -> Hooks {
        let device = locked(&self.tablet).device.clone();
        Hooks { device: Some(device), news: Some(locked(&self.news).clone()) }
    }

    fn paired(&self) -> Vec<PairedHost> {
        let hosts = self.core.hosts();
        let links = locked(&self.links);
        let sessions = locked(&self.sessions);
        hosts
            .into_iter()
            .filter_map(|h| {
                let fingerprint = parse_fingerprint(&h.fingerprint)?;
                let link = links.get(&fingerprint).and_then(|l| l.link.as_ref());
                let session = sessions.values().find(|s| s.host == fingerprint);
                let connected =
                    link.is_some_and(Link::is_connected) || session.is_some_and(|s| s.session.is_connected());
                let health = link.map(Link::health).unwrap_or_default();
                // A refusal outlives the link: a probe or session holding the host stops it,
                // and the next link starts over as connecting.
                let refused = {
                    let mut refused = locked(&self.refused);
                    if connected {
                        refused.remove(&fingerprint);
                    } else if health.refused {
                        refused
                            .entry(fingerprint)
                            .or_insert_with(|| control_api::refusal_text(false).to_owned());
                    }
                    refused.get(&fingerprint).cloned()
                };
                let (status, reason) = if connected {
                    (HostStatus::Online, None)
                } else if let Some(text) = refused {
                    (HostStatus::Refused, Some(text))
                } else if link.is_some() {
                    let status = health.status(false);
                    (
                        status,
                        (status == HostStatus::Refused).then(|| control_api::refusal_text(false).to_owned()),
                    )
                } else if session.is_some() {
                    (HostStatus::Connecting, None)
                } else {
                    // Stopped, or held by a probe a moment.
                    (HostStatus::Offline, None)
                };
                Some(PairedHost {
                    fingerprint,
                    name: h.name,
                    address: h.addr,
                    connected,
                    status,
                    last_seen_ms: health.last_seen_ms,
                    reason,
                })
            })
            .collect()
    }

    /// Connect before leaving keeps the old screen alive until its replacement works.
    /// Only the newest viewer is the destination. Counting the old one as selected
    /// loses the last switch in A → B → A.
    fn viewer(&self) -> Option<(Fingerprint, Shown)> {
        locked(&self.sessions)
            .iter()
            .filter_map(|(&handle, s)| Some((handle, s.host, s.shows?)))
            .max_by_key(|&(handle, ..)| handle)
            .map(|(_, host, shown)| (host, shown))
    }

    fn showing(&self) -> Option<Fingerprint> {
        self.viewer().map(|(host, _)| host)
    }

    // The page's calls.

    /// One `backend.call` from the page (`{"name", "args"}`); the reply for `backend._resolve`.
    pub fn call(&self, call: &str) -> String {
        bridge::reply(bridge::request_of(call).map(|request| self.request(request)))
    }

    /// The `state` event the page gets.
    pub fn state_event(&self) -> String {
        bridge::state_event(Ok(self.request(Request::State)))
    }

    pub fn request(&self, request: Request) -> Response {
        let hosts = self.paired();
        let showing = self.showing();
        let (mut response, effects, saved) = {
            let mut tablet = locked(&self.tablet);
            let before = tablet.saved.clone();
            let (response, effects) = tablet.dispatch(request, &hosts, showing, Stamp::now());
            let saved = (tablet.saved != before).then(|| tablet.saved.clone());
            (response, effects, saved)
        };
        if let Some(saved) = saved
            && let Err(error) = save(&self.path, &saved)
        {
            return Response::error(error);
        }
        for effect in effects {
            if let Err(error) = self.run(effect) {
                response = Response::error(error);
            }
        }
        response
    }

    fn run(&self, effect: Effect) -> Result<(), String> {
        match effect {
            Effect::Send(setup) => self.send_setup(&setup),
            Effect::Open { host, show, origin } => {
                self.requested.send_if_modified(|requested| {
                    let current = self.viewer().is_some_and(|(fp, shown)| fp == host && shown.matches(show));
                    let choice = ScreenChoice::Open(host, show);
                    if current && (requested.choice == ScreenChoice::Idle || requested.choice == choice) {
                        return false;
                    }
                    self.queue_screen(requested, choice, open_action(host, show, origin));
                    true
                });
            }
            Effect::Close => {
                // Queue opens and closes under the same writer so their order agrees
                // with the screen choice, even when the page and a host race.
                self.requested.send_modify(|pending| {
                    self.queue_screen(pending, ScreenChoice::Close, json!({ "type": "close" }));
                });
            }
            Effect::Notice(text) => {
                self.actions
                    .push_drop_oldest(Action::Notice(json!({ "type": "notice", "text": text }).to_string()));
            }
            Effect::Links(_) => self.reconcile(),
            Effect::Announce => {
                self.drop_links(|_| true);
                self.reconcile();
            }
            Effect::Pair { address, pin } => {
                self.pair(address, &pin)?;
            }
        }
        Ok(())
    }

    fn queue_screen(&self, pending: &mut PendingScreen, choice: ScreenChoice, mut action: Value) {
        pending.choice = choice;
        pending.revision = pending.revision.wrapping_add(1).max(1);
        if matches!(choice, ScreenChoice::Open(..)) {
            action["revision"] = json!(pending.revision);
        }
        self.actions.push_drop_oldest(Action::Screen(pending.revision, action.to_string()));
    }

    /// The next action for Kotlin. A quick Close → Open can keep the live viewer
    /// and its windows if the obsolete close has not reached the UI yet.
    pub fn next_action(&self, timeout: Duration) -> Option<String> {
        let start = Instant::now();
        loop {
            let remaining = timeout.saturating_sub(start.elapsed());
            match self.actions.pop(remaining, |_| Ok(())) {
                Popped::Item(Action::Notice(text)) => return Some(text),
                Popped::Item(Action::Screen(revision, action)) => {
                    // Enqueue wakes us before watch publishes its version. Read it
                    // after releasing the queue lock so the viewer cannot subscribe
                    // early, see its own open as a change and cancel itself.
                    if self.requested.borrow().revision == revision {
                        return Some(action);
                    }
                }
                _ => return None,
            }
        }
    }

    fn send_setup(&self, setup: &Setup) {
        for slot in locked(&self.links).values() {
            if let Some(link) = &slot.link {
                link.send_setup(setup);
            }
        }
        for entry in locked(&self.sessions).values() {
            entry.session.send_setup(setup);
        }
    }

    fn on_news(&self, news: News) {
        let hosts = self.paired();
        let (effects, saved) = {
            let mut tablet = locked(&self.tablet);
            let before = tablet.saved.clone();
            let effects = match news {
                News::Devices(entries) => {
                    tablet.merge_devices(&entries);
                    Vec::new()
                }
                News::Setup(setup) => tablet.receive(&setup, &hosts),
                News::Reconcile => {
                    drop(tablet);
                    return self.reconcile();
                }
            };
            let saved = (tablet.saved != before).then(|| tablet.saved.clone());
            (effects, saved)
        };
        if let Some(saved) = saved
            && let Err(error) = save(&self.path, &saved)
        {
            tracing::warn!("setups: {error}");
        }
        for effect in effects {
            if let Err(error) = self.run(effect) {
                tracing::warn!("setups: {error}");
            }
        }
    }

    // Links.

    /// Takes `host` from its link: the link stops (this returns once it has) and none
    /// starts until every hold is released.
    /// Also waits (at most [`LINK_STOP_WAIT`]) for links of `host` that another thread is
    /// still closing: one still connecting could otherwise take the host's connection over
    /// from the session or probe that follows.
    fn hold(&self, host: Fingerprint) {
        let mine = {
            let mut links = locked(&self.links);
            let slot = links.entry(host).or_default();
            slot.holds += 1;
            Self::take_one(slot)
        };
        if let Some(link) = mine {
            link.stop();
            self.stopped(host, false);
        }
        let links = locked(&self.links);
        let (links, waited) = self
            .link_stopped
            .wait_timeout_while(links, LINK_STOP_WAIT, |links| {
                links.get(&host).is_some_and(|s| s.stopping > 0)
            })
            .unwrap_or_else(PoisonError::into_inner);
        drop(links);
        if waited.timed_out() {
            tracing::warn!("link to {} still closing after {LINK_STOP_WAIT:?}", fingerprint_hex(&host));
        }
    }

    /// Takes the slot's link out to stop it, counting it as stopping.
    fn take_one(slot: &mut HostLink) -> Option<Link> {
        let link = slot.link.take()?;
        slot.stopping += 1;
        Some(link)
    }

    /// A link counted by [`Controller::take_one`] has closed: wakes holds waiting on it, and
    /// releases the hold it was taken with when `release` says so.
    fn stopped(&self, host: Fingerprint, release: bool) {
        if let Some(slot) = locked(&self.links).get_mut(&host) {
            slot.stopping = slot.stopping.saturating_sub(1);
            if release {
                slot.holds = slot.holds.saturating_sub(1);
            }
        }
        self.link_stopped.notify_all();
    }

    /// Stops links taken out of the map; each host stays held while its link stops, so no
    /// new link (or session) connects next to one that is still closing.
    fn stop_links(&self, stopping: Vec<(Fingerprint, Link)>) {
        for (host, link) in stopping {
            link.stop();
            self.stopped(host, true);
        }
    }

    /// Takes the links of the hosts `which` names out of `links`, holding each host.
    fn take_links(
        links: &mut HashMap<Fingerprint, HostLink>,
        which: impl Fn(&Fingerprint) -> bool,
    ) -> Vec<(Fingerprint, Link)> {
        let mut taken = Vec::new();
        for (fp, slot) in links.iter_mut().filter(|(fp, _)| which(fp)) {
            if let Some(link) = Self::take_one(slot) {
                slot.holds += 1;
                taken.push((*fp, link));
            }
        }
        taken
    }

    fn release(&self, host: Fingerprint) {
        if let Some(slot) = locked(&self.links).get_mut(&host) {
            slot.holds = slot.holds.saturating_sub(1);
        }
    }

    fn drop_links(&self, which: impl Fn(&Fingerprint) -> bool) {
        let stopping = Self::take_links(&mut locked(&self.links), which);
        self.stop_links(stopping);
    }

    /// While running, a link to every paired host that nothing holds; no other link.
    pub fn reconcile(&self) {
        let running = locked(&self.tablet).saved.running;
        let paired: Vec<Fingerprint> =
            self.core.hosts().iter().filter_map(|h| parse_fingerprint(&h.fingerprint)).collect();
        let hooks = self.hooks();
        let stopping = {
            let mut links = locked(&self.links);
            let stopping = Self::take_links(&mut links, |fp| !running || !paired.contains(fp));
            if running {
                for fp in paired {
                    let slot = links.entry(fp).or_default();
                    if slot.holds == 0 && slot.link.is_none() {
                        match Link::start(&self.core, fp, hooks.clone()) {
                            Ok(link) => slot.link = Some(link),
                            Err(error) => tracing::warn!("link to {}: {error}", fingerprint_hex(&fp)),
                        }
                    }
                }
            }
            links.retain(|_, s| s.holds > 0 || s.link.is_some());
            stopping
        };
        self.stop_links(stopping);
    }

    // Hosts.

    pub fn pair(&self, address: SocketAddr, pin: &str) -> Result<HostEntry, String> {
        self.pair_route(address, pin).map_err(|e| e.into_error().0)
    }

    pub(crate) fn pair_route(&self, address: SocketAddr, pin: &str) -> Result<HostEntry, PairError> {
        let entry = self.core.pair_route(address, pin)?;
        // A host paired again may have moved: its link starts again with the new address.
        if let Some(fp) = parse_fingerprint(&entry.fingerprint) {
            self.drop_links(|f| *f == fp);
        }
        self.reconcile();
        Ok(entry)
    }

    pub fn forget(&self, fingerprint: &str) -> Result<(), String> {
        self.core.forget(fingerprint).map_err(|e| e.0)?;
        self.reconcile();
        Ok(())
    }

    /// Android can receive a new choice after dequeueing an open but before its
    /// worker runs. Subscribe first so a change cannot fall between validation
    /// and observation. Direct opens from the viewer have no queued revision.
    fn observe(&self, revision: u64) -> Result<watch::Receiver<PendingScreen>, String> {
        let observer = self.requested.subscribe();
        if revision != 0 && observer.borrow().revision != revision {
            return Err(SUPERSEDED.into());
        }
        Ok(observer)
    }

    /// The host's displays: from a live session or the connected link when there is one (a
    /// probe would take the host's connection over), else from a short probe while its link
    /// is held. A follow probes the next host before switching, so this must be quick.
    pub fn probe(&self, fingerprint: &str) -> Result<Vec<DisplayInfo>, String> {
        self.probe_for(0, fingerprint)
    }

    pub fn probe_for(&self, revision: u64, fingerprint: &str) -> Result<Vec<DisplayInfo>, String> {
        let mut requested = self.observe(revision)?;
        let (_, host) = self.core.host_fingerprint(fingerprint).map_err(|e| e.0)?;
        let linked = locked(&self.links).get(&host).and_then(|slot| slot.link.as_ref().map(Link::probe));
        if let Some(probe) = linked {
            let reply = self.core.runtime().block_on(async {
                tokio::select! {
                    _ = requested.changed() => None,
                    answer = probe => Some(answer),
                }
            });
            let result = reply.ok_or(SUPERSEDED)?.map_err(|e| e.0);
            if let Err(error) = &result {
                self.remember_switch(&requested, host, false, Some(error), false);
            }
            return result;
        }
        let live: Vec<Option<Vec<DisplayInfo>>> = locked(&self.sessions)
            .values()
            .filter(|e| e.host == host)
            .map(|e| e.session.displays())
            .collect();
        if !live.is_empty() {
            return live
                .into_iter()
                .flatten()
                .next()
                .ok_or_else(|| "this host is still connecting; try again".into());
        }
        let started = Instant::now();
        self.hold(host);
        let result = self.core.probe(fingerprint).map_err(|e| e.0);
        self.release(host);
        tracing::info!("probe {}: connected in {} ms", short(&host), started.elapsed().as_millis());
        // The probe comes first when opening a host: its failure is the failed switch.
        if let Err(error) = &result {
            self.remember_switch(&requested, host, false, Some(error), false);
        }
        result
    }

    // Sessions.

    /// `opts` with this device's side when it is an extra screen: Kotlin does not know it,
    /// the arrangement does.
    fn with_side(&self, mut opts: SessionOptions) -> SessionOptions {
        if opts.role == crate::session::SessionRole::Extender {
            opts.side = locked(&self.tablet).own_side();
        }
        opts
    }

    pub fn start_session(&self, fingerprint: &str, opts: SessionOptions) -> Result<i64, String> {
        let opts = self.with_side(opts);
        let (_, host) = self.core.host_fingerprint(fingerprint).map_err(|e| e.0)?;
        self.hold(host);
        match Session::start_with(&self.core, fingerprint, opts, self.hooks()) {
            Ok(session) => {
                let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
                let shows = Shown::of(&opts);
                locked(&self.sessions)
                    .insert(handle, SessionEntry { session: Arc::new(session), host, shows });
                Ok(handle)
            }
            Err(error) => {
                self.release(host);
                Err(error.0)
            }
        }
    }

    pub fn session(&self, handle: i64) -> Option<Arc<Session>> {
        locked(&self.sessions).get(&handle).map(|e| e.session.clone())
    }

    /// Stops the session (waiting at most 2 s for the close) and releases its host.
    pub fn stop_session(&self, handle: i64) {
        let entry = locked(&self.sessions).remove(&handle);
        if let Some(entry) = entry {
            entry.session.stop();
            self.release(entry.host);
        }
    }

    /// Reversing A → B → A may leave A streaming after B is cancelled. Only the
    /// foreground viewer can tell us which handle it still owns. Retain that exact
    /// subscription if it still fits, so the host keeps its virtual screen and windows.
    pub fn handover_from(
        &self,
        viewer: i64,
        fingerprint: &str,
        opts: SessionOptions,
        candidates: &[u8],
        timeout: Duration,
    ) -> Result<(i64, u8), String> {
        self.handover_for(0, viewer, fingerprint, opts, candidates, timeout)
    }

    /// Connect before leaving: starts a session to `fingerprint` on the first of
    /// `candidates` its host accepts (each waited on up to `timeout`), then stops every
    /// earlier viewer session. Sessions on the same host (a viewer, or mic and camera) stop
    /// first: the host keeps one connection per device. Returns the new session and its
    /// display; on an error the earlier viewers keep running, and if one had to stop first,
    /// the viewer closes. The host stays held throughout, so no link connects to it meanwhile.
    pub fn handover(
        &self,
        fingerprint: &str,
        opts: SessionOptions,
        candidates: &[u8],
        timeout: Duration,
    ) -> Result<(i64, u8), String> {
        self.handover_for(0, 0, fingerprint, opts, candidates, timeout)
    }

    /// The revision belongs to the original queued open, not the current UI ticket.
    pub fn handover_for(
        &self,
        revision: u64,
        viewer: i64,
        fingerprint: &str,
        opts: SessionOptions,
        candidates: &[u8],
        timeout: Duration,
    ) -> Result<(i64, u8), String> {
        let requested = self.observe(revision)?;
        let opts = self.with_side(opts);
        let (_, host) = self.core.host_fingerprint(fingerprint).map_err(|e| e.0)?;
        if viewer != 0 {
            let shown = Shown::of(&opts);
            let keep = locked(&self.sessions).get(&viewer).and_then(|entry| {
                if entry.host != host
                    || shown.is_none()
                    || entry.shows != shown
                    || !entry.session.is_connected()
                {
                    return None;
                }
                match entry.session.wait_subscribed(Duration::ZERO) {
                    Subscription::Ok(id) if candidates.contains(&id) => Some(id),
                    _ => None,
                }
            });
            if let Some(display) = keep {
                self.remember_switch(&requested, host, false, None, false);
                return Ok((viewer, display));
            }
        }
        let old: Vec<(i64, Fingerprint)> = locked(&self.sessions)
            .iter()
            .filter(|(_, e)| e.host == host || e.shows.is_some())
            .map(|(handle, e)| (*handle, e.host))
            .collect();
        let closes_viewer = locked(&self.sessions).values().any(|e| e.host == host && e.shows.is_some());
        let switching_hosts = old.iter().any(|(_, fp)| *fp != host);
        let extend = opts.role == crate::session::SessionRole::Extender;
        let target = handover::Target { host, candidates: candidates.to_vec(), extend };
        let started = Instant::now();
        self.hold(host);
        let held = started.elapsed();
        let mut sessions = Sessions { controller: self, fingerprint, opts, timeout, requested };
        let result = if sessions.superseded() {
            Err(SUPERSEDED.to_owned())
        } else {
            handover::switch(&mut sessions, old, &target)
        };
        self.release(host);
        if switching_hosts && result.is_ok() {
            // A quick return can then probe the link that is already reconnecting.
            let _ = locked(&self.news).send(News::Reconcile);
        }
        tracing::info!(
            "handover to {}: {} in {} ms (link stopped in {} ms)",
            short(&host),
            if result.is_ok() { "streaming" } else { "failed" },
            started.elapsed().as_millis(),
            held.as_millis()
        );
        self.remember_switch(&sessions.requested, host, extend, result.as_ref().err(), closes_viewer);
        result
    }

    /// Check the version and queue any failure close under the same writer.
    /// A late failure must never close a newer screen, even for the same host.
    fn remember_switch(
        &self,
        observed: &watch::Receiver<PendingScreen>,
        host: Fingerprint,
        extend: bool,
        error: Option<&String>,
        closes_viewer: bool,
    ) {
        self.requested.send_if_modified(|pending| {
            if observed.has_changed().unwrap_or(true) {
                return false;
            }
            self.record_notice(host, extend, error);
            if error.is_some() && closes_viewer {
                self.queue_screen(pending, ScreenChoice::Close, json!({ "type": "close" }));
                return true;
            }
            if matches!(pending.choice, ScreenChoice::Open(fp, _) if fp == host)
                || (pending.choice == ScreenChoice::Close && error.is_none())
            {
                pending.choice = ScreenChoice::Idle;
                return true;
            }
            false
        });
    }

    fn record_notice(&self, host: Fingerprint, extend: bool, error: Option<&String>) {
        let notice = error.map(|reason| {
            let message = if reason.contains(ec_core::client::NOT_TRUSTED) {
                let text = control_api::refusal_text(extend).to_owned();
                locked(&self.refused).insert(host, text.clone());
                text
            } else {
                reason.clone()
            };
            Notice { kind: NoticeKind::SwitchFailed, message, host: Some(host) }
        });
        if notice.is_none() {
            locked(&self.refused).remove(&host);
        }
        locked(&self.tablet).notice = notice;
    }
}

impl Drop for Controller {
    /// Wakes a reader blocked on the actions, then stops every session and link while the
    /// core's runtime still runs (the fields, the core first, drop only after this).
    fn drop(&mut self) {
        self.actions.stop();
        let sessions: Vec<SessionEntry> = locked(&self.sessions).drain().map(|(_, e)| e).collect();
        for entry in sessions {
            entry.session.stop();
        }
        let links: Vec<Link> = locked(&self.links).drain().filter_map(|(_, s)| s.link).collect();
        for link in links {
            link.stop();
        }
    }
}

/// The real [`Connector`]: sessions in the controller's registry.
struct Sessions<'a> {
    controller: &'a Controller,
    fingerprint: &'a str,
    opts: SessionOptions,
    timeout: Duration,
    requested: watch::Receiver<PendingScreen>,
}

impl Sessions<'_> {
    fn superseded(&self) -> bool {
        self.requested.has_changed().unwrap_or(true)
    }
}

impl Connector for Sessions<'_> {
    type Handle = i64;

    fn start(&mut self, display: u8) -> Result<i64, String> {
        if self.superseded() {
            return Err(SUPERSEDED.into());
        }
        self.controller
            .start_session(self.fingerprint, SessionOptions { display: Some(display), ..self.opts })
    }

    fn wait(&mut self, handle: i64) -> Answer {
        let Some(session) = self.controller.session(handle) else {
            return Answer::Failed("the session stopped".into());
        };
        // The native worker is serial. A long wait on a superseded computer would block
        // all later choices. Keep the previous viewer live when cancelling a new one.
        let started = Instant::now();
        let answer = loop {
            let remaining = self.timeout.saturating_sub(started.elapsed());
            let answer = session.wait_subscribed(remaining.min(Duration::from_millis(50)));
            if self.superseded() {
                return Answer::Failed(SUPERSEDED.into());
            }
            if answer != Subscription::Waiting || started.elapsed() >= self.timeout {
                break answer;
            }
        };
        match answer {
            Subscription::Ok(_) => Answer::Ok,
            Subscription::Refused(reason) => Answer::Refused(reason),
            Subscription::Failed(reason) => Answer::Failed(format!("could not connect: {reason}")),
            Subscription::Waiting => {
                Answer::Failed(format!("the host did not answer within {} s", self.timeout.as_secs()))
            }
        }
    }

    fn stop(&mut self, handle: i64) {
        self.controller.stop_session(handle);
    }

    fn pause(&mut self, delay: Duration) {
        let mut pending = self.requested.clone();
        self.controller.core.runtime().block_on(async {
            let _ = tokio::time::timeout(delay, pending.changed()).await;
        });
    }
}

/// The first bytes of a fingerprint, enough to tell hosts apart in a log line.
fn short(host: &Fingerprint) -> String {
    fingerprint_hex(host)[..8].to_owned()
}

fn open_action(host: Fingerprint, show: Show, origin: Origin) -> Value {
    let (mode, place) = match show {
        Show::View => ("view", 0),
        Show::Mirror => ("mirror", 0),
        Show::Extend { place, .. } => ("extend", place),
        Show::Last => ("last", 0),
    };
    let origin = match origin {
        Origin::Manual => "manual",
        Origin::Remote => "remote",
    };
    let mut action = json!({ "type": "open", "host": fingerprint_hex(&host), "mode": mode, "place": place, "origin": origin });
    // For the record only: the session takes the side from the arrangement (`with_side`).
    if let Show::Extend { side, .. } = show {
        action["side"] = json!(side);
    }
    action
}

fn control_thread(controller: &Weak<Controller>, news: &Receiver<News>) {
    let mut tick = Instant::now();
    loop {
        let item = match news.recv_timeout(tick.saturating_duration_since(Instant::now())) {
            Ok(item) => Some(item),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let Some(controller) = controller.upgrade() else { return };
        if let Some(item) = item {
            controller.on_news(item);
        }
        if Instant::now() >= tick {
            controller.reconcile();
            tick = Instant::now() + TICK;
        }
    }
}

fn load(path: &Path) -> Saved {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!("{}: {error}; starting with no setups", path.display());
            Saved::default()
        }),
        Err(_) => Saved::default(),
    }
}

fn save(path: &Path, saved: &Saved) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        let dir = path.parent().unwrap_or(Path::new("."));
        let mut staging = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(staging.as_file_mut(), saved)?;
        staging.write_all(b"\n")?;
        staging.as_file().sync_all()?;
        staging.persist(path).map_err(|e| e.error)?;
        Ok(())
    };
    write().map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_core::proto::msg::product_code;

    fn open(dir: &Path) -> Arc<Controller> {
        let core = Arc::new(Core::open(dir, "test-tablet").unwrap());
        Controller::open(core, detected_device("Test Tablet", product_code::TABLET, true))
    }

    fn call(controller: &Controller, name: &str, args: Value) -> Value {
        let reply = controller.call(&json!({ "name": name, "args": args }).to_string());
        serde_json::from_str(&reply).unwrap()
    }

    #[test]
    fn a_silent_address_reaches_the_jni_boundary_as_a_setup_timeout_without_saving_a_host() {
        let dir = tempfile::tempdir().unwrap();
        let controller = open(dir.path());
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = silent.local_addr().unwrap();
        let failure = controller.pair_route(addr, "123456").unwrap_err();
        assert!(matches!(failure, PairError::ConnectTimeout(_)));
        assert!(failure.into_error().0.contains(&addr.to_string()));
        assert!(controller.core().hosts().is_empty());
        assert!(!dir.path().join("hosts.json").exists());
        assert!(!dir.path().join("trust.json").exists());
    }

    #[test]
    fn extending_from_home_opens_the_paired_computer_without_another_pin() {
        let dir = tempfile::tempdir().unwrap();
        let host = "ab".repeat(32);
        let hosts = json!([{"name":"desktop", "addr":"127.0.0.1:47900", "fingerprint":host}]);
        std::fs::write(dir.path().join("hosts.json"), hosts.to_string()).unwrap();
        let controller = open(dir.path());
        let unknown = call(&controller, "extend_here", json!({"host":"ef".repeat(32)}));
        assert!(unknown["error"].is_string());
        assert!(controller.next_action(Duration::ZERO).is_none());
        let paired = call(&controller, "extend_here", json!({"host":host}));
        assert_eq!(paired, json!({"value":null}));
        let action: Value = serde_json::from_str(&controller.next_action(Duration::ZERO).unwrap()).unwrap();
        assert_eq!(
            action,
            json!({"type":"open", "mode":"extend", "place":2, "side":"right", "host":host, "origin":"manual", "revision":1})
        );
        let unnecessary = call(&controller, "pair_extender", json!({"host":host, "pin":"012345"}));
        assert!(unnecessary["error"].is_string());
        assert!(!unnecessary.to_string().contains("012345"));
        assert!(controller.next_action(Duration::ZERO).is_none());
    }

    #[test]
    fn a_fast_viewer_cannot_mistake_its_own_open_for_a_new_choice() {
        let dir = tempfile::tempdir().unwrap();
        let controller = open(dir.path());
        let (ready, started) = mpsc::channel();
        let (send, received) = mpsc::channel();
        let viewer = Arc::clone(&controller);
        let consumer = std::thread::spawn(move || {
            ready.send(()).unwrap();
            viewer.next_action(Duration::from_secs(3)).unwrap();
            send.send(viewer.requested.subscribe()).unwrap();
        });
        started.recv().unwrap();
        // Hold the writer between enqueueing the open and publishing its watch version.
        // The consumer must only see a change on the *next* request.
        let mut early = None;
        controller.requested.send_modify(|pending| {
            controller.queue_screen(
                pending,
                ScreenChoice::Open([1; 32], Show::Mirror),
                json!({ "type": "open" }),
            );
            early = received.recv_timeout(Duration::from_millis(100)).ok();
        });
        let observer = early.unwrap_or_else(|| received.recv_timeout(Duration::from_secs(3)).unwrap());
        consumer.join().unwrap();
        assert!(!observer.has_changed().unwrap());
        controller.run(Effect::Close).unwrap();
        assert!(observer.has_changed().unwrap());
    }

    #[test]
    fn a_late_failure_cannot_close_a_newer_screen_or_replace_its_notice() {
        let dir = tempfile::tempdir().unwrap();
        let controller = open(dir.path());
        let host = [2; 32];
        let choose = |show| controller.run(Effect::Open { host, show, origin: Origin::Manual }).unwrap();
        choose(Show::Last);
        let old = controller.requested.subscribe();
        choose(Show::Mirror);
        controller.remember_switch(&old, host, false, Some(&"old connection failed".to_owned()), true);
        let next: Value = serde_json::from_str(&controller.next_action(Duration::ZERO).unwrap()).unwrap();
        assert_eq!(next["mode"], "mirror");
        assert!(controller.next_action(Duration::ZERO).is_none());
        assert!(locked(&controller.tablet).notice.is_none());
    }

    #[test]
    fn the_page_reads_and_changes_the_tablet_through_json_calls() {
        let dir = tempfile::tempdir().unwrap();
        let controller = open(dir.path());
        let state = call(&controller, "state", Value::Null)["value"].clone();
        assert_eq!(state["device"]["name"], "test-tablet");
        assert_eq!(state["device"]["product"], product_code::TABLET);
        assert_eq!(
            state["device"]["caps"],
            device_caps::OWN_SCREEN | device_caps::EXTEND | device_caps::STATION
        );
        assert_eq!(state["primary"], "this");
        assert_eq!(state["running"], true);
        assert_eq!(state["hosts"], json!([]));

        assert_eq!(call(&controller, "rename", json!({ "name": "den-tab" })), json!({ "value": null }));
        assert_eq!(call(&controller, "stop", Value::Null), json!({ "value": null }));
        assert_eq!(controller.next_action(Duration::ZERO).as_deref(), Some(r#"{"type":"close"}"#));
        let event: Value = serde_json::from_str(&controller.state_event()).unwrap();
        assert_eq!(event["ok"], true);
        assert_eq!(event["state"]["device"]["name"], "den-tab");
        assert_eq!(event["state"]["running"], false);

        let refused = call(&controller, "primary", json!({ "host": "ab".repeat(32) }));
        assert_eq!(refused["error"], "that host is not paired here");
        assert!(call(&controller, "nope", Value::Null)["error"].is_string());
        assert!(controller.next_action(Duration::ZERO).is_none());

        // The choices are saved: a new controller on the same directory reads them back.
        drop(controller);
        let again = open(dir.path());
        let state = call(&again, "state", Value::Null)["value"].clone();
        assert_eq!(
            (state["device"]["name"].clone(), state["running"].clone()),
            (json!("den-tab"), json!(false))
        );
    }

    #[test]
    fn sessions_and_probes_need_a_paired_host_and_hold_nothing_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let controller = open(dir.path());
        let fp = "cd".repeat(32);
        let opts = SessionOptions {
            role: crate::session::SessionRole::Station,
            display: Some(0),
            max_width: 0,
            max_height: 0,
            max_kbps: 0,
            max_fps: 0,
            codec: crate::session::CodecChoice::Synthetic,
            video: true,
            audio: false,
            mirror: false,
            side: Side::Right,
        };
        assert!(controller.start_session(&fp, opts).is_err());
        assert!(controller.probe(&fp).is_err());
        assert!(controller.handover(&fp, opts, &[0], Duration::from_millis(10)).is_err());
        assert!(locked(&controller.links).values().all(|l| l.holds == 0));
        assert!(controller.session(1).is_none());
        controller.stop_session(1);
    }

    #[test]
    fn open_actions_name_the_host_mode_and_origin() {
        let action = open_action([0xab; 32], Show::Extend { place: 3, side: Side::Left }, Origin::Remote);
        assert_eq!(
            action,
            json!({
                "type": "open",
                "host": "ab".repeat(32),
                "mode": "extend",
                "place": 3,
                "side": "left",
                "origin": "remote",
            })
        );
        assert_eq!(open_action([1; 32], Show::Last, Origin::Manual)["mode"], "last");
    }

    #[test]
    fn an_extra_screen_opens_again_only_when_its_side_changes() {
        let right = Shown::Extend(Side::Right);
        assert!(right.matches(Show::Extend { place: 2, side: Side::Right }));
        assert!(right.matches(Show::Extend { place: 3, side: Side::Right }));
        assert!(!right.matches(Show::Extend { place: 2, side: Side::Left }));
        assert!(Shown::Extend(Side::Left).matches(Show::Extend { place: 2, side: Side::Left }));
        assert!(!right.matches(Show::Mirror) && right.matches(Show::Last));
        assert!(Shown::View.matches(Show::View) && !Shown::View.matches(Show::Mirror));
    }

    #[test]
    fn an_extender_session_takes_this_devices_side_from_the_arrangement() {
        let dir = tempfile::tempdir().unwrap();
        let controller = open(dir.path());
        let name = locked(&controller.tablet).device.name.clone();
        let base = SessionOptions {
            role: crate::session::SessionRole::Extender,
            display: Some(16),
            max_width: 0,
            max_height: 0,
            max_kbps: 0,
            max_fps: 0,
            codec: crate::session::CodecChoice::Synthetic,
            video: true,
            audio: false,
            mirror: false,
            side: Side::Right,
        };
        assert_eq!(controller.with_side(base).side, Side::Right);
        let left = ec_client::setups::Screen { side: Side::Left, ..Default::default() };
        locked(&controller.tablet).saved.screens.insert(name, left);
        assert_eq!(controller.with_side(base).side, Side::Left);
        // A station session is not an extra screen: its side stays as given.
        let station = SessionOptions { role: crate::session::SessionRole::Station, ..base };
        assert_eq!(controller.with_side(station).side, Side::Right);
    }
}
