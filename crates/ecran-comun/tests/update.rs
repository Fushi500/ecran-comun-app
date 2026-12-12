//! The updater end to end on loopback: a tiny HTTP server serves a signed manifest and
//! tar.gz archives; `apply`, `rollback`, `resume` and the crash-loop rollback run against a
//! temporary install folder with the Linux layout (`versions/<N>`, `current` symlink).

#![cfg(unix)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use ecran_comun::update::install::{Install, Layout};
use ecran_comun::update::manifest::{self, PublicKey};
use ecran_comun::update::{self, Context, Decision, Outcome};
use sha2::{Digest, Sha256};

type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// Serves `files` by path over plain HTTP on 127.0.0.1; returns the base URL.
fn serve(files: Files) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            if reader.read_line(&mut request).is_err() {
                continue;
            }
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
            }
            let path = request.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_owned();
            let body = files.lock().unwrap().get(&path).cloned();
            let _ = match body {
                Some(body) => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(&body))
                }
                None => stream
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
            };
        }
    });
    format!("http://127.0.0.1:{port}/")
}

/// A tar.gz with a fake `ecran-comun` that answers the self-test as `version_build`, and a second
/// executable (the menu app ships beside it).
fn archive(version_build: u32) -> Vec<u8> {
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n--version) echo \"ecran-comun 0.1.0 (build {version_build}, abc1234)\" ;;\ninfo) exit 0 ;;\n*) exit 2 ;;\nesac\n"
    );
    let mut out = Vec::new();
    {
        let gz = flate2::write::GzEncoder::new(&mut out, flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (name, data) in [("ecran-comun", script.as_bytes()), ("ecran-comun-app", b"app".as_slice())] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, name, data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }
    out
}

struct Release {
    files: Files,
    private: Vec<u8>,
}

impl Release {
    /// Publishes `archive` as `build` for linux-x86_64, with `sha256` overriding the real hash.
    fn publish(&self, build: u32, archive: &[u8], sha256: Option<String>) {
        let path = format!("builds/{build}/ecran-comun-linux-x86_64.tar.gz");
        let hash = sha256.unwrap_or_else(|| manifest::hex_encode(&Sha256::digest(archive)));
        let manifest = format!(
            r#"{{"schema":1,"created":"2026-11-25T18:00:00Z","platforms":{{"linux-x86_64":{{"build":{build},"commit":"abc1234","path":"{path}","sha256":"{hash}","size":{}}}}}}}"#,
            archive.len()
        );
        let signature = manifest::sign(&self.private, manifest.as_bytes()).unwrap();
        let mut files = self.files.lock().unwrap();
        files.insert(path, archive.to_vec());
        files.insert("manifest.json".into(), manifest.into_bytes());
        files.insert("manifest.json.sig".into(), signature.into_bytes());
    }
}

fn setup() -> (tempfile::TempDir, Context, Release) {
    let (private, public) = manifest::generate_key().unwrap();
    let files: Files = Arc::default();
    let url = serve(files.clone());
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("device.toml"), format!("[update]\nurl = \"{url}\"\n")).unwrap();
    let context = Context {
        state_dir: state,
        install: Install { root: dir.path().join("install"), layout: Layout::Versions },
        key: Ok(public),
        platform: "linux-x86_64".into(),
        running: None,
    };
    (dir, context, Release { files, private })
}

fn current(install: &Install) -> String {
    std::fs::read_link(install.root.join("current")).unwrap().display().to_string()
}

#[test]
fn apply_installs_newer_builds_keeps_one_previous_and_rolls_back() {
    let (_dir, context, release) = setup();
    let install = &context.install;

    release.publish(412, &archive(412), None);
    assert_eq!(update::apply(&context).unwrap(), Outcome::Installed(412));
    assert_eq!(current(install), "versions/412");
    assert!(install.root.join("versions/412/ecran-comun-app").is_file(), "every file of the archive is kept");

    // The same build again, then an older one: nothing changes.
    assert_eq!(update::apply(&context).unwrap(), Outcome::Skipped(Decision::UpToDate, Some(412), 412));
    release.publish(411, &archive(411), None);
    assert_eq!(update::apply(&context).unwrap(), Outcome::Skipped(Decision::Older, Some(412), 411));

    release.publish(413, &archive(413), None);
    assert_eq!(update::check(&context).unwrap(), Outcome::WouldInstall(413));
    assert_eq!(update::apply(&context).unwrap(), Outcome::Installed(413));
    assert_eq!(current(install), "versions/413");
    assert_eq!(install.previous_build(), Some(412));

    release.publish(414, &archive(414), None);
    update::apply(&context).unwrap();
    assert!(!install.root.join("versions/412").exists(), "only the previous build is kept");
    assert_eq!(install.previous_build(), Some(413));

    let status = update::status(&context);
    assert_eq!(
        (status.installed, status.manifest, status.behind, status.mismatch),
        (Some(414), Some(414), false, false)
    );
    assert_eq!(status.error, None);

    // Manual rollback: back to 413 and pinned; a newer build waits for `resume`.
    assert_eq!(update::rollback(&context).unwrap(), (414, 413));
    assert_eq!(current(install), "versions/413");
    release.publish(415, &archive(415), None);
    assert_eq!(update::apply(&context).unwrap(), Outcome::Skipped(Decision::Pinned, Some(413), 415));
    let status = update::status(&context);
    assert!(status.pinned && status.behind && status.mismatch);
    update::resume(&context).unwrap();
    assert_eq!(update::apply(&context).unwrap(), Outcome::Installed(415));
    let log = std::fs::read_to_string(install.update_dir().join("update.log")).unwrap();
    assert!(log.contains("this device is behind"), "{log}");
}

#[test]
fn a_release_binary_outside_the_install_makes_the_layout_for_its_own_build() {
    let (_dir, mut context, release) = setup();
    // This test binary does not run from the install, like a flat ~/.local/bin copy.
    context.running = Some(412);
    release.publish(412, &archive(412), None);
    assert_eq!(update::apply(&context).unwrap(), Outcome::Installed(412));
    assert_eq!(current(&context.install), "versions/412");
}

#[test]
fn a_bad_download_or_a_failed_self_test_leaves_current_untouched() {
    let (_dir, context, release) = setup();
    let install = &context.install;
    release.publish(412, &archive(412), None);
    update::apply(&context).unwrap();

    release.publish(413, &archive(413), Some("ab".repeat(32)));
    let error = update::apply(&context).unwrap_err().to_string();
    assert!(error.contains("sha256"), "{error}");
    assert_eq!(current(install), "versions/412");
    assert!(!install.root.join("versions/413").exists());

    // An archive whose binary reports another build fails the self-test.
    release.publish(413, &archive(4130), None);
    let error = update::apply(&context).unwrap_err().to_string();
    assert!(error.contains("self-test"), "{error}");
    assert_eq!(current(install), "versions/412");
    assert!(!install.root.join("versions/413").exists());
    assert!(!install.root.join("versions/413.staging").exists());

    // The same archive is not downloaded again; a newer build is.
    assert_eq!(update::apply(&context).unwrap(), Outcome::Skipped(Decision::Failed, Some(412), 413));
    release.publish(414, &archive(414), None);
    assert_eq!(update::apply(&context).unwrap(), Outcome::Installed(414));

    let log = std::fs::read_to_string(install.update_dir().join("update.log")).unwrap();
    assert!(log.contains("apply failed"), "{log}");
}

#[test]
fn an_archive_that_does_not_unpack_leaves_no_staging_folder() {
    let (_dir, context, release) = setup();
    let install = &context.install;
    release.publish(412, &archive(412), None);
    update::apply(&context).unwrap();
    let mut broken = archive(413);
    broken.truncate(broken.len() / 2);
    release.publish(413, &broken, None);
    assert!(update::apply(&context).is_err());
    assert_eq!(current(install), "versions/412");
    assert!(!install.root.join("versions/413.staging").exists());
}

#[test]
fn a_manifest_signed_by_another_key_is_refused() {
    let (_dir, mut context, release) = setup();
    release.publish(412, &archive(412), None);
    let (_, other) = manifest::generate_key().unwrap();
    context.key = Ok(other);
    let error = update::apply(&context).unwrap_err().to_string();
    assert!(error.contains("signature"), "{error}");
    assert!(!context.install.root.join("current").exists());
}

#[test]
fn a_crash_looping_build_is_rolled_back_and_marked_bad() {
    let (_dir, context, release) = setup();
    let install = &context.install;
    release.publish(412, &archive(412), None);
    update::apply(&context).unwrap();
    release.publish(413, &archive(413), None);
    update::apply(&context).unwrap();

    assert_eq!(update::record_start(install, "host").unwrap(), None);
    assert_eq!(update::record_start(install, "host").unwrap(), None);
    assert_eq!(update::record_start(install, "host").unwrap(), Some(412));
    assert_eq!(current(install), "versions/412");
    assert_eq!(install.bad_builds(), vec![413]);
    // The bad build's folder is gone, yet a role still running build 413 (whose install was
    // found when it started) sees that it must restart into 412.
    assert!(!install.root.join("versions/413").exists());
    assert_eq!(ecran_comun::install::restart_into(Some(413), install.installed_build()), Some(412));
    // The bad build is not installed again.
    assert_eq!(update::apply(&context).unwrap(), Outcome::Skipped(Decision::Bad, Some(412), 413));
}

#[test]
fn quitting_a_role_by_hand_never_rolls_a_good_build_back() {
    let (_dir, context, release) = setup();
    let install = &context.install;
    release.publish(412, &archive(412), None);
    update::apply(&context).unwrap();
    release.publish(413, &archive(413), None);
    update::apply(&context).unwrap();

    // Three starts within a minute of the install, each one quit (or restarted for an
    // update) before the next.
    for _ in 0..3 {
        assert_eq!(update::record_start(install, "host").unwrap(), None);
        update::record_exit(install, 413, "host").unwrap();
    }
    assert_eq!(current(install), "versions/413");
    assert!(install.bad_builds().is_empty());

    // Three crashes after the host's last quit roll the build back; the station's clean
    // exits between them do not count for the host.
    update::record_exit(install, 413, "station").unwrap();
    assert_eq!(update::record_start(install, "host").unwrap(), None);
    update::record_exit(install, 413, "station").unwrap();
    assert_eq!(update::record_start(install, "host").unwrap(), None);
    assert_eq!(update::record_start(install, "host").unwrap(), Some(412));
    assert_eq!(current(install), "versions/412");
    assert_eq!(install.bad_builds(), vec![413]);
}

#[test]
fn status_reports_the_peers_builds_the_roles_recorded() {
    let (_dir, context, release) = setup();
    release.publish(412, &archive(412), None);
    update::apply(&context).unwrap();
    let state = &context.state_dir;
    ec_client::peers::record(state, "desk", &[1u8; 32], "ecran-comun 0.1.0+b412.abc1234").unwrap();
    let status = update::status(&context);
    assert_eq!(status.peers.len(), 1);
    assert_eq!((status.peers[0].name.as_str(), status.peers[0].build), ("desk", Some(412)));
    assert!(!status.mismatch, "{status:?}");

    ec_client::peers::record(state, "laptop", &[2u8; 32], "ecran-comun 0.1.0+b413.def5678").unwrap();
    // A developer build has no number and is no mismatch.
    ec_client::peers::record(state, "dev", &[3u8; 32], "ecran-comun 0.1.0+dev").unwrap();
    let status = update::status(&context);
    let builds: Vec<_> = status.peers.iter().map(|peer| (peer.name.as_str(), peer.build)).collect();
    assert_eq!(builds, [("desk", Some(412)), ("laptop", Some(413)), ("dev", None)]);
    assert!(status.mismatch, "{status:?}");
}

#[test]
fn the_cli_refuses_updates_without_a_release_key_and_status_still_answers() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let install = dir.path().join("install");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("device.toml"), "[update]\nurl = \"https://releases.example.invalid/\"\n")
        .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ecran-comun"))
            .args(["--state-dir", path(&state), "update", "--install-dir", path(&install)])
            .args(args)
            .output()
            .unwrap()
    };
    let key = PublicKey::compiled();
    let status = run(&["status", "--json"]);
    assert!(status.status.success());
    let json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    for field in
        ["platform", "running", "installed", "manifest", "behind", "pinned", "peers", "mismatch", "error"]
    {
        assert!(json.get(field).is_some(), "status --json has no {field}: {json}");
    }
    if key.is_err() {
        // The repository's placeholder key: updates are off, and the CLI says why.
        assert!(json["error"].as_str().unwrap().contains("release-key.pub"), "{json}");
        let apply = run(&["apply"]);
        assert!(!apply.status.success());
        assert!(String::from_utf8_lossy(&apply.stderr).contains("updates are off"));
        assert!(!install.join("current").exists());
    }
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}
