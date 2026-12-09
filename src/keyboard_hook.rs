use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use tokio::sync::mpsc;

use crate::session::SessionCommand;

// Windows Virtual-Key constants referenced by `HookKeyTracker` (available cross-platform for tests)
const VK_CANCEL: u32 = 0x03;
const VK_TAB: u32 = 0x09;
const VK_SHIFT: u32 = 0x10;
const VK_CONTROL: u32 = 0x11;
const VK_MENU: u32 = 0x12;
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
const VK_F4: u32 = 0x73;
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
    alt_pgup_mapped: bool,
    alt_pgdn_mapped: bool,
    synthetic_shift_for_alt_pgdn: bool,
    synthetic_alt_for_alt_switch: bool,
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
            VK_SHIFT | VK_LSHIFT => self.lshift = pressed,
            VK_RSHIFT => self.rshift = pressed,
            VK_CONTROL | VK_LCONTROL => self.lctrl = pressed,
            VK_RCONTROL => self.rctrl = pressed,
            VK_MENU | VK_LMENU => self.lalt = pressed,
            VK_RMENU => self.ralt = pressed,
            VK_LWIN => self.lwin = pressed,
            VK_RWIN => self.rwin = pressed,
            _ => {}
        }
    }

    /// Synchronizes untracked OS modifier state (e.g., Ctrl/Alt already held before focusing the session window).
    pub fn sync_external_modifiers(&mut self, ctrl_down: bool, alt_down: bool) {
        if ctrl_down && !self.ctrl_held() {
            self.lctrl = true;
        }
        if alt_down && !self.alt_held() {
            self.lalt = true;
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

        // Standard Microsoft RDP remote window-switching chords:
        //   Alt+PageUp   -> Remote Alt+Tab
        //   Alt+PageDown -> Remote Alt+Shift+Tab
        // Never intercepted by local Windows, so window switching works even when AV blocks WH_KEYBOARD_LL.
        if ev.vk_code == VK_PRIOR
            && ev.pressed
            && self.alt_held()
            && !self.ctrl_held()
            && !self.win_held()
        {
            let mut events = Vec::with_capacity(2);
            if !self.pressed_scancodes.contains(&(false, 0x38))
                && !self.pressed_scancodes.contains(&(true, 0x38))
            {
                self.synthetic_alt_for_alt_switch = true;
                self.emit_scancode(false, 0x38, true, &mut events);
            }
            self.alt_pgup_mapped = true;
            self.emit_scancode(false, 0x0F, true, &mut events);
            return HookDecision::Forward {
                events,
                sync_clipboard: false,
            };
        }

        if ev.vk_code == VK_PRIOR && !ev.pressed && self.alt_pgup_mapped {
            self.alt_pgup_mapped = false;
            let mut events = Vec::with_capacity(2);
            self.emit_scancode(false, 0x0F, false, &mut events);
            if self.synthetic_alt_for_alt_switch {
                self.synthetic_alt_for_alt_switch = false;
                self.emit_scancode(false, 0x38, false, &mut events);
            }
            return HookDecision::Forward {
                events,
                sync_clipboard: false,
            };
        }

        if ev.vk_code == VK_NEXT
            && ev.pressed
            && self.alt_held()
            && !self.ctrl_held()
            && !self.win_held()
        {
            let mut events = Vec::with_capacity(3);
            if !self.pressed_scancodes.contains(&(false, 0x38))
                && !self.pressed_scancodes.contains(&(true, 0x38))
            {
                self.synthetic_alt_for_alt_switch = true;
                self.emit_scancode(false, 0x38, true, &mut events);
            }
            if !self.pressed_scancodes.contains(&(false, 0x2A))
                && !self.pressed_scancodes.contains(&(false, 0x36))
            {
                self.synthetic_shift_for_alt_pgdn = true;
                self.emit_scancode(false, 0x2A, true, &mut events);
            }
            self.alt_pgdn_mapped = true;
            self.emit_scancode(false, 0x0F, true, &mut events);
            return HookDecision::Forward {
                events,
                sync_clipboard: false,
            };
        }

        if ev.vk_code == VK_NEXT && !ev.pressed && self.alt_pgdn_mapped {
            self.alt_pgdn_mapped = false;
            let mut events = Vec::with_capacity(3);
            self.emit_scancode(false, 0x0F, false, &mut events);
            if self.synthetic_shift_for_alt_pgdn {
                self.synthetic_shift_for_alt_pgdn = false;
                self.emit_scancode(false, 0x2A, false, &mut events);
            }
            if self.synthetic_alt_for_alt_switch {
                self.synthetic_alt_for_alt_switch = false;
                self.emit_scancode(false, 0x38, false, &mut events);
            }
            return HookDecision::Forward {
                events,
                sync_clipboard: false,
            };
        }

        // Special RDP encoding for Pause/Break (`E1 1D 45` represented via EXTENDED1 on 0x1D)
        if ev.vk_code == VK_PAUSE {
            if ev.pressed {
                self.pressed_scancodes.insert((false, 0x45));
            } else if !self.pressed_scancodes.remove(&(false, 0x45)) {
                return HookDecision::PassThrough;
            }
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

        // Never swallow an unmatched key-up (e.g. Alt released after switching into RustRDP);
        // always pass it through to local Windows so local modifiers cannot stay stuck down.
        if !ev.pressed && !self.pressed_scancodes.contains(&(extended, scancode)) {
            return HookDecision::PassThrough;
        }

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
        self.alt_pgup_mapped = false;
        self.alt_pgdn_mapped = false;
        self.synthetic_shift_for_alt_pgdn = false;
        self.synthetic_alt_for_alt_switch = false;
        events
    }
}

/// Converts a Win32 Raw Input `RAWKEYBOARD` payload into a normalized `RawKeyEvent`.
/// Returns `None` for Win32 fake prefix events (`VKey == 0xFF`).
pub fn raw_keyboard_to_event(vkey: u16, make_code: u16, flags: u16) -> Option<RawKeyEvent> {
    if vkey == 0xFF {
        return None;
    }
    let pressed = (flags & 0x01) == 0; // RI_KEY_BREAK == 0x01
    let mut e0 = (flags & 0x02) != 0; // RI_KEY_E0 == 0x02
    let e1 = (flags & 0x04) != 0; // RI_KEY_E1 == 0x04

    let vk_code = match u32::from(vkey) {
        VK_SHIFT => {
            e0 = false;
            if make_code == 0x36 {
                VK_RSHIFT
            } else {
                VK_LSHIFT
            }
        }
        VK_CONTROL => {
            if e1 {
                VK_PAUSE
            } else if e0 {
                VK_RCONTROL
            } else {
                VK_LCONTROL
            }
        }
        VK_MENU => {
            if e0 {
                VK_RMENU
            } else {
                VK_LMENU
            }
        }
        other => other,
    };

    Some(RawKeyEvent {
        vk_code,
        scan_code: u32::from(make_code & 0xFF),
        extended: e0,
        pressed,
    })
}

/// Returns `true` if the key event is part of a Windows system combination (`Win`, `Alt+Tab`, `Alt+Esc`, `Alt+Space`, `Alt+F4`, `Alt+PageUp/Down`, `Ctrl+Esc`, `Ctrl+Alt+End`).
pub fn is_system_combo_key(vk_code: u32, alt_held: bool, ctrl_held: bool) -> bool {
    matches!(vk_code, VK_LWIN | VK_RWIN)
        || (alt_held
            && matches!(
                vk_code,
                VK_TAB | VK_ESCAPE | VK_SPACE | VK_F4 | VK_END | VK_PRIOR | VK_NEXT
            ))
        || (ctrl_held && vk_code == VK_ESCAPE)
}

/// Normalizes a Win32 `KBDLLHOOKSTRUCT` `(vkCode, scanCode, LLKHF_EXTENDED)` tuple into the exact
/// XT Set-1 `(extended, scancode)` expected by `[MS-RDPBCGR]` FastPath keyboard events.
pub fn normalize_win_scancode(vk_code: u32, scan_code: u32, extended: bool) -> Option<(bool, u8)> {
    match vk_code {
        VK_SHIFT | VK_LSHIFT => Some((false, 0x2A)),
        VK_RSHIFT => Some((false, 0x36)), // Win32 may set LLKHF_EXTENDED on RShift; XT Set-1 does not
        VK_CONTROL | VK_LCONTROL => Some((false, 0x1D)),
        VK_RCONTROL => Some((true, 0x1D)),
        VK_MENU | VK_LMENU => Some((false, 0x38)),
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
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, GetKeyState, MapVirtualKeyW, MAPVK_VK_TO_VSC_EX, VK_CAPITAL,
        VK_NUMLOCK, VK_SCROLL,
    };
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
        RAWINPUTHEADER, RIDEV_NOHOTKEYS, RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CallWindowProcW, DefWindowProcW, DispatchMessageW, GetForegroundWindow,
        GetMessageW, GetWindowTextW, GetWindowThreadProcessId, PeekMessageW, PostThreadMessageW,
        SetWindowLongPtrW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, GWLP_WNDPROC,
        HHOOK, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_UP, MSG, PM_NOREMOVE,
        SC_KEYMENU, WA_INACTIVE, WH_KEYBOARD_LL, WM_ACTIVATE, WM_APP, WM_INPUT, WM_KEYDOWN,
        WM_KEYUP, WM_NCDESTROY, WM_SYSCHAR, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDPROC,
    };

    use crate::telemetry::session_log;

    use super::*;

    const WM_USER_RANGE: u32 = 0x0400;
    const WM_HOOK_ARM: u32 = WM_APP + 1;
    const WM_HOOK_DISARM: u32 = WM_APP + 2;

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

    static HOOK_THREAD_ID: OnceLock<Option<u32>> = OnceLock::new();
    static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
    static HOOK_PROVEN_LIVE: AtomicBool = AtomicBool::new(false);
    static RAW_INPUT_ACTIVE: AtomicBool = AtomicBool::new(false);
    static RAW_PROVEN_LIVE: AtomicBool = AtomicBool::new(false);
    static ACTIVE_HWND: AtomicIsize = AtomicIsize::new(0);
    static ACTIVE_SESSION_ID: AtomicU64 = AtomicU64::new(0);
    static ACTIVE_CAPTURE_OS: AtomicBool = AtomicBool::new(false);
    static SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);
    static PREV_WNDPROC: AtomicIsize = AtomicIsize::new(0);
    static HOOK_CALLS: AtomicU64 = AtomicU64::new(0);
    static RAW_CALLS: AtomicU64 = AtomicU64::new(0);
    static LAST_LL_EVENT_MS: AtomicU64 = AtomicU64::new(0);
    static CLOCK_ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    static HOOK_FORWARDED: AtomicU64 = AtomicU64::new(0);
    static HOOK_SYS_COMBOS: AtomicU64 = AtomicU64::new(0);
    static HOOK_FG_MISMATCH: AtomicU64 = AtomicU64::new(0);
    static HOOK_LOCK_MISS: AtomicU64 = AtomicU64::new(0);
    static HOOK_PASSTHROUGH: AtomicU64 = AtomicU64::new(0);
    static SHARED_STATE: OnceLock<Mutex<HookSharedState>> = OnceLock::new();

    fn monotonic_ms() -> u64 {
        let elapsed = CLOCK_ORIGIN
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as u64;
        elapsed.saturating_add(1)
    }

    fn ll_recently_active() -> bool {
        let last = LAST_LL_EVENT_MS.load(Ordering::Acquire);
        last != 0 && monotonic_ms().saturating_sub(last) < 150
    }

    fn shared_state() -> &'static Mutex<HookSharedState> {
        SHARED_STATE.get_or_init(|| {
            Mutex::new(HookSharedState {
                target: None,
                tracker: HookKeyTracker::new(),
                last_synced_session: None,
            })
        })
    }

    fn reset_counters() {
        HOOK_CALLS.swap(0, Ordering::Relaxed);
        RAW_CALLS.swap(0, Ordering::Relaxed);
        LAST_LL_EVENT_MS.store(0, Ordering::Release);
        HOOK_FORWARDED.swap(0, Ordering::Relaxed);
        HOOK_SYS_COMBOS.swap(0, Ordering::Relaxed);
        HOOK_FG_MISMATCH.swap(0, Ordering::Relaxed);
        HOOK_LOCK_MISS.swap(0, Ordering::Relaxed);
        HOOK_PASSTHROUGH.swap(0, Ordering::Relaxed);
    }

    fn resolve_zero_scan_and_dispatch(
        fg_hwnd: isize,
        mut raw_ev: RawKeyEvent,
        alt_down: bool,
        ctrl_down: bool,
    ) -> bool {
        if raw_ev.scan_code == 0 {
            // SAFETY: `MapVirtualKeyW` translates virtual-key codes into XT Set-1 scan codes cleanly.
            let mapped = unsafe { MapVirtualKeyW(raw_ev.vk_code, MAPVK_VK_TO_VSC_EX) };
            if (mapped & 0xFF) != 0 {
                raw_ev.scan_code = mapped & 0xFF;
                let prefix = (mapped >> 8) & 0xFF;
                if prefix == 0xE0 || prefix == 0xE1 {
                    raw_ev.extended = true;
                }
            }
        }

        let Ok(mut guard) = shared_state().try_lock() else {
            HOOK_LOCK_MISS.fetch_add(1, Ordering::Relaxed);
            return false;
        };

        if raw_ev.pressed {
            guard.tracker.sync_external_modifiers(ctrl_down, alt_down);
        }

        let Some((cmd_tx, capture_os_combos, fs_flag, wake_ui)) =
            guard.target.as_ref().and_then(|t| {
                (t.hwnd == fg_hwnd).then(|| {
                    (
                        t.cmd_tx.clone(),
                        t.capture_os_combos,
                        Arc::clone(&t.fullscreen_toggle_flag),
                        Arc::clone(&t.wake_ui),
                    )
                })
            })
        else {
            HOOK_FG_MISMATCH.fetch_add(1, Ordering::Relaxed);
            return false;
        };

        let is_sys = is_system_combo_key(
            raw_ev.vk_code,
            alt_down || guard.tracker.alt_held(),
            ctrl_down || guard.tracker.ctrl_held(),
        );

        match guard.tracker.process(raw_ev, capture_os_combos) {
            HookDecision::Forward {
                events,
                sync_clipboard,
            } => {
                HOOK_FORWARDED.fetch_add(1, Ordering::Relaxed);
                if is_sys {
                    HOOK_SYS_COMBOS.fetch_add(1, Ordering::Relaxed);
                }
                if sync_clipboard {
                    let _ = cmd_tx.send(SessionCommand::SyncClipboardNow);
                }
                if !events.is_empty() {
                    let _ = cmd_tx.send(SessionCommand::Input(events));
                }
                true
            }
            HookDecision::ToggleFullscreen => {
                HOOK_SYS_COMBOS.fetch_add(1, Ordering::Relaxed);
                let released = guard.tracker.release_all();
                if !released.is_empty() {
                    let _ = cmd_tx.send(SessionCommand::Input(released));
                }
                fs_flag.store(true, Ordering::Release);
                wake_ui();
                true
            }
            HookDecision::PassThrough => {
                HOOK_PASSTHROUGH.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    fn install_raw_input_and_subclass(hwnd: isize) {
        let prev_sub = SUBCLASSED_HWND.load(Ordering::Acquire);
        if prev_sub != 0 && prev_sub != hwnd {
            let old_proc = PREV_WNDPROC.swap(0, Ordering::AcqRel);
            SUBCLASSED_HWND.store(0, Ordering::Release);
            if old_proc != 0 {
                // SAFETY: Restore previous WndProc on previously subclassed window outside any lock.
                unsafe {
                    SetWindowLongPtrW(prev_sub as HWND, GWLP_WNDPROC, old_proc);
                }
            }
        }

        if SUBCLASSED_HWND.load(Ordering::Acquire) != hwnd {
            let our_proc = session_wnd_proc as usize as isize;
            // SAFETY: Subclasses the focused session HWND on its owning UI thread cleanly.
            let old = unsafe { SetWindowLongPtrW(hwnd as HWND, GWLP_WNDPROC, our_proc) };
            if old != 0 && old != our_proc {
                PREV_WNDPROC.store(old, Ordering::Release);
                SUBCLASSED_HWND.store(hwnd, Ordering::Release);
            }
        }

        // Register foreground-only keyboard Raw Input with RIDEV_NOHOTKEYS (never RIDEV_INPUTSINK).
        let dev = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x06,
            dwFlags: RIDEV_NOHOTKEYS,
            hwndTarget: hwnd as HWND,
        };
        // SAFETY: Registers foreground keyboard Raw Input for the active session window outside any lock.
        let ok = unsafe {
            RegisterRawInputDevices(&dev, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) != 0
        };
        RAW_INPUT_ACTIVE.store(ok, Ordering::Release);
    }

    fn remove_raw_input_only() {
        if RAW_INPUT_ACTIVE.swap(false, Ordering::AcqRel) {
            let dev = RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x06,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: std::ptr::null_mut(),
            };
            // SAFETY: Removes per-process keyboard Raw Input sink outside any lock.
            unsafe {
                RegisterRawInputDevices(&dev, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
            }
        }
        RAW_PROVEN_LIVE.store(false, Ordering::Release);
    }

    fn uninstall_raw_input_and_subclass() {
        remove_raw_input_only();
        let sub_hwnd = SUBCLASSED_HWND.swap(0, Ordering::AcqRel);
        let old_proc = PREV_WNDPROC.swap(0, Ordering::AcqRel);
        if sub_hwnd != 0 && old_proc != 0 {
            // SAFETY: Restores original `winit` WndProc cleanly outside any lock.
            unsafe {
                SetWindowLongPtrW(sub_hwnd as HWND, GWLP_WNDPROC, old_proc);
            }
        }
    }

    unsafe extern "system" fn session_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let prev_ptr = PREV_WNDPROC.load(Ordering::Acquire);

        if msg == WM_NCDESTROY {
            SUBCLASSED_HWND.store(0, Ordering::Release);
            PREV_WNDPROC.store(0, Ordering::Release);
            RAW_INPUT_ACTIVE.store(false, Ordering::Release);
            RAW_PROVEN_LIVE.store(false, Ordering::Release);
            if prev_ptr != 0 {
                // SAFETY: Restore previous WndProc cleanly on window teardown before chaining.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_WNDPROC, prev_ptr);
                    let prev_fn: WNDPROC = std::mem::transmute::<isize, WNDPROC>(prev_ptr);
                    return CallWindowProcW(prev_fn, hwnd, msg, wparam, lparam);
                }
            }
            // SAFETY: Fallback to default window procedure when previous proc is absent.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }

        if msg == WM_ACTIVATE && (wparam & 0xFFFF) as u32 == WA_INACTIVE {
            if ACTIVE_HWND.load(Ordering::Acquire) == hwnd as isize {
                ACTIVE_HWND.store(0, Ordering::Release);
                let sid = ACTIVE_SESSION_ID.swap(0, Ordering::AcqRel);
                ACTIVE_CAPTURE_OS.store(false, Ordering::Release);
                HOOK_PROVEN_LIVE.store(false, Ordering::Release);
                RAW_PROVEN_LIVE.store(false, Ordering::Release);
                LAST_LL_EVENT_MS.store(0, Ordering::Release);

                let disarm_log = if let Ok(mut guard) = shared_state().try_lock() {
                    if guard.tracker.has_held_keys() {
                        let released = guard.tracker.release_all();
                        if let Some(ref target) = guard.target {
                            if !released.is_empty() {
                                let _ = target.cmd_tx.send(SessionCommand::Input(released));
                            }
                        }
                    }
                    let logged_sid = guard
                        .target
                        .as_ref()
                        .map_or(sid, |t| t.session_id);
                    guard.target = None;
                    let ll_calls = HOOK_CALLS.swap(0, Ordering::Relaxed);
                    let raw_calls = RAW_CALLS.swap(0, Ordering::Relaxed);
                    let fwd = HOOK_FORWARDED.swap(0, Ordering::Relaxed);
                    let sys = HOOK_SYS_COMBOS.swap(0, Ordering::Relaxed);
                    let fg_miss = HOOK_FG_MISMATCH.swap(0, Ordering::Relaxed);
                    let lock_miss = HOOK_LOCK_MISS.swap(0, Ordering::Relaxed);
                    let pass = HOOK_PASSTHROUGH.swap(0, Ordering::Relaxed);
                    Some(format!(
                        "Keyboard capture disarmed: session={logged_sid} reason=wm_deactivate ll_calls={ll_calls} raw_calls={raw_calls} fwd={fwd} sys={sys} fg_miss={fg_miss} lock_miss={lock_miss} pass={pass}"
                    ))
                } else {
                    None
                };

                uninstall_raw_input_and_subclass();

                if let Some(tid) = HOOK_THREAD_ID.get().copied().flatten() {
                    // SAFETY: Requests immediate `UnhookWindowsHookEx` on the dedicated hook thread.
                    unsafe {
                        PostThreadMessageW(tid, WM_HOOK_DISARM, 0, 0);
                    }
                }

                if let Some(log_msg) = disarm_log {
                    session_log(&log_msg);
                }
            }
        }

        // Strict live foreground verification: the instant focus leaves `hwnd`, 0% of input is touched.
        // SAFETY: `GetForegroundWindow` is safe and fast on the window's own UI thread.
        let fg_ok = unsafe { GetForegroundWindow() == hwnd };
        let is_active_hwnd = fg_ok && ACTIVE_HWND.load(Ordering::Acquire) == hwnd as isize;
        let capture_os = ACTIVE_CAPTURE_OS.load(Ordering::Acquire);
        let raw_active = RAW_INPUT_ACTIVE.load(Ordering::Acquire);

        if msg == WM_INPUT && is_active_hwnd && capture_os {
            // SAFETY: Zeroed `RAWINPUT` struct is valid prior to `GetRawInputData`.
            let mut raw: RAWINPUT = unsafe { std::mem::zeroed() };
            let mut size = std::mem::size_of::<RAWINPUT>() as u32;
            let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
            // SAFETY: Reads keyboard `RAWINPUT` payload for this foreground `WM_INPUT` message.
            let copied = unsafe {
                GetRawInputData(
                    lparam as HRAWINPUT,
                    RID_INPUT,
                    (&mut raw as *mut RAWINPUT).cast(),
                    &mut size,
                    header_size,
                )
            };
            if copied != u32::MAX
                && copied >= header_size
                && raw.header.dwType == RIM_TYPEKEYBOARD
            {
                // SAFETY: `dwType == RIM_TYPEKEYBOARD` guarantees `raw.data.keyboard` is active.
                let kb = unsafe { raw.data.keyboard };
                if let Some(raw_ev) = raw_keyboard_to_event(kb.VKey, kb.MakeCode, kb.Flags) {
                    RAW_CALLS.fetch_add(1, Ordering::Relaxed);
                    RAW_PROVEN_LIVE.store(true, Ordering::Release);
                    if !ll_recently_active() {
                        // SAFETY: `GetAsyncKeyState` is non-blocking and reads physical Ctrl/Alt state.
                        let alt_down =
                            unsafe { (GetAsyncKeyState(VK_MENU as i32) as u16 & 0x8000) != 0 };
                        let ctrl_down =
                            unsafe { (GetAsyncKeyState(VK_CONTROL as i32) as u16 & 0x8000) != 0 };
                        let _ = resolve_zero_scan_and_dispatch(
                            hwnd as isize,
                            raw_ev,
                            alt_down,
                            ctrl_down,
                        );
                    }
                }
            }
        }

        if is_active_hwnd && capture_os {
            if matches!(msg, WM_SYSKEYDOWN | WM_SYSKEYUP | WM_SYSCHAR) {
                // Suppress local Alt+F4 / Alt menu / Alt beep while focused remote session owns OS combos.
                return 0;
            }
            if msg == WM_SYSCOMMAND && (wparam & 0xFFF0) as u32 == SC_KEYMENU {
                // Suppress local Alt+Space window menu while focused remote session owns OS combos.
                return 0;
            }
            if matches!(msg, WM_KEYDOWN | WM_KEYUP)
                && raw_active
                && RAW_PROVEN_LIVE.load(Ordering::Acquire)
                && !ll_recently_active()
            {
                // Suppress duplicate legacy key messages when foreground Raw Input is actively delivering.
                return 0;
            }
        }

        if prev_ptr != 0 {
            // SAFETY: Chain all unhandled and `WM_INPUT` cleanup messages to the original `winit` WndProc.
            unsafe {
                let prev_fn: WNDPROC = std::mem::transmute::<isize, WNDPROC>(prev_ptr);
                CallWindowProcW(prev_fn, hwnd, msg, wparam, lparam)
            }
        } else {
            // SAFETY: Fallback to default window procedure.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }

    fn ensure_hook_thread() -> Option<u32> {
        *HOOK_THREAD_ID.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Option<u32>>(1);
            let spawn_res = std::thread::Builder::new()
                .name("rdp-kbd-hook".to_owned())
                .spawn(move || {
                    // SAFETY: Dedicated Win32 message-pump thread isolates `WH_KEYBOARD_LL` from GPU/UI stalls
                    // and only holds the global hook installed while a session window is actively focused.
                    unsafe {
                        let mut init_msg: MSG = std::mem::zeroed();
                        PeekMessageW(
                            &mut init_msg,
                            std::ptr::null_mut(),
                            WM_USER_RANGE,
                            WM_USER_RANGE,
                            PM_NOREMOVE,
                        );
                        let tid = GetCurrentThreadId();
                        let _ = tx.send(Some(tid));

                        let mut hook: HHOOK = std::ptr::null_mut();
                        let mut msg: MSG = std::mem::zeroed();
                        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                            if msg.message == WM_HOOK_ARM {
                                if hook.is_null() && ACTIVE_HWND.load(Ordering::Acquire) != 0 {
                                    let hmod = GetModuleHandleW(std::ptr::null());
                                    let mut h = SetWindowsHookExW(
                                        WH_KEYBOARD_LL,
                                        Some(ll_keyboard_proc),
                                        hmod,
                                        0,
                                    );
                                    if h.is_null() {
                                        h = SetWindowsHookExW(
                                            WH_KEYBOARD_LL,
                                            Some(ll_keyboard_proc),
                                            std::ptr::null_mut(),
                                            0,
                                        );
                                    }
                                    hook = h;
                                    let installed = !hook.is_null();
                                    HOOK_INSTALLED.store(installed, Ordering::Release);
                                    if !installed {
                                        session_log("Keyboard hook WH_KEYBOARD_LL install failed");
                                    }
                                }
                            } else if msg.message == WM_HOOK_DISARM {
                                if !hook.is_null() && ACTIVE_HWND.load(Ordering::Acquire) == 0 {
                                    UnhookWindowsHookEx(hook);
                                    hook = std::ptr::null_mut();
                                    HOOK_INSTALLED.store(false, Ordering::Release);
                                }
                            } else {
                                TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                        }

                        if !hook.is_null() {
                            UnhookWindowsHookEx(hook);
                            HOOK_INSTALLED.store(false, Ordering::Release);
                        }
                    }
                });
            if spawn_res.is_err() {
                return None;
            }
            rx.recv().unwrap_or(None)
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

        // SAFETY: `GetForegroundWindow` is safe and non-blocking from `WH_KEYBOARD_LL`.
        let fg = unsafe { GetForegroundWindow() } as isize;
        if fg != active_hwnd {
            HOOK_FG_MISMATCH.fetch_add(1, Ordering::Relaxed);
            ACTIVE_HWND.store(0, Ordering::Release);
            ACTIVE_SESSION_ID.store(0, Ordering::Release);
            ACTIVE_CAPTURE_OS.store(false, Ordering::Release);
            HOOK_PROVEN_LIVE.store(false, Ordering::Release);
            RAW_PROVEN_LIVE.store(false, Ordering::Release);
            LAST_LL_EVENT_MS.store(0, Ordering::Release);
            if let Ok(mut guard) = shared_state().try_lock() {
                if guard.tracker.has_held_keys() {
                    let released = guard.tracker.release_all();
                    if let Some(ref target) = guard.target {
                        if !released.is_empty() {
                            let _ = target.cmd_tx.send(SessionCommand::Input(released));
                        }
                    }
                }
                guard.target = None;
            }
            // SAFETY: Request immediate asynchronous unhook on our dedicated hook thread's own queue.
            unsafe {
                PostThreadMessageW(GetCurrentThreadId(), WM_HOOK_DISARM, 0, 0);
                return CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam);
            }
        }

        let msg = wparam as u32;
        if !matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP) {
            // SAFETY: Delegate non-key messages.
            return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
        }

        HOOK_CALLS.fetch_add(1, Ordering::Relaxed);
        HOOK_PROVEN_LIVE.store(true, Ordering::Release);
        LAST_LL_EVENT_MS.store(monotonic_ms(), Ordering::Release);

        // SAFETY: `lparam` points to a valid `KBDLLHOOKSTRUCT` while `WH_KEYBOARD_LL` invokes us.
        let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let raw_ev = RawKeyEvent {
            vk_code: kb.vkCode,
            scan_code: kb.scanCode,
            extended: (kb.flags & LLKHF_EXTENDED) != 0,
            pressed: (kb.flags & LLKHF_UP) == 0,
        };

        // SAFETY: `GetAsyncKeyState` is non-blocking and reflects physical Ctrl/Alt state.
        let alt_down = (kb.flags & LLKHF_ALTDOWN) != 0
            || unsafe { (GetAsyncKeyState(VK_MENU as i32) as u16 & 0x8000) != 0 };
        let ctrl_down = unsafe { (GetAsyncKeyState(VK_CONTROL as i32) as u16 & 0x8000) != 0 };

        if resolve_zero_scan_and_dispatch(fg, raw_ev, alt_down, ctrl_down) {
            1
        } else {
            // SAFETY: Pass unmatched releases and local-mode keys down to Windows normally.
            unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) }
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
        let Some(tid) = ensure_hook_thread() else {
            return false;
        };
        let Some(hwnd) = foreground_hwnd_matching(expected_title) else {
            clear_capture_target(session_id, "fg_mismatch");
            return false;
        };

        let raw_matches = if capture_os_combos {
            RAW_INPUT_ACTIVE.load(Ordering::Acquire)
                && SUBCLASSED_HWND.load(Ordering::Acquire) == hwnd
        } else {
            !RAW_INPUT_ACTIVE.load(Ordering::Acquire)
                && SUBCLASSED_HWND.load(Ordering::Acquire) == 0
        };
        if (HOOK_INSTALLED.load(Ordering::Acquire)
            || (capture_os_combos && RAW_INPUT_ACTIVE.load(Ordering::Acquire)))
            && raw_matches
            && ACTIVE_HWND.load(Ordering::Acquire) == hwnd
            && ACTIVE_SESSION_ID.load(Ordering::Acquire) == session_id
            && ACTIVE_CAPTURE_OS.load(Ordering::Acquire) == capture_os_combos
        {
            return capture_os_combos
                && (HOOK_PROVEN_LIVE.load(Ordering::Acquire)
                    || RAW_INPUT_ACTIVE.load(Ordering::Acquire));
        }

        // Install/remove foreground Raw Input & WndProc subclass OUTSIDE `shared_state()` lock.
        if capture_os_combos {
            install_raw_input_and_subclass(hwnd);
        } else {
            uninstall_raw_input_and_subclass();
        }
        let raw_ok = RAW_INPUT_ACTIVE.load(Ordering::Acquire);

        let armed_log = if let Ok(mut guard) = shared_state().lock() {
            let was_disarmed = guard.target.is_none();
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

            if was_disarmed {
                reset_counters();
                HOOK_PROVEN_LIVE.store(false, Ordering::Release);
                RAW_PROVEN_LIVE.store(false, Ordering::Release);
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
                Some(format!(
                    "Keyboard capture armed: session={session_id} hwnd=0x{hwnd:x} capture_os={capture_os_combos} raw_input={raw_ok}"
                ))
            } else {
                None
            }
        } else {
            return false;
        };

        // SAFETY: Requests dynamic `WH_KEYBOARD_LL` installation on the dedicated hook thread.
        unsafe {
            PostThreadMessageW(tid, WM_HOOK_ARM, 0, 0);
        }

        if let Some(msg) = armed_log {
            session_log(&msg);
        }

        capture_os_combos
            && (HOOK_PROVEN_LIVE.load(Ordering::Acquire)
                || RAW_INPUT_ACTIVE.load(Ordering::Acquire))
    }

    pub fn clear_capture_target(session_id: u64, reason: &str) {
        if ACTIVE_SESSION_ID.load(Ordering::Acquire) != session_id
            && ACTIVE_HWND.load(Ordering::Acquire) == 0
            && !HOOK_INSTALLED.load(Ordering::Acquire)
            && !RAW_INPUT_ACTIVE.load(Ordering::Acquire)
            && SUBCLASSED_HWND.load(Ordering::Acquire) == 0
        {
            return;
        }
        let disarm_log = if let Ok(mut guard) = shared_state().lock() {
            let owned_or_none = guard
                .target
                .as_ref()
                .is_none_or(|t| t.session_id == session_id);
            if !owned_or_none {
                return;
            }
            let was_armed = guard.target.is_some()
                || HOOK_INSTALLED.load(Ordering::Acquire)
                || RAW_INPUT_ACTIVE.load(Ordering::Acquire)
                || SUBCLASSED_HWND.load(Ordering::Acquire) != 0;
            ACTIVE_HWND.store(0, Ordering::Release);
            ACTIVE_SESSION_ID.store(0, Ordering::Release);
            ACTIVE_CAPTURE_OS.store(false, Ordering::Release);
            HOOK_PROVEN_LIVE.store(false, Ordering::Release);
            RAW_PROVEN_LIVE.store(false, Ordering::Release);
            LAST_LL_EVENT_MS.store(0, Ordering::Release);
            if guard.tracker.has_held_keys() {
                let released = guard.tracker.release_all();
                if let Some(ref target) = guard.target {
                    if !released.is_empty() {
                        let _ = target.cmd_tx.send(SessionCommand::Input(released));
                    }
                }
            }
            guard.target = None;

            if was_armed {
                let ll_calls = HOOK_CALLS.swap(0, Ordering::Relaxed);
                let raw_calls = RAW_CALLS.swap(0, Ordering::Relaxed);
                let fwd = HOOK_FORWARDED.swap(0, Ordering::Relaxed);
                let sys = HOOK_SYS_COMBOS.swap(0, Ordering::Relaxed);
                let fg_miss = HOOK_FG_MISMATCH.swap(0, Ordering::Relaxed);
                let lock_miss = HOOK_LOCK_MISS.swap(0, Ordering::Relaxed);
                let pass = HOOK_PASSTHROUGH.swap(0, Ordering::Relaxed);
                Some(format!(
                    "Keyboard capture disarmed: session={session_id} reason={reason} ll_calls={ll_calls} raw_calls={raw_calls} fwd={fwd} sys={sys} fg_miss={fg_miss} lock_miss={lock_miss} pass={pass}"
                ))
            } else {
                None
            }
        } else {
            None
        };

        // Always restore Raw Input & WndProc subclass OUTSIDE `shared_state()` lock.
        uninstall_raw_input_and_subclass();

        if let Some(tid) = HOOK_THREAD_ID.get().copied().flatten() {
            // SAFETY: Requests asynchronous `UnhookWindowsHookEx` on the dedicated hook thread.
            unsafe {
                PostThreadMessageW(tid, WM_HOOK_DISARM, 0, 0);
            }
        }

        if let Some(msg) = disarm_log {
            session_log(&msg);
        }
    }

    pub fn capture_mode_status() -> &'static str {
        let ll_live = HOOK_PROVEN_LIVE.load(Ordering::Relaxed);
        let ll_installed = HOOK_INSTALLED.load(Ordering::Relaxed);
        let raw_active = RAW_INPUT_ACTIVE.load(Ordering::Relaxed);
        let raw_live = RAW_PROVEN_LIVE.load(Ordering::Relaxed);

        if ll_live && raw_active {
            "LL hook + Raw Input"
        } else if ll_live {
            "Low-level hook (active)"
        } else if raw_active && raw_live {
            "Raw Input (LL hook blocked)"
        } else if raw_active {
            "Raw Input + LL hook (ready)"
        } else if ll_installed {
            "Low-level hook (ready)"
        } else {
            "Window fallback"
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

    pub fn clear_capture_target(_session_id: u64, _reason: &str) {}

    pub fn capture_mode_status() -> &'static str {
        "Window fallback"
    }
}

pub use win_hook::{capture_mode_status, clear_capture_target, sync_capture_target};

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

    #[test]
    fn syncs_external_modifiers_for_generic_and_preheld_combos() {
        // Generic VK_MENU / VK_CONTROL / VK_SHIFT normalize to XT scancodes
        assert_eq!(normalize_win_scancode(VK_MENU, 0, false), Some((false, 0x38)));
        assert_eq!(normalize_win_scancode(VK_CONTROL, 0, false), Some((false, 0x1D)));
        assert_eq!(normalize_win_scancode(VK_SHIFT, 0, false), Some((false, 0x2A)));

        // Alt already held before focus -> Tab is still detected as system combo & forwarded
        let mut tracker = HookKeyTracker::new();
        tracker.sync_external_modifiers(false, true);
        assert!(is_system_combo_key(VK_TAB, tracker.alt_held(), tracker.ctrl_held()));
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_TAB,
                    scan_code: 0x0F,
                    extended: false,
                    pressed: true,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x0F)],
                sync_clipboard: false,
            }
        );

        // Ctrl+Alt already held before focus -> End synthesizes LCtrl+LAlt+Del (SAS)
        let mut tracker = HookKeyTracker::new();
        tracker.sync_external_modifiers(true, true);
        match tracker.process(
            RawKeyEvent {
                vk_code: VK_END,
                scan_code: 0x4F,
                extended: true,
                pressed: true,
            },
            false,
        ) {
            HookDecision::Forward { events, .. } => {
                assert!(events.contains(&FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::empty(),
                    0x1D
                )));
                assert!(events.contains(&FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::empty(),
                    0x38
                )));
                assert!(events.contains(&FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::EXTENDED,
                    0x53
                )));
            }
            other => panic!("expected Forward SAS for pre-held Ctrl+Alt+End, got {other:?}"),
        }
    }

    #[test]
    fn never_swallows_unmatched_key_up_to_avoid_stuck_local_modifiers() {
        let mut tracker = HookKeyTracker::new();

        // Releasing Alt / Ctrl / Shift / Win / Tab without a prior swallowed press MUST PassThrough
        for (vk, scan, ext) in [
            (VK_LMENU, 0x38, false),
            (VK_LCONTROL, 0x1D, false),
            (VK_LSHIFT, 0x2A, false),
            (VK_LWIN, 0x5B, true),
            (VK_TAB, 0x0F, false),
        ] {
            assert_eq!(
                tracker.process(
                    RawKeyEvent {
                        vk_code: vk,
                        scan_code: scan,
                        extended: ext,
                        pressed: false,
                    },
                    true,
                ),
                HookDecision::PassThrough
            );
        }

        // Matched press followed by release MUST Forward both press and release cleanly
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
                    vk_code: VK_LMENU,
                    scan_code: 0x38,
                    extended: false,
                    pressed: false,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::RELEASE,
                    0x38
                )],
                sync_clipboard: false,
            }
        );
    }

    #[test]
    fn decodes_raw_input_keyboard_events_and_ctrl_alt_end() {
        assert_eq!(raw_keyboard_to_event(0xFF, 0x1D, 0), None);

        assert_eq!(
            raw_keyboard_to_event(0x10, 0x2A, 0),
            Some(RawKeyEvent {
                vk_code: VK_LSHIFT,
                scan_code: 0x2A,
                extended: false,
                pressed: true,
            })
        );
        assert_eq!(
            raw_keyboard_to_event(0x10, 0x36, 0x01),
            Some(RawKeyEvent {
                vk_code: VK_RSHIFT,
                scan_code: 0x36,
                extended: false,
                pressed: false,
            })
        );
        assert_eq!(
            raw_keyboard_to_event(0x11, 0x1D, 0x02),
            Some(RawKeyEvent {
                vk_code: VK_RCONTROL,
                scan_code: 0x1D,
                extended: true,
                pressed: true,
            })
        );
        assert_eq!(
            raw_keyboard_to_event(0x12, 0x38, 0x02),
            Some(RawKeyEvent {
                vk_code: VK_RMENU,
                scan_code: 0x38,
                extended: true,
                pressed: true,
            })
        );
        assert_eq!(
            raw_keyboard_to_event(VK_LWIN as u16, 0x5B, 0x02),
            Some(RawKeyEvent {
                vk_code: VK_LWIN,
                scan_code: 0x5B,
                extended: true,
                pressed: true,
            })
        );

        let mut tracker = HookKeyTracker::new();
        let ctrl = raw_keyboard_to_event(0x11, 0x1D, 0).unwrap();
        let alt = raw_keyboard_to_event(0x12, 0x38, 0).unwrap();
        let end = raw_keyboard_to_event(VK_END as u16, 0x4F, 0x02).unwrap();
        let _ = tracker.process(ctrl, true);
        let _ = tracker.process(alt, true);
        match tracker.process(end, true) {
            HookDecision::Forward { events, .. } => {
                assert!(events.contains(&FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::EXTENDED,
                    0x53
                )));
            }
            other => panic!("expected Forward SAS for RawInput Ctrl+Alt+End, got {other:?}"),
        }
    }

    #[test]
    fn translates_alt_pageup_and_pagedown_to_remote_alt_tab_switching() {
        let mut tracker = HookKeyTracker::new();

        // Unmatched PageUp/PageDown releases must pass through untouched
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_PRIOR,
                    scan_code: 0x49,
                    extended: true,
                    pressed: false,
                },
                true,
            ),
            HookDecision::PassThrough
        );
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_NEXT,
                    scan_code: 0x51,
                    extended: true,
                    pressed: false,
                },
                true,
            ),
            HookDecision::PassThrough
        );

        // Hold LAlt -> Alt+PageUp sends Tab down while Alt stays held, then Tab up on release
        let _ = tracker.process(
            RawKeyEvent {
                vk_code: VK_LMENU,
                scan_code: 0x38,
                extended: false,
                pressed: true,
            },
            true,
        );
        assert!(is_system_combo_key(
            VK_PRIOR,
            tracker.alt_held(),
            tracker.ctrl_held()
        ));
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_PRIOR,
                    scan_code: 0x49,
                    extended: true,
                    pressed: true,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::empty(),
                    0x0F
                )],
                sync_clipboard: false,
            }
        );
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_PRIOR,
                    scan_code: 0x49,
                    extended: true,
                    pressed: false,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::RELEASE,
                    0x0F
                )],
                sync_clipboard: false,
            }
        );

        // While LAlt is still held -> Alt+PageDown emits LShift+Tab down, then Tab+LShift up
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_NEXT,
                    scan_code: 0x51,
                    extended: true,
                    pressed: true,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x2A),
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x0F),
                ],
                sync_clipboard: false,
            }
        );
        assert_eq!(
            tracker.process(
                RawKeyEvent {
                    vk_code: VK_NEXT,
                    scan_code: 0x51,
                    extended: true,
                    pressed: false,
                },
                true,
            ),
            HookDecision::Forward {
                events: vec![
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x0F),
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x2A),
                ],
                sync_clipboard: false,
            }
        );
    }
}
