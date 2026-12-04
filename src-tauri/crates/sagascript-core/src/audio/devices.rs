//! Input devices: what the machine offers and which one live dictation records from.
//!
//! The choice is a pure function over device names ([`choose_input`]) so it is
//! tested without audio hardware; [`list_input_devices`] and
//! [`resolve_input_device`] are the thin cpal layer around it.

use cpal::traits::{DeviceTrait, HostTrait};
use serde::Serialize;

/// One input device the audio host offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InputDeviceInfo {
    pub name: String,
    /// The system default input.
    pub is_default: bool,
}

/// How a configured `input_device` resolves against the devices present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputChoice {
    /// Use the system default input (nothing configured).
    SystemDefault,
    /// Use this device, which is present.
    Named(String),
    /// A device was configured but is not connected: use the system default.
    FallbackToDefault { missing: String },
}

/// Decide which input to open. An empty `configured` name means the system
/// default; a name that is not in `available` falls back to the default instead
/// of failing, so an unplugged headset never blocks dictation.
pub fn choose_input(configured: &str, available: &[String]) -> InputChoice {
    let wanted = configured.trim();
    if wanted.is_empty() {
        InputChoice::SystemDefault
    } else if available.iter().any(|name| name == wanted) {
        InputChoice::Named(wanted.to_string())
    } else {
        InputChoice::FallbackToDefault {
            missing: wanted.to_string(),
        }
    }
}

/// The input devices of the default audio host, the system default first.
pub fn list_input_devices() -> Vec<InputDeviceInfo> {
    let host = cpal::default_host();
    let default_name = host.default_input_device().and_then(|d| d.name().ok());
    let mut devices: Vec<InputDeviceInfo> = host
        .input_devices()
        .map(|devices| {
            devices
                .filter_map(|device| device.name().ok())
                .map(|name| InputDeviceInfo {
                    is_default: default_name.as_deref() == Some(name.as_str()),
                    name,
                })
                .collect()
        })
        .unwrap_or_default();
    devices.sort_by_key(|device| !device.is_default);
    dedupe_by_name(devices)
}

/// Two identical microphones share one name and cannot be told apart by name;
/// keep the first of each (the default, as the default sorts first).
fn dedupe_by_name(mut devices: Vec<InputDeviceInfo>) -> Vec<InputDeviceInfo> {
    let mut seen = std::collections::HashSet::new();
    devices.retain(|device| seen.insert(device.name.clone()));
    devices
}

/// Open the device `configured` names, or the system default when it is empty
/// or not connected. The caller logs a fallback.
pub(crate) fn resolve_input_device(configured: &str) -> (Option<cpal::Device>, InputChoice) {
    let host = cpal::default_host();
    // The common case (nothing configured) must not enumerate devices: this
    // runs on the hot path between the hotkey and the first audio.
    if configured.trim().is_empty() {
        return (host.default_input_device(), InputChoice::SystemDefault);
    }
    let devices: Vec<cpal::Device> = host
        .input_devices()
        .map(Iterator::collect)
        .unwrap_or_default();
    let names: Vec<String> = devices
        .iter()
        .filter_map(|device| device.name().ok())
        .collect();
    let choice = choose_input(configured, &names);
    let device = match &choice {
        InputChoice::Named(name) => devices
            .into_iter()
            .find(|device| device.name().ok().as_deref() == Some(name.as_str())),
        InputChoice::SystemDefault | InputChoice::FallbackToDefault { .. } => None,
    };
    (device.or_else(|| host.default_input_device()), choice)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn empty_name_is_the_system_default() {
        assert_eq!(
            choose_input("", &names(&["MacBook Microphone"])),
            InputChoice::SystemDefault
        );
        assert_eq!(
            choose_input("   ", &names(&["MacBook Microphone"])),
            InputChoice::SystemDefault
        );
    }

    #[test]
    fn a_connected_name_is_used() {
        assert_eq!(
            choose_input(
                "MacBook Microphone",
                &names(&["AirPods", "MacBook Microphone"])
            ),
            InputChoice::Named("MacBook Microphone".into())
        );
    }

    #[test]
    fn a_missing_name_falls_back_to_the_default_instead_of_failing() {
        assert_eq!(
            choose_input("Studio Mic", &names(&["MacBook Microphone"])),
            InputChoice::FallbackToDefault {
                missing: "Studio Mic".into()
            }
        );
    }

    #[test]
    fn identical_names_are_listed_once() {
        let device = |name: &str, is_default: bool| InputDeviceInfo {
            name: name.into(),
            is_default,
        };
        let listed = dedupe_by_name(vec![
            device("USB Mic", true),
            device("Built-in", false),
            device("USB Mic", false),
        ]);
        assert_eq!(
            listed,
            vec![device("USB Mic", true), device("Built-in", false)]
        );
    }

    #[test]
    fn names_match_exactly() {
        assert_eq!(
            choose_input("macbook microphone", &names(&["MacBook Microphone"])),
            InputChoice::FallbackToDefault {
                missing: "macbook microphone".into()
            }
        );
    }
}
