use super::*;

/// Pure-function tests for the segment-confidence support (#81): the
/// avg-logprob helper and the `TranscriptSegment` JSON contract. The FFI
/// accessor calls (no_speech_probability, token_data) need a loaded model and
/// are covered by the end-to-end CLI smoke instead.
#[cfg(test)]
mod segment_confidence_tests {
    use super::*;

    #[test]
    fn dictation_timings_keep_private_state_out_of_json_contract() {
        let timings = DictationTimings {
            model_ms: 12.0,
            inference_ms: 34.0,
            model_cached: true,
            model_acquisition_started: true,
            inference_started: true,
            model_ready_at: Some(Instant::now()),
            pianissimo: None,
        };
        let json = serde_json::to_value(timings).unwrap();

        assert_eq!(json["model_ms"], 12.0);
        assert_eq!(json["inference_ms"], 34.0);
        assert_eq!(json["model_cached"], true);
        assert!(json.get("model_acquisition_started").is_none());
        assert!(json.get("inference_started").is_none());
        assert!(json.get("model_ready_at").is_none());
    }

    #[test]
    fn segment_timestamps_are_opt_in() {
        assert!(!TranscribeOptions::default().segment_timestamps);
    }

    #[test]
    fn parallel_chunking_is_opt_in() {
        assert_eq!(TranscribeOptions::default().parallel_chunks, 1);
    }

    #[test]
    fn diarization_decoder_config_preserves_explicit_beam_and_vad_contract() {
        let options = TranscribeOptions {
            beam_size: 4,
            temperature_fallback: false,
            vad_model_path: Some("/tmp/vad.bin".to_string()),
            ..TranscribeOptions::default()
        };
        let config = effective_diarization_decoder_config(&options).unwrap();
        assert_eq!(config.strategy, "beam_search");
        assert_eq!(config.beam_size, 4);
        assert!(!config.temperature_fallback);
        assert!(config.vad_enabled);
        // The span decoder's real policy: 400 ms silence, 50 ms + 200 ms padding.
        assert_eq!(config.vad_min_silence_duration_ms, 400);
        assert_eq!(config.vad_speech_pad_ms, 250);
        assert_eq!(config.vad_samples_overlap, 0.0);
    }

    #[test]
    fn diarization_decoder_rejects_unsupported_beam_width_before_inference() {
        for beam_size in [1, 9, u32::MAX] {
            let options = TranscribeOptions {
                beam_size,
                ..TranscribeOptions::default()
            };
            assert!(validate_diarization_options(&options).is_err());
        }
    }

    #[test]
    fn transcript_segment_serializes_confidence_fields() {
        let seg = TranscriptSegment {
            start: 1.25,
            end: 3.5,
            text: " hello".to_string(),
            avg_logprob: Some(-0.42),
            no_speech_prob: 0.01,
        };
        let json = serde_json::to_value(&seg).unwrap();
        assert_eq!(json["start"], 1.25);
        assert_eq!(json["end"], 3.5);
        assert_eq!(json["text"], " hello");
        assert!((json["avg_logprob"].as_f64().unwrap() - (-0.42)).abs() < 1e-6);
        assert!((json["no_speech_prob"].as_f64().unwrap() - 0.01).abs() < 1e-6);
    }

    #[test]
    fn transcript_segment_serializes_missing_logprob_as_null() {
        let seg = TranscriptSegment {
            start: 0.0,
            end: 0.0,
            text: String::new(),
            avg_logprob: None,
            no_speech_prob: 0.9,
        };
        let json = serde_json::to_value(&seg).unwrap();
        assert!(json["avg_logprob"].is_null());
    }

    #[test]
    fn the_prompt_echo_guard_is_on_by_default_and_can_be_turned_off() {
        let mut options = TranscribeOptions {
            prompt: Some("a, b, c, d".into()),
            ..TranscribeOptions::default()
        };
        assert_eq!(options.echo_guard_prompt(), Some("a, b, c, d"));
        options.guard_prompt_echo = false;
        assert_eq!(options.echo_guard_prompt(), None);
        assert_eq!(TranscribeOptions::default().echo_guard_prompt(), None);
    }
}

#[cfg(test)]
mod pianissimo_breakdown_tests {
    use super::{DictationTimings, PianissimoBreakdown};

    #[test]
    fn windows_are_summed_and_overhead_is_the_wait_minus_the_longest_round_trip() {
        // (tokens, preprocess, encode, decode, round_trip)
        let windows = [(5, 2, 30, 10, 50), (7, 3, 400, 12, 430)];
        let breakdown = PianissimoBreakdown::from_windows(windows, 500, 1, 0);
        assert_eq!(breakdown.windows, 2);
        assert_eq!(breakdown.tokens, 12);
        assert_eq!(breakdown.preprocess_ms, 5);
        assert_eq!(
            (breakdown.encode_ms_sum, breakdown.encode_ms_max),
            (430, 400)
        );
        assert_eq!((breakdown.decode_ms_sum, breakdown.decode_ms_max), (22, 12));
        assert_eq!(
            (breakdown.round_trip_ms_sum, breakdown.round_trip_ms_max),
            (480, 430)
        );
        assert_eq!(breakdown.wait_beyond_longest_window_ms, 70);
        assert_eq!(
            (breakdown.load_count_delta, breakdown.spawn_count_delta),
            (1, 0)
        );
    }

    #[test]
    fn a_failed_run_keeps_the_reload_and_crash_counts() {
        let breakdown = PianissimoBreakdown::from_windows([], 900, 1, 1);
        assert_eq!(breakdown.windows, 0);
        assert_eq!(breakdown.wait_beyond_longest_window_ms, 900);
        assert_eq!(
            (breakdown.load_count_delta, breakdown.spawn_count_delta),
            (1, 1)
        );
    }

    #[test]
    fn the_logged_shape_is_numbers_only_and_absent_for_whisper() {
        let value = serde_json::to_value(PianissimoBreakdown::default()).unwrap();
        let object = value.as_object().unwrap();
        assert!(object.values().all(|field| field.is_u64()));
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "decode_ms_max",
                "decode_ms_sum",
                "encode_ms_max",
                "encode_ms_sum",
                "load_count_delta",
                "preprocess_ms",
                "round_trip_ms_max",
                "round_trip_ms_sum",
                "spawn_count_delta",
                "tokens",
                "wait_beyond_longest_window_ms",
                "windows",
            ]
        );
        let whisper = serde_json::to_value(DictationTimings::default()).unwrap();
        assert!(whisper.get("pianissimo").is_none());
    }
}
