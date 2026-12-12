//! `ecran-comun-app [--quick] [--tray]`.

/// What a launch asks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Launch {
    /// Open (or focus) the quick menu.
    pub quick: bool,
    /// Keep a tray icon; the app stays open with no window.
    pub tray: bool,
    /// Print the usage and exit.
    pub help: bool,
}

impl Launch {
    /// Whether the main window opens: when nothing else was asked for.
    pub fn main_window(&self) -> bool {
        !self.quick && !self.tray
    }
}

pub const USAGE: &str = "\
Usage: ecran-comun-app [--quick] [--tray]

Opens the Ecran comun menu. Only one copy runs: a second launch passes its options to it.

  --quick   open the quick menu (also Ctrl+Alt+0 while the app runs)
  --tray    start with only a tray icon (Quick menu, Open, Quit)
  --help    show this text";

/// Parses the options after the program name.
pub fn parse<I, S>(args: I) -> Result<Launch, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut launch = Launch::default();
    for arg in args {
        match arg.as_ref() {
            "--quick" => launch.quick = true,
            "--tray" => launch.tray = true,
            "--help" | "-h" => launch.help = true,
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    Ok(launch)
}

/// Parses the full command line a second launch forwarded (program name first). Unknown
/// options were already refused by that launch; anything unexpected opens the main window.
pub fn parse_forwarded<S: AsRef<str>>(argv: &[S]) -> Launch {
    parse(argv.iter().skip(1)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_parse() {
        let none: [&str; 0] = [];
        assert_eq!(parse(none).unwrap(), Launch::default());
        assert!(parse(none).unwrap().main_window());
        let quick = parse(["--quick"]).unwrap();
        assert!(quick.quick && !quick.tray && !quick.main_window());
        let tray = parse(["--tray"]).unwrap();
        assert!(tray.tray && !tray.main_window());
        let both = parse(["--tray", "--quick"]).unwrap();
        assert!(both.tray && both.quick);
        assert!(parse(["-h"]).unwrap().help);
        assert!(parse(["--quik"]).is_err());
        assert!(parse(["quick"]).is_err());
    }

    #[test]
    fn forwarded_command_lines_skip_the_program_and_never_fail() {
        assert!(parse_forwarded(&["/usr/bin/ecran-comun-app", "--quick"]).quick);
        assert!(parse_forwarded(&["ecran-comun-app"]).main_window());
        assert!(parse_forwarded(&["ecran-comun-app", "--bogus"]).main_window());
        let empty: [&str; 0] = [];
        assert!(parse_forwarded(&empty).main_window());
    }
}
