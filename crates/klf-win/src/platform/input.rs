//! Simulated keys (SendInput). Every call reports whether Windows accepted ALL events
//! (0 when blocked, e.g. towards an administrator window).

use std::mem::size_of;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

const VK_C: u16 = 0x43;
const VK_V: u16 = 0x56;

/// 1.8.5: every key this program sends carries this value, so that keys sent by other programs
/// (on-screen keyboard, AutoHotkey, remote tools) are still counted as the user's.
pub const OUR_MARK: usize = 0x4B4C_4658; // "KLFX"

fn key(vk: u16, up: bool, extended: bool) -> INPUT {
    // SAFETY: MapVirtualKeyW has no pointer arguments.
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    let mut flags = 0;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: OUR_MARK } },
    }
}

fn unicode(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: 0, wScan: unit, dwFlags: flags, time: 0, dwExtraInfo: OUR_MARK } },
    }
}

/// Sends all events at once. If only part went through, the keys pressed are released again
/// so that Ctrl/Shift never stay "stuck".
fn send(inputs: &[INPUT]) -> bool {
    if inputs.is_empty() {
        return true;
    }
    // SAFETY: valid slice, correct structure size.
    let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        return true;
    }
    if sent > 0 {
        // SAFETY: reading the union field we wrote (keyboard inputs only).
        let release: Vec<INPUT> = inputs
            .iter()
            .filter_map(|i| unsafe {
                let k = i.Anonymous.ki;
                if k.dwFlags & KEYEVENTF_KEYUP == 0 && k.dwFlags & KEYEVENTF_UNICODE == 0 {
                    Some(key(k.wVk, true, k.dwFlags & KEYEVENTF_EXTENDEDKEY != 0))
                } else {
                    None
                }
            })
            .collect();
        // SAFETY: as above.
        unsafe {
            SendInput(release.len() as u32, release.as_ptr(), size_of::<INPUT>() as i32);
        }
    }
    false
}

fn combo(modifier: u16, k: u16, extended: bool) -> bool {
    send(&[key(modifier, false, false), key(k, false, extended), key(k, true, extended), key(modifier, true, false)])
}

pub fn copy() -> bool {
    combo(VK_CONTROL, VK_C, false)
}

pub fn paste() -> bool {
    combo(VK_CONTROL, VK_V, false)
}

/// Shift+Home: Home is an extended key (without the flag it can become "7" of the keypad).
pub fn select_to_line_start() -> bool {
    combo(VK_SHIFT, VK_HOME, true)
}

/// 1.8.5: Shift+Up then Shift+Home, in ONE SendInput (the selection grows by one displayed line).
pub fn select_up_to_line_start() -> bool {
    send(&[
        key(VK_SHIFT, false, false),
        key(VK_UP, false, true),
        key(VK_UP, true, true),
        key(VK_HOME, false, true),
        key(VK_HOME, true, true),
        key(VK_SHIFT, true, false),
    ])
}

/// 1.8.7: Delete (takes an autocompletion suggestion away).
pub fn delete_key() -> bool {
    send(&[key(VK_DELETE, false, true), key(VK_DELETE, true, true)])
}

/// 1.8.6: Shift+Left `n` times (the text just pasted selected again).
pub fn select_back(n: usize) -> bool {
    let mut v = Vec::with_capacity(2 + n * 2);
    v.push(key(VK_SHIFT, false, false));
    for _ in 0..n {
        v.push(key(VK_LEFT, false, true));
        v.push(key(VK_LEFT, true, true));
    }
    v.push(key(VK_SHIFT, true, false));
    send(&v)
}

/// 1.8.5: Right arrow: the selection collapses to its end (where the caret was).
pub fn collapse_right() -> bool {
    send(&[key(VK_RIGHT, false, true), key(VK_RIGHT, true, true)])
}

/// 1.8.5: Shift+Down (one displayed line back).
pub fn select_down() -> bool {
    combo(VK_SHIFT, VK_DOWN, true)
}

pub fn home() -> bool {
    send(&[key(VK_HOME, false, true), key(VK_HOME, true, true)])
}

pub fn end() -> bool {
    send(&[key(VK_END, false, true), key(VK_END, true, true)])
}

/// ONE SendInput: `backspaces` x Backspace, then the text as Unicode characters (consoles).
pub fn replace(backspaces: usize, text: &str) -> bool {
    let mut v = Vec::with_capacity(backspaces * 2 + text.len() * 4);
    for _ in 0..backspaces {
        v.push(key(VK_BACK, false, false));
        v.push(key(VK_BACK, true, false));
    }
    for unit in text.encode_utf16() {
        v.push(unicode(unit, false));
        v.push(unicode(unit, true));
    }
    let ok = send(&v);
    // 1.9.5: the characters sent are not left in memory (terminal text)
    for i in v.iter_mut() {
        // SAFETY: writing zeros over plain data (INPUT is a C struct of integers); volatile, so
        // that it is not left out before the vector is freed.
        unsafe { std::ptr::write_volatile(i as *mut INPUT, std::mem::zeroed()) };
    }
    std::hint::black_box(&v);
    ok
}

/// 1.8.5: the same, at a gentle pace (the Windows 11 Notepad loses characters sent too fast):
/// the Backspaces, a short pause, then the text 8 characters at a time. A few milliseconds in all
/// for a word. false (nothing more sent) as soon as one part is refused.
pub fn replace_paced(backspaces: usize, text: &str) -> bool {
    let mut v = Vec::with_capacity(backspaces * 2);
    for _ in 0..backspaces {
        v.push(key(VK_BACK, false, false));
        v.push(key(VK_BACK, true, false));
    }
    if !v.is_empty() && !send(&v) {
        return false;
    }
    std::thread::sleep(std::time::Duration::from_millis(8));
    let units: Vec<u16> = text.encode_utf16().collect();
    for chunk in units.chunks(8) {
        let mut v = Vec::with_capacity(chunk.len() * 2);
        for &u in chunk {
            v.push(unicode(u, false));
            v.push(unicode(u, true));
        }
        if !send(&v) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    true
}

/// 1.8.5: `replace_paced` on a worker thread (the UI thread runs the keyboard hooks and must
/// never sleep). Calls are serialised: one sending at a time, in order.
pub fn replace_paced_async(backspaces: usize, text: String) {
    replace_paced_then(backspaces, text, || {});
}

static TYPING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 1.8.6: text is being typed by a worker thread right now.
pub fn typing_in_progress() -> bool {
    TYPING.load(std::sync::atomic::Ordering::SeqCst) > 0
}

pub fn replace_paced_then(backspaces: usize, text: String, then: impl FnOnce() + Send + 'static) {
    use std::sync::atomic::Ordering::SeqCst;
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TYPING.fetch_add(1, SeqCst);
    let started = std::thread::Builder::new().name("klf-type".into()).spawn(move || {
        let _g = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ok = replace_paced(backspaces, &text);
        TYPING.fetch_sub(1, SeqCst);
        if ok {
            then();
        }
    });
    if started.is_err() {
        TYPING.fetch_sub(1, SeqCst);
    }
}

/// 1.8.5: the counting hook may have missed input (removed by Windows and not yet put back).
pub fn counting_unsure() -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    !CAPS_HOOK_ON.load(SeqCst) || hook_lost(LAST_EVENT.load(SeqCst))
}

fn down(vk: u16) -> bool {
    // SAFETY: no pointers.
    (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
}

/// 2.0.1: a mouse button (left, right, middle, side buttons) is held down now.
pub fn mouse_held() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2].iter().any(|k| down(*k))
}

/// 1.9.4: the key or button the user holds down NOW (bit 15 only), named for the journal: mouse
/// buttons, Tab, Enter, arrows, Page Up/Down. `hotkey_vk` is left out.
pub fn held_now(hotkey_vk: u16) -> Option<&'static str> {
    const KEYS: [(u16, &str); 11] = [
        (VK_LBUTTON, "left mouse button held"), (VK_RBUTTON, "right mouse button held"), (VK_MBUTTON, "middle mouse button held"),
        (VK_TAB, "Tab held"), (VK_RETURN, "Enter held"), (VK_LEFT, "Left arrow held"), (VK_RIGHT, "Right arrow held"),
        (VK_UP, "Up arrow held"), (VK_DOWN, "Down arrow held"), (VK_PRIOR, "Page Up held"), (VK_NEXT, "Page Down held"),
    ];
    KEYS.iter().find(|(k, _)| *k != hotkey_vk && down(*k)).map(|(_, n)| *n)
}

/// 1.9.4: the mouse button, Tab or Enter pressed since the previous call (bit 0 of GetAsyncKeyState),
/// named. EVERY key is read (each read clears its flag): the 1.9.3 purge stopped at the first flag
/// found (`any`), leaving the others (Enter, Tab) to cancel the next F10.
pub fn pressed_since_last_call(hotkey_vk: u16) -> Option<&'static str> {
    const KEYS: [(u16, &str); 5] = [(VK_LBUTTON, "left click (Windows flag)"), (VK_RBUTTON, "right click (Windows flag)"), (VK_MBUTTON, "middle click (Windows flag)"), (VK_TAB, "Tab (Windows flag)"), (VK_RETURN, "Enter (Windows flag)")];
    let mut found = None;
    for (k, n) in KEYS {
        // every key is asked (each call clears its flag)
        // SAFETY: no pointers.
        if k != hotkey_vk && (unsafe { GetAsyncKeyState(k as i32) } as u16) & 1 != 0 && found.is_none() {
            found = Some(n);
        }
    }
    found
}

// Every press of Caps Lock, seen by a low-level keyboard hook when Windows dispatches it,
// whatever window has the focus (GetKeyState alone can be stale, audit 1.3.7 P2).
// The hook only COUNTS Caps Lock presses: no other key is looked at or kept.
static CAPS_PRESSES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// 1.8.5: how many keys the USER pressed (not injected; the layout hotkey, modifiers and Caps Lock
/// left out) and how
/// many mouse clicks: only counted, never which key. A quick second F10 toggles the text just
/// pasted only if nothing but the hotkey was pressed in between.
static USER_KEYS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static USER_CLICKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// the layout hotkey (F10 by default): its own presses are not "other keys"
static HOTKEY_VK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 1.9.4: with its modifiers (MOD_ALT 1, MOD_CONTROL 2, MOD_SHIFT 4, MOD_WIN 8): the key alone,
/// without them, is a key typed by the user (Ctrl+Alt+K: a plain K is counted).
static HOTKEY_MODS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub fn set_hotkey_vk(vk: u32, mods: u32) {
    HOTKEY_VK.store(vk, std::sync::atomic::Ordering::SeqCst);
    HOTKEY_MODS.store(mods, std::sync::atomic::Ordering::SeqCst);
}
/// 1.9.4: the Caps Lock hotkey (F9 by default) is left out of the counted keys too (its repeats
/// while held are not keys typed during the fix)
static CASE_HOTKEY_VK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static CASE_HOTKEY_MODS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub fn set_case_hotkey_vk(vk: u32, mods: u32) {
    CASE_HOTKEY_VK.store(vk, std::sync::atomic::Ordering::SeqCst);
    CASE_HOTKEY_MODS.store(mods, std::sync::atomic::Ordering::SeqCst);
}
/// 1.9.4 (keyboard hook): the modifiers `mods` (MOD_* bits) are all held now.
fn mods_held(mods: u32) -> bool {
    [(1, VK_MENU), (2, VK_CONTROL), (4, VK_SHIFT)].iter().all(|(bit, vk)| mods & bit == 0 || down(*vk))
        && (mods & 8 == 0 || down(VK_LWIN) || down(VK_RWIN))
}

/// 1.8.5: last event seen by the hooks of this module (GetTickCount, ms) and their handles, to see
/// whether Windows removed them (it does, silently, when a hook answers too slowly).
static LAST_EVENT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static CAPS_HHOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static CLICK_HHOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn tick32() -> u32 {
    // SAFETY: no arguments.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount() }
}

/// When the last keyboard or mouse input of the session happened (GetTickCount, ms).
pub fn last_input_tick() -> Option<u32> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: structure sized.
    (unsafe { GetLastInputInfo(&mut li) } != 0).then_some(li.dwTime)
}

/// A hook that saw nothing for more than 2 s while the session had input after its last event:
/// Windows removed it. (Low-level hooks see every input, injected or not.)
pub fn hook_lost(last_event: u32) -> bool {
    let Some(input) = last_input_tick() else { return false };
    let since_input = tick32().wrapping_sub(input);
    let since_event = tick32().wrapping_sub(last_event);
    // the latest input is more recent than the hook's latest event, by more than 2 s, and that
    // input itself is at least 1 s old (the hook had time to see it)
    since_event > since_input.saturating_add(2_000) && (1_000..600_000).contains(&since_input)
}

/// The window in front receives input our hooks never see (a program run as administrator:
/// Windows keeps its input from us), so "no event" proves nothing.
pub fn foreground_hides_input() -> bool {
    let fg = crate::platform::target::foreground();
    fg.is_null() || crate::platform::target::info(fg).elevated == Some(true)
}

/// 2.0.1: the Caps Lock / click hooks look lost (no event for a while although the session had
/// input) and that input may have been ours to see: to be confirmed by the probe (`send_probe`).
pub fn suspect() -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    CAPS_HOOK_ON.load(SeqCst) && hook_lost(LAST_EVENT.load(SeqCst)) && !foreground_hides_input()
}

/// 2.0.1: the probe bits these hooks must set when alive (only the hooks installed).
pub fn probe_expect() -> u32 {
    use std::sync::atomic::Ordering::SeqCst;
    let mut e = 0;
    if CAPS_HOOK_ON.load(SeqCst) {
        e |= klf_core::hooks::SEEN_CAPS_KEY;
    }
    if CLICK_HOOK_ON.load(SeqCst) {
        e |= klf_core::hooks::SEEN_CLICK_MOUSE;
    }
    e
}

/// The Caps Lock / click hooks are reinstalled if Windows removed them (at most every 30 s).
/// 2.0.1: only when the probe CONFIRMED the loss (`confirmed_lost`), or when they are wanted but
/// absent (a reinstall failed). false = could not.
pub fn check_hooks(confirmed_lost: bool) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    use windows_sys::Win32::UI::WindowsAndMessaging::UnhookWindowsHookEx;
    static LAST_FIX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    // wanted but absent (a reinstall failed): still an alert, tried again every 30 s
    let absent = WANTED.load(SeqCst) && !CAPS_HOOK_ON.load(SeqCst);
    if !absent && !confirmed_lost {
        return true;
    }
    let now = tick32();
    let last = LAST_FIX.load(SeqCst);
    // (a loss confirmed by the probe is repaired at once: the probe itself comes at most every 30 s)
    if !confirmed_lost && last != 0 && now.wrapping_sub(last) < 30_000 {
        return !absent; // repaired less than 30 s ago: not again yet (never a loop)
    }
    LAST_FIX.store(now, SeqCst);
    for h in [CAPS_HHOOK.swap(0, SeqCst), CLICK_HHOOK.swap(0, SeqCst)] {
        if h != 0 {
            // SAFETY: a hook of ours (already removed by Windows: the call just fails).
            unsafe { UnhookWindowsHookEx(h as _) };
        }
    }
    CAPS_HOOK_ON.store(false, SeqCst);
    CLICK_HOOK_ON.store(false, SeqCst);
    LAST_EVENT.store(tick32(), SeqCst);
    crate::util::log(if absent { "Keyboard hook (Caps Lock, clicks) missing: installed again" } else { "Keyboard hook (Caps Lock, clicks) removed by Windows (confirmed: the probe was not seen): put back" });
    watch_caps_lock()
}

// ---- 2.0.1: probe of the low-level hooks (see klf_core::hooks) ----

/// mark of the probe events (dwExtraInfo): seen by our hooks, never counted as the user's input
pub const PROBE_MARK: usize = 0x4B4C_4650; // "KLFP"
/// an unassigned virtual key: its lone key-up is ignored by programs
const PROBE_VK: u16 = 0xE8;
static PROBE_SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// (hooks) this hook saw the probe
pub fn note_probe(bit: u32) {
    PROBE_SEEN.fetch_or(bit, std::sync::atomic::Ordering::SeqCst);
}

/// the probe bits set since the last `send_probe`
pub fn probe_seen() -> u32 {
    PROBE_SEEN.load(std::sync::atomic::Ordering::SeqCst)
}

/// (hooks) an event injected with the probe mark
pub fn is_probe(flags_injected: bool, extra: usize) -> bool {
    flags_injected && extra == PROBE_MARK
}

/// 2.0.1: the mouse part of the probe. The Windows test showed that a relative move of 0,0 and a
/// wheel turn of 0 never reach the low-level mouse hooks (Windows drops an event that changes
/// nothing); an ABSOLUTE move to the very pixel where the pointer is does, and the pointer stays
/// put (checked by the test). The test tries every form of `PROBE_KINDS`; `PROBE_MOUSE` is used.
pub const PROBE_KINDS: [(u8, &str); 4] = [(1, "relative move 0,0"), (2, "wheel 0"), (3, "absolute move to the pointer"), (4, "horizontal wheel 0")];
/// (the Windows test of 01/12: forms 1, 2 and 4 never reach the low-level mouse hooks, form 3 does)
pub const PROBE_MOUSE: u8 = 3;

/// 2.0.1: the mouse part of the probe may be sent now: no button held (a drag would
/// see the pointer pulled back), the pointer shown and not confined (a game or a full-screen capture
/// could take an absolute move as a jump), and no input in the last 250 ms (the user moving the
/// mouse between the reading of the pointer and the probe). Otherwise the probe is the key alone,
/// and only the keyboard hooks are judged.
pub fn probe_mouse_ok() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClipCursor, GetCursorInfo, GetSystemMetrics, CURSORINFO, CURSOR_SHOWING, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};
    if mouse_held() || last_input_tick().is_none_or(|t| tick32().wrapping_sub(t) < 250) {
        return false;
    }
    // SAFETY: structures sized and written by Windows; metrics have no pointers.
    unsafe {
        let mut ci: CURSORINFO = std::mem::zeroed();
        ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 || ci.flags & CURSOR_SHOWING == 0 {
            return false;
        }
        let mut clip = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetClipCursor(&mut clip) == 0 {
            return false;
        }
        let (vx, vy) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
        let (vw, vh) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
        clip.left <= vx && clip.top <= vy && clip.right >= vx + vw && clip.bottom >= vy + vh
    }
}

/// The mouse event of form `kind`; None when the pointer cannot be read (form 3: never a move to 0,0).
fn probe_mouse_input(kind: u8) -> Option<INPUT> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};
    let (mut dx, mut dy, mut flags) = (0i32, 0i32, MOUSEEVENTF_MOVE);
    match kind {
        2 => flags = MOUSEEVENTF_WHEEL,
        3 => {
            let mut p = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
            // SAFETY: point written; metrics have no pointers.
            unsafe {
                if GetCursorPos(&mut p) == 0 {
                    return None;
                }
                let (vx, vy) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
                let (vw, vh) = (GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2), GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2));
                // centre of the pixel, on the 0..65535 scale of the virtual desktop
                dx = (((p.x - vx) as i64 * 65_536 + 32_768) / vw as i64) as i32;
                dy = (((p.y - vy) as i64 * 65_536 + 32_768) / vh as i64) as i32;
            }
            flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        }
        4 => flags = MOUSEEVENTF_HWHEEL,
        _ => {}
    }
    Some(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: PROBE_MARK } } })
}

/// The probe: the mouse event of form `kind` (`PROBE_MOUSE` in use; the Windows test tries each of
/// `PROBE_KINDS`) and the key-up of an unassigned key, both marked, in ONE SendInput. true = Windows
/// took both.
/// `with_mouse` false: the key-up alone. Returns whether the mouse event went too (Some(false):
/// the key alone, only the keyboard hooks can be judged), None if Windows refused the probe.
pub fn send_probe_kind(kind: u8, with_mouse: bool) -> Option<bool> {
    PROBE_SEEN.store(0, std::sync::atomic::Ordering::SeqCst);
    let key_up = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: PROBE_VK, wScan: 0, dwFlags: KEYEVENTF_KEYUP, time: 0, dwExtraInfo: PROBE_MARK } },
    };
    let mouse = if with_mouse { probe_mouse_input(kind) } else { None };
    let mut inputs = Vec::with_capacity(2);
    inputs.extend(mouse);
    inputs.push(key_up);
    // SAFETY: valid slice, correct structure size (a key-up alone never leaves a key "stuck").
    let ok = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) as usize == inputs.len() };
    ok.then_some(mouse.is_some())
}

/// 2.0.1: the session is locked or disconnected (WM_WTSSESSION_CHANGE): no probe then.
static SESSION_AWAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn set_session_away(away: bool) {
    SESSION_AWAY.store(away, std::sync::atomic::Ordering::SeqCst);
}

/// 2.0.1: the desktop that receives the input is the user's ("Default"), not the secure desktop
/// (lock screen, UAC, Ctrl+Alt+Del: it cannot even be opened from here).
pub fn input_desktop_is_default() -> bool {
    use windows_sys::Win32::System::StationsAndDesktops::{CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_READOBJECTS, UOI_NAME};
    // SAFETY: handle closed below; the name buffer is sized in bytes.
    unsafe {
        let h = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if h.is_null() {
            return false;
        }
        let mut name = [0u16; 64];
        let mut need = 0u32;
        let ok = GetUserObjectInformationW(h as _, UOI_NAME, name.as_mut_ptr() as *mut core::ffi::c_void, std::mem::size_of_val(&name) as u32, &mut need) != 0;
        CloseDesktop(h);
        ok && crate::util::from_wide(&name).eq_ignore_ascii_case("Default")
    }
}

/// 2.0.1: a probe may be sent now: session here, input desktop ours, nothing being typed by us.
pub fn may_probe() -> bool {
    !SESSION_AWAY.load(std::sync::atomic::Ordering::SeqCst) && !typing_in_progress() && input_desktop_is_default()
}

/// 1.8.7: the last key the user pressed (the hotkey and modifiers aside) typed a character, and no
/// click came after it.
static LAST_CHAR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn last_key_was_character() -> bool {
    LAST_CHAR.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn user_activity() -> (u32, u32) {
    use std::sync::atomic::Ordering::SeqCst;
    (USER_KEYS.load(SeqCst), USER_CLICKS.load(SeqCst))
}

// 1.9.4: event times (ms, clock of the input events) of the hotkey's first key-down (not its
// repeats), of the last user click and of the last counted user key; 0 = never (bit 32 marks a
// time that was set). A click or key is "during the fix" if it came at or after the hotkey's press,
// whatever the order in which the hooks and WM_HOTKEY reach the UI thread.
static HOTKEY_DOWN_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HOTKEY_HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LAST_CLICK_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_KEY_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn stamp(t: u32) -> u64 {
    (1u64 << 32) | t as u64
}
fn stamped(v: u64) -> Option<u32> {
    (v >> 32 != 0).then_some(v as u32)
}
/// 1.9.4: event time of the press of a hotkey (F10/F9) seen by the keyboard hook, if it is recent
/// (less than 2 s old: a key-up missed by a hook removed meanwhile would leave an old time, that
/// would date every later click "during the fix"; the counters are used then).
pub fn hotkey_down_at() -> Option<u32> {
    let recent = stamped(HOTKEY_DOWN_AT.load(std::sync::atomic::Ordering::SeqCst)).filter(|t| tick32().wrapping_sub(*t) < 2_000);
    if recent.is_none() {
        // (a key-up missed: the next press dates itself again)
        HOTKEY_HELD.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    recent
}
/// 1.9.4: a user click, or a user key (other than the hotkeys and modifiers), at or after `since`.
pub fn input_since(since: u32) -> Option<&'static str> {
    use std::sync::atomic::Ordering::SeqCst;
    let after = |v: u64| stamped(v).is_some_and(|t| t.wrapping_sub(since) as i32 >= 0);
    if after(LAST_CLICK_AT.load(SeqCst)) {
        Some("mouse click")
    } else if after(LAST_KEY_AT.load(SeqCst)) {
        Some("key pressed")
    } else {
        None
    }
}

unsafe extern "system" fn click_hook(code: i32, wp: usize, lp: isize) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{CallNextHookEx, LLMHF_INJECTED, MSLLHOOKSTRUCT, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_RBUTTONDOWN};
    LAST_EVENT.store(tick32(), std::sync::atomic::Ordering::Relaxed);
    if code >= 0 {
        // SAFETY: for code >= 0, lp points to a MSLLHOOKSTRUCT (contract of WH_MOUSE_LL).
        let m = unsafe { &*(lp as *const MSLLHOOKSTRUCT) };
        // 2.0.1: the probe: noted, nothing else (never a click, never the user's input)
        if is_probe(m.flags & LLMHF_INJECTED != 0, m.dwExtraInfo) {
            note_probe(klf_core::hooks::SEEN_CLICK_MOUSE);
            // SAFETY: passes the event on unchanged.
            return unsafe { CallNextHookEx(std::ptr::null_mut(), code, wp, lp) };
        }
        // 2.0.2: the mouse used (moved, wheel: Shift+wheel scrolls sideways) = activity, and no
        // double Shift across a wheel turn
        if m.flags & LLMHF_INJECTED == 0 {
            DSHIFT_ACTIVE_AT.store(tick64(), std::sync::atomic::Ordering::Relaxed);
            if matches!(wp as u32, windows_sys::Win32::UI::WindowsAndMessaging::WM_MOUSEWHEEL | windows_sys::Win32::UI::WindowsAndMessaging::WM_MOUSEHWHEEL) {
                double_shift_reset();
            }
        }
    }
    if code >= 0 && matches!(wp as u32, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
        // SAFETY: for code >= 0, lp points to a MSLLHOOKSTRUCT (contract of WH_MOUSE_LL).
        let m = unsafe { &*(lp as *const MSLLHOOKSTRUCT) };
        LAST_CLICK_AT.store(stamp(m.time), std::sync::atomic::Ordering::SeqCst);
        double_shift_reset(); // 2.0.2: Shift+click is not a double Shift
        // 1.9.5: a click in the terminal (a right click pastes there): the run is forgotten
        if TERM_WATCH.load(std::sync::atomic::Ordering::Relaxed) {
            match TERM.try_lock() {
                Ok(mut t) => t.reset(),
                Err(_) => TERM_DIRTY.store(true, std::sync::atomic::Ordering::SeqCst),
            }
        }
        USER_CLICKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        LAST_CHAR.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: passes the event on unchanged.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wp, lp) }
}
static CAPS_HOOK_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CLICK_HOOK_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// the hooks were installed once (so their absence is an alert)
static WANTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Both counters are working (the quick toggle is allowed only then).
pub fn activity_watched() -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    CAPS_HOOK_ON.load(SeqCst) && CLICK_HOOK_ON.load(SeqCst)
}

// 1.9.5: F10 in Windows Terminal (klf_core::terminal). The keys typed while Windows Terminal is in
// front are followed in memory only (virtual keys, never characters), wiped on reset; never
// written anywhere. TERM_WATCH is on only when the option is on and Windows Terminal is in front.
static TERM: std::sync::Mutex<klf_core::terminal::Tracker> = std::sync::Mutex::new(klf_core::terminal::Tracker::new());
static TERM_WATCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// the Windows Terminal window followed: keys are followed only while IT is in front
static TERM_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// test builds of the Windows test only (environment KLF_TEST_TERMINAL=1 at start): keys injected
/// with this mark count as typed by the user (the test cannot type for real)
pub const TEST_TERMINAL_MARK: usize = 0x4B4C_4654;
static TERM_TEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// the hook met the tracker busy (F10 reading it): the run is forgotten at the next look
static TERM_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn term() -> std::sync::MutexGuard<'static, klf_core::terminal::Tracker> {
    TERM.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 1.9.5: a terminal window (Windows Terminal or a classic console) is in front: the typing
/// suggestions never look at the keys there (a password typed blind).
static TERM_FRONT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn set_terminal_front(on: bool) {
    TERM_FRONT.store(on, std::sync::atomic::Ordering::SeqCst);
}
pub fn terminal_front() -> bool {
    TERM_FRONT.load(std::sync::atomic::Ordering::Relaxed)
}

/// 1.9.5: follow (or not) the keys typed in the terminal window `hwnd`; the run is always forgotten.
/// `keep`: the same window is still followed (the 5 s check, or a foreground event about one of
/// its own windows): the run is kept; any other window, even briefly (A → B → A), forgets it.
pub fn set_terminal_watch(on: bool, hwnd: usize, keep: bool) {
    use std::sync::atomic::Ordering::SeqCst;
    static ONCE: std::sync::Once = std::sync::Once::new();
    if on {
        ONCE.call_once(|| {
            TERM_TEST.store(std::env::var("KLF_TEST_TERMINAL").is_ok_and(|v| v == "1"), SeqCst);
            // the run never goes to the page file nor to a crash dump
            let g = term();
            let p = &*g as *const klf_core::terminal::Tracker as *const core::ffi::c_void;
            let size = std::mem::size_of::<klf_core::terminal::Tracker>();
            // SAFETY: the address and size of a static that lives as long as the process.
            if unsafe { windows_sys::Win32::System::Memory::VirtualLock(p, size) } == 0 {
                crate::util::log("Terminal: memory of the followed keys could not be locked (kept anyway, memory only)");
            }
            // WerRegisterExcludedMemoryBlock exists since Windows 10 1703: looked up, never imported
            type Exclude = unsafe extern "system" fn(*const core::ffi::c_void, u32) -> i32;
            let name: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
            // SAFETY: a module of every process; the function has the documented signature.
            unsafe {
                let m = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(name.as_ptr());
                if let Some(f) = windows_sys::Win32::System::LibraryLoader::GetProcAddress(m, c"WerRegisterExcludedMemoryBlock".as_ptr() as *const u8) {
                    let f: Exclude = std::mem::transmute(f);
                    f(p, size as u32);
                }
            }
        });
    }
    let hwnd = if on { hwnd } else { 0 };
    // the same window still in front (5 s check): nothing changes, the run is kept
    if keep && TERM_WATCH.load(SeqCst) == on && TERM_HWND.load(SeqCst) == hwnd {
        return;
    }
    TERM_HWND.store(hwnd, SeqCst);
    if TERM_WATCH.swap(on, SeqCst) != on {
        crate::util::log(if on { "Terminal: Windows Terminal in front, keys followed for F10 (memory only)" } else { "Terminal: keys no longer followed" });
    }
    term().reset();
}

/// 1.9.5: a run left for 15 s is wiped even without a next key (timer of the UI thread).
pub fn terminal_expire() {
    if let Ok(mut t) = TERM.try_lock() {
        t.expire(tick64());
    }
}

/// 1.9.5: the run is forgotten (click, another window, session locked…).
pub fn terminal_reset() {
    if TERM_WATCH.load(std::sync::atomic::Ordering::SeqCst) {
        term().reset();
    }
}

/// 1.9.5: what F10 can convert in the terminal now, and the generation of the run.
pub fn terminal_snapshot() -> Option<(klf_core::terminal::Typed, u64)> {
    if !TERM_WATCH.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    let mut t = term();
    if TERM_DIRTY.swap(false, std::sync::atomic::Ordering::SeqCst) {
        t.break_run();
    }
    t.snapshot(tick64())
}
/// 1.9.5: why the terminal run is not usable now (journal only, never the keys).
pub fn terminal_why_not() -> &'static str {
    if !TERM_WATCH.load(std::sync::atomic::Ordering::SeqCst) {
        return "keys not followed (option off, managed PC, or Windows Terminal not seen in front)";
    }
    term().why_not(tick64()).unwrap_or("followed")
}
/// (a key or click the hook could not record also changes it)
pub fn terminal_generation() -> u64 {
    let g = term().generation();
    if TERM_DIRTY.load(std::sync::atomic::Ordering::SeqCst) { g.wrapping_add(1) } else { g }
}
pub fn terminal_adopt(text: &str) {
    term().adopt(text, tick64());
}
pub fn terminal_forget() {
    term().break_run();
}
fn tick64() -> u64 {
    // SAFETY: no arguments.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

/// 1.9.5 (keyboard hook): one key press while Windows Terminal is in front.
fn terminal_key(k: &windows_sys::Win32::UI::WindowsAndMessaging::KBDLLHOOKSTRUCT) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, LLKHF_INJECTED};
    let injected = k.flags & LLKHF_INJECTED != 0;
    if injected && k.dwExtraInfo == OUR_MARK {
        return; // our own Backspaces and characters
    }
    // never wait in the hook: a busy tracker (F10 reading it) = the run is not sure any more
    let Ok(mut t) = TERM.try_lock() else {
        TERM_DIRTY.store(true, std::sync::atomic::Ordering::SeqCst);
        return;
    };
    if injected && !(TERM_TEST.load(std::sync::atomic::Ordering::SeqCst) && k.dwExtraInfo == TEST_TERMINAL_MARK) {
        t.break_run(); // typed by another program: not followed
        return;
    }
    // SAFETY: no pointers.
    let fg = unsafe { GetForegroundWindow() };
    if fg as usize != TERM_HWND.load(std::sync::atomic::Ordering::SeqCst) {
        t.reset(); // another window is in front (its foreground event not handled yet)
        return;
    }
    // the modifiers of the F10 hotkey (Ctrl+F10…) pressed for it are not "other keys"
    let hotkey_mod = match k.vkCode as u16 {
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => HOTKEY_MODS.load(std::sync::atomic::Ordering::SeqCst) & 2 != 0,
        VK_MENU | VK_LMENU | VK_RMENU => HOTKEY_MODS.load(std::sync::atomic::Ordering::SeqCst) & 1 != 0,
        VK_LWIN | VK_RWIN => HOTKEY_MODS.load(std::sync::atomic::Ordering::SeqCst) & 8 != 0,
        _ => false,
    };
    if hotkey_mod {
        return;
    }
    let ctrl_alt_win = [VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN].iter().any(|v| down(*v));
    // SAFETY: no pointers (null pid).
    let hkl = unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout(GetWindowThreadProcessId(fg, std::ptr::null_mut())) } as usize;
    let stroke = klf_core::terminal::KeyStroke { vk: k.vkCode as u16, scan: k.scanCode as u16, shift: down(VK_SHIFT), hkl };
    t.key(stroke, ctrl_alt_win, tick64());
}

// ---- 2.0.2: double Shift = fix, watched by THIS hook (always in place, school included; it used
// to need the "fix while typing" hooks, public version only). On laptops F10 is often a media key.

/// message posted to the main window on a double Shift
pub const WM_APP_DOUBLE_SHIFT: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 12;
static DSHIFT_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static DSHIFT_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// 2.0.2: last use of the keyboard (another key than Shift) or of the mouse (GetTickCount64): a
/// double Shift after 5 minutes without any is someone waking the screen, not a fix
static DSHIFT_ACTIVE_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const DSHIFT_IDLE_MS: u64 = 5 * 60_000;
/// the Windows test (KLF_TEST_DSHIFT=1 at start): Shift keys injected with TEST_TERMINAL_MARK count
/// as the user's (the test cannot press keys for real)
static DSHIFT_TEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
thread_local! {
    /// (the hooks run on the UI thread only)
    static DSHIFT: std::cell::RefCell<klf_core::typing::DoubleShift> = std::cell::RefCell::new(klf_core::typing::DoubleShift::default());
}

/// 2.0.2: double Shift watched (setting on, not paused) and the window told.
pub fn set_double_shift(on: bool, hwnd: usize) {
    // (the program just started or the setting changed: counts as activity)
    DSHIFT_ACTIVE_AT.store(tick64(), std::sync::atomic::Ordering::Relaxed);
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| DSHIFT_TEST.store(std::env::var("KLF_TEST_DSHIFT").is_ok_and(|v| v == "1"), std::sync::atomic::Ordering::SeqCst));
    DSHIFT_HWND.store(hwnd, std::sync::atomic::Ordering::SeqCst);
    DSHIFT_ON.store(on, std::sync::atomic::Ordering::SeqCst);
    double_shift_reset();
}

fn double_shift_reset() {
    let _ = DSHIFT.try_with(|d| *d.borrow_mut() = klf_core::typing::DoubleShift::default());
}

/// (keyboard hook) one key event of the user (never an injected one, never the probe): a quick
/// Shift tap, then another, with nothing else between, no Ctrl/Alt/Win (Alt+Shift, Ctrl+Shift switch
/// the layout or the direction), no click (Shift+click selects).
fn double_shift_key(vk: u32, is_down: bool) {
    if !DSHIFT_ON.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let vk = vk as u16;
    let is_shift = matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT);
    let idle = tick64().saturating_sub(DSHIFT_ACTIVE_AT.load(std::sync::atomic::Ordering::Relaxed)) >= DSHIFT_IDLE_MS;
    if !is_shift {
        DSHIFT_ACTIVE_AT.store(tick64(), std::sync::atomic::Ordering::Relaxed);
    }
    let mods = matches!(vk, VK_CONTROL | VK_LCONTROL | VK_RCONTROL | VK_MENU | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN);
    if (!is_shift && !is_down) || mods {
        double_shift_reset();
        return;
    }
    let fired = DSHIFT.try_with(|d| d.borrow_mut().key(is_shift, is_down, tick64())).unwrap_or(false);
    if fired && idle {
        crate::util::log("Double Shift: nothing done (no other key nor mouse for 5 minutes: waking the screen?)");
        return;
    }
    if fired && ![VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN].iter().any(|k| down(*k)) {
        let h = DSHIFT_HWND.load(std::sync::atomic::Ordering::SeqCst);
        if h != 0 {
            // SAFETY: posting a message without pointers (a closed window only makes it fail).
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(h as _, WM_APP_DOUBLE_SHIFT, 0, 0) };
        }
    }
}

unsafe extern "system" fn caps_hook(code: i32, wp: usize, lp: isize) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{CallNextHookEx, KBDLLHOOKSTRUCT, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP};
    // trivial on purpose: a slow hook is skipped, then removed, by Windows
    LAST_EVENT.store(tick32(), std::sync::atomic::Ordering::Relaxed);
    if code >= 0 {
        // SAFETY: for code >= 0, lp points to a KBDLLHOOKSTRUCT (contract of WH_KEYBOARD_LL).
        let k = unsafe { &*(lp as *const windows_sys::Win32::UI::WindowsAndMessaging::KBDLLHOOKSTRUCT) };
        // 2.0.1: the probe: noted, nothing else (never a key of the user, never the terminal run)
        if is_probe(k.flags & windows_sys::Win32::UI::WindowsAndMessaging::LLKHF_INJECTED != 0, k.dwExtraInfo) {
            note_probe(klf_core::hooks::SEEN_CAPS_KEY);
            // SAFETY: passes the event on unchanged.
            return unsafe { CallNextHookEx(std::ptr::null_mut(), code, wp, lp) };
        }
        // 2.0.2: double Shift (keys of the user only: an injected key is not looked at)
        let test = DSHIFT_TEST.load(std::sync::atomic::Ordering::Relaxed) && k.dwExtraInfo == TEST_TERMINAL_MARK;
        if k.flags & windows_sys::Win32::UI::WindowsAndMessaging::LLKHF_INJECTED == 0 || test {
            let down = matches!(wp as u32, windows_sys::Win32::UI::WindowsAndMessaging::WM_KEYDOWN | windows_sys::Win32::UI::WindowsAndMessaging::WM_SYSKEYDOWN);
            double_shift_key(k.vkCode, down);
        }
    }
    // the key of a hotkey (with its modifiers held); for a key-up, the key alone
    let hotkey_key = |vk: u32| {
        vk != 0 && (vk == HOTKEY_VK.load(std::sync::atomic::Ordering::SeqCst) || vk == CASE_HOTKEY_VK.load(std::sync::atomic::Ordering::SeqCst))
    };
    let hotkey = |vk: u32| {
        use std::sync::atomic::Ordering::SeqCst;
        (vk != 0 && vk == HOTKEY_VK.load(SeqCst) && mods_held(HOTKEY_MODS.load(SeqCst)))
            || (vk != 0 && vk == CASE_HOTKEY_VK.load(SeqCst) && mods_held(CASE_HOTKEY_MODS.load(SeqCst)))
    };
    if code >= 0 && (wp as u32 == WM_KEYUP || wp as u32 == WM_SYSKEYUP) {
        // SAFETY: for code >= 0, lp points to a KBDLLHOOKSTRUCT (contract of WH_KEYBOARD_LL).
        let k = unsafe { &*(lp as *const KBDLLHOOKSTRUCT) };
        if hotkey_key(k.vkCode) {
            HOTKEY_HELD.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        if k.vkCode == VK_CAPITAL as u32 {
            CAPS_HELD.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    if code >= 0 && (wp as u32 == WM_KEYDOWN || wp as u32 == WM_SYSKEYDOWN) {
        // SAFETY: for code >= 0, lp points to a KBDLLHOOKSTRUCT (contract of WH_KEYBOARD_LL).
        // SAFETY: same structure.
        let k = unsafe { &*(lp as *const KBDLLHOOKSTRUCT) };
        // 1.9.4: time of the hotkey's first key-down (its repeats while held do not move it; a time
        // older than 2 s is renewed: a key-up missed meanwhile)
        let is_hotkey = hotkey(k.vkCode) || (hotkey_key(k.vkCode) && HOTKEY_HELD.load(std::sync::atomic::Ordering::SeqCst));
        if is_hotkey {
            let old = stamped(HOTKEY_DOWN_AT.load(std::sync::atomic::Ordering::SeqCst));
            let stale = old.is_none_or(|t| k.time.wrapping_sub(t) >= 2_000);
            if !HOTKEY_HELD.swap(true, std::sync::atomic::Ordering::SeqCst) || stale {
                HOTKEY_DOWN_AT.store(stamp(k.time), std::sync::atomic::Ordering::SeqCst);
            }
        }
        if !is_hotkey && TERM_WATCH.load(std::sync::atomic::Ordering::Relaxed) {
            terminal_key(k);
        }
        if k.vkCode == VK_CAPITAL as u32 {
            // 1.9.6: only the first key-down (a held Caps Lock repeats, but switches once)
            if !CAPS_HELD.swap(true, std::sync::atomic::Ordering::SeqCst) {
                CAPS_PRESSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        } else if (k.flags & windows_sys::Win32::UI::WindowsAndMessaging::LLKHF_INJECTED == 0 || k.dwExtraInfo != OUR_MARK)
            && !is_hotkey
            && !matches!(k.vkCode as u16, VK_SHIFT | VK_LSHIFT | VK_RSHIFT | VK_CONTROL | VK_LCONTROL | VK_RCONTROL | VK_MENU | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN)
        {
            USER_KEYS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            LAST_KEY_AT.store(stamp(k.time), std::sync::atomic::Ordering::SeqCst);
            // a character key (letters, digits, signs, space) without Ctrl/Alt: typing; anything
            // else (arrows, End, Home, Delete...) or Shift+navigation: not
            let ch = matches!(k.vkCode, 0x20 | 0x30..=0x39 | 0x41..=0x5A | 0x60..=0x6F | 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2);
            let ctrl_alt = [VK_CONTROL, VK_MENU].iter().any(|v| {
                // SAFETY: no pointers.
                (unsafe { GetAsyncKeyState(*v as i32) } as u16) & 0x8000 != 0
            });
            LAST_CHAR.store(ch && !ctrl_alt, std::sync::atomic::Ordering::Relaxed);
        }
    }
    // SAFETY: passes the event on unchanged.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wp, lp) }
}

/// Starts counting Caps Lock presses (once; UI thread, which pumps messages). false = no hook:
/// Caps Lock is then never touched after F9.
pub fn watch_caps_lock() -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowsHookExW, WH_KEYBOARD_LL};
    if CAPS_HOOK_ON.load(SeqCst) {
        return true;
    }
    // SAFETY: valid callback of this module; thread 0 = global (required for a low-level hook).
    let h = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(caps_hook), GetModuleHandleW(std::ptr::null()), 0) };
    let ok = !h.is_null();
    WANTED.store(true, SeqCst);
    CAPS_HHOOK.store(h as usize, SeqCst);
    // 1.8.5: clicks counted too (see USER_CLICKS)
    // SAFETY: valid callback of this module; thread 0 = global (required for a low-level hook).
    let m = unsafe { SetWindowsHookExW(windows_sys::Win32::UI::WindowsAndMessaging::WH_MOUSE_LL, Some(click_hook), GetModuleHandleW(std::ptr::null()), 0) };
    if !ok && !m.is_null() {
        // the keyboard hook failed: the mouse one is not kept alone (never piled up on retries)
        // SAFETY: the hook just installed.
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::UnhookWindowsHookEx(m) };
    }
    let m = if ok { m } else { std::ptr::null_mut() };
    CLICK_HHOOK.store(m as usize, SeqCst);
    CLICK_HOOK_ON.store(!m.is_null(), SeqCst);
    LAST_EVENT.store(tick32(), SeqCst);
    CAPS_HOOK_ON.store(ok, SeqCst);
    ok
}

/// Caps Lock presses counted since start; None when the hook is not in place.
pub fn caps_presses() -> Option<u32> {
    use std::sync::atomic::Ordering::SeqCst;
    CAPS_HOOK_ON.load(SeqCst).then(|| CAPS_PRESSES.load(SeqCst))
}

/// Caps Lock is on NOW, as seen by the thread that receives the keys (the window `hwnd`): our
/// thread shares its input state for the time of the reading (AttachThreadInput), so a change
/// made by the user since F9 is seen (audit 1.3.5, N3). None if it cannot be read.
pub fn caps_lock_on_now(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<bool> {
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsHungAppWindow};
    // SAFETY: thread ids only; detached right after the reading.
    unsafe {
        // a frozen window would give a stale state
        if IsHungAppWindow(hwnd) != 0 {
            return None;
        }
        let them = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
        let me = GetCurrentThreadId();
        if them == 0 || AttachThreadInput(me, them, 1) == 0 {
            return None;
        }
        let on = (GetKeyState(VK_CAPITAL as i32) & 1) != 0;
        AttachThreadInput(me, them, 0);
        CAPS_KNOWN.store(((on as u64) << 63) | (1 << 62) | caps_presses_now() as u64, std::sync::atomic::Ordering::SeqCst);
        Some(on)
    }
}

/// 1.9.6: the last Caps Lock state read for sure, with the number of Caps Lock presses counted by
/// the hook at that moment (bit 63: on, bit 62: known). A console window run by a program without
/// a message queue (cmd) cannot be read: its state is the last one known, switched by every press
/// seen since. A wrong guess is harmless there: the typed text would not match the screen.
static CAPS_KNOWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CAPS_HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn caps_presses_now() -> u32 {
    CAPS_PRESSES.load(std::sync::atomic::Ordering::SeqCst)
}
pub fn caps_lock_guess(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<bool> {
    caps_lock_on_now(hwnd).or_else(|| {
        let k = CAPS_KNOWN.load(std::sync::atomic::Ordering::SeqCst);
        if k & (1 << 62) == 0 || !activity_watched() {
            return None;
        }
        let presses = caps_presses_now().wrapping_sub(k as u32);
        Some(((k >> 63) == 1) ^ (presses % 2 == 1))
    })
}

/// One press of Caps Lock (switches it off when it was on).
pub fn press_caps_lock() -> bool {
    send(&[key(VK_CAPITAL, false, false), key(VK_CAPITAL, true, false)])
}

/// Shift, Ctrl, Alt or Win physically held now (Win+Right would move the window).
pub fn modifiers_down() -> bool {
    [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN].iter().any(|k| down(*k))
}

/// "Last word" (1.4.1 trial): Right (collapses the selection to the caret), then Shift+Left x
/// `n`, all in ONE SendInput (nothing typed by the user can come in between).
pub fn select_last(n: usize) -> bool {
    let mut v = Vec::with_capacity(4 + n * 2);
    v.push(key(VK_RIGHT, false, true));
    v.push(key(VK_RIGHT, true, true));
    v.push(key(VK_SHIFT, false, false));
    for _ in 0..n {
        v.push(key(VK_LEFT, false, true));
        v.push(key(VK_LEFT, true, true));
    }
    v.push(key(VK_SHIFT, true, false));
    send(&v)
}

/// `n` x Right arrow (extended key), in one SendInput.
pub fn right(n: usize) -> bool {
    let mut v = Vec::with_capacity(n * 2);
    for _ in 0..n {
        v.push(key(VK_RIGHT, false, true));
        v.push(key(VK_RIGHT, true, true));
    }
    send(&v)
}

/// Waits until the hotkey and Ctrl/Alt/Shift/Win are released; false after `timeout_ms`.
pub fn wait_keys_released(hotkey_vk: u16, timeout_ms: u64) -> bool {
    let mut waited = 0;
    loop {
        let held = (hotkey_vk != 0 && down(hotkey_vk))
            || [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN].iter().any(|k| down(*k));
        if !held {
            return true;
        }
        if waited >= timeout_ms {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        waited += 10;
    }
}
