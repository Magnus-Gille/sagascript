//! `sagascript devices`: the microphones live dictation can record from.

use clap::Args;
use sagascript_core::audio::devices::{choose_input, list_input_devices, InputChoice};
use sagascript_core::error::DictationError;
use serde::Serialize;

use crate::output::{outln, Out};

#[derive(Args)]
pub struct DevicesArgs {
    /// Machine-readable JSON on stdout
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
struct DevicesReport {
    schema_version: u8,
    devices: Vec<DeviceRow>,
    /// The `input_device` setting; empty = the system default.
    configured: String,
    /// What the next dictation records from: `system_default`, `configured`
    /// or `fallback_to_default` (the configured device is not connected).
    resolution: &'static str,
}

#[derive(Serialize)]
struct DeviceRow {
    name: String,
    is_default: bool,
    selected: bool,
}

fn build_report(
    configured: &str,
    devices: Vec<sagascript_core::audio::devices::InputDeviceInfo>,
) -> DevicesReport {
    let names: Vec<String> = devices.iter().map(|d| d.name.clone()).collect();
    let choice = choose_input(configured, &names);
    let (resolution, selected_name) = match &choice {
        InputChoice::SystemDefault | InputChoice::FallbackToDefault { .. } => {
            let default = devices
                .iter()
                .find(|d| d.is_default)
                .map(|d| d.name.clone());
            let resolution = if matches!(choice, InputChoice::SystemDefault) {
                "system_default"
            } else {
                "fallback_to_default"
            };
            (resolution, default)
        }
        InputChoice::Named(name) => ("configured", Some(name.clone())),
    };
    DevicesReport {
        schema_version: 1,
        configured: configured.trim().to_string(),
        resolution,
        devices: devices
            .into_iter()
            .map(|d| DeviceRow {
                selected: selected_name.as_deref() == Some(d.name.as_str()),
                is_default: d.is_default,
                name: d.name,
            })
            .collect(),
    }
}

pub fn run(args: DevicesArgs, out: &Out) -> Result<(), DictationError> {
    let stored = sagascript_core::machine::load();
    let report = build_report(&stored.input_device, list_input_devices());
    if args.json {
        out.json(&report)?;
        return Ok(());
    }
    if report.devices.is_empty() {
        outln!(out, "No input devices found.")?;
        return Ok(());
    }
    for device in &report.devices {
        let mut marks = Vec::new();
        if device.is_default {
            marks.push("system default");
        }
        if device.selected {
            marks.push("used for dictation");
        }
        if marks.is_empty() {
            outln!(out, "{}", device.name)?;
        } else {
            outln!(out, "{}  [{}]", device.name, marks.join(", "))?;
        }
    }
    if report.resolution == "fallback_to_default" {
        outln!(
            out,
            "The configured input_device is not connected; dictation uses the system default."
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sagascript_core::audio::devices::InputDeviceInfo;

    fn devices() -> Vec<InputDeviceInfo> {
        vec![
            InputDeviceInfo {
                name: "AirPods".into(),
                is_default: true,
            },
            InputDeviceInfo {
                name: "MacBook Microphone".into(),
                is_default: false,
            },
        ]
    }

    #[test]
    fn empty_setting_selects_the_system_default() {
        let report = build_report("", devices());
        assert_eq!(report.resolution, "system_default");
        assert!(report.devices[0].selected && !report.devices[1].selected);
    }

    #[test]
    fn a_configured_name_selects_that_device() {
        let report = build_report("MacBook Microphone", devices());
        assert_eq!(report.resolution, "configured");
        assert!(!report.devices[0].selected && report.devices[1].selected);
    }

    #[test]
    fn a_missing_name_reports_the_fallback() {
        let report = build_report("Studio Mic", devices());
        assert_eq!(report.resolution, "fallback_to_default");
        assert!(report.devices[0].selected);
    }
}
