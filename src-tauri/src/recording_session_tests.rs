use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use sagascript_core::recording::capture::{SyntheticConfig, SyntheticSource, SystemAudioSupport};
use sagascript_core::recording::session::fsclass::FolderWarning;
use sagascript_core::recording::source_plan::RecordSource;
use sagascript_core::recording::{RecoveredRecording, TrackRecovery, TrackStatus};
use sagascript_testsupport::TempDir;
use serde_json::{json, Value};

use super::*;
use crate::contract;

// -- Fixtures ----------------------------------------------------------------------

fn meta() -> SessionMeta {
    SessionMeta {
        title: "Interview".into(),
        quality: RecordingQuality::Lossless,
        recording_id: "0d2c1f3a-1111-4222-8333-444455556666".into(),
        folder_name: "2026-11-06 10.00 Interview [0d2c1f]".into(),
        track_rate: 48_000,
    }
}

fn track(peaks: [f32; 2]) -> TrackStatus {
    TrackStatus {
        id: "mic".into(),
        role: "mic".into(),
        peak: peaks[0].max(peaks[1]),
        channel_peaks: peaks,
        frames: 0,
        frames_received: 0,
        gap_count: 0,
        gap_frames: 0,
        dropped_frames: 0,
        stalled: false,
        device_lost: false,
        ended: None,
        queued_blocks: 0,
    }
}

fn status(state: SessionState, tracks: Vec<TrackStatus>) -> SessionStatus {
    SessionStatus {
        state,
        elapsed: Duration::from_millis(12_345),
        tracks,
        bytes_written: 4_096,
        free_disk_bytes: Some(50_000_000_000),
        warnings: Vec::new(),
        error_code: None,
        ended_early: None,
    }
}

// -- session_info ------------------------------------------------------------------

#[test]
fn the_level_is_the_loudest_channel_of_any_track() {
    let info = session_info(
        &status(
            SessionState::Recording,
            vec![track([0.2, 0.6]), track([0.4, 0.1])],
        ),
        &meta(),
    );
    assert_eq!(info.level, 0.6);
    assert!(!info.clipped);
    assert_eq!(info.state, RecordingSessionState::Recording);
    assert_eq!(info.elapsed_ms, 12_345);
    assert_eq!(info.bytes_written, 4_096);
    assert_eq!(info.free_disk_bytes, Some(50_000_000_000));
    assert_eq!(info.title.as_deref(), Some("Interview"));
    assert_eq!(info.quality, Some(RecordingQuality::Lossless));
}

#[test]
fn a_peak_at_full_scale_clips_and_the_level_stays_within_zero_and_one() {
    let loud = session_info(
        &status(SessionState::Recording, vec![track([1.0, 0.0])]),
        &meta(),
    );
    assert!(loud.clipped);
    assert_eq!(loud.level, 1.0);
    // A float device can exceed full scale.
    let over = session_info(
        &status(SessionState::Recording, vec![track([0.0, 1.7])]),
        &meta(),
    );
    assert!(over.clipped);
    assert_eq!(over.level, 1.0);
    let silent = session_info(&status(SessionState::Recording, vec![]), &meta());
    assert_eq!((silent.level, silent.clipped), (0.0, false));
}

#[test]
fn gaps_are_counted_and_timed_at_the_stored_rate() {
    let mut gapped = track([0.0, 0.0]);
    gapped.gap_count = 2;
    gapped.gap_frames = 72_000;
    let lossless = session_info(
        &status(SessionState::Recording, vec![gapped.clone()]),
        &meta(),
    );
    assert_eq!(lossless.gap_count, 2);
    assert_eq!(lossless.gap_ms, 1_500, "72000 frames at 48 kHz");

    let mut compact = meta();
    compact.quality = RecordingQuality::Compact;
    compact.track_rate = 16_000;
    let info = session_info(&status(SessionState::Recording, vec![gapped]), &compact);
    assert_eq!(info.gap_ms, 4_500, "the same frames at 16 kHz");
    assert_eq!(info.quality, Some(RecordingQuality::Compact));
}

#[test]
fn gaps_of_parallel_tracks_are_not_added_up() {
    let mut a = track([0.0, 0.0]);
    a.gap_count = 1;
    a.gap_frames = 48_000;
    let mut b = a.clone();
    b.gap_frames = 24_000;
    let info = session_info(&status(SessionState::Recording, vec![a, b]), &meta());
    assert_eq!(info.gap_count, 2);
    assert_eq!(info.gap_ms, 1_000);
}

#[test]
fn stalled_and_lost_devices_are_reported() {
    let mut stalled = track([0.0, 0.0]);
    stalled.stalled = true;
    let mut lost = track([0.0, 0.0]);
    lost.device_lost = true;
    let info = session_info(
        &status(SessionState::Recording, vec![stalled, track([0.0; 2])]),
        &meta(),
    );
    assert_eq!((info.stalled, info.device_lost), (true, false));
    let info = session_info(
        &status(SessionState::Recording, vec![lost, track([0.0; 2])]),
        &meta(),
    );
    assert_eq!((info.stalled, info.device_lost), (false, true));
}

#[test]
fn warnings_are_the_ids_the_window_knows() {
    let mut s = status(SessionState::Recording, vec![track([0.0; 2])]);
    s.warnings = vec![
        SessionWarning::Folder(FolderWarning::Fat32),
        SessionWarning::Folder(FolderWarning::ExFat),
        SessionWarning::Folder(FolderWarning::NetworkVolume),
        SessionWarning::Folder(FolderWarning::CloudSynced),
        SessionWarning::LowDisk,
    ];
    assert_eq!(
        session_info(&s, &meta()).warnings,
        [
            "fat32",
            "exfat",
            "network_volume",
            "cloud_synced",
            "low_disk"
        ]
    );
}

#[test]
fn an_early_end_is_named_and_a_user_stop_is_not_one() {
    let mut s = status(SessionState::Done, vec![track([0.0; 2])]);
    for (reason, id) in [
        (EndedReason::DeviceChanged, "device_changed"),
        (EndedReason::FormatChanged, "format_changed"),
        (EndedReason::SystemSleep, "system_sleep"),
        (EndedReason::DiskFull, "disk_full"),
        (EndedReason::Other("newer_reason".into()), "newer_reason"),
    ] {
        s.ended_early = Some(reason);
        assert_eq!(session_info(&s, &meta()).ended_early.as_deref(), Some(id));
    }
    s.ended_early = Some(EndedReason::Stopped);
    assert_eq!(session_info(&s, &meta()).ended_early, None);
    s.ended_early = None;
    assert_eq!(session_info(&s, &meta()).ended_early, None);
}

#[test]
fn a_failed_session_carries_its_error_code() {
    let mut s = status(SessionState::Failed, vec![]);
    s.error_code = Some("recording_disk_full");
    let info = session_info(&s, &meta());
    assert_eq!(info.state, RecordingSessionState::Failed);
    assert_eq!(info.error_code.as_deref(), Some("recording_disk_full"));
}

#[test]
fn every_session_state_has_its_wire_name() {
    for (state, name) in [
        (SessionState::Idle, "idle"),
        (SessionState::Starting, "starting"),
        (SessionState::Recording, "recording"),
        (SessionState::Finalizing, "finalizing"),
        (SessionState::Done, "done"),
        (SessionState::Failed, "failed"),
    ] {
        let info = session_info(&status(state, vec![]), &meta());
        assert_eq!(contract::to_value(info)["state"], name);
    }
}

// -- Small decisions ---------------------------------------------------------------

#[test]
fn only_an_authorized_microphone_may_record() {
    assert!(check_permission("authorized").is_ok());
    // Outside an app bundle the capture's own gate decides.
    assert!(check_permission("unsupported").is_ok());
    for status in ["denied", "restricted", "not_determined", ""] {
        let error = check_permission(status).expect_err(status);
        assert_eq!(error.code(), "recording_permission_denied", "{status}");
    }
}

#[test]
fn a_blank_title_becomes_the_default() {
    assert_eq!(title_or_default(None), "Recording");
    assert_eq!(title_or_default(Some("  \t")), "Recording");
    assert_eq!(title_or_default(Some("  Standup ")), "Standup");
}

struct FreeSpaceOf(Option<u64>);

impl FreeSpace for FreeSpaceOf {
    fn available_bytes(&self, _dir: &Path) -> io::Result<u64> {
        self.0
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }
}

#[test]
fn folder_info_describes_an_existing_folder_and_its_volume() {
    let dir = TempDir::new();
    let settings = Settings {
        recording_directory: dir.path().to_string_lossy().into_owned(),
        ..Settings::default()
    };
    let info = folder_info(&settings, None, &FreeSpaceOf(Some(7_000)));
    assert_eq!(info.path, dir.path().to_string_lossy());
    assert!(info.exists);
    assert_eq!(info.free_bytes, Some(7_000));
    assert!(!info.is_default);
    assert!(info.warnings.iter().all(|w| w != "low_disk"));
}

#[test]
fn folder_info_of_a_path_that_does_not_exist_yet() {
    let dir = TempDir::new();
    let wanted = dir.path().join("later");
    let info = folder_info(
        &Settings::default(),
        Some(&wanted.to_string_lossy()),
        &FreeSpaceOf(None),
    );
    assert!(!info.exists);
    assert_eq!(info.free_bytes, None);
    assert_eq!(info.path, wanted.to_string_lossy());
}

#[test]
fn folder_info_defaults_to_the_default_folder_and_says_so() {
    let info = folder_info(&Settings::default(), None, &FreeSpaceOf(Some(1)));
    assert!(info.is_default);
    assert_eq!(
        info.path,
        default_recordings_dir().to_string_lossy(),
        "an empty setting is the default folder"
    );
    // A blank request asks about the configured folder, too.
    let blank = folder_info(&Settings::default(), Some("  "), &FreeSpaceOf(Some(1)));
    assert_eq!(blank, info);
}

#[test]
fn folder_info_names_the_warnings_of_the_volume() {
    let synced = folder_info(
        &Settings::default(),
        Some(&PathBuf::from("/Users/x/Dropbox/Recordings").to_string_lossy()),
        &FreeSpaceOf(Some(1)),
    );
    assert!(synced.warnings.contains(&"cloud_synced".to_string()));
    assert!(!synced.is_default);
}

// -- Recovery notes ----------------------------------------------------------------

fn complete_manifest() -> sagascript_core::recording::Manifest {
    let text = include_str!("../crates/sagascript-core/tests/fixtures/recording/manifest-v1.json");
    sagascript_core::recording::parse_manifest(text.as_bytes()).expect("the golden manifest parses")
}

#[test]
fn recovery_notes_describe_every_outcome_and_skip_what_needs_nothing() {
    let root = TempDir::new();
    let manifest = complete_manifest();
    let reports = vec![
        RecoveryReport {
            folder: "a".into(),
            outcome: RecoveryOutcome::Recovered(Box::new(RecoveredRecording {
                manifest: manifest.clone(),
                tracks: vec![
                    TrackRecovery {
                        id: "mic".into(),
                        frames_kept: 1_000,
                        tail_bytes: 12,
                        tail_file: Some("mic.tail".into()),
                        gaps_kept: 0,
                        gaps_dropped: 0,
                        journal_lines_ignored: 0,
                        header_rebuilt: false,
                    },
                    TrackRecovery {
                        id: "system".into(),
                        frames_kept: 500,
                        tail_bytes: 0,
                        tail_file: None,
                        gaps_kept: 0,
                        gaps_dropped: 0,
                        journal_lines_ignored: 0,
                        header_rebuilt: false,
                    },
                ],
            })),
        },
        RecoveryReport {
            folder: "b".into(),
            outcome: RecoveryOutcome::SkippedLocked,
        },
        RecoveryReport {
            folder: "c".into(),
            outcome: RecoveryOutcome::SkippedNotRecording,
        },
        RecoveryReport {
            folder: "d".into(),
            outcome: RecoveryOutcome::Failed {
                code: "recording_corrupt_track",
            },
        },
        RecoveryReport {
            folder: "now".into(),
            outcome: RecoveryOutcome::SkippedLocked,
        },
    ];
    let notes = recovery_notes(root.path(), reports, Some("now"));
    let outcomes: Vec<_> = notes
        .iter()
        .map(|n| (n.folder_name.as_str(), n.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("a", RecoveryNoteOutcome::Recovered),
            ("b", RecoveryNoteOutcome::SkippedLocked),
            ("d", RecoveryNoteOutcome::Failed),
        ],
        "a complete recording and the one recording now need no note"
    );
    assert_eq!(notes[0].title, manifest.title);
    assert_eq!((notes[0].frames_kept, notes[0].tail_bytes), (1_500, 12));
    assert!(
        notes[0].message.contains("set aside"),
        "{}",
        notes[0].message
    );
    // An unreadable manifest falls back to the folder name for the title.
    assert_eq!(notes[1].title, "b");
    assert!(notes[2].message.contains("recording_corrupt_track"));
    for note in &notes {
        assert!(!note.message.contains(&*root.path().to_string_lossy()));
    }
}

#[test]
fn the_wire_names_of_a_note_are_the_ones_the_window_reads() {
    let value = contract::to_value(RecoveryNote {
        folder_name: "f".into(),
        title: "t".into(),
        outcome: RecoveryNoteOutcome::AlreadyComplete,
        frames_kept: 1,
        tail_bytes: 2,
        message: "m".into(),
    });
    assert_eq!(
        value,
        json!({
            "folder_name": "f", "title": "t", "outcome": "already_complete",
            "frames_kept": 1, "tail_bytes": 2, "message": "m",
        })
    );
    for (outcome, name) in [
        (RecoveryNoteOutcome::Recovered, "recovered"),
        (RecoveryNoteOutcome::SkippedLocked, "skipped_locked"),
        (RecoveryNoteOutcome::Failed, "failed"),
    ] {
        assert_eq!(contract::to_value(outcome), Value::from(name));
    }
}

// -- The session over a synthetic source -------------------------------------------

/// Opens a [`SyntheticSource`] (no device) and remembers the channel pairs it
/// was asked for.
#[derive(Default)]
struct SyntheticFactory {
    pairs: Mutex<Vec<(u16, u16)>>,
    refuse: Option<RecordingError>,
    /// What the machine claims to support; `None` asks the real probe.
    support: Option<SystemAudioSupport>,
    system_opens: Mutex<u32>,
}

impl SourceFactory for SyntheticFactory {
    fn open(&self, pair: (u16, u16)) -> Result<Box<dyn CaptureSource>, RecordingError> {
        self.pairs.lock().expect("lock").push(pair);
        match &self.refuse {
            Some(error) => Err(error.clone()),
            None => Ok(Box::new(SyntheticSource::new(SyntheticConfig::default()))),
        }
    }

    fn system_audio_support(&self) -> SystemAudioSupport {
        self.support
            .unwrap_or_else(sagascript_core::recording::capture::availability::probe)
    }

    fn open_system(&self) -> Result<Box<dyn CaptureSource>, RecordingError> {
        *self.system_opens.lock().expect("lock") += 1;
        Ok(Box::new(SyntheticSource::new(SyntheticConfig::default())))
    }
}

#[derive(Default)]
struct FakeTrash(Mutex<Vec<PathBuf>>);

impl RecordingTrash for FakeTrash {
    fn move_to_trash(&self, folder: &Path) -> Result<(), CommandError> {
        self.0.lock().expect("lock").push(folder.to_path_buf());
        Ok(())
    }
}

struct Harness {
    recorder: SharedRecorder,
    factory: Arc<SyntheticFactory>,
    trash: Arc<FakeTrash>,
    dir: TempDir,
    events: Arc<Mutex<Vec<RecordingSessionInfo>>>,
}

impl Harness {
    fn new() -> Self {
        Self::with(SyntheticFactory::default())
    }

    fn with(factory: SyntheticFactory) -> Self {
        let factory = Arc::new(factory);
        let trash = Arc::new(FakeTrash::default());
        Self {
            recorder: SharedRecorder::new(factory.clone(), trash.clone()),
            factory,
            trash,
            dir: TempDir::new(),
            events: Arc::default(),
        }
    }

    fn settings(&self) -> Settings {
        Settings {
            recording_directory: self.dir.path().to_string_lossy().into_owned(),
            ..Settings::default()
        }
    }

    fn emit(&self) -> Emit {
        let events = Arc::clone(&self.events);
        Arc::new(move |info| events.lock().expect("lock").push(info))
    }

    async fn start(&self, title: Option<&str>) -> Result<RecordingSessionInfo, CommandError> {
        start_session(
            &self.recorder,
            self.settings(),
            title.map(str::to_string),
            self.emit(),
        )
        .await
    }

    fn events(&self) -> Vec<RecordingSessionInfo> {
        self.events.lock().expect("lock").clone()
    }
}

fn with_source(h: &Harness, source: RecordSource) -> Settings {
    Settings {
        recording_source: source,
        ..h.settings()
    }
}

#[tokio::test]
async fn a_system_request_without_system_audio_is_refused_before_any_device_opens() {
    let h = Harness::with(SyntheticFactory {
        support: Some(SystemAudioSupport::NoBackend),
        ..Default::default()
    });
    let error = start_session(
        &h.recorder,
        with_source(&h, RecordSource::System),
        None,
        h.emit(),
    )
    .await
    .expect_err("system audio is not available");
    assert_eq!(error.code(), "recording_source_unavailable");
    assert!(h.factory.pairs.lock().expect("lock").is_empty());
    assert_eq!(*h.factory.system_opens.lock().expect("lock"), 0);
    assert!(!h.recorder.is_active());
}

#[tokio::test]
async fn both_without_system_audio_records_the_microphone_alone() {
    let h = Harness::with(SyntheticFactory {
        support: Some(SystemAudioSupport::OsTooOld),
        ..Default::default()
    });
    let started = start_session(
        &h.recorder,
        with_source(&h, RecordSource::Both),
        None,
        h.emit(),
    )
    .await
    .expect("falls back to the microphone");
    assert_eq!(started.state, RecordingSessionState::Recording);
    assert_eq!(h.factory.pairs.lock().expect("lock").len(), 1);
    assert_eq!(*h.factory.system_opens.lock().expect("lock"), 0);
}

#[tokio::test]
async fn both_with_system_audio_opens_the_two_sources() {
    let h = Harness::with(SyntheticFactory {
        support: Some(SystemAudioSupport::Supported),
        ..Default::default()
    });
    start_session(
        &h.recorder,
        with_source(&h, RecordSource::Both),
        None,
        h.emit(),
    )
    .await
    .expect("starts");
    assert_eq!(h.factory.pairs.lock().expect("lock").len(), 1);
    assert_eq!(*h.factory.system_opens.lock().expect("lock"), 1);
}

#[tokio::test]
async fn a_session_records_reports_and_stops_into_a_playable_recording() {
    let h = Harness::new();
    let started = h.start(Some("  Standup ")).await.expect("starts");
    assert_eq!(started.state, RecordingSessionState::Recording);
    assert_eq!(started.title.as_deref(), Some("Standup"));
    assert_eq!(started.quality, Some(RecordingQuality::Lossless));
    let folder_name = started.folder_name.clone().expect("a folder");
    assert!(h.dir.path().join(&folder_name).is_dir());
    assert!(h.recorder.is_active());
    assert_eq!(
        h.recorder.active_folder_name().as_deref(),
        Some(&*folder_name)
    );
    assert_eq!(
        *h.factory.pairs.lock().expect("lock"),
        [(1, 2)],
        "the configured channel pair reaches the source"
    );

    tokio::time::sleep(Duration::from_millis(700)).await;
    let live = h.recorder.info();
    assert_eq!(live.state, RecordingSessionState::Recording);
    assert!(live.elapsed_ms >= 300, "{live:?}");
    assert!(live.level > 0.1, "a sine is audible: {live:?}");
    assert!(live.bytes_written > 0);

    let finished = stop_session(&h.recorder).await.expect("stops");
    assert!(finished.summary.playable);
    assert_eq!(finished.summary.folder_name, folder_name);
    assert_eq!(finished.summary.title, "Standup");
    assert_eq!(finished.summary.track_count, 1);
    assert_eq!(finished.ended_early, None);
    assert!(finished.summary.duration_seconds > 0.2);
    assert!(!h.recorder.is_active());
    assert_eq!(h.recorder.active_folder_name(), None);

    let after = h.recorder.info();
    assert_eq!(after.state, RecordingSessionState::Done);
    assert_eq!(after.folder_name.as_deref(), Some(&*folder_name));

    // A second stop (a double click) returns the first one's result.
    assert_eq!(stop_session(&h.recorder).await.expect("again"), finished);
}

#[tokio::test]
async fn the_event_thread_reports_changes_every_tick_and_the_end() {
    let h = Harness::new();
    h.start(None).await.expect("starts");
    tokio::time::sleep(Duration::from_millis(900)).await;
    stop_session(&h.recorder).await.expect("stops");
    // The thread notices the dropped entry and sends the last status.
    tokio::time::sleep(Duration::from_millis(400)).await;

    let events = h.events();
    assert!(events.len() >= 3, "{} events", events.len());
    assert_eq!(
        events.first().map(|e| e.state),
        Some(RecordingSessionState::Recording)
    );
    assert_eq!(
        events.last().map(|e| e.state),
        Some(RecordingSessionState::Done)
    );
    let elapsed: Vec<u64> = events.iter().map(|e| e.elapsed_ms).collect();
    assert!(
        elapsed.windows(2).all(|pair| pair[0] <= pair[1]),
        "{elapsed:?}"
    );
    let done = events
        .iter()
        .filter(|e| e.state == RecordingSessionState::Done)
        .count();
    assert_eq!(done, 1, "the end is sent once");
    // Nothing more arrives after the end.
    let count = events.len();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(h.events().len(), count);
}

#[tokio::test]
async fn only_one_session_runs_at_a_time() {
    let h = Harness::new();
    h.start(None).await.expect("starts");
    let error = h.start(None).await.expect_err("busy");
    assert_eq!(error.code(), "busy");
    assert!(error.retryable());
    stop_session(&h.recorder).await.expect("stops");
    // The slot is free again.
    h.start(Some("Second")).await.expect("starts again");
    stop_session(&h.recorder).await.expect("stops again");
}

#[tokio::test]
async fn a_start_that_fails_frees_the_slot_and_keeps_the_code() {
    let h = Harness::with(SyntheticFactory {
        refuse: Some(RecordingError::SourceUnavailable {
            reason: "no input device",
        }),
        ..Default::default()
    });
    let error = h.start(None).await.expect_err("no device");
    assert_eq!(error.code(), "recording_source_unavailable");
    assert!(!h.recorder.is_active());
    assert_eq!(h.recorder.info().state, RecordingSessionState::Idle);
    assert!(h.events().is_empty(), "a failed start sends no event");
    let again = h.start(None).await.expect_err("still no device");
    assert_eq!(again.code(), "recording_source_unavailable", "not busy");
}

#[tokio::test]
async fn a_start_in_a_folder_that_cannot_be_made_is_a_typed_error() {
    let h = Harness::new();
    let file = h.dir.path().join("a-file");
    std::fs::write(&file, b"x").expect("write");
    let settings = Settings {
        recording_directory: file.join("inside").to_string_lossy().into_owned(),
        ..Settings::default()
    };
    let error = start_session(&h.recorder, settings, None, h.emit())
        .await
        .expect_err("the folder cannot exist");
    assert!(error.code().starts_with("recording_"), "{}", error.code());
    assert!(!error.message().contains(&*h.dir.path().to_string_lossy()));
    assert!(!h.recorder.is_active());
}

#[tokio::test]
async fn stopping_nothing_is_not_recording() {
    let h = Harness::new();
    let error = stop_session(&h.recorder).await.expect_err("nothing runs");
    assert_eq!(error.code(), "recording_not_recording");
}

#[tokio::test]
async fn the_state_before_any_session_is_idle() {
    let h = Harness::new();
    assert_eq!(h.recorder.info(), RecordingSessionInfo::idle());
    assert!(!h.recorder.is_active());
}

/// Make a finished recording look like a process died while writing it: its
/// manifest says `recording` again, sealed the way the writer seals it (a
/// hand-edited manifest would fail its own integrity check, which is a
/// different case).
fn interrupt(manifest_path: &Path) {
    let mut manifest =
        sagascript_core::recording::parse_manifest(&std::fs::read(manifest_path).expect("read"))
            .expect("a parsable manifest");
    assert_eq!(
        manifest.state,
        sagascript_core::recording::RecordingState::Complete
    );
    manifest.state = sagascript_core::recording::RecordingState::Recording;
    std::fs::write(
        manifest_path,
        sagascript_core::recording::serialize_manifest_sealed(&manifest).expect("serialize"),
    )
    .expect("write");
}

#[tokio::test]
async fn a_recording_left_unfinished_is_recovered_and_described() {
    let h = Harness::new();
    h.start(Some("Cut short")).await.expect("starts");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let finished = stop_session(&h.recorder).await.expect("stops");
    // Make it look like a process died while recording.
    let manifest = h
        .dir
        .path()
        .join(&finished.summary.folder_name)
        .join("recording.json");
    interrupt(&manifest);

    let notes = recover_pending(h.dir.path(), None).expect("recovers");
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].outcome, RecoveryNoteOutcome::Recovered);
    assert_eq!(notes[0].title, "Cut short");
    assert!(notes[0].frames_kept > 0);
    // Done: a second pass has nothing to say.
    assert!(recover_pending(h.dir.path(), None)
        .expect("again")
        .is_empty());
}

#[tokio::test]
async fn notes_are_kept_for_the_window_and_handed_over_once() {
    let h = Harness::new();
    let note = |folder: &str| RecoveryNote {
        folder_name: folder.into(),
        title: folder.into(),
        outcome: RecoveryNoteOutcome::Recovered,
        frames_kept: 1,
        tail_bytes: 0,
        message: String::new(),
    };
    h.recorder.remember_notes(vec![note("a")]);
    h.recorder.remember_notes(vec![note("b")]);
    let taken = h.recorder.take_notes();
    assert_eq!(
        taken
            .iter()
            .map(|n| n.folder_name.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(h.recorder.take_notes().is_empty());
}

// -- Deleting ----------------------------------------------------------------------

fn make_recording(root: &Path, name: &str) {
    let folder = root.join(name);
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(folder.join("recording.json"), b"{}").expect("manifest");
}

#[test]
fn deleting_moves_the_folder_to_the_trash_and_nothing_else() {
    let root = TempDir::new();
    make_recording(root.path(), "one");
    let trash = FakeTrash::default();
    delete_recording_in(root.path(), "one", None, &trash).expect("moved");
    assert_eq!(*trash.0.lock().expect("lock"), [root.path().join("one")]);
    // The seam did not delete anything for good.
    assert!(root.path().join("one").is_dir());
}

fn logged_json_lines(work: impl FnOnce()) -> String {
    use std::io::Write;
    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);
    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log buffer").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buffer = Buffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::INFO)
        .finish();
    tracing::subscriber::with_default(subscriber, work);
    let logged = buffer.0.lock().expect("log buffer").clone();
    String::from_utf8_lossy(&logged).into_owned()
}

struct FailingTrash(&'static str);

impl RecordingTrash for FailingTrash {
    fn move_to_trash(&self, _folder: &Path) -> Result<(), CommandError> {
        Err(CommandError::Unavailable(self.0.into()))
    }
}

fn find_trash_event(log: &str, message: &str) -> serde_json::Value {
    let matches: Vec<serde_json::Value> = log
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid json log line"))
        .filter(|event: &serde_json::Value| event["fields"]["message"] == message)
        .collect();
    assert_eq!(matches.len(), 1, "expected one {message:?} event in: {log}");
    matches.into_iter().next().expect("one event")
}

#[test]
fn deleting_logs_structured_outcome_without_paths_or_titles() {
    let root = TempDir::new();
    let secret_name = "2026-12-29 Secret Board Meeting";
    make_recording(root.path(), secret_name);
    let root_text = root.path().to_string_lossy().into_owned();

    let ok_log = logged_json_lines(|| {
        delete_recording_in(root.path(), secret_name, None, &FakeTrash::default()).expect("moved");
    });
    assert!(
        !ok_log.contains(&root_text) && !ok_log.contains(secret_name),
        "privacy leak in ok log: {ok_log}"
    );
    let ok_event = find_trash_event(&ok_log, "recording moved to trash");
    assert_eq!(ok_event["level"], "INFO");
    assert_eq!(ok_event["fields"]["outcome"], "ok");
    assert!(ok_event["fields"].get("error_code").is_none());

    let err_log = logged_json_lines(|| {
        let error = delete_recording_in(
            root.path(),
            secret_name,
            None,
            &FailingTrash("Recycle Bin is off"),
        )
        .expect_err("refused");
        assert_eq!(error.code(), "unavailable");
    });
    assert!(
        !err_log.contains(&root_text) && !err_log.contains(secret_name),
        "privacy leak in err log: {err_log}"
    );
    let err_event = find_trash_event(&err_log, "recording move to trash failed");
    assert_eq!(err_event["level"], "WARN");
    assert_eq!(err_event["fields"]["outcome"], "error");
    assert_eq!(err_event["fields"]["error_code"], "unavailable");

    let missing_name = "2026-12-29 Missing Private Call";
    let missing_log = logged_json_lines(|| {
        let error = delete_recording_in(root.path(), missing_name, None, &FakeTrash::default())
            .expect_err("missing");
        assert_eq!(error.code(), "not_found");
    });
    assert!(
        !missing_log.contains(&root_text) && !missing_log.contains(missing_name),
        "privacy leak in missing log: {missing_log}"
    );
    let missing_event = find_trash_event(&missing_log, "recording move to trash failed");
    assert_eq!(missing_event["level"], "WARN");
    assert_eq!(missing_event["fields"]["outcome"], "error");
    assert_eq!(missing_event["fields"]["error_code"], "not_found");
}

#[test]
fn deleting_refuses_what_is_not_a_recording_of_this_folder() {
    let root = TempDir::new();
    std::fs::create_dir_all(root.path().join("photos")).expect("folder");
    let trash = FakeTrash::default();
    for (name, code) in [
        ("photos", "invalid_input"),
        ("..", "invalid_input"),
        ("a/b", "invalid_input"),
        ("gone", "not_found"),
    ] {
        let error = delete_recording_in(root.path(), name, None, &trash).expect_err(name);
        assert_eq!(error.code(), code, "{name}");
    }
    assert!(trash.0.lock().expect("lock").is_empty());
}

/// A trash that tries to take the recording's lock while the move is under
/// way, as a recovery or a second remover would, and records the answer.
#[derive(Default)]
struct ProbingTrash {
    answers: Mutex<Vec<Option<&'static str>>>,
    root: Mutex<Option<PathBuf>>,
}

impl RecordingTrash for ProbingTrash {
    fn move_to_trash(&self, folder: &Path) -> Result<(), CommandError> {
        let root = folder.parent().expect("root").to_path_buf();
        let name = folder
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        *self.root.lock().expect("lock") = Some(root.clone());
        let answer = sagascript_core::recording::lock_recording_for_removal(&root, &name)
            .err()
            .map(|error| error.code());
        self.answers.lock().expect("lock").push(answer);
        Ok(())
    }
}

/// Run `attempt` again for a moment while it says the recording is locked. A
/// `flock` belongs to the open file, and a child another test forks in this
/// process holds a copy of the descriptor until its `exec`, so a lock that was
/// just dropped can look held for a few milliseconds.
fn retry_while_locked(
    mut attempt: impl FnMut() -> Result<(), CommandError>,
) -> Result<(), CommandError> {
    for _ in 0..40 {
        match attempt() {
            Err(error) if error.code() == "recording_locked" => {
                std::thread::sleep(Duration::from_millis(25));
            }
            other => return other,
        }
    }
    attempt()
}

#[test]
fn a_recording_another_process_holds_is_not_trashed() {
    let root = TempDir::new();
    make_recording(root.path(), "one");
    // The CLI (or another app instance) is writing it: it holds the lock.
    let held = sagascript_core::recording::lock_recording_for_removal(root.path(), "one")
        .expect("the other writer's lock");
    let trash = FakeTrash::default();
    let error = delete_recording_in(root.path(), "one", None, &trash).expect_err("locked");
    assert_eq!(error.code(), "recording_locked");
    assert!(trash.0.lock().expect("lock").is_empty());
    drop(held);
    retry_while_locked(|| delete_recording_in(root.path(), "one", None, &trash))
        .expect("free again");
    assert_eq!(trash.0.lock().expect("lock").len(), 1);
}

#[test]
fn a_recording_whose_owner_cannot_be_established_is_not_trashed() {
    let root = TempDir::new();
    make_recording(root.path(), "one");
    // A directory where the lock file belongs: not "nobody owns it".
    std::fs::create_dir(root.path().join("one").join("recording.lock")).expect("dir");
    let trash = FakeTrash::default();
    let error = delete_recording_in(root.path(), "one", None, &trash).expect_err("unknown owner");
    assert_ne!(error.code(), "busy");
    assert!(trash.0.lock().expect("lock").is_empty());
}

#[test]
fn the_lock_is_held_for_the_whole_move_and_released_after_it() {
    let root = TempDir::new();
    make_recording(root.path(), "one");
    let trash = ProbingTrash::default();
    delete_recording_in(root.path(), "one", None, &trash).expect("moved");
    assert_eq!(
        *trash.answers.lock().expect("lock"),
        [Some("recording_locked")],
        "recovery or a second remover is kept out during the move"
    );
    retry_while_locked(|| {
        sagascript_core::recording::lock_recording_for_removal(root.path(), "one")
            .map(drop)
            .map_err(CommandError::from)
    })
    .expect("released after the move");
}

/// A trash that, like the Windows shell, cannot move a folder with an open
/// file in it: it refuses when the recording lock is still held.
#[derive(Default)]
struct OpenFileIntolerantTrash {
    moved: Mutex<Vec<String>>,
}

impl RecordingTrash for OpenFileIntolerantTrash {
    fn needs_folder_unlocked(&self) -> bool {
        true
    }

    fn move_to_trash(&self, folder: &Path) -> Result<(), CommandError> {
        let root = folder.parent().expect("root");
        let name = folder.file_name().expect("name").to_string_lossy();
        // `Locked` means our own lock handle is still open inside the folder.
        if sagascript_core::recording::lock_recording_for_removal(root, &name).is_err() {
            return Err(CommandError::Unavailable(
                "an open file blocks the move".into(),
            ));
        }
        self.moved.lock().expect("lock").push(name.into_owned());
        Ok(())
    }
}

#[test]
fn a_trash_that_cannot_move_open_files_gets_the_folder_unlocked() {
    // Regression for SAGA-600: the Windows shell could not move the folder
    // while the app's own `recording.lock` handle was open in it.
    let root = TempDir::new();
    make_recording(root.path(), "one");
    let trash = OpenFileIntolerantTrash::default();
    delete_recording_in(root.path(), "one", None, &trash).expect("moved");
    assert_eq!(*trash.moved.lock().expect("lock"), ["one"]);
}

/// The premise of SAGA-600, on the OS that has it: Windows refuses to rename a
/// folder while the removal lock's handle is open in it, and allows it after.
#[cfg(windows)]
#[test]
fn windows_renames_a_recording_folder_only_after_its_lock_is_dropped() {
    let root = TempDir::new();
    make_recording(root.path(), "one");
    let held =
        sagascript_core::recording::lock_recording_for_removal(root.path(), "one").expect("lock");
    let from = root.path().join("one");
    let to = root.path().join("two");
    assert!(std::fs::rename(&from, &to).is_err(), "open lock blocks it");
    drop(held);
    std::fs::rename(&from, &to).expect("renames once the lock is dropped");
}

#[test]
fn a_recording_another_process_holds_is_not_trashed_when_unlocking_for_the_move() {
    let root = TempDir::new();
    make_recording(root.path(), "one");
    let held = sagascript_core::recording::lock_recording_for_removal(root.path(), "one")
        .expect("the other writer's lock");
    let trash = OpenFileIntolerantTrash::default();
    let error = delete_recording_in(root.path(), "one", None, &trash).expect_err("locked");
    assert_eq!(error.code(), "recording_locked");
    assert!(trash.moved.lock().expect("lock").is_empty());
    drop(held);
}

#[tokio::test]
async fn the_recording_being_made_is_not_deleted() {
    let h = Harness::new();
    let started = h.start(None).await.expect("starts");
    let name = started.folder_name.expect("folder");
    let active = h.recorder.active_folder_name();
    let error = delete_recording_in(h.dir.path(), &name, active.as_deref(), h.trash.as_ref())
        .expect_err("still recording");
    assert_eq!(error.code(), "busy");
    assert!(h.trash.0.lock().expect("lock").is_empty());
    stop_session(&h.recorder).await.expect("stops");
    // Finished: it may go to the trash.
    delete_recording_in(h.dir.path(), &name, None, h.trash.as_ref()).expect("moved");
}

// -- One owner of the microphone ----------------------------------------------------

/// A dictation capture that touches no device.
struct NoDevice;

impl crate::app_controller::Capture for NoDevice {
    fn use_input_device(&mut self, _name: &str) {}

    fn start_capture(&mut self) -> Result<(), sagascript_core::error::DictationError> {
        Ok(())
    }

    fn stop_capture(&mut self) -> Result<Vec<f32>, sagascript_core::error::DictationError> {
        Ok(Vec::new())
    }

    fn stop_timings(&self) -> (Duration, Duration) {
        (Duration::ZERO, Duration::ZERO)
    }

    fn metrics(&self) -> sagascript_core::audio::capture::AudioCaptureMetrics {
        sagascript_core::audio::capture::AudioCaptureMetrics {
            stream_play_return_ms: None,
            first_callback_ms: None,
            first_signal_ms: None,
            device_sample_rate_hz: None,
        }
    }
}

fn dictation_controller() -> SharedController {
    Mutex::new(crate::app_controller::AppController::with_capture(
        Settings::default(),
        NoDevice,
    ))
}

#[test]
fn a_reserved_slot_keeps_dictation_out_while_the_permission_is_asked_for() {
    let h = Harness::new();
    let controller = dictation_controller();
    // The recording command reserves before it awaits the permission prompt.
    let (reservation, _settings) = reserve_for_recording(&controller, &h.recorder).expect("free");
    assert!(h.recorder.is_active());
    let refused = lock_controller_for_dictation(&controller, &h.recorder)
        .err()
        .expect("the microphone is reserved");
    assert_eq!(refused.code(), "busy");
    // A second recording is refused too.
    assert_eq!(
        reserve_for_recording(&controller, &h.recorder)
            .err()
            .expect("taken")
            .code(),
        "busy"
    );
    // A denied permission (the reservation dropped) frees the microphone.
    drop(reservation);
    assert!(!h.recorder.is_active());
    drop(lock_controller_for_dictation(&controller, &h.recorder).expect("free again"));
}

#[test]
fn a_dictation_that_started_keeps_the_recording_out() {
    let h = Harness::new();
    let controller = dictation_controller();
    {
        let mut ctrl = lock_controller_for_dictation(&controller, &h.recorder).expect("free");
        assert!(ctrl.start_recording().expect("starts"));
    }
    let refused = reserve_for_recording(&controller, &h.recorder)
        .err()
        .expect("dictation holds the microphone");
    assert_eq!(refused.code(), "busy");
    assert!(!h.recorder.is_active(), "a refusal leaves no reservation");
}

#[tokio::test]
async fn a_reservation_is_released_on_every_path() {
    let h = Harness::new();
    let controller = dictation_controller();

    // Dropped unused (permission denied, command cancelled).
    drop(
        reserve_for_recording(&controller, &h.recorder)
            .expect("reserved")
            .0,
    );
    assert!(!h.recorder.is_active());

    // A failed start.
    let file = h.dir.path().join("a-file");
    std::fs::write(&file, b"x").expect("write");
    let (reservation, _) = reserve_for_recording(&controller, &h.recorder).expect("reserved");
    let broken = Settings {
        recording_directory: file.join("inside").to_string_lossy().into_owned(),
        ..Settings::default()
    };
    start_reserved(reservation, broken, None, h.emit())
        .await
        .expect_err("the folder cannot exist");
    assert!(!h.recorder.is_active());

    // A start that works holds it until the stop.
    let (reservation, _) = reserve_for_recording(&controller, &h.recorder).expect("reserved");
    start_reserved(reservation, h.settings(), None, h.emit())
        .await
        .expect("starts");
    assert!(h.recorder.is_active());
    assert!(lock_controller_for_dictation(&controller, &h.recorder).is_err());
    stop_session(&h.recorder).await.expect("stops");
    assert!(lock_controller_for_dictation(&controller, &h.recorder).is_ok());
}

/// A factory whose `open` waits until the test lets it go, like a device that
/// is slow to open: the blocking start is in flight while the test cancels.
struct GatedFactory {
    entered: Mutex<std::sync::mpsc::Sender<()>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl SourceFactory for GatedFactory {
    fn open(&self, _pair: (u16, u16)) -> Result<Box<dyn CaptureSource>, RecordingError> {
        self.entered
            .lock()
            .expect("lock")
            .send(())
            .expect("announce");
        self.release.lock().expect("lock").recv().expect("released");
        Ok(Box::new(SyntheticSource::new(SyntheticConfig::default())))
    }
}

/// Wait until `done` holds (the supervisor finishes on its own thread).
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never happened: {what}");
}

/// The command is cancelled while the blocking start is still opening the
/// source. The microphone stays owned until that start is over and a session
/// it started is stopped; dictation cannot slip in meanwhile.
#[tokio::test]
async fn cancelling_a_start_keeps_the_microphone_until_the_blocking_start_is_over() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let dir = TempDir::new();
    let recorder = Arc::new(SharedRecorder::new(
        Arc::new(GatedFactory {
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
        }),
        Arc::new(FakeTrash::default()),
    ));
    let controller = dictation_controller();
    let settings = Settings {
        recording_directory: dir.path().to_string_lossy().into_owned(),
        ..Settings::default()
    };

    let (reservation, _) = reserve_for_recording(&controller, &recorder).expect("reserved");
    let emit: Emit = Arc::new(|_| {});
    // Cancelled (dropped) once the source is being opened.
    let start = start_reserved(reservation, settings, Some("Cancelled".into()), emit);
    tokio::select! {
        _ = start => panic!("the start cannot finish before it is released"),
        _ = tokio::task::spawn_blocking(move || entered_rx.recv().expect("entered")) => {}
    }
    // The future is gone; the blocking start is not.
    assert!(
        recorder.is_active(),
        "the slot was given back while the start runs"
    );
    assert_eq!(
        lock_controller_for_dictation(&controller, &recorder)
            .err()
            .expect("the microphone is still being opened")
            .code(),
        "busy"
    );
    assert_eq!(
        reserve_for_recording(&controller, &recorder)
            .err()
            .expect("taken")
            .code(),
        "busy"
    );

    // Let the start finish: its session is stopped, then the slot is free.
    release_tx.send(()).expect("release");
    eventually("the slot is freed", || !recorder.is_active()).await;
    assert_eq!(recorder.info().state, RecordingSessionState::Idle);
    drop(lock_controller_for_dictation(&controller, &recorder).expect("free again"));
    // What was started was finished, not left recording.
    let listed = sagascript_core::recording::list_recordings(dir.path());
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].state,
        sagascript_core::recording::RecordingState::Complete
    );
}

/// The command is cancelled after the worker has started the session and
/// decided to offer it, but before the command received it. No caller took
/// ownership, so the session must be stopped and the microphone freed, not
/// installed and left capturing.
#[tokio::test]
async fn cancelling_after_the_worker_decided_but_before_delivery_stops_the_session() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let dir = TempDir::new();
    let recorder = Arc::new(SharedRecorder::new(
        Arc::new(GatedFactory {
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
        }),
        Arc::new(FakeTrash::default()),
    ));
    let controller = dictation_controller();
    let settings = Settings {
        recording_directory: dir.path().to_string_lossy().into_owned(),
        ..Settings::default()
    };
    let (reservation, _) = reserve_for_recording(&controller, &recorder).expect("reserved");
    let emit: Emit = Arc::new(|_| {});
    let mut start = Box::pin(start_reserved(
        reservation,
        settings,
        Some("Late".into()),
        emit,
    ));
    // One poll spawns the blocking start; the future is not polled again, so
    // the result is never delivered to it.
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(start.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    tokio::task::spawn_blocking(move || entered_rx.recv().expect("entered"))
        .await
        .expect("join");
    release_tx.send(()).expect("release");
    // The worker starts the session (its folder appears) and offers it.
    eventually("the session started", || {
        !sagascript_core::recording::list_recordings(dir.path()).is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(recorder.is_active(), "offered, not yet taken or discarded");

    // Cancelled after the decision, before delivery.
    drop(start);
    eventually("the slot is freed", || !recorder.is_active()).await;
    assert_eq!(recorder.info().state, RecordingSessionState::Idle);
    drop(lock_controller_for_dictation(&controller, &recorder).expect("free again"));
    // What was started is finished and nothing keeps capturing.
    let listed = sagascript_core::recording::list_recordings(dir.path());
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].state,
        sagascript_core::recording::RecordingState::Complete
    );
    assert!(!recorder.is_active());
}

/// The two starts race on many fresh pairs; exactly one may win each round.
#[test]
fn a_recording_and_a_dictation_never_both_start() {
    use std::sync::Barrier;
    let mut recorder_wins = 0;
    let mut dictation_wins = 0;
    for _ in 0..300 {
        let h = Arc::new(Harness::new());
        let controller = Arc::new(dictation_controller());
        let gate = Arc::new(Barrier::new(2));
        let recording = {
            let (h, controller, gate) = (h.clone(), controller.clone(), gate.clone());
            std::thread::spawn(move || {
                gate.wait();
                reserve_for_recording(&controller, &h.recorder).map(|(reservation, _)| {
                    // Keep the slot: the session would now start.
                    std::mem::forget(reservation);
                })
            })
        };
        let dictation = {
            let (h, controller, gate) = (h.clone(), controller.clone(), gate.clone());
            std::thread::spawn(move || {
                gate.wait();
                lock_controller_for_dictation(&controller, &h.recorder)
                    .and_then(|mut ctrl| ctrl.start_recording().map_err(Into::into))
            })
        };
        let recording = recording.join().expect("recorder thread").is_ok();
        let dictation = dictation.join().expect("dictation thread").unwrap_or(false);
        assert!(!(recording && dictation), "both captured at once");
        assert!(recording || dictation, "one of the two must win");
        recorder_wins += usize::from(recording);
        dictation_wins += usize::from(dictation);
    }
    // Not a statistical claim; only that the loop exercised the code.
    assert_eq!(recorder_wins + dictation_wins, 300);
}

// -- The tray indicator and dictation ----------------------------------------------

#[test]
fn the_indicator_is_on_from_the_start_until_the_session_is_over() {
    use RecordingSessionState::*;
    for (state, live) in [
        (Idle, false),
        (Starting, true),
        (Recording, true),
        (Finalizing, true),
        (Done, false),
        (Failed, false),
    ] {
        assert_eq!(state_is_live(state), live, "{state:?}");
    }
}

#[test]
fn dictation_is_refused_while_the_recorder_is_active() {
    let error = ensure_recorder_idle(true).expect_err("the microphone is in use");
    assert_eq!(error.code(), "busy");
    assert!(error.retryable());
    assert!(ensure_recorder_idle(false).is_ok());
}

#[tokio::test]
async fn the_recorder_answers_the_dictation_gate_while_it_runs() {
    let h = Harness::new();
    assert!(ensure_recorder_idle(h.recorder.is_active()).is_ok());
    h.start(None).await.expect("starts");
    assert!(ensure_recorder_idle(h.recorder.is_active()).is_err());
    stop_session(&h.recorder).await.expect("stops");
    assert!(ensure_recorder_idle(h.recorder.is_active()).is_ok());
}

// -- Recovery at start -------------------------------------------------------------

#[test]
fn startup_recovery_of_a_missing_folder_does_nothing_and_creates_nothing() {
    let parent = TempDir::new();
    let missing = parent.path().join("Sagascript");
    assert!(recover_at_startup(&missing).is_empty());
    assert!(!missing.exists(), "the folder is not created at start");
}

#[test]
fn startup_recovery_of_a_folder_with_no_interrupted_recording_is_silent() {
    let root = TempDir::new();
    std::fs::create_dir_all(root.path().join("notes")).expect("folder");
    assert!(recover_at_startup(root.path()).is_empty());
}

#[tokio::test]
async fn startup_recovery_recovers_an_interrupted_recording_and_describes_it() {
    let h = Harness::new();
    h.start(Some("Kill -9")).await.expect("starts");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let finished = stop_session(&h.recorder).await.expect("stops");
    let manifest = h
        .dir
        .path()
        .join(&finished.summary.folder_name)
        .join("recording.json");
    interrupt(&manifest);

    let notes = recover_at_startup(h.dir.path());
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].outcome, RecoveryNoteOutcome::Recovered);
    assert_eq!(notes[0].title, "Kill -9");
    // The notes wait for the window.
    h.recorder.remember_notes(notes.clone());
    assert_eq!(h.recorder.take_notes(), notes);
    assert!(recover_at_startup(h.dir.path()).is_empty());
}

// -- Transcription input -----------------------------------------------------------

#[tokio::test]
async fn a_saved_recording_decodes_to_16_khz_samples_for_transcription() {
    use crate::plain_file_jobs::decode_recording_samples;
    let h = Harness::new();
    h.start(Some("To transcribe")).await.expect("starts");
    tokio::time::sleep(Duration::from_millis(700)).await;
    let finished = stop_session(&h.recorder).await.expect("stops");
    let folder = h.dir.path().join(&finished.summary.folder_name);

    let percents = Mutex::new(Vec::new());
    let audio = decode_recording_samples(&folder, &|| Ok(()), &|pct| {
        percents.lock().expect("lock").push(pct);
    })
    .expect("decodes");
    let seconds = audio.len() as f64 / 16_000.0;
    assert!(
        (seconds - finished.summary.duration_seconds).abs() < 0.1,
        "{seconds} s decoded for {} s recorded",
        finished.summary.duration_seconds
    );
    assert!(
        audio.iter().any(|sample| sample.abs() > 0.1),
        "the sine is in the samples"
    );
    assert_eq!(percents.lock().expect("lock").last(), Some(&100));
}

#[tokio::test]
async fn a_recording_that_still_says_recording_is_not_decoded() {
    use crate::plain_file_jobs::decode_recording_samples;
    let h = Harness::new();
    h.start(None).await.expect("starts");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let finished = stop_session(&h.recorder).await.expect("stops");
    let folder = h.dir.path().join(&finished.summary.folder_name);
    let manifest = folder.join("recording.json");
    interrupt(&manifest);

    let error = decode_recording_samples(&folder, &|| Ok(()), &|_| {}).unwrap_err();
    assert_eq!(
        crate::command_error::CommandError::from(error).code(),
        "recording_recovery_needed"
    );
}

#[test]
fn a_status_never_reports_less_elapsed_time_than_the_one_before_it() {
    let mut earlier = RecordingSessionInfo::idle();
    earlier.elapsed_ms = 960;
    let mut later = RecordingSessionInfo::idle();
    later.elapsed_ms = 933;

    assert_eq!(
        never_backwards(later.clone(), Some(&earlier)).elapsed_ms,
        960
    );
    assert_eq!(never_backwards(later.clone(), None).elapsed_ms, 933);
    earlier.elapsed_ms = 100;
    assert_eq!(never_backwards(later, Some(&earlier)).elapsed_ms, 933);
}
