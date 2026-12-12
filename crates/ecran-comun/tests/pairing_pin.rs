//! The pairing PIN never reaches a log: without a terminal it goes to a 0600 file in the
//! state dir that disappears when the pairing window closes.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Kills the host when the test ends, however it ends.
struct Host(std::process::Child);

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn pin_goes_to_a_private_file_and_not_to_the_logs() {
    let state = tempfile::tempdir().unwrap();
    let pin_file = state.path().join("pairing-pin");
    let mut host = Host(
        Command::new(env!("CARGO_BIN_EXE_ecran-comun"))
            .args(["--state-dir"])
            .arg(state.path())
            .args(["host", "--synthetic", "--bind", "127.0.0.1:0", "--pair", "3", "--no-clipboard"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_until("the PIN file", Duration::from_secs(20), || pin_file.exists());
    let pin = std::fs::read_to_string(&pin_file).unwrap();
    let pin = pin.trim();
    assert!(pin.len() == 6 && pin.bytes().all(|b| b.is_ascii_digit()), "PIN file holds the PIN: {pin:?}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&pin_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "PIN file is private");
    }
    wait_until("the PIN file to go with the pairing window", Duration::from_secs(10), || {
        !Path::new(&pin_file).exists()
    });
    host.0.kill().unwrap();
    host.0.wait().unwrap();
    let (mut out, mut err) = (String::new(), String::new());
    host.0.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    host.0.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    assert!(!out.contains(pin) && !err.contains(pin), "PIN leaked into stdout/stderr:\n{out}\n{err}");
}
