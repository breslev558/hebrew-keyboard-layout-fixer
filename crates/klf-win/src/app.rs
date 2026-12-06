//! The application: hidden top-level window (hotkey, tray icon, clipboard owner), tray menu,
//! worker thread for F10. The UI thread never blocks; F10 runs on a worker thread.

use crate::host::WinHost;
use crate::platform::{sys, target};
use crate::util::{log, settings_path, wide};
use crate::{bubble, settings_ui};
use klf_core::flow::{self, Outcome};
use klf_core::i18n::{text, text_with_key, Lang, Msg};
use klf_core::settings::{key_to_vk, Action, AppSettings, UiLanguage, KEY_NONE};
use std::cell::{Cell, RefCell};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::LoadIconWithScaleDown;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const WM_APP_TRAY: u32 = WM_APP + 1;
pub const WM_APP_DONE: u32 = WM_APP + 2;
/// Posted by a second copy started with --settings.
pub const WM_APP_SETTINGS: u32 = WM_APP + 3;
/// A hotkey pressed during a conversion, run once the conversion (and its clipboard restore) is over.
const WM_APP_PENDING: u32 = WM_APP + 4;
/// update (1.5.5): wparam 1 = a new version was found, 2 = installed (quit), 3 = failed
const WM_APP_UPDATE: u32 = WM_APP + 5;
// 1.8.8: was 5, the same id as indicator::TIMER_TICK, so the automatic update check never ran.
const TIMER_UPDATE: usize = 10;
/// 2.0.2: every message of the main window has its own number too (checked when compiling).
const _: () = {
    let ids = [WM_APP_TRAY, WM_APP_DONE, WM_APP_SETTINGS, WM_APP_PENDING, WM_APP_UPDATE, WM_APP_WELCOME, WM_APP_TABS_NOTICE, WM_APP_DSHIFT_NOTICE,
               crate::report::WM_APP_REPORT, crate::typing::WM_APP_TYPING, crate::platform::input::WM_APP_DOUBLE_SHIFT];
    let mut i = 0;
    while i < ids.len() {
        let mut j = i + 1;
        while j < ids.len() {
            assert!(ids[i] != ids[j], "two messages of the main window share a number");
            j += 1;
        }
        i += 1;
    }
};
/// 1.8.8: every timer of the main window must have its own id (checked when compiling).
const _: () = {
    let ids = [TIMER_RETRY, TIMER_TRAY, TIMER_PAUSE_END, TIMER_POLICY, TIMER_UPDATE, TIMER_HOOKS, TIMER_PROBE, TIMER_DSHIFT_NOTICE,
               crate::indicator::TIMER_TICK, crate::indicator::TIMER_SOON, crate::indicator::TIMER_CAPS];
    let mut i = 0;
    while i < ids.len() {
        let mut j = i + 1;
        while j < ids.len() {
            assert!(ids[i] != ids[j], "two timers of the main window share an id");
            j += 1;
        }
        i += 1;
    }
};
/// 1.6.0: first-run welcome (shown once the message loop runs)
const WM_APP_WELCOME: u32 = WM_APP + 6;
/// 2.0.0: the "6 tabs" notice (wparam 1: also say that F10 takes the whole line again)
const WM_APP_TABS_NOTICE: u32 = WM_APP + 9;
/// 2.0.2: the double Shift notice
const WM_APP_DSHIFT_NOTICE: u32 = WM_APP + 13;
/// 2.0.0: the last notification shown next to the icon was the "6 tabs" notice (its click opens
/// the settings; the other one, a problem report, sends the report)
static NOTICE_SHOWN: AtomicBool = AtomicBool::new(false);

/// 2.0.0: at the first start of this version, a user of an older version (a settings file was
/// there) is told once that the settings are now in 6 tabs; remembered in the settings either way.
pub fn tabs_notice_at_start(file_existed: bool) {
    let u = user_settings();
    if u.tabs_notice_done {
        return;
    }
    let due = klf_core::settings::tabs_notice_due(file_existed, &u);
    // « last word only » was ticked: that option is gone, F10 takes the whole line again
    let last_word = u.last_word_only;
    let mut done = u;
    done.tabs_notice_done = true;
    // shown only if remembered (otherwise it would come back at every start)
    if !save_settings(&done) {
        log("Notice « 6 tabs » not shown: settings.json could not be written");
        return;
    }
    STATE.with(|s| *s.settings.borrow_mut() = done);
    share_settings();
    if due {
        let h = STATE.with(|s| s.hwnd.get());
        TABS_PENDING.with(|t| t.set(true));
        // SAFETY: posting a message without pointers to our window (shown once the loop runs).
        unsafe { PostMessageW(h, WM_APP_TABS_NOTICE, last_word as usize, 0) };
    }
}

/// 2.0.2: at the first start of 2.0.2, double Shift is switched on once (klf_core::settings::
/// double_shift_migration); a user of an older version who had it off is told how to turn it off.
/// Nothing changes if the settings file cannot be written (tried again at the next start).
pub fn double_shift_at_start(file_existed: bool) {
    let mut u = user_settings();
    if u.double_shift_default_done {
        return;
    }
    let due = klf_core::settings::double_shift_migration(file_existed, &mut u);
    if !save_settings(&u) {
        log("Double Shift: default not switched on (settings.json could not be written)");
        return;
    }
    STATE.with(|s| *s.settings.borrow_mut() = u);
    share_settings();
    log("Double Shift: on by default from 2.0.2");
    // (not said when the administrator imposes it: the user's value does not count then)
    if due && !locked().double_shift_convert {
        DSHIFT_NOTICE.with(|d| d.set(true));
        let h = STATE.with(|s| s.hwnd.get());
        // SAFETY: posting a message without pointers to our window (shown once the loop runs).
        unsafe { PostMessageW(h, WM_APP_DSHIFT_NOTICE, 0, 0) };
    }
}

thread_local! {
    /// 2.0.2: the double Shift notice is waiting
    static DSHIFT_NOTICE: Cell<bool> = const { Cell::new(false) };
    /// 2.0.2: the "6 tabs" notice is posted and not shown yet
    static TABS_PENDING: Cell<bool> = const { Cell::new(false) };
    /// 2.0.2: the timer that brings the double Shift notice after the "6 tabs" notice is set
    static DSHIFT_TIMER: Cell<bool> = const { Cell::new(false) };
}

/// Shows the "6 tabs" notice: a Windows notification next to the icon (a bubble if the icon is
/// not there yet). A click on it opens the settings.
fn show_tabs_notice(last_word: bool) {
    let l = lang();
    let mut body = text(l, Msg::NoticeNewSettings).to_string();
    if last_word {
        body.push(' ');
        body.push_str(&text_with_key(l, Msg::NoticeLastWord, &key_name()));
    }
    log("Notice shown: the settings are now in 6 tabs");
    show_notice(&body);
    // 2.0.2: the double Shift notice comes 15 s later on its own (one notification would be cut at
    // 255 characters)
    if DSHIFT_NOTICE.with(|d| d.get()) {
        DSHIFT_TIMER.with(|t| t.set(true));
        // SAFETY: our window.
        unsafe { SetTimer(main_window(), TIMER_DSHIFT_NOTICE, 15_000, None) };
    }
}

/// 2.0.2: the double Shift notice (right away, or 15 s after the "6 tabs" notice).
fn show_double_shift_notice(from_timer: bool) {
    if from_timer {
        DSHIFT_TIMER.with(|t| t.set(false));
        // SAFETY: our window.
        unsafe { KillTimer(main_window(), TIMER_DSHIFT_NOTICE) };
    } else if TABS_PENDING.with(|t| t.get()) || DSHIFT_TIMER.with(|t| t.get()) {
        return; // the "6 tabs" notice is (or was just) shown first; its timer brings this one
    }
    if !DSHIFT_NOTICE.with(|d| d.replace(false)) {
        return;
    }
    let l = lang();
    log("Notice shown: double Shift fixes like the key");
    show_notice(&text_with_key(l, Msg::NoticeDoubleShift, &key_name()));
}

/// A Windows notification next to the icon (a bubble if the icon is not there yet); a click on it
/// opens the settings.
fn show_notice(body: &str) {
    let l = lang();
    if STATE.with(|s| s.tray_added.get()) {
        // SAFETY: zeroed is a valid NOTIFYICONDATAW; only the notification fields are changed.
        let ok = unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = main_window();
            nid.uID = TRAY_ID;
            nid.uFlags = NIF_INFO;
            // (not NIIF_RESPECT_QUIET_TIME: the notice is already remembered as shown)
            nid.dwInfoFlags = NIIF_INFO;
            copy_wide(&mut nid.szInfoTitle, text(l, Msg::WindowTitle));
            copy_wide(&mut nid.szInfo, body);
            Shell_NotifyIconW(NIM_MODIFY, &nid) != 0
        };
        if ok {
            NOTICE_SHOWN.store(true, Ordering::SeqCst);
            return;
        }
    }
    bubble::show(body, l.is_rtl(), None, 0, false);
}

pub fn post_welcome() {
    let h = STATE.with(|s| s.hwnd.get());
    // SAFETY: posting a message without pointers to our window.
    unsafe { PostMessageW(h, WM_APP_WELCOME, 0, 0) };
}
static UPDATE_ERROR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// one check / one installation at a time
static UPDATE_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const MAIN_CLASS: &str = "KBLayoutFixerMain";
const HOTKEY_ID: i32 = 1;
const HOTKEY_TEST_ID: i32 = 2;
/// Second hotkey (F9): Caps Lock fix.
const HOTKEY_CASE_ID: i32 = 3;
const TIMER_RETRY: usize = 1;
const TIMER_TRAY: usize = 2;
/// Tray icon retries: every 10 s for 10 minutes, then only on TaskbarCreated.
const TRAY_RETRIES: u32 = 60;
const TRAY_ID: u32 = 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1; // NINF_KEY = 1

const CMD_PAUSE: usize = 101;
const CMD_SETTINGS: usize = 102;
const CMD_ABOUT: usize = 103;
const CMD_EXIT: usize = 104;
const CMD_RULE_DISABLE: usize = 105;
const CMD_PAUSE10: usize = 108;
const CMD_RESTORE_CLIP: usize = 109;
const CMD_INSTALL_UPDATE: usize = 111;
// 2.0.0: the other commands of the menu (rules "only with a selection" and "enable again", bubble
// preview, automatic update check, typing options, problem reports) moved to the settings window
/// End of a timed pause (10 minutes).
const TIMER_PAUSE_END: usize = 3;
const TIMED_PAUSE_MS: u32 = 10 * 60 * 1000;
/// The administrator's settings are read again every 60 s (an administration tool writes them without a notice).
const TIMER_POLICY: usize = 4;
const TIMER_HOOKS: usize = 9;
/// 2.0.1: the verdict of the hook probe, 300 ms after it was sent (one-shot)
const TIMER_PROBE: usize = 11;
/// 2.0.2: the double Shift notice, 15 s after the "6 tabs" notice (one-shot)
const TIMER_DSHIFT_NOTICE: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyState {
    Ready,
    Paused,
    Unavailable,
}

pub struct State {
    pub hwnd: Cell<HWND>,
    /// the user's own settings (settings.json)
    pub settings: RefCell<AppSettings>,
    /// what the administrator imposes (registry), read at start, every 60 s and when the settings open
    pub policy: RefCell<klf_core::school::Policy>,
    pub enabled: Cell<bool>,
    pub registered: Cell<bool>,
    pub busy: Arc<AtomicBool>,
    pub exit_requested: Cell<bool>,
    pub taskbar_created: Cell<u32>,
    pub tray_added: Cell<bool>,
    pub tray_retries: Cell<u32>,
}

thread_local! {
    /// Program of the last real window in the foreground (not ours, not the taskbar): the one the
    /// tray menu rules talk about. Name only (lower case), never a title.
    static LAST_APP: RefCell<String> = const { RefCell::new(String::new()) };
    /// "hh:mm" end of the timed pause (empty: no timed pause)
    static PAUSE_UNTIL: RefCell<String> = const { RefCell::new(String::new()) };
    /// 1.8.2: why the typing help is asleep in the foreground window
    static DORMANT: Cell<Option<Msg>> = const { Cell::new(None) };
    /// the last foreground window of a real program
    static LAST_FG: Cell<usize> = const { Cell::new(0) };
    /// 1.8.5: a keyboard hook removed by Windows could not be put back (alert on the icon)
    static HOOK_LOST: Cell<bool> = const { Cell::new(false) };
    /// 2.0.1: a probe sent and not judged yet: (Caps Lock/click hooks suspected, typing hooks
    /// suspected, the probe bits each group must set)
    static PROBE: Cell<Option<ProbeSent>> = const { Cell::new(None) };
    /// 2.0.1: the Windows test (KLF_TEST_PROBE=1 at start) asks for probes without suspicion, one
    /// per form of input::PROBE_KINDS, to check which ones every hook sees: 0 not read yet,
    /// 1..=n the next form to try, 255 done or not asked
    static PROBE_SELF_TEST: Cell<u8> = const { Cell::new(0) };
    /// 2.0.1: when the last probe was sent (ms), and the journal lines written once an hour
    static PROBE_AT: Cell<Option<u64>> = const { Cell::new(None) };
    static PROBE_LOG: RefCell<(klf_core::hooks::Every, klf_core::hooks::Every)> = const { RefCell::new((klf_core::hooks::Every::new(), klf_core::hooks::Every::new())) };
}

/// 2.0.1: a probe sent and not judged yet.
#[derive(Clone, Copy)]
struct ProbeSent {
    /// Caps Lock/click hooks suspected, typing hooks suspected
    input: bool,
    typing: bool,
    /// the probe bits each group must set
    expect_input: u32,
    expect_typing: u32,
    /// the self-test of the Windows test (KLF_TEST_PROBE)
    test: bool,
    /// the form of the mouse event (input::PROBE_KINDS)
    kind: u8,
}

/// 2.0.1: every 5 s (TIMER_HOOKS). Hooks that look lost are no longer reinstalled at once: a probe
/// is sent (`input::send_probe`) and judged 300 ms later (TIMER_PROBE, `hooks_verdict`); only a
/// hook that did not see it is put back. Never while the session is locked or disconnected, while
/// the input goes to the secure desktop, during a conversion, or more than once every 30 s.
fn hooks_tick(hwnd: HWND) -> bool {
    use crate::platform::input;
    if PROBE.with(|p| p.get()).is_some() {
        return !HOOK_LOST.with(|h| h.get()); // the verdict comes in a moment: nothing changes
    }
    let (si, st) = (input::suspect(), crate::typing::suspect());
    if PROBE_SELF_TEST.with(|t| t.get()) == 0 {
        let asked = std::env::var("KLF_TEST_PROBE").is_ok_and(|v| v == "1");
        PROBE_SELF_TEST.with(|t| t.set(if asked { 1 } else { 255 }));
    }
    let stage = PROBE_SELF_TEST.with(|t| t.get());
    let test = (1..=input::PROBE_KINDS.len() as u8).contains(&stage);
    if si || st || test {
        let now = sys_tick();
        // (the test tries one form every 5 s)
        let recent = !test && PROBE_AT.with(|p| p.get()).is_some_and(|t| now.saturating_sub(t) < klf_core::hooks::PROBE_EVERY_MS);
        if !recent && !busy() && input::may_probe() {
            PROBE_AT.with(|p| p.set(Some(now)));
            let mut expect = (input::probe_expect(), crate::typing::probe_expect());
            let kind = if test { input::PROBE_KINDS[stage as usize - 1].0 } else { input::PROBE_MOUSE };
            // (the self-test always probes the mouse too: it checks what reaches the hooks)
            if let Some(with_mouse) = input::send_probe_kind(kind, test || input::probe_mouse_ok()) {
                if !with_mouse {
                    // the key alone: only the keyboard hooks are judged this time
                    let keys = klf_core::hooks::SEEN_CAPS_KEY | klf_core::hooks::SEEN_TYPING_KEY;
                    expect = (expect.0 & keys, expect.1 & keys);
                }
                PROBE_SELF_TEST.with(|t| if test { t.set(if stage as usize >= input::PROBE_KINDS.len() { 255 } else { stage + 1 }) });
                PROBE.with(|p| p.set(Some(ProbeSent { input: si, typing: st, expect_input: expect.0, expect_typing: expect.1, test, kind })));
                // SAFETY: our window.
                unsafe { SetTimer(hwnd, TIMER_PROBE, klf_core::hooks::PROBE_WAIT_MS, None) };
            } else if PROBE_LOG.with(|l| l.borrow_mut().1.due(now, 3_600_000)) {
                log("Hook check: the probe could not be sent, nothing reinstalled (written once an hour)");
            }
        }
    }
    // (only the "wanted but absent" hooks and the end of the safety brake are handled here)
    input::check_hooks(false) & crate::typing::check_hooks(false)
}

/// 2.0.1: the verdict of the probe (TIMER_PROBE).
fn hooks_verdict(hwnd: HWND) {
    use klf_core::hooks::lost;
    // SAFETY: our window.
    unsafe { KillTimer(hwnd, TIMER_PROBE) };
    let Some(ProbeSent { input: si, typing: st, expect_input: ei, expect_typing: et, test, kind }) = PROBE.with(|p| p.take()) else { return };
    let seen = crate::platform::input::probe_seen();
    if test {
        let name = crate::platform::input::PROBE_KINDS.iter().find(|k| k.0 == kind).map_or("?", |k| k.1);
        let used = if kind == crate::platform::input::PROBE_MOUSE { ", the form used" } else { "" };
        log(&format!("Hook probe test, mouse form {kind} ({name}{used}): expected {:#x}, seen {:#x}", ei | et, seen));
    }
    let (lost_i, lost_t) = (lost(si, ei, seen), lost(st, et, seen));
    if ((si && !lost_i) || (st && !lost_t)) && PROBE_LOG.with(|l| l.borrow_mut().0.due(sys_tick(), 3_600_000)) {
        log("Hook check: input not seen by the hooks for a while (secure desktop, lock, another program?), but they answered the probe: false alarm, nothing reinstalled (written once an hour)");
    }
    let ok = crate::platform::input::check_hooks(lost_i) & crate::typing::check_hooks(lost_t);
    if HOOK_LOST.with(|h| h.replace(!ok)) != !ok {
        update_tray();
    }
}

/// 1.8.2: grey tray icon while the typing help sleeps in the foreground window. `None`: the
/// last real program window (never the taskbar, the tray menu or our own windows).
pub fn refresh_dormant(hwnd: Option<HWND>) {
    let hwnd = hwnd.unwrap_or_else(|| LAST_FG.with(|w| w.get()) as HWND);
    // SAFETY: IsWindow has no pointers. A window closed since (or none yet): no reason shown
    let hwnd = if !hwnd.is_null() && unsafe { IsWindow(hwnd) } != 0 { hwnd } else { null_mut() };
    let r = crate::typing::dormant_reason(hwnd);
    if DORMANT.with(|d| d.replace(r)) != r {
        update_tray();
    }
}

/// Windows of the shell that take the foreground when the tray icon is clicked.
const SHELL_CLASSES: &[&str] = &["Shell_TrayWnd", "Shell_SecondaryTrayWnd", "NotifyIconOverflowWindow", "TopLevelWindowForOverflowXamlIsland", "Progman", "WorkerW", "XamlExplorerHostIslandWindow", "#32768"];
const SHELL_EXES: &[&str] = &["startmenuexperiencehost.exe", "searchhost.exe", "searchapp.exe", "shellexperiencehost.exe", "explorer.exe", "lockapp.exe", "textinputhost.exe", "applicationframehost.exe"];

unsafe extern "system" fn on_foreground(_hook: windows_sys::Win32::UI::Accessibility::HWINEVENTHOOK, _event: u32, hwnd: HWND, id_object: i32, _id_child: i32, _thread: u32, _time: u32) {
    // whole windows only (OBJID_WINDOW = 0)
    if id_object != 0 {
        return;
    }
    note_foreground(hwnd);
}

/// Remembers the program of a foreground window, unless it is the shell, ours, invisible, or a
/// suspended Store app (then the previous program is kept).
/// 1.9.0: a remote desktop in front gets F10 / F9 itself (the copy on the other PC answers); any
/// other window in front (desktop, taskbar, our own windows included) takes them back. Called at
/// every change of window and every 5 s (our own windows are not reported, unlocking either).
pub fn sync_passthrough(hwnd: HWND) {
    let remote = !hwnd.is_null() && klf_core::policy::is_remote_screen(&target::exe_of(hwnd));
    if remote == PASSTHROUGH.with(|p| p.get()) {
        return;
    }
    PASSTHROUGH.with(|p| p.set(remote));
    if remote {
        unregister_hotkey(); // F10 and F9, whatever their state
        log("Remote desktop in front: F10 and F9 given to it");
    } else if STATE.with(|s| s.enabled.get()) {
        register_hotkey();
        log("Remote desktop left: F10 and F9 taken again");
    }
    update_tray();
}

fn note_foreground(hwnd: HWND) {
    // 1.9.5: the run in the terminal is kept only if this event is about the window still in
    // front (one of its inner windows); any other window, even briefly (A → B → A), forgets it
    // SAFETY: plain window handles.
    // (a root that exists: a window already destroyed gives NULL, never "the same")
    let same = !hwnd.is_null() && unsafe {
        let root = GetAncestor(hwnd, GA_ROOT);
        !root.is_null() && root == GetForegroundWindow()
    };
    // SAFETY: IsWindowVisible has no pointers.
    if hwnd.is_null() || unsafe { IsWindowVisible(hwnd) } == 0 {
        refresh_terminal_watch(same);
        return;
    }
    sync_passthrough(hwnd);
    crate::typing::reset(); // another window: the words kept are forgotten
    refresh_terminal_watch(same);
    let class = sys::class_name(hwnd);
    crate::typing::run_dialog(hwnd, &class); // 1.8.6: Win+R in English (one-language option)
    crate::typing::left_run_dialog(hwnd);
    if SHELL_CLASSES.contains(&class.as_str()) {
        return;
    }
    crate::indicator::soon();
    // 1.9.2: Chrome, Edge, Electron: UI Automation made ready for F10 (see uia::warm_up)
    if klf_core::policy::copies_nothing_without_selection(&class) {
        crate::platform::uia::warm_up(hwnd as usize);
    }
    let exe = target::exe_of(hwnd);
    if exe.is_empty() || SHELL_EXES.contains(&exe.as_str()) || exe == "keyboardlayoutfixer.exe" {
        return;
    }
    LAST_APP.with(|a| *a.borrow_mut() = exe);
    LAST_FG.with(|w| w.set(hwnd as usize));
    crate::typing::on_foreground();
    refresh_dormant(Some(hwnd));
}

/// Follows the foreground window (out of context: no DLL is injected anywhere).
fn watch_foreground() {
    use windows_sys::Win32::UI::Accessibility::SetWinEventHook;
    // SAFETY: callback of this module, called on this (UI) thread while it pumps messages.
    let h = unsafe { SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, null_mut(), Some(on_foreground), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS) };
    if h.is_null() {
        log("Foreground window cannot be followed: the tray menu will not offer per-program rules");
    }
    // 1.9.2: the window already in front at start gets its UI Automation ready too
    // SAFETY: no pointers.
    let fg = unsafe { GetForegroundWindow() };
    if !fg.is_null() && klf_core::policy::copies_nothing_without_selection(&sys::class_name(fg)) {
        crate::platform::uia::warm_up(fg as usize);
    }
}

thread_local! {
    pub static STATE: State = State {
        hwnd: Cell::new(null_mut()),
        settings: RefCell::new(AppSettings::default()),
        policy: RefCell::new(klf_core::school::Policy::default()),
        enabled: Cell::new(true),
        registered: Cell::new(false),
        busy: Arc::new(AtomicBool::new(false)),
        exit_requested: Cell::new(false),
        taskbar_created: Cell::new(0),
        tray_added: Cell::new(false),
        tray_retries: Cell::new(0),
    };
}

/// The settings in force: the user's, with what the administrator imposes on top.
pub fn settings() -> AppSettings {
    STATE.with(|s| klf_core::school::effective(&s.settings.borrow(), &s.policy.borrow()).0)
}

/// 1.8.8: the values other threads need are copied where they can read them (UI thread only).
pub fn share_settings() {
    crate::platform::layouts::PREFERRED_LATIN.store(settings().preferred_latin_layout, std::sync::atomic::Ordering::Relaxed);
}

/// The user's own settings (what settings.json holds and the settings window saves).
pub fn user_settings() -> AppSettings {
    STATE.with(|s| s.settings.borrow().clone())
}

pub fn policy() -> klf_core::school::Policy {
    STATE.with(|s| s.policy.borrow().clone())
}

/// Which settings the administrator imposes.
pub fn locked() -> klf_core::school::Locked {
    STATE.with(|s| klf_core::school::effective(&s.settings.borrow(), &s.policy.borrow()).1)
}

/// Reads the administrator's settings again; when they changed: keys registered again, indicator and
/// settings window updated. Returns true if something changed.
pub fn reload_policy() -> bool {
    let p = klf_core::school::from_values(&crate::platform::school::read());
    let changed = STATE.with(|s| *s.policy.borrow() != p);
    if !changed {
        return false;
    }
    if p.is_empty() {
        log("School settings: none");
    } else {
        log(&format!("School settings: {}", klf_core::school::report_lines(&p).join(" ; ")));
    }
    let hwnd = STATE.with(|s| s.hwnd.get());
    let before = settings();
    STATE.with(|s| *s.policy.borrow_mut() = p);
    share_settings();
    let after = settings();
    if !hwnd.is_null() {
        let keys_changed = (before.hotkey_modifiers, before.hotkey_key, before.case_hotkey_modifiers, before.case_hotkey_key) != (after.hotkey_modifiers, after.hotkey_key, after.case_hotkey_modifiers, after.case_hotkey_key);
        if keys_changed && hotkey_state() != HotkeyState::Paused {
            unregister_hotkey();
            register_hotkey();
        }
        crate::indicator::configure();
        update_tray();
        settings_ui::refresh_after_policy();
    }
    true
}

pub fn lang() -> Lang {
    lang_of(&settings())
}

pub fn lang_of(s: &AppSettings) -> Lang {
    match s.ui_language {
        UiLanguage::He => Lang::He,
        UiLanguage::Fr => Lang::Fr,
        UiLanguage::En => Lang::En,
        UiLanguage::Auto => Lang::from_langid(sys::ui_langid()),
    }
}

thread_local! {
    /// 1.9.0: a remote desktop window is in front: the keys are left to it on purpose
    static PASSTHROUGH: Cell<bool> = const { Cell::new(false) };
}

pub fn hotkey_state() -> HotkeyState {
    STATE.with(|s| {
        if !s.enabled.get() {
            HotkeyState::Paused
        } else if s.registered.get() || PASSTHROUGH.with(|p| p.get()) {
            HotkeyState::Ready
        } else {
            HotkeyState::Unavailable
        }
    })
}

/// A conversion is running (the copy buttons of the settings window wait).
pub fn busy() -> bool {
    STATE.with(|s| s.busy.load(Ordering::SeqCst))
}

pub fn key_name() -> String {
    settings().hotkey_description()
}

pub fn instance() -> HINSTANCE {
    // SAFETY: null = our own module.
    unsafe { GetModuleHandleW(null()) }
}

// ---------------------------------------------------------------------------------------------
// settings file

pub fn load_settings() -> AppSettings {
    // at every start (idempotent, decided by the content): a journal of the original program
    // with typed texts never stays, even on a PC already moved to 1.3.x
    purge_original_log();
    let Some(path) = settings_path() else { return AppSettings::default() };
    match std::fs::read_to_string(&path) {
        Ok(t) => {
            let (s, ok) = AppSettings::from_json(&t);
            if !ok {
                log("settings.json unreadable: defaults used, file left as it is");
                SETTINGS_UNREADABLE.store(true, Ordering::SeqCst);
            } else if s.migrated {
                log("settings.json from an older version (before 1.3.3): console support switched off once, Ctrl+Q of the original program replaced by F10");
                save_settings(&s);
            }
            s
        }
        Err(_) => {
            let s = AppSettings::default();
            if !path.exists() {
                save_settings(&s);
            } else {
                // 1.8.8: there but not readable (locked, not UTF-8): the user's file must never be
                // overwritten by the defaults at the first click (audit Fable)
                log("settings.json could not be read: defaults used, file left as it is");
                SETTINGS_UNREADABLE.store(true, Ordering::SeqCst);
            }
            s
        }
    }
}

/// The ORIGINAL program wrote every captured/converted text in debug.log: such a journal is
/// deleted once, when its settings are taken over (our own journal never contains text).
fn purge_original_log() {
    let Some(dir) = crate::util::app_dir() else { return };
    for name in ["debug.log", "debug.log.old"] {
        let p = dir.join(name);
        // read line by line (an old journal can be large), stops at the first typed text
        let has_text = std::fs::File::open(&p).map(|f| {
            use std::io::BufRead;
            let mut r = std::io::BufReader::new(f);
            let mut line = Vec::new();
            while matches!(r.read_until(b'\n', &mut line), Ok(n) if n > 0) {
                let t = String::from_utf8_lossy(&line);
                if t.contains("Captured text:") || t.contains("Converted text:") || t.contains("captured: '") {
                    return true;
                }
                line.clear();
            }
            false
        });
        if has_text.unwrap_or(false) {
            match std::fs::remove_file(&p) {
                Ok(()) => log(&format!("{name} of the original program deleted (it contained the typed texts)")),
                Err(e) => log(&format!("{name} of the original program (typed texts) NOT deleted: {e}")),
            }
        }
    }
}

/// Writes settings.json through a temporary file then a rename (MoveFileExW REPLACE_EXISTING):
/// a cut in the middle never leaves a half-written file.
/// 1.8.5: settings.json could not be read at start: before it is replaced by a save, a copy of it
/// is kept (settings.json.unreadable.bak), never lost in silence.
static SETTINGS_UNREADABLE: AtomicBool = AtomicBool::new(false);

pub fn save_settings(s: &AppSettings) -> bool {
    use std::io::Write;
    let Some(path) = settings_path() else { return false };
    // 1.8.8: unreadable at start but readable now (an antivirus held it a moment): the user's
    // settings are taken back instead of being replaced by the defaults
    if SETTINGS_UNREADABLE.load(Ordering::SeqCst) {
        if let Ok(t) = std::fs::read_to_string(&path) {
            let (file, ok) = AppSettings::from_json(&t);
            if ok {
                SETTINGS_UNREADABLE.store(false, Ordering::SeqCst);
                log("settings.json readable again: the user's settings are taken back, this change is not saved");
                apply_settings(file);
                return false;
            }
        }
    }
    if SETTINGS_UNREADABLE.swap(false, Ordering::SeqCst) {
        let keep = path.with_extension("json.unreadable.bak");
        if std::fs::copy(&path, &keep).is_ok() {
            log("settings.json was unreadable: a copy is kept as settings.json.unreadable.bak");
        } else if path.exists() {
            // 1.8.8: no copy could be made (file still locked): it is not replaced either
            SETTINGS_UNREADABLE.store(true, Ordering::SeqCst);
            log("settings.json unreadable and no copy possible: not replaced");
            return false;
        }
    }
    let tmp = path.with_extension("json.tmp");
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(s.to_json().as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &path)
    })();
    match written {
        Ok(()) => true,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            log(&format!("settings.json could not be written: {e}"));
            false
        }
    }
}

/// Applies new USER settings (settings window, menu, import): the administrator's settings stay on
/// top; hotkey re-registered, indicator and tray updated.
pub fn apply_settings(new: AppSettings) {
    STATE.with(|s| *s.settings.borrow_mut() = new);
    share_settings();
    if hotkey_state() != HotkeyState::Paused {
        unregister_hotkey();
        register_hotkey();
    }
    crate::indicator::configure();
    update_tray();
    crate::typing::apply();
    // SAFETY: no pointers.
    refresh_terminal_watch(false);
}

/// 1.9.5: Windows Terminal in front and the option on: its keys are followed for F10 (memory
/// only); the run is forgotten at every change of window. Classic consoles count as terminals
/// for the typing suggestions (never looked at there).
/// (The window really in front is asked: the foreground event of Windows Terminal can name one of
/// its inner windows, seen in the 1.9.5 Windows test; also checked every 5 s.)
/// `keep`: the same window is still followed (5 s check, or an event about one of its windows).
fn refresh_terminal_watch(keep: bool) {
    // SAFETY: no pointers.
    let fg = unsafe { GetForegroundWindow() };
    let class = if fg.is_null() { String::new() } else { sys::class_name(fg) };
    let s = settings();
    // 1.9.6: the classic console too (visible conhost window of that exact class)
    let followed = match class.as_str() {
        "CASCADIA_HOSTING_WINDOW_CLASS" => s.terminal_support,
        "ConsoleWindowClass" => s.terminal_support && s.conhost_support,
        _ => false,
    };
    // (every console or terminal window: Windows Terminal, conhost, PuTTY, mintty…)
    crate::platform::input::set_terminal_front(klf_core::policy::console_kind(&class).is_some());
    crate::platform::input::set_terminal_watch(followed, fg as usize, keep);
    // 1.9.6: the Caps Lock state is noted at every change of window, while it can be read (any
    // window; see input::caps_lock_guess)
    if !keep && !fg.is_null() {
        let _ = crate::platform::input::caps_lock_on_now(fg);
    }
}

// ---------------------------------------------------------------------------------------------
// hotkey

thread_local! {
    /// last result of the Caps Lock hotkey registration (0 = ok), to log changes only
    static CASE_STATE: Cell<u32> = const { Cell::new(u32::MAX) };
    /// the Caps Lock hotkey is registered, or switched off (nothing missing)
    static CASE_OK: Cell<bool> = const { Cell::new(true) };
}

/// The Caps Lock hotkey is registered or switched off (false = wanted but taken by another program).
pub fn case_hotkey_ok() -> bool {
    CASE_OK.with(|c| c.get())
}

/// The second hotkey (Caps Lock fix, F9). Its failure never stops F10; written in the log.
fn register_case_hotkey() {
    let s = settings();
    let hwnd = STATE.with(|st| st.hwnd.get());
    // SAFETY: our window, on its own thread (an id registered twice would be kept twice).
    unsafe { UnregisterHotKey(hwnd, HOTKEY_CASE_ID) };
    if s.case_hotkey_key == KEY_NONE {
        CASE_OK.with(|c| c.set(true));
        return;
    }
    let vk = key_to_vk(s.case_hotkey_key);
    // SAFETY: our window, on its own thread.
    // SAFETY: our window, on its own thread.
    // 2.0.1: the error is read IN the same expression as the call (a thread-local access in
    // between, TlsGetValue, resets it to 0: "error 0" in the journals)
    let (ok, err) = registered_or_error(hwnd, HOTKEY_CASE_ID, s.case_hotkey_modifiers, vk);
    CASE_OK.with(|c| c.set(ok));
    // (with or without modifier: the repeats of its key held down are never "keys typed")
    crate::platform::input::set_case_hotkey_vk(if ok { vk } else { 0 }, s.case_hotkey_modifiers);
    // written once per state change (the retry timer calls this every 30 s)
    let state = if ok { 0 } else { err.max(1) };
    if CASE_STATE.with(|c| c.replace(state)) != state {
        if ok {
            log(&format!("Caps Lock hotkey registered: {}", s.case_hotkey_description()));
        } else {
            log(&format!("Caps Lock hotkey {} registration failed: error {err} (F10 still works; tried again every 30 s)", s.case_hotkey_description()));
        }
    }
}

pub fn register_hotkey() -> bool {
    if PASSTHROUGH.with(|p| p.get()) {
        HOTKEY_FAIL.with(|h| h.set(None)); // 2.0.1: a failure streak ends here too
        return true; // a remote desktop is in front: taken again when it is left
    }
    let s = settings();
    let hwnd = STATE.with(|st| st.hwnd.get());
    let vk = key_to_vk(s.hotkey_key);
    // 2.0.1: another key chosen: a new failure streak (its 2 minutes and its bubble start again)
    if HOTKEY_FAIL.with(|h| h.get()).is_some_and(|f| f.key != (vk, s.hotkey_modifiers)) {
        HOTKEY_FAIL.with(|h| h.set(None));
    }
    register_case_hotkey();
    if !crate::platform::input::watch_caps_lock() {
        log("Caps Lock presses cannot be followed: Caps Lock will be left as it is after F9");
    }
    // SAFETY: our window, on its own thread (unregistered first: never kept twice).
    unsafe { UnregisterHotKey(hwnd, HOTKEY_ID) };
    let (ok, err) = registered_or_error(hwnd, HOTKEY_ID, s.hotkey_modifiers, vk);
    // 1.8.5: its own presses are left out of the "other keys" count when the key is really ours
    // (registered); 1.9.4: with its modifiers (the key alone stays a key typed by the user)
    crate::platform::input::set_hotkey_vk(if ok { vk } else { 0 }, s.hotkey_modifiers);
    STATE.with(|st| st.registered.set(ok));
    if ok {
        // the retry timer stays on while the Caps Lock hotkey is missing (audit 1.3.5, N4)
        // SAFETY: our window.
        unsafe {
            if case_hotkey_ok() {
                KillTimer(hwnd, TIMER_RETRY);
            } else {
                SetTimer(hwnd, TIMER_RETRY, 30_000, None);
            }
        }
        if let Some(f) = HOTKEY_FAIL.with(|h| h.take()) {
            log(&format!("Hotkey registered after {} failed tries ({} s)", f.tries, sys_tick().saturating_sub(f.since) / 1000));
        }
        log(&format!("Hotkey registered: {}", s.hotkey_description()));
    } else {
        // 2.0.1: written at the first failure, when the error changes, then every 30 minutes with
        // the number of tries (259 lines in 2 h 15 on 08/11); a bubble once after 2 minutes
        let why = match err {
            1409 => " = key already used by another program",
            0 if vk == 0 => " = no key chosen",
            5 => " = access denied (secure desktop or another session?)",
            _ => "",
        };
        let now = sys_tick();
        let mut f = HOTKEY_FAIL.with(|h| h.get()).unwrap_or(HotkeyFail { key: (vk, s.hotkey_modifiers), since: now, err: u32::MAX, tries: 0, logged_at: 0, bubbled: false });
        f.tries += 1;
        if f.err != err || now.saturating_sub(f.logged_at) >= 30 * 60_000 {
            log(&format!("Hotkey registration failed: error {err}{why} (retry every 30 s; try {})", f.tries));
            f.err = err;
            f.logged_at = now;
        }
        if !f.bubbled && now.saturating_sub(f.since) >= 120_000 {
            f.bubbled = true;
            log("Hotkey still not registered after 2 minutes: bubble shown (grey icon)");
            announce_hotkey_unavailable();
        }
        HOTKEY_FAIL.with(|h| h.set(Some(f)));
        // another program may hold F10 at logon: retry every 30 s
        // SAFETY: our window.
        unsafe {
            SetTimer(hwnd, TIMER_RETRY, 30_000, None);
        }
    }
    update_tray();
    ok
}

/// 2.0.1: the failed registrations of F10 in a row (journal and bubble, see `register_hotkey`).
#[derive(Clone, Copy)]
struct HotkeyFail {
    /// the key and modifiers tried
    key: (u32, u32),
    since: u64,
    err: u32,
    tries: u32,
    logged_at: u64,
    bubbled: bool,
}
thread_local! {
    static HOTKEY_FAIL: Cell<Option<HotkeyFail>> = const { Cell::new(None) };
}

/// 2.0.1: RegisterHotKey, and on failure GetLastError read right after it (nothing in between).
fn registered_or_error(hwnd: HWND, id: i32, mods: u32, vk: u32) -> (bool, u32) {
    if vk == 0 {
        return (false, 0);
    }
    // SAFETY: our window, on its own thread; GetLastError right after the call.
    unsafe {
        if RegisterHotKey(hwnd, id, mods | MOD_NOREPEAT, vk) != 0 {
            (true, 0)
        } else {
            (false, GetLastError())
        }
    }
}

/// Is this hotkey free? Tried with a temporary id, then released at once.
pub fn hotkey_free(mods: u32, key: u32) -> bool {
    let hwnd = STATE.with(|st| st.hwnd.get());
    let vk = key_to_vk(key);
    // SAFETY: our window, on its own thread.
    unsafe {
        if vk == 0 || RegisterHotKey(hwnd, HOTKEY_TEST_ID, mods | MOD_NOREPEAT, vk) == 0 {
            return false;
        }
        UnregisterHotKey(hwnd, HOTKEY_TEST_ID);
    }
    true
}

pub fn unregister_hotkey() {
    let hwnd = STATE.with(|st| st.hwnd.get());
    crate::platform::input::set_hotkey_vk(0, 0); // paused: F10 is the program's again
    crate::platform::input::set_case_hotkey_vk(0, 0);
    // SAFETY: our window, on its own thread.
    unsafe {
        KillTimer(hwnd, TIMER_RETRY);
        UnregisterHotKey(hwnd, HOTKEY_ID);
        UnregisterHotKey(hwnd, HOTKEY_CASE_ID);
    }
    STATE.with(|st| st.registered.set(false));
}

/// Pause for 10 minutes: the keys are given back to the other programs, then taken again; if
/// one is taken meanwhile, it is said (bubble) and tried again every 30 s.
pub fn pause_for_a_while() {
    let hwnd = STATE.with(|st| st.hwnd.get());
    if hotkey_state() != HotkeyState::Paused {
        toggle_pause();
    }
    // SAFETY: our window.
    unsafe { SetTimer(hwnd, TIMER_PAUSE_END, TIMED_PAUSE_MS, None) };
    let end = {
        let now = sys::local_clock(); // "hh:mm:ss"
        let h: u32 = now.get(0..2).and_then(|x| x.parse().ok()).unwrap_or(0);
        let m: u32 = now.get(3..5).and_then(|x| x.parse().ok()).unwrap_or(0);
        let t = (h * 60 + m + 10) % (24 * 60);
        format!("{:02}:{:02}", t / 60, t % 60)
    };
    log(&format!("Paused for 10 minutes (until {end})"));
    PAUSE_UNTIL.with(|p| *p.borrow_mut() = end);
    update_tray(); // 2.0.0: "– paused until hh:mm" in the tip
    settings_ui::refresh_status();
}

fn end_timed_pause(hwnd: HWND) {
    // SAFETY: our window.
    unsafe { KillTimer(hwnd, TIMER_PAUSE_END) };
    PAUSE_UNTIL.with(|p| p.borrow_mut().clear());
    if hotkey_state() == HotkeyState::Paused {
        toggle_pause();
        if !STATE.with(|s| s.registered.get()) {
            announce_hotkey_unavailable();
        }
    }
}

/// Adds, changes or removes the rule of a program (tray menu). A rule of the administrator cannot be
/// changed here.
fn set_rule(exe: &str, mode: Option<klf_core::settings::RuleMode>) {
    if klf_core::school::school_rule(&policy(), exe) {
        return;
    }
    let mut s = user_settings();
    if !s.set_rule(exe, mode) {
        log(&format!("Rule not allowed for {exe}"));
        return;
    }
    if save_settings(&s) {
        log(&format!("Rule for {exe}: {mode:?}"));
        apply_settings(s);
        settings_ui::refresh_status();
        settings_ui::refresh_rules(); // the lists of the Apps tab, if the window is open
    } else {
        log("Rule could not be saved (settings.json)");
    }
}

/// 2.0.0: "Fixer on" (settings window) and "Pause until resumed / Resume" (menu): `on` resumes
/// (a timed pause ends too), otherwise pauses with no end. Nothing if already in that state.
pub fn set_active(on: bool) {
    let paused = hotkey_state() == HotkeyState::Paused;
    if on && paused {
        let hwnd = STATE.with(|s| s.hwnd.get());
        // SAFETY: our window.
        unsafe { KillTimer(hwnd, TIMER_PAUSE_END) };
        PAUSE_UNTIL.with(|p| p.borrow_mut().clear());
        toggle_pause();
    } else if !on && !paused {
        toggle_pause();
    }
    // always: the box (already flipped by the click) shows the real state again, whatever
    // happened above
    settings_ui::refresh_status();
}

/// Pause gives the key back to the other programs (UnregisterHotKey); resume takes it again.
pub fn toggle_pause() {
    let enabled = STATE.with(|s| {
        let e = !s.enabled.get();
        s.enabled.set(e);
        e
    });
    log(if enabled { "App enabled" } else { "App disabled" });
    if enabled {
        register_hotkey();
    } else {
        unregister_hotkey();
        update_tray();
    }
    settings_ui::refresh_status();
}

// ---------------------------------------------------------------------------------------------
// tray icon

fn load_icon(id: u16, size: i32) -> HICON {
    let mut icon: HICON = null_mut();
    // SAFETY: resource id as MAKEINTRESOURCE; icon written.
    unsafe {
        if LoadIconWithScaleDown(instance(), id as usize as *const u16, size, size, &mut icon) < 0 || icon.is_null() {
            icon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
    }
    icon
}

pub fn app_icon(size: i32) -> HICON {
    load_icon(1, size)
}

/// Copies `s` into a fixed buffer, truncated, always NUL-terminated.
fn copy_wide(dst: &mut [u16], s: &str) {
    let max = dst.len().saturating_sub(1);
    let mut n = 0;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(max)) {
        *d = c;
        n += 1;
    }
    if let Some(z) = dst.get_mut(n) {
        *z = 0;
    }
}

fn tray_data() -> NOTIFYICONDATAW {
    let hwnd = STATE.with(|s| s.hwnd.get());
    let l = lang();
    let key = key_name();
    let (tip, icon_id) = match hotkey_state() {
        // 1.8.2: the typing help asleep in this window (grey icon, the reason in the tip)
        HotkeyState::Ready if HOOK_LOST.with(|h| h.get()) => (format!("{}\n{}", text(l, Msg::HookLost), text_with_key(l, Msg::TipReady, &key)), 2),
        HotkeyState::Ready => match DORMANT.with(|d| d.get()) {
            // the reason first: the tip is cut at 127 characters
            Some(m) => (format!("{}\n{}", text(l, m), text_with_key(l, Msg::TipReady, &key)), 2),
            None => (text_with_key(l, Msg::TipReady, &key), 1),
        },
        HotkeyState::Paused => {
            let until = PAUSE_UNTIL.with(|p| p.borrow().clone());
            if until.is_empty() {
                (text_with_key(l, Msg::TipPaused, &key), 2)
            } else {
                (text(l, Msg::TipPausedUntil).replace("{time}", &until), 2)
            }
        }
        HotkeyState::Unavailable => (text_with_key(l, Msg::TipUnavailable, &key), 2),
    };
    // SAFETY: GetSystemMetrics has no pointers.
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) };
    // SAFETY: zeroed is a valid NOTIFYICONDATAW.
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    nid.uCallbackMessage = WM_APP_TRAY;
    nid.hIcon = load_icon(icon_id, size);
    copy_wide(&mut nid.szTip, &tip);
    nid
}

fn add_tray() -> bool {
    let mut nid = tray_data();
    // SAFETY: valid structure.
    let ok = unsafe {
        let mut ok = Shell_NotifyIconW(NIM_ADD, &nid) != 0;
        // documented case: a busy shell reports ERROR_TIMEOUT although the icon was added
        if !ok && GetLastError() == ERROR_TIMEOUT {
            ok = Shell_NotifyIconW(NIM_MODIFY, &nid) != 0;
        }
        if ok {
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
        DestroyIcon(nid.hIcon); // the shell keeps its own copy
        ok
    };
    STATE.with(|s| s.tray_added.set(ok));
    ok
}

/// Adds the tray icon; if the taskbar is not ready (logon) or refuses, retries every 10 s
/// (10 minutes), and again at each TaskbarCreated. F10 works without the icon.
pub fn ensure_tray() {
    let hwnd = STATE.with(|s| s.hwnd.get());
    if add_tray() {
        // SAFETY: our window.
        unsafe { KillTimer(hwnd, TIMER_TRAY) };
        log("Tray icon ready");
        return;
    }
    let n = STATE.with(|s| {
        let n = s.tray_retries.get() + 1;
        s.tray_retries.set(n);
        n
    });
    if n == 1 {
        log("Tray icon not added yet (taskbar not ready?): retry every 10 s; settings: Start menu shortcut");
    }
    // SAFETY: our window.
    unsafe {
        if n <= TRAY_RETRIES {
            SetTimer(hwnd, TIMER_TRAY, 10_000, None);
        } else {
            KillTimer(hwnd, TIMER_TRAY);
            log("Tray icon still missing after 10 minutes: waiting for TaskbarCreated");
        }
    }
}

/// Bubble at start when the hotkey is taken (the tray icon may not be there yet).
pub fn announce_hotkey_unavailable() {
    let s = settings();
    if s.show_bubble {
        let l = lang_of(&s);
        bubble::show(&text_with_key(l, Msg::HotkeyBusy, &s.hotkey_description()), l.is_rtl(), None, 0, false);
    }
}

/// Second copy started with --settings: asks the copy already running in this session to open
/// its settings window (works even when its tray icon is missing).
pub fn open_settings_in_running_copy() {
    let class = wide(MAIN_CLASS);
    // SAFETY: valid class name; pid written; lets that copy bring its window to the front.
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), null());
        if hwnd.is_null() {
            return;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        AllowSetForegroundWindow(pid);
        PostMessageW(hwnd, WM_APP_SETTINGS, 0, 0);
    }
}

pub fn update_tray() {
    if STATE.with(|s| s.hwnd.get().is_null()) {
        return;
    }
    let nid = tray_data();
    // SAFETY: valid structure; the shell keeps its own copy of the icon.
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &nid);
        DestroyIcon(nid.hIcon);
    }
}

pub fn main_window() -> HWND {
    STATE.with(|s| s.hwnd.get())
}

/// Windows notification next to the icon: "Send an anonymous report? Click here." (1.6.1)
pub fn show_report_notification() -> bool {
    if !STATE.with(|s| s.tray_added.get()) {
        return false; // no icon yet: the report stays offered in the menu
    }
    let l = lang();
    // SAFETY: zeroed is a valid NOTIFYICONDATAW; only the notification fields are changed.
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = main_window();
        nid.uID = TRAY_ID;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO | NIIF_RESPECT_QUIET_TIME;
        NOTICE_SHOWN.store(false, Ordering::SeqCst); // the click is about the report now
        copy_wide(&mut nid.szInfoTitle, text(l, Msg::ReportAskTitle));
        copy_wide(&mut nid.szInfo, text(l, Msg::ReportAskText));
        Shell_NotifyIconW(NIM_MODIFY, &nid) != 0
    }
}

fn remove_tray() {
    let nid = tray_data();
    // SAFETY: valid structure.
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
        DestroyIcon(nid.hIcon);
    }
}

/// `anchor`: where the shell asks the menu to open (1.9.9, audit 17/11: opened from the keyboard,
/// Win+B then the Menu key, it opened where the mouse happened to be instead of at the icon).
fn show_menu(hwnd: HWND, anchor: Option<(i32, i32)>) {
    // 2.0.0: a flat menu of 6 to 9 lines (no submenu); everything else is in the settings window
    let l = lang();
    let paused = hotkey_state() == HotkeyState::Paused;
    let s = settings();
    let app = LAST_APP.with(|a| a.borrow().clone());
    let until = PAUSE_UNTIL.with(|p| p.borrow().clone());
    // (id, text, ticked, greyed)
    let mut items: Vec<(usize, String, bool, bool)> = vec![(CMD_SETTINGS, text(l, Msg::MenuSettings).to_string(), false, false), (0, String::new(), false, false)];
    if crate::update::allowed(true) && s.check_updates {
        if let Some(r) = crate::update::OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().filter(|_| !UPDATE_BUSY.load(Ordering::SeqCst)) {
            items.push((CMD_INSTALL_UPDATE, text(l, Msg::MenuInstallUpdate).replace("{version}", r.tag.trim_start_matches('v')), false, false));
        }
    }
    if crate::host::parked_available() {
        items.push((CMD_RESTORE_CLIP, text(l, Msg::MenuRestoreClipboard).to_string(), false, false));
    }
    if paused {
        let t = if until.is_empty() { text(l, Msg::MenuResume).to_string() } else { text(l, Msg::MenuResumeAt).replace("{time}", &until) };
        items.push((CMD_PAUSE, t, false, false));
    } else {
        items.push((CMD_PAUSE10, text(l, Msg::MenuPause10).to_string(), false, false));
        items.push((CMD_PAUSE, text(l, Msg::MenuPause).to_string(), false, false));
    }
    if klf_core::policy::rule_allowed_for(&app) {
        // a rule of the administrator is shown, ticked, but cannot be changed here
        let school = klf_core::school::school_rule(&policy(), &app);
        let rule = s.rule_for(&app);
        items.push((CMD_RULE_DISABLE, menu_rule_text(l, &app), rule == Some(klf_core::settings::RuleMode::Disabled), school));
    }
    items.push((0, String::new(), false, false));
    items.push((CMD_ABOUT, text(l, Msg::MenuAbout).to_string(), false, false));
    items.push((CMD_EXIT, text(l, Msg::MenuExit).to_string(), false, false));
    MENU_APP.with(|m| *m.borrow_mut() = app);
    // SAFETY: menu created and destroyed here; strings live until TrackPopupMenu returns.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let strings: Vec<(usize, Vec<u16>, bool, bool)> = items.iter().map(|(id, t, c, g)| (*id, wide(t), *c, *g)).collect();
        for (id, w, check, grey) in &strings {
            if *id == 0 {
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
            } else {
                AppendMenuW(menu, MF_STRING | if *check { MF_CHECKED } else { 0 } | if *grey { MF_GRAYED } else { 0 }, *id, w.as_ptr());
            }
        }
        // Settings… in bold: the default item (a double click on the icon opens it too)
        SetMenuDefaultItem(menu, CMD_SETTINGS as u32, 0);
        let mut pt = POINT { x: 0, y: 0 };
        match anchor {
            Some((x, y)) => (pt.x, pt.y) = (x, y),
            None => {
                GetCursorPos(&mut pt);
            }
        }
        // known Win32 rule: the window must be in the foreground, or the menu does not close
        SetForegroundWindow(hwnd);
        let mut flags = TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
        if l.is_rtl() {
            flags |= TPM_LAYOUTRTL | TPM_RIGHTALIGN;
        }
        TrackPopupMenu(menu, flags, pt.x, pt.y, 0, hwnd, null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }
}

/// "Disable in {app}": the program name shown as it is, shortened, & doubled (a menu would take it
/// as a shortcut letter). 2.0.0: in Hebrew the Latin name is isolated (LRI … PDI), or "Notepad++"
/// would be drawn "++Notepad"; only in Hebrew, where it is needed.
fn menu_rule_text(l: Lang, app: &str) -> String {
    let shown: String = if app.chars().count() > 40 { app.chars().take(39).chain(std::iter::once('…')).collect() } else { app.to_string() };
    let shown = shown.replace('&', "&&");
    let shown = if l.is_rtl() { format!("\u{2066}{shown}\u{2069}") } else { shown };
    text(l, Msg::MenuRuleDisable).replace("{app}", &shown)
}

thread_local! {
    /// program named in the menu that was shown (the rule command acts on it)
    static MENU_APP: RefCell<String> = const { RefCell::new(String::new()) };
}

fn request_exit(hwnd: HWND) {
    // never quit in the middle of a conversion (the clipboard would not be put back)
    if STATE.with(|s| s.busy.load(Ordering::SeqCst)) {
        STATE.with(|s| s.exit_requested.set(true));
    } else {
        // SAFETY: our window.
        unsafe {
            DestroyWindow(hwnd);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// F10

struct Done {
    /// when the conversion started (a quick toggle after it makes its bubble and lesson stale)
    started: u64,
    outcome: Outcome,
    caret: Option<(i32, i32)>,
    target: usize,
}

/// 2.0.2: a double Shift seen by the keyboard hook: a fix like F10, unless paused, the setting is off,
/// the key box of the settings has the focus, Sticky Keys is on (two Shift taps lock Shift there), or
/// a JetBrains IDE / a full-screen program or game is in front.
fn on_double_shift() {
    let s = settings();
    // (a remote desktop in front: the keys are its own, as for F10 then)
    if !s.double_shift_convert || !STATE.with(|st| st.enabled.get()) || settings_ui::hotkey_box_has_focus() || PASSTHROUGH.with(|p| p.get()) {
        return;
    }
    let why = if sticky_keys_on() { Some("Sticky Keys on (double Shift locks Shift there)") } else { crate::typing::double_shift_blocked() };
    if let Some(why) = why {
        log(&format!("Double Shift: nothing done ({why})"));
        return;
    }
    log("Double Shift pressed");
    convert_now();
}

/// 2.0.2: the Sticky Keys of Windows are on.
fn sticky_keys_on() -> bool {
    use windows_sys::Win32::UI::Accessibility::{SKF_STICKYKEYSON, STICKYKEYS};
    let mut sk = STICKYKEYS { cbSize: std::mem::size_of::<STICKYKEYS>() as u32, dwFlags: 0 };
    // SAFETY: structure sized and written by Windows.
    let ok = unsafe { SystemParametersInfoW(SPI_GETSTICKYKEYS, sk.cbSize, &mut sk as *mut STICKYKEYS as *mut core::ffi::c_void, 0) } != 0;
    ok && sk.dwFlags & SKF_STICKYKEYSON != 0
}

/// 1.8.1: double Shift (option) converts like the layout key.
pub fn convert_now() {
    let hwnd = main_window();
    if !hwnd.is_null() && !busy() {
        on_hotkey(hwnd, Action::Layout, false);
    }
}

/// `from_hotkey`: called for a WM_HOTKEY message (its press can be dated by the keyboard hook).
fn on_hotkey(hwnd: HWND, action: Action, from_hotkey: bool) {
    // 1.9.4: ALL the "pressed since the last call" flags of Windows are cleared at the press, even
    // when the conversion is kept for later (`delayed`): only clicks and keys made after it count
    // (the 1.9.3 cleared only the first one found)
    let vk = {
        let s = settings();
        key_to_vk(if action == Action::Case { s.case_hotkey_key } else { s.hotkey_key }) as u16
    };
    let _ = crate::platform::input::pressed_since_last_call(vk);
    FROM_HOTKEY.with(|f| f.set(from_hotkey));
    start_hotkey(hwnd, action, false);
}
thread_local!(static FROM_HOTKEY: Cell<bool> = const { Cell::new(false) });

// 1.8.5, quick repeated F10: each press right after a conversion toggles the text just pasted
// (converted <-> original) by typing it, without the clipboard and without waiting for the
// previous conversion to finish (before: one press kept, run in "selection only" mode, so the
// next presses did nothing). Only within 5 s, same window and field, nothing pressed or clicked
// in between but the hotkey, one line of 300 characters at most; otherwise the normal path.
struct Quick {
    hwnd: usize,
    focus: usize,
    /// what is on the screen now, and what the next press puts back
    shown: String,
    other: String,
    /// the text before the first conversion (back to it: the quieter sound)
    original: String,
    /// 1.8.6: the text shown is selected (a selection fixed with F10 is selected again)
    selected: bool,
    at: u64,
    keys: u32,
    clicks: u32,
}

static QUICK: std::sync::Mutex<Option<Quick>> = std::sync::Mutex::new(None);
/// last quick toggle (tick)
static LAST_TOGGLE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const QUICK_MS: u64 = 5_000;
const QUICK_MAX_CHARS: usize = 300;

fn quick_text_ok(t: &str) -> bool {
    // each character one Backspace in every program (no emoji, joiner, niqqud...)
    !t.is_empty() && t.chars().count() <= QUICK_MAX_CHARS && !t.chars().any(|c| c.is_control()) && klf_core::replace::simple_text(t)
}

/// 1.8.5: the text kept for the quick toggle is forgotten after its 5 s (TIMER_HOOKS).
pub fn forget_quick_if_old() {
    let mut g = QUICK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if g.as_ref().is_some_and(|q| sys_tick().saturating_sub(q.at) > QUICK_MS) {
        *g = None;
    }
}

/// Called by the worker right after Ctrl+V (clipboard path of F10).
pub fn remember_paste(hwnd: usize, focus: usize, before: &str, after: &str, selected: bool) {
    let mut q = QUICK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *q = None;
    if !quick_text_ok(before) || !quick_text_ok(after) || !crate::platform::input::activity_watched() {
        return;
    }
    let (keys, clicks) = crate::platform::input::user_activity();
    *q = Some(Quick { hwnd, focus, shown: after.to_string(), other: before.to_string(), original: before.to_string(), selected, at: sys_tick(), keys, clicks });
}

/// The quick toggle, if all its conditions hold. true = done (nothing else to do for this press).
fn quick_toggle() -> bool {
    let mut g = QUICK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(q) = g.as_mut() else { return false };
    let fg = target::foreground();
    let (keys, clicks) = crate::platform::input::user_activity();
    // no key pressed since but the hotkey itself, no click; same window and field; in time
    let quiet = keys == q.keys && clicks == q.clicks;
    // and the counting hook saw every input since (not removed by Windows meanwhile)
    if sys_tick().saturating_sub(q.at) > QUICK_MS || fg as usize != q.hwnd || target::focus_of(fg) as usize != q.focus || !quiet || crate::platform::input::counting_unsure() {
        *g = None;
        return false;
    }
    // 1.8.9: no more cadence brake on F10 (every press must work at once, even 20 in a
    // row); a key held down is still one press (MOD_NOREPEAT), and the typing brakes stay
    // a selected text: the usual path converts the selection (checked by copying it); typing
    // over a selection that may not be there could erase other text
    if q.selected {
        *g = None;
        return false;
    }
    // retyping still going on: this press is ignored (never Backspaces in the middle of it)
    if crate::platform::input::typing_in_progress() {
        return true;
    }
    // where the text can be read back (Edit), it must be exactly what we put there
    if !crate::typing::text_before_caret_matches(&q.shown) {
        *g = None;
        return false;
    }
    // sent from a worker thread (the hooks live on this one: never paused); a selected text is
    // replaced by one Backspace, and the new one selected again
    crate::platform::input::replace_paced_async(q.shown.chars().count(), q.other.clone());
    std::mem::swap(&mut q.shown, &mut q.other);
    q.at = sys_tick();
    LAST_TOGGLE.store(q.at, Ordering::SeqCst);
    q.keys = keys;
    q.clicks = clicks;
    let (before, after) = (q.other.clone(), q.shown.clone());
    let back_to_original = after == q.original;
    drop(g);
    let s = settings();
    if s.switch_language_after_convert {
        let to_hebrew = klf_core::convert::contains_hebrew(&after);
        let hkl = if to_hebrew {
            crate::platform::layouts::hebrew_layout()
        } else {
            match crate::platform::layouts::choose(target::current_layout(fg).map(|h| h as u32)) {
                crate::platform::layouts::Choice::Map(_, l) => l,
                _ => None,
            }
        };
        if let Some(h) = hkl {
            crate::platform::layouts::request(fg, h);
        }
    }
    if s.show_bubble && s.show_preview {
        bubble::show(&klf_core::bubble::preview_text(&before, &after, 24), false, target::caret_point(fg), fg as usize, true);
    }
    if back_to_original {
        crate::typing::forget_learned(&after);
    }
    if s.play_sound {
        // back to the original: the quieter sound; converted again: the usual one
        if back_to_original { sys::undo_sound() } else { sys::beep() }
    }
    log(&format!("Hotkey pressed again: text toggled by typing ({} characters)", after.chars().count()));
    true
}

/// `delayed`: a press kept during the previous conversion (1.5.1): run in careful mode (only a
/// selection, never "caret -> start of the line": the text just pasted is not selected, it
/// would be converted back), and never into the settings window boxes.
fn start_hotkey(hwnd: HWND, action: Action, delayed: bool) {
    if delayed && settings_ui::hotkey_box_has_focus() {
        return;
    }
    if settings_ui::hotkey_box_has_focus() {
        // the user is choosing a new key in the settings window: show the key, do not convert
        settings_ui::put_pressed_hotkey_in_box(action);
        return;
    }
    // trying F10/F9 in the converter text of the settings window: done in the field itself,
    // without the clipboard (our window would be both the target and the clipboard owner)
    if settings_ui::convert_in_try_field(action) {
        return;
    }
    let (enabled, busy) = STATE.with(|s| (s.enabled.get(), s.busy.clone()));
    if !enabled {
        return;
    }
    if action == Action::Layout && !delayed && quick_toggle() {
        return;
    }
    if busy.swap(true, Ordering::SeqCst) {
        // 1.5.1: a press during a conversion (often during the 1 s wait before the
        // clipboard is put back) is no longer lost: it runs right after, once the user's clipboard
        // is back (never before: we would save our own converted text as theirs). One at most.
        PENDING.with(|p| p.set(Some((action, target::foreground() as usize))));
        return;
    }
    // a real conversion starts: nothing older is kept
    if !delayed {
        PENDING.with(|p| p.set(None));
    }
    // no language/Caps Lock sign during the conversion (its own switch, the Caps Lock press after F9 or F10)
    crate::indicator::after_conversion();
    let mut s = settings();
    s.action = action;
    if delayed {
        s.require_selection = true;
        s.delayed_press = true; // 1.9.7: its refusal does not blame the careful mode
    }
    let owner = hwnd as usize;
    let vk = key_to_vk(if action == Action::Case { s.case_hotkey_key } else { s.hotkey_key }) as u16;
    // Caps Lock at the hotkey (F9, and F10 since 1.8.3): state read on the window that receives the keys + count of Caps Lock
    // presses so far (UI thread, before any key is sent; audit 1.3.7 P2)
    // the target is the window in the foreground NOW, at the hotkey (audit A03)
    let fg_at_hotkey = target::foreground() as usize;
    // (1.8.3: at F10 too, which switches Caps Lock off after turning "AKUO" into שלום)
    let caps_at_hotkey = if s.turn_off_caps_lock {
        let fg = fg_at_hotkey as HWND;
        let state = if fg.is_null() { None } else { crate::platform::input::caps_lock_on_now(fg) };
        (state, crate::platform::input::caps_presses())
    } else {
        (None, None)
    };
    // 1.8.7: an autocompletion suggestion (Run dialog, Explorer address bar...) is the end of the
    // text, selected by the program, not by the user: taken away (Delete) by the worker once the
    // keys are released, only if the last key typed there was a character (not Shift+End, not a
    // click: then the selection is the user's)
    // 1.9.4: user keys and clicks counted so far, read HERE at the press (UI thread), and ALL the
    // "pressed since the last call" flags of Windows cleared here too
    let watched = crate::platform::input::activity_watched();
    let activity_at_hotkey = watched.then(crate::platform::input::user_activity);
    // the press dated by the hook, kept only if it is THIS press (less than 500 ms before the
    // WM_HOTKEY message; a press kept for later, `delayed`, is not dated)
    // SAFETY: no pointers.
    let msg_time = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetMessageTime() } as u32;
    // (only for a WM_HOTKEY message: double Shift and delayed presses are not dated, avis Fable;
    // the flags of Windows were cleared at the press, in on_hotkey)
    let from_hotkey = FROM_HOTKEY.with(|f| f.replace(false));
    let hotkey_at = if watched && !delayed && from_hotkey { crate::platform::input::hotkey_down_at().filter(|t| msg_time.wrapping_sub(*t) < 500) } else { None };
    let drop_suggestion = action == Action::Layout && crate::platform::input::last_key_was_character() && autocomplete_suffix(fg_at_hotkey as HWND);
    let started = sys_tick();
    let spawned = std::thread::Builder::new().name("f10".into()).spawn(move || {
        log(if s.action == Action::Case { "Caps Lock hotkey pressed" } else { "Hotkey pressed" });
        let fg = fg_at_hotkey as HWND;
        let caret = if fg.is_null() { None } else { target::caret_point(fg) };
        let mut host = WinHost::new(owner, vk, caps_at_hotkey, fg_at_hotkey, activity_at_hotkey, hotkey_at);
        host.drop_suggestion = drop_suggestion;
        let mut trace = klf_core::diag::Trace::default();
        let outcome = flow::run_traced(&mut host, &s, &mut trace);
        {
            use klf_core::flow::Host;
            crate::diagnostic::record(s.action, &outcome, trace, host.now_ms(), host.layout_seen.get());
        }
        // the result goes through an internal slot; the message only wakes the UI thread
        // (no pointer in a window message: another program could post a fake one)
        *DONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Done { started, outcome, caret, target: fg as usize });
        // SAFETY: posting a message without pointers.
        if unsafe { PostMessageW(owner as HWND, WM_APP_DONE, 0, 0) } == 0 {
            *DONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            busy.store(false, Ordering::SeqCst);
        }
    });
    if spawned.is_err() {
        STATE.with(|s| s.busy.store(false, Ordering::SeqCst));
        log("Could not start the worker thread");
    }
}

/// 1.8.7: the focused control is the edit box of a combo box (autocompletion) and its selection
/// runs from inside the text to its very end: a suggestion added by the program.
pub fn autocomplete_suffix(fg: HWND) -> bool {
    let focus = target::focus_of(fg);
    if focus.is_null() || !sys::class_name(focus).eq_ignore_ascii_case("Edit") {
        return false;
    }
    // SAFETY: plain handles; EM_GETSEL and WM_GETTEXTLENGTH are marshalled, with a time limit.
    unsafe {
        let parent = GetParent(focus);
        let pc = sys::class_name(parent);
        if !(pc.eq_ignore_ascii_case("ComboBox") || pc.eq_ignore_ascii_case("ComboBoxEx32")) {
            return false;
        }
        let (mut a, mut b) = (0u32, 0u32);
        let mut r: usize = 0;
        if SendMessageTimeoutW(focus, 0x00B0, &mut a as *mut u32 as WPARAM, &mut b as *mut u32 as LPARAM, SMTO_ABORTIFHUNG, 200, &mut r) == 0 {
            return false;
        }
        let mut len: usize = 0;
        if SendMessageTimeoutW(focus, WM_GETTEXTLENGTH, 0, 0, SMTO_ABORTIFHUNG, 200, &mut len) == 0 {
            return false;
        }
        a > 0 && b > a && b as usize == len
    }
}

fn sys_tick() -> u64 {
    // SAFETY: no arguments.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

/// Looks for an update on a worker thread (public per-user install, setting on, no policy).
/// 1.8.9: "Check for updates" (About, settings window): asked by the user, so checked at once
/// (even with the automatic check off) and, if there is a newer version, installed at once with the
/// usual checks (signature, size, SHA-256, version). A PC managed by an administrator (school
/// version) never downloads anything: it is said so.
pub fn check_updates_now() {
    let l = lang();
    let hwnd = main_window();
    if !crate::update::allowed(true) {
        bubble::show(&text(l, Msg::UpdatesManaged).replace("{version}", klf_core::VERSION), l.is_rtl(), None, 0, false);
        return;
    }
    if UPDATE_BUSY.swap(true, Ordering::SeqCst) {
        return; // a check or an install is already running
    }
    let owner = hwnd as usize;
    CHECK_ASKED.store(true, Ordering::SeqCst);
    let started = std::thread::Builder::new().name("update-now".into()).spawn(move || {
        let code = match crate::update::check_now() {
            crate::update::Checked::Newer(r) => {
                log(&format!("Update asked by the user: {} available", r.tag));
                *crate::update::OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(r);
                7 // UPDATE_BUSY kept until the install starts on the UI thread (no automatic check between)
            }
            crate::update::Checked::Latest => 5,
            crate::update::Checked::Failed => 6,
        };
        if code != 7 {
            UPDATE_BUSY.store(false, Ordering::SeqCst);
        }
        // SAFETY: posting a message without pointers.
        unsafe { PostMessageW(owner as HWND, WM_APP_UPDATE, code, 0) };
    });
    if started.is_err() {
        UPDATE_BUSY.store(false, Ordering::SeqCst);
        CHECK_ASKED.store(false, Ordering::SeqCst);
        bubble::show(text(l, Msg::UpdateCheckFailed), l.is_rtl(), None, 0, false);
    }
}

/// 1.8.9: a check asked by the user is running: only its answer (7) may start an install without
/// another click (another program could post the message).
static CHECK_ASKED: AtomicBool = AtomicBool::new(false);

fn start_update_check(hwnd: HWND) {
    let s = settings();
    if !crate::update::allowed(s.check_updates) {
        return;
    }
    if UPDATE_BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let owner = hwnd as usize;
    let started = std::thread::Builder::new().name("update-check".into()).spawn(move || {
        let found = crate::update::check(&s.update_skip_tag, s.update_skip_at);
        UPDATE_BUSY.store(false, Ordering::SeqCst);
        if let Some(r) = found {
            log(&format!("Update available: {}", r.tag));
            *crate::update::OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(r);
            // SAFETY: posting a message without pointers.
            unsafe { PostMessageW(owner as HWND, WM_APP_UPDATE, 1, 0) };
        }
    });
    if started.is_err() {
        UPDATE_BUSY.store(false, Ordering::SeqCst); // 1.8.8: never stuck at « busy »
    }
}

/// Installs the offered update (tray menu click): download + checks + swap on a worker thread.
fn start_update_install(hwnd: HWND) {
    let Some(r) = crate::update::OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() else { return };
    if UPDATE_BUSY.swap(true, Ordering::SeqCst) {
        return; // already installing (second click)
    }
    let l = lang();
    bubble::show(text(l, Msg::UpdateInstalling), l.is_rtl(), None, 0, false);
    let owner = hwnd as usize;
    let started = std::thread::Builder::new().name("update-install".into()).spawn(move || {
        let code = match crate::update::install(&r) {
            Ok(()) => {
                UPDATE_INSTALLED.store(true, Ordering::SeqCst);
                2
            }
            Err(crate::update::Failure::Network(e)) => {
                log(&format!("Update {}: network problem, tried again later: {e}", r.tag));
                UPDATE_BUSY.store(false, Ordering::SeqCst);
                4
            }
            Err(crate::update::Failure::Refused(e)) => {
                log(&format!("Update {} FAILED: {e}", r.tag));
                *UPDATE_ERROR.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = r.tag.clone();
                UPDATE_BUSY.store(false, Ordering::SeqCst);
                3
            }
        };
        // SAFETY: posting a message without pointers.
        unsafe { PostMessageW(owner as HWND, WM_APP_UPDATE, code, 0) };
    });
    if started.is_err() {
        UPDATE_BUSY.store(false, Ordering::SeqCst); // 1.8.8: never stuck at « busy »
        bubble::show(text(l, Msg::UpdateFailed), l.is_rtl(), None, 0, false);
    }
}

/// 1.8.8: set by the install thread once the new copy is in place.
static UPDATE_INSTALLED: AtomicBool = AtomicBool::new(false);

fn on_update_message(hwnd: HWND, code: WPARAM) {
    let l = lang();
    match code {
        1 => {
            let tag = crate::update::OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().map(|r| r.tag.trim_start_matches('v').to_string());
            if let Some(v) = tag {
                bubble::show(&text(l, Msg::UpdateAvailable).replace("{version}", &v), l.is_rtl(), None, 0, true);
            }
        }
        // the new copy is waiting for us to quit (--update); 1.8.8: only if WE installed it (another
        // program of the session could post this message, audit Fable)
        2 if UPDATE_INSTALLED.load(Ordering::SeqCst) => request_exit(hwnd),
        2 => {}
        4 => bubble::show(text(l, Msg::UpdateFailed), l.is_rtl(), None, 0, false), // network: offered again later
        // 1.8.9: answers to "Check for updates"
        5 if CHECK_ASKED.swap(false, Ordering::SeqCst) => bubble::show(&text(l, Msg::UpdateUpToDate).replace("{version}", klf_core::VERSION), l.is_rtl(), None, 0, true),
        6 if CHECK_ASKED.swap(false, Ordering::SeqCst) => bubble::show(text(l, Msg::UpdateCheckFailed), l.is_rtl(), None, 0, false),
        7 if CHECK_ASKED.swap(false, Ordering::SeqCst) => {
            UPDATE_BUSY.store(false, Ordering::SeqCst); // handed to the install right below (same thread)
            if busy() {
                // a conversion is running: the new version is offered in the menu, never lost
                let tag = crate::update::OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().map(|r| r.tag.trim_start_matches('v').to_string());
                if let Some(v) = tag {
                    bubble::show(&text(l, Msg::UpdateAvailable).replace("{version}", &v), l.is_rtl(), None, 0, true);
                }
            } else {
                start_update_install(hwnd);
            }
        }
        5..=7 => {}
        _ => {
            // the failed version is not offered again for 7 days (no loop)
            let tag = std::mem::take(&mut *UPDATE_ERROR.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
            if tag.is_empty() {
                return; // 1.8.8: no failure of ours behind this message
            }
            *crate::update::OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            let mut s = user_settings();
            s.update_skip_tag = tag;
            s.update_skip_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            if save_settings(&s) {
                apply_settings(s);
            }
            bubble::show(text(l, Msg::UpdateFailed), l.is_rtl(), None, 0, false);
        }
    }
}

/// Result of the last conversion, taken by the UI thread on WM_APP_DONE (one at a time).
static DONE: std::sync::Mutex<Option<Done>> = std::sync::Mutex::new(None);

thread_local! {
    /// (action, window that was in the foreground when it was pressed)
    static PENDING: Cell<Option<(Action, usize)>> = const { Cell::new(None) };
}

fn on_done(hwnd: HWND) {
    let Some(done) = DONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() else { return };
    crate::indicator::after_conversion();
    STATE.with(|s| s.busy.store(false, Ordering::SeqCst));
    // the kept press stays in PENDING until WM_APP_PENDING takes it
    if PENDING.with(|p| p.get()).is_some() && !STATE.with(|s| s.exit_requested.get()) {
        // SAFETY: posting a message without pointers to our own window.
        unsafe { PostMessageW(hwnd, WM_APP_PENDING, 0, 0) };
    }
    log(&done.outcome.log);
    crate::report::after_conversion(hwnd, done.outcome.msg);
    // toggled again quickly since this conversion started: its result is no longer on the screen
    // (no lesson, no bubble for it)
    let stale = LAST_TOGGLE.load(Ordering::SeqCst) >= done.started;
    // 1.8.1: a single word fixed with F10 is learned by the "fix while typing" option
    if let (false, Some(Msg::Converted), Some((before, after))) = (stale, done.outcome.msg, &done.outcome.preview) {
        crate::typing::learn_from_f10(before, after);
    }
    let s = settings();
    if let (false, Some(msg)) = (stale, done.outcome.msg) {
        if s.show_bubble {
            let l = lang_of(&s);
            // 1.6.0: what was converted ("akuo → שלום"), from memory only, if the user wants it
            // the preview "before → after" is always a left-to-right line (1.8.4: its parts keep
            // their own direction with LRM/RLM marks); other messages follow the interface
            let (shown, rtl) = match (&done.outcome.preview, msg == Msg::Converted && s.show_preview) {
                (Some((before, after)), true) => (klf_core::bubble::preview_text(before, after, 24), false),
                _ => (text_with_key(l, msg, &s.hotkey_description()), l.is_rtl()),
            };
            bubble::show(&shown, rtl, done.caret, done.target, msg == Msg::Converted);
        }
        // 2.0.0: the "fixed" sound is no longer played here (1 s late, after the wait that puts
        // the clipboard back): the flow starts it at Ctrl+V (Host::fixed_sound)
    }
    if STATE.with(|s| s.exit_requested.get()) {
        // SAFETY: our window.
        unsafe {
            DestroyWindow(hwnd);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// window procedure

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY if wparam as i32 == HOTKEY_ID => {
            on_hotkey(hwnd, Action::Layout, true);
            0
        }
        WM_HOTKEY if wparam as i32 == HOTKEY_CASE_ID => {
            on_hotkey(hwnd, Action::Case, true);
            0
        }
        WM_APP_PENDING => {
            // the action comes from PENDING only (a message posted by someone else does nothing)
            if let Some((a, window)) = PENDING.with(|p| p.take()) {
                if target::foreground() as usize == window {
                    log("Hotkey pressed during the previous conversion: run now (selection only)");
                    start_hotkey(hwnd, a, true);
                } else {
                    log("Hotkey pressed during the previous conversion: window changed, dropped");
                }
            }
            0
        }
        WM_APP_DONE => {
            on_done(hwnd);
            0
        }
        WM_APP_TRAY => {
            // NOTIFYICON_VERSION_4: the event is in LOWORD(lParam)
            match (lparam as u32) & 0xFFFF {
                // version 4 also sends WM_RBUTTONUP / WM_LBUTTONUP: reacting to both would open twice
                // NOTIFYICON_VERSION_4: wParam holds the anchor (the click, or the icon when the
                // menu is asked from the keyboard), as two signed 16-bit screen coordinates
                WM_CONTEXTMENU => show_menu(hwnd, (wparam != 0).then_some(((wparam & 0xFFFF) as u16 as i16 as i32, ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32))),
                // 2.0.0: a double click opens the settings too (version 4 sends NIN_SELECT for
                // the first click, then WM_LBUTTONDBLCLK; an open window only comes to the front)
                NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONDBLCLK => settings_ui::open(),
                // the only notification we show: "Send an anonymous report?" (1.6.1)
                // 2.0.0: or the "6 tabs" notice, whose click opens the settings
                NIN_BALLOONUSERCLICK if NOTICE_SHOWN.swap(false, Ordering::SeqCst) => settings_ui::open(),
                NIN_BALLOONUSERCLICK => crate::report::send_pending(hwnd),
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            match wparam & 0xFFFF {
                // pause until resumed / resume (a timed pause ends too)
                CMD_PAUSE => set_active(hotkey_state() == HotkeyState::Paused),
                CMD_PAUSE10 => pause_for_a_while(),
                CMD_INSTALL_UPDATE if !busy() => start_update_install(hwnd),
                CMD_RESTORE_CLIP if !busy() => {
                    use klf_core::flow::RestoreResult;
                    let l = lang();
                    let m = match crate::host::restore_parked(hwnd as usize) {
                        Some(RestoreResult::Restored) => Msg::ClipboardRestoredLater,
                        Some(RestoreResult::KeptUserCopy) => Msg::ClipboardNotRestoredNewCopy,
                        Some(RestoreResult::Failed) => Msg::ClipboardNotRestored,
                        None => Msg::ClipboardNotRestoredNewCopy,
                    };
                    log(&format!("Kept clipboard put back on request: {m:?}"));
                    bubble::show(text(l, m), l.is_rtl(), None, 0, m == Msg::ClipboardRestoredLater);
                }
                CMD_RULE_DISABLE => {
                    use klf_core::settings::RuleMode;
                    let app = MENU_APP.with(|m| m.borrow().clone());
                    // ticked: the rule is removed; otherwise "disabled" (also over "only with a selection")
                    let mode = if settings().rule_for(&app) == Some(RuleMode::Disabled) { None } else { Some(RuleMode::Disabled) };
                    set_rule(&app, mode);
                }
                CMD_SETTINGS => settings_ui::open(),
                // 2.0.0: the About tab of the settings window (the About box is gone)
                CMD_ABOUT => settings_ui::open_on(settings_ui::PAGE_ABOUT),
                CMD_EXIT => request_exit(hwnd),
                _ => {}
            }
            0
        }
        WM_APP_SETTINGS => {
            settings_ui::open();
            0
        }
        WM_CLOSE => {
            // "taskkill" without /f (installer): quit cleanly, after a conversion in progress
            log("Close requested (taskkill / installer)");
            request_exit(hwnd);
            0
        }
        WM_TIMER if crate::indicator::on_timer(wparam) => 0,
        WM_TIMER if wparam == TIMER_POLICY => {
            reload_policy();
            crate::host::parked_available(); // a kept clipboard is forgotten after 10 minutes, even unseen
            crate::typing::periodic(); // replacements file changed? full screen started or ended?
            refresh_dormant(None);
            0
        }
        WM_TIMER if wparam == TIMER_HOOKS => {
            // SAFETY: no pointers.
            sync_passthrough(unsafe { GetForegroundWindow() });
            crate::platform::input::terminal_expire(); // 1.9.5: a run left for 15 s is wiped
            refresh_terminal_watch(true); // 1.9.5: a missed foreground event is caught up
            // 1.8.5: hooks removed by Windows are put back; an alert on the icon if they cannot be
            forget_quick_if_old();
            let ok = hooks_tick(hwnd);
            if HOOK_LOST.with(|h| h.replace(!ok)) != !ok {
                update_tray();
            }
            0
        }
        WM_TIMER if wparam == crate::typing::TIMER_MARK => {
            // SAFETY: our own timer.
            unsafe { KillTimer(hwnd, crate::typing::TIMER_MARK) };
            crate::typing::mark_now(true); // 2.0.3: second look before a direction mark
            0
        }
        WM_TIMER if wparam == TIMER_PROBE => {
            hooks_verdict(hwnd);
            0
        }
        WM_TIMER if wparam == TIMER_UPDATE => {
            // then once a day, a little later each time (not every PC at the same second)
            let jitter = (sys_tick() % 3_600_000) as u32;
            // SAFETY: our window.
            unsafe { SetCoalescableTimer(hwnd, TIMER_UPDATE, 86_400_000 + jitter, None, 60_000) };
            start_update_check(hwnd);
            0
        }
        WM_APP_UPDATE => {
            on_update_message(hwnd, wparam);
            0
        }
        crate::typing::WM_APP_TYPING => {
            crate::typing::on_message_l(wparam, lparam);
            0
        }
        crate::report::WM_APP_REPORT => {
            crate::report::on_result(wparam);
            0
        }
        crate::platform::input::WM_APP_DOUBLE_SHIFT => {
            on_double_shift();
            0
        }
        WM_APP_DSHIFT_NOTICE => {
            show_double_shift_notice(false);
            0
        }
        WM_TIMER if wparam == TIMER_DSHIFT_NOTICE => {
            show_double_shift_notice(true);
            0
        }
        WM_APP_TABS_NOTICE => {
            TABS_PENDING.with(|t| t.set(false));
            show_tabs_notice(wparam != 0);
            0
        }
        WM_APP_WELCOME => {
            crate::welcome::maybe_show(hwnd);
            0
        }
        WM_TIMER if wparam == TIMER_PAUSE_END => {
            end_timed_pause(hwnd);
            0
        }
        WM_TIMER if wparam == TIMER_TRAY => {
            ensure_tray();
            0
        }
        WM_TIMER if wparam == TIMER_RETRY => {
            if STATE.with(|s| s.enabled.get()) {
                if !STATE.with(|s| s.registered.get()) {
                    if register_hotkey() {
                        log("Hotkey registered on retry");
                    }
                } else if !case_hotkey_ok() {
                    // F10 works: only the Caps Lock hotkey is tried again (F10 left as it is)
                    register_case_hotkey();
                    if case_hotkey_ok() {
                        // SAFETY: our window.
                        unsafe { KillTimer(hwnd, TIMER_RETRY) };
                    }
                }
                settings_ui::refresh_status();
            }
            0
        }
        WM_POWERBROADCAST | WM_WTSSESSION_CHANGE => {
            // sleep, lock, user switch: the words kept are forgotten (not for a battery change)
            let suspend = msg == WM_POWERBROADCAST && wparam == PBT_APMSUSPEND as usize;
            let away = msg == WM_WTSSESSION_CHANGE && matches!(wparam as u32, 2 | 4 | 7); // console/remote disconnect, lock
            // 2.0.1: no hook probe while the session is locked or disconnected (its input goes
            // to the secure desktop, never to our hooks); back on unlock / connect (1, 3, 8)
            if msg == WM_WTSSESSION_CHANGE {
                match wparam as u32 {
                    2 | 4 | 7 => crate::platform::input::set_session_away(true),
                    1 | 3 | 8 => crate::platform::input::set_session_away(false),
                    _ => {}
                }
            }
            if suspend || away {
                crate::typing::reset();
                crate::platform::input::terminal_reset(); // 1.9.5
            }
            // SAFETY: default handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_DESTROY => {
            unregister_hotkey();
            remove_tray();
            // SAFETY: ends the message loop.
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => {
            if crate::indicator::shell_message(msg, wparam) {
                return 0;
            }
            // explorer.exe restarted: the tray icon must be added again
            let tc = STATE.with(|s| s.taskbar_created.get());
            if tc != 0 && msg == tc {
                STATE.with(|s| s.tray_retries.set(0));
                ensure_tray();
                return 0;
            }
            // SAFETY: default handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// Hidden top-level window (never shown): a message-only window would not receive the
/// TaskbarCreated broadcast.
pub fn create_main_window() -> Option<HWND> {
    let class = wide(MAIN_CLASS);
    let title = wide("Keyboard Layout Fixer");
    // SAFETY: class registered once; strings outlive the calls.
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance(),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, class.as_ptr(), title.as_ptr(), WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), instance(), null());
        if hwnd.is_null() {
            return None;
        }
        let tc = wide("TaskbarCreated");
        let id = RegisterWindowMessageW(tc.as_ptr());
        STATE.with(|s| {
            s.hwnd.set(hwnd);
            s.taskbar_created.set(id);
        });
        watch_foreground();
        note_foreground(GetForegroundWindow());
        SetCoalescableTimer(hwnd, TIMER_POLICY, 60_000, None, 5_000);
        SetCoalescableTimer(hwnd, TIMER_HOOKS, 5_000, None, 1_000);
        // update (public per-user install only): first look 2 minutes after the start
        crate::update::cleanup();
        SetCoalescableTimer(hwnd, TIMER_UPDATE, 120_000, None, 30_000);
        Some(hwnd)
    }
}

pub fn run_message_loop() {
    // SAFETY: standard loop; IsDialogMessage gives Tab navigation in the settings window.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            let dlg = settings_ui::window();
            // Ctrl+Tab changes the tab of the settings window (before IsDialogMessage, which
            // would take it as Tab)
            if settings_ui::handle_ctrl_tab(&msg) {
                continue;
            }
            if !dlg.is_null() && IsDialogMessageW(dlg, &msg) != 0 {
                continue;
            }
            let rep = crate::report::window();
            if !rep.is_null() && IsDialogMessageW(rep, &msg) != 0 {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
