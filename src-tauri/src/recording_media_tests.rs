use std::fs;
use std::io::Write;
use std::path::Path;

use sagascript_core::recording::{
    serialize_manifest, Client, Clock, Manifest, Quality, RecordingState, Track, MANIFEST_FILE,
};
use sagascript_testsupport::TempDir;
use tauri::http;

use super::*;
use crate::meeting_media_range::MAX_BODY;

fn make_track(
    id: &str,
    role: &str,
    file: &str,
    codec: &str,
    lossless: bool,
    rate: u32,
    bits: u8,
) -> Track {
    Track {
        id: id.into(),
        role: role.into(),
        file: file.into(),
        codec: codec.into(),
        lossless,
        sample_rate: rate,
        bits,
        channels: 1,
        frames: 48_000,
        audio_sha256: None,
        clock: Clock::new("mach_continuous", 0),
        gaps: Vec::new(),
        ended_reason: None,
        clipped_samples: 0,
        resampled_from: None,
        device: None,
        extra: Default::default(),
    }
}

fn write_recording(
    root: &Path,
    folder_name: &str,
    state: RecordingState,
    quality: Quality,
    tracks: Vec<(Track, Vec<u8>)>,
) {
    let dir = root.join(folder_name);
    fs::create_dir_all(&dir).unwrap();
    let mut manifest_tracks = Vec::new();
    for (track, bytes) in tracks {
        fs::write(dir.join(&track.file), bytes).unwrap();
        manifest_tracks.push(track);
    }
    let manifest = Manifest {
        schema_version: 1,
        min_reader_version: 1,
        recording_id: "0d2c1f3a-1111-4222-8333-444455556666".into(),
        title: "Test".into(),
        state,
        recovered: false,
        started_at: "2026-12-29T10:00:00+01:00".into(),
        client: Client {
            kind: "desktop".into(),
            app_version: "1.5.0".into(),
            build: "test".into(),
            extra: Default::default(),
        },
        quality,
        tracks: manifest_tracks,
        extra: Default::default(),
    };
    fs::write(
        dir.join(MANIFEST_FILE),
        serialize_manifest(&manifest).unwrap(),
    )
    .unwrap();
}

fn get(path: &str, range: Option<&str>) -> http::Request<Vec<u8>> {
    let mut builder = http::Request::builder().uri(path);
    if let Some(range) = range {
        builder = builder.header("range", range);
    }
    builder.body(Vec::new()).unwrap()
}

#[test]
fn serves_lossless_and_compact_flac_with_head_and_range() {
    let root = TempDir::new();
    let lossless_bytes = b"fLaC\x00\x00\x00\x22lossless-frames".to_vec();
    let compact_bytes = b"fLaC\x00\x00\x00\x22compact-frames".to_vec();
    write_recording(
        root.path(),
        "lossless-take",
        RecordingState::Complete,
        Quality::Lossless,
        vec![(
            make_track("mic", "mic", "mic.flac", "flac", true, 48_000, 24),
            lossless_bytes.clone(),
        )],
    );
    write_recording(
        root.path(),
        "compact-take",
        RecordingState::Complete,
        Quality::Compact,
        vec![(
            make_track("mic", "mic", "mic.flac", "flac", false, 16_000, 16),
            compact_bytes.clone(),
        )],
    );

    let head = http::Request::builder()
        .method("HEAD")
        .uri("/lossless-take")
        .body(Vec::new())
        .unwrap();
    let res = response_for(root.path(), &head);
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "audio/flac");
    assert_eq!(
        res.headers()["content-length"],
        lossless_bytes.len().to_string()
    );
    assert_eq!(res.headers()["accept-ranges"], "bytes");
    assert_eq!(res.headers()["cache-control"], "no-store");
    assert_eq!(res.headers()["x-content-type-options"], "nosniff");
    assert!(res.body().is_empty());

    let full = response_for(root.path(), &get("/compact-take", None));
    assert_eq!(full.status(), 200);
    assert_eq!(full.headers()["content-type"], "audio/flac");
    assert_eq!(full.body(), &compact_bytes);

    let partial = response_for(root.path(), &get("/lossless-take", Some("bytes=8-15")));
    assert_eq!(partial.status(), 206);
    assert_eq!(
        partial.headers()["content-range"],
        format!("bytes 8-15/{}", lossless_bytes.len())
    );
    assert_eq!(partial.headers()["content-length"], "8");
    assert_eq!(partial.body(), b"lossless");
}

#[test]
fn serves_wav_and_ogg_containers_by_magic_bytes() {
    let root = TempDir::new();
    let wav = b"RIFF1234WAVEfmt synthetic-wav".to_vec();
    let ogg = b"OggS\x00\x02synthetic-opus-stream".to_vec();
    write_recording(
        root.path(),
        "wav-take",
        RecordingState::Complete,
        Quality::Compact,
        vec![(
            make_track("mic", "mic", "mic.wav", "wav", false, 16_000, 16),
            wav.clone(),
        )],
    );
    write_recording(
        root.path(),
        "ogg-take",
        RecordingState::Complete,
        Quality::Compact,
        vec![(
            make_track("mic", "mic", "mic.opus", "opus", false, 48_000, 16),
            ogg.clone(),
        )],
    );

    let wav_res = response_for(root.path(), &get("/wav-take", None));
    assert_eq!(wav_res.status(), 200);
    assert_eq!(wav_res.headers()["content-type"], "audio/wav");
    assert_eq!(wav_res.body(), &wav);

    let ogg_res = response_for(root.path(), &get("/ogg-take", None));
    assert_eq!(ogg_res.status(), 200);
    assert_eq!(ogg_res.headers()["content-type"], "audio/ogg");
    assert_eq!(ogg_res.body(), &ogg);
}

#[test]
fn selects_mic_track_when_present_and_falls_back_to_system_track() {
    let root = TempDir::new();
    let system_bytes = b"fLaC\x00\x00\x00\x22system-audio".to_vec();
    let mic_bytes = b"fLaC\x00\x00\x00\x22mic-audio".to_vec();
    write_recording(
        root.path(),
        "both-take",
        RecordingState::Complete,
        Quality::Lossless,
        vec![
            (
                make_track("system", "system", "system.flac", "flac", true, 48_000, 24),
                system_bytes.clone(),
            ),
            (
                make_track("mic", "mic", "mic.flac", "flac", true, 48_000, 24),
                mic_bytes.clone(),
            ),
        ],
    );
    write_recording(
        root.path(),
        "system-only",
        RecordingState::Complete,
        Quality::Lossless,
        vec![(
            make_track("system", "system", "system.flac", "flac", true, 48_000, 24),
            system_bytes.clone(),
        )],
    );

    assert_eq!(
        response_for(root.path(), &get("/both-take", None)).body(),
        &mic_bytes
    );
    assert_eq!(
        response_for(root.path(), &get("/system-only", None)).body(),
        &system_bytes
    );
}

#[test]
fn streams_and_seeks_files_larger_than_8_mib_with_bounded_chunks() {
    let root = TempDir::new();
    let total = MAX_BODY as usize + 1_000_000;
    let dir = root.path().join("large-clip");
    fs::create_dir_all(&dir).unwrap();
    let file_path = dir.join("mic.flac");
    {
        let mut file = fs::File::create(&file_path).unwrap();
        let mut header = b"fLaC".to_vec();
        header.resize(4096, 0xAA);
        file.write_all(&header).unwrap();
        let chunk = vec![0x11u8; 1024 * 1024];
        let mut written = header.len();
        let mut marker = 0u8;
        while written < total {
            let take = chunk.len().min(total - written);
            let mut buf = chunk[..take].to_vec();
            buf[0] = marker;
            marker = marker.wrapping_add(1);
            file.write_all(&buf).unwrap();
            written += take;
        }
    }
    let manifest = Manifest {
        schema_version: 1,
        min_reader_version: 1,
        recording_id: "0d2c1f3a-1111-4222-8333-444455556666".into(),
        title: "Large".into(),
        state: RecordingState::Complete,
        recovered: false,
        started_at: "2026-12-29T10:00:00+01:00".into(),
        client: Client {
            kind: "desktop".into(),
            app_version: "1.5.0".into(),
            build: "test".into(),
            extra: Default::default(),
        },
        quality: Quality::Lossless,
        tracks: vec![make_track(
            "mic", "mic", "mic.flac", "flac", true, 48_000, 24,
        )],
        extra: Default::default(),
    };
    fs::write(
        dir.join(MANIFEST_FILE),
        serialize_manifest(&manifest).unwrap(),
    )
    .unwrap();

    // Unranged GET > 8 MiB asks for ranges (416 + Accept-Ranges).
    let unranged = response_for(root.path(), &get("/large-clip", None));
    assert_eq!(unranged.status(), 416);
    assert_eq!(
        unranged.headers()["content-range"],
        format!("bytes */{total}")
    );
    assert_eq!(unranged.headers()["accept-ranges"], "bytes");

    // Probe range (WKWebView) returns exact 2 bytes.
    let probe = response_for(root.path(), &get("/large-clip", Some("bytes=0-1")));
    assert_eq!(probe.status(), 206);
    assert_eq!(probe.body(), b"fL");

    // Open-ended range from 0 caps at MAX_BODY (8 MiB).
    let first = response_for(root.path(), &get("/large-clip", Some("bytes=0-")));
    assert_eq!(first.status(), 206);
    assert_eq!(first.body().len() as u64, MAX_BODY);
    assert_eq!(
        first.headers()["content-range"],
        format!("bytes 0-{}/{total}", MAX_BODY - 1)
    );

    // Seek past 8 MiB boundary reads exact tail.
    let seek_start = MAX_BODY;
    let tail = response_for(
        root.path(),
        &get("/large-clip", Some(&format!("bytes={seek_start}-"))),
    );
    assert_eq!(tail.status(), 206);
    assert_eq!(tail.body().len(), total - seek_start as usize);
    assert_eq!(
        tail.headers()["content-range"],
        format!("bytes {seek_start}-{}/{total}", total - 1)
    );
    assert_eq!(tail.body()[0], 0x11);
    assert_eq!(tail.body()[4096], 8);
}

#[test]
fn decodes_spaces_unicode_and_literal_percent_in_folder_names() {
    let root = TempDir::new();
    let folder = "2026-12-29 Möte 100% + Q+A [0d2c1f]";
    let bytes = b"fLaC\x00\x00\x00\x22swedish-clip".to_vec();
    write_recording(
        root.path(),
        folder,
        RecordingState::Complete,
        Quality::Lossless,
        vec![(
            make_track("mic", "mic", "mic.flac", "flac", true, 48_000, 24),
            bytes.clone(),
        )],
    );
    let encoded = "/2026-12-29%20M%C3%B6te%20100%25%20+%20Q+A%20%5B0d2c1f%5D";
    let res = response_for(root.path(), &get(encoded, None));
    assert_eq!(res.status(), 200);
    assert_eq!(res.body(), &bytes);
}

#[test]
fn rejects_unrecovered_missing_empty_corrupt_and_traversal_requests() {
    let root = TempDir::new();
    write_recording(
        root.path(),
        "interrupted",
        RecordingState::Recording,
        Quality::Lossless,
        vec![(
            make_track("mic", "mic", "mic.flac", "flac", true, 48_000, 24),
            b"fLaCpartial".to_vec(),
        )],
    );
    write_recording(
        root.path(),
        "missing-track",
        RecordingState::Complete,
        Quality::Lossless,
        vec![],
    );
    write_recording(
        root.path(),
        "empty-track",
        RecordingState::Complete,
        Quality::Lossless,
        vec![(
            make_track("mic", "mic", "mic.flac", "flac", true, 48_000, 24),
            Vec::new(),
        )],
    );
    write_recording(
        root.path(),
        "corrupt-track",
        RecordingState::Complete,
        Quality::Lossless,
        vec![(
            make_track("mic", "mic", "mic.flac", "flac", true, 48_000, 24),
            b"not-an-audio-file".to_vec(),
        )],
    );

    assert_eq!(
        response_for(root.path(), &get("/interrupted", None)).status(),
        409
    );
    assert_eq!(
        response_for(root.path(), &get("/missing-track", None)).status(),
        404
    );
    assert_eq!(
        response_for(root.path(), &get("/empty-track", None)).status(),
        415
    );
    assert_eq!(
        response_for(root.path(), &get("/corrupt-track", None)).status(),
        415
    );

    for bad in [
        "/",
        "/../secret",
        "/..%2fsecret",
        "/..%5Csecret",
        "/a%5Cb",
        "/C%3A%5Cx",
        "/foo.",
        "/%2e%2e",
        "/a/b",
        "/lossless-take?file=x",
        "/bad%ZZescape",
        "/nul%00byte",
        "/does-not-exist",
    ] {
        assert_eq!(
            response_for(root.path(), &get(bad, None)).status(),
            404,
            "{bad}"
        );
    }
}

#[test]
fn rejects_mutating_methods_and_malformed_ranges() {
    let root = TempDir::new();
    let bytes = b"fLaC\x00\x00\x00\x22range-test".to_vec();
    write_recording(
        root.path(),
        "clip",
        RecordingState::Complete,
        Quality::Lossless,
        vec![(
            make_track("mic", "mic", "mic.flac", "flac", true, 48_000, 24),
            bytes.clone(),
        )],
    );
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let req = http::Request::builder()
            .method(method)
            .uri("/clip")
            .body(Vec::new())
            .unwrap();
        let res = response_for(root.path(), &req);
        assert_eq!(res.status(), 405, "{method}");
        assert_eq!(res.headers()["allow"], "GET, HEAD");
    }
    for range in ["bytes=", "bytes=-0", "bytes=0-1,3-4", "bytes=999-"] {
        let res = response_for(root.path(), &get("/clip", Some(range)));
        assert_eq!(res.status(), 416, "{range}");
        assert_eq!(
            res.headers()["content-range"],
            format!("bytes */{}", bytes.len())
        );
    }
}

#[cfg(unix)]
#[test]
fn refuses_symlinked_folder_and_track() {
    use std::os::unix::fs::symlink;
    let root = TempDir::new();
    let outside = TempDir::new();
    write_recording(
        outside.path(),
        "outside-rec",
        RecordingState::Complete,
        Quality::Lossless,
        vec![(
            make_track("mic", "mic", "mic.flac", "flac", true, 48_000, 24),
            b"fLaC\x00\x00\x00\x22secret".to_vec(),
        )],
    );
    symlink(
        outside.path().join("outside-rec"),
        root.path().join("link-rec"),
    )
    .unwrap();
    assert_eq!(
        response_for(root.path(), &get("/link-rec", None)).status(),
        404
    );

    let real = root.path().join("track-link-rec");
    fs::create_dir_all(&real).unwrap();
    let secret = outside.path().join("secret.flac");
    fs::write(&secret, b"fLaC\x00\x00\x00\x22secret").unwrap();
    symlink(&secret, real.join("mic.flac")).unwrap();
    let manifest = Manifest {
        schema_version: 1,
        min_reader_version: 1,
        recording_id: "0d2c1f3a-1111-4222-8333-444455556666".into(),
        title: "Symlink".into(),
        state: RecordingState::Complete,
        recovered: false,
        started_at: "2026-12-29T10:00:00+01:00".into(),
        client: Client {
            kind: "desktop".into(),
            app_version: "1.5.0".into(),
            build: "test".into(),
            extra: Default::default(),
        },
        quality: Quality::Lossless,
        tracks: vec![make_track(
            "mic", "mic", "mic.flac", "flac", true, 48_000, 24,
        )],
        extra: Default::default(),
    };
    fs::write(
        real.join(MANIFEST_FILE),
        serialize_manifest(&manifest).unwrap(),
    )
    .unwrap();
    assert_eq!(
        response_for(root.path(), &get("/track-link-rec", None)).status(),
        404
    );
}

#[test]
fn restricts_protocol_to_settings_webview() {
    assert!(is_allowed_webview("settings"));
    assert!(check_webview("settings").is_none());
    for label in ["", "overlay", "main", "settings-2", "SETTINGS"] {
        assert!(!is_allowed_webview(label), "{label}");
        assert_eq!(check_webview(label).unwrap().status(), 403, "{label}");
    }
}
