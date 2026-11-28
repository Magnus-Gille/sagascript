use super::*;
use serde_json::json;

#[test]
fn request_round_trip_all_ops() {
    let ops = vec![
        RequestOp::Hello {
            client: ClientInfo {
                name: "sagascript".into(),
                version: "1.4.0".into(),
                git_sha: "abc".into(),
            },
        },
        RequestOp::Load {
            model_dir: "/m".into(),
            model_id: "id".into(),
            compute_units: "ane".into(),
        },
        RequestOp::TranscribeWindow {
            pcm_path: "/p".into(),
            offset_samples: 5,
            num_samples: 480000,
            sample_rate: 16000,
            format: "f32le".into(),
            priority: Priority::Batch,
            boost_terms: vec!["Gille".into()],
            boost_weight: 2.5,
        },
        RequestOp::Cancel { target: 7 },
        RequestOp::Status,
        RequestOp::Ping,
        RequestOp::Unload,
        RequestOp::Shutdown,
        RequestOp::Warm,
    ];
    for (i, op) in ops.into_iter().enumerate() {
        let id = i as u64 + 1;
        let line = encode_request(id, &op);
        assert!(line.ends_with('\n') && line.matches('\n').count() == 1);
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["v"], 1);
        assert_eq!(v["op"], op.name());
        assert_eq!(decode_request(&line).unwrap(), ParsedRequest::Ok { id, op });
    }
}

#[test]
fn request_wire_shape() {
    let line = encode_request(
        3,
        &RequestOp::TranscribeWindow {
            pcm_path: "/p".into(),
            offset_samples: 0,
            num_samples: 10,
            sample_rate: 16000,
            format: "f32le".into(),
            priority: Priority::Interactive,
            boost_terms: vec![],
            boost_weight: 0.0,
        },
    );
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["priority"], "interactive");
    assert_eq!(v["id"], 3);
}

#[test]
fn unknown_op_and_bad_params() {
    assert_eq!(
        decode_request(r#"{"v":1,"id":4,"op":"frobnicate","x":1}"#).unwrap(),
        ParsedRequest::UnknownOp {
            id: 4,
            op: "frobnicate".into()
        }
    );
    assert!(matches!(
        decode_request(r#"{"v":1,"id":5,"op":"cancel"}"#).unwrap(),
        ParsedRequest::BadParams { id: 5, .. }
    ));
    assert!(decode_request("not json").is_err());
    assert!(decode_request(r#"{"v":1,"op":"ping"}"#).is_err());
    assert!(decode_request(r#"{"v":1,"id":0,"op":"ping"}"#).is_err());
}

#[test]
fn unknown_request_fields_ignored() {
    let p = decode_request(r#"{"v":1,"id":2,"op":"ping","future":true}"#).unwrap();
    assert_eq!(
        p,
        ParsedRequest::Ok {
            id: 2,
            op: RequestOp::Ping
        }
    );
}

#[test]
fn hello_response_parses_with_unknown_fields() {
    let line = r#"{"id":1,"ok":true,"protocol":1,"newthing":9,
      "host":{"name":"h","version":"1","git_sha":"deadbeef","engine":"coreml","engine_version":"x","extra":1},
      "capabilities":{"sample_rate":16000,"max_window_s":30.0,"preferred_window_s":30.0,
      "preferred_overlap_s":6.0,"max_in_flight":2,"token_timestamps":true,"languages":["sv"],
      "compute_units":["ane"],"min_macos":"14.0","other":[]}}"#;
    let Incoming::Response { id, result } = decode_incoming(line).unwrap() else {
        panic!()
    };
    assert_eq!(id, 1);
    let hello: HelloResult = parse_result(result.unwrap()).unwrap();
    assert_eq!(hello.protocol, 1);
    assert_eq!(hello.host.git_sha.as_deref(), Some("deadbeef"));
    assert_eq!(hello.capabilities.max_in_flight, 2);
}

#[test]
fn hello_without_git_sha_parses_as_none() {
    // Decoded leniently so the client can fail the handshake with a build-identity error.
    let v = json!({"protocol":1,"host":{"name":"h","version":"1","engine":"coreml","engine_version":"x"},
        "capabilities":{"sample_rate":16000,"max_window_s":30.0,"preferred_window_s":30.0,
        "preferred_overlap_s":6.0,"max_in_flight":1,"token_timestamps":true,"languages":["sv"],
        "compute_units":["cpu"]}});
    let hello: HelloResult = parse_result(v).unwrap();
    assert!(hello.host.git_sha.is_none());
    assert!(hello.capabilities.min_macos.is_none() && !hello.capabilities.context_biasing);
}

#[test]
fn transcribe_result_parses() {
    let line = r#"{"id":9,"ok":true,"tokens":[{"id":123,"text":"▁hej","start":0.24,"duration":0.16,"confidence":0.98},
        {"id":5,"text":"a","start":0.4,"duration":0.08}],"audio_s":30.0,
        "timings":{"preprocess_ms":4,"encode_ms":55,"decode_ms":20}}"#;
    let Incoming::Response { result, .. } = decode_incoming(line).unwrap() else {
        panic!()
    };
    let r: TranscribeWindowResult = parse_result(result.unwrap()).unwrap();
    assert_eq!(r.tokens.len(), 2);
    assert_eq!(r.tokens[0].confidence, Some(0.98));
    assert_eq!(r.tokens[1].confidence, None);
    assert_eq!(r.timings.encode_ms, 55);
}

#[test]
fn error_codes_parse_including_unknown() {
    for (s, c) in [
        ("protocol", ErrorCode::Protocol),
        ("bad_request", ErrorCode::BadRequest),
        ("unsupported", ErrorCode::Unsupported),
        ("not_loaded", ErrorCode::NotLoaded),
        ("model_missing", ErrorCode::ModelMissing),
        ("model_load_failed", ErrorCode::ModelLoadFailed),
        ("busy", ErrorCode::Busy),
        ("cancelled", ErrorCode::Cancelled),
        ("engine", ErrorCode::Engine),
        ("internal", ErrorCode::Internal),
    ] {
        assert_eq!(ErrorCode::parse(s), c);
        assert_eq!(c.as_str(), s);
    }
    let line = r#"{"id":2,"ok":false,"error":{"code":"quantum_flux","message":"m","retryable":true,"more":1}}"#;
    let Incoming::Response { result, .. } = decode_incoming(line).unwrap() else {
        panic!()
    };
    let e = result.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unknown("quantum_flux".into()));
    assert!(e.retryable);
    assert_eq!(e.message, "m");
}

#[test]
fn error_round_trip_via_encoder() {
    let line = encode_err(8, ErrorCode::Busy, "queue full", true);
    let Incoming::Response { id, result } = decode_incoming(&line).unwrap() else {
        panic!()
    };
    assert_eq!(id, 8);
    let e = result.unwrap_err();
    assert_eq!(e.code, ErrorCode::Busy);
    assert!(e.retryable);
}

#[test]
fn events_and_ok_round_trip() {
    let line = encode_event(3, "load_progress", json!({"phase":"compiling"}));
    match decode_incoming(&line).unwrap() {
        Incoming::Event { id, name, fields } => {
            assert_eq!((id, name.as_str()), (3, "load_progress"));
            assert_eq!(fields["phase"], "compiling");
        }
        other => panic!("{other:?}"),
    }
    let line = encode_ok(4, json!({}));
    assert_eq!(
        decode_incoming(&line).unwrap(),
        Incoming::Response {
            id: 4,
            result: Ok(json!({}))
        }
    );
}

#[test]
fn malformed_incoming_rejected() {
    // No usable id: nothing to fail, so the line is an error (the client logs and drops it).
    assert!(decode_incoming("garbage").is_err());
    assert!(decode_incoming("[1]").is_err());
    assert!(decode_incoming(r#"{"ok":true}"#).is_err());
    assert!(decode_incoming(r#"{"id":-1,"ok":false,"error":{"code":"busy"}}"#).is_err());
    assert!(decode_incoming(r#"{"id":2.0,"ok":true}"#).is_err());
}

/// A malformed line for a usable id fails that request with `protocol` instead of being dropped,
/// which would leave the request waiting for its timeout (#367 review).
#[test]
fn malformed_response_for_a_usable_id_fails_that_request() {
    for (line, needle) in [
        (
            r#"{"id":3,"ok":false,"error":{"code":"busy","message":"full"}}"#,
            "malformed error object (code `busy`): missing field `retryable`",
        ),
        (
            r#"{"id":3,"ok":false,"error":{"code":"engine","retryable":false}}"#,
            "malformed error object",
        ),
        (
            r#"{"id":3,"ok":false,"error":{"message":"m","retryable":false}}"#,
            "malformed error object",
        ),
        (
            r#"{"id":3,"ok":false,"error":{"code":"engine","message":5,"retryable":false}}"#,
            "malformed error object",
        ),
        (
            r#"{"id":3,"ok":false,"error":"boom"}"#,
            "malformed error object",
        ),
        (r#"{"id":3,"ok":false}"#, "without an error object"),
        (r#"{"id":3}"#, "neither a response"),
        (r#"{"id":3,"ok":"true"}"#, "neither a response"),
        (r#"{"id":3,"event":7}"#, "neither a response"),
    ] {
        let Ok(Incoming::Malformed { id: 3, error }) = decode_incoming(line) else {
            panic!(
                "{line} must fail request 3, got {:?}",
                decode_incoming(line)
            );
        };
        assert_eq!(error.code, ErrorCode::Protocol, "{line}");
        assert!(!error.retryable, "{line}");
        assert!(error.message.contains(needle), "{line}: {}", error.message);
    }
}

#[test]
fn millisecond_fields_accept_float_encoders() {
    let load: LoadResult = serde_json::from_str(
        r#"{"model_id":"m","load_ms":95520.4529762268,"compiled":true,"window_s":15.0,
            "frame_s":0.08,"vocab_size":1025,"blank_id":1024}"#,
    )
    .unwrap();
    assert_eq!(load.load_ms, 95520);
    let timings: WindowTimings =
        serde_json::from_str(r#"{"preprocess_ms":1.9,"encode_ms":30,"decode_ms":24.5}"#).unwrap();
    assert_eq!(
        (timings.preprocess_ms, timings.encode_ms, timings.decode_ms),
        (2, 30, 25)
    );
    for bad in [r#"-1"#, r#""30""#] {
        let line = format!(r#"{{"preprocess_ms":1,"encode_ms":{bad},"decode_ms":1}}"#);
        assert!(
            serde_json::from_str::<WindowTimings>(&line).is_err(),
            "{line}"
        );
    }
}

#[test]
fn transcribe_window_boost_fields_are_optional_and_omitted_when_off() {
    let old = r#"{"v":1,"id":4,"op":"transcribe_window","pcm_path":"/p","offset_samples":0,"num_samples":10,"sample_rate":16000,"format":"f32le","priority":"batch"}"#;
    let parsed = match decode_request(old).unwrap() {
        ParsedRequest::Ok { op, .. } => op,
        other => panic!("{other:?}"),
    };
    let RequestOp::TranscribeWindow {
        boost_terms,
        boost_weight,
        ..
    } = parsed
    else {
        panic!("not a transcribe_window")
    };
    assert!(boost_terms.is_empty());
    assert_eq!(boost_weight, 0.0);
    let line = encode_request(
        4,
        &RequestOp::TranscribeWindow {
            pcm_path: "/p".into(),
            offset_samples: 0,
            num_samples: 10,
            sample_rate: 16000,
            format: "f32le".into(),
            priority: Priority::Batch,
            boost_terms: vec![],
            boost_weight: 0.0,
        },
    );
    assert!(!line.contains("boost"));
}

#[test]
fn context_biasing_capability_and_result_fields_are_backwards_compatible() {
    // An older host: no `context_biasing` capability, no `boost_active`, no `boost_us`.
    let caps: Capabilities = serde_json::from_str(
        r#"{"sample_rate":16000,"max_window_s":30,"preferred_window_s":30,"preferred_overlap_s":6,
            "max_in_flight":1,"token_timestamps":true,"languages":["sv"],"compute_units":["ane"],
            "min_macos":"14.0"}"#,
    )
    .unwrap();
    assert!(!caps.context_biasing);
    let old: TranscribeWindowResult = serde_json::from_str(
        r#"{"tokens":[],"audio_s":1.0,"timings":{"preprocess_ms":1,"encode_ms":2,"decode_ms":3}}"#,
    )
    .unwrap();
    assert_eq!(old.boost_active, None);
    assert_eq!(old.timings.boost_us, 0);
    // New host: reported when a dictionary was sent, omitted otherwise.
    let new: TranscribeWindowResult = serde_json::from_str(
        r#"{"tokens":[],"audio_s":1.0,"timings":{"preprocess_ms":1,"encode_ms":2,"decode_ms":3,
            "boost_us":120.0},"boost_active":false}"#,
    )
    .unwrap();
    assert_eq!(new.boost_active, Some(false));
    assert_eq!(new.timings.boost_us, 120);
    let line = serde_json::to_string(&old).unwrap();
    assert!(!line.contains("boost"));
}

#[test]
fn malformed_boost_fields_are_rejected_without_echoing_the_dictionary() {
    let line = r#"{"v":1,"id":4,"op":"transcribe_window","pcm_path":"/p","offset_samples":0,"num_samples":10,"sample_rate":16000,"format":"f32le","priority":"batch","boost_terms":"Magnus Gille secret"}"#;
    match decode_request(line).unwrap() {
        ParsedRequest::BadParams { message, .. } => {
            assert!(
                !message.contains("Magnus") && !message.contains("secret"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// JSON number classes are not interchangeable (the golden transcripts pin the hosts' side): an
/// id must be an integer >= 1, and integer parameters reject floats and booleans. `v` is checked
/// by the hosts, not by `decode_request`.
#[test]
fn integer_fields_reject_floats_and_booleans() {
    for id in ["2.0", "true", "-1", "\"2\""] {
        let line = format!(r#"{{"v":1,"id":{id},"op":"ping"}}"#);
        assert!(decode_request(&line).is_err(), "{line}");
    }
    let window = |offset: &str, num: &str, rate: &str| {
        format!(
            r#"{{"v":1,"id":4,"op":"transcribe_window","pcm_path":"/p","offset_samples":{offset},"num_samples":{num},"sample_rate":{rate},"format":"f32le","priority":"batch"}}"#
        )
    };
    assert!(matches!(
        decode_request(&window("0", "8000", "16000")).unwrap(),
        ParsedRequest::Ok { id: 4, .. }
    ));
    for line in [
        window("8000.0", "8000", "16000"),
        window("0", "true", "16000"),
        window("0", "8000", "16000.0"),
        r#"{"v":1,"id":4,"op":"cancel","target":3.0}"#.to_string(),
        r#"{"v":1,"id":4,"op":"cancel","target":true}"#.to_string(),
    ] {
        assert!(
            matches!(
                decode_request(&line).unwrap(),
                ParsedRequest::BadParams { id: 4, .. }
            ),
            "{line}"
        );
    }
}

#[test]
fn load_result_backend_is_optional_and_round_trips() {
    // A host that does not report a backend (Core ML, older hosts) must still parse, and must
    // not emit the fields, so the shared test vectors stay byte-identical.
    let old: LoadResult = serde_json::from_str(
        r#"{"model_id":"m","load_ms":1,"compiled":false,"window_s":1.0,
            "frame_s":0.08,"vocab_size":3,"blank_id":2}"#,
    )
    .unwrap();
    assert_eq!(
        (old.backend.as_deref(), old.backend_reason.as_deref()),
        (None, None)
    );
    let text = serde_json::to_string(&old).unwrap();
    assert!(!text.contains("backend"), "{text}");

    let new: LoadResult = serde_json::from_str(
        r#"{"model_id":"m","load_ms":1,"compiled":false,"window_s":1.0,"frame_s":0.08,
            "vocab_size":3,"blank_id":2,"backend":"cpu","backend_reason":"cpu requested"}"#,
    )
    .unwrap();
    assert_eq!(new.backend.as_deref(), Some("cpu"));
    let again: LoadResult = serde_json::from_str(&serde_json::to_string(&new).unwrap()).unwrap();
    assert_eq!(again, new);
}
