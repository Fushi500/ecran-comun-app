use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use ec_clipboard::sync::HostClip;
use ec_core::host::{Host, HostConfig, HostEvent};
use ecran_comun::Result;

use crate::host_panel::{self, OpenWindow};
use crate::state::State;

const PORT: u16 = 47900;

pub fn parse_address(value: &str) -> Result<SocketAddr> {
    if let Ok(addr) = value.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let ip = value
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .map_err(|_| format!("invalid address {value:?}; use an IP with an optional port"))?;
    Ok(SocketAddr::new(ip, PORT))
}

/// Where the host gets its media and input from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    /// This OS's capture, encode and input backend (checks permissions first).
    Platform,
    /// This OS's capture and encode backend without input injection.
    ViewOnly,
    /// Synthetic frames and audio on every OS.
    Synthetic,
    /// A moving test pattern through the platform HEVC encoder.
    SyntheticHevc,
    /// The picture-quality pattern through the platform HEVC encoder.
    QualityPattern,
}

/// The PIN of an open pairing window, in a file only the user can read. Removed when dropped.
struct PinFile(PathBuf);

impl PinFile {
    fn create(path: PathBuf, pin: &str) -> io::Result<Self> {
        // A leftover from a host that was killed. `create_new` then refuses to follow
        // anything planted at the path.
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        let file_path = Self(path);
        writeln!(file, "{pin}")?;
        Ok(file_path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PinFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Runs the host until SIGINT, SIGTERM or SIGHUP (Ctrl+C on Windows), or until `stop` completes,
/// which ends it the same way.
pub async fn run_until(
    state_dir: Option<PathBuf>,
    bind: Option<SocketAddr>,
    pair: Option<u64>,
    media: Media,
    clipboard: bool,
    output: Option<&str>,
    stop: impl std::future::Future<Output = ()>,
) -> Result<()> {
    // The app must be able to stop its host. Claim the socket before opening
    // the backend, touching another host's PIN or accepting any connections.
    // Standalone hosts can still run headless without a desktop session.
    let (asks_tx, mut asks) = tokio::sync::mpsc::channel::<host_panel::Ask>(8);
    #[cfg(unix)]
    let mut panel_socket = match ec_client::host_control::socket_path()
        .and_then(|path| host_panel::listen(&path, asks_tx))
    {
        Ok(panel) => Some(panel),
        Err(error) if std::env::var_os(ec_client::host_control::REQUIRE_CONTROL_ENV).is_some() => {
            return Err(format!("Could not start screen sharing without host-control.sock ({error}).").into());
        }
        Err(error) => {
            tracing::warn!(%error, "no host-control.sock: the Host panel cannot reach this host");
            None
        }
    };
    #[cfg(not(unix))]
    drop(asks_tx);
    let state = State::open(state_dir)?;
    // Resolve the backend first: a missing permission must stop the host before it listens.
    let backend = match (media, output) {
        #[cfg(target_os = "linux")]
        (Media::Platform | Media::ViewOnly, Some(output)) => {
            ec_host::backend_for_output(output, media == Media::ViewOnly, state.dir())?
        }
        (Media::Platform, _) => ec_host::backend_for_os(false, state.dir())?,
        (Media::ViewOnly, _) => ec_host::backend_for_os(true, state.dir())?,
        (Media::Synthetic, _) => ec_host::synthetic_backend(),
        (Media::SyntheticHevc, _) => ec_host::synthetic_hevc_backend()?,
        (Media::QualityPattern, _) => ec_host::quality_pattern_backend()?,
    };
    // Every interface by default: devices on the same LAN and over Tailscale both reach
    // it, and the transport refuses any source outside private networks.
    let bind = bind.unwrap_or(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), PORT));
    // Report the connector opened by the backend, including the default chosen
    // without an explicit --output. This is local UI state, not a wire change.
    let shared_output = if cfg!(target_os = "linux") && matches!(media, Media::Platform | Media::ViewOnly) {
        backend.displays.iter().find(|display| !display.is_virtual).map(|display| display.name.clone())
    } else {
        None
    };
    // A PIN file left by a host that was killed belongs to a window that is gone.
    let _ = fs::remove_file(state.pairing_pin_path());
    let mut config = HostConfig::synthetic(backend.displays, state.incoming());
    config.backend = backend.media;
    config.input = Some(backend.input);
    // A host started in its own delegated cgroup runs at normal priority while a station
    // watches it and at the lowest while nobody does.
    #[cfg(target_os = "linux")]
    if let Some(priority) = ec_platform::linux::priority::HostPriority::start() {
        config.on_watched = Some(std::sync::Arc::new(move |watched| priority.set_active(watched)));
    }
    // On macOS, a single owner toggles PRIO_DARWIN_BG so an idle host stays out of the way
    // of builds/agents and returns to normal priority as soon as a station watches it.
    #[cfg(target_os = "macos")]
    {
        config.on_watched = Some(std::sync::Arc::new(|watched| {
            let status = ec_platform::macos::set_process_background(!watched);
            tracing::info!(
                "host process {} (status {status})",
                if watched {
                    "at normal priority: a station watches"
                } else {
                    "in background: nobody watches"
                }
            );
        }));
    }

    // Install the signal handlers before advertising a pairing PIN.
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let signals = async {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
                _ = hangup.recv() => {}
            }
            Ok::<(), io::Error>(())
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await
    };
    let shutdown = async {
        tokio::select! {
            signal = signals => signal,
            () = stop => Ok(()),
        }
    };
    tokio::pin!(shutdown);

    if clipboard && ec_core::transfer::cleanup_clipboard_batches(&config.incoming_dir).is_err() {
        tracing::warn!("clipboard batch cleanup failed");
    }
    let mut clip = clipboard
        .then(|| {
            let result =
                ec_clipboard::open().ok().and_then(|os| HostClip::new(os, config.incoming_dir.clone()).ok());
            if result.is_none() {
                tracing::warn!("could not open the clipboard; clipboard sync disabled");
            }
            result
        })
        .flatten();
    // Advertise and accept clipboard data only when something will put it on the clipboard.
    config.clipboard = clip.is_some();
    let trust = state.trust()?;
    let (host, mut events) = Host::start(config, state.identity()?, trust.clone(), bind)?;
    let host = std::sync::Arc::new(host);
    tracing::info!(addr = %host.local_addr(), "host listening");
    // The station on this machine reads it to keep its control link to this host.
    let _address_file = ec_client::own_host::AddressFile::write(state.dir(), host.local_addr())
        .map_err(|error| tracing::warn!(%error, "could not write the host address for the station"))
        .ok();
    let result = async {
        let mut pin_file = None;
        let mut window: Option<OpenWindow> = None;
        if let Some(seconds) = pair {
            let ttl = Duration::from_secs(seconds);
            Instant::now().checked_add(ttl).ok_or("pairing duration is too large")?;
            let pin = host.open_pairing(ttl);
            window = Some(OpenWindow::new(pin.clone(), ttl));
            let addrs = host_panel::reach_addresses(host.local_addr(), &host_panel::interfaces());
            let list: Vec<String> = addrs.iter().map(ToString::to_string).collect();
            writeln!(io::stdout(), "Devices reach this host at {}", list.join(", "))?;
            if io::stdout().is_terminal() {
                writeln!(io::stdout(), "Pairing PIN: {pin} (open for {seconds}s)")?;
            } else {
                // stdout and stderr end up in log files (launchd, redirects): keep the PIN out.
                let file = PinFile::create(state.pairing_pin_path(), &pin)?;
                writeln!(
                    io::stdout(),
                    "Pairing PIN saved to {} (open for {seconds}s)",
                    file.path().display()
                )?;
                pin_file = Some(file);
            }
        }
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                signal = &mut shutdown => return Ok(signal?),
                Some(change) = next_clipboard_change(clip.as_mut()) => {
                    if let Some(sync) = &mut clip {
                        sync.local_change(&host, change).await;
                    }
                }
                Some(event) = events.recv() => {
                    if let Some(sync) = &mut clip {
                        sync.handle_event(&host, &event).await;
                    }
                    handle_event(&state, &trust, event)?;
                }
                _ = tick.tick(), if pin_file.is_some() => {
                    if !host.pairing_open() {
                        pin_file = None;
                    }
                }
                Some((request, reply)) = asks.recv() => {
                    use ec_client::host_control::{HostRequest, MAX_PAIR_SECONDS, PANEL_PAIR_SECONDS};
                    let answer = match request {
                        HostRequest::Status => Ok(()),
                        HostRequest::Pair { seconds } => {
                            let seconds = seconds.unwrap_or(PANEL_PAIR_SECONDS).clamp(1, MAX_PAIR_SECONDS);
                            let ttl = Duration::from_secs(seconds);
                            window = Some(OpenWindow::new(host.open_pairing(ttl), ttl));
                            Ok(())
                        }
                        HostRequest::Revoke { fingerprint } => revoke(&state, &host, &fingerprint),
                        HostRequest::Stop => {
                            #[cfg(unix)]
                            if let Some(panel) = panel_socket.take() {
                                panel.finish_stop(reply).await;
                            }
                            return Ok(());
                        }
                    };
                    let _ = reply.send(answer.map(|()| Some(host_panel::status(
                        &host, host.local_addr(), shared_output.as_deref(), window.as_ref(), &trust,
                    ))));
                }
            }
        }
    }
    .await;
    drop(clip);
    host.shutdown().await;
    while let Ok(event) = events.try_recv() {
        handle_event(&state, &trust, event)?;
    }
    tracing::info!("host stopped");
    result
}

/// Forgets a paired device (hex fingerprint): out of the trust file and the running host,
/// its connection closed at once.
fn revoke(state: &State, host: &Host, fingerprint: &str) -> std::result::Result<(), String> {
    let fp = ec_core::trust::parse_hex(fingerprint).ok_or("not a device fingerprint")?;
    state.forget_peer(&fp).map_err(|e| format!("could not save the trust store: {e}"))?;
    if !host.revoke(&fp) {
        return Err("that device is not paired with this host".into());
    }
    tracing::info!(device = %fingerprint, "revoked");
    Ok(())
}

async fn next_clipboard_change(clip: Option<&mut HostClip>) -> Option<Option<ec_clipboard::ClipContent>> {
    match clip {
        Some(clip) => clip.next_local().await,
        None => std::future::pending().await,
    }
}

/// `trust` is the running host's: a device revoked after pairing but before this event was
/// handled (both run in the host loop, one after the other) is not written back.
fn handle_event(state: &State, trust: &ec_core::trust::TrustStore, event: HostEvent) -> Result<()> {
    match event {
        HostEvent::Paired { client, ref name } => {
            if trust.contains(&client) {
                state.remember_peer(client, name)?;
            }
            tracing::info!(?event);
        }
        HostEvent::PairingFailed { .. } => tracing::warn!(?event),
        HostEvent::ClientConnected { client, ref name, ref software, .. } => {
            tracing::info!(?event);
            match ec_client::peers::record(state.dir(), name, &client, software) {
                Ok(Some(text)) => {
                    tracing::info!("{text}");
                    ec_client::peers::desktop_notice(&text);
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not record the build of {name}"),
            }
        }
        HostEvent::Input { client, event, latency_us } => {
            tracing::trace!(?client, display_id = event.display_id, latency_us, "input");
        }
        HostEvent::ClipboardText { client, latency_us, .. } => {
            tracing::debug!(?client, latency_us, "clipboard text received");
        }
        HostEvent::FileReceived { file, .. } => {
            tracing::debug!(kind = ?file.kind, bytes = file.size, "file received");
        }
        HostEvent::ClipboardFiles { .. }
        | HostEvent::ClipboardFetch { .. }
        | HostEvent::ClipboardBatch { .. } => {}
        HostEvent::Microphone { .. } => tracing::trace!(?event),
        HostEvent::CameraStarted { client, info } => {
            tracing::info!(?client, ?info, "camera started (no sink yet)");
        }
        HostEvent::CameraStopped { client, camera_id } => {
            tracing::info!(?client, camera_id, "camera stopped");
        }
        HostEvent::CameraFrame { client, camera_id, index, keyframe, data, latency_us, intact } => {
            tracing::debug!(
                ?client,
                camera_id,
                index,
                keyframe,
                bytes = data.len(),
                latency_us,
                intact,
                "camera frame"
            );
        }
        HostEvent::CameraFramesLost { client, camera_id, first, last } => {
            tracing::debug!(?client, camera_id, first, last, "camera frames lost");
        }
        _ => tracing::info!(?event),
    }
    Ok(())
}
