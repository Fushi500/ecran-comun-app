//! What the control requests (`ec_client::control_api`) and received setups do on the
//! tablet. Pure: no threads, no network, no JNI. The tablet is a placed screen, never the
//! main station, so it sends a setup only for a choice made in its own menu.

use std::net::SocketAddr;

use ec_client::config::DeviceOverride;
use ec_client::control_api::{
    self, HostSlot, HostStatus, Notice, PrimaryTarget, Request, Response, StationState,
};
use ec_client::setups::{self, Arrangement, Receiver, Roster, Screen, ScreenMode, Side, Stamp, Target};
use ec_core::proto::Fingerprint;
use ec_core::proto::msg::{DeviceEntry, DeviceInfo, Setup, SetupAction};
use serde::{Deserialize, Serialize};

use crate::session::parse_host_address;

/// What the tablet keeps across restarts (`setups.json` in the app state).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub device: DeviceOverride,
    pub devices: Roster,
    pub screens: Arrangement,
    /// Whether the app keeps a connection to every paired host (Start / Stop).
    pub running: bool,
}

impl Default for Saved {
    fn default() -> Self {
        Saved {
            device: DeviceOverride::default(),
            devices: Roster::default(),
            screens: Arrangement::new(),
            running: true,
        }
    }
}

/// How the viewer shows a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Show {
    /// The host's main display as its station (`View`).
    View,
    /// The host's main display beside its owner (`Mirror`).
    Mirror,
    /// An extra screen of the host at this place, on this side of its main display (`Extend`).
    Extend { place: u8, side: Side },
    /// The mode last chosen for this host on this device.
    Last,
}

/// Who asked: the menu on this device, or a setup from another device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Manual,
    Remote,
}

/// What the app does after a request or a received setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Send this setup to every connected host.
    Send(Setup),
    /// Open the viewer on `host`.
    Open { host: Fingerprint, show: Show, origin: Origin },
    /// Close the viewer and go back to the menu.
    Close,
    /// One line for the user.
    Notice(String),
    /// Connect to every paired host (Start) or drop those connections (Stop).
    Links(bool),
    /// This device's description changed: the connections announce it again.
    Announce,
    /// Pair with the host at `address`.
    Pair { address: SocketAddr, pin: String },
}

/// A paired host as the menu lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedHost {
    pub fingerprint: Fingerprint,
    pub name: String,
    pub address: SocketAddr,
    pub connected: bool,
    pub status: HostStatus,
    pub last_seen_ms: Option<u64>,
    /// Plain words for a refusal.
    pub reason: Option<String>,
}

/// The line for a host this device has not paired.
pub fn not_paired(label: &str) -> String {
    format!("Setup {label}: that host is not paired here")
}

pub struct Tablet {
    detected: DeviceInfo,
    pub device: DeviceInfo,
    pub saved: Saved,
    receiver: Receiver,
    /// The host the main station shows, as last heard in a setup whose screens follow it.
    main_shown: Option<Fingerprint>,
    /// The latest failed switch (set by the controller), until the next one that works.
    pub notice: Option<Notice>,
}

impl Tablet {
    pub fn new(detected: DeviceInfo, saved: Saved) -> Self {
        let device = control_api::effective_device_info(detected.clone(), &saved.device);
        Tablet { detected, device, saved, receiver: Receiver::new(), main_shown: None, notice: None }
    }

    /// The side of the host's main display this device's extra screen goes, from its own
    /// entry in the arrangement (right when it has none).
    pub fn own_side(&self) -> Side {
        self.saved.screens.get(&self.device.name).map_or(Side::Right, |s| s.side)
    }

    /// The description as detected, before the user's overrides.
    pub fn detected(&self) -> &DeviceInfo {
        &self.detected
    }

    /// The state the menu shows. `showing` is the host the viewer shows, if any.
    pub fn state(&self, hosts: &[PairedHost], showing: Option<Fingerprint>) -> StationState {
        StationState {
            device: self.device.clone(),
            roster: self.saved.devices.clone(),
            arrangement: self.saved.screens.clone(),
            primary: showing.map_or(PrimaryTarget::This, PrimaryTarget::Host),
            running: self.saved.running,
            // The tablet has no host slots or hotkeys; hosts are numbered in pairing order.
            local_slot: 0,
            hosts: hosts
                .iter()
                .enumerate()
                .map(|(i, h)| HostSlot {
                    slot: u8::try_from(i + 1).unwrap_or(u8::MAX),
                    name: h.name.clone(),
                    address: h.address,
                    fingerprint: h.fingerprint,
                    connected: h.connected,
                    status: h.status,
                    last_seen_ms: h.last_seen_ms,
                    reason: h.reason.clone(),
                })
                .collect(),
            notice: self.notice.clone(),
        }
    }

    /// The host a following screen goes to: the main station's when known, else the one
    /// this device shows.
    fn follow_host(&self, showing: Option<Fingerprint>) -> Option<Fingerprint> {
        self.main_shown.or(showing)
    }

    fn send(&mut self, setup: Setup, effects: &mut Vec<Effect>) {
        self.receiver.mark_applied(&setup);
        effects.push(Effect::Send(setup));
    }

    /// What this device does for its own screen set to `screen` from its menu.
    fn own_screen(&self, screen: Screen, showing: Option<Fingerprint>) -> Option<Effect> {
        let host = match screen.target {
            Target::Stay(host) => Some(host),
            Target::Follow => self.follow_host(showing),
        };
        match (screen.mode, host) {
            (ScreenMode::Off, _) => Some(Effect::Close),
            (ScreenMode::Mirror, Some(host)) => {
                Some(Effect::Open { host, show: Show::Mirror, origin: Origin::Manual })
            }
            (ScreenMode::Extend, Some(host)) => Some(Effect::Open {
                host,
                show: Show::Extend { place: screen.place, side: screen.side },
                origin: Origin::Manual,
            }),
            // Set only by `show`, which opens the viewer itself.
            (ScreenMode::View, Some(host)) => {
                Some(Effect::Open { host, show: Show::View, origin: Origin::Manual })
            }
            (_, None) => None,
        }
    }

    fn check_paired(hosts: &[PairedHost], host: Fingerprint) -> Result<(), String> {
        if hosts.iter().any(|h| h.fingerprint == host) {
            Ok(())
        } else {
            Err("that host is not paired here".into())
        }
    }

    /// The effect of one request. `hosts` are the paired hosts, `showing` the host the
    /// viewer shows. The caller saves [`Tablet::saved`] when it changed and runs the effects.
    pub fn dispatch(
        &mut self,
        request: Request,
        hosts: &[PairedHost],
        showing: Option<Fingerprint>,
        stamp: Stamp,
    ) -> (Response, Vec<Effect>) {
        let mut effects = Vec::new();
        match self.apply(request, hosts, showing, stamp, &mut effects) {
            Ok(response) => (response, effects),
            Err(message) => (Response::error(message), Vec::new()),
        }
    }

    fn apply(
        &mut self,
        request: Request,
        hosts: &[PairedHost],
        showing: Option<Fingerprint>,
        stamp: Stamp,
        effects: &mut Vec<Effect>,
    ) -> Result<Response, String> {
        let me = self.device.name.clone();
        match request {
            Request::State => return Ok(Response::State(self.state(hosts, showing))),
            Request::Start => {
                self.saved.running = true;
                effects.push(Effect::Links(true));
            }
            Request::Stop => {
                self.saved.running = false;
                effects.push(Effect::Close);
                effects.push(Effect::Links(false));
            }
            Request::Primary { host: PrimaryTarget::This } => effects.push(Effect::Close),
            Request::Primary { host: PrimaryTarget::Host(host) } => {
                Self::check_paired(hosts, host)?;
                effects.push(Effect::Open { host, show: Show::Last, origin: Origin::Manual });
            }
            Request::ExtendHere { host } => {
                Self::check_paired(hosts, host)?;
                let screen = self.saved.screens.get(&me).copied().unwrap_or_default();
                effects.push(Effect::Open {
                    host,
                    show: Show::Extend { place: screen.place, side: screen.side },
                    origin: Origin::Manual,
                });
            }
            Request::PairExtender { .. } => {
                return Err("Android uses the same pairing for viewing and extending.".into());
            }
            Request::Screen { name, mode, place, target, side } => {
                let mut next = self.saved.screens.clone();
                let setup = control_api::apply_screen(
                    &mut next,
                    &name,
                    Screen { mode, place, target, side },
                    self.follow_host(showing),
                    stamp,
                )?;
                if name == me {
                    if let Target::Stay(host) = target
                        && mode != ScreenMode::Off
                    {
                        Self::check_paired(hosts, host)?;
                    }
                    effects.extend(self.own_screen(next[&name], showing));
                }
                self.saved.screens = next;
                if let Some(setup) = setup {
                    self.send(setup, effects);
                }
            }
            Request::Screens { screens } => {
                let mut next = self.saved.screens.clone();
                let setup =
                    control_api::apply_screens(&mut next, &screens, self.follow_host(showing), stamp)?;
                if screens.iter().any(|s| s.name == me) {
                    effects.extend(self.own_screen(next[&me], showing));
                }
                self.saved.screens = next;
                if let Some(setup) = setup {
                    self.send(setup, effects);
                }
            }
            Request::Show { name, host } => {
                if name == me {
                    Self::check_paired(hosts, host)?;
                }
                let mut next = self.saved.screens.clone();
                let setup = control_api::apply_show(&mut next, &name, host, self.main_shown, stamp)?;
                if name == me {
                    // Home's Open is a one-off visit, like Extend here. Publishing
                    // it would replace a pinned display on every other station.
                    let show = match setup.assignments[0].action {
                        SetupAction::Mirror { .. } => Show::Mirror,
                        _ => Show::View,
                    };
                    effects.push(Effect::Open { host, show, origin: Origin::Manual });
                } else {
                    self.saved.screens = next;
                    self.send(setup, effects);
                }
            }
            Request::Rename { name } => {
                let changed = control_api::apply_rename(&mut self.device, &mut self.saved.device, &name)?;
                if changed {
                    effects.push(Effect::Announce);
                }
            }
            Request::ChangeProduct { name, product } => {
                let change = control_api::apply_change_product(
                    &mut self.device,
                    &mut self.saved.device,
                    &mut self.saved.devices,
                    &name,
                    product,
                )?;
                if change.own_device {
                    effects.push(Effect::Announce);
                }
            }
            Request::PairHost { address, pin } => {
                if !control_api::valid_pin(pin.trim()) {
                    return Err("the PIN must be 6 digits".into());
                }
                let address = parse_host_address(&address).map_err(|e| e.0)?;
                effects.push(Effect::Pair { address, pin: pin.trim().to_owned() });
            }
        }
        Ok(Response::Ok)
    }

    /// A setup from another device: the arrangement follows it, and an assignment for this
    /// device opens or closes the viewer. An older or repeated setup does nothing.
    pub fn receive(&mut self, setup: &Setup, hosts: &[PairedHost]) -> Vec<Effect> {
        if !self.receiver.accept(setup) {
            return Vec::new();
        }
        setups::update_arrangement(&mut self.saved.screens, setup);
        for a in &setup.assignments {
            if let SetupAction::Mirror { host, follow: true }
            | SetupAction::Extend { host, follow: true, .. } = a.action
            {
                self.main_shown = Some(host);
            }
        }
        let Some(mine) = setup.assignments.iter().find(|a| a.device == self.device.name) else {
            return Vec::new();
        };
        let (host, show) = match mine.action {
            SetupAction::Desktop => return vec![Effect::Close],
            SetupAction::View { host } => (host, Show::View),
            SetupAction::Mirror { host, .. } => (host, Show::Mirror),
            // The arrangement already took the setup's side, or kept this device's own when the
            // setup carries none.
            SetupAction::Extend { host, place, .. } => (host, Show::Extend { place, side: self.own_side() }),
        };
        if !hosts.iter().any(|h| h.fingerprint == host) {
            return vec![Effect::Notice(not_paired(&setup.label))];
        }
        vec![Effect::Open { host, show, origin: Origin::Remote }]
    }

    /// Merges a host's `Devices`; true when the roster changed.
    pub fn merge_devices(&mut self, entries: &[DeviceEntry]) -> bool {
        let before = self.saved.devices.clone();
        self.saved.devices.merge(entries);
        self.saved.devices != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_client::control_api::ScreenChange;
    use ec_core::proto::msg::{Assignment, device_caps, os_code, product_code};

    const A: Fingerprint = [0xa1; 32];
    const B: Fingerprint = [0xb2; 32];
    const C: Fingerprint = [0xc3; 32];
    const STAMP: Stamp = Stamp { issued_ms: 1000, nonce: 1 };

    fn tablet() -> Tablet {
        let detected = DeviceInfo {
            name: "tab".into(),
            os: os_code::ANDROID,
            product: product_code::TABLET,
            caps: device_caps::OWN_SCREEN | device_caps::EXTEND | device_caps::STATION,
            sure: true,
        };
        Tablet::new(detected, Saved::default())
    }

    fn hosts() -> Vec<PairedHost> {
        [(A, "mac"), (B, "pc")]
            .into_iter()
            .map(|(fingerprint, name)| PairedHost {
                fingerprint,
                name: name.into(),
                address: "100.64.0.1:47900".parse().unwrap(),
                connected: fingerprint == A,
                status: if fingerprint == A { HostStatus::Online } else { HostStatus::Refused },
                last_seen_ms: None,
                reason: (fingerprint != A).then(|| "refused".to_owned()),
            })
            .collect()
    }

    fn setup(issued_ms: u64, assignments: Vec<(&str, SetupAction)>) -> Setup {
        Setup {
            issued_ms,
            nonce: 7,
            label: "test".into(),
            assignments: assignments
                .into_iter()
                .map(|(device, action)| Assignment { device: device.into(), action })
                .collect(),
        }
    }

    fn run(t: &mut Tablet, request: Request, showing: Option<Fingerprint>) -> (Response, Vec<Effect>) {
        t.dispatch(request, &hosts(), showing, STAMP)
    }

    #[test]
    fn state_lists_paired_hosts_and_the_host_shown() {
        let t = tablet();
        let (response, effects) = t.clone_state(Some(B));
        assert!(effects.is_empty());
        let Response::State(state) = response else { panic!("{response:?}") };
        assert_eq!(state.primary, PrimaryTarget::Host(B));
        assert!(state.running);
        assert_eq!(state.device.name, "tab");
        let slots: Vec<_> =
            state.hosts.iter().map(|h| (h.slot, h.name.as_str(), h.connected, h.status)).collect();
        assert_eq!(slots, [(1, "mac", true, HostStatus::Online), (2, "pc", false, HostStatus::Refused)]);
        assert_eq!(state.hosts[1].reason.as_deref(), Some("refused"));
        let (response, _) = t.clone_state(None);
        let Response::State(state) = response else { panic!() };
        assert_eq!(state.primary, PrimaryTarget::This);
    }

    impl Tablet {
        fn clone_state(&self, showing: Option<Fingerprint>) -> (Response, Vec<Effect>) {
            let mut copy = Tablet::new(self.detected.clone(), self.saved.clone());
            copy.dispatch(Request::State, &hosts(), showing, STAMP)
        }
    }

    #[test]
    fn start_and_stop_keep_the_choice_and_stop_closes_the_viewer() {
        let mut t = tablet();
        assert_eq!(
            run(&mut t, Request::Stop, None),
            (Response::Ok, vec![Effect::Close, Effect::Links(false)])
        );
        assert!(!t.saved.running);
        assert_eq!(run(&mut t, Request::Start, None), (Response::Ok, vec![Effect::Links(true)]));
        assert!(t.saved.running);
    }

    #[test]
    fn primary_opens_a_paired_host_with_its_last_mode_or_closes() {
        let mut t = tablet();
        let (r, e) = run(&mut t, Request::Primary { host: PrimaryTarget::Host(A) }, None);
        assert_eq!(r, Response::Ok);
        assert_eq!(e, [Effect::Open { host: A, show: Show::Last, origin: Origin::Manual }]);
        assert_eq!(run(&mut t, Request::Primary { host: PrimaryTarget::This }, Some(A)).1, [Effect::Close]);
        let (r, e) = run(&mut t, Request::Primary { host: PrimaryTarget::Host(C) }, None);
        assert!(matches!(r, Response::Error { .. }) && e.is_empty());
    }

    #[test]
    fn screen_for_this_device_opens_the_viewer_and_sends_the_setup() {
        let mut t = tablet();
        let extend = Request::Screen {
            name: "tab".into(),
            mode: ScreenMode::Extend,
            place: 3,
            target: Target::Stay(B),
            side: Side::Right,
        };
        let (r, e) = run(&mut t, extend, Some(A));
        assert_eq!(r, Response::Ok);
        assert_eq!(
            e[0],
            Effect::Open {
                host: B,
                show: Show::Extend { place: 3, side: Side::Right },
                origin: Origin::Manual
            }
        );
        let Effect::Send(sent) = &e[1] else { panic!("{e:?}") };
        assert_eq!(
            sent.assignments[0].action,
            SetupAction::Extend { host: B, place: 3, follow: false, side: Some(Side::Right) }
        );
        assert_eq!(
            t.saved.screens["tab"],
            Screen { mode: ScreenMode::Extend, place: 3, target: Target::Stay(B), side: Side::Right }
        );
        // Our own setup coming back from the host does nothing.
        assert!(t.receive(sent, &hosts()).is_empty());

        let mirror = Request::Screen {
            name: "tab".into(),
            mode: ScreenMode::Mirror,
            place: 2,
            target: Target::Stay(A),
            side: Side::Right,
        };
        assert_eq!(
            run(&mut t, mirror, None).1[0],
            Effect::Open { host: A, show: Show::Mirror, origin: Origin::Manual }
        );
        let off = Request::Screen {
            name: "tab".into(),
            mode: ScreenMode::Off,
            place: 2,
            target: Target::Follow,
            side: Side::Right,
        };
        assert_eq!(run(&mut t, off, Some(A)).1[0], Effect::Close);
        // A stay host that is not paired here is refused and nothing changes.
        let before = t.saved.clone();
        let bad = Request::Screen {
            name: "tab".into(),
            mode: ScreenMode::Extend,
            place: 2,
            target: Target::Stay(C),
            side: Side::Right,
        };
        let (r, e) = run(&mut t, bad, None);
        assert!(matches!(r, Response::Error { .. }) && e.is_empty());
        assert_eq!(t.saved, before);
    }

    #[test]
    fn screen_for_another_device_only_sends_and_follows_the_main_station() {
        let mut t = tablet();
        // The main station shows A: heard from a setup whose screens follow it.
        let heard = setup(
            500,
            vec![(
                "laptop",
                SetupAction::Extend { host: A, place: 2, follow: true, side: Some(Side::Right) },
            )],
        );
        assert!(t.receive(&heard, &hosts()).is_empty());
        let req = Request::Screen {
            name: "laptop".into(),
            mode: ScreenMode::Mirror,
            place: 2,
            target: Target::Follow,
            side: Side::Right,
        };
        let (r, e) = run(&mut t, req, Some(B));
        assert_eq!(r, Response::Ok);
        let [Effect::Send(sent)] = e.as_slice() else { panic!("{e:?}") };
        assert_eq!(sent.assignments[0].action, SetupAction::Mirror { host: A, follow: true });
        // Nothing known to follow: saved, not sent.
        let mut fresh = tablet();
        let req = Request::Screen {
            name: "laptop".into(),
            mode: ScreenMode::Extend,
            place: 2,
            target: Target::Follow,
            side: Side::Right,
        };
        assert_eq!(run(&mut fresh, req, None), (Response::Ok, vec![]));
        assert_eq!(fresh.saved.screens["laptop"].mode, ScreenMode::Extend);
    }

    #[test]
    fn screens_include_this_device_once() {
        let mut t = tablet();
        let change = |name: &str, mode, target| ScreenChange {
            name: name.into(),
            mode,
            place: 2,
            target,
            side: Side::Right,
        };
        let req = Request::Screens {
            screens: vec![
                change("laptop", ScreenMode::Off, Target::Follow),
                change("tab", ScreenMode::Extend, Target::Stay(A)),
            ],
        };
        let (r, e) = run(&mut t, req, None);
        assert_eq!(r, Response::Ok);
        assert_eq!(
            e[0],
            Effect::Open {
                host: A,
                show: Show::Extend { place: 2, side: Side::Right },
                origin: Origin::Manual
            }
        );
        let Effect::Send(sent) = &e[1] else { panic!() };
        assert_eq!(sent.assignments.len(), 2);
    }

    #[test]
    fn show_is_view_or_mirror_of_what_the_main_station_shows() {
        let mut t = tablet();
        let (r, e) = run(&mut t, Request::Show { name: "tab".into(), host: A }, None);
        assert_eq!(r, Response::Ok);
        assert_eq!(e[0], Effect::Open { host: A, show: Show::View, origin: Origin::Manual });
        // A main station announces its current display.
        let heard = setup(
            2000,
            vec![(
                "laptop",
                SetupAction::Extend { host: B, place: 2, follow: true, side: Some(Side::Right) },
            )],
        );
        t.receive(&heard, &hosts());
        let e = run(&mut t, Request::Show { name: "tab".into(), host: B }, None).1;
        assert_eq!(e[0], Effect::Open { host: B, show: Show::Mirror, origin: Origin::Manual });
        // Another device: the setup only.
        let e = run(&mut t, Request::Show { name: "laptop".into(), host: C }, None).1;
        assert!(matches!(e.as_slice(), [Effect::Send(_)]));
        // This device and an unpaired host: refused.
        assert!(matches!(
            run(&mut t, Request::Show { name: "tab".into(), host: C }, None).0,
            Response::Error { .. }
        ));
    }

    #[test]
    fn opening_another_computer_leaves_the_pinned_display_intact() {
        let mut t = tablet();
        let screen = Request::Screen {
            name: "tab".into(),
            mode: ScreenMode::Extend,
            place: 3,
            side: Side::Left,
            target: Target::Stay(A),
        };
        assert_eq!(run(&mut t, screen, None).0, Response::Ok);
        let before = t.saved.screens.clone();
        let (r, effects) = run(&mut t, Request::Show { name: "tab".into(), host: B }, Some(A));
        assert_eq!(r, Response::Ok);
        assert_eq!(effects, [Effect::Open { host: B, show: Show::View, origin: Origin::Manual }]);
        assert_eq!(t.saved.screens, before);
    }

    #[test]
    fn rename_and_product_change_this_device_and_announce_it() {
        let mut t = tablet();
        let (r, e) = run(&mut t, Request::Rename { name: "den-tab".into() }, None);
        assert_eq!((r, e), (Response::Ok, vec![Effect::Announce]));
        assert_eq!(t.device.name, "den-tab");
        assert_eq!(t.saved.device.name.as_deref(), Some("den-tab"));
        assert_eq!(run(&mut t, Request::Rename { name: "den-tab".into() }, None).1, []);
        assert!(matches!(
            run(&mut t, Request::Rename { name: "Bad Name".into() }, None).0,
            Response::Error { .. }
        ));

        let (r, e) = run(
            &mut t,
            Request::ChangeProduct { name: "den-tab".into(), product: product_code::PHONE },
            None,
        );
        assert_eq!((r, e), (Response::Ok, vec![Effect::Announce]));
        assert_eq!(t.device.product, product_code::PHONE);
        // Kept across a restart through the saved overrides.
        let again = Tablet::new(t.detected().clone(), t.saved.clone());
        assert_eq!((again.device.name.as_str(), again.device.product), ("den-tab", product_code::PHONE));
        // Another device must be remembered.
        assert!(matches!(
            run(
                &mut t,
                Request::ChangeProduct { name: "nobody".into(), product: product_code::LAPTOP },
                None
            )
            .0,
            Response::Error { .. }
        ));
    }

    #[test]
    fn pair_host_checks_the_pin_and_address_before_pairing() {
        let mut t = tablet();
        let ok = Request::PairHost { address: "100.64.0.9".into(), pin: "123456".into() };
        assert_eq!(
            run(&mut t, ok, None).1,
            [Effect::Pair { address: "100.64.0.9:47900".parse().unwrap(), pin: "123456".into() }]
        );
        for (address, pin) in [("100.64.0.9", "12345"), ("not an ip", "123456")] {
            let (r, e) = run(&mut t, Request::PairHost { address: address.into(), pin: pin.into() }, None);
            assert!(matches!(r, Response::Error { .. }) && e.is_empty(), "{address} {pin}");
        }
    }

    #[test]
    fn received_setups_open_close_or_say_the_host_is_not_paired() {
        let mut t = tablet();
        let e = t.receive(&setup(10, vec![("tab", SetupAction::View { host: A })]), &hosts());
        assert_eq!(e, [Effect::Open { host: A, show: Show::View, origin: Origin::Remote }]);
        let e = t.receive(
            &setup(
                11,
                vec![(
                    "tab",
                    SetupAction::Extend { host: B, place: 3, follow: true, side: Some(Side::Right) },
                )],
            ),
            &hosts(),
        );
        assert_eq!(
            e,
            [Effect::Open {
                host: B,
                show: Show::Extend { place: 3, side: Side::Right },
                origin: Origin::Remote
            }]
        );
        assert_eq!(
            t.saved.screens["tab"],
            Screen { mode: ScreenMode::Extend, place: 3, target: Target::Follow, side: Side::Right }
        );
        let e =
            t.receive(&setup(12, vec![("tab", SetupAction::Mirror { host: A, follow: false })]), &hosts());
        assert_eq!(e, [Effect::Open { host: A, show: Show::Mirror, origin: Origin::Remote }]);
        assert_eq!(t.receive(&setup(13, vec![("tab", SetupAction::Desktop)]), &hosts()), [Effect::Close]);
        let e = t.receive(&setup(14, vec![("tab", SetupAction::View { host: C })]), &hosts());
        assert_eq!(e, [Effect::Notice("Setup test: that host is not paired here".into())]);
        // Older, repeated and other devices' setups do nothing for this device.
        assert!(t.receive(&setup(12, vec![("tab", SetupAction::View { host: A })]), &hosts()).is_empty());
        assert!(t.receive(&setup(14, vec![("tab", SetupAction::View { host: A })]), &hosts()).is_empty());
        assert!(t.receive(&setup(15, vec![("laptop", SetupAction::Desktop)]), &hosts()).is_empty());
        assert_eq!(t.saved.screens["laptop"].mode, ScreenMode::Off);
    }

    #[test]
    fn devices_merge_into_the_roster() {
        let mut t = tablet();
        let laptop = DeviceInfo {
            name: "laptop".into(),
            os: os_code::LINUX,
            product: product_code::LAPTOP,
            caps: device_caps::OWN_SCREEN | device_caps::EXTEND,
            sure: true,
        };
        let entries = [DeviceEntry { fingerprint: C, info: laptop }];
        assert!(t.merge_devices(&entries));
        assert!(!t.merge_devices(&entries));
        assert!(t.saved.devices.get("laptop").is_some());
    }

    #[test]
    fn saved_state_reads_back_and_defaults_to_running() {
        let saved: Saved = serde_json::from_str("{}").unwrap();
        assert!(saved.running);
        let mut t = tablet();
        run(&mut t, Request::Rename { name: "den-tab".into() }, None);
        let json = serde_json::to_string(&t.saved).unwrap();
        assert_eq!(serde_json::from_str::<Saved>(&json).unwrap(), t.saved);
    }
}
