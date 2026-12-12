use super::*;
use sagascript_core::voice_samples::{record, NewSample};

#[test]
fn status_reports_the_totals_and_the_folder() {
    let tmp = sagascript_testsupport::TempDir::new();
    let dir = tmp.path().join("VoiceSamples");
    assert_eq!(status_in(&dir).count, 0);
    let audio = vec![0.1f32; 32_000];
    record(
        &dir,
        &NewSample {
            audio: &audio,
            language: "sv",
            model: "Pianissimo",
            raw_text: "hej",
            text: "hej",
        },
        u64::MAX,
    )
    .unwrap()
    .unwrap();
    let status = status_in(&dir);
    assert_eq!((status.count, status.corrected), (1, 0));
    assert!((status.total_seconds - 2.0).abs() < 1e-6);
    assert!(status.total_bytes > 0);
    assert!(status.folder.ends_with("VoiceSamples"));
}
