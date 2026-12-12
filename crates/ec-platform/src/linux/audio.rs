//! A PulseAudio monitor (the default one, or a named source) with nonblocking floating-point reads.

pub struct Monitor(ec_linux_media::PulseMonitor);

impl Monitor {
    /// Records `source`, or the default monitor when it is None.
    pub fn open(source: Option<&str>) -> Result<Self, String> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .ok_or("Pulse monitor: set XDG_RUNTIME_DIR to the running session's runtime directory")?;
        ec_linux_media::PulseMonitor::open(std::path::Path::new(&runtime), source).map(Self)
    }

    pub fn ready(&mut self) -> Result<bool, String> {
        self.0.ready()
    }

    pub fn read(&mut self, samples: &mut [f32]) -> Result<usize, String> {
        self.0.read(samples)
    }

    /// Waits for PulseAudio to signal readable audio or state change, up to `timeout`.
    pub fn wait(&mut self, timeout: std::time::Duration) {
        self.0.wait(timeout);
    }
}
