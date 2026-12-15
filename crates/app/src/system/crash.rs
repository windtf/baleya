//! Telling the user Baleya has to close, when there is no window to say it
//! in: the error happened before the window opened, or while drawing it.

/// Shows `message` in a system dialog and waits for the user to close it.
/// On Windows, release builds have no console, so this is the only way the
/// user learns why Baleya vanished. Elsewhere the message goes to the
/// terminal, and the next launch says what happened (see `logs::take_crash`).
pub fn show(message: &str) {
    eprintln!("{message}");
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
        };
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (text, title) = (wide(message), wide("Baleya"));
        // SAFETY: both strings are NUL-terminated UTF-16 that outlive the
        // call; a null owner window is allowed.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }
}
