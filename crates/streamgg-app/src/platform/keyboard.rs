//! Whether the key being handled right now is on the numeric keypad. gpui's keystrokes carry the
//! key and not where it is, so a keypad digit reads as the digit; the OS still knows for the event
//! it is delivering. Recording a shortcut asks, so `Num1` can be bound.

/// Whether the key event being handled is the keypad's `digit` (0 to 9). False off the main
/// thread and when the OS has no key event at hand (tests).
#[cfg(target_os = "macos")]
pub fn on_keypad(digit: u8) -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSEventType};
    // kVK_ANSI_Keypad0 … kVK_ANSI_Keypad9 (Carbon `Events.h`).
    const CODES: [u16; 10] = [0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5B, 0x5C];
    let (Some(code), Some(mtm)) = (CODES.get(usize::from(digit)), MainThreadMarker::new()) else {
        return false;
    };
    NSApplication::sharedApplication(mtm)
        .currentEvent()
        .is_some_and(|event| event.r#type() == NSEventType::KeyDown && event.keyCode() == *code)
}

/// Whether the key event being handled is the keypad's `digit` (0 to 9): Windows keeps the key
/// state of the message being handled (`GetKeyState`), so this is the keypad key itself.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn on_keypad(digit: u8) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetKeyState(key: i32) -> i16;
    }
    const VK_NUMPAD0: i32 = 0x60;
    if digit > 9 {
        return false;
    }
    // SAFETY: a question about this thread's keyboard state; no pointer is passed.
    unsafe { GetKeyState(VK_NUMPAD0 + i32::from(digit)) < 0 }
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn on_keypad(_digit: u8) -> bool {
    false
}
