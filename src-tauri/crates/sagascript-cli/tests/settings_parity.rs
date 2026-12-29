//! CLI side of the CLI/app parity table (#373): every row of
//! `sagascript_core::test_support::settings_ops_table` is run through the real
//! `sagascript config` against a settings file of its own, and the persisted
//! settings are compared with what the shared core operation leaves.
//!
//! The app runs the same table through its setters (`commands/persist_parity_tests.rs`
//! in the app crate), so the two surfaces are equal to each other through core
//! without the app depending on this crate. Settings are the user's state: each
//! row has its own temporary file and directory, set on the child's environment
//! only (ADR 0004, rule 5).

use std::process::Command;

use sagascript_core::settings::store;
use sagascript_core::settings::SCHEMA_VERSION;
use sagascript_core::test_support::settings_ops_table::{
    assert_persisted, cases, differing_fields, Case, Op, ProfileEdit, Surface,
};
use sagascript_testsupport::{fake_settings, isolated_cli_env};

/// The arguments of `sagascript` that mean `op`.
fn args(op: &Op) -> Vec<String> {
    let set =
        |key: &str, value: String| vec!["config".to_string(), "set".into(), key.to_string(), value];
    match op {
        Op::Language(language) => set("language", language.id().into()),
        Op::WhisperModel(model) => set("whisper_model", model.id().into()),
        Op::AutoSelectModel(enabled) => set("auto_select_model", enabled.to_string()),
        Op::PianissimoDictation(enabled) => set("pianissimo_dictation", enabled.to_string()),
        Op::PianissimoGlossaryBoost(enabled) => {
            set("pianissimo_glossary_boost", enabled.to_string())
        }
        Op::AutoPaste { enabled, .. } => set("auto_paste", enabled.to_string()),
        Op::VadEnabled(enabled) => set("vad_enabled", enabled.to_string()),
        Op::ShowOverlay(enabled) => set("show_overlay", enabled.to_string()),
        Op::BeamSize(beam) => set("beam_size", beam.to_string()),
        Op::TemperatureFallback(enabled) => set("temperature_fallback", enabled.to_string()),
        Op::EnginePrewarm(mode) => set("engine_prewarm", mode.id().into()),
        Op::EngineIdleUnloadMinutes(minutes) => {
            set("engine_idle_unload_minutes", minutes.to_string())
        }
        Op::RecordingQuality(quality) => set("recording_quality", quality.id().into()),
        Op::RecordingSource(source) => set("recording_source", source.id().into()),
        Op::RecordingDirectory(directory) => set("recording_directory", directory.clone()),
        Op::RecordingChannelPair(first, second) => {
            set("recording_channel_pair", format!("{first}-{second}"))
        }
        Op::FileTranscriptionModel(choice) => set("file_transcription_model", choice.id().into()),
        Op::HotkeyMode(mode) => set("hotkey_mode", mode.id().into()),
        Op::Hotkey(shortcut) => set("hotkey", (*shortcut).into()),
        Op::Profiles(edit) => {
            let mut args: Vec<String> = ["config", "profiles"].map(String::from).into();
            let mut flag = |name: &str, value: &str| {
                args.push(format!("--{name}"));
                args.push(value.to_string());
            };
            match edit {
                ProfileEdit::Create {
                    id,
                    name,
                    shortcut,
                    language,
                    model,
                } => {
                    flag("name", name);
                    flag("hotkey", shortcut);
                    flag("language", language.id());
                    if let Some(model) = model {
                        flag("model", model.id());
                    }
                    args.splice(2..2, ["create".to_string(), (*id).to_string()]);
                }
                ProfileEdit::Update {
                    id,
                    shortcut,
                    language,
                    model,
                } => {
                    if let Some(shortcut) = shortcut {
                        flag("hotkey", shortcut);
                    }
                    if let Some(language) = language {
                        flag("language", language.id());
                    }
                    if let Some(model) = model {
                        flag("model", model.id());
                    }
                    args.splice(2..2, ["update".to_string(), (*id).to_string()]);
                }
                ProfileEdit::Remove { id } => {
                    args.extend(["remove".to_string(), (*id).to_string()]);
                }
            }
            args
        }
        Op::ProfileModel { id, model } => {
            ["config", "profiles", "update", id, "--model", model.id()]
                .map(String::from)
                .into()
        }
        Op::DictionaryAdd {
            profile,
            term,
            aliases,
        } => {
            let mut args: Vec<String> = ["glossary", "add", term, "--profile", profile]
                .map(String::from)
                .into();
            for alias in *aliases {
                args.extend(["--alias".to_string(), alias.to_string()]);
            }
            args
        }
        Op::InitialPrompt(text) => set("initial_prompt", (*text).into()),
        Op::Reset(key) => ["config", "reset", key].map(String::from).into(),
    }
}

/// Run one row; returns the CLI's verdict.
fn run(case: &Case) {
    let settings = fake_settings();
    std::fs::write(settings.path(), case.file_text()).expect("write the starting settings");
    let before = store::load_from(settings.path());

    let mut command = Command::new(env!("CARGO_BIN_EXE_sagascript"));
    isolated_cli_env(&mut command, settings.path());
    // Every user directory points into the temp dir as well, so nothing
    // outside it can be read or written.
    let home = settings.dir().join("home");
    std::fs::create_dir_all(&home).expect("create isolated home");
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
    ] {
        command.env(key, &home);
    }
    let output = command
        .args(args(&case.op))
        .output()
        .expect("run the sagascript CLI");
    let ran = if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    };
    let after = store::load_from(settings.path());
    assert_persisted(case, Surface::Cli, ran, &before, &after);
}

#[test]
fn every_operation_persists_what_the_shared_operation_leaves() {
    let table = cases();
    assert!(table.len() > 40, "the table is {} rows", table.len());
    for case in &table {
        run(case);
    }
}

/// A row that starts from the file of an older release is only worth having if
/// the file has steps pending and loads as the settings the table starts from:
/// the surface runs the steps when it writes, and ends where the operation on
/// those settings ends.
#[test]
fn a_legacy_file_has_steps_pending_and_loads_as_its_start() {
    let mut files = 0;
    for case in cases() {
        let Some(text) = &case.legacy_file else {
            continue;
        };
        files += 1;
        let raw: serde_json::Value = serde_json::from_str(text).expect("the file is JSON");
        let pending_profile_models = raw["profile_models"] == serde_json::json!({});
        let pending_dictionaries =
            raw["profile_glossary_migrated"] == serde_json::Value::Bool(false);
        let newer = raw["schema_version"]
            .as_u64()
            .is_some_and(|version| version > u64::from(SCHEMA_VERSION));
        assert!(
            pending_profile_models || pending_dictionaries || newer,
            "{}: nothing is pending in {text}",
            case.name
        );

        let settings = fake_settings();
        std::fs::write(settings.path(), text).expect("write the legacy file");
        let loaded = store::load_from(settings.path());
        assert_eq!(
            differing_fields(&loaded, &case.start),
            Vec::<String>::new(),
            "{}: the file does not load as the table's start",
            case.name
        );
        assert_eq!(loaded.schema_version, SCHEMA_VERSION, "{}", case.name);
    }
    assert!(files >= 3, "the table has {files} legacy files");
}

fn run_raw(settings: &sagascript_testsupport::FakeSettings, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sagascript"));
    isolated_cli_env(&mut command, settings.path());
    let home = settings.dir().join("home");
    std::fs::create_dir_all(&home).expect("create isolated home");
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
    ] {
        command.env(key, &home);
    }
    command.args(args).output().expect("run the sagascript CLI")
}

#[test]
fn profiles_create_defaults_name_copies_dictionary_and_list_shows_count() {
    use sagascript_core::models::Language;
    use sagascript_core::test_support::settings_ops_table::english;

    let settings = fake_settings();
    let mut start = english();
    start.language = Language::Swedish;
    start.hotkey_profiles[0].language = Language::Swedish;
    start.profile_glossaries.insert(
        "default".into(),
        "OpenRouter = open router\nSagascript".into(),
    );
    std::fs::write(
        settings.path(),
        serde_json::to_string_pretty(&start).expect("serialize settings"),
    )
    .expect("write settings");

    // Create a second Swedish profile without --name and copying the dictionary.
    let output = run_raw(
        &settings,
        &[
            "config",
            "profiles",
            "create",
            "sv2",
            "--language",
            "sv",
            "--hotkey",
            "Control+Alt+S",
            "--copy-dictionary-from",
            "default",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "create failed:\n{stderr}");
    assert!(
        !stderr.contains("replacement rules may not fit"),
        "{stderr}"
    );

    let after = store::load_from(settings.path());
    let sv2 = after.dictation_profile("sv2").expect("sv2 exists");
    assert_eq!(sv2.name, "Swedish");
    assert_eq!(
        after.profile_glossaries.get("sv2").map(String::as_str),
        Some("OpenRouter = open router\nSagascript")
    );

    // Cross-language copy warns on stderr and still preserves the source dictionary.
    let output = run_raw(
        &settings,
        &[
            "config",
            "profiles",
            "create",
            "en1",
            "--language",
            "en",
            "--hotkey",
            "Control+Alt+E",
            "--copy-dictionary-from",
            "default",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "en1 create failed:\n{stderr}");
    assert!(stderr.contains("replacement rules may not fit"), "{stderr}");

    // `config profiles list` shows DICTIONARY count column.
    let output = run_raw(&settings, &["config", "profiles", "list"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(
        stdout.lines().next().unwrap_or("").contains("DICTIONARY"),
        "{stdout}"
    );
    let sv2_line = stdout
        .lines()
        .find(|line| line.starts_with("sv2 "))
        .expect("sv2 row");
    assert!(sv2_line.trim_end().ends_with(" 2"), "{sv2_line}");
}

#[test]
fn profiles_update_language_is_refused_with_actionable_hint() {
    use sagascript_core::test_support::settings_ops_table::english;

    let settings = fake_settings();
    let start = english();
    std::fs::write(
        settings.path(),
        serde_json::to_string_pretty(&start).expect("serialize settings"),
    )
    .expect("write settings");

    let output = run_raw(
        &settings,
        &[
            "config",
            "profiles",
            "update",
            "default",
            "--language",
            "sv",
        ],
    );
    assert!(!output.status.success(), "language change must be rejected");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("locked to English"), "{stderr}");
    assert!(
        stderr.contains("sagascript config profiles create"),
        "{stderr}"
    );

    let after = store::load_from(settings.path());
    assert_eq!(
        after.default_profile().language,
        start.default_profile().language
    );
}
