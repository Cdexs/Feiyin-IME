//! Windows Text Injection using SendInput and Clipboard

use anyhow::{anyhow, Result};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_KEYBOARD, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VIRTUAL_KEY, VK_CONTROL,
    VK_V,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FocusLostDuringInjectionError {
    expected: usize,
    actual: usize,
}

impl std::fmt::Display for FocusLostDuringInjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "target window lost focus during injection (expected={}, actual={})",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for FocusLostDuringInjectionError {}

fn focus_lost_for_window(expected_window: usize, current_window: usize) -> bool {
    expected_window != 0 && current_window != expected_window
}

fn ensure_window_focused(expected_window: usize) -> Result<()> {
    if expected_window == 0 {
        return Ok(());
    }
    let current = super::event_loop::foreground_window_id();
    if focus_lost_for_window(expected_window, current) {
        return Err(FocusLostDuringInjectionError {
            expected: expected_window,
            actual: current,
        }
        .into());
    }
    Ok(())
}

/// Inject text into the currently focused input field.
pub fn inject_text(text: &str, use_clipboard: bool, delay_ms: u64) -> Result<()> {
    inject_text_for_window(text, use_clipboard, delay_ms, 0)
}

/// Inject text only while `expected_window` (if non-zero) stays in the foreground.
pub fn inject_text_for_window(
    text: &str,
    use_clipboard: bool,
    delay_ms: u64,
    expected_window: usize,
) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    ensure_window_focused(expected_window)?;
    if use_clipboard {
        match inject_via_clipboard(text, delay_ms, expected_window) {
            Ok(_) => return Ok(()),
            Err(e) => {
                if e.is::<FocusLostDuringInjectionError>() {
                    return Err(e);
                }
                log::warn!(
                    "Clipboard injection failed: {}, falling back to SendInput",
                    e
                );
            }
        }
    }
    inject_via_send_input(text, expected_window)
}

/// Copy text to system clipboard (alias for main.rs compatibility)
pub fn copy_text_to_clipboard(text: &str) -> Result<()> {
    set_clipboard_text(text)
}

fn inject_via_clipboard(text: &str, delay_ms: u64, expected_window: usize) -> Result<()> {
    ensure_window_focused(expected_window)?;
    let old_content = get_clipboard_text();
    set_clipboard_text(text)?;
    std::thread::sleep(std::time::Duration::from_millis(50));
    if let Err(err) = ensure_window_focused(expected_window) {
        if let Some(old) = old_content {
            let _ = set_clipboard_text(&old);
        }
        return Err(err);
    }
    let send_result = send_ctrl_v();
    if send_result.is_ok() {
        std::thread::sleep(std::time::Duration::from_millis(delay_ms.max(50)));
    }
    if let Some(old) = old_content {
        let _ = set_clipboard_text(&old);
    }
    send_result
}

fn set_clipboard_text(text: &str) -> Result<()> {
    let wide: Vec<u16> = OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let byte_len = wide.len() * 2;

    unsafe {
        OpenClipboard(HWND::default())?;

        if EmptyClipboard().is_err() {
            let _ = CloseClipboard();
            return Err(anyhow!("EmptyClipboard failed"));
        }

        let hglobal = GlobalAlloc(GMEM_MOVEABLE, byte_len).map_err(|e| {
            let _ = CloseClipboard();
            anyhow!("GlobalAlloc failed: {}", e)
        })?;

        let ptr = GlobalLock(hglobal) as *mut u16;
        if ptr.is_null() {
            let _ = CloseClipboard();
            return Err(anyhow!("GlobalLock returned null"));
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(hglobal);

        // CF_UNICODETEXT = 13
        if SetClipboardData(13, HANDLE(hglobal.0)).is_err() {
            let _ = CloseClipboard();
            return Err(anyhow!("SetClipboardData failed"));
        }
        CloseClipboard()?;
    }
    Ok(())
}

fn get_clipboard_text() -> Option<String> {
    unsafe {
        OpenClipboard(HWND::default()).ok()?;
        let handle = GetClipboardData(13).ok()?;
        let hglobal: HGLOBAL = std::mem::transmute(handle);
        let ptr = GlobalLock(hglobal) as *const u16;
        if ptr.is_null() {
            let _ = CloseClipboard();
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(hglobal);
        let _ = CloseClipboard();
        Some(text)
    }
}

fn send_ctrl_v() -> Result<()> {
    let inputs = [
        make_vk_input(VK_CONTROL.0, false),
        make_vk_input(VK_V.0, false),
        make_vk_input(VK_V.0, true),
        make_vk_input(VK_CONTROL.0, true),
    ];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(anyhow!(
            "SendInput(Ctrl+V) inserted 0 events (blocked by UIPI or focus loss)"
        ));
    }
    Ok(())
}

fn make_vk_input(vk: u16, key_up: bool) -> INPUT {
    let mut input = INPUT {
        r#type: INPUT_KEYBOARD,
        ..Default::default()
    };
    input.Anonymous.ki.wVk = VIRTUAL_KEY(vk);
    if key_up {
        input.Anonymous.ki.dwFlags = KEYEVENTF_KEYUP;
    }
    input
}

fn inject_via_send_input(text: &str, expected_window: usize) -> Result<()> {
    ensure_window_focused(expected_window)?;
    let inputs: Vec<INPUT> = text
        .encode_utf16()
        .flat_map(|wc| {
            let mut down = INPUT {
                r#type: INPUT_KEYBOARD,
                ..Default::default()
            };
            let mut up = INPUT {
                r#type: INPUT_KEYBOARD,
                ..Default::default()
            };
            down.Anonymous.ki.wScan = wc;
            down.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE;
            up.Anonymous.ki.wScan = wc;
            up.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
            [down, up]
        })
        .collect();

    if !inputs.is_empty() {
        let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            return Err(anyhow!(
                "SendInput(Unicode) inserted 0 events (blocked by UIPI or focus loss)"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_lost_for_window_truth_table() {
        assert!(!focus_lost_for_window(0, 0));
        assert!(!focus_lost_for_window(0, 123));
        assert!(!focus_lost_for_window(123, 123));
        assert!(focus_lost_for_window(123, 0));
        assert!(focus_lost_for_window(123, 456));
    }

    #[test]
    fn focus_lost_error_downcasts_cleanly() {
        let err: anyhow::Error = FocusLostDuringInjectionError {
            expected: 100,
            actual: 200,
        }
        .into();
        assert!(err.is::<FocusLostDuringInjectionError>());
        assert!(err.to_string().contains("expected=100, actual=200"));
    }
}
