//! `ecran-comun`: one binary, every role.

mod autostart;
mod host_panel;
mod host_runner;
#[cfg(target_os = "macos")]
mod macos_cli;
mod state;

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{Args, Parser, Subcommand, ValueEnum};
use ec_core::pairing::pair_with_host;
use ec_core::proto::{fingerprint_hex, msg::Codec};
use ecran_comun::Result;
use ecran_comun::device::DeviceConfig;
use ecran_comun::test_client::{
    LossPlan, MouseAction, ProbeOptions, Rect, TestOptions, bench_decode, run_test_client_with_clipboard,
};

use state::{KnownHost, State};

#[derive(Parser)]
#[command(
    name = "ecran-comun",
    version = ec_core::build::VERSION_TEXT,
    about = "Share a desktop or add an extra screen over a LAN or Tailscale"
)]
struct Cli {
    /// Override the per-user state directory.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run as a host: share this machine's displays.
    Host(HostArgs),
    /// List shareable Wayland displays and the app's initial selection as JSON.
    #[cfg(target_os = "linux")]
    Outputs,
    /// Pair with a host and save its address and fingerprint.
    Pair {
        #[arg(value_parser = host_runner::parse_address)]
        host_addr: SocketAddr,
        /// Six-digit PIN shown by the host.
        #[arg(long, value_parser = parse_pin)]
        pin: String,
        /// Pair this computer as a second screen using a fresh PIN.
        #[arg(long)]
        extender: bool,
    },
    /// Run as a station: show a host fullscreen and send keyboard, mouse, microphone.
    /// With a request, talk to the running station instead.
    Station {
        #[command(subcommand)]
        request: Option<StationRequest>,
    },
    /// Use this computer as a second screen for a paired host (requires a running station).
    Extender {
        /// Paired computer slot, as shown in the station configuration.
        #[arg(value_parser = clap::value_parser!(u8).range(1..=i64::from(ec_client::config::MAX_SLOT)))]
        slot: u8,
    },
    /// Send one JSON request to the running station's control endpoint and print the JSON response.
    Control {
        /// JSON request line, e.g. `{"cmd":"state"}`.
        request: String,
    },
    /// Developer tools.
    Dev {
        #[command(subcommand)]
        command: DevCommand,
    },
    /// Print what this build can do on this OS.
    Info,
    /// Signed automatic updates: show, check, install, roll back (see docs/updates.md).
    Update {
        /// Override the install folder (versions/<N> and the `current` pointer; on macOS the
        /// folder that holds the app bundle). `ECRAN_COMUN_INSTALL_DIR` does the same.
        #[arg(long, global = true)]
        install_dir: Option<PathBuf>,
        #[command(subcommand)]
        command: UpdateCommand,
    },
    /// Run a role at login as `device.toml` in the state dir says (started by the OS's
    /// autostart entry, see docs/updates.md). Exit code 0 when it was quit, 75 when a newer
    /// build is installed, anything else on an error.
    AutostartRun {
        #[arg(value_enum)]
        role: AutostartRole,
    },
}

#[derive(Subcommand)]
enum UpdateCommand {
    /// This device's build, the newest build in the manifest, the peers' builds.
    Status {
        /// Print JSON (for the menu app and the notices).
        #[arg(long)]
        json: bool,
    },
    /// Fetch and verify the manifest and say what `apply` would do.
    Check,
    /// Install the manifest's build if it is newer (or roll back a build that crash-loops).
    Apply,
    /// Go back to the previous build and stay there until `update resume`.
    Rollback,
    /// Take updates again after `update rollback`.
    Resume,
}

#[derive(Clone, Copy, ValueEnum)]
enum AutostartRole {
    Host,
    Station,
}

#[derive(Args)]
struct HostArgs {
    /// Use the host arguments `device.toml` lists for autostart, when it lists any (the menu
    /// app's Start). An explicit --output overrides the saved display for this run.
    #[arg(long)]
    device_args: bool,
    /// Do not share the clipboard (text, images and copied files) with the active station and
    /// the extenders.
    #[arg(long)]
    no_clipboard: bool,
    /// Print the macOS privacy permissions (screen recording, accessibility) and exit.
    /// Never shows a prompt.
    #[arg(long, conflicts_with = "request_permissions")]
    check_permissions: bool,
    /// Ask macOS for every permission the host needs (this shows the system prompts)
    /// and exit. Run it once, from the signed app, with a person at the Mac.
    #[arg(long)]
    request_permissions: bool,
    /// Listen address (defaults to every interface, 0.0.0.0:47900: devices on the LAN and
    /// over Tailscale; any other source is refused).
    #[arg(long, value_parser = host_runner::parse_address)]
    bind: Option<SocketAddr>,
    /// Open a pairing window for this many seconds and print its PIN.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pair: Option<u64>,
    /// Serve synthetic media on every OS, without checking any permission.
    #[arg(long, conflicts_with_all = ["synthetic_hevc", "check_permissions", "request_permissions"])]
    synthetic: bool,
    /// Serve a moving 2560x1440 test pattern through the platform HEVC encoder (macOS, Linux).
    #[arg(long, conflicts_with_all = ["check_permissions", "request_permissions"])]
    synthetic_hevc: bool,
    /// Serve the picture-quality pattern (scripts/quality/run.sh) through the platform HEVC
    /// encoder, in the pixel format the screen capture delivers (macOS, Linux).
    #[arg(long, conflicts_with_all = ["synthetic", "synthetic_hevc", "check_permissions", "request_permissions"])]
    quality_pattern: bool,
    /// Stream the real screen and audio but inject no input (macOS: no Accessibility needed).
    #[arg(long, conflicts_with_all = ["synthetic", "synthetic_hevc", "quality_pattern", "check_permissions", "request_permissions"])]
    view_only: bool,
    /// Wayland output to serve (defaults to HDMI-A-2).
    #[cfg(target_os = "linux")]
    #[arg(long, conflicts_with_all = ["synthetic", "synthetic_hevc", "quality_pattern", "check_permissions", "request_permissions"])]
    output: Option<String>,
}

#[derive(Subcommand)]
enum DevCommand {
    /// Generate the release signing key: the private key (PKCS#8) at OUT, mode 600, and its
    /// public key beside it (`.pub`, base64), which goes into assets/release-key.pub.
    ReleaseKeygen { out: PathBuf },
    /// Sign a release manifest: writes `<manifest>.sig`.
    ReleaseSign {
        manifest: PathBuf,
        /// The private key (PKCS#8) from `release-keygen`.
        #[arg(long)]
        key: PathBuf,
    },
    /// Encode synthetic 2560x1440 frames with VideoToolbox HEVC (macOS only, no capture).
    /// Create a virtual display (macOS), hold it for a while, remove it, and print the
    /// timings: the probe for the extender screen.
    VirtualDisplay {
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
        /// Probe: hold it this long, remove it, print timings. Without it the command is
        /// the host's helper: it prints "ready <id>" and keeps the display until stdin closes.
        #[arg(long)]
        seconds: Option<u64>,
        /// Probe the helper path instead: the display lives in a child process.
        #[arg(long)]
        via_helper: bool,
        #[arg(long)]
        hidpi: bool,
        /// Extender slot (0 or 1): the display's name and serial number.
        #[arg(long, default_value_t = 0)]
        slot: u8,
        /// Top-left corner in points (with `--y`); default: right of the main display.
        #[arg(long, requires = "y", allow_negative_numbers = true)]
        x: Option<i32>,
        #[arg(long, requires = "x", allow_negative_numbers = true)]
        y: Option<i32>,
    },
    VtEncode {
        /// Number of frames to encode.
        #[arg(long, default_value_t = 300)]
        frames: u32,
        /// Output file (raw Annex B HEVC, `.h265`).
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// Stream display 0 and audio without a GUI.
    TestClient(TestClientArgs),
    /// Score a quality-pattern run (scripts/quality/run.sh): decode the test client's
    /// `--dump` and compare every frame with the RGB pattern, then print one line per metric.
    QualityCompare {
        /// The test client's `--dump`.
        #[arg(long)]
        dump: PathBuf,
        /// The test client's `--frame-log`.
        #[arg(long)]
        frame_log: PathBuf,
        /// The host's frame rate.
        #[arg(long, default_value_t = 60.0)]
        host_fps: f64,
        /// Also write one CSV row per decoded frame here.
        #[arg(long)]
        frames_csv: Option<PathBuf>,
        /// Also write the static picture (decoded and reference) into this folder.
        #[arg(long)]
        export_dir: Option<PathBuf>,
    },
    /// Score a station screenshot of the quality pattern (a P6 PPM, as `grim -t ppm`
    /// writes it) against the RGB pattern, print one line per metric and a verdict, and
    /// fail unless it passes (README, "Station screenshot").
    QualityShot {
        shot: PathBuf,
        /// The static picture `dev quality-compare --export-dir` writes
        /// (`static_decoded.yuv`): also score it, and the screenshot against it.
        #[arg(long)]
        decoded: Option<PathBuf>,
        /// The pattern's top-left corner in the screenshot.
        #[arg(long, value_parser = parse_point, default_value = "0,0")]
        at: (u16, u16),
    },
    /// Feed a dumped HEVC file to the test client's ffmpeg decoder at a frame rate and print the
    /// write-to-decoded delay.
    DecodeBench {
        file: PathBuf,
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=240))]
        fps: u32,
    },
    /// Decode an Annex B HEVC file like the station (VA-API on Linux, VideoToolbox on macOS).
    DecodeFile { file: PathBuf },
    #[cfg(target_os = "linux")]
    /// Hold the host's speaker routing like an audio stream does, for tests without a station.
    AudioHold {
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        /// Hold for this many milliseconds instead of `--seconds`.
        #[arg(long)]
        hold_ms: Option<u64>,
        /// Release and acquire again this many times in one process (a station handoff).
        #[arg(long, default_value_t = 1)]
        cycles: u32,
        /// Pause between a release and the next acquire.
        #[arg(long, default_value_t = 0)]
        gap_ms: u64,
    },
    /// Decode a 10 ms Opus packet and conceal one lost packet in memory.
    AudioSelftest,
    /// List this machine's audio output and input devices, as the station's tray offers them.
    AudioDevices,
    /// Started by a host, never by hand: waits for the host to exit, then puts back the speaker
    /// routing recorded in the restore file.
    AudioGuard {
        /// Process id of the host to watch.
        #[arg(long)]
        pid: u32,
        /// Names the lease the guard serves: it restores only a file that carries this token.
        #[arg(long)]
        token: String,
        /// The restore file the host wrote.
        #[arg(long)]
        state: PathBuf,
    },
}

#[derive(Subcommand)]
enum StationRequest {
    /// Connect to the configured hosts (reloads station.json).
    Start,
    /// Disconnect and show the local desktop.
    Stop,
    /// Show a slot: a host, or this machine's own slot for its desktop.
    Switch {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=i64::from(ec_client::config::MAX_SLOT)))]
        slot: u8,
    },
    /// Use this computer as an extra screen for the host at `slot`.
    Extend {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=i64::from(ec_client::config::MAX_SLOT)))]
        slot: u8,
    },
    /// Stop and leave.
    Quit,
}

#[derive(Clone, Copy, ValueEnum)]
enum VideoCodec {
    Hevc,
    Synthetic,
}

#[derive(Args)]
struct TestClientArgs {
    host_name_or_addr: String,
    /// Share the clipboard. Enter "local" or "host" on stdin to switch slots.
    #[arg(long)]
    clipboard: bool,
    #[arg(long, default_value = "hevc")]
    codec: VideoCodec,
    /// Stop after N seconds. Defaults to 5 for stream-only runs.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    seconds: Option<u64>,
    /// Ask the host to fit video within this width and height (WxH).
    #[arg(long, value_parser = parse_size)]
    max_size: Option<(u16, u16)>,
    /// Ask the host to cap video at N kilobits per second.
    #[arg(long)]
    max_kbps: Option<u32>,
    /// The host display to stream (0 is the main one; 16 the Mac's extender screen).
    #[arg(long, default_value_t = 0)]
    display: u8,
    /// Connect as an extender (no Activate): the host's audio stays with the station.
    #[arg(long)]
    extender: bool,
    /// Ask the host for up to N frames per second (it caps this at the display's refresh).
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(1..))]
    max_fps: u16,
    /// Measure what pausing an unwatched stream costs a switch: N times, stop watching
    /// (Deactivate) for 2 s, then watch again (Activate) and time the first keyframe.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    watch_toggle: Option<u32>,
    /// Write HEVC Annex B access units to this file.
    #[arg(long)]
    dump: Option<PathBuf>,
    /// Write one CSV row per received frame and loss event (for `dev quality-compare`).
    #[arg(long)]
    frame_log: Option<PathBuf>,
    /// Quality pattern runs: drop this percentage of the host's packets for 1 s during the
    /// pattern's second scroll (timed by its marker), through a local UDP relay.
    #[arg(long, value_parser = parse_loss)]
    loss: Option<LossPlan>,
    /// Decode HEVC with ffmpeg.
    #[arg(long)]
    decode: bool,
    /// Send N key presses and measure the time to the corresponding luma changes.
    #[arg(long, requires = "probe_rect", value_parser = clap::value_parser!(u32).range(1..))]
    latency_probe: Option<u32>,
    /// Probe region in host pixels, as x,y,w,h.
    #[arg(long, requires = "latency_probe")]
    probe_rect: Option<Rect>,
    /// Windows virtual-key code (decimal or hex).
    #[arg(long, default_value = "0x7C", value_parser = parse_key)]
    probe_key: u16,
    /// Move the host cursor to x,y (host pixels) once display 0 is subscribed.
    #[arg(long, value_parser = parse_point, conflicts_with = "mouse_click")]
    mouse_move: Option<(u16, u16)>,
    /// Move the host cursor to x,y (host pixels) and click the left button there.
    #[arg(long, value_parser = parse_point)]
    mouse_click: Option<(u16, u16)>,
    /// Ask the host to send the cursor (shape and position) instead of drawing it into the
    /// video, and report the shapes and states received and how often.
    #[arg(long)]
    client_cursor: bool,
}

fn parse_loss(value: &str) -> std::result::Result<LossPlan, String> {
    LossPlan::new(value.parse().map_err(|_| format!("expected a percentage, got {value:?}"))?)
}

fn parse_size(value: &str) -> std::result::Result<(u16, u16), &'static str> {
    fn dimension(value: &str) -> std::result::Result<u16, &'static str> {
        value
            .parse::<std::num::NonZeroU16>()
            .map(|n| n.get())
            .map_err(|_| "expected dimensions from 1 to 65535")
    }
    let (width, height) = value.split_once(['x', 'X']).ok_or("expected WxH")?;
    Ok((dimension(width)?, dimension(height)?))
}

fn parse_point(value: &str) -> std::result::Result<(u16, u16), &'static str> {
    let (x, y) = value.split_once(',').ok_or("expected x,y")?;
    Ok((x.trim().parse().map_err(|_| "bad x")?, y.trim().parse().map_err(|_| "bad y")?))
}

fn parse_pin(value: &str) -> std::result::Result<String, &'static str> {
    if value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit()) {
        Ok(value.to_owned())
    } else {
        Err("PIN must contain six ASCII digits")
    }
}

fn parse_key(value: &str) -> std::result::Result<u16, std::num::ParseIntError> {
    if let Some(hex) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16)
    } else {
        value.parse()
    }
}

fn main() -> std::process::ExitCode {
    // `RUST_LOG` overrides the default of info (for example `RUST_LOG=quinn=debug`).
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(io::stderr).with_ansi(false).init();
    // Opened from Finder ("Ecran comun.app" with no arguments): the menu app, whose Host
    // panel starts the host. The app keeps this bundle's identity and permissions.
    #[cfg(target_os = "macos")]
    if std::env::args_os().len() == 1 {
        macos_cli::open_menu_app();
    }
    let cli = Cli::parse();
    if let Command::AutostartRun { role } = cli.command {
        return autostart_run(cli.state_dir, role);
    }
    match run(cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ecran-comun: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        #[cfg(target_os = "linux")]
        Command::Outputs => {
            let configured = device_host_args(cli.state_dir)?.and_then(|args| args.output);
            let outputs = ec_platform::linux::capture::list_outputs()?;
            println!("{}", output_choices(&outputs, configured.as_deref()));
            Ok(())
        }
        // The station owns its runtime and the SDL event loop on this thread.
        Command::Station { request: None } => station(cli.state_dir),
        Command::Station { request: Some(request) } => station_request(request),
        Command::Extender { slot } => station_request(StationRequest::Extend { slot }),
        Command::Control { request } => {
            let response = ec_client::control_api::send_raw(&request)?;
            println!("{response}");
            Ok(())
        }
        Command::Info => {
            println!("ecran-comun {}", ec_core::build::VERSION_TEXT);
            println!("protocol {}.{}", ec_core::proto::PROTOCOL_MAJOR, ec_core::proto::PROTOCOL_MINOR);
            println!("platform {}", ec_platform::backend_name());
            println!("{:?}", ec_platform::capabilities());
            #[cfg(target_os = "macos")]
            macos_cli::print_displays();
            Ok(())
        }
        Command::Update { install_dir, command } => update(cli.state_dir, install_dir, command),
        Command::Dev { command: DevCommand::ReleaseKeygen { out } } => release_keygen(&out),
        Command::Dev { command: DevCommand::ReleaseSign { manifest, key } } => release_sign(&manifest, &key),
        Command::Dev { command: DevCommand::VtEncode { frames, out } } => dev_vt_encode(frames, &out),
        Command::Dev {
            command: DevCommand::VirtualDisplay { width, height, seconds, via_helper, hidpi, slot, x, y },
        } => dev_virtual_display(width, height, seconds, via_helper, hidpi, slot, x.zip(y)),
        Command::Dev { command: DevCommand::DecodeFile { file } } => decode_file(&file),
        Command::Dev {
            command: DevCommand::QualityCompare { dump, frame_log, host_fps, frames_csv, export_dir },
        } => {
            let options = ec_quality::compare::Options {
                dump: &dump,
                frame_log: &frame_log,
                host_fps,
                frames_csv: frames_csv.as_deref(),
                export_dir: export_dir.as_deref(),
            };
            ec_quality::compare::run(&options, &mut io::stdout())?;
            Ok(())
        }
        Command::Dev { command: DevCommand::QualityShot { shot, decoded, at } } => {
            if ec_quality::shot::run(
                &shot,
                (at.0.into(), at.1.into()),
                decoded.as_deref(),
                &mut io::stdout(),
            )? {
                Ok(())
            } else {
                Err("the screenshot failed the quality check".into())
            }
        }
        Command::Dev { command: DevCommand::AudioDevices } => audio_devices(),
        #[cfg(target_os = "linux")]
        Command::Dev { command: DevCommand::AudioHold { seconds, hold_ms, cycles, gap_ms } } => {
            #[cfg(target_os = "linux")]
            use ec_platform::linux::route::{Lease, RealPactl, recover};
            let dir = State::open(cli.state_dir)?.dir().to_owned();
            #[cfg(target_os = "linux")]
            recover(&RealPactl, &dir);
            let hold =
                hold_ms.map_or(std::time::Duration::from_secs(seconds), std::time::Duration::from_millis);
            for _ in 0..cycles {
                let lease = Lease::acquire(&dir).ok_or("could not silence the speakers")?;
                println!("held");
                io::Write::flush(&mut io::stdout())?;
                std::thread::sleep(hold);
                drop(lease);
                println!("released");
                io::Write::flush(&mut io::stdout())?;
                std::thread::sleep(std::time::Duration::from_millis(gap_ms));
            }
            Ok(())
        }
        Command::Dev { command: DevCommand::AudioGuard { pid, token, state } } => {
            audio_guard(pid, &token, &state)
        }
        Command::Dev { command: DevCommand::AudioSelftest } => {
            println!("{}", ec_platform::opus_dec::selftest().map_err(|e| e.to_string())?);
            Ok(())
        }
        command => {
            if matches!(command, Command::Host(_)) {
                // Before the runtime starts its threads, so every thread inherits it.
                if let Err(error) = ec_platform::lower_host_priority() {
                    tracing::warn!(%error, "could not lower the host process priority");
                }
            }
            let workers = std::thread::available_parallelism().map_or(2, usize::from).min(4);
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(workers)
                .enable_all()
                .build()?
                // Absolute, so received clipboard files can be offered as file:// paths.
                .block_on(run_async(cli.state_dir.map(std::path::absolute).transpose()?, command))
        }
    }
}

async fn run_async(state_dir: Option<PathBuf>, command: Command) -> Result<()> {
    match command {
        Command::Host(args) => host(state_dir, args).await?,
        Command::Pair { host_addr, pin, extender } => {
            let state = State::open(state_dir)?;
            let id = if extender { state.extender_identity()? } else { state.identity()? };
            let (fingerprint, name) = pair_with_host(&id, &state.trust()?, host_addr, &pin).await?;
            let notice = format!("Paired with {name:?} at {host_addr} ({})", fingerprint_hex(&fingerprint));
            state.remember_host(KnownHost { name, addr: host_addr, fingerprint })?;
            println!("{notice}");
        }
        Command::Dev { command: DevCommand::DecodeBench { file, fps } } => {
            bench_decode(&file, fps, &mut io::stdout()).await?;
        }
        Command::Dev { command: DevCommand::TestClient(args) } => {
            let state = State::open(state_dir)?;
            let host = state.find_host(&args.host_name_or_addr)?;
            let probe = args.latency_probe.zip(args.probe_rect).map(|(samples, rect)| ProbeOptions {
                samples,
                rect,
                key_code: args.probe_key,
            });
            let options = TestOptions {
                codec: match args.codec {
                    VideoCodec::Hevc => Codec::Hevc,
                    VideoCodec::Synthetic => Codec::Synthetic,
                },
                seconds: args.seconds,
                max_size: args.max_size,
                max_kbps: args.max_kbps,
                display: args.display,
                extender: args.extender,
                max_fps: args.max_fps,
                watch_toggle: args.watch_toggle,
                dump: args.dump,
                frame_log: args.frame_log,
                loss: args.loss,
                decode: args.decode || probe.is_some(),
                probe,
                mouse: args
                    .mouse_click
                    .map(|(x, y)| MouseAction { x, y, click: true })
                    .or(args.mouse_move.map(|(x, y)| MouseAction { x, y, click: false })),
                client_cursor: args.client_cursor,
            };
            run_test_client_with_clipboard(
                Arc::new(state.identity()?),
                host.addr,
                host.fingerprint,
                state.incoming(),
                options,
                args.clipboard,
                &mut io::stdout(),
            )
            .await?;
        }
        _ => unreachable!("handled in run"),
    }
    Ok(())
}

fn update(state_dir: Option<PathBuf>, install_dir: Option<PathBuf>, command: UpdateCommand) -> Result<()> {
    use ecran_comun::update::{self, Context, Outcome};
    let state_dir = match state_dir {
        Some(dir) => dir,
        None => state::default_dir()?,
    };
    let context = Context::new(state_dir, install_dir)?;
    match command {
        UpdateCommand::Status { json } => {
            let status = update::status(&context);
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print!("{status}");
            }
        }
        UpdateCommand::Check => println!("{}", update::check(&context)?),
        UpdateCommand::Apply => {
            let outcome = update::apply(&context)?;
            println!("{outcome}");
            if let Outcome::Installed(build) = outcome {
                println!("roles started by autostart-run restart into build {build} within a minute");
            }
        }
        UpdateCommand::Rollback => {
            let (from, to) = update::rollback(&context)?;
            println!("rolled back from build {from} to build {to}; pinned until `ecran-comun update resume`");
        }
        UpdateCommand::Resume => {
            update::resume(&context)?;
            println!("updates are on again");
        }
    }
    Ok(())
}

fn release_keygen(out: &std::path::Path) -> Result<()> {
    use ecran_comun::update::manifest;
    let public_path = out.with_extension("pub");
    if out.exists() || public_path.exists() {
        return Err(format!(
            "{} or {} exists already; not overwriting a key",
            out.display(),
            public_path.display()
        )
        .into());
    }
    let (private, public) = manifest::generate_key()?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(out)?;
    io::Write::write_all(&mut file, &private)?;
    file.sync_all()?;
    std::fs::write(&public_path, format!("{}\n", public.to_base64()))?;
    println!("private key: {} (keep it on the release machine only)", out.display());
    println!("public key:  {} -> copy it to assets/release-key.pub and commit it", public_path.display());
    println!("{}", public.to_base64());
    Ok(())
}

fn release_sign(manifest_path: &std::path::Path, key: &std::path::Path) -> Result<()> {
    use ecran_comun::update::manifest::{self, Manifest};
    let bytes = std::fs::read(manifest_path)?;
    let private = std::fs::read(key).map_err(|e| format!("{}: {e}", key.display()))?;
    let public = manifest::public_of(&private)?;
    let signature = manifest::sign(&private, &bytes)?;
    // A manifest the devices could not read is not signed.
    Manifest::verify_and_parse(&public, &bytes, &signature)?;
    let mut sig_path = manifest_path.as_os_str().to_owned();
    sig_path.push(".sig");
    std::fs::write(&sig_path, signature)?;
    println!("signed with key {}", public.to_base64());
    Ok(())
}

/// How a role started by `autostart-run` ended.
enum Ended {
    Quit,
    Update,
}

fn autostart_run(state_dir: Option<PathBuf>, role: AutostartRole) -> std::process::ExitCode {
    let name = match role {
        AutostartRole::Host => "host",
        AutostartRole::Station => "station",
    };
    tracing::info!("autostart: {name}, ecran-comun {}", ec_core::build::VERSION_TEXT);
    // Decided once: a rollback may delete the folder this binary runs from.
    let installed = ecran_comun::install::this_install();
    let ended = match role {
        AutostartRole::Host => autostart_host(state_dir, installed.clone()),
        AutostartRole::Station => autostart_station(state_dir, installed.clone()),
    };
    // A quit or an update restart: the starts before it are no crash loop.
    if ended.is_ok() {
        autostart::on_clean_exit(&installed, name);
    }
    match ended {
        Ok(Ended::Quit) => std::process::ExitCode::SUCCESS,
        Ok(Ended::Update) => std::process::ExitCode::from(autostart::UPDATE_EXIT),
        Err(error) => {
            eprintln!("ecran-comun: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn autostart_host(state_dir: Option<PathBuf>, installed: autostart::Installed) -> Result<Ended> {
    let config = DeviceConfig::load(State::open(state_dir.clone())?.dir())?;
    let Some(arguments) = config.host_args() else {
        tracing::info!("autostart: the host is off in device.toml");
        return Ok(Ended::Quit);
    };
    // Counted before the arguments are read: a build that cannot read them crash-loops too.
    if autostart::on_start(&installed, "host").is_some() {
        return Ok(Ended::Update);
    }
    let cli = Cli::try_parse_from(["ecran-comun".to_owned(), "host".to_owned()].into_iter().chain(arguments))
        .map_err(|e| format!("host arguments in device.toml: {e}"))?;
    let Command::Host(args) = cli.command else { unreachable!("parsed as a host command") };
    let state_dir = cli.state_dir.or(state_dir);
    // Before the runtime starts its threads, so every thread inherits it.
    if let Err(error) = ec_platform::lower_host_priority() {
        tracing::warn!(%error, "could not lower the host process priority");
    }
    let updated = Arc::new(AtomicBool::new(false));
    let (due_tx, due_rx) = tokio::sync::oneshot::channel::<()>();
    let flag = updated.clone();
    autostart::watch_for_update(installed, "host", move |_| {
        flag.store(true, Ordering::SeqCst);
        let _ = due_tx.send(());
    });
    autostart::watch_behind(Some(State::open(state_dir.clone())?.dir().to_owned()));
    // A developer build drops the sender at once: that is no reason to stop.
    let stop = async {
        if due_rx.await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let workers = std::thread::available_parallelism().map_or(2, usize::from).min(4);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?
        .block_on(host_until(state_dir.map(std::path::absolute).transpose()?, args, stop))?;
    Ok(if updated.load(Ordering::SeqCst) { Ended::Update } else { Ended::Quit })
}

fn autostart_station(state_dir: Option<PathBuf>, installed: autostart::Installed) -> Result<Ended> {
    let state = State::open(state_dir.clone())?;
    let config = DeviceConfig::load(state.dir())?;
    if !config.autostart.station {
        tracing::info!("autostart: the station is off in device.toml");
        return Ok(Ended::Quit);
    }
    if autostart::on_start(&installed, "station").is_some() {
        return Ok(Ended::Update);
    }
    let installed_for_signals = installed.clone();
    let updated = Arc::new(AtomicBool::new(false));
    let flag = updated.clone();
    autostart::watch_for_update(installed, "station", move |_| {
        flag.store(true, Ordering::SeqCst);
        quit_station_for_update();
    });
    autostart::watch_behind(Some(state.dir().to_owned()));
    quit_station_on_signals(installed_for_signals)?;
    station(state_dir)?;
    Ok(if updated.load(Ordering::SeqCst) { Ended::Update } else { Ended::Quit })
}

/// SIGTERM or SIGHUP (`systemctl --user stop`, a logout) and SIGINT quit the station the way
/// its tray's Quit does, so `autostart_station` returns `Ended::Quit` and the exit is
/// recorded as clean. SIGKILL and crashes stay unrecorded and count for the crash-loop
/// rollback. The handlers are installed here, before the station starts.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn quit_station_on_signals(installed: autostart::Installed) -> Result<()> {
    quit_on_signals(
        || ec_client::station_control::send("quit").is_ok(),
        move || {
            // No station took the request: it is not running, so this is a quit too.
            tracing::warn!("autostart: the station did not take the quit request; exiting");
            autostart::on_clean_exit(&installed, "station");
            std::process::exit(0);
        },
    )
}

/// On each SIGTERM, SIGHUP or SIGINT calls `quit` (true: it was taken) until it is taken,
/// every 100 ms for up to `QUIT_FOR` (the station may still be starting; one try may itself
/// wait for the station's answer), then calls `give_up`. Runs on its own thread; the handlers are installed before this returns.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn quit_on_signals(
    quit: impl Fn() -> bool + Send + 'static,
    give_up: impl Fn() + Send + 'static,
) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    // No systemd stop waits much longer than this for a station that is still starting.
    const QUIT_FOR: std::time::Duration = std::time::Duration::from_secs(10);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let (mut terminate, mut hangup, mut interrupt) = {
        let _guard = runtime.enter();
        (signal(SignalKind::terminate())?, signal(SignalKind::hangup())?, signal(SignalKind::interrupt())?)
    };
    std::thread::Builder::new().name("signals".into()).spawn(move || {
        runtime.block_on(async {
            loop {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = hangup.recv() => {}
                    _ = interrupt.recv() => {}
                }
                tracing::info!("autostart: signal received; quitting the station");
                let deadline = std::time::Instant::now() + QUIT_FOR;
                let mut taken = false;
                while std::time::Instant::now() < deadline {
                    if quit() {
                        taken = true;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                if !taken {
                    give_up();
                }
            }
        });
    })?;
    Ok(())
}

/// Platforms without a desktop station do not need station signal handling.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn quit_station_on_signals(_installed: autostart::Installed) -> Result<()> {
    Ok(())
}

/// Asks the running station to quit, as its tray's Quit does.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn quit_station_for_update() {
    if let Err(error) = ec_client::station_control::send("quit") {
        tracing::warn!(%error, "update: the station did not take the quit request; exiting");
        std::process::exit(autostart::UPDATE_EXIT.into());
    }
}

/// Platforms without a desktop station exit with `UPDATE_EXIT` directly.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn quit_station_for_update() {
    std::process::exit(autostart::UPDATE_EXIT.into());
}

async fn host(state_dir: Option<PathBuf>, args: HostArgs) -> Result<()> {
    let args = if args.device_args { with_device_args(state_dir.clone(), args)? } else { args };
    host_until(state_dir, args, std::future::pending()).await
}

/// Never silently switch away from a configured connector if it was unplugged.
#[cfg(target_os = "linux")]
fn output_choices(
    outputs: &[(String, ec_platform::linux::capture::Geometry)],
    configured: Option<&str>,
) -> serde_json::Value {
    let preferred = configured.unwrap_or(ec_platform::linux::DEFAULT_OUTPUT);
    let selected = if outputs.iter().any(|(name, _)| name == preferred) {
        Some(preferred)
    } else if let (None, [(name, _)]) = (configured, outputs) {
        Some(name.as_str())
    } else {
        None
    };
    let choices: Vec<_> = outputs
        .iter()
        .map(|(name, mode)| {
            serde_json::json!({
                "name": name, "width": mode.width, "height": mode.height, "refresh_hz": mode.refresh_hz
            })
        })
        .collect();
    serde_json::json!({ "outputs": choices, "configured": configured, "selected": selected })
}

/// Keep all autostart settings (in particular --view-only and --no-clipboard)
/// when the user explicitly chooses a different display in the app.
fn with_device_args(state_dir: Option<PathBuf>, args: HostArgs) -> Result<HostArgs> {
    let saved = device_host_args(state_dir)?;
    #[cfg(target_os = "linux")]
    if let Some(output) = args.output.clone() {
        if !ec_platform::linux::outputs::Config::from_env(&output)?.can_offer(&output) {
            return Err("Choose an available, unprotected display.".into());
        }
        let mut chosen = saved.unwrap_or(args);
        if chosen.synthetic
            || chosen.synthetic_hevc
            || chosen.quality_pattern
            || chosen.check_permissions
            || chosen.request_permissions
        {
            return Err("The host settings in device.toml do not share a display.".into());
        }
        chosen.output = Some(output);
        return Ok(chosen);
    }
    Ok(saved.unwrap_or(args))
}

/// The host arguments `device.toml` lists, parsed, or `None` when it lists none.
fn device_host_args(state_dir: Option<PathBuf>) -> Result<Option<HostArgs>> {
    // Display discovery must be read-only even before the first launch.
    let dir = match state_dir {
        Some(dir) => dir,
        None => state::default_dir()?,
    };
    let config = DeviceConfig::load(&dir)?;
    let Some(arguments) = config.host_args().filter(|a| !a.is_empty()) else { return Ok(None) };
    let cli = Cli::try_parse_from(["ecran-comun".to_owned(), "host".to_owned()].into_iter().chain(arguments))
        .map_err(|e| format!("host arguments in device.toml: {e}"))?;
    let Command::Host(args) = cli.command else { unreachable!("parsed as a host command") };
    Ok(Some(args))
}

/// The host, until it is quit or `stop` completes.
async fn host_until(
    state_dir: Option<PathBuf>,
    args: HostArgs,
    stop: impl std::future::Future<Output = ()>,
) -> Result<()> {
    if args.check_permissions || args.request_permissions {
        permissions(args.request_permissions);
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    let output = args.output;
    #[cfg(not(target_os = "linux"))]
    let output: Option<String> = None;
    let media = if args.synthetic {
        host_runner::Media::Synthetic
    } else if args.synthetic_hevc {
        host_runner::Media::SyntheticHevc
    } else if args.quality_pattern {
        host_runner::Media::QualityPattern
    } else if args.view_only {
        host_runner::Media::ViewOnly
    } else {
        host_runner::Media::Platform
    };
    if args.quality_pattern {
        quality_state_dir(state_dir.as_deref())?;
    }
    host_runner::run_until(
        state_dir,
        args.bind,
        args.pair,
        media,
        // The pattern host never touches the desktop clipboard.
        !args.no_clipboard && !args.quality_pattern,
        output.as_deref(),
        stop,
    )
    .await
}

/// The pattern host keeps its identity, trust and pairing PIN apart from an installed host:
/// it needs `--state-dir`, and not the default folder.
fn quality_state_dir(state_dir: Option<&std::path::Path>) -> Result<()> {
    quality_state_dir_from(state_dir, &std::env::current_dir()?, &state::default_dir()?)
}

/// [`quality_state_dir`] with the working folder and the default state folder given.
fn quality_state_dir_from(
    state_dir: Option<&std::path::Path>,
    cwd: &std::path::Path,
    default: &std::path::Path,
) -> Result<()> {
    let dir = state_dir.ok_or("host --quality-pattern needs --state-dir <a folder of its own>")?;
    if resolve_path(dir, cwd) == resolve_path(default, cwd) {
        return Err("host --quality-pattern needs a --state-dir other than the installed host's".into());
    }
    Ok(())
}

/// `path` made absolute against `cwd`, without `.` and `..`, and with symlinks resolved in
/// the part of it that exists (the rest may not be made yet).
fn resolve_path(path: &std::path::Path, cwd: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut absolute = PathBuf::new();
    for component in cwd.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                absolute.pop();
            }
            other => absolute.push(other),
        }
    }
    let mut existing = absolute.clone();
    let mut missing = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(std::ffi::OsStr::to_owned) else { break };
        missing.push(name);
        existing.pop();
    }
    let mut resolved = existing.canonicalize().unwrap_or(existing);
    for name in missing.iter().rev() {
        resolved.push(name);
    }
    resolved
}

/// Waits for the host to exit (or for the restore file to vanish or change hands, which means the
/// host restored itself), then restores. A SIGTERM or SIGHUP restores at once. It never prints
/// "armed" unless the restore file is its own and its host is its running parent.
#[cfg(target_os = "linux")]
fn audio_guard(pid: u32, token: &str, state: &std::path::Path) -> Result<()> {
    use ec_platform::linux::route::{self, Gone, RealPactl};
    use tokio::signal::unix::{SignalKind, signal};
    let dir = state.parent().ok_or("the restore file has no folder")?.to_owned();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let result = runtime.block_on(async {
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let watch = route::guard_arm(pid, token, state)?;
        // The host waits for this line before it changes anything.
        println!("armed");
        io::Write::flush(&mut io::stdout())?;
        let (file, owned) = (state.to_owned(), token.to_owned());
        let wait = tokio::task::spawn_blocking(move || route::wait_for_host(&watch, &file, &owned));
        let gone = tokio::select! {
            gone = wait => gone.map_err(|e| e.to_string())?,
            _ = terminate.recv() => Gone::Host,
            _ = hangup.recv() => Gone::Host,
            _ = interrupt.recv() => Gone::Host,
        };
        match gone {
            Gone::Host => route::guard_restore(&RealPactl, &dir, token).map_err(Into::into),
            Gone::File => Ok(()),
        }
    });
    // The polling thread may still be blocked in poll.
    runtime.shutdown_background();
    result
}

#[cfg(not(target_os = "linux"))]
fn audio_guard(_pid: u32, _token: &str, _state: &std::path::Path) -> Result<()> {
    Err("audio-guard is not available on this OS".into())
}

#[cfg(target_os = "macos")]
fn permissions(request: bool) {
    macos_cli::permissions(request);
}

#[cfg(not(target_os = "macos"))]
fn permissions(_request: bool) {
    println!("permissions: nothing to check on {}", ec_platform::backend_name());
}

#[cfg(target_os = "macos")]
fn dev_virtual_display(
    width: u32,
    height: u32,
    seconds: Option<u64>,
    via_helper: bool,
    hidpi: bool,
    slot: u8,
    origin: Option<(i32, i32)>,
) -> Result<()> {
    macos_cli::virtual_display(width, height, seconds, via_helper, hidpi, slot, origin).map_err(|e| e.into())
}

#[cfg(not(target_os = "macos"))]
fn dev_virtual_display(
    _width: u32,
    _height: u32,
    _seconds: Option<u64>,
    _via_helper: bool,
    _hidpi: bool,
    _slot: u8,
    _origin: Option<(i32, i32)>,
) -> Result<()> {
    Err("virtual-display needs CoreGraphics: macOS only".into())
}

#[cfg(target_os = "macos")]
fn dev_vt_encode(frames: u32, out: &std::path::Path) -> Result<()> {
    macos_cli::vt_encode(frames, out).map_err(|e| format!("vt-encode failed: {e}").into())
}

#[cfg(not(target_os = "macos"))]
fn dev_vt_encode(_frames: u32, _out: &std::path::Path) -> Result<()> {
    Err("vt-encode needs VideoToolbox: macOS only".into())
}

#[cfg(target_os = "linux")]
fn station(state_dir: Option<PathBuf>) -> Result<()> {
    let dir = State::open(state_dir)?.dir().to_owned();
    ec_client::linux::station::run(&dir).map_err(|e| e.to_string().into())
}

#[cfg(target_os = "macos")]
fn station(state_dir: Option<PathBuf>) -> Result<()> {
    let dir = State::open(state_dir)?.dir().to_owned();
    ec_client::macos::station::run(&dir).map_err(|e| e.to_string().into())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn station_request(request: StationRequest) -> Result<()> {
    let line = match request {
        StationRequest::Start => "start".to_owned(),
        StationRequest::Stop => "stop".to_owned(),
        StationRequest::Switch { slot } => format!("switch {slot}"),
        StationRequest::Quit => "quit".to_owned(),
        StationRequest::Extend { slot } => format!("extend {slot}"),
    };
    ec_client::station_control::send(&line)?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn station_request(_request: StationRequest) -> Result<()> {
    Err("station requests require Linux or macOS".into())
}

#[cfg(target_os = "linux")]
fn audio_devices() -> Result<()> {
    for (title, recording) in [("Outputs", false), ("Inputs", true)] {
        println!("{title}:");
        for name in ec_client::linux::audio_devices(recording) {
            println!("  {name}");
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn audio_devices() -> Result<()> {
    for (title, recording) in [("Outputs", false), ("Inputs", true)] {
        println!("{title}:");
        for name in ec_client::macos::audio_devices(recording) {
            println!("  {name}");
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn decode_file(file: &std::path::Path) -> Result<()> {
    println!("{}", ec_client::linux::vaapi::decode_file(file).map_err(|e| e.to_string())?);
    Ok(())
}

#[cfg(target_os = "macos")]
fn decode_file(file: &std::path::Path) -> Result<()> {
    println!("{}", ec_client::macos::vt_decode::decode_file(file).map_err(|e| e.to_string())?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Cli, parse_loss, quality_state_dir, quality_state_dir_from, state};
    use clap::{CommandFactory, Parser};

    #[test]
    fn cli_is_valid() {
        Cli::command().debug_assert();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn output_picker_does_not_guess_between_screens_or_replace_a_missing_saved_output() {
        use super::output_choices;
        use ec_platform::linux::{DEFAULT_OUTPUT, capture::Geometry};
        let screen = |name: &str| (name.to_owned(), Geometry { width: 2560, height: 1440, refresh_hz: 144 });
        let outputs = [screen("DP-1"), screen("eDP-1"), screen(DEFAULT_OUTPUT)];
        assert!(output_choices(&[], None)["selected"].is_null());
        assert_eq!(output_choices(&outputs[..1], None)["selected"], "DP-1");
        assert!(output_choices(&outputs[..2], None)["selected"].is_null());
        assert_eq!(output_choices(&outputs, None)["selected"], DEFAULT_OUTPUT);
        assert_eq!(output_choices(&outputs, Some("eDP-1"))["selected"], "eDP-1");
        let missing = output_choices(&outputs[..1], Some("DP-2"));
        assert_eq!(missing["configured"], "DP-2");
        assert!(missing["selected"].is_null());
        assert_eq!(missing["outputs"][0]["refresh_hz"], 144);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn display_selection_preserves_device_settings_and_does_not_write_configuration() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("new");
        let path = dir.join("device.toml");
        let args = |extra: &[&str]| {
            let cli =
                Cli::try_parse_from(["ecran-comun", "host", "--device-args"].iter().chain(extra)).unwrap();
            let super::Command::Host(args) = cli.command else { panic!() };
            super::with_device_args(Some(dir.clone()), args)
        };
        assert_eq!(args(&["--output", "eDP-1"]).unwrap().output.as_deref(), Some("eDP-1"));
        assert!(!dir.exists());
        std::fs::create_dir(&dir).unwrap();
        let saved = r#"[autostart]
host = ["--output=DP-2", "--view-only", "--no-clipboard", "--bind", "127.0.0.1:47920"]"#;
        std::fs::write(&path, saved).unwrap();
        let selected = args(&["--output", "DP-3"]).unwrap();
        assert_eq!(selected.output.as_deref(), Some("DP-3"));
        assert_eq!(selected.bind.unwrap().port(), 47920);
        assert!(selected.view_only && selected.no_clipboard);
        assert_eq!(args(&[]).unwrap().output.as_deref(), Some("DP-2"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        assert!(args(&["--output", "ecran-ext-16"]).is_err());
        std::fs::write(&path, "[autostart]\nhost = [\"--synthetic\"]\n").unwrap();
        assert!(args(&["--output", "eDP-1"]).is_err());
    }

    #[test]
    fn permission_flags_parse_and_exclude_each_other() {
        assert!(Cli::try_parse_from(["ecran-comun", "host", "--check-permissions"]).is_ok());
        assert!(Cli::try_parse_from(["ecran-comun", "host", "--request-permissions"]).is_ok());
        assert!(
            Cli::try_parse_from(["ecran-comun", "host", "--check-permissions", "--request-permissions"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["ecran-comun", "host"]).is_ok());
    }

    #[test]
    fn the_pattern_host_needs_a_state_dir_of_its_own() {
        assert!(quality_state_dir(None).is_err());
        let default = state::default_dir().unwrap();
        assert!(quality_state_dir(Some(&default)).is_err());
        let scratch = tempfile::tempdir().unwrap();
        assert!(quality_state_dir(Some(scratch.path())).is_ok());
    }

    /// A fresh machine: the default folder does not exist yet, and a relative `--state-dir`
    /// run from its parent (or through a symlink to it) still names it.
    #[cfg(unix)]
    #[test]
    fn relative_and_linked_paths_to_a_default_not_made_yet_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        std::fs::create_dir(&config).unwrap();
        std::os::unix::fs::symlink(&config, root.path().join("linked")).unwrap();
        let default = config.join("ecran-comun");
        let check = |dir: &str, cwd: &std::path::Path| {
            quality_state_dir_from(Some(std::path::Path::new(dir)), cwd, &default)
        };
        assert!(!default.exists());
        assert!(check("ecran-comun", &config).is_err());
        assert!(check("./sub/../ecran-comun/", &config).is_err());
        assert!(check("config/ecran-comun", root.path()).is_err());
        assert!(check("linked/ecran-comun", root.path()).is_err());
        assert!(check("../config/ecran-comun", &root.path().join("linked")).is_err());
        assert!(check("ecran-comun-quality", &config).is_ok());
        assert!(check("ecran-comun", root.path()).is_ok());
    }

    #[test]
    fn loss_takes_only_a_percentage() {
        assert!(parse_loss("5").is_ok());
        for bad in ["0", "-1", "101", "1e30", "nan", "5@17+1", ""] {
            assert!(parse_loss(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn synthetic_flags_exclude_each_other_and_permission_checks() {
        assert!(Cli::try_parse_from(["ecran-comun", "host", "--synthetic"]).is_ok());
        assert!(Cli::try_parse_from(["ecran-comun", "host", "--synthetic-hevc", "--pair", "60"]).is_ok());
        assert!(Cli::try_parse_from(["ecran-comun", "host", "--synthetic", "--synthetic-hevc"]).is_err());
        assert!(Cli::try_parse_from(["ecran-comun", "host", "--synthetic", "--check-permissions"]).is_err());
        assert!(Cli::try_parse_from(["ecran-comun", "host", "--quality-pattern", "--pair", "60"]).is_ok());
        assert!(
            Cli::try_parse_from(["ecran-comun", "host", "--quality-pattern", "--synthetic-hevc"]).is_err()
        );
        assert!(Cli::try_parse_from(["ecran-comun", "host", "--quality-pattern", "--view-only"]).is_err());
    }

    #[test]
    fn vt_encode_takes_frames_and_out() {
        let ok = Cli::try_parse_from(["ecran-comun", "dev", "vt-encode", "--frames", "5", "--out", "x.h265"]);
        assert!(ok.is_ok());
        assert!(Cli::try_parse_from(["ecran-comun", "dev", "vt-encode", "--frames", "5"]).is_err());
    }

    #[test]
    fn control_takes_one_json_request_argument() {
        assert!(Cli::try_parse_from(["ecran-comun", "control", r#"{"cmd":"state"}"#]).is_ok());
        assert!(Cli::try_parse_from(["ecran-comun", "control"]).is_err());
    }

    /// SIGHUP and SIGTERM ask for a quit (retrying while it is not taken); nothing else does.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn signals_request_a_quit() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let (tx, rx) = channel();
        let calls = std::sync::atomic::AtomicU32::new(0);
        super::quit_on_signals(
            move || {
                tx.send(()).unwrap();
                // The first two are refused.
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 2
            },
            || panic!("a taken quit must not give up"),
        )
        .unwrap();
        let signal = |name: &str| {
            let status = std::process::Command::new("kill")
                .args([name, &std::process::id().to_string()])
                .status()
                .unwrap();
            assert!(status.success());
        };
        signal("-HUP");
        // Two refusals, then the quit is taken, and no more calls follow.
        for _ in 0..3 {
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
        signal("-TERM");
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
