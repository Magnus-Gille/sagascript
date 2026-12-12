use super::*;

fn clip(seconds: f64) -> Vec<f32> {
    vec![0.1; (seconds * f64::from(SAMPLE_RATE)) as usize]
}

fn save(dir: &Path, seconds: f64, text: &str) -> Option<VoiceSample> {
    let audio = clip(seconds);
    record(
        dir,
        &NewSample {
            audio: &audio,
            language: "sv",
            model: "Pianissimo",
            raw_text: text,
            text,
        },
        max_bytes(DEFAULT_MAX_MB),
    )
    .unwrap()
}

#[test]
fn records_a_wav_and_a_sidecar_and_lists_it() {
    let tmp = tempfile::tempdir().unwrap();
    let sample = save(tmp.path(), 2.0, "hej världen").unwrap();
    assert!(wav_path(tmp.path(), &sample.id).is_file());
    let listed = list(tmp.path());
    assert_eq!(listed, vec![sample.clone()]);
    assert_eq!(listed[0].target_text(), "hej världen");
    let status = status(tmp.path());
    assert_eq!(status.count, 1);
    assert!((status.total_seconds - 2.0).abs() < 1e-6);
    assert!(status.total_bytes > 60_000);
}

#[test]
fn skips_clips_that_are_too_short_too_long_or_empty() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(save(tmp.path(), 0.5, "kort").is_none());
    assert!(save(tmp.path(), 31.0, "lång").is_none());
    assert!(save(tmp.path(), 2.0, "   ").is_none());
    assert!(list(tmp.path()).is_empty());
    assert!(!tmp.path().join("nope").exists());
}

#[test]
fn a_zero_cap_saves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let audio = clip(2.0);
    let sample = NewSample {
        audio: &audio,
        language: "sv",
        model: "m",
        raw_text: "a",
        text: "a",
    };
    assert!(record(tmp.path(), &sample, 0).unwrap().is_none());
}

#[test]
fn correct_sets_the_target_text_and_survives_a_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let sample = save(tmp.path(), 2.0, "hej varlden").unwrap();
    correct(tmp.path(), &sample.id, "  hej världen ").unwrap();
    let listed = list(tmp.path());
    assert_eq!(listed[0].corrected_text.as_deref(), Some("hej världen"));
    assert_eq!(listed[0].text, "hej varlden");
    assert_eq!(listed[0].target_text(), "hej världen");
    assert_eq!(status(tmp.path()).corrected, 1);
    assert!(matches!(
        correct(tmp.path(), &sample.id, " "),
        Err(VoiceSampleError::EmptyText)
    ));
}

#[test]
fn ids_cannot_escape_the_folder() {
    let tmp = tempfile::tempdir().unwrap();
    for id in ["../x", "a/b", "", "a b", "..\\x"] {
        assert!(matches!(
            delete(tmp.path(), id),
            Err(VoiceSampleError::InvalidId)
        ));
        assert!(matches!(
            correct(tmp.path(), id, "x"),
            Err(VoiceSampleError::InvalidId)
        ));
        assert!(matches!(
            audio_path(tmp.path(), id),
            Err(VoiceSampleError::InvalidId)
        ));
    }
    assert!(matches!(
        delete(tmp.path(), "20260101000000000-abcdef"),
        Err(VoiceSampleError::NotFound(_))
    ));
}

#[test]
fn delete_removes_both_files_and_delete_all_removes_the_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("VoiceSamples");
    let first = save(&dir, 2.0, "ett").unwrap();
    save(&dir, 2.0, "två").unwrap();
    delete(&dir, &first.id).unwrap();
    assert!(!wav_path(&dir, &first.id).exists());
    assert_eq!(list(&dir).len(), 1);
    assert_eq!(delete_all(&dir).unwrap(), 1);
    assert!(!dir.exists());
    assert_eq!(delete_all(&dir).unwrap(), 0);
}

#[test]
fn an_orphan_wav_is_not_listed_and_prune_sweeps_it() {
    let tmp = tempfile::tempdir().unwrap();
    save(tmp.path(), 2.0, "ett").unwrap();
    let orphan = tmp.path().join("20260101000000000-abcdef.wav");
    fs::write(&orphan, b"x").unwrap();
    assert_eq!(list(tmp.path()).len(), 1);
    // A fresh one may be a save in flight: left alone.
    prune(tmp.path(), u64::MAX).unwrap();
    assert!(orphan.exists());
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&orphan)
        .unwrap()
        .set_modified(old)
        .unwrap();
    prune(tmp.path(), u64::MAX).unwrap();
    assert!(!orphan.exists());
}

#[test]
fn prune_drops_oldest_uncorrected_first_and_keeps_corrected() {
    let tmp = tempfile::tempdir().unwrap();
    let first = save(tmp.path(), 2.0, "ett").unwrap();
    let second = save(tmp.path(), 2.0, "två").unwrap();
    let third = save(tmp.path(), 2.0, "tre").unwrap();
    correct(tmp.path(), &first.id, "ett rätt").unwrap();
    let one = sample_bytes(tmp.path(), &third.id);
    prune(tmp.path(), one * 2 + one / 2).unwrap();
    let ids: Vec<String> = list(tmp.path()).into_iter().map(|s| s.id).collect();
    assert_eq!(ids, vec![first.id.clone(), third.id.clone()]);
    assert!(!ids.contains(&second.id));
}

#[test]
fn record_keeps_the_folder_under_the_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let audio = clip(2.0);
    let one = encode_wav(&audio).len() as u64 + 400;
    for n in 0..5 {
        let text = format!("prov {n}");
        let sample = NewSample {
            audio: &audio,
            language: "sv",
            model: "m",
            raw_text: &text,
            text: &text,
        };
        record(tmp.path(), &sample, one * 2).unwrap();
    }
    let status = status(tmp.path());
    assert!(status.count <= 2 && status.count >= 1, "{status:?}");
    assert!(status.total_bytes <= one * 2);
}

#[cfg(unix)]
#[test]
fn files_are_private_to_the_user() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("VoiceSamples");
    let sample = save(&dir, 2.0, "hej").unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&wav_path(&dir, &sample.id)), 0o600);
    assert_eq!(mode(&json_path(&dir, &sample.id)), 0o600);
}

#[test]
fn delete_all_leaves_files_that_are_not_samples_and_the_folder_they_are_in() {
    let tmp = tempfile::tempdir().unwrap();
    save(tmp.path(), 2.0, "ett").unwrap();
    for name in ["notes.txt", "notes.json", "original.wav"] {
        fs::write(tmp.path().join(name), b"mine").unwrap();
    }
    assert_eq!(delete_all(tmp.path()).unwrap(), 1);
    for name in ["notes.txt", "notes.json", "original.wav"] {
        assert!(tmp.path().join(name).is_file());
    }
    assert!(list(tmp.path()).is_empty());
}

#[test]
fn only_generated_ids_are_ids() {
    assert!(valid_id("20261212163359123-0a1b2c"));
    for id in [
        "notes",
        "original",
        "20261212163359123-0A1B2C",
        "20261212163359123_0a1b2c",
        "2026121216335912-0a1b2c",
        "20261212163359123-0a1b2",
    ] {
        assert!(!valid_id(id), "{id}");
    }
    assert!(valid_id(&new_id()));
}
