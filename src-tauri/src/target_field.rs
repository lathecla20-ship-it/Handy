//! Smart target-field detection, real-time streaming insertion, and target
//! persistence across window/tab switches.
//!
//! Workflow:
//! - On dictation start (`Ctrl + Space`), `capture_at_start()` inspects the
//!   currently focused UI element (Windows UI Automation + Win32 caret check):
//!   - **Case A (`EditableField`)**: an editable text field is focused. Handy
//!     stays completely invisible (no floating overlay), streams committed
//!     transcription chunks directly into that saved field in real time (even if
//!     the user clicks elsewhere or switches windows/tabs), and on stop
//!     finishes any remaining text and presses `Enter` to submit/confirm.
//!   - **Case B (`NoTargetField`)**: no editable text field is focused. Handy
//!     shows its visible floating overlay with live transcription, and on stop
//!     copies the final text to the clipboard so the user can paste it manually
//!     with `Ctrl + V`.

use log::{debug, info, warn};
use std::sync::Mutex;

/// Active dictation routing mode determined when the shortcut is pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DictationTargetMode {
    /// Case A: an editable text field was focused at start.
    EditableField,
    /// Case B: no editable text field was focused at start.
    NoTargetField,
}

#[derive(Debug, Default)]
struct SessionState {
    mode: Option<DictationTargetMode>,
    /// Prefix of committed text that has already been injected into the saved
    /// target field during the current streaming session.
    streamed_committed: String,
}

static SESSION: Mutex<SessionState> = Mutex::new(SessionState {
    mode: None,
    streamed_committed: String::new(),
});

/// Pure helper: given what we already injected (`already_sent`) and the latest
/// append-only `committed` string from the live stream, returns the new suffix
/// that should be typed now (if any).
pub(crate) fn compute_stream_delta(already_sent: &str, committed: &str) -> Option<String> {
    if committed.len() <= already_sent.len() {
        return None;
    }
    if let Some(suffix) = committed.strip_prefix(already_sent) {
        if suffix.is_empty() {
            None
        } else {
            Some(suffix.to_string())
        }
    } else {
        // Rare revision of committed prefix: wait for finalization to reconcile.
        None
    }
}

/// Pure helper: reconciles what was already streamed (`already_sent`) against
/// the finalized `final_text`. Returns `(backspaces_needed, text_to_insert)`.
pub(crate) fn compute_final_diff(already_sent: &str, final_text: &str) -> (usize, String) {
    if already_sent.is_empty() {
        return (0, final_text.to_string());
    }
    if let Some(suffix) = final_text.strip_prefix(already_sent) {
        return (0, suffix.to_string());
    }

    // Find longest common prefix by Unicode scalar value so backspaces match
    // character count accurately.
    let mut common_bytes = 0usize;
    let mut common_chars = 0usize;
    for (a, b) in already_sent.chars().zip(final_text.chars()) {
        if a == b {
            common_bytes += a.len_utf8();
            common_chars += 1;
        } else {
            break;
        }
    }
    let already_chars = already_sent.chars().count();
    let backspaces = already_chars.saturating_sub(common_chars);
    let remainder = final_text[common_bytes..].to_string();
    (backspaces, remainder)
}

/// Captures the currently focused editable text field (if any) at dictation
/// start and stores the session mode.
pub fn capture_at_start() -> DictationTargetMode {
    let has_target = platform::capture_target();
    let mode = if has_target {
        DictationTargetMode::EditableField
    } else {
        DictationTargetMode::NoTargetField
    };

    if let Ok(mut state) = SESSION.lock() {
        state.mode = Some(mode);
        state.streamed_committed.clear();
    }

    info!("Dictation target detection result: {:?}", mode);
    mode
}

/// Returns the active session's target mode, defaulting to `NoTargetField`.
pub fn current_mode() -> DictationTargetMode {
    SESSION
        .lock()
        .ok()
        .and_then(|s| s.mode)
        .unwrap_or(DictationTargetMode::NoTargetField)
}

/// Returns `true` when the active session is in Case A (invisible background
/// dictation into a captured editable field).
pub fn is_invisible_mode() -> bool {
    current_mode() == DictationTargetMode::EditableField
}

/// Called from `emit_stream_text` as live committed text grows. In Case A,
/// streams the newly committed delta directly into the saved target field.
pub fn on_stream_committed(committed: &str) {
    let delta = {
        let Ok(mut state) = SESSION.lock() else {
            return;
        };
        if state.mode != Some(DictationTargetMode::EditableField) {
            return;
        }
        let Some(delta) = compute_stream_delta(&state.streamed_committed, committed) else {
            return;
        };
        state.streamed_committed.push_str(&delta);
        delta
    };

    debug!(
        "Streaming {} chars into saved target field",
        delta.chars().count()
    );
    if let Err(e) = platform::inject_live_chunk(&delta) {
        warn!("Failed to stream chunk into saved target field: {e}");
    }
}

/// Finalizes Case A: reconciles any unstreamed tail (or post-processed edits)
/// into the saved target field and presses `Enter` to confirm/send.
pub fn finalize_and_submit(final_text: &str) -> Result<(), String> {
    let already_sent = {
        let Ok(mut state) = SESSION.lock() else {
            return Err("Target session state lock poisoned".to_string());
        };
        let sent = std::mem::take(&mut state.streamed_committed);
        state.mode = None;
        sent
    };

    let (backspaces, remainder) = compute_final_diff(&already_sent, final_text);
    info!(
        "Finalizing saved target field: backspaces={}, remainder_chars={}, auto_enter=true",
        backspaces,
        remainder.chars().count()
    );

    let res = platform::finalize_target(backspaces, &remainder, true);
    platform::clear_target();
    res
}

/// Clears any saved target state (used on cancellation, empty audio, or errors).
pub fn clear() {
    if let Ok(mut state) = SESSION.lock() {
        state.mode = None;
        state.streamed_committed.clear();
    }
    platform::clear_target();
}

#[cfg(target_os = "windows")]
mod platform {
    use log::{debug, warn};
    use std::sync::{mpsc, OnceLock};
    use std::thread;
    use std::time::Duration;
    use windows::core::BSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationValuePattern,
        UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId,
        UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_HeaderItemControlTypeId,
        UIA_HyperlinkControlTypeId, UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId,
        UIA_ProgressBarControlTypeId, UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId,
        UIA_SliderControlTypeId, UIA_SpinnerControlTypeId, UIA_TabItemControlTypeId,
        UIA_TextEditPatternId, UIA_TreeItemControlTypeId, UIA_ValuePatternId,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
        VIRTUAL_KEY, VK_BACK, VK_RETURN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
        IsWindow, SetForegroundWindow, ASFW_ANY, GUITHREADINFO,
    };

    struct CapturedTarget {
        top_hwnd: HWND,
        element: Option<IUIAutomationElement>,
        is_plain_edit: bool,
    }

    enum WorkerCmd {
        Capture {
            reply: mpsc::SyncSender<bool>,
        },
        InjectLive {
            text: String,
            reply: mpsc::SyncSender<Result<(), String>>,
        },
        Finalize {
            backspaces: usize,
            text: String,
            press_enter: bool,
            reply: mpsc::SyncSender<Result<(), String>>,
        },
        Clear,
    }

    static WORKER: OnceLock<mpsc::Sender<WorkerCmd>> = OnceLock::new();

    fn worker_tx() -> &'static mpsc::Sender<WorkerCmd> {
        WORKER.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<WorkerCmd>();
            thread::Builder::new()
                .name("handy-target-field-uia".into())
                .spawn(move || run_worker(rx))
                .expect("failed to spawn Windows UIA target field worker");
            tx
        })
    }

    fn run_worker(rx: mpsc::Receiver<WorkerCmd>) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }

        let automation: Option<IUIAutomation> = unsafe {
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
        };
        if automation.is_none() {
            warn!("Failed to initialize Windows IUIAutomation; falling back to caret detection");
        }

        let mut active_target: Option<CapturedTarget> = None;

        while let Ok(cmd) = rx.recv() {
            match cmd {
                WorkerCmd::Capture { reply } => {
                    active_target = unsafe { detect_focused_editable(automation.as_ref()) };
                    let found = active_target.is_some();
                    let _ = reply.send(found);
                }
                WorkerCmd::InjectLive { text, reply } => {
                    let res = match active_target.as_ref() {
                        Some(target) => unsafe { inject_into_target(target, 0, &text, false) },
                        None => Err("No active target field captured".to_string()),
                    };
                    let _ = reply.send(res);
                }
                WorkerCmd::Finalize {
                    backspaces,
                    text,
                    press_enter,
                    reply,
                } => {
                    let res = match active_target.as_ref() {
                        Some(target) => unsafe {
                            inject_into_target(target, backspaces, &text, press_enter)
                        },
                        None => Err("No active target field captured".to_string()),
                    };
                    active_target = None;
                    let _ = reply.send(res);
                }
                WorkerCmd::Clear => {
                    active_target = None;
                }
            }
        }
    }

    unsafe fn is_non_text_control(control_type: i32) -> bool {
        control_type == UIA_ButtonControlTypeId.0
            || control_type == UIA_CheckBoxControlTypeId.0
            || control_type == UIA_RadioButtonControlTypeId.0
            || control_type == UIA_SliderControlTypeId.0
            || control_type == UIA_ScrollBarControlTypeId.0
            || control_type == UIA_SpinnerControlTypeId.0
            || control_type == UIA_ProgressBarControlTypeId.0
            || control_type == UIA_TabItemControlTypeId.0
            || control_type == UIA_MenuItemControlTypeId.0
            || control_type == UIA_ListItemControlTypeId.0
            || control_type == UIA_TreeItemControlTypeId.0
            || control_type == UIA_HyperlinkControlTypeId.0
            || control_type == UIA_HeaderItemControlTypeId.0
    }

    unsafe fn detect_focused_editable(
        automation: Option<&IUIAutomation>,
    ) -> Option<CapturedTarget> {
        let top_hwnd = GetForegroundWindow();
        if top_hwnd.0.is_null() || !IsWindow(Some(top_hwnd)).as_bool() {
            return None;
        }

        // Check Win32 GUI thread info for an active caret as a secondary signal.
        let fg_thread = GetWindowThreadProcessId(top_hwnd, None);
        let mut gui_info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let has_caret = GetGUIThreadInfo(fg_thread, &mut gui_info).is_ok()
            && !gui_info.hwndCaret.0.is_null()
            && IsWindow(Some(gui_info.hwndCaret)).as_bool();

        if let Some(uia) = automation {
            if let Ok(element) = uia.GetFocusedElement() {
                let enabled = element
                    .CurrentIsEnabled()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                if !enabled {
                    debug!("Focused UIA element is disabled");
                    return None;
                }

                let control_type = element
                    .CurrentControlType()
                    .map(|ct| ct.0)
                    .unwrap_or_default();
                let focusable = element
                    .CurrentIsKeyboardFocusable()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);

                let value_pattern = element
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .ok();
                let is_read_only = value_pattern
                    .as_ref()
                    .and_then(|vp| vp.CurrentIsReadOnly().ok())
                    .map(|b| b.as_bool())
                    .unwrap_or(false);

                if is_read_only {
                    debug!("Focused UIA element is read-only (control_type={control_type})");
                    return None;
                }

                let has_text_edit_pattern = element
                    .GetCurrentPattern(UIA_TextEditPatternId)
                    .is_ok();

                let aria_role = element
                    .CurrentAriaRole()
                    .map(|r| r.to_string().to_lowercase())
                    .unwrap_or_default();
                let is_aria_textbox = matches!(
                    aria_role.as_str(),
                    "textbox" | "searchbox" | "combobox"
                );

                let is_plain_edit = control_type == UIA_EditControlTypeId.0;
                let is_editable_doc = control_type == UIA_DocumentControlTypeId.0
                    && (has_text_edit_pattern
                        || has_caret
                        || value_pattern.is_some()
                        || is_aria_textbox);
                let is_editable_combo =
                    control_type == UIA_ComboBoxControlTypeId.0 && value_pattern.is_some();
                let is_writable_value = value_pattern.is_some()
                    && focusable
                    && !is_non_text_control(control_type);

                let editable = is_plain_edit
                    || is_aria_textbox
                    || is_editable_doc
                    || is_editable_combo
                    || has_text_edit_pattern
                    || is_writable_value
                    || (has_caret && !is_non_text_control(control_type));

                debug!(
                    "UIA focused element check: control_type={}, aria_role='{}', focusable={}, text_edit={}, value_pat={}, caret={} => editable={}",
                    control_type,
                    aria_role,
                    focusable,
                    has_text_edit_pattern,
                    value_pattern.is_some(),
                    has_caret,
                    editable
                );

                if editable {
                    return Some(CapturedTarget {
                        top_hwnd,
                        element: Some(element),
                        is_plain_edit,
                    });
                }
                return None;
            }
        }

        // Fallback when UIA is unavailable: trust native Win32 caret presence.
        if has_caret {
            debug!("Detected editable target via Win32 caret fallback");
            return Some(CapturedTarget {
                top_hwnd,
                element: None,
                is_plain_edit: false,
            });
        }

        None
    }

    unsafe fn send_unicode_text(text: &str) {
        if text.is_empty() {
            return;
        }
        let mut inputs: Vec<INPUT> = Vec::with_capacity(text.len() * 2);
        for unit in text.encode_utf16() {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }

    unsafe fn send_vk(vk: VIRTUAL_KEY, count: usize) {
        if count == 0 {
            return;
        }
        let mut inputs: Vec<INPUT> = Vec::with_capacity(count * 2);
        for _ in 0..count {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: Default::default(),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }

    /// Tries true background append via UIA `ValuePattern` without touching
    /// window focus. Only used for plain single-value edit controls during live
    /// streaming when the user has switched to another window.
    unsafe fn try_background_value_append(target: &CapturedTarget, delta: &str) -> bool {
        if !target.is_plain_edit {
            return false;
        }
        let Some(element) = target.element.as_ref() else {
            return false;
        };
        let Ok(vp) = element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
        else {
            return false;
        };
        if vp.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true) {
            return false;
        }
        let Ok(current) = vp.CurrentValue() else {
            return false;
        };
        let mut updated = current.to_string();
        updated.push_str(delta);
        if vp.SetValue(&BSTR::from(updated.as_str())).is_err() {
            return false;
        }
        // Confirm the target actually accepted the background write.
        vp.CurrentValue()
            .map(|v| v.to_string() == updated)
            .unwrap_or(false)
    }

    unsafe fn inject_into_target(
        target: &CapturedTarget,
        backspaces: usize,
        text: &str,
        press_enter: bool,
    ) -> Result<(), String> {
        if !IsWindow(Some(target.top_hwnd)).as_bool() {
            return Err("Saved target window no longer exists".to_string());
        }

        let current_fg = GetForegroundWindow();
        if current_fg == target.top_hwnd {
            // Fast path: user is still focused on the saved window.
            send_vk(VK_BACK, backspaces);
            send_unicode_text(text);
            if press_enter {
                thread::sleep(Duration::from_millis(35));
                send_vk(VK_RETURN, 1);
            }
            return Ok(());
        }

        // User clicked elsewhere or switched window/tab.
        // 1) For live chunks on plain edit boxes, try zero-focus background ValuePattern first.
        if !press_enter && backspaces == 0 && try_background_value_append(target, text) {
            debug!("Injected live chunk into background edit control via UIA ValuePattern");
            return Ok(());
        }

        // 2) Refocus the saved target window + element briefly, inject, and restore the user's window.
        let my_thread = GetCurrentThreadId();
        let fg_thread = if !current_fg.0.is_null() {
            GetWindowThreadProcessId(current_fg, None)
        } else {
            0
        };
        let target_thread = GetWindowThreadProcessId(target.top_hwnd, None);

        let attached_fg =
            fg_thread != 0 && fg_thread != my_thread && AttachThreadInput(my_thread, fg_thread, true).as_bool();
        let attached_target = target_thread != 0
            && target_thread != my_thread
            && AttachThreadInput(my_thread, target_thread, true).as_bool();

        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = SetForegroundWindow(target.top_hwnd);
        if let Some(element) = target.element.as_ref() {
            let _ = element.SetFocus();
        }
        thread::sleep(Duration::from_millis(40));

        send_vk(VK_BACK, backspaces);
        send_unicode_text(text);
        if press_enter {
            thread::sleep(Duration::from_millis(35));
            send_vk(VK_RETURN, 1);
        }

        thread::sleep(Duration::from_millis(20));

        // Restore the window the user was looking at so their workflow isn't disrupted.
        if !current_fg.0.is_null() && IsWindow(Some(current_fg)).as_bool() {
            let _ = SetForegroundWindow(current_fg);
        }

        if attached_target {
            let _ = AttachThreadInput(my_thread, target_thread, false);
        }
        if attached_fg {
            let _ = AttachThreadInput(my_thread, fg_thread, false);
        }

        Ok(())
    }

    pub fn capture_target() -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        if worker_tx().send(WorkerCmd::Capture { reply: tx }).is_err() {
            return false;
        }
        rx.recv_timeout(Duration::from_millis(500)).unwrap_or(false)
    }

    pub fn inject_live_chunk(text: &str) -> Result<(), String> {
        let (tx, rx) = mpsc::sync_channel(1);
        worker_tx()
            .send(WorkerCmd::InjectLive {
                text: text.to_string(),
                reply: tx,
            })
            .map_err(|_| "UIA worker channel closed".to_string())?;
        rx.recv_timeout(Duration::from_secs(2))
            .map_err(|_| "Timed out waiting for live target injection".to_string())?
    }

    pub fn finalize_target(backspaces: usize, text: &str, press_enter: bool) -> Result<(), String> {
        let (tx, rx) = mpsc::sync_channel(1);
        worker_tx()
            .send(WorkerCmd::Finalize {
                backspaces,
                text: text.to_string(),
                press_enter,
                reply: tx,
            })
            .map_err(|_| "UIA worker channel closed".to_string())?;
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|_| "Timed out waiting for target finalization".to_string())?
    }

    pub fn clear_target() {
        let _ = worker_tx().send(WorkerCmd::Clear);
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    pub fn capture_target() -> bool {
        false
    }

    pub fn inject_live_chunk(_text: &str) -> Result<(), String> {
        Ok(())
    }

    pub fn finalize_target(
        _backspaces: usize,
        _text: &str,
        _press_enter: bool,
    ) -> Result<(), String> {
        Ok(())
    }

    pub fn clear_target() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_delta_returns_appended_suffix() {
        assert_eq!(compute_stream_delta("", "Hola"), Some("Hola".to_string()));
        assert_eq!(
            compute_stream_delta("Hola", "Hola mundo"),
            Some(" mundo".to_string())
        );
        assert_eq!(compute_stream_delta("Hola mundo", "Hola mundo"), None);
    }

    #[test]
    fn final_diff_handles_exact_prefix_and_unicode_revision() {
        assert_eq!(compute_final_diff("", "Hola"), (0, "Hola".to_string()));
        assert_eq!(
            compute_final_diff("Hola ", "Hola mundo"),
            (0, "mundo".to_string())
        );
        assert_eq!(
            compute_final_diff("Hola café", "Hola cafetería"),
            (0, "tería".to_string())
        );
        assert_eq!(
            compute_final_diff("Hola año", "Hola día"),
            (3, "día".to_string())
        );
    }
}
