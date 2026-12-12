//! Build identity: the release build sets `EC_BUILD` (the build number, the count of
//! first-parent commits on main) and `EC_COMMIT` (the 7-character commit). A developer
//! build sets neither. This script checks them and passes the version texts to the crate
//! (`EC_VERSION_TEXT`, `EC_SOFTWARE`, and for a release `EC_BUILD_NUMBER`,
//! `EC_BUILD_COMMIT`), see `src/build.rs`.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // The release key is compiled in (`release`).
    println!("cargo:rerun-if-changed=../../assets/release-key.pub");
    println!("cargo:rerun-if-env-changed=EC_BUILD");
    println!("cargo:rerun-if-env-changed=EC_COMMIT");
    let version = std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");
    let build = std::env::var("EC_BUILD").ok().filter(|value| !value.is_empty());
    let commit = std::env::var("EC_COMMIT").ok().filter(|value| !value.is_empty());
    let (text, software) = match (build, commit) {
        (None, None) => (format!("{version} (dev build)"), format!("ecran-comun {version}+dev")),
        (Some(build), Some(commit)) => {
            assert!(
                !build.is_empty() && build.len() <= 9 && build.bytes().all(|b| b.is_ascii_digit()),
                "EC_BUILD must be a build number (digits only), got {build:?}"
            );
            assert!(
                (7..=40).contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit()),
                "EC_COMMIT must be a short commit hash, got {commit:?}"
            );
            let build = build.trim_start_matches('0');
            let build = if build.is_empty() { "0" } else { build };
            let commit = &commit[..7];
            println!("cargo:rustc-env=EC_BUILD_NUMBER={build}");
            println!("cargo:rustc-env=EC_BUILD_COMMIT={commit}");
            (
                format!("{version} (build {build}, {commit})"),
                format!("ecran-comun {version}+b{build}.{commit}"),
            )
        }
        _ => panic!("set both EC_BUILD and EC_COMMIT for a release build, or neither"),
    };
    println!("cargo:rustc-env=EC_VERSION_TEXT={text}");
    println!("cargo:rustc-env=EC_SOFTWARE={software}");
}
