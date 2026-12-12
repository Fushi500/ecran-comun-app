fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let libs = ["libavcodec", "libavfilter", "libavutil", "libdrm", "gbm", "libpulse", "xkbcommon"];
    let mut build = cc::Build::new();
    for lib in libs {
        let metadata = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe(lib)
            .unwrap_or_else(|err| panic!("{lib} is required for the Linux host: {err}"));
        build.includes(metadata.include_paths);
    }
    for file in ["src/encode.c", "src/devices.c"] {
        println!("cargo:rerun-if-changed={file}");
        build.file(file);
    }
    build.warnings_into_errors(true).compile("ec_linux_media");
    for lib in libs {
        pkg_config::probe_library(lib).expect("library was already checked");
    }
}
