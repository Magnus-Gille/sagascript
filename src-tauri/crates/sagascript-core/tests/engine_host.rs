//! Engine-host client tests against the deterministic fake host
//! (`tests/support/fake_engine_host.rs`); no real model is involved.

use sagascript_core::transcription::engine_host::client::WindowRequest;
use sagascript_core::transcription::engine_host::{
    CancelToken, EngineHostClient, EngineHostConfig, EngineHostError, ErrorCode, LoadEvent,
    LoadObserver, LoadSpec, Priority, Timeouts, Transcription,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const FAKE: &str = env!("CARGO_BIN_EXE_sagascript-fake-engine-host");
const SR: usize = 16_000;

struct Fixture {
    client: EngineHostClient,
    tmp: tempfile::TempDir,
}

fn config(env: &[(&str, &str)], tmp: &Path) -> EngineHostConfig {
    let mut cfg = EngineHostConfig::new(
        FAKE,
        LoadSpec {
            model_dir: "/models/ok".into(),
            model_id: "fake-model".into(),
            compute_units: "cpu".into(),
        },
    );
    cfg.env = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    cfg.timeouts = Timeouts {
        hello: Duration::from_secs(5),
        load: Duration::from_secs(5),
        ping: Duration::from_millis(500),
        status: Duration::from_secs(2),
        unload: Duration::from_secs(2),
        warm: Duration::from_secs(5),
        transcribe_min: Duration::from_secs(5),
        transcribe_factor: 0.0,
        interactive_min: Duration::from_secs(5),
        interactive_factor: 0.0,
        shutdown_grace: Duration::from_millis(500),
        write: Duration::from_secs(2),
        wedge_grace: Duration::from_millis(500),
    };
    cfg.idle_unload = None;
    cfg.idle_shutdown = None;
    cfg.restart_backoff = vec![
        Duration::ZERO,
        Duration::from_millis(200),
        Duration::from_millis(400),
    ];
    cfg.busy_retries = 50;
    cfg.busy_retry_delay = Duration::from_millis(20);
    cfg.temp_dir = Some(tmp.to_path_buf());
    cfg
}

/// Restart backoff for tests where the backoff is not the property: the
/// crash-budget and cooldown tests only need the restarts to happen.
const QUICK_BACKOFF: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(10),
    Duration::from_millis(20),
];

fn fixture_with(env: &[(&str, &str)], tweak: impl FnOnce(&mut EngineHostConfig)) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(env, tmp.path());
    tweak(&mut cfg);
    Fixture {
        client: EngineHostClient::new(cfg),
        tmp,
    }
}

fn fixture(env: &[(&str, &str)]) -> Fixture {
    fixture_with(env, |_| {})
}

/// Sample `i` holds the value `i`, so the fake host derives absolute token ids.
fn pcm(seconds: f64) -> Vec<f32> {
    (0..(seconds * SR as f64) as usize)
        .map(|i| i as f32)
        .collect()
}

fn expected_ids(n_samples: usize) -> Vec<u32> {
    (0..n_samples.div_ceil(8000) as u32).collect()
}

fn temp_entries(dir: &Path) -> usize {
    std::fs::read_dir(dir).unwrap().count()
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    // `tasklist` prints the process as a CSV row containing "<pid>" while it exists.
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
        .unwrap_or(false)
}

fn wait_until(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}");
}

/// A file job (batch priority) over `samples`.
fn file_job(client: &EngineHostClient, samples: &[f32]) -> Result<Transcription, EngineHostError> {
    client.transcribe_file_samples(samples, &CancelToken::new(), None)
}

const LONG_ENV: [(&str, &str); 2] = [("FAKE_WINDOW_S", "10"), ("FAKE_OVERLAP_S", "4")];

// ------------------------------------------------------------- handshake

#[test]
fn handshake_accepts_and_exposes_capabilities() {
    let f = fixture(&[]);
    let caps = f.client.warm().unwrap();
    assert_eq!(caps.sample_rate, 16000);
    assert_eq!(caps.max_in_flight, 2);
    let snap = f.client.snapshot();
    assert!(snap.running && snap.loaded);
    assert_eq!(
        f.client.status().unwrap().model_id.as_deref(),
        Some("fake-model")
    );
    f.client.ping().unwrap();
}

fn recording_observer() -> (LoadObserver, Arc<std::sync::Mutex<Vec<LoadEvent>>>) {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    (
        LoadObserver(Arc::new(move |event| sink.lock().unwrap().push(event))),
        events,
    )
}

#[test]
fn load_observer_reports_started_then_ready_once_and_nothing_when_warm() {
    let (observer, events) = recording_observer();
    let f = fixture_with(&[], |c| c.load_observer = Some(observer));
    f.client.warm().unwrap();
    {
        let seen = events.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0], LoadEvent::Started);
        assert!(matches!(seen[1], LoadEvent::Ready { .. }), "{seen:?}");
    }
    // Already loaded: the fast path reports no new load.
    f.client.warm().unwrap();
    assert_eq!(events.lock().unwrap().len(), 2);
}

#[test]
fn load_observer_reports_failure() {
    let (observer, events) = recording_observer();
    let f = fixture_with(&[("FAKE_PROTOCOL", "2")], |c| {
        c.load_observer = Some(observer)
    });
    assert!(f.client.warm().is_err());
    let seen = events.lock().unwrap();
    assert_eq!(seen[0], LoadEvent::Started);
    assert!(
        matches!(seen.last(), Some(LoadEvent::Failed(_))),
        "{seen:?}"
    );
}

#[test]
fn load_observer_reports_a_terminal_event_when_the_wait_is_cancelled() {
    let (observer, events) = recording_observer();
    let f = fixture_with(&[("FAKE_LOAD_DELAY_MS", "1500")], |c| {
        c.load_observer = Some(observer)
    });
    let cancel = CancelToken::new();
    let canceller = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            cancel.cancel();
        })
    };
    let r = f.client.warm_with_cancel(&cancel);
    canceller.join().unwrap();
    assert!(matches!(r, Err(EngineHostError::Cancelled)), "{r:?}");
    let seen = events.lock().unwrap();
    assert_eq!(seen.first(), Some(&LoadEvent::Started), "{seen:?}");
    assert_eq!(seen.last(), Some(&LoadEvent::Cancelled), "{seen:?}");
}

#[test]
fn unload_if_idle_frees_a_loaded_model_and_the_next_use_reloads() {
    let f = fixture(&[]);
    assert!(!f.client.unload_if_idle(), "nothing loaded yet");
    f.client.warm().unwrap();
    assert!(f.client.unload_if_idle());
    assert!(!f.client.snapshot().loaded);
    assert!(!f.client.unload_if_idle(), "already unloaded");
    f.client.warm().unwrap();
    assert!(f.client.snapshot().loaded);
}

#[test]
fn handshake_rejects_protocol_mismatch() {
    let f = fixture(&[("FAKE_PROTOCOL", "2")]);
    match f.client.warm() {
        Err(EngineHostError::Handshake(m)) => assert!(m.contains("protocol 2"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(!f.client.snapshot().running);
}

/// Why a host must never announce an overlap that is not below its window (for
/// instance from an oversized `SAGASCRIPT_ENGINE_OVERLAP_S`): the client refuses it.
#[test]
fn handshake_rejects_an_overlap_that_is_not_below_the_preferred_window() {
    for overlap in ["15", "20"] {
        let f = fixture(&[("FAKE_WINDOW_S", "15"), ("FAKE_OVERLAP_S", overlap)]);
        match f.client.warm() {
            Err(EngineHostError::Handshake(m)) => {
                assert!(m.contains("inconsistent window capabilities"), "{m}")
            }
            other => panic!("overlap {overlap}: {other:?}"),
        }
        assert!(!f.client.snapshot().running);
    }
    // Just below the window is fine.
    let f = fixture(&[("FAKE_WINDOW_S", "15"), ("FAKE_OVERLAP_S", "14.9")]);
    let caps = f.client.warm().unwrap();
    assert_eq!(
        (caps.preferred_window_s, caps.preferred_overlap_s),
        (15.0, 14.9)
    );
}

#[test]
fn handshake_rejects_missing_git_sha() {
    let f = fixture(&[("FAKE_NO_SHA", "1")]);
    match f.client.warm() {
        Err(EngineHostError::Handshake(m)) => assert!(m.contains("git_sha"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn garbage_stdout_lines_are_ignored() {
    let f = fixture(&[("FAKE_GARBAGE", "1")]);
    f.client.warm().unwrap();
    let out = f
        .client
        .transcribe_dictation(&pcm(2.0), &CancelToken::new())
        .unwrap();
    assert_eq!(out.tokens.len(), 4);
}

#[test]
fn model_missing_is_reported_as_remote_error() {
    let f = fixture_with(&[], |c| c.load.model_dir = "/models/missing".into());
    match f.client.warm() {
        Err(EngineHostError::Remote {
            code: ErrorCode::ModelMissing,
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
    // Not a crash: the host stays up and nothing is counted against the budget.
    let snap = f.client.snapshot();
    assert!(snap.running && !snap.loaded);
    assert_eq!(snap.crashes_in_window, 0);
}

/// A malformed failure line for a request's id fails that request at once with `protocol`
/// instead of being dropped, which would leave it waiting for the full `load` timeout (#367).
#[test]
fn malformed_load_response_fails_the_load_promptly() {
    for kind in ["error", "neither"] {
        let f = fixture_with(&[("FAKE_MALFORMED_LOAD", kind)], |c| {
            c.timeouts.load = Duration::from_secs(60)
        });
        let started = Instant::now();
        match f.client.warm() {
            Err(EngineHostError::Remote {
                code: ErrorCode::Protocol,
                message,
                retryable: false,
            }) => {
                assert!(message.contains("engine host sent"), "{kind}: {message}");
                if kind == "error" {
                    // The host's own code is kept in the text.
                    assert!(message.contains("(code `model_missing`)"), "{message}");
                }
            }
            other => panic!("{kind}: {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{kind}: the load must fail at once, not after its timeout ({:?})",
            started.elapsed()
        );
        // The host itself is still up and answering.
        assert!(f.client.snapshot().running, "{kind}");
        f.client.ping().unwrap();
    }
}

/// A success whose result does not decode (a `load` result without `blank_id`, which must never
/// read as 0) fails the load at once with a protocol error, not after the `load` timeout.
#[test]
fn malformed_load_result_fails_the_load_promptly() {
    let f = fixture_with(&[("FAKE_MALFORMED_LOAD", "result")], |c| {
        c.timeouts.load = Duration::from_secs(60)
    });
    let started = Instant::now();
    match f.client.warm() {
        Err(EngineHostError::Protocol(message)) => {
            assert!(message.contains("blank_id"), "{message}")
        }
        other => panic!("{other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the load must fail at once, not after its timeout ({:?})",
        started.elapsed()
    );
    assert!(!f.client.snapshot().loaded);
}

// ----------------------------------------------------- routing / timeouts

#[test]
fn out_of_order_responses_are_routed_by_id() {
    // 3 host slots => batch lane of 2 (one slot stays reserved for dictation).
    let f = fixture(&[("FAKE_FIRST_SLOW_MS", "2000"), ("FAKE_MAX_IN_FLIGHT", "3")]);
    let samples = pcm(4.0);
    let pcm_file = sagascript_core::transcription::engine_host::pipeline::PcmFile::write(
        &samples,
        Some(f.tmp.path()),
    )
    .unwrap();
    let cancel = CancelToken::new();
    let req = |offset: u64| WindowRequest {
        pcm_path: pcm_file.path().to_path_buf(),
        offset_samples: offset,
        num_samples: 32_000,
        sample_rate: 16_000,
        priority: Priority::Batch,
        boost: None,
    };
    let first = f
        .client
        .submit_window(&req(0), &cancel, Duration::from_secs(1))
        .unwrap()
        .unwrap();
    let second = f
        .client
        .submit_window(&req(32_000), &cancel, Duration::from_secs(1))
        .unwrap()
        .unwrap();
    let t = Instant::now();
    let b = second.wait(&cancel).unwrap();
    // The first window needs 2 s: a second one routed by id returns long before.
    assert!(
        t.elapsed() < Duration::from_millis(1000),
        "second must not wait for first"
    );
    let a = first.wait(&cancel).unwrap();
    assert_eq!(a.tokens[0].id, 0);
    assert_eq!(b.tokens[0].id, 4);
}

/// A file job's timeout leaves a responsive host alone (a dictation's does not:
/// see `interactive_window_timeout_*`).
#[test]
fn window_timeout_is_reported_and_host_stays_usable() {
    // Slow first window that honours cancel: a responsive host, not a wedged one.
    let f = fixture_with(&[("FAKE_FIRST_SLOW_MS", "30000")], |c| {
        c.timeouts.transcribe_min = Duration::from_millis(300)
    });
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid;
    let t = Instant::now();
    match file_job(&f.client, &pcm(1.0)) {
        Err(EngineHostError::Timeout {
            op: "transcribe_window",
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
    // The window needs 30 s; the timeout (300 ms plus the wedge grace) ends it far sooner.
    assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
    // The host answered the cancelled window within the wedge grace, so it is
    // kept: same process, no crash, and the next window runs on it.
    let snap = f.client.snapshot();
    assert!(snap.running);
    assert_eq!(snap.pid, pid);
    assert_eq!(snap.crashes_in_window, 0);
    f.client.ping().unwrap();
    let out = file_job(&f.client, &pcm(1.0)).unwrap();
    assert_eq!(out.tokens.len(), 2);
    assert_eq!(f.client.snapshot().pid, pid);
}

/// A timed-out window the host answers after `cancel` with a malformed line
/// (here an error object without `message`/`retryable`) has been answered: the
/// wedge watcher frees its slot and keeps the host, as for a well-formed answer,
/// instead of killing it after the grace as a wedged host (#367 with #366).
#[test]
fn malformed_late_answer_to_a_timed_out_window_is_an_answer_not_a_wedge() {
    let f = fixture_with(
        &[
            ("FAKE_FIRST_SLOW_MS", "5000"),
            ("FAKE_MALFORMED_FIRST_WINDOW", "1"),
        ],
        |c| {
            c.timeouts.transcribe_min = Duration::from_millis(300);
            c.timeouts.wedge_grace = Duration::from_millis(500);
        },
    );
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid;
    match file_job(&f.client, &pcm(1.0)) {
        Err(EngineHostError::Timeout {
            op: "transcribe_window",
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
    // Well past the grace: a watcher that missed the answer would have killed the host.
    std::thread::sleep(Duration::from_millis(1000));
    let snap = f.client.snapshot();
    assert!(snap.running);
    assert_eq!(snap.pid, pid, "the host was killed as wedged");
    assert_eq!(snap.crashes_in_window, 0);
    let out = file_job(&f.client, &pcm(1.0)).unwrap();
    assert_eq!(out.tokens.len(), 2);
    assert_eq!(f.client.snapshot().pid, pid);
}

/// A host that never answers a timed-out file window, even after `cancel`, is
/// killed after the wedge grace although it still answers `ping`.
#[test]
fn host_that_never_answers_a_timed_out_window_is_killed() {
    let f = fixture_with(&[("FAKE_HANG", "1")], |c| {
        c.timeouts.transcribe_min = Duration::from_millis(300);
        c.timeouts.wedge_grace = Duration::from_millis(300);
    });
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();
    let r = file_job(&f.client, &pcm(1.0));
    assert!(
        matches!(
            r,
            Err(EngineHostError::Timeout {
                op: "transcribe_window",
                ..
            })
        ),
        "{r:?}"
    );
    wait_until("hung host killed", Duration::from_secs(2), || {
        !pid_alive(pid)
    });
    assert_eq!(f.client.snapshot().crashes_in_window, 1);
}

#[test]
fn load_timeout_is_reported() {
    let f = fixture_with(&[("FAKE_LOAD_DELAY_MS", "2000")], |c| {
        c.timeouts.load = Duration::from_millis(200)
    });
    match f.client.warm() {
        Err(EngineHostError::Timeout { op: "load", .. }) => {}
        other => panic!("{other:?}"),
    }
}

#[test]
fn busy_responses_are_retried() {
    let f = fixture(&[
        ("FAKE_MAX_IN_FLIGHT", "1"),
        ("FAKE_ADVERTISE_IN_FLIGHT", "2"),
        ("FAKE_BUSY", "1"),
        ("FAKE_WINDOW_S", "10"),
        ("FAKE_OVERLAP_S", "4"),
        ("FAKE_WINDOW_DELAY_MS", "60"),
    ]);
    let samples = pcm(30.0);
    let out = f
        .client
        .transcribe_file_samples(&samples, &CancelToken::new(), None)
        .unwrap();
    let ids: Vec<u32> = out.tokens.iter().map(|t| t.id).collect();
    assert_eq!(ids, expected_ids(samples.len()));
}

// ------------------------------------------------------------- cancel

fn submit_slow(
    f: &Fixture,
    cancel: &CancelToken,
) -> sagascript_core::transcription::engine_host::client::WindowTicket {
    let samples = pcm(2.0);
    let file = sagascript_core::transcription::engine_host::pipeline::PcmFile::write(
        &samples,
        Some(f.tmp.path()),
    )
    .unwrap();
    let ticket = f
        .client
        .submit_window(
            &WindowRequest {
                pcm_path: file.path().to_path_buf(),
                offset_samples: 0,
                num_samples: samples.len() as u64,
                sample_rate: 16_000,
                priority: Priority::Batch,
                boost: None,
            },
            cancel,
            Duration::from_secs(1),
        )
        .unwrap()
        .unwrap();
    std::mem::forget(file); // keep the file alive for the host; the tmp dir cleans up
    ticket
}

#[test]
fn cancel_cooperative_stops_host_work() {
    let f = fixture(&[("FAKE_BATCH_DELAY_MS", "10000")]);
    let cancel = CancelToken::new();
    let ticket = submit_slow(&f, &cancel);
    let c2 = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        c2.cancel();
    });
    let t = Instant::now();
    assert!(matches!(
        ticket.wait(&cancel),
        Err(EngineHostError::Cancelled)
    ));
    // 10 s of work was asked for: a cancel that is honoured returns in a fraction of it.
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    wait_until(
        "host in_flight to drop to 0",
        Duration::from_secs(2),
        || f.client.status().map(|s| s.in_flight == 0).unwrap_or(false),
    );
}

#[test]
fn cancel_ignored_by_host_still_returns_cancelled_in_bound() {
    let f = fixture(&[
        ("FAKE_BATCH_DELAY_MS", "10000"),
        ("FAKE_IGNORE_CANCEL", "1"),
    ]);
    let cancel = CancelToken::new();
    let ticket = submit_slow(&f, &cancel);
    cancel.cancel();
    let t = Instant::now();
    assert!(matches!(
        ticket.wait(&cancel),
        Err(EngineHostError::Cancelled)
    ));
    // The host ignores the cancel and works for 10 s; the caller must not wait for it.
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    // The host really did keep working.
    assert_eq!(f.client.status().unwrap().in_flight, 1);
}

// -------------------------------------------------------------- crashes

#[test]
fn crash_mid_request_fails_with_stderr_tail() {
    let f = fixture_with(&[("FAKE_CRASH_ON_WINDOW", "1")], |c| {
        c.max_crash_retries = 0
    });
    match f
        .client
        .transcribe_dictation(&pcm(1.0), &CancelToken::new())
    {
        Err(EngineHostError::Crashed {
            stderr_tail,
            status,
        }) => {
            assert!(
                stderr_tail.contains("crash mid-request"),
                "tail: {stderr_tail}"
            );
            assert!(status.contains('4'), "status: {status}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn crashed_window_is_retried_once_on_a_fresh_host() {
    let marker = tempfile::tempdir().unwrap();
    let marker_path = marker.path().join("once");
    let f = fixture(&[("FAKE_CRASH_ONCE_FILE", marker_path.to_str().unwrap())]);
    let out = f
        .client
        .transcribe_dictation(&pcm(2.0), &CancelToken::new())
        .unwrap();
    assert_eq!(out.tokens.len(), 4);
    assert_eq!(f.client.snapshot().crashes_in_window, 1);
}

#[test]
fn deterministic_crash_is_not_retried_more_than_once() {
    let f = fixture(&[("FAKE_CRASH_ON_WINDOW", "1")]);
    assert!(f
        .client
        .transcribe_dictation(&pcm(1.0), &CancelToken::new())
        .unwrap_err()
        .is_crash());
    // one original attempt + exactly one retry = two crashes
    assert_eq!(f.client.snapshot().crashes_in_window, 2);
}

#[test]
fn restart_backoff_then_failed_until_reset() {
    let f = fixture(&[("FAKE_CRASH_ON_START", "1")]);
    let mut starts = Vec::new();
    for _ in 0..4 {
        let t = Instant::now();
        match f.client.warm() {
            Err(EngineHostError::Crashed { stderr_tail, .. }) => {
                assert!(stderr_tail.contains("crash on start"), "{stderr_tail}")
            }
            other => panic!("{other:?}"),
        }
        starts.push(t.elapsed());
    }
    // backoff 0, 200 ms, 400 ms before attempts 2, 3, 4
    assert!(starts[2] >= Duration::from_millis(150), "{starts:?}");
    assert!(starts[3] >= Duration::from_millis(350), "{starts:?}");
    assert!(matches!(f.client.warm(), Err(EngineHostError::Failed(_))));
    assert!(f.client.snapshot().failed.is_some());
    // Failed is sticky until reset, and fails fast: no new spawn.
    let spawns = f.client.snapshot().spawns;
    assert!(matches!(f.client.warm(), Err(EngineHostError::Failed(_))));
    assert_eq!(
        f.client.snapshot().spawns,
        spawns,
        "a failed client must not start the host again"
    );
    f.client.reset();
    assert!(matches!(
        f.client.warm(),
        Err(EngineHostError::Crashed { .. })
    ));
}

// -------------------------------------------------------------- lifecycle

#[test]
fn idle_unload_then_shutdown() {
    let f = fixture_with(&[], |c| {
        c.idle_unload = Some(Duration::from_millis(250));
        // Wide gap after the unload so the "unloaded but alive" state stays
        // observable on a loaded runner (shutdown idles from the unload ack).
        c.idle_shutdown = Some(Duration::from_millis(1500));
        c.supervisor_tick = Duration::from_millis(50);
    });
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();
    // `snapshot().loaded` leads the host (it flips when the unload is sent, so
    // no request is dispatched to a host about to unload); wait on the host's
    // own state, not the snapshot.
    wait_until("idle unload", Duration::from_secs(3), || {
        f.client.status().is_ok_and(|s| s.model_id.is_none())
    });
    assert!(!f.client.snapshot().loaded);
    assert!(f.client.snapshot().running);
    wait_until("idle shutdown", Duration::from_secs(3), || {
        !f.client.snapshot().running
    });
    wait_until("process exit", Duration::from_secs(2), || !pid_alive(pid));
    // Lazy restart on the next request; the restart is not a crash.
    let out = f
        .client
        .transcribe_dictation(&pcm(1.0), &CancelToken::new())
        .unwrap();
    assert_eq!(out.tokens.len(), 2);
    assert_eq!(f.client.snapshot().crashes_in_window, 0);
}

#[test]
fn snapshot_leads_a_slow_host_unload_and_requests_wait_for_it() {
    let f = fixture_with(&[("FAKE_UNLOAD_DELAY_MS", "400")], |c| {
        c.idle_unload = Some(Duration::from_millis(100));
        c.idle_shutdown = None;
        c.supervisor_tick = Duration::from_millis(20);
    });
    f.client.warm().unwrap();
    wait_until("snapshot reports unloaded", Duration::from_secs(3), || {
        !f.client.snapshot().loaded
    });
    // The host has not acknowledged the unload yet, so it still holds the model.
    assert_eq!(
        f.client.status().unwrap().model_id.as_deref(),
        Some("fake-model")
    );
    wait_until("host unloaded", Duration::from_secs(3), || {
        f.client.status().is_ok_and(|s| s.model_id.is_none())
    });
    // A request after the unload reloads lazily and succeeds.
    let out = f
        .client
        .transcribe_dictation(&pcm(1.0), &CancelToken::new())
        .unwrap();
    assert_eq!(out.tokens.len(), 2);
}

#[test]
fn busy_client_is_not_unloaded_while_a_request_runs() {
    let f = fixture_with(&[("FAKE_BATCH_DELAY_MS", "600")], |c| {
        c.idle_unload = Some(Duration::from_millis(150));
        c.supervisor_tick = Duration::from_millis(30);
    });
    let out = f
        .client
        .transcribe_file_samples(&pcm(3.0), &CancelToken::new(), None)
        .unwrap();
    assert_eq!(out.tokens.len(), 6);
}

#[test]
fn explicit_unload_reloads_lazily() {
    let f = fixture(&[]);
    f.client.warm().unwrap();
    f.client.unload().unwrap();
    assert!(!f.client.snapshot().loaded);
    assert_eq!(f.client.status().unwrap().model_id, None);
    let out = f
        .client
        .transcribe_dictation(&pcm(1.0), &CancelToken::new())
        .unwrap();
    assert_eq!(out.tokens.len(), 2);
}

#[test]
fn explicit_shutdown_exits_process() {
    let f = fixture(&[]);
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();
    f.client.shutdown();
    assert!(!f.client.snapshot().running);
    assert!(!pid_alive(pid));
    assert!(matches!(
        f.client.status(),
        Err(EngineHostError::NotRunning)
    ));
}

#[test]
fn no_orphan_host_after_drop() {
    let f = fixture(&[]);
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();
    assert!(pid_alive(pid));
    drop(f.client);
    assert!(
        !pid_alive(pid),
        "host {pid} still running after client drop"
    );
}

/// Dropping the client while the host still hangs on a timed-out request
/// (its wedge grace still running) ends the host at once: the watcher that
/// waits for the late answer does not keep the client or its host alive.
#[test]
fn no_orphan_host_when_dropped_with_hung_request() {
    let f = fixture_with(&[("FAKE_HANG", "1")], |c| {
        c.timeouts.transcribe_min = Duration::from_millis(200);
        // Far away: the watchdog must not be what ends the host here.
        c.timeouts.wedge_grace = Duration::from_secs(60);
    });
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();
    let r = file_job(&f.client, &pcm(1.0));
    assert!(
        matches!(
            r,
            Err(EngineHostError::Timeout {
                op: "transcribe_window",
                ..
            })
        ),
        "{r:?}"
    );
    assert!(pid_alive(pid), "the hung request is still within its grace");
    let client = f.client;
    let ((), elapsed) = run_bounded(Duration::from_secs(10), move || drop(client));
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    assert!(
        !pid_alive(pid),
        "host {pid} still running after client drop"
    );
}

// --------------------------------------------------- long-audio pipeline

#[test]
fn long_audio_reconstructs_synthetic_stream_exactly() {
    for (seconds, extra) in [
        (47.0, vec![]),
        (47.0, vec![("FAKE_FIRST_SLOW_MS", "250")]),
        (10.0, vec![]),
        (10.3, vec![]),
        (95.5, vec![("FAKE_WINDOW_DELAY_MS", "20")]),
    ] {
        let mut env: Vec<(&str, &str)> = LONG_ENV.to_vec();
        env.extend(extra);
        let f = fixture(&env);
        let samples = pcm(seconds);
        let mut progress = Vec::new();
        let mut cb = |m: usize, t: usize| progress.push((m, t));
        let out = f
            .client
            .transcribe_file_samples(&samples, &CancelToken::new(), Some(&mut cb))
            .unwrap();

        let ids: Vec<u32> = out.tokens.iter().map(|t| t.id).collect();
        assert_eq!(ids, expected_ids(samples.len()), "{seconds}s");
        // Absolute timing survives offsetting and merging.
        for t in &out.tokens {
            assert!(
                (t.start - f64::from(t.id) * 0.5).abs() < 1e-9,
                "token {} at {}",
                t.id,
                t.start
            );
        }
        assert_eq!(out.words.len(), ids.len());
        assert_eq!(out.words[3].word, "t3");
        assert!(out.text.starts_with("t0 t1 t2"));
        assert!((out.audio_s - seconds).abs() < 1e-6);

        // Window plan matches hello (10 s window, 4 s overlap => 6 s step).
        let expected_windows = if seconds <= 10.0 {
            1
        } else {
            ((seconds - 10.0) / 6.0).ceil() as usize + 1
        };
        assert_eq!(out.windows.len(), expected_windows, "{seconds}s");
        assert_eq!(out.windows[0].start_sample, 0);
        assert_eq!(out.windows.last().unwrap().end_sample, samples.len());
        for (i, w) in out.windows.iter().enumerate() {
            assert_eq!(w.index, i);
            assert_eq!((w.preprocess_ms, w.encode_ms, w.decode_ms), (1, 2, 3));
        }

        // Progress is monotonic, complete and ends at 100%.
        assert!(!progress.is_empty());
        assert!(progress.windows(2).all(|p| p[1].0 == p[0].0 + 1));
        assert_eq!(
            *progress.last().unwrap(),
            (expected_windows, expected_windows)
        );
        assert_eq!(
            temp_entries(f.tmp.path()),
            0,
            "temp PCM dir must be removed"
        );
    }
}

#[test]
fn empty_audio_does_not_start_the_host() {
    let f = fixture(&[]);
    let out = f
        .client
        .transcribe_dictation(&[], &CancelToken::new())
        .unwrap();
    assert!(out.text.is_empty() && out.tokens.is_empty());
    assert!(!f.client.snapshot().running);
}

#[test]
fn dictation_within_max_window_is_a_single_interactive_window() {
    let log = tempfile::tempdir().unwrap();
    let log_path = log.path().join("ops.log");
    let f = fixture(&[("FAKE_LOG", log_path.to_str().unwrap())]);
    let samples = pcm(5.0);
    let out = f
        .client
        .transcribe_dictation(&samples, &CancelToken::new())
        .unwrap();
    assert_eq!(out.windows.len(), 1);
    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(samples.len())
    );
    let ops = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(
        ops.lines()
            .filter(|l| l.starts_with("transcribe_window"))
            .count(),
        1
    );
}

#[test]
fn dictation_longer_than_max_window_uses_the_windowed_path() {
    let f = fixture(&LONG_ENV);
    let samples = pcm(25.0);
    let out = f
        .client
        .transcribe_dictation(&samples, &CancelToken::new())
        .unwrap();
    assert!(out.windows.len() > 1);
    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(samples.len())
    );
}

#[test]
fn dictation_is_not_queued_behind_a_running_file_job() {
    let f = fixture(&[
        ("FAKE_WINDOW_S", "10"),
        ("FAKE_OVERLAP_S", "4"),
        ("FAKE_BATCH_DELAY_MS", "300"),
    ]);
    f.client.warm().unwrap();
    let job_done = Arc::new(AtomicBool::new(false));
    let job = {
        let client = f.client.clone();
        let done = job_done.clone();
        std::thread::spawn(move || {
            let samples = pcm(47.0);
            let out = client
                .transcribe_file_samples(&samples, &CancelToken::new(), None)
                .unwrap();
            done.store(true, Ordering::SeqCst);
            (out, samples.len())
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    let t = Instant::now();
    let d = f
        .client
        .transcribe_dictation(&pcm(3.0), &CancelToken::new())
        .unwrap();
    let latency = t.elapsed();
    assert_eq!(d.tokens.len(), 6);
    // No absolute latency bound: the dictation overtook the file job exactly when
    // the job is still running once it has been answered (8 windows x 300 ms / 2).
    assert!(
        !job_done.load(Ordering::SeqCst),
        "dictation took {latency:?}, but the file job finished first (8 windows x 300 ms / 2)"
    );
    let (out, n) = job.join().unwrap();
    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(n)
    );
}

#[test]
fn cancel_during_long_job_returns_cancelled_and_cleans_up() {
    let mut env = LONG_ENV.to_vec();
    env.push(("FAKE_WINDOW_DELAY_MS", "80"));
    let f = fixture(&env);
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let mut merged_at_cancel = 0;
    let mut cb = |m: usize, _t: usize| {
        merged_at_cancel = m;
        if m == 2 {
            c2.cancel();
        }
    };
    let t = Instant::now();
    let r = f
        .client
        .transcribe_file_samples(&pcm(95.0), &cancel, Some(&mut cb));
    assert!(matches!(r, Err(EngineHostError::Cancelled)), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(2));
    assert_eq!(merged_at_cancel, 2, "no windows merged after cancel");
    assert_eq!(temp_entries(f.tmp.path()), 0);
    wait_until("host idle after cancel", Duration::from_secs(2), || {
        f.client.status().map(|s| s.in_flight == 0).unwrap_or(false)
    });
}

#[test]
fn pre_cancelled_job_never_touches_the_host() {
    let f = fixture(&[]);
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        f.client.transcribe_file_samples(&pcm(1.0), &cancel, None),
        Err(EngineHostError::Cancelled)
    ));
    assert!(!f.client.snapshot().running);
    assert_eq!(temp_entries(f.tmp.path()), 0);
}

#[test]
fn temp_pcm_is_removed_after_error() {
    let f = fixture_with(&[("FAKE_CRASH_ON_WINDOW", "1")], |c| {
        c.max_crash_retries = 0
    });
    assert!(f
        .client
        .transcribe_file_samples(&pcm(2.0), &CancelToken::new(), None)
        .is_err());
    assert_eq!(temp_entries(f.tmp.path()), 0);
}

#[cfg(unix)]
#[test]
fn temp_pcm_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let pcm_file = sagascript_core::transcription::engine_host::pipeline::PcmFile::write(
        &pcm(1.0),
        Some(tmp.path()),
    )
    .unwrap();
    let mode = std::fs::metadata(pcm_file.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let dir_mode = std::fs::metadata(pcm_file.dir())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(
        std::fs::metadata(pcm_file.path()).unwrap().len(),
        16_000 * 4
    );
}

#[test]
fn crash_mid_long_job_resubmits_and_still_reconstructs() {
    let marker = tempfile::tempdir().unwrap();
    let marker_path = marker.path().join("once");
    let mut env = LONG_ENV.to_vec();
    env.push(("FAKE_CRASH_ONCE_FILE", marker_path.to_str().unwrap()));
    let f = fixture(&env);
    let samples = pcm(47.0);
    let out = f
        .client
        .transcribe_file_samples(&samples, &CancelToken::new(), None)
        .unwrap();
    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(samples.len())
    );
    assert_eq!(f.client.snapshot().crashes_in_window, 1);
}

// ------------------------------------------------ review fixes (2026-09)

use sagascript_core::testing::{run_idle_check_now, set_engine_test_hook};
use std::sync::mpsc;
use std::sync::Mutex;

fn ops_of(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|l| l.split(' ').next().unwrap().to_string())
        .collect()
}

/// Finding 1: `hello` advertises 30 s but the loaded model only takes 15 s.
#[test]
fn load_window_bounds_the_effective_capabilities() {
    let env = [
        ("FAKE_WINDOW_S", "30"),
        ("FAKE_LOAD_WINDOW_S", "15"),
        ("FAKE_OVERLAP_S", "4"),
    ];
    let f = fixture(&env);
    let caps = f.client.warm().unwrap();
    assert!((caps.max_window_s - 15.0).abs() < 1e-9, "{caps:?}");
    assert!(caps.preferred_window_s <= 15.0, "{caps:?}");
    assert_eq!(f.client.capabilities().unwrap().max_window_s, 15.0);

    for seconds in [20.0, 29.0, 40.0] {
        let samples = pcm(seconds);
        let out = f
            .client
            .transcribe_file_samples(&samples, &CancelToken::new(), None)
            .unwrap();
        assert!(out.windows.len() >= 2, "{seconds}s: {}", out.windows.len());
        assert!(out
            .windows
            .iter()
            .all(|w| w.end_sample - w.start_sample <= 15 * SR));
        assert_eq!(
            out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
            expected_ids(samples.len()),
            "{seconds}s"
        );
    }
    // Dictation takes the same path.
    let out = f
        .client
        .transcribe_dictation(&pcm(20.0), &CancelToken::new())
        .unwrap();
    assert_eq!(out.windows.len(), 2);
}

#[test]
fn effective_window_survives_restart_and_reload() {
    let env = [
        ("FAKE_WINDOW_S", "30"),
        ("FAKE_LOAD_WINDOW_S", "15"),
        ("FAKE_OVERLAP_S", "4"),
    ];
    let f = fixture(&env);
    f.client.warm().unwrap();
    f.client.unload().unwrap();
    assert!(f.client.warm().unwrap().max_window_s <= 15.0);
    f.client.shutdown();
    assert!(f.client.warm().unwrap().max_window_s <= 15.0);
    let out = f
        .client
        .transcribe_file_samples(&pcm(20.0), &CancelToken::new(), None)
        .unwrap();
    assert_eq!(out.windows.len(), 2);
}

/// Finding 2: with 3 host slots, batch work may use 2 so dictation starts at once.
#[test]
fn interactive_request_gets_a_reserved_host_slot() {
    let log = tempfile::tempdir().unwrap();
    let log_path = log.path().join("ops.log");
    let f = fixture(&[
        ("FAKE_WINDOW_S", "10"),
        ("FAKE_OVERLAP_S", "4"),
        ("FAKE_MAX_IN_FLIGHT", "3"),
        ("FAKE_BATCH_DELAY_MS", "1000"),
        ("FAKE_LOG", log_path.to_str().unwrap()),
    ]);
    f.client.warm().unwrap();
    let job = {
        let client = f.client.clone();
        std::thread::spawn(move || {
            // 17 s with 10 s windows and a 4 s overlap: three batch windows,
            // so a third slot given to batch work would start all of them.
            client
                .transcribe_file_samples(&pcm(17.0), &CancelToken::new(), None)
                .map(|o| o.tokens.len())
        })
    };
    // Wait until the batch lane is full.
    wait_until("batch lane full", Duration::from_secs(5), || {
        ops_of(&log_path)
            .iter()
            .filter(|o| *o == "transcribe_window")
            .count()
            >= 2
    });
    std::thread::sleep(Duration::from_millis(100));
    let batch_started = ops_of(&log_path)
        .iter()
        .filter(|o| *o == "transcribe_window")
        .count();
    assert_eq!(batch_started, 2, "batch must leave one slot free");
    let t = Instant::now();
    let d = f
        .client
        .transcribe_dictation(&pcm(3.0), &CancelToken::new())
        .unwrap();
    let latency = t.elapsed();
    assert_eq!(d.tokens.len(), 6);
    assert!(
        latency < Duration::from_millis(700),
        "dictation waited for a batch window: {latency:?}"
    );
    assert!(!job.is_finished());
    job.join().unwrap().unwrap();
}

/// A host with a single slot cannot reserve one for dictation, but dictation is
/// still sent right after the running window and before any further batch window.
#[test]
fn single_slot_host_sends_dictation_before_next_batch_window() {
    let log = tempfile::tempdir().unwrap();
    let log_path = log.path().join("ops.log");
    let f = fixture(&[
        ("FAKE_WINDOW_S", "10"),
        ("FAKE_OVERLAP_S", "4"),
        ("FAKE_MAX_IN_FLIGHT", "1"),
        ("FAKE_BATCH_DELAY_MS", "1500"),
        ("FAKE_LOG", log_path.to_str().unwrap()),
    ]);
    f.client.warm().unwrap();
    let job = {
        let client = f.client.clone();
        std::thread::spawn(move || {
            // 12 s with 10 s windows and a 4 s overlap: two batch windows.
            client
                .transcribe_file_samples(&pcm(12.0), &CancelToken::new(), None)
                .map(|o| o.tokens.len())
        })
    };
    let windows = |p: &Path| {
        ops_of(p)
            .iter()
            .filter(|o| *o == "transcribe_window")
            .count()
    };
    wait_until("first batch window running", Duration::from_secs(5), || {
        windows(&log_path) >= 1
    });
    let started = Instant::now();
    let d = f
        .client
        .transcribe_dictation(&pcm(3.0), &CancelToken::new())
        .unwrap();
    assert_eq!(d.tokens.len(), 6);
    // Dictation waits for the running window (~1.5 s) only. If a further batch
    // window (another 1.5 s) were sent first this would take about 3 s. Two
    // windows are enough to prove the order; the delay keeps loaded-runner headroom.
    let waited = started.elapsed();
    assert!(
        waited < Duration::from_millis(2200),
        "dictation waited behind another batch window: {waited:?}"
    );
    assert!(!job.is_finished());
    job.join().unwrap().unwrap();
}

/// Finding 3: the idle supervisor must not unload between readiness and dispatch.
#[test]
fn idle_unload_cannot_race_with_a_batch_request() {
    let log = tempfile::tempdir().unwrap();
    let log_path = log.path().join("ops.log");
    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let reached_tx = Mutex::new(reached_tx);
    let f = fixture_with(&[("FAKE_LOG", log_path.to_str().unwrap())], |cfg| {
        cfg.idle_unload = Some(Duration::ZERO);
        cfg.supervisor_tick = Duration::from_secs(3600);
        set_engine_test_hook(cfg, move |point| {
            if point == "after_ready" {
                let _ = reached_tx.lock().unwrap().send(());
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            }
        });
    });
    f.client.warm().unwrap();
    let t = {
        let client = f.client.clone();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let pcm_path = dir.path().join("a.f32le");
            let bytes: Vec<u8> = (0..8000u32)
                .flat_map(|i| (i as f32).to_le_bytes())
                .collect();
            std::fs::write(&pcm_path, bytes).unwrap();
            let req = WindowRequest {
                pcm_path,
                offset_samples: 0,
                num_samples: 8000,
                sample_rate: 16000,
                priority: Priority::Batch,
                boost: None,
            };
            let ticket = client
                .submit_window(&req, &CancelToken::new(), Duration::from_secs(2))?
                .expect("slot");
            ticket.wait(&CancelToken::new())
        })
    };
    reached_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    run_idle_check_now(&f.client);
    release_tx.send(()).unwrap();
    let out = t.join().unwrap().unwrap();
    assert_eq!(out.tokens.len(), 1);
    assert!(
        !ops_of(&log_path).iter().any(|o| o == "unload"),
        "supervisor unloaded under an in-progress request: {:?}",
        ops_of(&log_path)
    );
}

/// Finding 3 (defense in depth): a `not_loaded` answer reloads and resends once.
#[test]
fn not_loaded_response_is_retried_once_after_reload() {
    let log = tempfile::tempdir().unwrap();
    let log_path = log.path().join("ops.log");
    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let reached_tx = Mutex::new(reached_tx);
    let f = fixture_with(&[("FAKE_LOG", log_path.to_str().unwrap())], |cfg| {
        set_engine_test_hook(cfg, move |point| {
            if point == "after_ready" {
                let _ = reached_tx.lock().unwrap().send(());
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            }
        });
    });
    f.client.warm().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pcm_path = dir.path().join("a.f32le");
    let bytes: Vec<u8> = (0..8000u32)
        .flat_map(|i| (i as f32).to_le_bytes())
        .collect();
    std::fs::write(&pcm_path, bytes).unwrap();
    let t = {
        let client = f.client.clone();
        let pcm_path = pcm_path.clone();
        std::thread::spawn(move || {
            let req = WindowRequest {
                pcm_path,
                offset_samples: 0,
                num_samples: 8000,
                sample_rate: 16000,
                priority: Priority::Interactive,
                boost: None,
            };
            let ticket = client
                .submit_window(&req, &CancelToken::new(), Duration::from_secs(2))?
                .expect("slot");
            ticket.wait(&CancelToken::new())
        })
    };
    reached_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    f.client.unload().unwrap();
    release_tx.send(()).unwrap();
    let out = t.join().unwrap().unwrap();
    assert_eq!(out.tokens.len(), 1);
    let loads = ops_of(&log_path).iter().filter(|o| *o == "load").count();
    assert_eq!(loads, 2, "{:?}", ops_of(&log_path));
}

/// Finding 4: cancelling while the model loads returns promptly and keeps the host.
///
/// "Promptly" means without waiting for the load: the fake load takes 4.5 s
/// (under the fixture's 5 s load timeout) and the cancel must return within
/// 2.5 s of being requested, which a run that waited for the load (4.1 s more)
/// cannot meet. A tighter absolute bound
/// (it was 250 ms) failed on loaded Windows runners, where the cancelling
/// thread itself was scheduled 0.6-1.6 s late.
#[test]
fn cancel_during_slow_load_returns_promptly_without_killing_the_host() {
    let log = tempfile::tempdir().unwrap();
    let log_path = log.path().join("ops.log");
    let f = fixture(&[
        ("FAKE_LOAD_DELAY_MS", "4500"),
        ("FAKE_LOG", log_path.to_str().unwrap()),
    ]);
    let cancel = CancelToken::new();
    let canceller = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            cancel.cancel();
            Instant::now()
        })
    };
    let r = f.client.warm_with_cancel(&cancel);
    let returned = Instant::now();
    let cancelled_at = canceller.join().unwrap();
    assert!(matches!(r, Err(EngineHostError::Cancelled)), "{r:?}");
    assert!(
        returned.saturating_duration_since(cancelled_at) < Duration::from_millis(2500),
        "cancel took {:?}",
        returned.saturating_duration_since(cancelled_at)
    );
    let pid = f.client.snapshot().pid.expect("host must stay alive");
    assert!(pid_alive(pid));
    // The in-progress load completes and is reused by the next caller.
    f.client.warm().unwrap();
    assert_eq!(f.client.snapshot().pid, Some(pid));
    let loads = ops_of(&log_path).iter().filter(|o| *o == "load").count();
    assert_eq!(loads, 1, "{:?}", ops_of(&log_path));
}

/// Finding 6: a newline-less flood is bounded; the host is killed.
#[test]
fn newline_less_flood_kills_the_host_and_fails_in_flight_requests() {
    let f = fixture(&[("FAKE_FLOOD", "1")]);
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();
    let t = Instant::now();
    let r = f
        .client
        .transcribe_dictation(&pcm(2.0), &CancelToken::new());
    assert!(
        matches!(&r, Err(EngineHostError::Protocol(m)) if m.contains("16 MiB")),
        "{r:?}"
    );
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    wait_until("host killed", Duration::from_secs(3), || !pid_alive(pid));
}

// ------------------------------------------------- recovery (#366)

use sagascript_core::transcription::engine_host::pipeline::{
    sweep_stale_pcm_dirs, sweep_stale_pcm_dirs_in_background, PcmFile,
};
use sagascript_core::transcription::engine_host::BoostSpec;
use std::path::PathBuf;

/// Run `job` on its own thread and fail the test (instead of hanging it) when
/// it has not finished within `limit`. Returns the result and how long it took.
fn run_bounded<T: Send + 'static>(
    limit: Duration,
    job: impl FnOnce() -> T + Send + 'static,
) -> (T, Duration) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        let out = job();
        let _ = tx.send((out, started.elapsed()));
    });
    rx.recv_timeout(limit)
        .unwrap_or_else(|_| panic!("still blocked after {limit:?}"))
}

/// (a) Repeated start failures mark the host failed for a cooldown only: the
/// first request after it gets one fresh attempt (a failed attempt re-opens the
/// cooldown), so a host that is healthy again works without an app restart.
#[test]
fn failed_host_gets_a_fresh_attempt_after_the_cooldown() {
    let marker = tempfile::tempdir().unwrap();
    let crash = marker.path().join("crash");
    std::fs::write(&crash, b"crash").unwrap();
    // Long enough that two back-to-back calls never straddle it on a loaded runner.
    let cooldown = Duration::from_secs(1);
    let f = fixture_with(
        &[("FAKE_CRASH_ON_START_FILE", crash.to_str().unwrap())],
        |c| {
            c.failed_cooldown = cooldown;
            c.restart_backoff = QUICK_BACKOFF.to_vec();
        },
    );
    for _ in 0..4 {
        let r = f.client.warm();
        assert!(matches!(r, Err(EngineHostError::Crashed { .. })), "{r:?}");
    }
    assert!(matches!(f.client.warm(), Err(EngineHostError::Failed(_))));
    let opened = Instant::now();
    assert_eq!(f.client.snapshot().spawns, 4);

    // Within the cooldown: fail fast without spawning anything.
    assert!(matches!(f.client.warm(), Err(EngineHostError::Failed(_))));
    assert_eq!(f.client.snapshot().spawns, 4);

    // After it: exactly one attempt, which fails here and re-opens the cooldown.
    std::thread::sleep(cooldown.saturating_sub(opened.elapsed()) + Duration::from_millis(50));
    let r = f.client.warm();
    assert!(matches!(r, Err(EngineHostError::Crashed { .. })), "{r:?}");
    assert_eq!(f.client.snapshot().spawns, 5);
    match f.client.warm() {
        Err(EngineHostError::Failed(m)) => assert!(m.contains("next attempt in"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(f.client.snapshot().spawns, 5);

    // The host is healthy again: the next attempt after the cooldown succeeds.
    std::fs::remove_file(&crash).unwrap();
    wait_until(
        "recovery after the cooldown",
        Duration::from_secs(5),
        || f.client.warm().is_ok(),
    );
    let snap = f.client.snapshot();
    assert!(snap.failed.is_none(), "{:?}", snap.failed);
    assert_eq!(snap.crashes_in_window, 0);
    assert_eq!(snap.spawns, 6);
    let out = f
        .client
        .transcribe_dictation(&pcm(1.0), &CancelToken::new())
        .unwrap();
    assert_eq!(out.tokens.len(), 2);
}

/// The fresh start after the cooldown counts as a recovery only once the
/// model has loaded: a host that starts but crashes on `load` re-opens the
/// cooldown instead of earning a new crash budget (4 more spawn/crash rounds).
#[test]
fn failed_cooldown_recovers_only_after_a_successful_load() {
    let marker = tempfile::tempdir().unwrap();
    let crash = marker.path().join("crash");
    std::fs::write(&crash, b"crash").unwrap();
    let cooldown = Duration::from_secs(1);
    let f = fixture_with(
        &[("FAKE_CRASH_ON_LOAD_FILE", crash.to_str().unwrap())],
        |c| {
            c.failed_cooldown = cooldown;
            c.restart_backoff = QUICK_BACKOFF.to_vec();
        },
    );
    for _ in 0..4 {
        let r = f.client.warm();
        assert!(matches!(r, Err(EngineHostError::Crashed { .. })), "{r:?}");
    }
    assert!(matches!(f.client.warm(), Err(EngineHostError::Failed(_))));
    let opened = Instant::now();
    assert_eq!(f.client.snapshot().spawns, 4);

    // After the cooldown: one start whose handshake succeeds but whose load crashes.
    std::thread::sleep(cooldown.saturating_sub(opened.elapsed()) + Duration::from_millis(50));
    let r = f.client.warm();
    assert!(matches!(r, Err(EngineHostError::Crashed { .. })), "{r:?}");
    assert_eq!(f.client.snapshot().spawns, 5);
    // That re-opened the cooldown: failed again, without another spawn.
    match f.client.warm() {
        Err(EngineHostError::Failed(m)) => {
            assert!(m.contains("load after the cooldown failed"), "{m}")
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(f.client.snapshot().spawns, 5);

    // Healthy again: the next attempt after the cooldown loads and recovers.
    std::fs::remove_file(&crash).unwrap();
    wait_until(
        "recovery after the cooldown",
        Duration::from_secs(5),
        || f.client.warm().is_ok(),
    );
    let snap = f.client.snapshot();
    assert!(snap.failed.is_none(), "{:?}", snap.failed);
    assert_eq!(snap.crashes_in_window, 0);
    assert_eq!(snap.spawns, 6);
}

/// A half-open start whose host survives but cannot load the model (here the
/// load is refused) re-opens the cooldown, and the cooldown is enforced: that
/// host is retired, so the next request fails fast instead of sending `load`
/// to it again (and pushing the cooldown out on every request).
#[test]
fn failed_probe_load_on_a_live_host_enforces_the_new_cooldown() {
    let marker = tempfile::tempdir().unwrap();
    let crash = marker.path().join("crash");
    std::fs::write(&crash, b"crash").unwrap();
    let log = marker.path().join("ops.log");
    let cooldown = Duration::from_secs(1);
    let f = fixture_with(
        &[
            ("FAKE_CRASH_ON_START_FILE", crash.to_str().unwrap()),
            ("FAKE_LOG", log.to_str().unwrap()),
        ],
        |c| {
            c.failed_cooldown = cooldown;
            c.restart_backoff = QUICK_BACKOFF.to_vec();
            c.load.model_dir = "/models/missing".into();
        },
    );
    for _ in 0..4 {
        let r = f.client.warm();
        assert!(matches!(r, Err(EngineHostError::Crashed { .. })), "{r:?}");
    }
    assert!(matches!(f.client.warm(), Err(EngineHostError::Failed(_))));
    let opened = Instant::now();
    std::fs::remove_file(&crash).unwrap();

    // After the cooldown: one start, whose handshake succeeds and whose load is refused.
    std::thread::sleep(cooldown.saturating_sub(opened.elapsed()) + Duration::from_millis(50));
    let r = f.client.warm();
    assert!(
        matches!(
            r,
            Err(EngineHostError::Remote {
                code: ErrorCode::ModelMissing,
                ..
            })
        ),
        "{r:?}"
    );
    let loads = || ops_of(&log).iter().filter(|o| *o == "load").count();
    assert_eq!(loads(), 1);
    let snap = f.client.snapshot();
    assert_eq!(snap.spawns, 5);
    assert!(!snap.running, "the probe host that cannot load is retired");

    // Within the new cooldown: fail fast, no new host, no second `load`.
    match f.client.warm() {
        Err(EngineHostError::Failed(m)) => {
            assert!(m.contains("load after the cooldown failed"), "{m}")
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(loads(), 1, "{:?}", ops_of(&log));
    let snap = f.client.snapshot();
    assert_eq!(snap.spawns, 5);
    assert!(snap.failed.is_some());
}

/// (b) A file window that ignores cancel keeps its host slot while the host
/// still answers `ping` (a Core ML prediction cannot be interrupted). Within
/// the request timeout plus the wedge grace the client kills that host, and the
/// next window succeeds on a fresh one. (A dictation window's host is killed
/// at its timeout, without the grace.)
#[test]
fn host_wedged_on_a_timed_out_window_is_restarted_and_the_next_window_succeeds() {
    let marker = tempfile::tempdir().unwrap();
    let wedge = marker.path().join("wedge");
    let timeout = Duration::from_millis(300);
    let grace = Duration::from_millis(300);
    let f = fixture_with(
        &[
            ("FAKE_WEDGE_ONCE_FILE", wedge.to_str().unwrap()),
            ("FAKE_MAX_IN_FLIGHT", "1"),
        ],
        |c| {
            c.timeouts.transcribe_min = timeout;
            c.timeouts.wedge_grace = grace;
        },
    );
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();
    let samples = pcm(1.0);
    let pcm_file = PcmFile::write(&samples, Some(f.tmp.path())).unwrap();
    let cancel = CancelToken::new();
    let started = Instant::now();
    let ticket = f
        .client
        .submit_window(
            &WindowRequest {
                pcm_path: pcm_file.path().to_path_buf(),
                offset_samples: 0,
                num_samples: samples.len() as u64,
                sample_rate: 16_000,
                priority: Priority::Batch,
                boost: None,
            },
            &cancel,
            Duration::from_secs(1),
        )
        .unwrap()
        .unwrap();
    wait_until("window wedged in the host", Duration::from_secs(2), || {
        f.client.status().is_ok_and(|s| s.in_flight == 1)
    });
    f.client.ping().expect("a wedged host still answers ping");

    let r = ticket.wait(&cancel);
    assert!(
        matches!(
            r,
            Err(EngineHostError::Timeout {
                op: "transcribe_window",
                ..
            })
        ),
        "{r:?}"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < timeout + grace + Duration::from_millis(1500),
        "{elapsed:?}"
    );
    wait_until("wedged host killed", Duration::from_secs(2), || {
        !pid_alive(pid)
    });

    let out = f
        .client
        .transcribe_dictation(&pcm(2.0), &CancelToken::new())
        .unwrap();
    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(2 * SR)
    );
    let snap = f.client.snapshot();
    assert_ne!(snap.pid, Some(pid));
    assert_eq!(snap.spawns, 2);
    assert_eq!(
        snap.crashes_in_window, 1,
        "the wedge counts against the budget"
    );
}

/// #397: a healthy host can spend longer than the window timeout in one
/// uninterruptible call (the Neural Engine recompiling the encoder took
/// 11.5-16.7 s). The caller gets its timeout at once, not after the wedge
/// grace; the host answers the cancelled window late but within the grace, so
/// it is not killed, no crash is counted and later requests keep using it
/// (killing it would throw the compile away and the next dictation would pay
/// for it again).
#[test]
fn slow_uninterruptible_window_times_out_promptly_and_keeps_the_host() {
    let timeout = Duration::from_millis(300);
    // Longer than the 5 s grace used before #397 was addressed. This one stays at
    // real wall time: it is the behavioural proof that the default grace, not a
    // shorter hardcoded one, decides when an uninterruptible window is a wedge.
    let stall = Duration::from_secs(6);
    let stall_ms = stall.as_millis().to_string();
    let f = fixture_with(
        &[("FAKE_FIRST_UNINTERRUPTIBLE_MS", stall_ms.as_str())],
        |c| {
            c.timeouts.transcribe_min = timeout;
            c.timeouts.wedge_grace = Timeouts::default().wedge_grace;
        },
    );
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();

    let started = Instant::now();
    let r = file_job(&f.client, &pcm(1.0));
    let elapsed = started.elapsed();
    assert!(
        matches!(
            r,
            Err(EngineHostError::Timeout {
                op: "transcribe_window",
                ..
            })
        ),
        "{r:?}"
    );
    assert!(
        elapsed < timeout + Duration::from_secs(1),
        "the caller waited for the wedge grace: {elapsed:?}"
    );

    // The host is busy, not broken: the next dictation runs on it meanwhile.
    let out = f
        .client
        .transcribe_dictation(&pcm(1.0), &CancelToken::new())
        .unwrap();
    assert_eq!(out.tokens.len(), 2);
    assert_eq!(f.client.snapshot().pid, Some(pid));

    // The stalled window ends and answers its cancel within the grace.
    wait_until(
        "late answer to the timed-out window",
        stall + Duration::from_secs(5),
        || f.client.status().is_ok_and(|s| s.in_flight == 0),
    );
    assert!(started.elapsed() >= stall, "{:?}", started.elapsed());
    assert!(pid_alive(pid), "a host that answered late was killed");
    let snap = f.client.snapshot();
    assert_eq!(snap.pid, Some(pid));
    assert_eq!(snap.crashes_in_window, 0);
    assert_eq!(snap.spawns, 1);
    let out = f
        .client
        .transcribe_dictation(&pcm(2.0), &CancelToken::new())
        .unwrap();
    assert_eq!(out.tokens.len(), 4);
    assert_eq!(f.client.snapshot().pid, Some(pid));
}

// ------------------------------- stalled dictation window: restart and retry

/// A dictation window gets this long; a file window 5 s, and the wedge grace is
/// far away, so only the interactive restart can end a stalled host quickly.
const STALL: Duration = Duration::from_millis(400);

fn stall_fixture(env: &[(&str, &str)], tweak: impl FnOnce(&mut EngineHostConfig)) -> Fixture {
    fixture_with(env, |c| {
        c.timeouts.interactive_min = STALL;
        c.timeouts.transcribe_min = Duration::from_secs(5);
        c.timeouts.wedge_grace = Duration::from_secs(30);
        tweak(c);
    })
}

fn window_requests(log: &Path) -> usize {
    ops_of(log)
        .iter()
        .filter(|op| op.as_str() == "transcribe_window")
        .count()
}

/// (a) The first window of a dictation never finishes on the first host (a
/// stalled Neural Engine program). After the interactive timeout, not the
/// 45 s one, the client kills that host, starts another, reloads the model
/// and resubmits the in-flight windows: the dictation returns its full text.
#[test]
fn stalled_dictation_window_restarts_the_host_and_returns_the_full_text() {
    let scratch = tempfile::tempdir().unwrap();
    let wedge = scratch.path().join("wedge");
    let log = scratch.path().join("log");
    let mut env = LONG_ENV.to_vec();
    env.extend([
        ("FAKE_WEDGE_ONCE_FILE", wedge.to_str().unwrap()),
        ("FAKE_MAX_IN_FLIGHT", "3"),
        ("FAKE_LOG", log.to_str().unwrap()),
    ]);
    let f = stall_fixture(&env, |_| {});
    f.client.warm().unwrap();
    let first_pid = f.client.snapshot().pid.unwrap();

    let started = Instant::now();
    let out = f
        .client
        .transcribe_dictation(&pcm(25.0), &CancelToken::new())
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(25 * SR),
        "the dictation lost or duplicated text"
    );
    assert!(elapsed >= STALL, "{elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(3),
        "the dictation waited for more than the interactive timeout and a restart: {elapsed:?}"
    );
    assert!(!pid_alive(first_pid), "the stalled host was left running");
    let snap = f.client.snapshot();
    assert!(snap.running && snap.loaded, "{snap:?}");
    assert_ne!(snap.pid, Some(first_pid));
    assert_eq!(snap.spawns, 2);
    assert_eq!(snap.loads, 2, "the model is reloaded on the new host");
    assert_eq!(snap.crashes_in_window, 1, "the stall counts as one crash");
    assert!(
        window_requests(&log) > out.windows.len(),
        "the in-flight windows were not resubmitted"
    );
}

/// A dictation window whose answer arrived in time but is only waited on
/// after its deadline (the pipeline waits on its windows in order, so a slow
/// first window delays the others' waits) is a success: the queued answer is
/// taken, and the healthy host is not killed and counts no crash.
#[test]
fn a_queued_answer_past_the_deadline_is_taken_and_the_host_kept() {
    let f = stall_fixture(&LONG_ENV, |_| {});
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();
    let samples = pcm(0.5);
    let pcm_file = PcmFile::write(&samples, Some(f.tmp.path())).unwrap();
    let req = WindowRequest {
        pcm_path: pcm_file.path().to_path_buf(),
        offset_samples: 0,
        num_samples: samples.len() as u64,
        sample_rate: 16_000,
        priority: Priority::Interactive,
        boost: None,
    };
    let ticket = f
        .client
        .submit_window(&req, &CancelToken::new(), Duration::from_secs(1))
        .unwrap()
        .expect("slot");
    // The fake host answers within milliseconds; the wait starts well after
    // the interactive deadline.
    std::thread::sleep(STALL * 3);

    ticket.wait(&CancelToken::new()).expect("the queued answer");

    let snap = f.client.snapshot();
    assert_eq!(snap.pid, Some(pid), "the healthy host was killed");
    assert!(pid_alive(pid));
    assert_eq!(snap.crashes_in_window, 0, "{snap:?}");
    assert_eq!(snap.spawns, 1);
}

/// (b) The retry budget is `max_crash_retries`, as for a crash: a host that
/// stalls on every attempt ends in the `Timeout`, after one restart per retry.
#[test]
fn dictation_that_keeps_stalling_ends_in_the_timeout_after_its_retries() {
    for retries in [0u32, 1] {
        let f = stall_fixture(&[("FAKE_HANG", "1")], |c| c.max_crash_retries = retries);
        f.client.warm().unwrap();
        let first_pid = f.client.snapshot().pid.unwrap();

        let started = Instant::now();
        let r = f
            .client
            .transcribe_dictation(&pcm(1.0), &CancelToken::new());
        let elapsed = started.elapsed();

        match &r {
            Err(EngineHostError::Timeout {
                op: "transcribe_window",
                after,
            }) => assert_eq!(*after, STALL, "retries {retries}"),
            other => panic!("retries {retries}: expected the timeout, got {other:?}"),
        }
        let attempts = retries + 1;
        assert!(
            elapsed >= STALL * attempts,
            "retries {retries}: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "retries {retries}: {elapsed:?}"
        );
        let snap = f.client.snapshot();
        assert_eq!(snap.spawns, u64::from(attempts), "retries {retries}");
        assert_eq!(
            snap.crashes_in_window, attempts as usize,
            "retries {retries}"
        );
        assert!(!pid_alive(first_pid));
        assert!(
            !snap.running,
            "retries {retries}: a stalled host was left running"
        );
    }
}

/// (c) A file job keeps its own timeout and wedge grace: it is not governed
/// by the (here much shorter) interactive timeout, the host is not restarted
/// when the window times out, and nothing is resubmitted. After the grace
/// the watcher still kills a host that never answers.
#[test]
fn file_job_window_timeout_does_not_restart_the_host() {
    let file_timeout = Duration::from_millis(800);
    let grace = Duration::from_millis(1500);
    let f = stall_fixture(&[("FAKE_HANG", "1")], |c| {
        c.timeouts.interactive_min = Duration::from_millis(100);
        c.timeouts.transcribe_min = file_timeout;
        c.timeouts.wedge_grace = grace;
    });
    f.client.warm().unwrap();
    let pid = f.client.snapshot().pid.unwrap();

    let started = Instant::now();
    let r = file_job(&f.client, &pcm(1.0));
    let elapsed = started.elapsed();
    match &r {
        Err(EngineHostError::Timeout {
            op: "transcribe_window",
            after,
        }) => assert_eq!(*after, file_timeout),
        other => panic!("expected the timeout, got {other:?}"),
    }
    assert!(elapsed >= file_timeout, "{elapsed:?}");
    assert!(elapsed < file_timeout + grace, "{elapsed:?}");
    assert!(pid_alive(pid), "the host was killed before the wedge grace");
    let snap = f.client.snapshot();
    assert_eq!((snap.spawns, snap.crashes_in_window), (1, 0), "{snap:?}");

    // Unchanged: a host that never answers is killed once the grace is over.
    wait_until("hung host killed", grace + Duration::from_secs(2), || {
        !pid_alive(pid)
    });
    let snap = f.client.snapshot();
    assert_eq!((snap.spawns, snap.crashes_in_window), (1, 1), "{snap:?}");
}

/// The host is shared: a file job's windows in flight on the host that a
/// dictation stall kills fail as crashed and take the file job's normal
/// crash-resubmit path. The file job finishes with its full text.
#[test]
fn dictation_stall_restart_resubmits_a_concurrent_file_job_through_its_crash_path() {
    let scratch = tempfile::tempdir().unwrap();
    let wedge = scratch.path().join("wedge");
    let log = scratch.path().join("log");
    let mut env = LONG_ENV.to_vec();
    env.extend([
        ("FAKE_WEDGE_INTERACTIVE_ONCE_FILE", wedge.to_str().unwrap()),
        ("FAKE_MAX_IN_FLIGHT", "3"),
        ("FAKE_BATCH_DELAY_MS", "1500"),
        ("FAKE_LOG", log.to_str().unwrap()),
    ]);
    let f = stall_fixture(&env, |_| {});
    f.client.warm().unwrap();
    let first_pid = f.client.snapshot().pid.unwrap();

    // Two file windows (the batch lane) are in flight when the dictation starts.
    let file = {
        let client = f.client.clone();
        std::thread::spawn(move || file_job(&client, &pcm(15.0)))
    };
    wait_until("file windows in flight", Duration::from_secs(3), || {
        f.client.status().is_ok_and(|s| s.in_flight == 2)
    });
    let dictation = f
        .client
        .transcribe_dictation(&pcm(3.0), &CancelToken::new())
        .unwrap();
    assert_eq!(
        dictation.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(3 * SR)
    );

    let file = file
        .join()
        .unwrap()
        .expect("the file job must survive the restart through its crash path");
    assert_eq!(
        file.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(15 * SR)
    );
    assert!(!pid_alive(first_pid));
    let snap = f.client.snapshot();
    assert_eq!(snap.spawns, 2);
    assert_eq!(snap.crashes_in_window, 1, "one stall, one crash: {snap:?}");
    // 2 file windows + the stalled dictation window, then all three again.
    assert_eq!(window_requests(&log), 2 + 1 + 3);
}

/// 500 terms of 64 four-byte characters: each window request line is about
/// 125 KB, more than an OS pipe buffer holds.
fn pipe_filling_boost() -> BoostSpec {
    let terms = (0..500).map(|i| format!("{i:03}{}", "\u{1F600}".repeat(61)));
    let boost = BoostSpec::new(terms, 5.0).unwrap();
    assert_eq!(boost.terms.len(), 500);
    boost
}

/// A host that reads the first window and then stops reading stdin, with a
/// batch lane of two so the second window's write fills the pipe.
fn stop_reading_fixture(
    marker: &Path,
    log: &Path,
    write_timeout: Duration,
    max_crash_retries: u32,
) -> Fixture {
    let marker = marker.join("stop-reading");
    let f = fixture_with(
        &[
            ("FAKE_STOP_READING_ONCE_FILE", marker.to_str().unwrap()),
            ("FAKE_MAX_IN_FLIGHT", "3"),
            ("FAKE_WINDOW_S", "10"),
            ("FAKE_OVERLAP_S", "4"),
            ("FAKE_LOG", log.to_str().unwrap()),
        ],
        |c| {
            c.timeouts.write = write_timeout;
            c.max_crash_retries = max_crash_retries;
        },
    );
    f.client.set_boost(Some(pipe_filling_boost()));
    f.client.warm().unwrap();
    f
}

/// (c) A host that stops reading stdin: the blocked write is bounded instead
/// of hanging forever, and that host is killed. It fails the request like a
/// crash, the error says why, and the next job runs on a fresh host.
#[test]
fn blocked_stdin_write_times_out_instead_of_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("ops.log");
    let f = stop_reading_fixture(dir.path(), &log, Duration::from_millis(300), 0);
    let pid = f.client.snapshot().pid.unwrap();
    let client = f.client.clone();
    let (r, elapsed) = run_bounded(Duration::from_secs(20), move || {
        client
            .transcribe_file_samples(&pcm(16.0), &CancelToken::new(), None)
            .map(|o| o.tokens.len())
    });
    match r {
        Err(EngineHostError::Crashed { status, .. }) => assert!(
            status.contains("stopped reading requests")
                && status.contains("`transcribe_window` could not be written within 300ms"),
            "{status}"
        ),
        other => panic!("{other:?}"),
    }
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    wait_until(
        "host that stopped reading killed",
        Duration::from_secs(3),
        || !pid_alive(pid),
    );

    let samples = pcm(16.0);
    let out = f
        .client
        .transcribe_file_samples(&samples, &CancelToken::new(), None)
        .unwrap();
    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(samples.len())
    );
    let snap = f.client.snapshot();
    assert_eq!(snap.spawns, 2);
    assert_eq!(snap.crashes_in_window, 1);
}

/// The window whose write timed out is resubmitted like the other windows
/// that were in flight on the killed host, so the job still completes.
#[test]
fn job_survives_a_host_that_stopped_reading_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("ops.log");
    let f = stop_reading_fixture(dir.path(), &log, Duration::from_millis(300), 1);
    let pid = f.client.snapshot().pid.unwrap();
    let client = f.client.clone();
    let samples = pcm(16.0);
    let n = samples.len();
    let (r, elapsed) = run_bounded(Duration::from_secs(20), move || {
        client
            .transcribe_file_samples(&samples, &CancelToken::new(), None)
            .map(|o| o.tokens.iter().map(|t| t.id).collect::<Vec<_>>())
    });
    assert_eq!(r.unwrap(), expected_ids(n));
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    assert!(!pid_alive(pid));
    let snap = f.client.snapshot();
    assert_eq!(snap.spawns, 2);
    assert_eq!(snap.crashes_in_window, 1);
}

/// (c) Shutting the host down does not wait for a stdin write that cannot
/// complete (the write timeout is far away here): it returns within its grace.
#[test]
fn shutdown_is_not_blocked_by_a_stdin_write_that_cannot_complete() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("ops.log");
    let f = stop_reading_fixture(dir.path(), &log, Duration::from_secs(30), 1);
    let pid = f.client.snapshot().pid.unwrap();
    let job = {
        let client = f.client.clone();
        std::thread::spawn(move || {
            client
                .transcribe_file_samples(&pcm(16.0), &CancelToken::new(), None)
                .map(|o| o.tokens.len())
        })
    };
    wait_until("host stopped reading", Duration::from_secs(5), || {
        ops_of(&log).iter().any(|o| o == "transcribe_window")
    });
    std::thread::sleep(Duration::from_millis(300)); // the second window's write is blocked now
    let client = f.client.clone();
    let ((), elapsed) = run_bounded(Duration::from_secs(10), move || client.shutdown());
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    wait_until("host gone", Duration::from_secs(3), || !pid_alive(pid));
    wait_until("blocked job released", Duration::from_secs(10), || {
        job.is_finished()
    });
}

/// The restart backoff is slept with the lifecycle lock released (shutdown is
/// not held up) and a cancelled caller stops waiting at once.
#[test]
fn restart_backoff_is_cancellable_and_does_not_block_shutdown() {
    let f = fixture_with(&[("FAKE_CRASH_ON_START", "1")], |c| {
        c.restart_backoff = vec![Duration::from_secs(5)]
    });
    let r = f.client.warm();
    assert!(matches!(r, Err(EngineHostError::Crashed { .. })), "{r:?}");
    let cancel = CancelToken::new();
    let waiter = {
        let client = f.client.clone();
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            let r = client.warm_with_cancel(&cancel).map(|_| ());
            (r, started.elapsed())
        })
    };
    std::thread::sleep(Duration::from_millis(200)); // the waiter is in the 5 s backoff
    let client = f.client.clone();
    let ((), elapsed) = run_bounded(Duration::from_secs(10), move || client.shutdown());
    assert!(
        elapsed < Duration::from_secs(1),
        "shutdown waited for the restart backoff: {elapsed:?}"
    );
    cancel.cancel();
    wait_until("cancelled waiter returns", Duration::from_secs(2), || {
        waiter.is_finished()
    });
    let (r, waited) = waiter.join().unwrap();
    assert!(matches!(r, Err(EngineHostError::Cancelled)), "{r:?}");
    assert!(waited < Duration::from_secs(2), "{waited:?}");
    assert_eq!(f.client.snapshot().spawns, 1, "no restart after the cancel");
}

/// `connect` (`engine status` / `engine doctor`) sleeps a pending restart
/// backoff with the lifecycle lock released as well.
#[test]
fn connect_sleeps_the_restart_backoff_without_blocking_shutdown() {
    let backoff = Duration::from_millis(2500);
    let f = fixture_with(&[("FAKE_CRASH_ON_START", "1")], |c| {
        c.restart_backoff = vec![backoff]
    });
    let r = f.client.warm();
    assert!(matches!(r, Err(EngineHostError::Crashed { .. })), "{r:?}");
    let connecting = {
        let client = f.client.clone();
        std::thread::spawn(move || client.connect().map(|_| ()))
    };
    std::thread::sleep(Duration::from_millis(200)); // connect is in the backoff
    let client = f.client.clone();
    let ((), elapsed) = run_bounded(Duration::from_secs(10), move || client.shutdown());
    assert!(
        elapsed < Duration::from_millis(1200),
        "shutdown waited for connect's restart backoff: {elapsed:?}"
    );
    let r = connecting.join().unwrap();
    assert!(matches!(r, Err(EngineHostError::Crashed { .. })), "{r:?}");
}

const PCM_OWNER_PARENT: &str = "SAGASCRIPT_TEST_PCM_OWNER_PARENT";

/// Helper process for `startup_sweep_removes_only_pcm_dirs_of_dead_owners`:
/// re-run with `PCM_OWNER_PARENT` set, it owns a live PCM dir until killed.
/// A no-op as a normal test.
#[test]
fn pcm_dir_owner_process() {
    let Some(parent) = std::env::var_os(PCM_OWNER_PARENT) else {
        return;
    };
    let file = PcmFile::write(&pcm(0.1), Some(Path::new(&parent))).unwrap();
    let name = file
        .dir()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    println!("\nPCM_DIR={name}");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

fn spawn_pcm_owner(parent: &Path) -> (std::process::Child, PathBuf) {
    use std::io::BufRead;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pcm_dir_owner_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PCM_OWNER_PARENT, parent)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = std::io::BufReader::new(stdout).lines();
    let name = loop {
        let line = lines
            .next()
            .expect("owner process exited before creating its dir")
            .unwrap();
        if let Some(name) = line.split("PCM_DIR=").nth(1) {
            break name.trim().to_string();
        }
    };
    (child, parent.join(name))
}

/// (d) PCM temp dirs left behind by a killed process are removed by the
/// startup sweep; dirs owned by a live process (another one, or this one) and
/// entries that do not match exactly are kept.
#[test]
fn startup_sweep_removes_only_pcm_dirs_of_dead_owners() {
    let parent = tempfile::tempdir().unwrap();
    let (mut dead, dead_dir) = spawn_pcm_owner(parent.path());
    let (mut live, live_dir) = spawn_pcm_owner(parent.path());
    let ours = PcmFile::write(&pcm(0.1), Some(parent.path())).unwrap();
    dead.kill().unwrap(); // no destructor runs: the dir stays behind
    dead.wait().unwrap();
    assert!(dead_dir.join("audio.f32le").is_file());
    // Windows may release a killed process's file lock with a delay; the
    // startup sweep below runs once, so wait until the lock is free.
    wait_until("dead owner's lock released", Duration::from_secs(5), || {
        std::fs::File::open(dead_dir.join("owner.lock"))
            .is_ok_and(|f| fs2::FileExt::try_lock_exclusive(&f).is_ok())
    });

    // Entries the sweep must leave alone: a non-matching name and a dir in
    // the pre-#366 format, whose owner cannot be proven dead.
    let unrelated = parent.path().join("sagascript-pcm-notes");
    std::fs::create_dir(&unrelated).unwrap();
    let legacy = parent.path().join("sagascript-pcm-AbC123");
    std::fs::create_dir(&legacy).unwrap();
    std::fs::write(legacy.join("audio.f32le"), b"old").unwrap();
    // A symlink named like a PCM dir is never followed.
    #[cfg(unix)]
    let outside = {
        // A copy of the stale dir: it would be removed if the link were followed.
        let outside = tempfile::tempdir().unwrap();
        for entry in std::fs::read_dir(&dead_dir).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), outside.path().join(entry.file_name())).unwrap();
        }
        std::os::unix::fs::symlink(
            outside.path(),
            parent.path().join("sagascript-pcm-symlinkABCDE"),
        )
        .unwrap();
        outside
    };

    sweep_stale_pcm_dirs_in_background(parent.path().to_path_buf());
    wait_until("stale PCM dir removed", Duration::from_secs(5), || {
        !dead_dir.exists()
    });
    assert!(
        live_dir.join("audio.f32le").is_file(),
        "live owner's dir kept"
    );
    assert!(ours.path().is_file(), "this process's dir kept");
    assert!(unrelated.is_dir() && legacy.join("audio.f32le").is_file());
    #[cfg(unix)]
    assert!(
        outside.path().join("audio.f32le").is_file(),
        "symlink followed"
    );

    live.kill().unwrap();
    live.wait().unwrap();
    let mut removed = 0;
    // Windows may release a killed process's file lock with a delay.
    wait_until("second owner's dir removed", Duration::from_secs(5), || {
        let swept = sweep_stale_pcm_dirs(parent.path()).unwrap();
        removed += swept.removed;
        assert!(swept.kept >= 1, "{swept:?}");
        !live_dir.exists()
    });
    assert_eq!(removed, 1);
    assert!(ours.path().is_file());
}

// ------------------------------------------- streamed input (decode overlap)

use sagascript_core::transcription::engine_host::{Sink, SinkError, StreamError};
use std::sync::Mutex as StdMutex;

/// A pseudo-random piece length in `1..=max`, deterministic per call index.
fn piece_len(i: usize, max: usize) -> usize {
    1 + (i.wrapping_mul(2_654_435_761).rotate_left(7) % max)
}

/// Feed `samples` to `sink` in uneven pieces, sleeping `pause` between them.
fn feed(
    sink: &Sink<'_>,
    samples: &[f32],
    max_piece: usize,
    pause: Duration,
) -> Result<(), SinkError> {
    let mut at = 0;
    let mut i = 0;
    while at < samples.len() {
        let n = piece_len(i, max_piece).min(samples.len() - at);
        sink.append(&samples[at..at + n])?;
        at += n;
        i += 1;
        if !pause.is_zero() {
            std::thread::sleep(pause);
        }
    }
    Ok(())
}

fn stream_env() -> Vec<(&'static str, &'static str)> {
    let mut env = LONG_ENV.to_vec();
    env.push(("FAKE_MAX_IN_FLIGHT", "4"));
    env
}

#[test]
fn streamed_audio_gives_the_same_transcription_as_the_finished_audio() {
    for (seconds, announce_length, pause_ms) in [
        (0.4, false, 0),
        (5.0, true, 0),
        (10.0, false, 0),
        (10.3, true, 1),
        (47.0, true, 0),
        (47.0, false, 1),
        (95.5, true, 0),
    ] {
        let f = fixture(&stream_env());
        let samples = pcm(seconds);
        let want = f
            .client
            .transcribe_file_samples(&samples, &CancelToken::new(), None)
            .unwrap();

        let mut progress = Vec::new();
        let mut cb = |m: usize, t: usize| progress.push((m, t));
        let got = f
            .client
            .transcribe_file_stream(&CancelToken::new(), Some(&mut cb), |sink| {
                if announce_length {
                    sink.set_expected_total(samples.len());
                }
                feed(sink, &samples, 20_000, Duration::from_millis(pause_ms))
            })
            .unwrap_or_else(|e| panic!("{seconds}s: {e:?}"));

        let label = format!("{seconds}s announce={announce_length}");
        assert_eq!(
            got.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
            want.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
            "{label}"
        );
        assert_eq!(got.text, want.text, "{label}");
        assert_eq!(got.audio_s, want.audio_s, "{label}");
        let plan = |t: &sagascript_core::transcription::engine_host::Transcription| {
            t.windows
                .iter()
                .map(|w| (w.index, w.start_sample, w.end_sample))
                .collect::<Vec<_>>()
        };
        assert_eq!(plan(&got), plan(&want), "{label}: same windows");
        assert_eq!(
            got.tokens
                .iter()
                .map(|t| (t.start.to_bits(), t.end.to_bits()))
                .collect::<Vec<_>>(),
            want.tokens
                .iter()
                .map(|t| (t.start.to_bits(), t.end.to_bits()))
                .collect::<Vec<_>>(),
            "{label}: same timings"
        );

        // Progress: in order, an estimate until the end, 100% only at the end.
        let windows = got.windows.len();
        if announce_length || windows == 1 {
            assert!(
                progress.windows(2).all(|p| p[1].0 == p[0].0 + 1),
                "{progress:?}"
            );
            let (last_m, last_t) = *progress.last().expect("progress reported");
            assert_eq!(
                (last_m, last_t),
                (windows, windows),
                "{label}: {progress:?}"
            );
            for &(m, t) in &progress[..progress.len() - 1] {
                assert!(m < t, "{label}: {m}/{t} implies the end early");
            }
        } else {
            // No announced length and more than one window: no estimate to report
            // before the end, but a report is never wrong.
            assert!(progress.iter().all(|&(m, t)| m <= t), "{progress:?}");
        }
        assert_eq!(temp_entries(f.tmp.path()), 0, "{label}: temp PCM removed");
    }
}

#[test]
fn streaming_starts_transcribing_before_the_audio_has_ended() {
    let f = fixture(&stream_env());
    let samples = pcm(60.0);
    let first_merge = Arc::new(AtomicBool::new(false));
    let seen_early = Arc::new(AtomicBool::new(false));
    let early = seen_early.clone();
    let flag = first_merge.clone();
    let mut cb = {
        let flag = first_merge.clone();
        move |m: usize, _t: usize| {
            if m >= 1 {
                flag.store(true, Ordering::SeqCst);
            }
        }
    };
    let out = f
        .client
        .transcribe_file_stream(&CancelToken::new(), Some(&mut cb), |sink| {
            sink.set_expected_total(samples.len());
            // 30 s are enough for several windows; hold the rest back until the
            // engine has merged one of them. A non-streaming job would never
            // start, so the wait would run out.
            feed(sink, &samples[..30 * SR], 8_000, Duration::ZERO)?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !flag.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            early.store(flag.load(Ordering::SeqCst), Ordering::SeqCst);
            feed(sink, &samples[30 * SR..], 8_000, Duration::ZERO)
        })
        .unwrap();
    assert!(
        seen_early.load(Ordering::SeqCst),
        "a window was merged while the producer was still running"
    );
    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(samples.len())
    );
    assert!(first_merge.load(Ordering::SeqCst));
}

#[test]
fn nothing_is_submitted_before_all_lanes_have_a_window_or_the_audio_ended() {
    // Lane count 3 (4 slots, one reserved): with only the first two windows' worth
    // of audio, no window may be sent yet; the third completes the set.
    let log = tempfile::tempdir().unwrap();
    let log_path = log.path().join("ops.log");
    let mut env = stream_env();
    env.push(("FAKE_LOG", log_path.to_str().unwrap()));
    let f = fixture(&env);
    f.client.warm().unwrap();
    let samples = pcm(60.0);
    let windows_sent = |path: &Path| {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("transcribe_window"))
            .count()
    };
    let sent_before = Arc::new(StdMutex::new(Vec::new()));
    let record = sent_before.clone();
    let log_for_producer = log_path.clone();
    let out = f
        .client
        .transcribe_file_stream(&CancelToken::new(), None, |sink| {
            // Windows (10 s, step 6 s): ends at 10, 16, 22 s. Two are determined
            // by 17 s of audio.
            feed(sink, &samples[..17 * SR + 1], 4_000, Duration::ZERO)?;
            std::thread::sleep(Duration::from_millis(400));
            record.lock().unwrap().push(windows_sent(&log_for_producer));
            feed(sink, &samples[17 * SR + 1..30 * SR], 4_000, Duration::ZERO)?;
            std::thread::sleep(Duration::from_millis(400));
            record.lock().unwrap().push(windows_sent(&log_for_producer));
            feed(sink, &samples[30 * SR..], 4_000, Duration::ZERO)
        })
        .unwrap();
    let sent = sent_before.lock().unwrap().clone();
    assert_eq!(sent[0], 0, "two windows are not enough to fill three lanes");
    assert!(
        sent[1] >= 3,
        "the lanes were filled once three windows existed: {sent:?}"
    );
    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(samples.len())
    );
}

#[test]
fn an_empty_stream_gives_an_empty_transcription() {
    let f = fixture(&[]);
    let out = f
        .client
        .transcribe_file_stream(&CancelToken::new(), None, |_sink| Ok::<(), ()>(()))
        .unwrap();
    assert!(out.text.is_empty() && out.tokens.is_empty() && out.windows.is_empty());
    assert_eq!(out.audio_s, 0.0);
    assert_eq!(temp_entries(f.tmp.path()), 0);
}

#[test]
fn a_producer_error_ends_the_job_and_is_returned_as_is() {
    let f = fixture(&stream_env());
    let samples = pcm(60.0);
    let started = Instant::now();
    let r = f
        .client
        .transcribe_file_stream(&CancelToken::new(), None, |sink| {
            feed(sink, &samples[..25 * SR], 8_000, Duration::ZERO).unwrap();
            std::thread::sleep(Duration::from_millis(150));
            Err("decode failed at 25 s".to_string())
        });
    match r {
        Err(StreamError::Producer(message)) => assert_eq!(message, "decode failed at 25 s"),
        other => panic!("expected the producer's error, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(temp_entries(f.tmp.path()), 0);
    // The host is fine afterwards.
    let again = f
        .client
        .transcribe_file_samples(&pcm(12.0), &CancelToken::new(), None)
        .unwrap();
    assert_eq!(again.tokens.len(), 24);
}

#[test]
fn an_engine_failure_stops_the_producer_and_is_returned() {
    let mut env = stream_env();
    env.push(("FAKE_CRASH_ON_WINDOW", "1"));
    let f = fixture_with(&env, |c| c.max_crash_retries = 0);
    let producer_saw_closed = Arc::new(AtomicBool::new(false));
    let saw = producer_saw_closed.clone();
    let samples = pcm(600.0);
    let started = Instant::now();
    let r = f
        .client
        .transcribe_file_stream(&CancelToken::new(), None, |sink| {
            // Far more audio than the job can use: the producer only stops
            // because its sink closes.
            match feed(sink, &samples, 16_000, Duration::from_millis(5)) {
                Err(SinkError::Closed) => {
                    saw.store(true, Ordering::SeqCst);
                    Err("stopped".to_string())
                }
                other => panic!("the sink should have closed: {other:?}"),
            }
        });
    assert!(
        matches!(r, Err(StreamError::Engine(EngineHostError::Crashed { .. }))),
        "{r:?}"
    );
    assert!(producer_saw_closed.load(Ordering::SeqCst));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(temp_entries(f.tmp.path()), 0);
}

#[test]
fn cancelling_stops_both_sides_and_cleans_up() {
    let mut env = stream_env();
    env.push(("FAKE_WINDOW_DELAY_MS", "60"));
    let f = fixture(&env);
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let producer_stopped = Arc::new(AtomicBool::new(false));
    let stopped = producer_stopped.clone();
    let samples = pcm(900.0);
    let mut cb = move |m: usize, _t: usize| {
        if m == 2 {
            c2.cancel();
        }
    };
    let started = Instant::now();
    let r = f
        .client
        .transcribe_file_stream(&cancel, Some(&mut cb), |sink| {
            sink.set_expected_total(samples.len());
            let r = feed(sink, &samples, 16_000, Duration::from_millis(2));
            stopped.store(r.is_err(), Ordering::SeqCst);
            r.map_err(|e| e.to_string())
        });
    assert!(
        matches!(r, Err(StreamError::Engine(EngineHostError::Cancelled))),
        "{r:?}"
    );
    assert!(
        producer_stopped.load(Ordering::SeqCst),
        "the producer stopped"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(temp_entries(f.tmp.path()), 0);
    wait_until("host idle after cancel", Duration::from_secs(2), || {
        f.client.status().map(|s| s.in_flight == 0).unwrap_or(false)
    });
}

#[test]
fn a_pre_cancelled_stream_never_runs_the_producer_or_touches_the_host() {
    let f = fixture(&[]);
    let cancel = CancelToken::new();
    cancel.cancel();
    let ran = AtomicBool::new(false);
    let r = f.client.transcribe_file_stream(&cancel, None, |_sink| {
        ran.store(true, Ordering::SeqCst);
        Ok::<(), ()>(())
    });
    assert!(matches!(
        r,
        Err(StreamError::Engine(EngineHostError::Cancelled))
    ));
    assert!(!ran.load(Ordering::SeqCst));
    assert!(!f.client.snapshot().running);
    assert_eq!(temp_entries(f.tmp.path()), 0);
}

#[test]
fn a_host_crash_mid_stream_resubmits_and_still_reconstructs() {
    let marker = tempfile::tempdir().unwrap();
    let marker_path = marker.path().join("once");
    let mut env = stream_env();
    env.push(("FAKE_CRASH_ONCE_FILE", marker_path.to_str().unwrap()));
    let f = fixture(&env);
    let samples = pcm(47.0);
    let out = f
        .client
        .transcribe_file_stream(&CancelToken::new(), None, |sink| {
            feed(sink, &samples, 12_000, Duration::from_millis(1))
        })
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(
        out.tokens.iter().map(|t| t.id).collect::<Vec<_>>(),
        expected_ids(samples.len())
    );
    assert_eq!(f.client.snapshot().crashes_in_window, 1);
}

#[test]
fn a_panicking_producer_does_not_hang_the_job() {
    let f = fixture(&stream_env());
    let client = f.client.clone();
    let (outcome, _) = run_bounded(Duration::from_secs(10), move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            client.transcribe_file_stream(&CancelToken::new(), None, |sink| {
                sink.append(&pcm(3.0)).unwrap();
                panic!("producer panic (expected by the test)");
                #[allow(unreachable_code)]
                Ok::<(), ()>(())
            })
        }))
        .is_err()
    });
    assert!(outcome, "the producer's panic is propagated, not swallowed");
    assert_eq!(temp_entries(f.tmp.path()), 0);
}

#[test]
fn a_stream_job_does_not_starve_dictation() {
    // The streamed file job holds at most the batch lane: dictation still gets its slot.
    let mut env = stream_env();
    env.push(("FAKE_BATCH_DELAY_MS", "300"));
    let f = fixture(&env);
    f.client.warm().unwrap();
    let client = f.client.clone();
    let job = std::thread::spawn(move || {
        let samples = pcm(47.0);
        client.transcribe_file_stream(&CancelToken::new(), None, |sink| {
            feed(sink, &samples, 16_000, Duration::from_millis(1))
        })
    });
    std::thread::sleep(Duration::from_millis(400));
    let t = Instant::now();
    let d = f
        .client
        .transcribe_dictation(&pcm(3.0), &CancelToken::new())
        .unwrap();
    assert_eq!(d.tokens.len(), 6);
    assert!(
        t.elapsed() < Duration::from_millis(800),
        "{:?}",
        t.elapsed()
    );
    job.join().unwrap().unwrap_or_else(|e| panic!("{e:?}"));
}

// ---- a failing producer interrupts the host waits of the scheduler

fn windows_sent_in(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("transcribe_window"))
        .count()
}

#[test]
fn a_producer_failure_interrupts_a_slow_model_load() {
    // The load takes 20 s (a first-time Core ML compile takes minutes). The decode
    // fails after 150 ms: its error must not wait for the load.
    let mut env = stream_env();
    env.push(("FAKE_LOAD_DELAY_MS", "20000"));
    let f = fixture(&env);
    let cancel = CancelToken::new();
    let started = Instant::now();
    let r = f.client.transcribe_file_stream(&cancel, None, |sink| {
        feed(sink, &pcm(2.0), 8_000, Duration::ZERO).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        Err("file not found".to_string())
    });
    match r {
        Err(StreamError::Producer(message)) => assert_eq!(message, "file not found"),
        other => panic!("expected the producer's own error, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "returned after {:?}, not after the 20 s load",
        started.elapsed()
    );
    assert!(!cancel.is_cancelled(), "the caller's token is the caller's");
    assert_eq!(temp_entries(f.tmp.path()), 0);
}

#[test]
fn a_producer_failure_interrupts_a_window_in_flight() {
    // Each window takes 3 s on the host. The decode fails once windows were sent.
    let log = tempfile::tempdir().unwrap();
    let log_path = log.path().join("ops.log");
    let mut env = stream_env();
    env.push(("FAKE_WINDOW_DELAY_MS", "3000"));
    env.push(("FAKE_LOG", log_path.to_str().unwrap()));
    let f = fixture(&env);
    f.client.warm().unwrap();
    let cancel = CancelToken::new();
    let samples = pcm(25.0);
    let log_for_producer = log_path.clone();
    let mut sent_when_failing = 0;
    let started = Instant::now();
    let r = f.client.transcribe_file_stream(&cancel, None, |sink| {
        feed(sink, &samples, 8_000, Duration::ZERO).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while windows_sent_in(&log_for_producer) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        sent_when_failing = windows_sent_in(&log_for_producer);
        Err("decode failed at 25 s".to_string())
    });
    match r {
        Err(StreamError::Producer(message)) => assert_eq!(message, "decode failed at 25 s"),
        other => panic!("expected the producer's own error, got {other:?}"),
    }
    assert!(sent_when_failing >= 1, "a window was in flight");
    assert!(
        started.elapsed() < Duration::from_millis(1800),
        "returned after {:?}, not after the 3 s window",
        started.elapsed()
    );
    assert!(!cancel.is_cancelled(), "the caller's token is the caller's");
    assert_eq!(temp_entries(f.tmp.path()), 0);
}

#[test]
fn a_caller_cancel_still_wins_during_a_slow_load_and_stops_the_producer() {
    let mut env = stream_env();
    env.push(("FAKE_LOAD_DELAY_MS", "3000"));
    let f = fixture(&env);
    let cancel = CancelToken::new();
    let from_outside = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        from_outside.cancel();
    });
    let producer_closed = Arc::new(AtomicBool::new(false));
    let closed = producer_closed.clone();
    let started = Instant::now();
    let r = f.client.transcribe_file_stream(&cancel, None, |sink| loop {
        match sink.append(&[0.0; 1_600]) {
            Ok(()) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => {
                closed.store(true, Ordering::SeqCst);
                return Err("stopped by the cancel".to_string());
            }
        }
    });
    assert!(
        matches!(r, Err(StreamError::Engine(EngineHostError::Cancelled))),
        "a genuine cancel is Cancelled, not the producer's error: {r:?}"
    );
    assert!(producer_closed.load(Ordering::SeqCst));
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(temp_entries(f.tmp.path()), 0);
}

#[test]
fn per_job_boost_does_not_leak_between_file_jobs_and_dictation() {
    use sagascript_core::transcription::pianissimo_backend::PianissimoBackend;

    let f = fixture(&[]);
    let boost = BoostSpec::new(vec!["Grimnir".into()], 4.0).expect("valid boost");

    // 1. A boosted PianissimoBackend file job sends boosted windows.
    let boosted_backend = PianissimoBackend::with_client(f.client.clone());
    boosted_backend.set_boost(Some(boost.clone()));
    boosted_backend.transcribe(&pcm(2.0), |_| {}).unwrap();
    let after_boosted = f.client.boost_report().windows;
    assert_eq!(after_boosted, 1, "boosted file job must send boost");
    drop(boosted_backend);

    // 2. Subsequent dictation with `None` must not inherit the dropped file job's boost.
    f.client
        .transcribe_dictation_with_boost(&pcm(2.0), None, &CancelToken::new())
        .unwrap();
    assert_eq!(
        f.client.boost_report().windows,
        after_boosted,
        "unboosted dictation must not inherit previous file job's boost"
    );

    // 3. A second PianissimoBackend without set_boost also sends zero boosted windows.
    let plain_backend = PianissimoBackend::with_client(f.client.clone());
    plain_backend.transcribe(&pcm(2.0), |_| {}).unwrap();
    assert_eq!(
        f.client.boost_report().windows,
        after_boosted,
        "unboosted file job must not inherit previous file job's boost"
    );

    // 4. Even if the shared client has a boost set, explicit `None` on dictation overrides it.
    f.client.set_boost(Some(boost));
    f.client
        .transcribe_dictation_with_boost(&pcm(2.0), None, &CancelToken::new())
        .unwrap();
    assert_eq!(
        f.client.boost_report().windows,
        after_boosted,
        "explicit None dictation boost must not fall back to shared client boost"
    );
}
