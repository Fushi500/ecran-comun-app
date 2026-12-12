use std::env;
use std::fs::File;
use std::io::{self, BufRead, Read};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use ec_clipboard::{ClipContent, ClipError, MAX_IMAGE_BYTES, OsClipboard, Result, open};

fn show(clipboard: &mut dyn OsClipboard) -> Result<()> {
    match clipboard.read()? {
        Some(snapshot) => println!("{:?}", snapshot.content),
        None => println!("empty"),
    }
    Ok(())
}

fn usage() -> ClipError {
    ClipError::Os(
        "usage: clip read | write-text <text> | write-png <file> | write-files <paths...> | watch".into(),
    )
}

fn run() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let command = args.next().ok_or_else(usage)?;
    let args: Vec<_> = args.collect();
    let mut clipboard = open()?;
    let content = match (command.to_str(), args.as_slice()) {
        (Some("read"), []) => return show(&mut *clipboard),
        (Some("watch"), []) => {
            let mut last = None;
            loop {
                let count = clipboard.change_count()?;
                if last != Some(count) {
                    show(&mut *clipboard)?;
                    last = Some(count);
                }
                thread::sleep(Duration::from_millis(200));
            }
        }
        (Some("write-text"), [text]) => ClipContent::Text(text.to_str().ok_or_else(usage)?.into()),
        (Some("write-png"), [file]) => {
            let mut bytes = Vec::new();
            File::open(file)?.take((MAX_IMAGE_BYTES + 1) as u64).read_to_end(&mut bytes)?;
            ClipContent::Image(bytes)
        }
        (Some("write-files"), [_, ..]) => ClipContent::Files(
            args.iter().map(|path| std::path::absolute(PathBuf::from(path))).collect::<io::Result<_>>()?,
        ),
        _ => return Err(usage()),
    };

    clipboard.write(&content)?;
    println!("{content:?}");
    // Wayland serves paste requests from this process. A line or Ctrl-C ends it.
    let _ = io::stdin().lock().lines().next();
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
