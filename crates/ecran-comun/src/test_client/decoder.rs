use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::probe::Rect;
use crate::Result;

const MAX_PIXELS: usize = 8192 * 8192;
/// An access unit delimiter written after each access unit. ffmpeg's raw HEVC parser ends a
/// picture only when the next one starts, which costs one frame interval; the delimiter says
/// the next one starts now. (`-fflags nobuffer` was tried and breaks decoding: "Error
/// constructing the frame RPS".)
const ACCESS_UNIT_DELIMITER: [u8; 7] = [0, 0, 0, 1, 0x46, 0x01, 0x50];

pub(super) struct DecodedFrame {
    pub at: Instant,
    pub size: (usize, usize),
    pub luma: Option<u8>,
    pub pipe_delay: Option<Duration>,
}

pub(super) struct Decoder {
    input: Option<mpsc::Sender<bytes::Bytes>>,
    pub frames: mpsc::UnboundedReceiver<DecodedFrame>,
    task: JoinHandle<Result<()>>,
}

impl Decoder {
    pub fn start(rect: Option<Rect>) -> Result<Self> {
        let mut child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "warning",
                "-nostdin",
                "-xerror",
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-threads",
                "4",
                "-flags",
                "low_delay",
                "-err_detect",
                "explode",
                "-f",
                "hevc",
                "-i",
                "pipe:0",
                "-map",
                "0:v:0",
                "-an",
                "-fps_mode",
                "passthrough",
                "-threads",
                "1",
                "-c:v",
                "pgm",
                "-pix_fmt",
                "gray",
                "-f",
                "image2pipe",
                "-flush_packets",
                "1",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("could not start ffmpeg for HEVC decoding: {error}"))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (input, mut units) = mpsc::channel::<bytes::Bytes>(8);
        let (sent, writes) = mpsc::channel(256);
        let (decoded, frames) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let write = async move {
                while let Some(unit) = units.recv().await {
                    // Record before the first byte: a decoded frame can be read before
                    // the writer wakes up from its final write_all poll.
                    sent.try_send(Instant::now()).map_err(|_| "ffmpeg exceeded 256 pending access units")?;
                    stdin.write_all(&unit).await?;
                    stdin.write_all(&ACCESS_UNIT_DELIMITER).await?;
                }
                stdin.shutdown().await?;
                Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
            };
            let read = read_frames(stdout, rect, writes, decoded);
            let wait = async {
                let status = child.wait().await?;
                if !status.success() {
                    return Err(format!("ffmpeg exited with {status}").into());
                }
                Ok(())
            };
            tokio::try_join!(write, read, wait)?;
            Ok(())
        });
        Ok(Self { input: Some(input), frames, task })
    }

    pub fn submit(&self, unit: bytes::Bytes) -> Result<()> {
        self.input.as_ref().expect("decoder input open").try_send(unit).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => "ffmpeg cannot keep up with the incoming stream".into(),
            mpsc::error::TrySendError::Closed(_) => "ffmpeg input closed".into(),
        })
    }

    pub async fn finish(&mut self) -> Result<()> {
        self.input.take();
        tokio::time::timeout(Duration::from_secs(5), &mut self.task)
            .await
            .map_err(|_| "timed out draining ffmpeg")??
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_frames(
    stdout: ChildStdout,
    rect: Option<Rect>,
    mut writes: mpsc::Receiver<Instant>,
    decoded: mpsc::UnboundedSender<DecodedFrame>,
) -> Result<()> {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut gray = Vec::new();
    // ffmpeg's PGM encoder prefixes each raw gray frame with its dimensions.
    while reader.read_line(&mut line).await? != 0 {
        if line.trim_end() != "P5" {
            return Err("unexpected ffmpeg PGM frame header".into());
        }
        line.clear();
        reader.read_line(&mut line).await?;
        let (width, height) = line.trim_end().split_once(' ').ok_or("missing decoded dimensions")?;
        let (width, height) = (width.parse::<usize>()?, height.parse::<usize>()?);
        let pixels = width
            .checked_mul(height)
            .filter(|&n| n > 0 && n <= MAX_PIXELS)
            .ok_or("decoded frame exceeds the supported pixel count")?;
        line.clear();
        reader.read_line(&mut line).await?;
        if line.trim_end() != "255" {
            return Err("ffmpeg did not emit 8-bit gray pixels".into());
        }
        line.clear();
        gray.resize(pixels, 0);
        reader.read_exact(&mut gray).await?;
        let at = Instant::now();
        let luma = rect.map(|rect| rect.mean(&gray, width, height)).transpose()?;
        // A low-delay stream has one picture per access unit in display order.
        let pipe_delay = writes.try_recv().ok().and_then(|sent| at.checked_duration_since(sent));
        if decoded.send(DecodedFrame { at, size: (width, height), luma, pipe_delay }).is_err() {
            break;
        }
    }
    Ok(())
}
