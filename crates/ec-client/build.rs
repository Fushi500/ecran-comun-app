//! Links FFmpeg on Linux and stops early when its major version does not match the
//! committed bindings in `src/linux/ffmpeg_sys.rs`.

use std::process::Command;

/// The major version constant `name` in the committed bindings.
fn bindings_major(bindings: &str, name: &str) -> u32 {
    let prefix = format!("pub const {name}: u32 = ");
    bindings
        .lines()
        .find_map(|line| line.trim().strip_prefix(prefix.as_str()))
        .and_then(|rest| rest.trim_end_matches(';').parse().ok())
        .unwrap_or_else(|| panic!("{name} is missing from src/linux/ffmpeg_sys.rs"))
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/linux/ffmpeg_sys.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let bindings = std::fs::read_to_string("src/linux/ffmpeg_sys.rs").expect("src/linux/ffmpeg_sys.rs");
    let expected = [
        ("libavcodec", bindings_major(&bindings, "LIBAVCODEC_VERSION_MAJOR")),
        ("libavutil", bindings_major(&bindings, "LIBAVUTIL_VERSION_MAJOR")),
    ];
    for (lib, major) in expected {
        let out = Command::new("pkg-config")
            .args(["--modversion", lib])
            .output()
            .unwrap_or_else(|e| panic!("pkg-config is needed to find {lib}: {e}"));
        let version = String::from_utf8_lossy(&out.stdout);
        if !out.status.success() {
            panic!("{lib} development files are missing (Arch and Omarchy: package ffmpeg)");
        }
        let found: u32 = version.trim().split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0);
        if found != major {
            panic!(
                "{lib} {} is installed but the bindings are for major {major}; run scripts/linux/ffmpeg-bindings.sh",
                version.trim()
            );
        }
        let libs = Command::new("pkg-config").args(["--libs", lib]).output().expect("pkg-config");
        for flag in String::from_utf8_lossy(&libs.stdout).split_whitespace() {
            if let Some(dir) = flag.strip_prefix("-L") {
                println!("cargo:rustc-link-search=native={dir}");
            } else if let Some(name) = flag.strip_prefix("-l") {
                println!("cargo:rustc-link-lib=dylib={name}");
            }
        }
    }
    // Direct DRM-PRIME2 export and synchronization of decoded surfaces.
    let va = Command::new("pkg-config")
        .args(["--libs", "libva"])
        .output()
        .unwrap_or_else(|e| panic!("pkg-config is needed to find libva: {e}"));
    if !va.status.success() {
        panic!("libva development files are missing (Arch and Omarchy: package libva)");
    }
    for flag in String::from_utf8_lossy(&va.stdout).split_whitespace() {
        if let Some(dir) = flag.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={dir}");
        } else if let Some(name) = flag.strip_prefix("-l") {
            println!("cargo:rustc-link-lib=dylib={name}");
        }
    }
}
