use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use tokio::sync::mpsc;

use crate::session::SessionCommand;

// Windows Virtual-Key constants referenced by `HookKeyTracker` (available cross-platform for tests)
const VK_CANCEL: u32 = 0x03;
const VK_PAUSE: u32 = 0x13;
const VK_CAPITAL: u32 = 0x14;
const VK_ESCAPE: u32 = 0x1B;
const VK_SPACE: u32 = 0x20;
const VK_PRIOR: u32 = 0x21;
const VK_NEXT: u32 = 0x22;
const VK_END: u32 = 0x23;
const VK_HOME: u32 = 0x24;
const VK_LEFT: u32 = 0x25;
const VK_UP: u32 = 0x26;
const VK_RIGHT: u32 = 0x27;
const VK_DOWN: u32 = 0x28;
const VK_SNAPSHOT: u32 = 0x2C;
const VK_INSERT: u32 = 0x2D;
const VK_DELETE: u32 = 0x2E;
const VK_F_KEY: u32 = 0x46;
const VK_V_KEY: u32 = 0x56;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;
const VK_APPS: u32 = 0x5D;
const VK_NUMLOCK: u32 = 0x90;
const VK_SCROLL: u32 = 0x91;
const VK_LSHIFT: u32 = 0xA0;
const VK_RSHIFT: u32 = 0xA1;
const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;
const VK_LMENU: u32 = 0xA4;
const VK_RMENU: u32 = 0xA5;
const VK_PACKET: u32 = 0xE7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawKeyEvent {
    pub vk_code: u32,
    pub scan_code: u32,
    pub extended: bool,
    pub pressed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HookDecision {
    Forward {
        events: Vec<FastPathInputEvent>,
        sync_clipboard: bool,
    },
    ToggleFullscreen,
    PassThrough,
}

/// Pure stateful translator for hardware Windows keyboard events -> RDP FastPath XT Set-1 scancodes.
///
/// Tracks modifier state, normalizes Win32 `LLKHF_EXTENDED` quirks (e.g. `RShift`, `NumLock`,
/// `PrintScreen`, `Pause`), translates `Ctrl+Alt+End` -> `Ctrl+Alt+Del` (`SAS`), detects local
/// fullscreen shortcuts (`Ctrl+Alt+Pause/Break` or `Ctrl+Alt+F`), and records pressed scancodes so
/// `release_all` prevents stuck keys across focus loss or Alt+Tab.
#[derive(Debug, Default)]
pub struct HookKeyTracker {
    lshift: bool,
    rshift: bool,
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
    lwin: bool,
    rwin: bool,
    ctrl_alt_end_mapped: bool,
    synthetic_ctrl_for_sas: bool,
    synthetic_alt_for_sas: bool,
    pressed_scancodes: HashSet<(bool, u8)>,
}

impl HookKeyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn ctrl_held(&self) -> bool {
        self.lctrl || self.rctrl
    }

    #[inline]
    fn alt_held(&self) -> bool {
        self.lalt || self.ralt
    }

    #[inline]
    fn win_held(&self) -> bool {
        self.lwin || self.rwin
    }

    fn update_modifier(&mut self, vk_code: u32, pressed: bool) {
        match vk_code {
            VK_LSHIFT => self.lshift = pressed,
            VK_RSHIFT => self.rshift = pressed,
            VK_LCONTROL => self.lctrl = pressed,
            VK_RCONTROL => self.rctrl = pressed,
            VK_LMENU => self.lalt = pressed,
            VK_RMENU => self.ralt = pressed,
            VK_LWIN => self.lwin = pressed,
            VK_RWIN => self.rwin = pressed,
            _ => {}
        }
    }

    fn emit_scancode(
        &mut self,
        extended: bool,
        code: u8,
        pressed: bool,
        out: &mut Vec<FastPathInputEvent>,
    ) {
        let mut flags = if extended {
            KeyboardFlags::EXTENDED
        } else {
            KeyboardFlags::empty()
        };
        if pressed {
            self.pressed_scancodes.insert((extended, code));
        } else {
            flags |= KeyboardFlags::RELEASE;
            self.pressed_scancodes.remove(&(extended, code));
        }
        out.push(FastPathInputEvent::KeyboardEvent(flags, code));
    }

    pub fn process(&mut self, ev: RawKeyEvent, capture_os_combos: bool) -> HookDecision {
        // Ignore raw Unicode VK_PACKET events (let egui Event::Text handle IME if ever needed)
        if ev.vk_code == VK_PACKET {
            return HookDecision::PassThrough;
        }

        self.update_modifier(ev.vk_code, ev.pressed);

        // Local fullscreen toggle works regardless of KeyboardHookMode:
        // Ctrl+Alt+Pause/Break (matching mstsc) or Ctrl+Alt+F.
        if ev.pressed
            && self.ctrl_held()
            && self.alt_held()
            && !self.win_held()
            && matches!(ev.vk_code, VK_PAUSE | VK_CANCEL | VK_SCROLL | VK_F_KEY)
        {
            if ev.vk_code == VK_F_KEY || ev.vk_code == VK_PAUSE || ev.vk_code == VK_CANCEL {
                return HookDecision::ToggleFullscreen;
            }
        }

        // Ctrl+Alt+End -> Remote Ctrl+Alt+Delete (SAS) in ALL KeyboardHookModes
        if ev.vk_code == VK_END && ev.pressed && self.ctrl_held() && self.alt_held() {
            let mut events = Vec::with_capacity(3);
            if !self.pressed_scancodes.contains(&(false, 0x1D))
                && !self.pressed_scancodes.contains(&(true, 0x1D))
            {
                self.synthetic_ctrl_for_sas = true;
                self.emit_scancode(false, 0x1D, true, &mut events);
            }
            if !self.pressed_scancodes.contains(&(false, 0x38))
                && !self.pressed_scancodes.contains(&(true, 0x38))
            {
                self.synthetic_alt_for_sas = true;
                self.emit_scancode(false, 0x38, true, &mut events);
            }
            self.ctrl_alt_end_mapped = true;
            self.emit_scancode(true, 0x53, true, &mut events);
            return HookDecision::Forward {
                events,
                sync_clipboard: false,
            };
        }

        if ev.vk_code == VK_END && !ev.pressed && self.ctrl_alt_end_mapped {
            self.ctrl_alt_end_mapped = false;
            let mut events = Vec::with_capacity(3);
            self.emit_scancode(true, 0x53, false, &mut events);
            if self.synthetic_alt_for_sas {
                self.synthetic_alt_for_sas = false;
                self.emit_scancode(false, 0x38, false, &mut events);
            }
            if self.synthetic_ctrl_for_sas {
                self.synthetic_ctrl_for_sas = false;
                self.emit_scancode(false, 0x1D, false, &mut events);
            }
            return HookDecision::Forward {
                events,
                sync_clipboard: false,
            };
        }

        if !capture_os_combos {
            return HookDecision::PassThrough;
        }

        // Special RDP encoding for Pause/Break (`E1 1D 45` represented via EXTENDED1 on 0x1D)
        if ev.vk_code == VK_PAUSE {
            let mut flags_1d = KeyboardFlags::EXTENDED1;
            let mut flags_45 = KeyboardFlags::empty();
            if !ev.pressed {
                flags_1d |= KeyboardFlags::RELEASE;
                flags_45 |= KeyboardFlags::RELEASE;
            }
            return HookDecision::Forward {
                events: vec![
                    FastPathInputEvent::KeyboardEvent(flags_1d, 0x1D),
                    FastPathInputEvent::KeyboardEvent(flags_45, 0x45),
                ],
                sync_clipboard: false,
            };
        }

        let Some((extended, scancode)) =
            normalize_win_scancode(ev.vk_code, ev.scan_code, ev.extended)
        else {
            return HookDecision::PassThrough;
        };

        let sync_clipboard = ev.pressed && self.ctrl_held() && !self.alt_held() && ev.vk_code == VK_V_KEY;
        let mut events = Vec::with_capacity(1);
        self.emit_scancode(extended, scancode, ev.pressed, &mut events);

        HookDecision::Forward {
            events,
            sync_clipboard,
        }
    }

    pub fn has_held_keys(&self) -> bool {
        !self.pressed_scancodes.is_empty()
    }

    /// Releases every currently held remote scancode and clears tracked modifier state.
    pub fn release_all(&mut self) -> Vec<FastPathInputEvent> {
        let mut events = Vec::with_capacity(self.pressed_scancodes.len());
        let held: Vec<(bool, u8)> = self.pressed_scancodes.drain().collect();
        for (extended, code) in held {
            let mut flags = KeyboardFlags::RELEASE;
            if extended {
                flags |= KeyboardFlags::EXTENDED;
            }
            events.push(FastPathInputEvent::KeyboardEvent(flags, code));
        }
        self.lshift = false;
        self.rshift = false;
        self.lctrl = false;
        self.rctrl = false;
        self.lalt = false;
        self.ralt = false;
        self.lwin = false;
        self.rwin = false;
        self.ctrl_alt_end_mapped = false;
        self.synthetic_ctrl_for_sas = false;
        self.synthetic_alt_for_sas = false;
        events
    }
}

/// Normalizes a Win32 `KBDLLHOOKSTRUCT` `(vkCode, scanCode, LLKHF_EXTENDED)` tuple into the exact
/// XT Set-1 `(extended, scancode)` expected by `[MS-RDPBCGR]` FastPath keyboard events.
pub fn normalize_win_scancode(vk_code: u32, scan_code: u32, extended: bool) -> Option<(bool, u8)> {
    match vk_code {
        VK_LSHIFT => Some((false, 0x2A)),
        VK_RSHIFT => Some((false, 0x36)), // Win32 may set LLKHF_EXTENDED on RShift; XT Set-1 does not
        VK_LCONTROL => Some((false, 0x1D)),
        VK_RCONTROL => Some((true, 0x1D)),
        VK_LMENU => Some((false, 0x38)),
        VK_RMENU => Some((true, 0x38)), // AltGr
        VK_LWIN => Some((true, 0x5B)),
        VK_RWIN => Some((true, 0x5C)),
        VK_APPS => Some((true, 0x5D)),
        VK_SNAPSHOT => Some((true, 0x37)), // PrintScreen
        VK_NUMLOCK => Some((false, 0x45)), // Win32 sets LLKHF_EXTENDED on NumLock; XT Set-1 does not
        VK_CANCEL => Some((true, 0x46)),   // Ctrl+Break
        VK_DIVIDE => Some((true, 0x35)),
        VK_CAPITAL => Some((false, 0x3A)),
        _ => {
            let code = (scan_code & 0xFF) as u8;
            if code != 0 {
                Some((extended, code))
            } else {
                vk_fallback_scancode(vk_code)
            }
        }
    }
}

const VK_DIVIDE: u32 = 0x6F;

fn vk_fallback_scancode(vk_code: u32) -> Option<(bool, u8)> {
    match vk_code {
        VK_ESCAPE => Some((false, 0x01)),
        VK_SPACE => Some((false, 0x39)),
        0x08 => Some((false, 0x0E)), // Backspace
        0x09 => Some((false, 0x0F)), // Tab
        0x0D => Some((false, 0x1C)), // Enter
        VK_PRIOR => Some((true, 0x49)),
        VK_NEXT => Some((true, 0x51)),
        VK_END => Some((true, 0x4F)),
        VK_HOME => Some((true, 0x47)),
        VK_LEFT => Some((true, 0x4B)),
        VK_UP => Some((true, 0x48)),
        VK_RIGHT => Some((true, 0x4D)),
        VK_DOWN => Some((true, 0x50)),
        VK_INSERT => Some((true, 0x52)),
        VK_DELETE => Some((true, 0x53)),
        _ => None,
    }
}

/// Builds an explicit remote `Ctrl+Alt+Delete` (`SAS`) press + release key sequence.
pub fn build_ctrl_alt_del_sequence() -> Vec<FastPathInputEvent> {
    vec![
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1D),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x38),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED, 0x53),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x53),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x38),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1D),
    ]
}

#[cfg(windows)]
mod win_hook {
    use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use ironrdp::input::synchronize_event;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, VK_CAPITAL, VK_NUMLOCK, VK_SCROLL,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowTextW,
        GetWindowThreadProcessId, SetWindowsHookExW, TranslateMessage, HHOOK, KBDLLHOOKSTRUCT,
        LLKHF_EXTENDED, LLKHF_UP, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN,
        WM_SYSKEYUP,
    };

    use crate::telemetry::session_log;

    use super::*;

    struct CaptureTarget {
        session_id: u64,
        hwnd: isize,
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        capture_os_combos: bool,
        fullscreen_toggle_flag: Arc<AtomicBool>,
        wake_ui: Arc<dyn Fn() + Send + Sync>,
    }

    struct HookSharedState {
        target: Option<CaptureTarget>,
        tracker: HookKeyTracker,
        last_synced_session: Option<u64>,
    }

    static ACTIVE_HWND: AtomicIsize = AtomicIsize::new(0);
    static ACTIVE_SESSION_ID: AtomicU64 = AtomicU64::new(0);
    static ACTIVE_CAPTURE_OS: AtomicBool = AtomicBool::new(false);
    static SHARED_STATE: OnceLock<Mutex<HookSharedState>> = OnceLock::new();
    static HOOK_THREAD_INIT: OnceLock<bool> = OnceLock::new();

    fn shared_state() -> &'static Mutex<HookSharedState> {
        SHARED_STATE.get_or_init(|| {
            Mutex::new(HookSharedState {
                target: None,
                tracker: HookKeyTracker::new(),
                last_synced_session: None,
            })
        })
    }

    fn ensure_hook_thread() -> bool {
        *HOOK_THREAD_INIT.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
            let spawn_res = std::thread::Builder::new()
                .name("rdp-kbd-hook".to_owned())
                .spawn(move || {
                    // SAFETY: Low-level keyboard hook callback stays non-blocking and drains a
                    // standard Win32 message loop for this dedicated thread until process exit.
                    unsafe {
                        let hmod = GetModuleHandleW(std::ptr::null());
                        let hook: HHOOK =
                            SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0);
                        let ok = !hook.is_null();
                        session_log(&format!("Keyboard hook WH_KEYBOARD_LL installed={ok}"));
                        let _ = tx.send(ok);
                        if !ok {
                            return;
                        }
                        let mut msg: MSG = std::mem::zeroed();
                        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                });
            if spawn_res.is_err() {
                return false;
            }
            rx.recv().unwrap_or(false)
        })
    }

    unsafe extern "system" fn ll_keyboard_proc(
        ncode: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let active_hwnd = ACTIVE_HWND.load(Ordering::Acquire);
        if ncode < 0 || active_hwnd == 0 || lparam == 0 {
            // SAFETY: Delegate untouched events down the Win32 low-level hook chain.
            return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
        }

        // SAFETY: `GetForegroundWindow` is safe to call from a low-level hook thread.
        let fg = unsafe { GetForegroundWindow() } as isize;
        if fg != active_hwnd {
            if let Ok(mut guard) = shared_state().try_lock() {
                if guard.tracker.has_held_keys() {
                    let released = guard.tracker.release_all();
                    if let Some(ref target) = guard.target {
                        if !released.is_empty() {
                            let _ = target.cmd_tx.send(SessionCommand::Input(released));
                        }
                    }
                }
                ACTIVE_HWND.store(0, Ordering::Release);
                ACTIVE_SESSION_ID.store(0, Ordering::Release);
                ACTIVE_CAPTURE_OS.store(false, Ordering::Release);
                guard.target = None;
            }
            // SAFETY: Delegate when another window is foreground.
            return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
        }

        let msg = wparam as u32;
        if !matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP) {
            // SAFETY: Delegate non-key messages.
            return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
        }

        // SAFETY: `lparam` points to a valid `KBDLLHOOKSTRUCT` while `WH_KEYBOARD_LL` invokes us.
        let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let raw_ev = RawKeyEvent {
            vk_code: kb.vkCode,
            scan_code: kb.scanCode,
            extended: (kb.flags & LLKHF_EXTENDED) != 0,
            pressed: (kb.flags & LLKHF_UP) == 0,
        };

        let Ok(mut guard) = shared_state().try_lock() else {
            // SAFETY: Never block the Win32 LL hook timeout if state mutex is momentarily contended.
            return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
        };

        let Some((cmd_tx, capture_os_combos, fs_flag, wake_ui)) = guard.target.as_ref().and_then(|t| {
            (t.hwnd == fg).then(|| {
                (
                    t.cmd_tx.clone(),
                    t.capture_os_combos,
                    Arc::clone(&t.fullscreen_toggle_flag),
                    Arc::clone(&t.wake_ui),
                )
            })
        }) else {
            // SAFETY: Target HWND no longer matches foreground window.
            return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
        };

        match guard.tracker.process(raw_ev, capture_os_combos) {
            HookDecision::Forward {
                events,
                sync_clipboard,
            } => {
                if sync_clipboard {
                    let _ = cmd_tx.send(SessionCommand::SyncClipboardNow);
                }
                if !events.is_empty() {
                    let _ = cmd_tx.send(SessionCommand::Input(events));
                }
                1
            }
            HookDecision::ToggleFullscreen => {
                let released = guard.tracker.release_all();
                if !released.is_empty() {
                    let _ = cmd_tx.send(SessionCommand::Input(released));
                }
                fs_flag.store(true, Ordering::Release);
                wake_ui();
                1
            }
            HookDecision::PassThrough => {
                // SAFETY: Pass local-mode shortcuts down to Windows normally.
                unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) }
            }
        }
    }

    fn foreground_hwnd_matching(expected_title: Option<&str>) -> Option<isize> {
        // SAFETY: `GetForegroundWindow`, `GetWindowThreadProcessId`, and `GetWindowTextW` operate on valid HWND/stack buffers.
        unsafe {
            let hwnd: HWND = GetForegroundWindow();
            if hwnd.is_null() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != std::process::id() {
                return None;
            }
            if let Some(expected) = expected_title {
                let mut buf = [0u16; 512];
                let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
                if len <= 0 {
                    return None;
                }
                let actual = String::from_utf16_lossy(&buf[..len as usize]);
                if actual != expected {
                    return None;
                }
            }
            Some(hwnd as isize)
        }
    }

    fn read_lock_key_sync_event() -> FastPathInputEvent {
        // SAFETY: `GetKeyState` queries toggled low bit (`& 1`) for virtual lock keys cleanly.
        let (caps, num, scroll) = unsafe {
            (
                (GetKeyState(i32::from(VK_CAPITAL)) & 1) != 0,
                (GetKeyState(i32::from(VK_NUMLOCK)) & 1) != 0,
                (GetKeyState(i32::from(VK_SCROLL)) & 1) != 0,
            )
        };
        synchronize_event(scroll, num, caps, false)
    }

    pub fn sync_capture_target(
        session_id: u64,
        expected_title: Option<&str>,
        cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
        capture_os_combos: bool,
        fullscreen_toggle_flag: &Arc<AtomicBool>,
        wake_ui: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        if !ensure_hook_thread() {
            return false;
        }
        let Some(hwnd) = foreground_hwnd_matching(expected_title) else {
            clear_capture_target(session_id);
            return false;
        };

        if ACTIVE_HWND.load(Ordering::Acquire) == hwnd
            && ACTIVE_SESSION_ID.load(Ordering::Acquire) == session_id
            && ACTIVE_CAPTURE_OS.load(Ordering::Acquire) == capture_os_combos
        {
            return capture_os_combos;
        }

        if let Ok(mut guard) = shared_state().lock() {
            let prev_session = guard.target.as_ref().map(|t| t.session_id);
            let same_armed = guard.target.as_ref().is_some_and(|t| {
                t.session_id == session_id
                    && t.hwnd == hwnd
                    && t.capture_os_combos == capture_os_combos
            });
            if prev_session.is_some_and(|id| id != session_id) && guard.tracker.has_held_keys() {
                let released = guard.tracker.release_all();
                if let Some(ref prev_target) = guard.target {
                    if !released.is_empty() {
                        let _ = prev_target.cmd_tx.send(SessionCommand::Input(released));
                    }
                }
            }

            if guard.last_synced_session != Some(session_id) {
                guard.last_synced_session = Some(session_id);
                let _ = cmd_tx.send(SessionCommand::Input(vec![read_lock_key_sync_event()]));
            }

            guard.target = Some(CaptureTarget {
                session_id,
                hwnd,
                cmd_tx: cmd_tx.clone(),
                capture_os_combos,
                fullscreen_toggle_flag: Arc::clone(fullscreen_toggle_flag),
                wake_ui,
            });
            ACTIVE_SESSION_ID.store(session_id, Ordering::Release);
            ACTIVE_CAPTURE_OS.store(capture_os_combos, Ordering::Release);
            ACTIVE_HWND.store(hwnd, Ordering::Release);
            if !same_armed {
                session_log(&format!(
                    "Keyboard hook armed: session={session_id} capture_os={capture_os_combos}"
                ));
            }
            capture_os_combos
        } else {
            false
        }
    }

    pub fn clear_capture_target(session_id: u64) {
        if ACTIVE_SESSION_ID.load(Ordering::Acquire) != session_id
            && ACTIVE_HWND.load(Ordering::Acquire) == 0
        {
            return;
        }
        if let Ok(mut guard) = shared_state().lock() {
            let matches = guard.target.as_ref().is_some_and(|t| t.session_id == session_id);
            if matches {
                ACTIVE_HWND.store(0, Ordering::Release);
                ACTIVE_SESSION_ID.store(0, Ordering::Release);
                ACTIVE_CAPTURE_OS.store(false, Ordering::Release);
                if guard.tracker.has_held_keys() {
                    let released = guard.tracker.release_all();
                    if let Some(ref target) = guard.target {
                        if !released.is_empty() {
                            let _ = target.cmd_tx.send(SessionCommand::Input(released));
                        }
                    }
                }
                guard.target = None;
                session_log(&format!("Keyboard hook disarmed: session={session_id}"));
            }
        }
    }
}

#[cfg(not(windows))]
mod win_hook {
    use super::*;

    pub fn sync_capture_target(
        _session_id: u64,
        _expected_title: Option<&str>,
        _cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
        _capture_os_combos: bool,
        _fullscreen_toggle_flag: &Arc<AtomicBool>,
        _wake_ui: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        false
    }

    pub fn clear_capture_target(_session_id: u64) {}
}

pub use win_hook::{clear_capture_target, sync_capture_target};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_alt_tab_and_win_keys_only_when_os_capture_enabled() {
        let mut tracker = HookKeyTracker::new();

        // Alt down + Tab down with capture enabled -> swallowed and forwarded with XT scancodes
        let alt_down = tracker.process(
            RawKeyEvent {
                vk_code: VK_LMENU,
                scan_code: 0x38,
                extended: false,
                pressed: true,
            },
            true,
        );
        assert_eq!(
            alt_down,
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::empty(),
                    0x38
                )],
                sync_clipboard: false,
            }
        );

        let tab_down = tracker.process(
            RawKeyEvent {
                vk_code: 0x09,
                scan_code: 0x0F,
                extended: false,
                pressed: true,
            },
            true,
        );
        assert_eq!(
            tab_down,
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::empty(),
                    0x0F
                )],
                sync_clipboard: false,
            }
        );

        // release_all frees both Alt and Tab cleanly
        let rel = tracker.release_all();
        assert_eq!(rel.len(), 2);
        assert!(!tracker.has_held_keys());

        // Win + R passes through when capture_os_combos == false
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_LWIN,
                    scan_code: 0x5B,
                    extended: true,
                    pressed: true,
                },
                false,
            ),
            HookDecision::PassThrough
        );
        // Same Win key captured with EXTENDED flag when capture_os_combos == true
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_LWIN,
                    scan_code: 0x5B,
                    extended: true,
                    pressed: true,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::EXTENDED,
                    0x5B
                )],
                sync_clipboard: false,
            }
        );
    }

    #[test]
    fn translates_ctrl_alt_end_to_remote_ctrl_alt_del_in_all_modes() {
        for capture_os in [true, false] {
            let mut tracker = HookKeyTracker::new();
            let _ = tracker.process(
                RawKeyEvent {
                    vk_code: VK_LCONTROL,
                    scan_code: 0x1D,
                    extended: false,
                    pressed: true,
                },
                capture_os,
            );
            let _ = tracker.process(
                RawKeyEvent {
                    vk_code: VK_LMENU,
                    scan_code: 0x38,
                    extended: false,
                    pressed: true,
                },
                capture_os,
            );

            let sas_down = tracker.process(
                RawKeyEvent {
                    vk_code: VK_END,
                    scan_code: 0x4F,
                    extended: true,
                    pressed: true,
                },
                capture_os,
            );
            match sas_down {
                HookDecision::Forward { events, .. } => {
                    assert!(events.contains(&FastPathInputEvent::KeyboardEvent(
                        KeyboardFlags::EXTENDED,
                        0x53
                    )));
                }
                other => panic!("expected Forward for Ctrl+Alt+End, got {other:?}"),
            }

            let sas_up = tracker.process(
                RawKeyEvent {
                    vk_code: VK_END,
                    scan_code: 0x4F,
                    extended: true,
                    pressed: false,
                },
                capture_os,
            );
            match sas_up {
                HookDecision::Forward { events, .. } => {
                    assert!(events.contains(&FastPathInputEvent::KeyboardEvent(
                        KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE,
                        0x53
                    )));
                }
                other => panic!("expected Forward release for Ctrl+Alt+End, got {other:?}"),
            }
        }
    }

    #[test]
    fn normalizes_rshift_numlock_ralt_and_fullscreen_chords() {
        // Win32 LLKHF_EXTENDED quirks on RShift & NumLock must strip EXTENDED bit
        assert_eq!(normalize_win_scancode(VK_RSHIFT, 0x36, true), Some((false, 0x36)));
        assert_eq!(normalize_win_scancode(VK_NUMLOCK, 0x45, true), Some((false, 0x45)));
        // RAlt (AltGr) and RCtrl keep EXTENDED
        assert_eq!(normalize_win_scancode(VK_RMENU, 0x38, false), Some((true, 0x38)));
        assert_eq!(normalize_win_scancode(VK_RCONTROL, 0x1D, false), Some((true, 0x1D)));

        let mut tracker = HookKeyTracker::new();
        let _ = tracker.process(
            RawKeyEvent {
                vk_code: VK_LCONTROL,
                scan_code: 0x1D,
                extended: false,
                pressed: true,
            },
            true,
        );
        let _ = tracker.process(
            RawKeyEvent {
                vk_code: VK_LMENU,
                scan_code: 0x38,
                extended: false,
                pressed: true,
            },
            true,
        );
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_CANCEL,
                    scan_code: 0x46,
                    extended: true,
                    pressed: true,
                },
                true,
            ),
            HookDecision::ToggleFullscreen
        );
    }

    #[test]
    fn forwards_alt_f4_ctrl_shift_esc_and_win_d_when_os_capture_enabled() {
        // Alt+F4 -> Forward LAlt + F4 (never closes local session window)
        let mut tracker = HookKeyTracker::new();
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_LMENU,
                    scan_code: 0x38,
                    extended: false,
                    pressed: true,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x38)],
                sync_clipboard: false,
            }
        );
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: 0x73, // VK_F4
                    scan_code: 0x3E,
                    extended: false,
                    pressed: true,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x3E)],
                sync_clipboard: false,
            }
        );

        // Ctrl+Shift+Esc -> Forward LCtrl + LShift + Esc
        let mut tracker = HookKeyTracker::new();
        let _ = tracker.process(
            RawKeyEvent {
                vk_code: VK_LCONTROL,
                scan_code: 0x1D,
                extended: false,
                pressed: true,
            },
            true,
        );
        let _ = tracker.process(
            RawKeyEvent {
                vk_code: VK_LSHIFT,
                scan_code: 0x2A,
                extended: false,
                pressed: true,
            },
            true,
        );
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_ESCAPE,
                    scan_code: 0x01,
                    extended: false,
                    pressed: true,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x01)],
                sync_clipboard: false,
            }
        );

        // Win+D -> Forward LWin(EXTENDED) + D
        let mut tracker = HookKeyTracker::new();
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_LWIN,
                    scan_code: 0x5B,
                    extended: true,
                    pressed: true,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED, 0x5B)],
                sync_clipboard: false,
            }
        );
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: 0x44, // 'D'
                    scan_code: 0x20,
                    extended: false,
                    pressed: true,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x20)],
                sync_clipboard: false,
            }
        );
    }
}
