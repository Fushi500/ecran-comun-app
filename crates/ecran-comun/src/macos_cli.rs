//! macOS-only command line helpers: permission report and the synthetic VideoToolbox test.

use std::io::Write;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ec_platform::macos::encode::{EncoderConfig, EncoderEvent, HevcEncoder};
use ec_platform::macos::{permissions, synthetic};

/// Replaces this process with `ecran-comun-app` from the same folder (the app bundle's
/// `Contents/MacOS`); returns only when it is not there or cannot start.
pub fn open_menu_app() {
    use std::os::unix::process::CommandExt;

    let Some(app) = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join("ecran-comun-app")))
    else {
        return;
    };
    if app.is_file() {
        let error = std::process::Command::new(&app).exec();
        eprintln!("ecran-comun: could not open the menu app ({}: {error})", app.display());
    }
}

/// Lists the active displays (CoreGraphics only, no permission).
pub fn print_displays() {
    for d in ec_platform::macos::display::list() {
        println!(
            "display {} \"{}\" {}x{} px @ {:.0} Hz{}",
            d.id,
            d.name,
            d.width,
            d.height,
            d.refresh_hz,
            if d.is_main { " (main)" } else { "" }
        );
    }
}

pub fn permissions(request: bool) {
    if request {
        println!("asking macOS for screen recording, accessibility and system audio ...");
        let (state, audio) = permissions::request_all();
        print_state(state);
        println!("system_audio_tap: {}", if audio { "created" } else { "failed" });
    } else {
        print_state(permissions::check());
        println!(
            "(no prompt shown. macOS charges permissions to the program that launched this one, so from a shell or ssh this is Terminal's or sshd's state, not the app's; see scripts/macos/README.md)"
        );
    }
}

fn print_state(state: permissions::PermissionState) {
    let word = |ok| if ok { "granted" } else { "denied or not asked yet" };
    println!("screen_capture: {}", word(state.screen_capture));
    println!("accessibility: {}", word(state.accessibility));
}

fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// The virtual display, three ways:
/// - no `seconds`: the host's helper. Prints `ready <id>` and keeps the display until stdin
///   closes (the host ends a session by closing it).
/// - `seconds`, in process: create, hold, release and report whether macOS dropped it.
/// - `seconds` with `via_helper`: the same through a child helper, as the host does it.
pub fn virtual_display(
    width: u32,
    height: u32,
    seconds: Option<u64>,
    via_helper: bool,
    hidpi: bool,
    slot: u8,
    origin: Option<(i32, i32)>,
) -> Result<(), String> {
    use ec_platform::macos::display;
    use ec_platform::macos::virtual_display::{Helper, Spec, VirtualDisplay};
    let spec = Spec { slot, width, height, hidpi, origin };
    init_logging();
    let describe = |list: &[display::Display]| {
        list.iter()
            .map(|d| format!("{} {}x{} at {},{}", d.id, d.width, d.height, d.bounds.x, d.bounds.y))
            .collect::<Vec<_>>()
            .join("; ")
    };
    let Some(seconds) = seconds else {
        let vd = VirtualDisplay::create(&spec).map_err(|e| e.to_string())?;
        println!("ready {} {}x{}", vd.id(), width, height);
        let mut sink = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut sink);
        return Ok(());
    };
    println!("displays before: {}", describe(&display::list()));
    let start = std::time::Instant::now();
    let (id, holder): (u32, Box<dyn std::any::Any>) = if via_helper {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let helper = Helper::spawn(&exe, &spec)?;
        (helper.id(), Box::new(helper))
    } else {
        let vd = VirtualDisplay::create(&spec).map_err(|e| e.to_string())?;
        (vd.id(), Box::new(vd))
    };
    println!("created display {id} in {:.0} ms", start.elapsed().as_secs_f64() * 1000.0);
    println!("displays now: {}", describe(&display::list()));
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    let start = std::time::Instant::now();
    drop(holder);
    let gone = !display::list().iter().any(|d| d.id == id);
    println!("released in {:.0} ms; gone: {gone}", start.elapsed().as_secs_f64() * 1000.0);
    println!("displays after: {}", describe(&display::list()));
    if gone || !via_helper { Ok(()) } else { Err("the virtual display is still listed".into()) }
}

/// Encodes `frames` synthetic 2560x1440 NV12 frames, one in flight at a time so each
/// frame's encode time is its own, and writes the Annex B stream to `out`.
pub fn vt_encode(frames: u32, out: &Path) -> Result<(), String> {
    init_logging();
    if frames == 0 {
        return Err("--frames must be at least 1".into());
    }
    const W: usize = 2560;
    const H: usize = 1440;
    let cfg = EncoderConfig::new(W as u32, H as u32, 60);
    println!(
        "encoding {frames} synthetic {W}x{H} frames, HEVC, {} Mbit/s, 60 fps",
        cfg.bitrate_bps / 1_000_000
    );

    let (tx, rx) = mpsc::channel::<EncoderEvent>();
    let encoder = HevcEncoder::new(
        cfg,
        Box::new(move |event| {
            let _ = tx.send(event);
        }),
    )
    .map_err(|e| e.to_string())?;

    let buffer = synthetic::new_nv12_buffer(W, H).map_err(|s| format!("CVPixelBufferCreate: {s}"))?;
    let mut file = std::fs::File::create(out).map_err(|e| format!("{}: {e}", out.display()))?;

    let mut times = Vec::with_capacity(frames as usize);
    let (mut keyframes, mut bytes, mut bad_keyframes) = (0u32, 0u64, 0u32);
    let wall = Instant::now();
    for i in 0..frames {
        synthetic::fill_moving_pattern(&buffer, i).map_err(|s| format!("lock pixel buffer: {s}"))?;
        // Prove a keyframe on request: one in the middle of the run.
        if frames > 2 && i == frames / 2 {
            encoder.force_keyframe();
        }
        encoder.encode(&buffer, u64::from(i) * 16_667).map_err(|e| e.to_string())?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(EncoderEvent::Frame(f)) => {
                if f.keyframe {
                    keyframes += 1;
                    let first = ec_platform::annexb::split_nal_units(&f.data)
                        .first()
                        .map(|n| ec_platform::annexb::hevc_nal_type(n[0]));
                    if first != Some(ec_platform::annexb::HEVC_VPS) {
                        bad_keyframes += 1;
                    }
                }
                if f.pts_us != u64::from(i) * 16_667 {
                    return Err(format!("frame {i}: pts {} came back", f.pts_us));
                }
                bytes += f.data.len() as u64;
                times.push(f.encode_time);
                file.write_all(&f.data).map_err(|e| e.to_string())?;
            }
            Ok(EncoderEvent::Dropped { .. }) => return Err(format!("frame {i} was dropped")),
            Ok(EncoderEvent::Failed { message, .. }) => return Err(format!("frame {i}: {message}")),
            Err(_) => return Err(format!("frame {i}: no output within 5 s")),
        }
    }
    encoder.flush().map_err(|e| e.to_string())?;
    let total = wall.elapsed();

    let mut sorted = times.clone();
    sorted.sort();
    let sum: Duration = times.iter().sum();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!("frames: {}", times.len());
    println!("keyframes: {keyframes} (without VPS first: {bad_keyframes})");
    println!("bytes: {bytes} ({:.1} Mbit/s at 60 fps)", bytes as f64 * 8.0 * 60.0 / f64::from(frames) / 1e6);
    println!(
        "encode time per frame (submit to output): avg {:.2} ms, median {:.2} ms, p95 {:.2} ms, max {:.2} ms",
        ms(sum) / times.len() as f64,
        ms(percentile(&sorted, 0.5)),
        ms(percentile(&sorted, 0.95)),
        ms(*sorted.last().unwrap())
    );
    println!("wall time incl. pattern fill: {:.2} s", total.as_secs_f64());
    println!("wrote {}", out.display());
    if bad_keyframes > 0 {
        return Err("a keyframe did not start with a VPS".into());
    }
    Ok(())
}
