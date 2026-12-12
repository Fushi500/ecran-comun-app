use std::sync::Arc;
use std::time::Duration;

use ec_core::host::{Host, HostConfig};
use ec_core::identity::Identity;
use ec_core::pairing::pair_with_host;
use ec_core::proto::msg::{Codec, DisplayInfo};
use ec_core::trust::TrustStore;
use ecran_comun::Result;
use ecran_comun::test_client::{TestOptions, run_test_client};

#[tokio::test(flavor = "multi_thread")]
async fn loopback_test_client_pairs_and_receives_video_and_audio() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let display = DisplayInfo {
        id: 0,
        name: "Test display".into(),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        is_virtual: false,
    };
    let cfg = HostConfig::synthetic(vec![display], scratch.path().join("host-incoming"));
    let host_trust = TrustStore::new();
    let (host, _events) =
        Host::start(cfg, Identity::generate("loopback host")?, host_trust.clone(), "127.0.0.1:0".parse()?)?;

    let pin = host.open_pairing(Duration::from_secs(10));
    let id = Arc::new(Identity::generate("loopback station")?);
    let client_trust = TrustStore::new();
    let (fp, name) = pair_with_host(&id, &client_trust, host.local_addr(), &pin).await?;
    assert_eq!(fp, host.fingerprint());
    assert_eq!(name, "loopback host");
    assert!(host_trust.contains(&id.fingerprint));
    assert!(client_trust.contains(&fp));

    let mut output = Vec::new();
    let result = run_test_client(
        id,
        host.local_addr(),
        fp,
        scratch.path().join("client-incoming"),
        TestOptions {
            codec: Codec::Synthetic,
            seconds: Some(2),
            max_size: Some((1280, 720)),
            max_kbps: Some(10_000),
            max_fps: 60,
            watch_toggle: None,
            dump: None,
            frame_log: None,
            loss: None,
            decode: false,
            probe: None,
            mouse: None,
            display: 0,
            extender: false,
            client_cursor: true,
        },
        &mut output,
    )
    .await;
    host.shutdown().await;

    let report = result?;
    assert!(report.frames > 0 && report.keyframes > 0 && report.bytes > 0);
    assert!(report.audio_packets > 0);
    let output = String::from_utf8(output)?;
    assert!(output.contains("ping_rtt=median"));
    assert!(output.contains("t=2s"));
    // The station asked for the cursor: the synthetic shape (a resync racing the subscribe may
    // repeat it once) and a steady stream of states.
    let cursor = output.lines().find(|l| l.starts_with("cursor ")).expect("a cursor report line");
    assert!(
        cursor.starts_with("cursor shapes=1 states=") || cursor.starts_with("cursor shapes=2 states="),
        "{cursor}"
    );
    assert!(!cursor.contains("states=0 "), "{cursor}");
    assert!(output.contains("received_fps="));
    assert!(output.contains("frame_gaps_over_100ms="));
    Ok(())
}
