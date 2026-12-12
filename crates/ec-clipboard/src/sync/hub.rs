use std::hash::Hash;
use std::path::PathBuf;

use ec_core::client::{ClientEvent, ClipboardSender};
use tokio::sync::mpsc;

use super::{Job, Notice, StationClip};

/// Where the hub hands a notice instead of showing it with the desktop's own helper.
pub type ShowNotice = Box<dyn Fn(Notice) + Send + 'static>;

enum Command<K> {
    SetPeer { slot: K, peer: ClipboardSender, mirrored: Option<Option<K>> },
    RemovePeer(K),
    SwitchTo(Option<K>),
    Event(K, Box<ClientEvent>),
}

/// A station's clipboard on its own Tokio task: it owns the OS clipboard and a [`StationClip`],
/// takes the clipboard events of every connection and shows notices. Methods only queue a
/// command, so the UI thread never waits on it. Dropping the hub stops the task.
pub struct ClipboardHub<K> {
    commands: mpsc::UnboundedSender<Command<K>>,
    _task: Job,
}

impl<K: Copy + Eq + Hash + Send + 'static> ClipboardHub<K> {
    /// Start the hub on the current Tokio runtime. `active` is the slot the station shows now
    /// (`None`: its own desktop).
    pub fn start(
        clipboard: Box<dyn crate::OsClipboard>,
        active: Option<K>,
        incoming: PathBuf,
    ) -> std::io::Result<Self> {
        Self::start_with_notices(clipboard, active, incoming, None)
    }

    /// Like [`ClipboardHub::start`], with notices handed to `show` when it is set (a station
    /// with its own place for them, such as a tray). `show` runs on the hub's task: it must
    /// not block.
    pub fn start_with_notices(
        clipboard: Box<dyn crate::OsClipboard>,
        active: Option<K>,
        incoming: PathBuf,
        show: Option<ShowNotice>,
    ) -> std::io::Result<Self> {
        let (mut station, mut notices) = StationClip::new(clipboard, active, incoming)?;
        let (commands, mut input) = mpsc::unbounded_channel();
        let task = Job::spawn(async move {
            loop {
                tokio::select! {
                    command = input.recv() => match command {
                        None => break,
                        Some(Command::SetPeer { slot, peer, mirrored }) => {
                            // A new connection starts without what the old one advertised.
                            station.remove_peer(slot);
                            station.set_peer(slot, peer);
                            if let Some(host) = mirrored {
                                station.set_mirrored(slot, host);
                            }
                        }
                        Some(Command::RemovePeer(slot)) => station.remove_peer(slot),
                        Some(Command::SwitchTo(slot)) => station.switch_to(slot),
                        Some(Command::Event(slot, event)) => station.handle_client_event(slot, &event).await,
                    },
                    alive = station.poll_local() => {
                        if !alive {
                            tracing::warn!("the clipboard watcher stopped; clipboard sync is off");
                            break;
                        }
                    }
                    Some(notice) = notices.recv() => match &show {
                        Some(show) => show(notice),
                        None => {
                            tokio::task::spawn_blocking(move || crate::notify(notice.title, &notice.body));
                        }
                    },
                }
            }
        });
        Ok(Self { commands, _task: task })
    }

    /// The connection of `slot`; replaces an earlier one. `mirrored`: `Some(host_slot)` makes
    /// it a mirrored slot (see [`StationClip::set_mirrored`]). Call it before the connection's
    /// events are passed to [`ClipboardHub::event`].
    pub fn set_peer(&self, slot: K, peer: ClipboardSender, mirrored: Option<Option<K>>) {
        let _ = self.commands.send(Command::SetPeer { slot, peer, mirrored });
    }

    pub fn remove_peer(&self, slot: K) {
        let _ = self.commands.send(Command::RemovePeer(slot));
    }

    /// The slot the station shows now (`None`: its own desktop).
    pub fn switch_to(&self, slot: Option<K>) {
        let _ = self.commands.send(Command::SwitchTo(slot));
    }

    /// Pass any client event of `slot`; only clipboard-related ones are queued.
    pub fn event(&self, slot: K, event: &ClientEvent) {
        if matches!(
            event,
            ClientEvent::Capabilities(_)
                | ClientEvent::Disconnected { .. }
                | ClientEvent::ClipboardText { .. }
                | ClientEvent::ClipboardFiles { .. }
                | ClientEvent::FileReceived(_)
                | ClientEvent::ClipboardBatch { .. }
        ) {
            let _ = self.commands.send(Command::Event(slot, Box::new(event.clone())));
        }
    }
}
