//! The Linux station's Hyprland key bindings, plus re-exports of the shared Unix control socket.
//!
//! While the stream window is hidden, Hyprland owns the keyboard, so the switch chords are
//! registered as runtime Hyprland binds (`hyprctl keyword bind`) that run
//! `ecran-comun station switch N`, which talks to the running station over a Unix socket.
//! The binds live only in the running compositor; nothing is written to the Hyprland config,
//! and Stop removes them. While the window is focused, its keyboard grab inhibits Hyprland's
//! shortcuts and the station sees the chords itself.

use std::path::Path;
use std::process::Command;

use ec_core::proto::input::modifier;

use crate::config::Hotkey;
pub use crate::station_control::{
    ControlReply, ControlRequest, Reply, Request, control_socket_path, listen, listen_json, listen_json_at,
    remove_control_socket, remove_socket, send, send_json, send_json_at, socket_path,
};

/// The modifier names and the key of a chord, as Hyprland spells them.
fn chord_parts(key: &Hotkey) -> (Vec<&'static str>, String) {
    let mods = [
        (modifier::CTRL, "CTRL"),
        (modifier::ALT, "ALT"),
        (modifier::SHIFT, "SHIFT"),
        (modifier::META, "SUPER"),
    ]
    .into_iter()
    .filter(|(bit, _)| key.modifiers & bit != 0)
    .map(|(_, name)| name)
    .collect();
    (mods, char::from(key.vk as u8).to_ascii_lowercase().to_string())
}

/// Hyprland's classic name for a chord: `"CTRL ALT, 2"`.
fn hypr_chord(key: &Hotkey) -> String {
    let (mods, key) = chord_parts(key);
    format!("{}, {key}", mods.join(" "))
}

/// Hyprland's Lua name for a chord: `"CTRL + ALT + 2"`.
fn lua_chord(key: &Hotkey) -> String {
    let (mut parts, key) = chord_parts(key);
    parts.push(&key);
    parts.join(" + ")
}

fn hyprctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("hyprctl").args(args).output().map_err(|e| format!("hyprctl: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !out.status.success() || !(text == "ok" || args.first() == Some(&"-j")) {
        return Err(format!("hyprctl {}: {text}", args.join(" ")));
    }
    Ok(text)
}

/// The runtime binds this station added, removed again by [`HyprBinds::clear`].
#[derive(Default)]
pub struct HyprBinds {
    /// Each bind with the way it was added: Lua (`hyprctl eval`) or the classic `keyword`.
    chords: Vec<(Hotkey, bool)>,
}

/// A Lua string literal.
fn lua_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

impl HyprBinds {
    /// Binds each chord to `<exe> station switch <slot>`. A chord Hyprland already binds is
    /// left alone and reported; the station still sees it while its window is focused.
    pub fn bind(&mut self, exe: &Path, hotkeys: impl IntoIterator<Item = (u8, Hotkey)>) -> Vec<String> {
        self.bind_commands(
            hotkeys.into_iter().map(|(slot, key)| (key, format!("{} station switch {slot}", exe.display()))),
            "it works only while the stream is in front",
        )
    }

    /// Binds each chord to run its command, replacing the binds added before. A chord
    /// Hyprland already binds is left alone and reported with `when_taken` appended, unless
    /// that bind runs one of our own commands (left behind by a crash): it is removed and
    /// bound again here, so it goes on exit.
    /// A Lua config (Omarchy) takes `hyprctl eval`; a classic one `hyprctl keyword`.
    pub fn bind_commands(
        &mut self,
        binds: impl IntoIterator<Item = (Hotkey, String)>,
        when_taken: &str,
    ) -> Vec<String> {
        self.clear();
        let existing = hyprctl(&["-j", "binds"]).unwrap_or_default();
        let mut problems = Vec::new();
        for (key, command) in binds {
            let chord = hypr_chord(&key);
            match existing_bind(&existing, &key) {
                ExistingBind::Free => {}
                ExistingBind::Foreign => {
                    problems.push(format!("Hyprland already binds {chord}; {when_taken}"));
                    continue;
                }
                ExistingBind::Ours => {
                    if let Err(e) = unbind(&key, true).or_else(|_| unbind(&key, false)) {
                        problems.push(format!("could not remove the old bind {chord}: {e}"));
                        continue;
                    }
                }
            }
            let lua = format!(
                "hl.bind({}, hl.dsp.exec_cmd({}))",
                lua_string(&lua_chord(&key)),
                lua_string(&command)
            );
            match hyprctl(&["eval", &lua]) {
                Ok(_) => self.chords.push((key, true)),
                Err(lua_error) => match hyprctl(&["keyword", "bind", &format!("{chord}, exec, {command}")]) {
                    Ok(_) => self.chords.push((key, false)),
                    Err(e) => problems.push(format!("{lua_error}; {e}")),
                },
            }
        }
        problems
    }

    pub fn clear(&mut self) {
        for (key, lua) in self.chords.drain(..) {
            if let Err(e) = unbind(&key, lua) {
                eprintln!("could not remove the Hyprland bind {}: {e}", hypr_chord(&key));
            }
        }
    }
}

impl Drop for HyprBinds {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Removes a runtime bind, the Lua way (`hyprctl eval`) or the classic `keyword` way.
fn unbind(key: &Hotkey, lua: bool) -> Result<String, String> {
    if lua {
        hyprctl(&["eval", &format!("hl.unbind({})", lua_string(&lua_chord(key)))])
    } else {
        hyprctl(&["keyword", "unbind", &hypr_chord(key)])
    }
}

/// What `hyprctl -j binds` already has on a chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingBind {
    /// Nothing.
    Free,
    /// Only binds running one of our commands, left behind by a run that did not clean up.
    Ours,
    /// Somebody else's bind.
    Foreign,
}

/// Whether an exec command is exactly one this crate binds: `<path>/ecran-comun-app --quick`
/// or `<path>/ecran-comun station switch <slot>`, from any install path. The path must be one
/// plain token (no whitespace or shell characters), so a command that wraps or chains ours
/// (`uwsm app -- <path> --quick`, `x && <path> --quick`) is somebody else's.
fn is_our_command(command: &str) -> bool {
    let named = |exe: &str, name: &str| {
        let plain = !exe.is_empty()
            && !exe.chars().any(|c| c.is_whitespace() || ";&|$`'\"()<>\\*?[]{}~#!".contains(c));
        let file = Path::new(exe).file_name().and_then(|f| f.to_str());
        plain && file.is_some_and(|f| f == name || f.strip_suffix(std::env::consts::EXE_SUFFIX) == Some(name))
    };
    match command.split(' ').collect::<Vec<_>>()[..] {
        [exe, "--quick"] => named(exe, "ecran-comun-app"),
        [exe, "station", "switch", slot] => {
            !slot.is_empty() && slot.bytes().all(|b| b.is_ascii_digit()) && named(exe, "ecran-comun")
        }
        _ => false,
    }
}

/// What `hyprctl -j binds` output has on this chord (outside submaps). Hyprland's modmask
/// bits: SHIFT 1, CTRL 4, ALT 8, SUPER 64.
fn existing_bind(binds_json: &str, key: &Hotkey) -> ExistingBind {
    let mask = [(modifier::SHIFT, 1), (modifier::CTRL, 4), (modifier::ALT, 8), (modifier::META, 64)]
        .into_iter()
        .filter(|(bit, _)| key.modifiers & bit != 0)
        .fold(0u64, |m, (_, v)| m | v);
    let name = char::from(key.vk as u8).to_ascii_lowercase().to_string();
    let Ok(serde_json::Value::Array(binds)) = serde_json::from_str(binds_json) else {
        return ExistingBind::Free;
    };
    let mut on_chord = binds
        .iter()
        .filter(|b| {
            b["modmask"].as_u64() == Some(mask)
                && b["key"].as_str().is_some_and(|k| k.eq_ignore_ascii_case(&name))
                && b["submap"].as_str().is_none_or(|s| s.is_empty())
        })
        .peekable();
    if on_chord.peek().is_none() {
        return ExistingBind::Free;
    }
    let ours = |b: &serde_json::Value| {
        b["dispatcher"].as_str().is_some_and(|d| d == "exec" || d == "execr")
            && b["arg"].as_str().is_some_and(is_our_command)
    };
    if on_chord.all(ours) { ExistingBind::Ours } else { ExistingBind::Foreign }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_chords_like_hyprland() {
        let key: Hotkey = "Ctrl+Alt+2".parse().unwrap();
        assert_eq!(hypr_chord(&key), "CTRL ALT, 2");
        let key: Hotkey = "Win+Shift+M".parse().unwrap();
        assert_eq!(hypr_chord(&key), "SHIFT SUPER, m");
    }

    #[test]
    fn writes_lua_binds() {
        let key: Hotkey = "Ctrl+Alt+2".parse().unwrap();
        assert_eq!(lua_chord(&key), "CTRL + ALT + 2");
        let key: Hotkey = "Win+Shift+M".parse().unwrap();
        assert_eq!(lua_chord(&key), "SHIFT + SUPER + m");
        assert_eq!(lua_string(r#"/a b/"x"\y"#), r#""/a b/\"x\"\\y""#);
    }

    #[test]
    fn finds_existing_binds() {
        let json = r#"[{"modmask":12,"key":"2","submap":""},{"modmask":64,"key":"M","submap":"resize"}]"#;
        assert_eq!(existing_bind(json, &"Ctrl+Alt+2".parse().unwrap()), ExistingBind::Foreign);
        assert_eq!(existing_bind(json, &"Ctrl+Alt+3".parse().unwrap()), ExistingBind::Free);
        assert_eq!(existing_bind(json, &"Win+M".parse().unwrap()), ExistingBind::Free);
        assert_eq!(existing_bind("not json", &"Ctrl+Alt+2".parse().unwrap()), ExistingBind::Free);
    }

    #[test]
    fn a_bind_left_by_our_own_run_is_ours() {
        let binds = |arg: &str, dispatcher: &str| {
            serde_json::json!([
                {"modmask": 12, "key": "0", "submap": "", "dispatcher": dispatcher, "arg": arg},
                {"modmask": 64, "key": "Return", "submap": "", "dispatcher": "exec", "arg": "terminal"},
            ])
            .to_string()
        };
        let quick: Hotkey = "Ctrl+Alt+0".parse().unwrap();
        // The quick menu from any install path, and a station switch.
        for arg in [
            "/opt/ecran-comun/ecran-comun-app --quick",
            "/usr/local/bin/ecran-comun-app --quick",
            "/opt/ecran-comun/ecran-comun station switch 3",
        ] {
            assert_eq!(existing_bind(&binds(arg, "exec"), &quick), ExistingBind::Ours, "{arg}");
        }
        assert_eq!(
            existing_bind(&binds("/opt/e/ecran-comun-app --quick", "execr"), &quick),
            ExistingBind::Ours
        );
        // Somebody else's command on the chord is left alone.
        for arg in [
            "/opt/ecran-comun/ecran-comun-app",
            "/opt/ecran-comun/ecran-comun --quick",
            "/opt/ecran-comun/ecran-comun-app station switch 3",
            "/opt/ecran-comun/ecran-comun station switch x",
            "/opt/ecran-comun/ecran-comun station switch ",
            "/opt/other/my-ecran-comun-app --quick",
            "notify-send ecran-comun-app --quick-ish",
            "",
            // A path with a space, or one that wraps, chains or quotes our command.
            "/opt/old build/ecran-comun-app --quick",
            "uwsm app -- /opt/e/ecran-comun-app --quick",
            "a && /opt/e/ecran-comun-app --quick",
            "a;/opt/e/ecran-comun-app --quick",
            "$(x)/ecran-comun-app --quick",
            "`x`/ecran-comun-app --quick",
            "'/opt/e/ecran-comun-app' --quick",
            "\"/opt/e/ecran-comun-app\" --quick",
            "(/opt/e/ecran-comun-app) --quick",
            "a|/opt/e/ecran-comun-app --quick",
            "/opt/e/ecran-comun-app  --quick",
            " /opt/e/ecran-comun-app --quick",
            "/opt/e/ecran-comun-app --quick ",
            "/opt/e/ecran-comun station switch 3 && rm x",
            "/opt/e/ecran-comun switch 3",
        ] {
            assert_eq!(existing_bind(&binds(arg, "exec"), &quick), ExistingBind::Foreign, "{arg:?}");
        }
        // Our command under another dispatcher, or with no dispatcher, or the chord bound
        // twice with one foreign bind, is not ours to remove.
        for dispatcher in ["workspace", "execfoo", "exec-once", ""] {
            let other = binds("/opt/ecran-comun/ecran-comun-app --quick", dispatcher);
            assert_eq!(existing_bind(&other, &quick), ExistingBind::Foreign, "{dispatcher:?}");
        }
        let no_dispatcher = serde_json::json!([
            {"modmask": 12, "key": "0", "submap": "", "arg": "/opt/e/ecran-comun-app --quick"},
        ])
        .to_string();
        assert_eq!(existing_bind(&no_dispatcher, &quick), ExistingBind::Foreign);
        let twice = serde_json::json!([
            {"modmask": 12, "key": "0", "submap": "", "dispatcher": "exec", "arg": "/opt/e/ecran-comun-app --quick"},
            {"modmask": 12, "key": "0", "submap": "", "dispatcher": "exec", "arg": "foreign"},
        ])
        .to_string();
        assert_eq!(existing_bind(&twice, &quick), ExistingBind::Foreign);
        // Another chord is free.
        assert_eq!(existing_bind(&binds("x", "exec"), &"Ctrl+Alt+9".parse().unwrap()), ExistingBind::Free);
    }
}
