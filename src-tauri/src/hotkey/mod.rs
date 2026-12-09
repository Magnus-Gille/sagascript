mod alt_mask;
pub mod configuration;
pub mod health;
mod registration;
pub(crate) mod startup;
pub(crate) mod transition;

#[cfg(target_os = "macos")]
mod macos_bare;

#[cfg(target_os = "windows")]
pub(crate) use alt_mask::mask_alt_menu_activation;
pub use health::{HotkeyHealth, HotkeyStatus, HotkeyStatusChange, OperationalHotkey};
pub(crate) use registration::NativeRegistrar;

#[cfg(target_os = "macos")]
pub use macos_bare::{bare_function_key_monitor_installed, install_bare_function_key_monitor};

#[derive(Clone, Copy)]
pub enum BareHotkeyState {
    Pressed,
    Released,
}
