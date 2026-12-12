//! The compare step: decodes what the test client received and scores it against the
//! full-resolution RGB pattern.
//!
//! Inputs are the test client's `--dump` (the HEVC access units, back to back) and its
//! `--frame-log` (one row per received frame and loss event, see [`FrameLog`]). Like the
//! station, a frame that follows a loss is not shown until the next keyframe: those access
//! units are left out of the decode, and the picture on screen stays the last one shown.

use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::metrics::{bias, chroma_mse, laplacian_variance, psnr, ssim};
use crate::pattern::{Page, Reference, TEXT_ROWS};
use crate::{
    HEADER, HEIGHT, LOSS_AFTER_MARKER_S, LOSS_SECONDS, LOSS_TOLERANCE_S, Marker, Phase, SCROLL_END_S,
    STATIC_AFTER_S, WIDTH,
};

/// Where the timeline puts the loss, in the client's time: the last [`LOSS_SECONDS`] of the
/// second scroll, counted from the arrival of its first frame. `end` is where the still
/// phase starts, and where recovery is measured from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LossPlan {
    start: u64,
    end: u64,
}

impl LossPlan {
    fn from_scroll_start(scroll_start_us: Option<u64>) -> Option<Self> {
        let start = scroll_start_us? + (LOSS_AFTER_MARKER_S * 1e6).round() as u64;
        Some(Self { start, end: start + (LOSS_SECONDS * 1e6).round() as u64 })
    }
}

#[derive(Debug, PartialEq)]
enum Recovery {
    /// The loss did not run where the timeline puts it: no T7 figure.
    Invalid,
    /// Microseconds from the planned end of the loss to the first clean picture on screen.
    After(u64),
    Never,
}

/// T7 from the loss as it ran (`start`, `end`) and the frames shown, in order, as (arrival
/// in microseconds, clean).
fn recovery(plan: Option<LossPlan>, start: u64, end: u64, shown: &[(u64, bool)]) -> Recovery {
    let tolerance = (LOSS_TOLERANCE_S * 1e6) as u64;
    let Some(plan) =
        plan.filter(|p| start.abs_diff(p.start) <= tolerance && end.abs_diff(p.end) <= tolerance)
    else {
        return Recovery::Invalid;
    };
    if shown.iter().rfind(|(t, _)| *t <= plan.end).is_some_and(|(_, clean)| *clean) {
        return Recovery::After(0);
    }
    shown
        .iter()
        .find(|(t, clean)| *t > plan.end && *clean)
        .map_or(Recovery::Never, |(t, _)| Recovery::After(t - plan.end))
}

/// T1: the still text's luma SSIM; also what "clean again" means after the loss (T7).
pub const T1_TEXT_SSIM: f64 = 0.985;

/// The frame log's first line.
pub const FRAME_LOG_HEADER: &str = "kind,t_us,index,bytes,keyframe,used_fec,value";

/// One row of the frame log. `t_us` counts from the first received frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    /// A received frame.
    Frame {
        t_us: u64,
        index: u32,
        bytes: usize,
        keyframe: bool,
        used_fec: bool,
    },
    /// `count` frames were lost before the next received one.
    Lost {
        t_us: u64,
        count: u64,
    },
    /// The client began dropping `percent` of the host's packets.
    LossStart {
        t_us: u64,
        percent: u32,
    },
    LossEnd {
        t_us: u64,
    },
}

impl Row {
    pub fn csv(&self) -> String {
        match *self {
            Row::Frame { t_us, index, bytes, keyframe, used_fec } => {
                format!("F,{t_us},{index},{bytes},{},{},0", u8::from(keyframe), u8::from(used_fec))
            }
            Row::Lost { t_us, count } => format!("L,{t_us},0,0,0,0,{count}"),
            Row::LossStart { t_us, percent } => format!("S,{t_us},0,0,0,0,{percent}"),
            Row::LossEnd { t_us } => format!("E,{t_us},0,0,0,0,0"),
        }
    }

    fn parse(line: &str) -> Result<Self, String> {
        let f: Vec<&str> = line.split(',').collect();
        if f.len() != 7 {
            return Err(format!("frame log row has {} fields: {line}", f.len()));
        }
        let num = |i: usize| f[i].parse::<u64>().map_err(|_| format!("bad number in frame log row: {line}"));
        let t_us = num(1)?;
        Ok(match f[0] {
            "F" => Row::Frame {
                t_us,
                index: num(2)? as u32,
                bytes: num(3)? as usize,
                keyframe: num(4)? == 1,
                used_fec: num(5)? == 1,
            },
            "L" => Row::Lost { t_us, count: num(6)? },
            "S" => Row::LossStart { t_us, percent: num(6)? as u32 },
            "E" => Row::LossEnd { t_us },
            other => return Err(format!("unknown frame log row kind {other:?}")),
        })
    }
}

pub struct FrameLog(pub Vec<Row>);

impl FrameLog {
    pub fn read(path: &Path) -> Result<Self, String> {
        let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut rows = Vec::new();
        for (n, line) in std::io::BufReader::new(file).lines().enumerate() {
            let line = line.map_err(|e| e.to_string())?;
            if n == 0 {
                if line != FRAME_LOG_HEADER {
                    return Err(format!("{} is not a quality frame log", path.display()));
                }
                continue;
            }
            if !line.is_empty() {
                rows.push(Row::parse(&line)?);
            }
        }
        Ok(Self(rows))
    }
}

pub struct Options<'a> {
    pub dump: &'a Path,
    pub frame_log: &'a Path,
    /// The host's nominal frame rate (the frame-interval target is relative to it).
    pub host_fps: f64,
    /// Where to write one CSV row per decoded frame, if anywhere.
    pub frames_csv: Option<&'a Path>,
    /// Where to write the static picture: `static_decoded.yuv` (the whole decoded frame,
    /// yuv420p) and `static_reference_y.gray` / `static_decoded_y.gray` (the luma below the
    /// header, 2560x1392), e.g. to check the SSIM with ffmpeg's `ssim` filter.
    pub export_dir: Option<&'a Path>,
}

/// What one decoded frame scored.
struct Scored {
    t_us: u64,
    keyframe: bool,
    marker: Option<Marker>,
    ssim: f64,
    cb_mse: f64,
    cr_mse: f64,
    /// Only for frames at offset 0: the text section.
    text: Option<TextScore>,
}

#[derive(Clone, Copy)]
struct TextScore {
    ssim: f64,
    cb_mse: f64,
    cr_mse: f64,
    laplacian_ratio: f64,
    bias: [f64; 3],
}

struct Received {
    t_us: u64,
    bytes: usize,
    keyframe: bool,
    used_fec: bool,
    /// Decoded and put on screen (not waiting for a keyframe after a loss).
    shown: bool,
}

/// Decodes `units` with ffmpeg and hands each decoded yuv420p frame to `each`, in order.
/// Returns how many frames came out.
fn decode(units: &[&[u8]], mut each: impl FnMut(usize, &[u8])) -> Result<usize, String> {
    let mut child = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "hevc", "-i", "pipe:0"])
        .args([
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start ffmpeg: {e}"))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let data: Vec<u8> = units.concat();
    let writer = std::thread::spawn(move || stdin.write_all(&data));
    let mut stdout = child.stdout.take().expect("piped stdout");
    let size = WIDTH * HEIGHT * 3 / 2;
    let mut frame = vec![0u8; size];
    let mut count = 0;
    loop {
        match stdout.read_exact(&mut frame) {
            Ok(()) => {
                each(count, &frame);
                count += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    let _ = writer.join();
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("ffmpeg exited with {status}"));
    }
    Ok(count)
}

/// Luma SSIM of the whole screen below the header: `reference` and `picture` are
/// `WIDTH` x (`HEIGHT` - `HEADER`) planes, as [`Reference::screen`] gives them.
pub fn full_luma_ssim(reference: &[u8], picture: &[u8]) -> f64 {
    ssim(reference, picture, WIDTH, HEIGHT - HEADER)
}

/// The text section's luma SSIM and Laplacian ratio (picture / reference) of a still
/// picture at offset 0; planes as for [`full_luma_ssim`].
pub fn text_luma(reference: &[u8], picture: &[u8]) -> (f64, f64) {
    let n = TEXT_ROWS * WIDTH;
    let (r, p) = (&reference[..n], &picture[..n]);
    (
        ssim(r, p, WIDTH, TEXT_ROWS),
        laplacian_variance(p, WIDTH, TEXT_ROWS) / laplacian_variance(r, WIDTH, TEXT_ROWS),
    )
}

fn score(frame: &[u8], reference: &Reference, t_us: u64, keyframe: bool) -> Scored {
    let (y, rest) = frame.split_at(WIDTH * HEIGHT);
    let (u, v) = rest.split_at(WIDTH * HEIGHT / 4);
    let marker = Marker::read(y, WIDTH);
    let offset = marker.map_or(0, |m| m.offset);
    let [ry, rcb, rcr] = reference.screen(offset);
    let rows = HEIGHT - HEADER;
    let (cy, cu, cv) = (&y[HEADER * WIDTH..], &u[HEADER / 2 * WIDTH / 2..], &v[HEADER / 2 * WIDTH / 2..]);
    let text = (marker.is_some() && offset == 0).then(|| {
        let n = TEXT_ROWS * WIDTH;
        let (ssim, laplacian_ratio) = text_luma(&ry, cy);
        TextScore {
            ssim,
            cb_mse: chroma_mse(&rcb[..n], cu, WIDTH, TEXT_ROWS),
            cr_mse: chroma_mse(&rcr[..n], cv, WIDTH, TEXT_ROWS),
            laplacian_ratio,
            bias: [
                bias(&ry[..n], &cy[..n]),
                bias(&rcb[..n], &upsample(cu, TEXT_ROWS)),
                bias(&rcr[..n], &upsample(cv, TEXT_ROWS)),
            ],
        }
    });
    Scored {
        t_us,
        keyframe,
        marker,
        ssim: full_luma_ssim(&ry, cy),
        cb_mse: chroma_mse(&rcb, cu, WIDTH, rows),
        cr_mse: chroma_mse(&rcr, cv, WIDTH, rows),
        text,
    }
}

/// Chroma MSE (Cb, Cr) of the text section of a perfect 4:2:0 picture: each 2x2 block's
/// mean, against the full-resolution reference. The best any 4:2:0 stream can score.
fn chroma_ceiling(reference: &Reference) -> [f64; 2] {
    let [_, cb, cr] = reference.screen(0);
    [cb, cr].map(|plane| {
        let half: Vec<u8> = (0..TEXT_ROWS / 2)
            .flat_map(|cy| {
                let plane = &plane;
                (0..WIDTH / 2).map(move |cx| {
                    let at = |dy: usize, dx: usize| u32::from(plane[(cy * 2 + dy) * WIDTH + cx * 2 + dx]);
                    ((at(0, 0) + at(0, 1) + at(1, 0) + at(1, 1) + 2) / 4) as u8
                })
            })
            .collect();
        chroma_mse(&plane[..TEXT_ROWS * WIDTH], &half, WIDTH, TEXT_ROWS)
    })
}

fn upsample(half: &[u8], rows: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(WIDTH * rows);
    for y in 0..rows {
        for x in 0..WIDTH {
            out.push(half[(y / 2) * (WIDTH / 2) + x / 2]);
        }
    }
    out
}

fn percentile(values: &mut [f64], q: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    if values.is_empty() {
        return f64::NAN;
    }
    values[((values.len() as f64 * q).ceil() as usize).clamp(1, values.len()) - 1]
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    match values.len() {
        0 => f64::NAN,
        n if n % 2 == 1 => values[n / 2],
        n => (values[n / 2 - 1] + values[n / 2]) / 2.0,
    }
}

/// Runs the compare and writes one line per metric to `out`.
pub fn run(options: &Options, out: &mut impl Write) -> Result<(), String> {
    let log = FrameLog::read(options.frame_log)?;
    let dump = std::fs::read(options.dump).map_err(|e| format!("{}: {e}", options.dump.display()))?;
    let mut received = Vec::new();
    let mut waiting = false;
    let (mut loss_start, mut loss_end, mut loss_percent) = (None, None, 0);
    let mut lost_events = Vec::new();
    for row in &log.0 {
        match *row {
            Row::Frame { t_us, bytes, keyframe, used_fec, .. } => {
                if keyframe {
                    waiting = false;
                }
                received.push(Received { t_us, bytes, keyframe, used_fec, shown: !waiting });
            }
            Row::Lost { t_us, count } => {
                waiting = true;
                lost_events.push((t_us, count));
            }
            Row::LossStart { t_us, percent } => {
                loss_start = Some(t_us);
                loss_percent = percent;
            }
            Row::LossEnd { t_us } => loss_end = Some(t_us),
        }
    }
    let total: usize = received.iter().map(|r| r.bytes).sum();
    if total != dump.len() || received.is_empty() {
        return Err(format!(
            "the frame log lists {} frames and {total} bytes, the dump has {} bytes",
            received.len(),
            dump.len()
        ));
    }
    let mut units = Vec::new();
    let mut at = 0;
    for r in &received {
        if r.shown {
            units.push(&dump[at..at + r.bytes]);
        }
        at += r.bytes;
    }
    let page = Page::new();
    let reference = Reference::new(&page);
    let shown: Vec<&Received> = received.iter().filter(|r| r.shown).collect();
    let mut scored: Vec<Scored> = Vec::with_capacity(shown.len());
    // The static picture is the last still frame within 3 s of the first one.
    let mut first_still: Option<u64> = None;
    let mut still_frame: Option<Vec<u8>> = None;
    let decoded = decode(&units, |i, frame| {
        if let Some(r) = shown.get(i) {
            let s = score(frame, &reference, r.t_us, r.keyframe);
            if s.marker.is_some_and(|m| m.phase == Phase::Static) {
                let first = *first_still.get_or_insert(r.t_us);
                if r.t_us <= first + (STATIC_AFTER_S * 1e6) as u64 {
                    still_frame = Some(frame.to_vec());
                }
            }
            scored.push(s);
        }
    })?;
    if decoded != units.len() {
        return Err(format!("ffmpeg decoded {decoded} frames from {} access units", units.len()));
    }
    if let Some(path) = options.frames_csv {
        let mut csv = String::from("t_us,keyframe,phase,offset,ssim,cb_psnr,cr_psnr\n");
        for s in &scored {
            let (phase, offset) = s.marker.map_or((-1, -1), |m| (m.phase as i32, i32::from(m.offset)));
            csv += &format!(
                "{},{},{phase},{offset},{:.5},{:.2},{:.2}\n",
                s.t_us,
                u8::from(s.keyframe),
                s.ssim,
                psnr(s.cb_mse),
                psnr(s.cr_mse)
            );
        }
        std::fs::write(path, csv).map_err(|e| format!("{}: {e}", path.display()))?;
    }

    let phase_start =
        |phase: Phase| scored.iter().find(|s| s.marker.is_some_and(|m| m.phase == phase)).map(|s| s.t_us);
    let scroll_start = phase_start(Phase::Scroll).ok_or("no scrolling frame was decoded")?;
    let static_start = phase_start(Phase::Static).ok_or("no frame after the scroll was decoded")?;
    let last_shown_by = |t: u64| scored.iter().rfind(|s| s.t_us <= t);

    // Static: what is on screen 3 s after the scroll stopped.
    let static_at = static_start + (STATIC_AFTER_S * 1e6) as u64;
    let still = last_shown_by(static_at).ok_or("nothing shown at the static time")?;
    if still.marker.is_none_or(|m| m.phase != Phase::Static) {
        return Err("the picture on screen at the static time is not the still pattern".into());
    }
    let text = still.text.ok_or("the still picture is not at offset 0")?;
    if let (Some(dir), Some(frame)) = (options.export_dir, &still_frame) {
        let [ry, _, _] = reference.screen(0);
        let write = |name: &str, data: &[u8]| {
            std::fs::write(dir.join(name), data).map_err(|e| format!("{name}: {e}"))
        };
        write("static_decoded.yuv", frame)?;
        write("static_decoded_y.gray", &frame[HEADER * WIDTH..WIDTH * HEIGHT])?;
        write("static_reference_y.gray", &ry)?;
    }
    writeln!(out, "static_text_luma_ssim {:.4}  (T1 >= 0.985)", text.ssim).map_err(|e| e.to_string())?;
    let chroma = psnr((text.cb_mse + text.cr_mse) / 2.0);
    let [ceiling_cb, ceiling_cr] = chroma_ceiling(&reference);
    writeln!(
        out,
        "static_text_chroma_psnr {chroma:.2} dB  (Cb {:.2}, Cr {:.2}; T2 >= 24.5; a perfect 4:2:0 picture gets {:.2})",
        psnr(text.cb_mse),
        psnr(text.cr_mse),
        psnr((ceiling_cb + ceiling_cr) / 2.0)
    )
    .map_err(|e| e.to_string())?;
    writeln!(out, "static_full_luma_ssim {:.4}  (whole screen below the header)", still.ssim)
        .map_err(|e| e.to_string())?;
    writeln!(out, "static_laplacian_ratio {:.3}  (decoded / reference, text section)", text.laplacian_ratio)
        .map_err(|e| e.to_string())?;
    writeln!(
        out,
        "static_level_bias Y {:+.2} Cb {:+.2} Cr {:+.2}  (mean decoded - reference, code values)",
        text.bias[0], text.bias[1], text.bias[2]
    )
    .map_err(|e| e.to_string())?;
    if let Some(first) = scored.first().filter(|s| s.keyframe)
        && let Some(t) = first.text
    {
        writeln!(out, "first_keyframe_text_luma_ssim {:.4}", t.ssim).map_err(|e| e.to_string())?;
    }

    // Scroll.
    let mut scroll_ssim: Vec<f64> = scored
        .iter()
        .filter(|s| s.marker.is_some_and(|m| m.phase == Phase::Scroll))
        .map(|s| s.ssim)
        .collect();
    let scroll_chroma: Vec<f64> = scored
        .iter()
        .filter(|s| s.marker.is_some_and(|m| m.phase == Phase::Scroll))
        .map(|s| (s.cb_mse + s.cr_mse) / 2.0)
        .collect();
    let worst = scroll_ssim.iter().copied().fold(f64::INFINITY, f64::min);
    writeln!(out, "scroll_luma_ssim_median {:.4}  (T3 >= 0.95)", median(&mut scroll_ssim))
        .map_err(|e| e.to_string())?;
    writeln!(out, "scroll_luma_ssim_worst {worst:.4}  (T3 >= 0.90)").map_err(|e| e.to_string())?;
    let mean_mse = scroll_chroma.iter().sum::<f64>() / scroll_chroma.len().max(1) as f64;
    writeln!(out, "scroll_chroma_psnr {:.2} dB", psnr(mean_mse)).map_err(|e| e.to_string())?;
    let window: Vec<&Received> =
        received.iter().filter(|r| r.t_us >= scroll_start && r.t_us < static_start).collect();
    let seconds = (static_start - scroll_start) as f64 / 1e6;
    let fps = window.len() as f64 / seconds;
    writeln!(
        out,
        "scroll_fps {fps:.1}  (host {:.0}; T4 >= {:.1})",
        options.host_fps,
        options.host_fps * 0.95
    )
    .map_err(|e| e.to_string())?;
    let mut intervals: Vec<f64> =
        window.windows(2).map(|w| (w[1].t_us - w[0].t_us) as f64 / 1000.0).collect();
    let nominal = 1000.0 / options.host_fps;
    writeln!(
        out,
        "scroll_interval_p95_ms {:.2}  (nominal {nominal:.2}; T5 <= {:.2})",
        percentile(&mut intervals, 0.95),
        nominal * 1.5
    )
    .map_err(|e| e.to_string())?;
    let bytes: usize = window.iter().map(|r| r.bytes).sum();
    writeln!(out, "scroll_mbps {:.2}  (T9 <= 80)", bytes as f64 * 8.0 / seconds / 1e6)
        .map_err(|e| e.to_string())?;

    // Whole run.
    let span = (received.last().map_or(0, |r| r.t_us) as f64 / 1e6).max(1e-6);
    writeln!(out, "run_mbps {:.2}  (over {span:.1} s)", total as f64 * 8.0 / span / 1e6)
        .map_err(|e| e.to_string())?;
    let keyframes = received.iter().filter(|r| r.keyframe).count();
    writeln!(
        out,
        "keyframes_per_min {:.1}  ({keyframes} keyframes in {span:.1} s, the first included)",
        keyframes as f64 * 60.0 / span
    )
    .map_err(|e| e.to_string())?;

    // Loss and recovery. Clean again means T1 again: the still pattern with its text at
    // the T1 luma SSIM.
    match (loss_start, loss_end) {
        (Some(start), Some(end)) => {
            let lost: u64 = lost_events.iter().filter(|(t, _)| *t >= start).map(|(_, n)| n).sum();
            let fec = received.iter().filter(|r| r.t_us >= start && r.t_us <= end && r.used_fec).count();
            let hidden = received.iter().filter(|r| r.t_us >= start && !r.shown).count();
            let text_ssim = |s: &Scored| s.text.map_or(0.0, |t| t.ssim);
            let shown: Vec<(u64, bool)> = scored
                .iter()
                .map(|s| {
                    let clean =
                        s.marker.is_some_and(|m| m.phase == Phase::Settle) && text_ssim(s) >= T1_TEXT_SSIM;
                    (s.t_us, clean)
                })
                .collect();
            let plan = LossPlan::from_scroll_start(phase_start(Phase::LossScroll));
            match recovery(plan, start, end, &shown) {
                Recovery::Invalid => writeln!(
                    out,
                    "loss_recovery_ms invalid  (loss {:.3}-{:.3} s, the timeline puts it at {}; tolerance {:.0} ms)",
                    start as f64 / 1e6,
                    end as f64 / 1e6,
                    plan.map_or("nothing (no frame of the second scroll)".into(), |p| format!(
                        "{:.3}-{:.3} s",
                        p.start as f64 / 1e6,
                        p.end as f64 / 1e6
                    )),
                    LOSS_TOLERANCE_S * 1000.0
                ),
                Recovery::After(us) => writeln!(
                    out,
                    "loss_recovery_ms {:.1}  (from the end of the scroll; T7 <= 300)",
                    us as f64 / 1000.0
                ),
                Recovery::Never => writeln!(
                    out,
                    "loss_recovery_ms none  (text never back at T1 SSIM {T1_TEXT_SSIM} by the end of the run; T7 <= 300)"
                ),
            }
            .map_err(|e| e.to_string())?;
            let settled =
                scored.iter().filter(|s| s.t_us > end && s.marker.is_some_and(|m| m.phase == Phase::Settle));
            if let Some(best) = settled.clone().max_by(|a, b| text_ssim(a).total_cmp(&text_ssim(b))) {
                let last = settled.clone().next_back().map_or(0.0, text_ssim);
                writeln!(
                    out,
                    "loss_settle_text_ssim last {last:.4}, best {:.4} at {:.0} ms after the loss  (before the loss: {:.4})",
                    text_ssim(best),
                    (best.t_us - end) as f64 / 1000.0,
                    text.ssim
                )
                .map_err(|e| e.to_string())?;
            }
            writeln!(
                out,
                "loss_detail {loss_percent}% from {:.3} to {:.3} s: frames lost {lost}, repaired by FEC {fec}, not shown {hidden}",
                start as f64 / 1e6,
                end as f64 / 1e6,
            )
            .map_err(|e| e.to_string())?;
        }
        _ => writeln!(out, "loss_recovery_ms n/a  (no loss injected)").map_err(|e| e.to_string())?,
    }
    let unreadable = scored.iter().filter(|s| s.marker.is_none()).count();
    writeln!(
        out,
        "frames received {}, decoded {}, unreadable markers {unreadable}; timeline_offset_ms {:.0} (host clock ahead of the first received frame)",
        received.len(),
        scored.len(),
        SCROLL_END_S * 1000.0 - static_start as f64 / 1000.0
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_log_rows_round_trip() {
        let rows = [
            Row::Frame { t_us: 16_667, index: 3, bytes: 1234, keyframe: true, used_fec: false },
            Row::Lost { t_us: 20_000, count: 2 },
            Row::LossStart { t_us: 17_000_000, percent: 5 },
            Row::LossEnd { t_us: 18_000_000 },
        ];
        for row in rows {
            assert_eq!(Row::parse(&row.csv()), Ok(row));
        }
        assert!(Row::parse("X,1,0,0,0,0,0").is_err());
        assert!(Row::parse("F,1,2").is_err());
    }

    /// The second scroll's first frame arrives at 16.05 s: the loss belongs at 17.05-18.05 s.
    fn plan() -> Option<LossPlan> {
        LossPlan::from_scroll_start(Some(16_050_000))
    }

    #[test]
    fn a_perfect_stream_recovers_at_once_after_a_loss_at_the_end_of_the_scroll() {
        assert_eq!(plan(), Some(LossPlan { start: 17_050_000, end: 18_050_000 }));
        // Scroll frames, then the first still frame right as the scroll ends, already clean.
        let shown = [(17_900_000, false), (18_040_000, false), (18_052_000, true), (18_070_000, true)];
        assert_eq!(recovery(plan(), 17_051_000, 18_050_500, &shown), Recovery::After(2_000));
        // A still frame shown a moment before the planned end counts as clean at once.
        let early = [(18_040_000, true)];
        assert_eq!(recovery(plan(), 17_050_000, 18_050_000, &early), Recovery::After(0));
    }

    #[test]
    fn recovery_counts_from_the_planned_end_until_a_clean_still_frame() {
        let shown = [(18_052_000, false), (18_300_000, false), (18_450_000, true)];
        assert_eq!(recovery(plan(), 17_050_000, 18_050_000, &shown), Recovery::After(400_000));
        assert_eq!(recovery(plan(), 17_050_000, 18_050_000, &shown[..2]), Recovery::Never);
    }

    #[test]
    fn a_loss_away_from_its_place_on_the_timeline_is_invalid() {
        // Ends at 18.1 s although the still phase starts at 18.0 s; the first still frame
        // shown is at 18.25 s.
        let shown = [(18_250_000, true)];
        let at_18 = LossPlan::from_scroll_start(Some(16_000_000));
        assert_eq!(recovery(at_18, 17_000_000, 18_100_000, &shown), Recovery::Invalid);
        assert_eq!(recovery(at_18, 17_100_000, 18_000_000, &shown), Recovery::Invalid);
        assert_eq!(recovery(None, 17_000_000, 18_000_000, &shown), Recovery::Invalid);
        assert_eq!(recovery(at_18, 17_010_000, 18_010_000, &shown), Recovery::After(250_000));
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let mut v: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(percentile(&mut v, 0.95), 19.0);
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&mut [4.0, 1.0, 2.0, 3.0]), 2.5);
    }
}
