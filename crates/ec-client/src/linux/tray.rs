//! The station's tray icon (StatusNotifierItem, shown by quickshell on Omarchy): Start and
//! Stop, which host to show, and the settings (resolution, bitrate, vsync, switch shortcuts).
//! Every choice becomes a [`Request`] for the UI thread, like `ecran-comun station ...`.

use std::sync::mpsc as std_mpsc;
use std::time::Instant;

use ksni::TrayMethods;
use ksni::menu::{CheckmarkItem, MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};

use super::control::{Reply, Request};
use crate::config::{HotkeyScheme, Resolution};
use crate::network::Wake;
use crate::settings::{self, BITRATES, Devices, RESOLUTIONS, bitrate_label};

/// What the menu shows; the station sends a new one whenever it changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub running: bool,
    pub local: u8,
    /// The slot on screen (`local` for this machine's desktop).
    pub shown: u8,
    pub hosts: Vec<(u8, String)>,
    pub resolution: Resolution,
    pub max_mbps: u32,
    pub present_without_vsync: bool,
    pub hotkeys: Option<HotkeyScheme>,
    pub devices: Devices,
    /// Selected options in the audio submenus (None: a saved device that is gone).
    pub output: Option<usize>,
    pub input: Option<usize>,
    /// Hosts with an extra (virtual) display this screen can show, and the one shown now.
    pub extendable: Vec<(u8, String)>,
    pub extending: Option<u8>,
}

struct Tray {
    state: State,
    requests: std_mpsc::Sender<(Request, Reply)>,
    wake: Wake,
}

impl Tray {
    fn send(&self, request: Request) {
        // The answer is not awaited: an error shows as a desktop notification.
        let (reply, _answer) = tokio::sync::oneshot::channel();
        if self.requests.send((request, reply)).is_ok() {
            (self.wake)();
        }
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "ecran-comun".into()
    }

    fn title(&self) -> String {
        "Ecran comun".into()
    }

    fn icon_name(&self) -> String {
        if self.state.running { "video-display" } else { "video-display-symbolic" }.into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let extending =
            self.state.extending.and_then(|e| self.state.hosts.iter().find(|(slot, _)| *slot == e));
        let shown = if !self.state.running {
            "stopped".to_owned()
        } else if let Some((_, name)) = extending {
            format!("extending {name}")
        } else if self.state.shown == self.state.local {
            "showing this machine".to_owned()
        } else {
            let name = self.state.hosts.iter().find(|(slot, _)| *slot == self.state.shown);
            format!("showing {}", name.map_or("a host", |(_, name)| name.as_str()))
        };
        ksni::ToolTip { title: format!("Ecran comun: {shown}"), ..Default::default() }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let s = &self.state;
        let mut slots: Vec<(u8, String)> = s.hosts.clone();
        slots.push((s.local, "This machine".into()));
        slots.sort();
        // Nothing in this list while the extender screen is shown.
        let shown = slots.iter().position(|(slot, _)| *slot == s.shown).unwrap_or(usize::MAX);
        let resolution = RESOLUTIONS.iter().position(|(r, _)| *r == s.resolution).unwrap_or(0);
        let bitrate = BITRATES.iter().position(|b| *b == s.max_mbps).unwrap_or(BITRATES.len());
        let hotkeys = s.hotkeys.and_then(|h| HotkeyScheme::ALL.iter().position(|x| *x == h));
        let mut bitrate_items: Vec<RadioItem> =
            BITRATES.iter().map(|b| RadioItem { label: bitrate_label(*b), ..Default::default() }).collect();
        if bitrate == BITRATES.len() {
            bitrate_items.push(RadioItem {
                label: format!("{} Mbit/s (settings file)", s.max_mbps),
                enabled: false,
                ..Default::default()
            });
        }
        let mut hotkey_items: Vec<RadioItem> = HotkeyScheme::ALL
            .iter()
            .map(|h| RadioItem { label: h.label().into(), ..Default::default() })
            .collect();
        if hotkeys.is_none() {
            hotkey_items.push(RadioItem {
                label: "Custom (settings file)".into(),
                enabled: false,
                ..Default::default()
            });
        }
        let slot_list = slots.clone();
        let (outputs, inputs) = (s.devices.outputs.clone(), s.devices.inputs.clone());
        let mut items: Vec<MenuItem<Self>> = vec![
            StandardItem {
                label: if s.running { "Stop".into() } else { "Start".into() },
                activate: Box::new(|this: &mut Self| {
                    this.send(if this.state.running { Request::Stop } else { Request::Start })
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            RadioGroup {
                selected: shown,
                select: Box::new(move |this: &mut Self, index| {
                    if let Some((slot, _)) = slot_list.get(index) {
                        this.send(Request::Switch(*slot, Instant::now()));
                    }
                }),
                options: slots
                    .iter()
                    .map(|(slot, name)| RadioItem {
                        label: format!("{slot}: {}", name.replace('_', "__")),
                        enabled: s.running,
                        ..Default::default()
                    })
                    .collect(),
            }
            .into(),
            MenuItem::Separator,
        ];
        // "Extend Mac": this screen becomes the host's second screen.
        for (slot, name) in &s.extendable {
            let (slot, extending) = (*slot, s.extending == Some(*slot));
            items.push(
                CheckmarkItem {
                    label: format!("Extend {}", name.replace('_', "__")),
                    checked: extending,
                    enabled: s.running,
                    activate: Box::new(move |this: &mut Self| {
                        this.send(if extending {
                            Request::Switch(this.state.local, Instant::now())
                        } else {
                            Request::Extend(slot)
                        })
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        if !s.extendable.is_empty() {
            items.push(MenuItem::Separator);
        }
        items.extend([
            SubMenu {
                label: "Resolution".into(),
                submenu: vec![
                    RadioGroup {
                        selected: resolution,
                        select: Box::new(|this: &mut Self, index| {
                            if let Some((r, _)) = RESOLUTIONS.get(index) {
                                this.send(Request::SetResolution(*r));
                            }
                        }),
                        options: RESOLUTIONS
                            .iter()
                            .map(|(_, label)| RadioItem { label: (*label).into(), ..Default::default() })
                            .collect(),
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Bitrate".into(),
                submenu: vec![
                    RadioGroup {
                        selected: bitrate,
                        select: Box::new(|this: &mut Self, index| {
                            if let Some(b) = BITRATES.get(index) {
                                this.send(Request::SetMaxMbps(*b));
                            }
                        }),
                        options: bitrate_items,
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Vsync".into(),
                submenu: vec![
                    RadioGroup {
                        selected: if s.present_without_vsync { 0 } else { 1 },
                        select: Box::new(|this: &mut Self, index| {
                            this.send(Request::SetPresentWithoutVsync(index == 0));
                        }),
                        options: ["Present at once", "Wait for vsync"]
                            .into_iter()
                            .map(|label| RadioItem { label: label.into(), ..Default::default() })
                            .collect(),
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Switch shortcuts".into(),
                submenu: vec![
                    RadioGroup {
                        selected: hotkeys.unwrap_or(HotkeyScheme::ALL.len()),
                        select: Box::new(|this: &mut Self, index| {
                            if let Some(h) = HotkeyScheme::ALL.get(index) {
                                this.send(Request::SetHotkeys(*h));
                            }
                        }),
                        options: hotkey_items,
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Audio output".into(),
                submenu: vec![
                    RadioGroup {
                        selected: s.output.unwrap_or(usize::MAX),
                        // The list this menu was built from, not a newer one.
                        select: Box::new(move |this: &mut Self, index| {
                            let key = match index {
                                0 => None,
                                i => match outputs.get(i - 1) {
                                    Some((key, _)) => Some(key.clone()),
                                    None => return,
                                },
                            };
                            this.send(Request::SetAudioOutput(key));
                        }),
                        options: settings::output_options(&s.devices)
                            .into_iter()
                            .map(|label| RadioItem { label: label.replace('_', "__"), ..Default::default() })
                            .collect(),
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: settings::MIC_TITLE.into(),
                submenu: vec![
                    RadioGroup {
                        selected: s.input.unwrap_or(usize::MAX),
                        select: Box::new(move |this: &mut Self, index| {
                            let key = match index {
                                0 => None,
                                1 => Some(crate::config::MIC_OFF.to_owned()),
                                i => match inputs.get(i - 2) {
                                    Some((key, _)) => Some(key.clone()),
                                    None => return,
                                },
                            };
                            this.send(Request::SetAudioInput(key));
                        }),
                        options: settings::input_options(&s.devices)
                            .into_iter()
                            .map(|label| RadioItem { label: label.replace('_', "__"), ..Default::default() })
                            .collect(),
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Open settings file".into(),
                activate: Box::new(|this: &mut Self| this.send(Request::OpenConfig)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|this: &mut Self| this.send(Request::Quit)),
                ..Default::default()
            }
            .into(),
        ]);
        items
    }
}

/// The running tray icon.
pub struct TrayIcon {
    handle: ksni::Handle<Tray>,
    /// The latest state; one task applies it to the menu in order.
    latest: tokio::sync::watch::Sender<State>,
}

impl TrayIcon {
    /// Registers the icon. Call inside the runtime. Fails when no tray host runs.
    pub async fn spawn(
        state: State,
        requests: std_mpsc::Sender<(Request, Reply)>,
        wake: Wake,
    ) -> Result<Self, String> {
        let (latest, mut changes) = tokio::sync::watch::channel(state.clone());
        let handle = Tray { state, requests, wake }.spawn().await.map_err(|e| e.to_string())?;
        let menu = handle.clone();
        tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                let state = changes.borrow_and_update().clone();
                if menu.update(|tray: &mut Tray| tray.state = state).await.is_none() {
                    break;
                }
            }
        });
        Ok(Self { handle, latest })
    }

    /// Sends `state` to the menu if it changed.
    pub fn update(&mut self, state: State) {
        self.latest.send_if_modified(|latest| {
            let changed = *latest != state;
            *latest = state;
            changed
        });
    }

    /// Removes the icon; await the result to know it is gone.
    pub fn shutdown(&self) -> ksni::ShutdownAwaiter {
        self.handle.shutdown()
    }
}
