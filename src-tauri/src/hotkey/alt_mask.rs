//! Keeps Windows from treating an Alt shortcut as a bare Alt tap.
//!
//! `RegisterHotKey` swallows the shortcut's letter but not its Alt, so the
//! focused app sees Alt go down and up with no key between and opens its menu
//! (Notepad shows its key tips, a browser focuses its menu bar). The menu then
//! eats the next keystroke, which is the Ctrl+V that pastes the dictation.
//! Sending a key no program uses while Alt is held makes Windows count the Alt
//! press as part of a combination, the same trick AutoHotkey calls its menu
//! mask key.

/// One Alt hold is masked once. The masking key itself breaks Windows'
/// suppression of key repeat for the shortcut, so every repeat of the held
/// letter arrives as a new press; masking each of them would feed on itself
/// (about 30 presses a second for as long as the keys are held).
#[cfg(any(target_os = "windows", test))]
#[derive(Default)]
struct MaskLatch(std::sync::atomic::AtomicBool);

#[cfg(any(target_os = "windows", test))]
impl MaskLatch {
    /// True the first time since the last [`Self::release`].
    fn first_press(&self) -> bool {
        !self.0.swap(true, std::sync::atomic::Ordering::SeqCst)
    }

    fn release(&self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(target_os = "windows")]
static LATCH: MaskLatch = MaskLatch(std::sync::atomic::AtomicBool::new(false));

#[cfg(any(target_os = "windows", test))]
/// Whether `shortcut` (as the shortcut plugin or settings spell it) holds Alt.
pub(crate) fn shortcut_holds_alt(shortcut: &str) -> bool {
    let mut parts: Vec<String> = shortcut
        .split('+')
        .map(|part| part.trim().to_ascii_lowercase())
        .collect();
    // The last part is the key itself, not a modifier.
    parts.pop();
    parts
        .iter()
        .any(|part| matches!(part.as_str(), "alt" | "option" | "altgr"))
}

/// Tap an unassigned key (VK 0xE8) so the Alt held for `shortcut` is not
/// released as a lone Alt press. Does nothing for a shortcut without Alt.
#[cfg(target_os = "windows")]
pub(crate) fn mask_alt_menu_activation(shortcut: &str) {
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};

    if !shortcut_holds_alt(shortcut) || !LATCH.first_press() {
        return;
    }
    let result = Enigo::new(&Settings::default())
        .map_err(|error| error.to_string())
        .and_then(|mut enigo| {
            enigo
                .key(Key::Other(0xE8), Direction::Click)
                .map_err(|error| error.to_string())
        });
    if let Err(error) = result {
        tracing::warn!("Could not mask the Alt key for {shortcut}: {error}");
    }
}

/// The shortcut was released: the next press is a new Alt hold.
#[cfg(target_os = "windows")]
pub(crate) fn alt_released() {
    LATCH.release();
}

/// Only Windows has the lone-Alt problem.
#[cfg(not(target_os = "windows"))]
pub(crate) fn mask_alt_menu_activation(_shortcut: &str) {}

#[cfg(not(target_os = "windows"))]
pub(crate) fn alt_released() {}

#[cfg(test)]
mod tests {
    use super::{shortcut_holds_alt, MaskLatch};

    #[test]
    fn a_held_shortcut_is_masked_once_until_it_is_released() {
        let latch = MaskLatch::default();
        assert!(latch.first_press());
        for _ in 0..40 {
            assert!(!latch.first_press(), "repeats of the same hold");
        }
        latch.release();
        assert!(latch.first_press(), "a new hold is masked again");
    }

    #[test]
    fn alt_shortcuts_are_recognised_in_either_spelling() {
        for shortcut in [
            "Alt+S",
            "alt+KeyS",
            "Control+Alt+S",
            "Alt + Shift + KeyE",
            "Option+S",
        ] {
            assert!(shortcut_holds_alt(shortcut), "{shortcut}");
        }
    }

    #[test]
    fn other_shortcuts_are_left_alone() {
        for shortcut in ["Control+Shift+S", "F13", "Control+KeyS", "Shift+F20"] {
            assert!(!shortcut_holds_alt(shortcut), "{shortcut}");
        }
    }
}
