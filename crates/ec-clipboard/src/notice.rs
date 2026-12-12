//! Desktop notices carry counts and sizes only.

/// Show a notice on Linux or macOS. Returns whether the helper reported success.
pub fn notify(title: &str, body: &str) -> bool {
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut cmd = std::process::Command::new("notify-send");
        cmd.args(["--", title, body]);
        cmd
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut cmd = std::process::Command::new("osascript");
        cmd.arg("-e").arg(format!(
            "display notification {} with title {}",
            apple_string(body),
            apple_string(title)
        ));
        cmd
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::process::Stdio;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (title, body);
        false
    }
}

#[cfg(any(test, target_os = "macos"))]
fn apple_string(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"").replace(['\r', '\n'], " ");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    #[test]
    fn notification_text_stays_inside_the_applescript_string() {
        assert!(super::apple_string("quote\" slash\\\nnext") == "\"quote\\\" slash\\\\ next\"");
    }
}
