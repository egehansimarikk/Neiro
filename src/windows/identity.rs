//! Neiro's identity for the taskbar and the media flyout.
use ::windows::{Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID, core::HSTRING};

use crate::platform::APP_ID;

/// Gives this process Neiro's AppUserModelID. Call it before any window, tray icon or media
/// session exists: they take the ID the process has when they are made.
#[allow(unsafe_code)]
pub fn set() -> ::windows::core::Result<()> {
    let id = HSTRING::from(APP_ID);
    // SAFETY: the argument is a valid, NUL-terminated UTF-16 string that outlives the call, and
    // Windows copies it.
    unsafe { SetCurrentProcessExplicitAppUserModelID(&id) }
}
