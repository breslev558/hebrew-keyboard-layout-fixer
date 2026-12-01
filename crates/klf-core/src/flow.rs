//! What F10 does, step by step, written against a `Host` trait so that the whole sequence
//! (checks, give-ups, clipboard restore) is tested on Linux with a simulated Windows.

use crate::convert::{contains_hebrew, convert_with, swap_case, us_map};
use crate::diag::{Step, Trace};
use crate::layouts::KeyMap;
use crate::i18n::Msg;
use crate::policy::{self, ConsoleKind, Selection};
use crate::settings::{Action, AppSettings, MixedTextMode, RuleMode};

/// What we know about the window that had the focus when F10 was pressed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetInfo {
    pub window_class: String,
    pub exe_name: String,
    /// Some(true) if the program runs as administrator; None if it could not be checked.
    pub elevated: Option<bool>,
    pub focus_class: String,
    pub password_field: bool,
    pub selection: Option<Selection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveResult {
    /// Everything saved AND the clipboard emptied, in the same opening (nobody can copy in between).
    Complete,
    Busy,
    TooBig,
    /// A format the program can save could not be read: the clipboard is left untouched.
    ReadError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreResult {
    Restored,
    KeptUserCopy,
    Failed,
}

/// Right before Ctrl+V: is our converted text still in the clipboard?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StillOurs {
    Yes,
    /// someone copied something new: keep it
    No,
    /// the clipboard could not be opened (Win+V service, a clipboard manager reading it):
    /// nothing pasted, the user's clipboard is put back as usual
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishResult {
    /// Our text is in the clipboard; sequence number read right after closing it.
    Done(u32),
    /// Someone copied something new since the capture: nothing replaced.
    NewCopy,
    /// Failed before anything changed in the clipboard.
    Failed,
    /// Failed AFTER our EmptyClipboard: the clipboard holds a partial state of ours.
    FailedAfterEmpty,
}

/// What the clipboard held when the application's copy was read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capture {
    pub text: Option<String>,
    pub seq: u32,
    /// GetClipboardOwner() as a number (0 = no owner window).
    pub owner: usize,
    /// The owner window belongs to another process than the target window (and its child
    /// windows): someone else copied (audit A1). False when it cannot be told (no owner).
    pub foreign_owner: bool,
    /// The text is larger than the reading limit (audit B10): not read.
    pub too_big: bool,
    /// The clipboard could not be opened to read it.
    pub busy: bool,
    /// The formats listed by EnumClipboardFormats, in order.
    pub formats: Vec<u32>,
}

/// What the clipboard looks like now (read while it is open, so it cannot change meanwhile).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipObs {
    pub seq: u32,
    /// GetClipboardOwner() is our window (the last EmptyClipboard was ours).
    pub owner_is_us: bool,
    /// GetClipboardOwner() as a number (0 = no owner window).
    pub owner: usize,
    /// None also when the text is too big to read: then it is never "ours".
    pub text: Option<String>,
    /// The formats listed by EnumClipboardFormats, in order.
    pub formats: Vec<u32>,
    /// A format other than text (CF_UNICODETEXT and the CF_TEXT/CF_OEMTEXT/CF_LOCALE Windows
    /// derives from it) and our "not in history" marks.
    pub foreign_formats: bool,
}

/// Where the operation stands, to know what the clipboard should contain (provenance).
/// A sequence number proves nothing changed. Office and the Win+V service render delayed
/// formats later and move the number WITHOUT changing the owner window: the fallback is
/// "same text AND same owner window" (audit B1), never equal text alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipState {
    /// sequence number right after our EmptyClipboard, read after closing: for the log only,
    /// never trusted to decide (audit 1.3.2, R2)
    pub seq_clear: u32,
    /// sequence number when the application's copy was read (text or not)
    pub seq_cap: Option<u32>,
    pub captured: Option<String>,
    /// 1.8.6: the text came from the user's own selection (not Shift+Home)
    pub user_selected: bool,
    /// owner window of the application's copy (0 = none)
    pub owner_cap: Option<usize>,
    /// formats of the application's copy
    pub formats_cap: Option<Vec<u32>>,
    /// sequence number right after our converted text was put in
    pub seq_set: Option<u32>,
    pub converted: Option<String>,
    /// someone copied something new before we replaced it: nothing pasted, nothing restored
    pub new_copy_seen: bool,
    /// 1.8.8: a selection made by US (Shift+Home, last word) is still there; any stop without a
    /// paste collapses it, so that the next key typed does not erase the line (audit Fable)
    pub our_selection: bool,
}

/// 1.8.8: collapses a selection we made, once (Right arrow), and only while nothing moved (same
/// window and field, the user not moving): otherwise no key is sent at all.
fn collapse_ours(host: &mut dyn Host, st: &mut ClipState, target: usize) {
    if st.our_selection {
        st.our_selection = false;
        if host.foreground() == target && host.focus_unchanged() && !host.user_moving() {
            host.send_collapse();
        }
    }
}

/// The clipboard still holds the application's copy made for our Ctrl+C: same sequence
/// number (read INSIDE the opening that read the copy), or the same (non-null) owner window
/// with the same text (Office renders delayed formats later and moves the number). Without
/// any text, the list of formats must also be the same (audit 1.3.2, R3). Known limit: a new
/// copy of the SAME text from the SAME window within those milliseconds is not told apart
///.
fn is_app_copy(st: &ClipState, now: &ClipObs) -> bool {
    let Some(seq) = st.seq_cap else { return false };
    if now.seq == seq {
        return true;
    }
    let same_owner = matches!(st.owner_cap, Some(o) if o != 0 && o == now.owner);
    match (&st.captured, &now.text) {
        (Some(c), Some(t)) => same_owner && c == t,
        (None, None) => same_owner && st.formats_cap.as_ref() == Some(&now.formats),
        _ => false,
    }
}

/// May our converted text replace what is in the clipboard? Only the application's copy made
/// for our Ctrl+C may be replaced.
pub fn may_publish(st: &ClipState, now: &ClipObs) -> bool {
    is_app_copy(st, now)
}

/// Is our converted text still what Ctrl+V will paste? Checked right before Ctrl+V (audit A2).
/// The owner window decides, never a sequence number read after closing (audit 1.3.2, R2).
pub fn still_ours(st: &ClipState, now: &ClipObs) -> bool {
    st.seq_set.is_some() && now.owner_is_us && st.converted.is_some() && now.text == st.converted && !now.foreign_formats
}

/// May the user's saved clipboard be put back? Only if what is there now is ours (or the
/// application's copy made for us): anything else is a new copy of the user, which is kept.
pub fn may_restore(st: &ClipState, now: &ClipObs) -> bool {
    if st.new_copy_seen {
        return false;
    }
    // the last EmptyClipboard was ours: our own state, even half-written by a publish or a
    // restore that failed (audit A3, 1.3.2 R1). A real copy always empties with another owner.
    if now.owner_is_us {
        return true;
    }
    // we published and someone else emptied it since: their copy
    if st.seq_set.is_some() {
        return false;
    }
    // the application's copy made for us, or (nothing captured) someone else's
    st.seq_cap.is_some() && is_app_copy(st, now)
}

/// 2.0.1: a mouse button at the press (see `Host::wait_mouse_released`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseWait {
    NotHeld,
    Released,
    StillHeld,
}

pub trait Host {
    fn foreground(&self) -> usize;
    /// 1.8.5, F10 "only the wrong words": the text with only its words typed on the wrong layout
    /// converted, when the word lists are there (public version); None = convert everything.
    fn wrong_words_only(&self, _text: &str, _map: &KeyMap, _replace_caps: bool) -> Option<String> {
        None
    }
    /// 1.8.5: Ctrl+V was just sent with `after` replacing `before` (the clipboard path): a quick
    /// next F10 may toggle it back without the clipboard.
    fn pasted(&self, _before: &str, _after: &str, _selected: bool) {}
    /// 2.0.0: the fixed text is in the target NOW (Ctrl+V sent, or the terminal/console keys sent
    /// AND seen on the screen): the "fixed" sound starts here, once per fix, never after the wait
    /// before the clipboard is put back; a terminal replacement that could not be confirmed stays
    /// silent. Called only when the sound is on (never blocks: queued).
    fn fixed_sound(&self) {}
    /// 1.8.7: called once the keys are released and the window checked, before anything is
    /// copied (an autocompletion suggestion is taken away there).
    fn before_copy(&self) {}
    /// 1.8.6: the text just pasted is selected again (Shift+Left `n` times).
    fn send_select_back(&self, _n: usize) -> bool {
        false
    }
    /// 1.8.5: Shift+Up then Shift+Home (the selection grows by one DISPLAYED line, in a field that
    /// wraps a long line); false = not sent / not supported.
    fn send_extend_up(&self) -> bool {
        false
    }
    /// 1.8.5: Shift+Down (undoes one `send_extend_up`).
    fn send_shrink_down(&self) -> bool {
        false
    }
    /// 1.8.5: the selection is collapsed back to the caret (Right arrow), after an aborted
    /// paragraph extension.
    fn send_collapse(&self) -> bool {
        false
    }
    /// 1.8.5: keys and clicks of the user counted so far (None: not counted); any change during
    /// the paragraph extension stops it.
    fn user_activity(&self) -> Option<(u32, u32)> {
        None
    }
    /// The window in the foreground when the hotkey was pressed (read on the UI thread before
    /// the work starts, audit A03); a different window later stops the conversion.
    fn initial_target(&self) -> usize {
        self.foreground()
    }
    /// The focused control of the target is still the one seen by `target_info`.
    fn focus_unchanged(&self) -> bool;
    /// A mouse button, Tab or Enter was pressed at any moment since F10 (sampled during every
    /// wait): the user may be moving to another field of the same window (browsers: all
    /// fields share one window handle).
    fn user_moving(&self) -> bool;
    /// Remembers where the text caret is (after the last Ctrl+C); `focus_unchanged` then also
    /// checks it did not move (other field of the same window).
    fn remember_caret(&self);
    fn target_info(&self, hwnd: usize) -> TargetInfo;
    /// Waits (max 1.5 s) until Ctrl/Alt/Shift/Win are released, and the hotkey too when
    /// `hotkey_too` (1.9.3: not in Chrome/Edge/Electron, see `policy::hotkey_up_harmless`).
    fn wait_keys_released(&self, hotkey_too: bool) -> bool;
    /// 2.0.1: waits (at most `timeout_ms`) until no mouse button is held, WITHOUT counting the
    /// held button as input during the fix (it was pressed before the hotkey: a selection made with
    /// the mouse). Hosts without a mouse: NotHeld.
    fn wait_mouse_released(&self, _timeout_ms: u64) -> MouseWait {
        MouseWait::NotHeld
    }
    fn sleep(&self, ms: u64);
    /// Plain wait, without watching the user (after Ctrl+V: the destination is settled).
    fn pause(&self, ms: u64) {
        self.sleep(ms)
    }
    /// Saves the whole clipboard then empties it, in ONE opening. Returns the sequence number
    /// read right after closing.
    fn clipboard_save_and_clear(&mut self) -> (SaveResult, u32);
    fn clipboard_seq(&self) -> u32;
    /// Text, sequence number and owner of the clipboard, read in one opening.
    fn clipboard_capture(&self) -> Capture;
    /// Puts `text` in the clipboard if `may_publish` allows it (checked in the same opening).
    fn clipboard_publish(&mut self, text: &str, st: &ClipState) -> PublishResult;
    /// `still_ours` checked in one opening, right before Ctrl+V.
    fn clipboard_still_ours(&self, st: &ClipState) -> StillOurs;
    /// Puts the saved clipboard back if `may_restore` allows it (checked in the same opening).
    /// The saved copy is kept after `Failed` (a retry is possible).
    fn clipboard_restore(&mut self, st: &ClipState) -> RestoreResult;
    /// Drops the saved clipboard without putting it back (the user copied something new).
    fn clipboard_forget(&mut self);
    /// The restore failed after every retry: the saved copy is kept a few minutes IN MEMORY
    /// only, so that the user can put it back later from the tray menu (audit A08).
    fn clipboard_park(&mut self, _st: &ClipState) {}
    fn send_copy(&self) -> bool;
    fn send_select_to_line_start(&self) -> bool;
    fn send_paste(&self) -> bool;
    fn switch_language(&self, hwnd: usize, to_hebrew: bool);
    /// Puts back the keyboard language the target had before `switch_language`.
    fn restore_language(&self, hwnd: usize);
    /// Switches Caps Lock off if it is on (after an F9 fix).
    fn caps_lock_off(&self);
    /// Monotonic clock in milliseconds (diagnostic times only, never decides anything).
    fn now_ms(&self) -> u64 {
        0
    }
    /// The key map for the layout active in `hwnd`: the fixed US table, or French AZERTY built
    /// from Windows; Err(name of the layout) when the active layout is not supported. The host
    /// remembers the Latin layout chosen, for `switch_language`.
    fn key_map(&mut self, _hwnd: usize) -> Result<KeyMap, String> {
        Ok(us_map())
    }
    /// Shift, Ctrl or Alt PHYSICALLY held now ("last word": Right would extend the selection).
    fn modifiers_down(&self) -> bool {
        false
    }
    /// "Last word": Right (collapses the Shift+Home selection to the caret), then Shift+Left x
    /// `n`, in one SendInput.
    fn send_select_last(&self, _n: usize) -> bool {
        false
    }

    // --- classic console (conhost) ---
    fn console_attach(&mut self, hwnd: usize) -> bool;
    fn console_detach(&mut self);
    fn console_processes(&self) -> Vec<String>;
    fn console_input_mode(&self) -> Option<u32>;
    fn console_selection_active(&self) -> bool;
    /// Cursor position (x, y) and buffer width.
    fn console_cursor(&self) -> Option<(i32, i32, i32)>;
    /// Reads `count` cells starting at (x, y), wrapping lines.
    fn console_read(&self, x: i32, y: i32, count: usize) -> Option<String>;
    fn send_home(&self) -> bool;
    fn send_end(&self) -> bool;
    /// `n` x Right arrow (puts the console cursor back where it was).
    fn send_right(&self, n: usize) -> bool;
    /// ONE SendInput: `backspaces` x Backspace then `text` as Unicode characters.
    fn send_replace(&self, backspaces: usize, text: &str) -> bool;
    /// 1.9.5 terminal: what was typed in the terminal (turned into text now) and the generation
    /// of the run; None when nothing is followed or a key cannot be turned into one character.
    fn terminal_typed(&self) -> Option<(String, u64)> {
        None
    }
    /// 1.9.6: the font of the attached console can show Hebrew (TrueType); None if unknown.
    fn console_truetype(&self) -> Option<bool> {
        None
    }
    /// 1.9.5: the generation of the run now (changes with every key of the user).
    fn terminal_generation(&self) -> u64 {
        0
    }
    /// 1.9.5: the text just before the cursor in the focused terminal control (at least `n`
    /// characters when there are), read on the screen (UI Automation); Err(why) when it cannot
    /// be read (not the terminal control, selection active, no answer).
    fn terminal_before_caret(&self, _n: usize) -> Result<String, &'static str> {
        Err("not available")
    }
    /// 1.9.7: a line for the journal in the middle of a fix (never any text).
    fn note(&self, _line: &str) {}
    /// 1.9.7: the character just before the caret in the focused field (UI Automation), Err(why)
    /// when it cannot be told. Only used to decide whether a line above may be taken.
    fn chars_before_caret(&self, _n: usize) -> Result<String, &'static str> {
        Err("not available")
    }
    /// 1.9.8: the answer of UI Automation about the selection, when it came AFTER the short wait
    /// of target_info (Chrome busy or waking its accessibility): Some(true) nothing selected,
    /// Some(false) a selection, None no answer yet. Asked again and again during the first copy;
    /// once an answer came it stays the same for the rest of this F10.
    fn late_selection_empty(&self) -> Option<bool> {
        None
    }
    /// 1.9.5: the converted text was confirmed on the screen (a second F10 toggles it back).
    fn terminal_adopt(&self, _text: &str) {}
    /// 1.9.5: the run is forgotten (not confirmed: nothing more is done until retyped).
    fn terminal_forget(&self) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Message for the bubble (None = say nothing).
    pub msg: Option<Msg>,
    /// Line for debug.log (never the text itself).
    pub log: String,
    /// 1.6.0: what was converted (before, after), for the bubble only: kept in memory, never
    /// written to a log or a file. Only set for a real conversion (never for a refused field).
    pub preview: Option<(String, String)>,
}

impl Outcome {
    fn say(msg: Msg, log: impl Into<String>) -> Self {
        Self { msg: Some(msg), log: log.into(), preview: None }
    }
    fn quiet(log: impl Into<String>) -> Self {
        Self { msg: None, log: log.into(), preview: None }
    }
}

pub const COPY_WAIT_MS: u64 = 1500;
const RESTORE_RETRIES: usize = 3;
const NO_TEXT_LOG: &str = "Clipboard changed but contains no text (image/files?)";
/// 1.5.1: the copy is watched every 5 ms (reading the sequence
/// number costs nothing), then it must stay unchanged for SETTLE_MS (cap SETTLE_MAX_MS) instead
/// of a fixed 100 ms: an application still writing its formats moves the number.
const COPY_POLL_MS: u64 = 5;
const SETTLE_MS: u64 = 15;
const SETTLE_MAX_MS: u64 = 100;
/// After the hotkey and modifiers are released: the key-up reaches the application first (the
/// SendInput events are queued after it; 20 ms margin for a slow application, 50 before 1.5.1).
const AFTER_RELEASE_MS: u64 = 20;
/// 2.0.1: longest wait for a mouse button held at the press.
pub const MOUSE_RELEASE_MS: u64 = 1_000;
pub const CONSOLE_MAX_CHARS: usize = 300;

/// 1.8.3: Latin text all in capitals (2 letters or more, none small), such as "AKUO": typed with
/// Caps Lock on. When F10 turns it into Hebrew, Caps Lock is switched off too (it is on, or the
/// next Hebrew words would come out as Latin capitals again).
pub fn typed_with_caps_lock(text: &str) -> bool {
    let latin: Vec<char> = text.chars().filter(|c| c.is_alphabetic() && !crate::layouts::is_hebrew_letter(*c)).collect();
    latin.len() >= 2 && latin.iter().all(|c| c.is_uppercase())
}

/// The whole text was Latin capitals (no Hebrew letter in it) and the result is Hebrew with no
/// Latin capital left: the same rule for the clipboard and the console paths.
pub fn caps_fixed_to_hebrew(text: &str, out: &str) -> bool {
    typed_with_caps_lock(text) && !contains_hebrew(text) && contains_hebrew(out) && !out.chars().any(|c| c.is_alphabetic() && c.is_uppercase() && !crate::layouts::is_hebrew_letter(c))
}

/// The keyboard language to switch to after a conversion: Hebrew if the result has Hebrew. With
/// only some words converted (1.8.5), the language of the LAST word that changed (the one the user
/// was typing when F10 was pressed).
pub fn language_after(text: &str, out: &str) -> bool {
    let a: Vec<&str> = text.split_whitespace().collect();
    let b: Vec<&str> = out.split_whitespace().collect();
    if a.len() == b.len() {
        if let Some((_, w)) = a.iter().zip(&b).rev().find(|(x, y)| x != y && y.chars().any(char::is_alphabetic)) {
            return contains_hebrew(w);
        }
    }
    contains_hebrew(out)
}

/// The conversion of this run: keyboard layout (F10) or Caps Lock case swap (F9).
fn transform(host: &dyn Host, s: &AppSettings, map: &KeyMap, text: &str) -> String {
    match s.action {
        // 1.8.5: only the wrong words (option, word lists needed); everything when none is found
        Action::Layout if s.f10_only_wrong_words && s.mixed_text_mode == MixedTextMode::ToggleAll => {
            host.wrong_words_only(text, map, s.replace_caps).unwrap_or_else(|| convert_with(map, text, s.mixed_text_mode, s.replace_caps))
        }
        Action::Layout => convert_with(map, text, s.mixed_text_mode, s.replace_caps),
        Action::Case => swap_case(text),
    }
}

pub fn run(host: &mut dyn Host, s: &AppSettings) -> Outcome {
    run_traced(host, s, &mut Trace::default())
}

/// `run`, with the time of each step and what was known noted in `trace` (diagnostic).
pub fn run_traced(host: &mut dyn Host, s: &AppSettings, trace: &mut Trace) -> Outcome {
    trace.mark(Step::Checks, host.now_ms());
    let target = host.initial_target();
    if target == 0 {
        return Outcome::quiet("No active window, nothing done");
    }
    let mut info = host.target_info(target);
    trace.info = Some(info.clone());

    if policy::is_excluded(&info.exe_name, &s.excluded_processes) {
        return Outcome::say(Msg::ExcludedProgram, format!("Excluded program ({}), nothing done", info.exe_name));
    }
    // rules per program (tray menu): they can only restrict; the protections below still apply
    let rule = s.rule_for(&info.exe_name);
    if rule == Some(RuleMode::Disabled) {
        return Outcome::say(Msg::ExcludedProgram, format!("Disabled by a rule for {}, nothing done", info.exe_name));
    }
    let careful;
    let s: &AppSettings = if rule == Some(RuleMode::SelectionOnly) && !s.require_selection {
        careful = AppSettings { require_selection: true, careful_by_rule: true, ..s.clone() };
        &careful
    } else {
        s
    };
    if info.elevated == Some(true) {
        return Outcome::say(Msg::AdminWindow, "Administrator window, nothing done");
    }
    // keyboard layout of the target: refused if not supported (F9 does not depend on it)
    let map = if s.action == Action::Layout {
        match host.key_map(target) {
            Ok(m) => m,
            Err(name) => return Outcome::say(Msg::LayoutUnsupported, format!("Active keyboard layout not supported ({name}), nothing done")),
        }
    } else {
        us_map()
    };
    if s.action == Action::Layout {
        trace.latin = Some(map.latin.name()); // F9 does not use a key map
    }
    if let Some(kind) = policy::console_kind(&info.window_class) {
        return match kind {
            // 1.9.6: the classic console uses the keys followed, like Windows Terminal
            ConsoleKind::Classic if s.terminal_support && s.conhost_support && s.require_selection => {
                careful_refusal(s, "Console and careful mode on: nothing done")
            }
            ConsoleKind::Classic if s.terminal_support && s.conhost_support => {
                trace.mark(Step::Console, host.now_ms());
                run_conhost(host, s, &map, target)
            }
            ConsoleKind::Terminal if s.terminal_support && s.require_selection => {
                careful_refusal(s, "Terminal and careful mode on: nothing done")
            }
            ConsoleKind::Terminal if s.terminal_support => {
                trace.mark(Step::Console, host.now_ms());
                run_terminal(host, s, &map, target)
            }
            _ => Outcome::say(Msg::ConsoleUnsupported, format!("Console window ({}), nothing done", info.window_class)),
        };
    }
    // 2.0.1: F10 pressed while a mouse button is still held (a selection being made with the mouse,
    // seen 4 times on 23-24/11: 3.3 s of keys fighting the mouse, then nothing pasted): the release
    // is awaited (1 s at most), then the field and its selection are read AGAIN, so the selection
    // made with the mouse is the one fixed; still held = nothing done, with a clear bubble. (After
    // the terminals: they never use a selection, and "nothing followed" must stay immediate.)
    match host.wait_mouse_released(MOUSE_RELEASE_MS) {
        MouseWait::NotHeld => {}
        MouseWait::Released => {
            info = host.target_info(target);
            trace.info = Some(info.clone());
            if host.foreground() != target {
                return Outcome::say(Msg::WindowChanged, "Target window changed while the mouse button was held, nothing done");
            }
        }
        MouseWait::StillHeld => return Outcome::say(Msg::MouseHeld, "Mouse button still held 1 s after the press, nothing done"),
    }
    if info.password_field {
        return Outcome::say(Msg::PasswordField, "Password field, nothing done");
    }
    trace.mark(Step::KeysReleased, host.now_ms());
    // 1.9.3: in Chrome, Edge and Electron the hotkey's key-up does nothing (their F10 acts on the
    // key press, eaten by the hotkey): no wait for the finger to leave F10 (125-260 ms seen). Only
    // for a function key alone: a letter held down would be typed by its repeats
    if !host.wait_keys_released(!(policy::hotkey_up_harmless(&info.focus_class) && function_key_alone(s))) {
        return Outcome::say(Msg::KeysHeld, "Keys still held after 1.5 s, nothing done");
    }
    host.sleep(AFTER_RELEASE_MS); // the hotkey key-up reaches the application first
    if host.foreground() != target {
        return Outcome::say(Msg::WindowChanged, "Target window changed, nothing done");
    }
    // 1.8.7: keys released, window checked: an autocompletion suggestion may be taken away
    host.before_copy();

    trace.mark(Step::ClipboardSave, host.now_ms());
    // The user's clipboard is saved COMPLETELY and emptied in the same opening, or nothing is done.
    let mut st = ClipState::default();
    match host.clipboard_save_and_clear() {
        (SaveResult::Complete, seq) => st.seq_clear = seq,
        (SaveResult::Busy, _) => return Outcome::say(Msg::ClipboardBusy, "Clipboard busy, nothing done"),
        (SaveResult::TooBig, _) => return Outcome::say(Msg::ClipboardTooBig, "Clipboard too big to save, nothing done"),
        (SaveResult::ReadError, _) => return Outcome::say(Msg::ClipboardBusy, "Clipboard could not be read completely, nothing done"),
    }

    let outcome = convert_window(host, s, &map, target, &info, &mut st, trace);

    // ALWAYS: put the user's clipboard back, unless they copied something new meanwhile
    let mut log = outcome.log;
    if st.new_copy_seen {
        log.push_str(" | new copy during conversion: kept, nothing restored (previous copy kept in memory for the tray menu)");
        // 1.8.8: a clipboard manager may rewrite the clipboard right after our Ctrl+C: the user's
        // previous copy stays available a few minutes from the tray menu instead of being lost
        host.clipboard_park(&st);
        return Outcome { msg: outcome.msg, log, preview: outcome.preview };
    }
    // a busy clipboard is retried (provenance checked again each time); a failure is SAID (audit B2)
    trace.mark(Step::Restore, host.now_ms());
    let mut restore = host.clipboard_restore(&st);
    for _ in 0..RESTORE_RETRIES {
        if restore != RestoreResult::Failed {
            break;
        }
        host.pause(200);
        restore = host.clipboard_restore(&st);
    }
    let mut msg = outcome.msg;
    match restore {
        RestoreResult::Restored => {}
        RestoreResult::KeptUserCopy => log.push_str(" | clipboard changed by someone else meanwhile: kept"),
        RestoreResult::Failed => {
            log.push_str(" | clipboard restore FAILED (kept in memory for the tray menu)");
            host.clipboard_park(&st);
            msg = Some(Msg::ClipboardNotRestored);
        }
    }
    // the preview is shown only if everything went well (the user's clipboard is back)
    let preview = if msg == Some(Msg::Converted) { outcome.preview } else { None };
    Outcome { msg, log, preview }
}

enum Copy {
    Text(String),
    NoChange,
    NoText,
    Stopped(Outcome),
}

/// Ctrl+C in the target, then waits for a REAL clipboard change.
fn copy_selection(host: &mut dyn Host, target: usize, st: &mut ClipState) -> Copy {
    copy_selection_within(host, target, st, COPY_WAIT_MS, false)
}

/// 1.9.2: the FIRST Ctrl+C when the selection is unknown, in a web page or an Electron app (Chrome,
/// Edge, Claude Code, Teams…): with nothing selected they copy nothing at all, and F10 waited the
/// whole 1.5 s before taking the line (1 to 3 s in a browser, instant in Notepad). A real
/// selection is copied there in a few tens of ms.
pub const COPY_WAIT_UNKNOWN_WEB_MS: u64 = 400;
/// 1.9.8: least wait after Ctrl+C before a late "nothing selected" of UI Automation is believed.
pub const LATE_EMPTY_FLOOR_MS: u64 = 50;

/// `late_hint` (1.9.8, first Ctrl+C with the selection unknown in a web page): while the copy is
/// awaited, a late answer of UI Automation ends the wait at once when nothing is selected (seen on
/// 12-16/11: the 4 slow F10, 430 ms waited for a copy that never comes), or gives a real selection
/// the full wait. Trusting "nothing selected" is what an answer in time already does.
fn copy_selection_within(host: &mut dyn Host, target: usize, st: &mut ClipState, mut wait_ms: u64, mut late_hint: bool) -> Copy {
    if host.foreground() != target {
        return Copy::Stopped(Outcome::say(Msg::WindowChanged, "Target window changed before Ctrl+C"));
    }
    let seq = host.clipboard_seq();
    if !host.send_copy() {
        // part of Ctrl+C may have gone through: what is in the clipboard now is the reference
        note_capture(st, &host.clipboard_capture());
        return Copy::Stopped(Outcome::say(Msg::KeysBlocked, "Ctrl+C not sent"));
    }
    let mut waited = 0;
    loop {
        if host.clipboard_seq() != seq {
            break;
        }
        if late_hint {
            match host.late_selection_empty() {
                // believed only LATE_EMPTY_FLOOR_MS after Ctrl+C: a real selection that
                // UI Automation missed is copied by then (a few tens of ms), and the clipboard is
                // checked again at the top of each round
                Some(true) if waited >= LATE_EMPTY_FLOOR_MS => {
                    host.note("Selection: late answer of UI Automation, nothing selected: copy not awaited");
                    return Copy::NoChange;
                }
                Some(false) => {
                    host.note("Selection: late answer of UI Automation, text selected: full wait");
                    wait_ms = wait_ms.max(COPY_WAIT_MS);
                    late_hint = false;
                }
                _ => {}
            }
        }
        if waited >= wait_ms {
            return Copy::NoChange;
        }
        if host.foreground() != target {
            note_capture(st, &host.clipboard_capture());
            return Copy::Stopped(Outcome::say(Msg::WindowChanged, "Target window changed during Ctrl+C"));
        }
        host.sleep(COPY_POLL_MS);
        waited += COPY_POLL_MS;
    }
    // let the application finish writing all its formats: the sequence number must stay the
    // same for SETTLE_MS (at most SETTLE_MAX_MS); provenance is checked again before publishing
    let mut last = host.clipboard_seq();
    let (mut quiet, mut spent) = (0, 0);
    while quiet < SETTLE_MS && spent < SETTLE_MAX_MS {
        host.sleep(COPY_POLL_MS);
        spent += COPY_POLL_MS;
        let now = host.clipboard_seq();
        if now == last {
            quiet += COPY_POLL_MS;
        } else {
            last = now;
            quiet = 0;
        }
    }
    let cap = host.clipboard_capture();
    if cap.busy {
        note_capture(st, &cap);
        return Copy::Stopped(Outcome::say(Msg::ClipboardBusy, "Clipboard busy when reading the copy"));
    }
    if cap.foreign_owner {
        // written by ANOTHER program (the user copied elsewhere): never converted nor pasted,
        // and left in place (audit A1)
        st.new_copy_seen = true;
        return Copy::Stopped(Outcome::say(Msg::NewCopyKept, "Clipboard written by another program after Ctrl+C: nothing pasted"));
    }
    note_capture(st, &cap);
    if cap.too_big {
        return Copy::Stopped(Outcome::say(Msg::TooLong, "Copied text larger than the reading limit"));
    }
    match cap.text {
        Some(t) if !t.is_empty() => Copy::Text(t),
        _ => Copy::NoText,
    }
}

fn note_capture(st: &mut ClipState, cap: &Capture) {
    st.seq_cap = Some(cap.seq);
    st.owner_cap = Some(cap.owner);
    st.formats_cap = Some(cap.formats.clone());
}

/// 1.8.8: any stop after Shift+Home (or "last word") without a paste collapses that selection,
/// if the window and field are the same and the user is not moving.
fn convert_window(
    host: &mut dyn Host,
    s: &AppSettings,
    map: &KeyMap,
    target: usize,
    info: &TargetInfo,
    st: &mut ClipState,
    trace: &mut Trace,
) -> Outcome {
    let o = convert_window_inner(host, s, map, target, info, st, trace);
    // (`our_selection` is cleared once Ctrl+V is sent: the paste replaced it)
    collapse_ours(host, st, target);
    o
}

/// 1.9.3: the hotkey of this run is the F10 hotkey, a function key (F1-F12) without modifier
/// (only its key is left out of the typing counter, see klf-win input::set_hotkey_vk; F9 waits).
fn function_key_alone(s: &AppSettings) -> bool {
    s.action == Action::Layout && s.hotkey_modifiers == 0 && crate::settings::key_is_function(s.hotkey_key)
}

/// 1.9.7: see the Copy::NoChange case after Shift+Home in convert_window_inner.
fn take_line_above(host: &mut dyn Host, s: &AppSettings, info: &TargetInfo, target: usize, st: &mut ClipState, web: bool) -> Result<(), Outcome> {
    let nothing = || Outcome::say(Msg::NothingToConvert, "No clipboard change after Ctrl+C (no text?)");
    let field = web || policy::paragraph_field(&info.focus_class, &info.exe_name);
    if !field || (s.last_word_only && policy::last_word_field(&info.window_class, &info.focus_class)) {
        return Err(nothing());
    }
    //
    let last = match host.chars_before_caret(1) {
        Ok(t) => t.chars().last(),
        Err(why) => return Err(Outcome::say(Msg::NothingToConvert, format!("No clipboard change after Ctrl+C (no text?); line above not tried: {why}"))),
    };
    match last {
        Some(c) if !c.is_control() && !policy::is_line_break(c) && c != '\u{FFFC}' => {}
        _ => return Err(Outcome::say(Msg::NothingToConvert, "No clipboard change after Ctrl+C (no text?); line above not tried: line start")),
    }
    if let Some((msg, why)) = change_reason(host, target) {
        return Err(Outcome::say(msg, format!("Target window or field changed ({why}), stopped")));
    }
    host.note("Line above: Shift+Up sent (caret at the start of a wrapped line)");
    if !host.send_extend_up() {
        return Err(Outcome::say(Msg::KeysBlocked, "Shift+Up not sent, stopped"));
    }
    st.our_selection = true;
    match copy_selection_within(host, target, st, if web { COPY_WAIT_UNKNOWN_WEB_MS } else { COPY_WAIT_MS }, false) {
        Copy::Text(t) if !policy::contains_line_break(&t) => {
            st.captured = Some(t);
            Ok(())
        }
        Copy::Text(_) => {
            collapse_ours(host, st, target);
            Err(Outcome::say(Msg::SelectText, "Caret at a line start: the line above holds a line break, nothing pasted"))
        }
        Copy::Stopped(o) => {
            collapse_ours(host, st, target);
            Err(o)
        }
        Copy::NoChange | Copy::NoText => {
            collapse_ours(host, st, target);
            Err(nothing())
        }
    }
}

/// 1.9.7: the refusal of the careful mode says where it comes from (the settings, a rule for the
/// program, or a press kept during the previous conversion), so that it can be turned off.
fn careful_refusal(s: &AppSettings, log: &str) -> Outcome {
    // a press kept during the previous conversion (the user pressed again because the first one
    // was slow or did nothing): ignored without a bubble, never "select the text" (16/11)
    if s.delayed_press {
        return Outcome::quiet(format!("{log} (press kept during the previous conversion: ignored)"));
    }
    let (msg, why) = if s.careful_by_rule {
        (Msg::CarefulRule, "rule for this program")
    } else {
        (Msg::CarefulMode, "careful mode of the settings")
    };
    Outcome::say(msg, format!("{log} ({why})"))
}

/// 1.9.3: which check stopped the conversion (the journal said only "window or field changed");
/// 1.9.4: with the message to show (a click or key is not "window changed").
fn change_reason(host: &dyn Host, target: usize) -> Option<(Msg, &'static str)> {
    if host.foreground() != target {
        Some((Msg::WindowChanged, "other window"))
    } else if !host.focus_unchanged() {
        Some((Msg::WindowChanged, "other field"))
    } else if host.user_moving() {
        Some((Msg::UserMoved, "click, Tab, Enter or arrow"))
    } else {
        None
    }
}

fn convert_window_inner(
    host: &mut dyn Host,
    s: &AppSettings,
    map: &KeyMap,
    target: usize,
    info: &TargetInfo,
    st: &mut ClipState,
    trace: &mut Trace,
) -> Outcome {
    let selection = info.selection.unwrap_or(Selection::Unknown);
    // "last word": the word to convert (the raw copy stays in st.captured)
    let mut to_convert: Option<String> = None;
    // 1.9.2: code editors with a terminal panel (VS Code, Cursor…): Ctrl+C with nothing selected in
    // their terminal stops the running program, and in their editor it copies the whole line
    // (refused anyway): Ctrl+C only on a selection seen by Windows
    if selection != Selection::NonEmpty && policy::has_terminal_panel(&info.exe_name) {
        return Outcome::say(Msg::SelectText, "Code editor with a terminal: select the text first (Ctrl+C could stop a program), nothing sent");
    }
    let web = policy::copies_nothing_without_selection(&info.focus_class);

    if selection != Selection::Empty {
        trace.mark(Step::Copy, host.now_ms());
        let wait = if selection == Selection::Unknown && web { COPY_WAIT_UNKNOWN_WEB_MS } else { COPY_WAIT_MS };
        match copy_selection_within(host, target, st, wait, selection == Selection::Unknown && web) {
            Copy::Text(t) => {
                let suspect = policy::line_copy_suspect(&t, selection, &info.focus_class);
                st.captured = Some(t);
                st.user_selected = true;
                if suspect {
                    // VS Code / Excel copied the whole line, cell or range: pasting would
                    // duplicate it, or replace Excel formulas by text
                    return Outcome::say(Msg::SelectText, "Whole line/cell/range copied, nothing pasted");
                }
            }
            Copy::NoText => return Outcome::say(Msg::NothingToConvert, NO_TEXT_LOG),
            Copy::Stopped(o) => return o,
            // 1.8.8: a selection is known but the application did not copy it: Shift+Home would
            // EXTEND the user's selection and paste another text than the one chosen
            Copy::NoChange if selection == Selection::NonEmpty || (selection == Selection::Unknown && web && host.late_selection_empty() == Some(false)) => {
                return Outcome::say(Msg::NothingToConvert, "Selection seen but no copy after Ctrl+C, nothing done")
            }
            Copy::NoChange => {}
        }
    }

    if st.captured.is_none() && s.require_selection {
        // careful mode: never the "caret -> start of the line" fallback
        return careful_refusal(s, "Nothing selected and careful mode on: nothing done");
    }
    if st.captured.is_none() {
        // nothing selected (or the application refuses copying): caret -> start of the line
        if let Some((msg, why)) = change_reason(host, target) {
            return Outcome::say(msg, format!("Target window or field changed ({why}), stopped"));
        }
        // 1.9.2: a copy that came after the wait (a real selection copied slowly) must not meet our
        // Shift+Home: the clipboard moved since we emptied it = stopped, nothing done
        if selection == Selection::Unknown && host.clipboard_seq() != st.seq_clear {
            return Outcome::say(Msg::NothingToConvert, "The clipboard changed after the wait for the copy (late copy?), nothing done");
        }
        trace.mark(Step::LineStart, host.now_ms());
        if !host.send_select_to_line_start() {
            return Outcome::say(Msg::KeysBlocked, "Shift+Home not sent, stopped");
        }
        // 1.9.2: in a web page, Shift+Home that selects nothing (caret at the start, empty field) is
        // not waited for 1.5 s either: at worst nothing is done
        match copy_selection_within(host, target, st, if web { COPY_WAIT_UNKNOWN_WEB_MS } else { COPY_WAIT_MS }, false) {
            Copy::Text(t) => {
                // something was selected by Shift+Home (an empty line or the caret at its start
                // selects nothing: then no Right arrow is ever sent)
                st.our_selection = true;
                let multi = policy::contains_line_break(&t);
                st.captured = Some(t);
                if multi {
                    return Outcome::say(Msg::SelectText, "Shift+Home copied several lines, nothing pasted");
                }
                // 1.8.5: in a field that wraps a long line (chat boxes, Electron, browsers), Shift+Home
                // stops at the start of the DISPLAYED line: the selection grows one displayed line
                // at a time while it stays in the same real line (no line break) and still grows
                if !(s.last_word_only && policy::last_word_field(&info.window_class, &info.focus_class)) && policy::paragraph_field(&info.focus_class, &info.exe_name) {
                    if let Err(o) = extend_to_paragraph(host, target, st, s) {
                        return o;
                    }
                }
            }
            Copy::NoChange => {
                // 1.9.7: Shift+Home took nothing. In a field that wraps lines (Chrome, Electron,
                // chat boxes) the caret may be at the start of a DISPLAYED line, in the middle of a
                // paragraph (seen on 15/11: four F10 that did nothing). Only when the screen reader
                // shows a character right before the caret that is not a line break: one Shift+Up
                // (+ Home), copied again; a line break in it = refused and collapsed. Never in a
                // single-line box (the address bar of a browser: Shift+Up would pick a suggestion,
                // and nothing is before its caret anyway).
                if let Err(o) = take_line_above(host, s, info, target, st, web) {
                    return o;
                }
            }
            Copy::NoText => return Outcome::say(Msg::NothingToConvert, NO_TEXT_LOG),
            Copy::Stopped(o) => return o,
        }
        // 1.4.1 trial: only the last word of that line, in the known text fields
        if s.last_word_only && s.action == Action::Layout && policy::last_word_field(&info.window_class, &info.focus_class) {
            match select_last_word(host, target, st, trace) {
                Ok(word) => to_convert = Some(word),
                Err(o) => return o,
            }
        }
    }

    let captured = st.captured.clone();
    let text = match to_convert.as_deref().or(captured.as_deref()) {
        Some(t) => t,
        None => return Outcome::say(Msg::NothingToConvert, "No text captured"),
    };
    host.remember_caret(); // after the last Ctrl+C (Shift+Home moves the caret on purpose)
    trace.mark(Step::Convert, host.now_ms());
    let n = text.chars().count();
    trace.chars = Some(n);
    if s.max_character_limit > 0 && n as i64 > s.max_character_limit {
        return Outcome::say(Msg::TooLong, format!("Text exceeds limit ({n} > {})", s.max_character_limit));
    }
    let out = transform(&*host, s, map, text);
    if out == text {
        return Outcome::say(Msg::NothingToConvert, "Text unchanged");
    }
    let to_hebrew = language_after(text, &out);
    st.converted = Some(out.clone());

    trace.mark(Step::Publish, host.now_ms());
    match host.clipboard_publish(&out, st) {
        PublishResult::Done(seq) => st.seq_set = Some(seq),
        PublishResult::NewCopy => {
            st.new_copy_seen = true;
            return Outcome::say(Msg::NewCopyKept, "New copy in the clipboard before publishing: NOT pasted");
        }
        PublishResult::Failed => return Outcome::say(Msg::PasteFailed, "Converted text could not be put in the clipboard, NOT pasted"),
        PublishResult::FailedAfterEmpty => {
            return Outcome::say(Msg::PasteFailed, "Converted text only partly put in the clipboard, NOT pasted")
        }
    }
    trace.mark(Step::Verify, host.now_ms());
    host.sleep(10);
    if let Some((msg, why)) = change_reason(host, target) {
        return Outcome::say(msg, format!("Target window or field changed ({why}), NOT pasted"));
    }
    match host.clipboard_still_ours(st) {
        StillOurs::Yes => {}
        StillOurs::No => {
            // the user copied something between our publish and Ctrl+V (audit A2): keep it
            st.new_copy_seen = true;
            return Outcome::say(Msg::NewCopyKept, "New copy in the clipboard before Ctrl+V: NOT pasted");
        }
        // only busy: nothing pasted, the user's clipboard is put back (with retries)
        StillOurs::Busy => return Outcome::say(Msg::ClipboardBusy, "Clipboard busy right before Ctrl+V: NOT pasted"),
    }
    // only once the paste is going ahead (audit 1.3.2 R6), and posted BEFORE Ctrl+V so that the
    // order is certain (Word tags the text with the new language); if Ctrl+V cannot be sent,
    // the previous language is put back at once (audit 1.3.3 F4).
    trace.mark(Step::Paste, host.now_ms());
    let switch = s.switch_language_after_convert && s.action == Action::Layout;
    if switch {
        host.switch_language(target, to_hebrew);
    }
    if !host.send_paste() {
        if switch {
            host.restore_language(target);
        }
        return Outcome::say(Msg::KeysBlocked, "Ctrl+V not sent, NOT pasted");
    }
    st.our_selection = false; // replaced by the paste: never collapsed afterwards
    if s.play_sound {
        host.fixed_sound(); // 2.0.0: at the paste, not 1 s later (after the wait below)
    }
    if s.action == Action::Layout {
        host.pasted(text, &out, false);
    }
    // 1.8.6: a text the user had selected is selected again after the fix, once the paste is
    // done (after the wait below): short, one line, left to right only (Shift+Left goes the other
    // way in Hebrew text), same window and field
    let reselect = st.user_selected && s.action == Action::Layout && out.chars().count() <= 100 && !out.chars().any(char::is_control) && crate::replace::simple_text(&out) && !contains_hebrew(&out) && !out.chars().any(|c| ('\u{0590}'..='\u{08FF}').contains(&c));
    if s.turn_off_caps_lock && (s.action == Action::Case || (s.action == Action::Layout && caps_fixed_to_hebrew(text, &out))) {
        host.caps_lock_off();
    }
    trace.mark(Step::WaitBeforeRestore, host.now_ms());
    host.pause(s.paste_delay_ms.max(0) as u64); // a slow PC must have read the clipboard before restore
    if reselect && host.foreground() == target && host.focus_unchanged() && !host.user_moving() {
        host.send_select_back(out.chars().count());
    }
    Outcome { preview: Some((text.to_string(), out)), ..Outcome::say(Msg::Converted, format!("Ctrl+V sent with {n} converted characters")) }
}

/// "Only the last word" (1.4.1 trial): the line copied with Shift+Home gives the last
/// word; Right + Shift+Left x n select it; a second copy MUST give exactly that piece (quotes
/// normalised), otherwise nothing is pasted. Any doubt = refusal, the clipboard is put back.
/// Returns the text to convert (quotes normalised). `st.captured` always keeps the RAW text of
/// the last copy: the clipboard checks compare it with what is really there.
/// 1.8.5: at most this many displayed lines are added (a paragraph longer than that: its end only).
const PARAGRAPH_LINES: usize = 30;
/// ...and at most this long (ms) in all.
const PARAGRAPH_MS: u64 = 1_500;
/// 2.0.1: wait for each copy of the extension (a field copies in a few ms; 1.5 s each, twice, made
/// the 3.3 s of 23/11 when a mouse button held kept the copy from coming).
pub const PARAGRAPH_COPY_WAIT_MS: u64 = 600;

fn extend_to_paragraph(host: &mut dyn Host, target: usize, st: &mut ClipState, s: &AppSettings) -> Result<(), Outcome> {
    let limit = if s.max_character_limit > 0 { s.max_character_limit as usize } else { 5_000 };
    let activity = host.user_activity();
    let started = host.now_ms();
    // one displayed line back, then the selection must be exactly `before` again (the caret may
    // land elsewhere: right-to-left lines, indents, "smart Home"); otherwise nothing is pasted
    let step_back = |host: &mut dyn Host, st: &mut ClipState, before: String| -> Result<(), Outcome> {
        // 2.0.1: the user is moving (a mouse button held, a click, a key): no key of ours against
        // theirs; stopped with the reason, not "could not be put back"
        if let Some(stop) = moved_during_extension(host, target, activity) {
            collapse_ours(host, st, target);
            return Err(stop);
        }
        if !host.send_shrink_down() {
            collapse_ours(host, st, target);
            return Err(Outcome::say(Msg::KeysBlocked, "Shift+Down not sent, stopped"));
        }
        match copy_selection(host, target, st) {
            Copy::Text(t) if t == before => {
                st.captured = Some(t);
                Ok(())
            }
            Copy::Stopped(o) => {
                collapse_ours(host, st, target);
                Err(o)
            }
            _ => {
                collapse_ours(host, st, target);
                Err(Outcome::say(Msg::SelectText, "Paragraph: the selection could not be put back exactly, nothing pasted"))
            }
        }
    };
    for _ in 0..PARAGRAPH_LINES {
        let before = st.captured.clone().unwrap_or_default();
        // a key typed or a click, a move, too long: stop where we are (the text selected now is `before`)
        if let Some(stop) = moved_during_extension(host, target, activity) {
            collapse_ours(host, st, target);
            return Err(stop);
        }
        if host.now_ms().saturating_sub(started) > PARAGRAPH_MS {
            return Ok(());
        }
        if !host.send_extend_up() {
            return Ok(()); // not supported: the displayed line only, as before
        }
        let copy = copy_selection_within(host, target, st, PARAGRAPH_COPY_WAIT_MS, false);
        // 2.0.1: checked again after EACH copy (it is where a button pressed meanwhile is seen)
        if let Some(stop) = moved_during_extension(host, target, activity) {
            collapse_ours(host, st, target);
            return Err(stop);
        }
        let late = host.now_ms().saturating_sub(started) > PARAGRAPH_MS;
        match copy {
            // 2.0.1: too long already: a selection that grew properly is kept as it is (no more
            // lines); anything else goes one step back below
            Copy::Text(t) if late && !policy::contains_line_break(&t) && t.ends_with(&before) && t.chars().count() >= before.chars().count() && t.chars().count() <= limit => {
                st.captured = Some(t);
                return Ok(());
            }
            Copy::Text(t) if policy::contains_line_break(&t) => return step_back(host, st, before),
            Copy::Text(t) if t == before => {
                st.captured = Some(t); // start of the field: complete
                return Ok(());
            }
            Copy::Text(t) if t.chars().count() > limit || !t.ends_with(&before) || t.chars().count() < before.chars().count() => {
                // too long, or it did not grow backwards from the same end: one step back
                return step_back(host, st, before);
            }
            Copy::Text(t) => st.captured = Some(t),
            // the copy failed after the selection moved: back one step and checked
            Copy::NoChange | Copy::NoText => return step_back(host, st, before),
            Copy::Stopped(o) => {
                collapse_ours(host, st, target);
                return Err(o);
            }
        }
    }
    Ok(())
}

/// 2.0.1: why the paragraph extension must stop now (window, field, click, key, mouse button held).
fn moved_during_extension(host: &dyn Host, target: usize, activity: Option<(u32, u32)>) -> Option<Outcome> {
    let why = change_reason(host, target).or_else(|| (host.user_activity() != activity).then_some((Msg::UserMoved, "key typed or click")));
    why.map(|(msg, why)| Outcome::say(msg, format!("Target window or field changed ({why}), stopped")))
}

fn select_last_word(host: &mut dyn Host, target: usize, st: &mut ClipState, trace: &mut Trace) -> Result<String, Outcome> {
    use crate::words::{last_word, normalize_quotes, WordRefusal};
    let line = st.captured.clone().unwrap_or_default();
    let w = match last_word(&line) {
        Ok(w) => w,
        Err(WordRefusal::NoWord) => return Err(Outcome::say(Msg::NothingToConvert, "Last word: nothing before the caret")),
        Err(r) => return Err(Outcome::say(Msg::SelectText, format!("Last word: {r:?}, select the text"))),
    };
    if host.modifiers_down() {
        return Err(Outcome::say(Msg::KeysHeld, "Last word: Shift/Ctrl/Alt held, nothing done"));
    }
    if let Some((msg, why)) = change_reason(host, target) {
        return Err(Outcome::say(msg, format!("Last word: window or field changed ({why}), stopped")));
    }
    trace.mark(Step::LineStart, host.now_ms());
    host.sleep(30); // the application finishes the copy before the keys
    if !host.send_select_last(w.count) {
        return Err(Outcome::say(Msg::KeysBlocked, "Last word: keys not sent, stopped"));
    }
    trace.mark(Step::Copy, host.now_ms());
    match copy_selection(host, target, st) {
        Copy::Text(t) if normalize_quotes(&t) == normalize_quotes(&w.piece) => {
            let word = normalize_quotes(&t);
            st.captured = Some(t);
            Ok(word)
        }
        // a selection other than the word (right-to-left paragraph, visual caret, suggestion
        // list...): never pasted; the clipboard holds that piece, `captured` says so, so that
        // the user's clipboard is put back
        Copy::Text(t) => {
            st.captured = Some(t);
            Err(Outcome::say(Msg::SelectText, "Last word: the selection is not the expected word (right-to-left text?), nothing pasted"))
        }
        Copy::NoChange | Copy::NoText => Err(Outcome::say(Msg::SelectText, "Last word: no copy of the word, nothing pasted")),
        Copy::Stopped(o) => Err(o),
    }
}

// ---------------------------------------------------------------------------------------------
// 1.9.5: Windows Terminal (terminal.rs): the keys followed since the last reset, checked on the
// screen, replaced by Backspaces + the converted text in ONE SendInput. Never Ctrl+C, never the
// clipboard, never Enter or a control character. The typed text is wiped from memory after use.

/// Polls the screen (every 30 ms, 300 ms at most) until `text` is just before the cursor.
/// A slow first answer of the screen reader (Windows Terminal not asked yet) is waited for; any
/// other refusal stops at once. Never a replacement without a matching reading.
fn terminal_shows(host: &mut dyn Host, text: &str) -> Result<(), &'static str> {
    let n = text.chars().count();
    let mut why = "not shown";
    // about 1 s at most in all, whatever the time of each reading
    let end = host.now_ms() + 1_000;
    for i in 0..40 {
        if i > 0 {
            if host.now_ms() >= end {
                break;
            }
            host.sleep(30);
        }
        match host.terminal_before_caret(n) {
            Ok(screen) => {
                let ok = crate::terminal::shown(&screen, text);
                crate::terminal::wipe_string(screen);
                if ok {
                    return Ok(());
                }
                why = "not shown";
            }
            Err(w @ ("no answer in time" | "superseded")) => why = w,
            Err(w) => return Err(w),
        }
    }
    Err(why)
}

/// The window, the field, the run and the keys did not move (None) or why it stops.
fn terminal_still(host: &mut dyn Host, target: usize, generation: u64) -> Option<Outcome> {
    if let Some((msg, why)) = change_reason(host, target) {
        return Some(Outcome::say(msg, format!("Terminal: window or field changed ({why}), nothing done")));
    }
    if host.terminal_generation() != generation {
        return Some(Outcome::say(Msg::UserMoved, "Terminal: a key was typed meanwhile, nothing done"));
    }
    if host.modifiers_down() {
        return Some(Outcome::say(Msg::KeysHeld, "Terminal: Shift/Ctrl/Alt held, nothing done"));
    }
    None
}

fn run_terminal(host: &mut dyn Host, s: &AppSettings, map: &KeyMap, target: usize) -> Outcome {
    // 2.0.1: nothing followed is said AT ONCE, with the bubble that explains it (17 presses in a row
    // on 24/11, each waiting 150-280 ms for the finger to leave F10 before saying nothing); a key
    // typed after this reading changes the generation, checked again before any key is sent
    let Some((typed, generation)) = host.terminal_typed() else {
        return Outcome::say(Msg::TerminalRetype, "Terminal: nothing followed (Enter, Tab, arrow, click, special key or idle), nothing done");
    };
    if !host.wait_keys_released(true) {
        crate::terminal::wipe_string(typed);
        return Outcome::say(Msg::KeysHeld, "Keys still held after 1.5 s, nothing done");
    }
    host.sleep(20);
    if host.foreground() != target {
        crate::terminal::wipe_string(typed);
        return Outcome::say(Msg::WindowChanged, "Target window changed, nothing done");
    }
    let o = terminal_inner(host, s, map, target, &typed, generation);
    crate::terminal::wipe_string(typed);
    o
}

fn terminal_inner(host: &mut dyn Host, s: &AppSettings, map: &KeyMap, target: usize, typed: &str, generation: u64) -> Outcome {
    let n = match crate::terminal::check_text(typed) {
        Ok(n) => n,
        Err(r) => return Outcome::say(Msg::TerminalRetype, format!("Terminal: typed text refused ({r:?}), nothing done")),
    };
    if let Err(why) = terminal_shows(host, typed) {
        // (never the number of characters: it would tell the length of a password)
        return Outcome::say(Msg::TerminalNotShown, format!("Terminal: the typed text is not seen before the cursor ({why}), nothing done"));
    }
    let out = transform(&*host, s, map, typed);
    let o = terminal_send(host, s, target, typed, generation, n, &out);
    crate::terminal::wipe_string(out);
    o
}

fn terminal_send(host: &mut dyn Host, s: &AppSettings, target: usize, typed: &str, generation: u64, n: usize, out: &str) -> Outcome {
    if out == typed {
        return Outcome::say(Msg::NothingToConvert, "Terminal: text unchanged");
    }
    if let Err(r) = crate::terminal::check_text(out) {
        return Outcome::say(Msg::NothingToConvert, format!("Terminal: converted text refused ({r:?}), nothing done"));
    }
    // last checks, right before the keys: same window and field, no key or click of the user,
    // the same run, and the text still there; window, run and keys checked AGAIN
    // after the reading of the screen, which can take 150 ms
    if let Some(o) = terminal_still(host, target, generation) {
        return o;
    }
    match host.terminal_before_caret(n) {
        Ok(screen) => {
            let ok = crate::terminal::shown(&screen, typed);
            crate::terminal::wipe_string(screen);
            if !ok {
                return Outcome::say(Msg::TerminalNotShown, "Terminal: the text changed on the screen, nothing done");
            }
        }
        Err(why) => return Outcome::say(Msg::TerminalNotShown, format!("Terminal: screen not read again ({why}), nothing done")),
    }
    if let Some(o) = terminal_still(host, target, generation) {
        return o;
    }
    // ONE SendInput: n Backspaces, then the converted text (printable characters only)
    if !host.send_replace(n, out) {
        host.terminal_forget(); // perhaps partly sent: what is on the screen is not known
        return Outcome::say(Msg::KeysBlocked, "Terminal: keys not sent");
    }
    if s.switch_language_after_convert && s.action == Action::Layout {
        host.switch_language(target, contains_hebrew(out));
    }
    // confirmed on the screen: a second F10 toggles it back; otherwise forgotten
    let confirmed = terminal_shows(host, out).is_ok();
    if s.play_sound && confirmed {
        host.fixed_sound(); // 2.0.0: only a replacement seen on the screen
    }
    // (adopted only if the user typed nothing since: our own keys never change the run)
    if confirmed && host.terminal_generation() == generation {
        host.terminal_adopt(out);
    } else {
        host.terminal_forget();
    }
    let m = out.chars().count();
    Outcome::say(Msg::Converted, format!("Terminal: {n} characters replaced by {m}{}", if confirmed { "" } else { " (not confirmed on the screen)" }))
}

// ---------------------------------------------------------------------------------------------
// 1.9.6: classic console (conhost) — the same keys followed as in Windows Terminal, checked in
// the console screen buffer (console API: more direct than UI Automation for conhost), replaced by
// Backspaces + the converted text in ONE SendInput. Replaces the old "experimental console" mode
// (which read the whole line with Home/End). Never Ctrl+C, never the clipboard.

/// ENABLE_LINE_INPUT and ENABLE_ECHO_INPUT of the console input mode.
const LINE_INPUT: u32 = 0x2;
const ECHO_INPUT: u32 = 0x4;

/// The `n` + 8 characters just before the cursor (wrapping back over the previous lines), and the
/// rest of the cursor's line after it; None if the buffer cannot be read.
fn conhost_around(host: &mut dyn Host, n: usize) -> Option<(String, String)> {
    let (x, y, w) = host.console_cursor()?;
    if w <= 0 || x < 0 || y < 0 || x >= w {
        return None;
    }
    let at = y as i64 * w as i64 + x as i64;
    let start = (at - n as i64 - 8).max(0);
    let before = if at > start { host.console_read((start % w as i64) as i32, (start / w as i64) as i32, (at - start) as usize)? } else { String::new() };
    // (a failed reading is a refusal, never "nothing after the cursor")
    let after = host.console_read(x, y, (w - x) as usize)?;
    Some((before, after))
}

fn run_conhost(host: &mut dyn Host, s: &AppSettings, map: &KeyMap, target: usize) -> Outcome {
    // 2.0.1: nothing followed is said AT ONCE, with the bubble that explains it (17 presses in a row
    // on 24/11, each waiting 150-280 ms for the finger to leave F10 before saying nothing); a key
    // typed after this reading changes the generation, checked again before any key is sent
    let Some((typed, generation)) = host.terminal_typed() else {
        return Outcome::say(Msg::TerminalRetype, "Console: nothing followed (Enter, Tab, arrow, click, special key or idle), nothing done");
    };
    if !host.wait_keys_released(true) {
        crate::terminal::wipe_string(typed);
        return Outcome::say(Msg::KeysHeld, "Keys still held after 1.5 s, nothing done");
    }
    host.sleep(20);
    if host.foreground() != target {
        crate::terminal::wipe_string(typed);
        return Outcome::say(Msg::WindowChanged, "Target window changed, nothing done");
    }
    let o = conhost_inner(host, s, map, target, &typed, generation);
    crate::terminal::wipe_string(typed);
    o
}

fn conhost_inner(host: &mut dyn Host, s: &AppSettings, map: &KeyMap, target: usize, typed: &str, generation: u64) -> Outcome {
    let n = match crate::terminal::check_text(typed) {
        Ok(n) => n,
        Err(r) => return Outcome::say(Msg::TerminalRetype, format!("Console: typed text refused ({r:?}), nothing done")),
    };
    let out = transform(&*host, s, map, typed);
    if out == typed {
        // 1.9.9 (audit 17/11): wiped on this exit too, like on every other one
        crate::terminal::wipe_string(out);
        return Outcome::say(Msg::NothingToConvert, "Console: text unchanged");
    }
    if let Err(r) = crate::terminal::check_text(&out) {
        crate::terminal::wipe_string(out);
        return Outcome::say(Msg::NothingToConvert, format!("Console: converted text refused ({r:?}), nothing done"));
    }
    // attached only for the reading and the keys, detached during the wait
    if !host.console_attach(target) {
        crate::terminal::wipe_string(out);
        return Outcome::say(Msg::ConsoleBusy, "Console: could not attach (or not this window), nothing done");
    }
    let sent = conhost_check_and_send(host, s, target, typed, generation, n, &out);
    host.console_detach();
    let o = match sent {
        Err(o) => o,
        Ok(after) => conhost_confirm(host, s, target, typed, generation, n, &out, after),
    };
    crate::terminal::wipe_string(out);
    o
}

/// Checks the console, then sends the keys; Ok(rest of the line after the cursor) when sent.
fn conhost_check_and_send(host: &mut dyn Host, s: &AppSettings, target: usize, typed: &str, generation: u64, n: usize, out: &str) -> Result<String, Outcome> {
    if host.console_selection_active() {
        return Err(Outcome::say(Msg::ConsoleBusy, "Console in selection mode, nothing done"));
    }
    // a line read without echo (password prompt): never
    let mode = match host.console_input_mode() {
        Some(m) if m & LINE_INPUT != 0 && m & ECHO_INPUT == 0 => {
            return Err(Outcome::say(Msg::TerminalNotShown, "Console: input without echo (password?), nothing done"))
        }
        Some(m) => m,
        None => return Err(Outcome::say(Msg::ConsoleBusy, "Console: input mode unknown, nothing done")),
    };
    // the Hebrew text must be shown as Hebrew (a raster font shows "?"), avis Fable
    if contains_hebrew(out) && host.console_truetype() != Some(true) {
        return Err(Outcome::say(Msg::ConsoleBusy, "Console: font without Hebrew (not TrueType), nothing done"));
    }
    let Some((before, after)) = conhost_around(host, n) else {
        return Err(Outcome::say(Msg::ConsoleBusy, "Console: screen buffer not read, nothing done"));
    };
    let ok = crate::terminal::shown(&before, typed);
    crate::terminal::wipe_string(before);
    if !ok {
        crate::terminal::wipe_string(after);
        return Err(Outcome::say(Msg::TerminalNotShown, "Console: the typed text is not seen before the cursor, nothing done"));
    }
    // text after the cursor in a line read by the console: typing would overwrite it
    if mode & LINE_INPUT != 0 && !after.trim_end().is_empty() {
        crate::terminal::wipe_string(after);
        return Err(Outcome::say(Msg::TerminalNotShown, "Console: text after the cursor, nothing done"));
    }
    if let Some(o) = terminal_still(host, target, generation) {
        crate::terminal::wipe_string(after);
        return Err(o);
    }
    // ONE SendInput: n Backspaces, then the converted text (printable characters only)
    if !host.send_replace(n, out) {
        host.terminal_forget();
        crate::terminal::wipe_string(after);
        return Err(Outcome::say(Msg::KeysBlocked, "Console: keys not sent"));
    }
    if s.switch_language_after_convert && s.action == Action::Layout {
        host.switch_language(target, contains_hebrew(out));
    }
    Ok(after)
}

/// Reads the console again (attached again, 1 s at most): the converted text before the cursor
/// and the same rest of the line after it; adopted for a second F10 only then.
#[allow(clippy::too_many_arguments)]
fn conhost_confirm(host: &mut dyn Host, s: &AppSettings, target: usize, typed: &str, generation: u64, n: usize, out: &str, after: String) -> Outcome {
    let m = out.chars().count();
    let mut confirmed = false;
    // 5 readings at most (each one attaches to the console again)
    for wait in [30, 60, 120, 250, 500] {
        host.sleep(wait);
        if host.foreground() != target || !host.console_attach(target) {
            break;
        }
        let seen = conhost_around(host, m);
        host.console_detach();
        if let Some((b, a)) = seen {
            confirmed = crate::terminal::shown(&b, out) && a.trim_end() == after.trim_end();
            crate::terminal::wipe_string(b);
            crate::terminal::wipe_string(a);
            if confirmed {
                break;
            }
        }
    }
    crate::terminal::wipe_string(after);
    if s.play_sound && confirmed {
        host.fixed_sound(); // 2.0.0: as soon as the replacement is seen (the loop stops there); never unconfirmed
    }
    if confirmed && host.terminal_generation() == generation {
        host.terminal_adopt(out);
    } else {
        host.terminal_forget();
    }
    if s.turn_off_caps_lock && (s.action == Action::Case || (s.action == Action::Layout && caps_fixed_to_hebrew(typed, out))) {
        host.caps_lock_off();
    }
    Outcome::say(Msg::Converted, format!("Console: {n} characters replaced by {m}{}", if confirmed { "" } else { " (not confirmed on the screen)" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// Simulated clipboard content: a text and/or a non-text item (image, files...).
    #[derive(Debug, Clone, Default, PartialEq)]
    struct Clip {
        text: Option<String>,
        image: bool,
    }

    /// Owners of the simulated clipboard: our hidden window, the target application, another program.
    const US: usize = 1;
    const APP: usize = 2;
    const OTHER: usize = 3;

    /// CF_UNICODETEXT for a text, CF_DIB for an image.
    fn formats_of(c: &Clip) -> Vec<u32> {
        let mut v = Vec::new();
        if c.text.is_some() {
            v.push(13);
        }
        if c.image {
            v.push(8);
        }
        v
    }

    fn text(t: &str) -> Clip {
        Clip { text: Some(t.into()), image: false }
    }

    /// A simulated Windows: a text field with an optional selection, a clipboard with a sequence
    /// number and an owner, a foreground window, and a user who may copy at any moment.
    struct Mock {
        /// 1.8.5: what wrong_words_only returns
        smart: Option<String>,
        /// 1.8.5: displayed lines ABOVE the caret line in the same paragraph (nearest first), then
        /// whether a real line break comes before them; `up` = how many were added
        above: Vec<String>,
        break_above: bool,
        up: Cell<usize>,
        fg: Cell<usize>,
        /// window in the foreground at the hotkey (0 = same as `fg`), audit A03
        start_fg: usize,
        info: TargetInfo,
        keys_ok: bool,
        hotkey_waited: Cell<Option<bool>>,
        save: SaveResult,
        clip: RefCell<Clip>,
        seq: Cell<u32>,
        owner: Cell<usize>,
        saved: Option<Clip>,
        /// what Ctrl+C copies (None = application copies nothing)
        selected: RefCell<Option<String>>,
        /// the application copies an image (no text) for Ctrl+C
        copy_image: bool,
        /// what Shift+Home selects
        line: Option<String>,
        copy_ok: bool,
        paste_ok: bool,
        set_ok: bool,
        /// injections (audit 1.3.1): publish fails after emptying, restore always fails,
        /// the user moves the console cursor while the line is read
        audit_partial_publish: bool,
        audit_restore_failure: bool,
        /// the clipboard is busy for the first N restore attempts
        restore_busy: Cell<u32>,
        /// the clipboard cannot be opened right before Ctrl+V
        still_busy: bool,
        /// injections (audit 1.3.2): a restore that writes the image then fails; another
        /// program copying between our publish and the sequence read
        audit_partial_rich_restore: Cell<bool>,
        audit_copy_before_seq: bool,
        pasted: RefCell<Option<String>>,
        restored: Cell<bool>,
        /// at the first sleep after this event, the user copies this (in another program)
        user_copy: Option<(&'static str, Clip)>,
        /// at the first sleep after this event, Office/Win+V renders a delayed format:
        /// the sequence number moves, the content does not
        seq_bump_after: Option<&'static str>,
        switch_window_after_sleeps: Cell<i32>,
        focus_moved: Cell<bool>,
        moving: Cell<bool>,
        /// 2.0.1: a mouse button is held at the press; Some(true) = released within the wait
        mouse_held: Option<bool>,
        /// 2.0.1: the user presses a mouse button right after this many Shift+Up of the extension
        mouse_down_after_extend: Option<usize>,
        events: RefCell<Vec<String>>,
        // console
        c_procs: Vec<String>,
        c_mode: u32,
        c_line: String,
        c_prompt: i32,
        c_cursor: Cell<(i32, i32, i32)>,
        c_selection: bool,
        /// 1.9.6: the console line as shown (column 0 = start), changed by send_replace
        c_screen: RefCell<String>,
        c_truetype: bool,
        c_read_fails_after: Cell<Option<i32>>,
        /// 1.9.7: what the screen reader shows just before the caret
        before_caret: RefCell<Option<String>>,
        /// 1.9.8: late answer of UI Automation about the selection, after n sleeps after Ctrl+C
        late_sel: Option<(usize, bool)>,
        c_mode_unknown: bool,
        c_replaced: RefCell<Option<(usize, String)>>,
        /// 1.9.5 terminal: run followed, generation, screen answers (one per read, the last repeats)
        t_typed: RefCell<Option<(String, u64)>>,
        t_gen: Cell<u64>,
        t_screen: RefCell<Vec<Result<String, &'static str>>>,
        t_reads: Cell<usize>,
        t_adopted: RefCell<Option<String>>,
        t_forgot: Cell<bool>,
        attached: Cell<bool>,
        /// key map given by key_map (None = the US table)
        map: Option<Result<KeyMap, String>>,
        clock: Cell<u64>,
        map_asked: Cell<bool>,
        /// 1.4.1: modifiers held; how the application selects with Shift+Left (None = the last
        /// n characters of the line, Some(x) = this text instead, e.g. a right-to-left field)
        mods_down: bool,
        word_selects: Option<String>,
        /// Office delayed rendering right after the n-th capture (the sequence number moves)
        bump_after_capture: Option<usize>,
        /// 1.5.1: the application writes its text again at the first sleep after Ctrl+C (two
        /// steps), as its own copy
        late_text: Option<&'static str>,
        /// the late text arrives only at this sleep after Ctrl+C (1 = first)
        late_at_sleep: usize,
        /// the sequence number moves at every sleep after Ctrl+C, by this owner (APP: same text;
        /// OTHER: someone else copying the same text)
        churn: Option<usize>,
        sleeps_after_copy: Cell<usize>,
        sleeps_before_capture: Cell<Option<usize>>,
        captures: Cell<usize>,
    }

    impl Mock {
        fn new() -> Self {
            Self {
                smart: None,
                above: Vec::new(),
                break_above: false,
                up: Cell::new(0),
                fg: Cell::new(7),
                start_fg: 0,
                info: TargetInfo { window_class: "Notepad".into(), exe_name: "notepad.exe".into(), elevated: Some(false), ..Default::default() },
                keys_ok: true,
                hotkey_waited: Cell::new(None),
                save: SaveResult::Complete,
                clip: RefCell::new(text("USER CLIPBOARD")),
                seq: Cell::new(1),
                owner: Cell::new(OTHER),
                saved: None,
                selected: RefCell::new(Some("akuo".into())),
                copy_image: false,
                line: Some("akuo".into()),
                copy_ok: true,
                paste_ok: true,
                set_ok: true,
                audit_partial_publish: false,
                audit_restore_failure: false,
                restore_busy: Cell::new(0),
                still_busy: false,
                audit_partial_rich_restore: Cell::new(false),
                audit_copy_before_seq: false,
                pasted: RefCell::new(None),
                restored: Cell::new(false),
                user_copy: None,
                seq_bump_after: None,
                switch_window_after_sleeps: Cell::new(-1),
                focus_moved: Cell::new(false),
                moving: Cell::new(false),
                mouse_held: None,
                mouse_down_after_extend: None,
                events: RefCell::new(vec![]),
                c_procs: vec!["cmd.exe".into()],
                c_mode: 0x1F7,
                c_line: "akuo".into(),
                c_prompt: 3, // "C:\>" ends at column 3, input starts at 4
                c_cursor: Cell::new((8, 10, 120)),
                c_selection: false,
                c_screen: RefCell::new("C:\\>akuo".into()),
                c_truetype: true,
                c_read_fails_after: Cell::new(None),
                before_caret: RefCell::new(None),
                late_sel: None,
                c_mode_unknown: false,
                c_replaced: RefCell::new(None),
                t_typed: RefCell::new(None),
                t_gen: Cell::new(0),
                t_screen: RefCell::new(Vec::new()),
                t_reads: Cell::new(0),
                t_adopted: RefCell::new(None),
                t_forgot: Cell::new(false),
                attached: Cell::new(false),
                map: None,
                clock: Cell::new(0),
                map_asked: Cell::new(false),
                mods_down: false,
                word_selects: None,
                bump_after_capture: None,
                late_text: None,
                late_at_sleep: 1,
                churn: None,
                sleeps_after_copy: Cell::new(0),
                sleeps_before_capture: Cell::new(None),
                captures: Cell::new(0),
            }
        }
        fn write_clip(&self, c: Clip, owner: usize) {
            *self.clip.borrow_mut() = c;
            self.seq.set(self.seq.get() + 1);
            self.owner.set(owner);
        }
        fn ev(&self, e: &str) {
            self.events.borrow_mut().push(e.into());
        }
        fn happened(&self, e: &str) -> bool {
            self.events.borrow().iter().any(|x| x == e)
        }
        fn obs(&self) -> ClipObs {
            let c = self.clip.borrow();
            ClipObs { seq: self.seq.get(), owner_is_us: self.owner.get() == US, owner: self.owner.get(), text: c.text.clone(), formats: formats_of(&c), foreign_formats: c.image }
        }
        fn clip_text(&self) -> Option<String> {
            self.clip.borrow().text.clone()
        }
        /// Time passes (a sleep, or just before we open the clipboard): the user's copy and the
        /// delayed rendering happen at the first occasion after their event.
        fn tick(&self) {
            if self.happened("copy") && !self.happened("capture") {
                if let Some(owner) = self.churn {
                    let t = self.clip_text();
                    self.write_clip(Clip { text: t, image: false }, owner);
                }
            }
            if let Some(t) = self.late_text {
                if self.happened("copy") && !self.happened("late") && self.sleeps_after_copy.get() >= self.late_at_sleep {
                    self.ev("late");
                    self.write_clip(text(t), APP);
                }
            }
            if let Some((after, c)) = &self.user_copy {
                if self.happened(after) && !self.happened("usercopy") {
                    self.ev("usercopy");
                    self.write_clip(c.clone(), OTHER);
                }
            }
            if let Some(after) = self.seq_bump_after {
                if self.happened(after) && !self.happened("render") {
                    self.ev("render");
                    self.seq.set(self.seq.get() + 1);
                }
            }
        }
    }

    impl Host for Mock {
        fn foreground(&self) -> usize {
            self.fg.get()
        }
        fn wrong_words_only(&self, _text: &str, _map: &KeyMap, _replace_caps: bool) -> Option<String> {
            self.smart.clone()
        }
        fn wait_mouse_released(&self, timeout_ms: u64) -> MouseWait {
            match self.mouse_held {
                None => MouseWait::NotHeld,
                Some(released) => {
                    self.ev(&format!("mouse-wait-{timeout_ms}"));
                    if released { MouseWait::Released } else { MouseWait::StillHeld }
                }
            }
        }
        fn send_extend_up(&self) -> bool {
            self.ev("extend-up");
            if let Some(n) = self.mouse_down_after_extend {
                if self.events.borrow().iter().filter(|e| *e == "extend-up").count() > n {
                    self.moving.set(true); // the button pressed during the copy that follows
                }
            }
            let n = (self.up.get() + 1).min(self.above.len() + 1);
            self.up.set(n);
            let line = self.line.clone().unwrap_or_default();
            let k = n.min(self.above.len());
            let mut t: String = self.above[..k].iter().rev().cloned().collect::<String>() + &line;
            if n > self.above.len() && self.break_above {
                t = format!("previous paragraph\r\n{t}");
            }
            *self.selected.borrow_mut() = Some(t);
            true
        }
        fn send_collapse(&self) -> bool {
            self.ev("collapse");
            true
        }
        fn send_select_back(&self, n: usize) -> bool {
            self.ev(&format!("select-back-{n}"));
            true
        }
        fn send_shrink_down(&self) -> bool {
            self.ev("shrink-down");
            let n = self.up.get().saturating_sub(1);
            self.up.set(n);
            let line = self.line.clone().unwrap_or_default();
            *self.selected.borrow_mut() = Some(self.above[..n.min(self.above.len())].iter().rev().cloned().collect::<String>() + &line);
            true
        }
        fn initial_target(&self) -> usize {
            if self.start_fg != 0 { self.start_fg } else { self.fg.get() }
        }
        fn focus_unchanged(&self) -> bool {
            !self.focus_moved.get()
        }
        fn user_moving(&self) -> bool {
            self.moving.get()
        }
        fn remember_caret(&self) {}
        fn target_info(&self, _: usize) -> TargetInfo {
            self.info.clone()
        }
        fn wait_keys_released(&self, hotkey_too: bool) -> bool {
            self.hotkey_waited.set(Some(hotkey_too));
            self.keys_ok
        }
        fn sleep(&self, _ms: u64) {
            if self.happened("copy") {
                self.sleeps_after_copy.set(self.sleeps_after_copy.get() + 1);
            }
            let n = self.switch_window_after_sleeps.get();
            if n == 0 {
                self.fg.set(99);
            }
            if n >= 0 {
                self.switch_window_after_sleeps.set(n - 1);
            }
            self.tick();
        }
        fn clipboard_save_and_clear(&mut self) -> (SaveResult, u32) {
            if self.save == SaveResult::Complete {
                self.saved = Some(self.clip.borrow().clone());
                self.write_clip(Clip::default(), US);
                self.ev("clear");
            }
            (self.save, self.seq.get())
        }
        fn clipboard_seq(&self) -> u32 {
            self.seq.get()
        }
        fn clipboard_capture(&self) -> Capture {
            self.ev("capture");
            if self.sleeps_before_capture.get().is_none() {
                self.sleeps_before_capture.set(Some(self.sleeps_after_copy.get()));
            }
            let owner = self.owner.get();
            let c = Capture { text: self.clip_text(), seq: self.seq.get(), owner, foreign_owner: owner == OTHER, too_big: false, busy: false, formats: formats_of(&self.clip.borrow()) };
            self.captures.set(self.captures.get() + 1);
            if self.bump_after_capture == Some(self.captures.get()) {
                self.seq.set(self.seq.get() + 1);
            }
            c
        }
        fn clipboard_publish(&mut self, t: &str, st: &ClipState) -> PublishResult {
            self.tick();
            self.ev("publish");
            if !self.set_ok {
                if self.audit_partial_publish {
                    self.write_clip(Clip::default(), US);
                    return PublishResult::FailedAfterEmpty;
                }
                return PublishResult::Failed;
            }
            if !may_publish(st, &self.obs()) {
                return PublishResult::NewCopy;
            }
            self.write_clip(text(t), US);
            if self.audit_copy_before_seq {
                self.write_clip(text("UNRELATED COPY"), OTHER);
            }
            PublishResult::Done(self.seq.get())
        }
        fn clipboard_still_ours(&self, st: &ClipState) -> StillOurs {
            self.tick();
            if self.still_busy {
                return StillOurs::Busy;
            }
            if still_ours(st, &self.obs()) { StillOurs::Yes } else { StillOurs::No }
        }
        fn clipboard_restore(&mut self, st: &ClipState) -> RestoreResult {
            if self.audit_partial_rich_restore.replace(false) {
                self.write_clip(Clip { text: None, image: true }, US);
                return RestoreResult::Failed;
            }
            if self.audit_restore_failure {
                return RestoreResult::Failed;
            }
            if self.restore_busy.get() > 0 {
                self.restore_busy.set(self.restore_busy.get() - 1);
                return RestoreResult::Failed;
            }
            self.tick();
            if !may_restore(st, &self.obs()) {
                return RestoreResult::KeptUserCopy;
            }
            let s = self.saved.clone().unwrap_or_default();
            self.write_clip(s, US);
            self.restored.set(true);
            RestoreResult::Restored
        }
        fn clipboard_forget(&mut self) {
            self.saved = None;
        }
        fn clipboard_park(&mut self, _st: &ClipState) {
            self.ev("park");
        }
        fn send_copy(&self) -> bool {
            self.ev("copy");
            if self.copy_ok {
                if self.copy_image {
                    self.write_clip(Clip { text: None, image: true }, APP);
                } else if let Some(t) = self.selected.borrow().clone() {
                    self.write_clip(text(&t), APP);
                }
            }
            self.copy_ok
        }
        fn send_select_to_line_start(&self) -> bool {
            self.ev("shifthome");
            *self.selected.borrow_mut() = self.line.clone();
            true
        }
        fn fixed_sound(&self) {
            self.ev("sound");
        }
        fn send_paste(&self) -> bool {
            self.ev("paste");
            if self.paste_ok {
                *self.pasted.borrow_mut() = self.clip_text();
            }
            self.paste_ok
        }
        fn switch_language(&self, _: usize, to_hebrew: bool) {
            self.ev(if to_hebrew { "lang-he" } else { "lang-en" });
        }
        fn restore_language(&self, _: usize) {
            self.ev("lang-restore");
        }
        fn caps_lock_off(&self) {
            self.ev("caps-off");
        }
        fn modifiers_down(&self) -> bool {
            self.mods_down
        }
        fn send_select_last(&self, n: usize) -> bool {
            self.ev("select-last");
            let line = self.line.clone().unwrap_or_default();
            let chars: Vec<char> = line.chars().collect();
            let piece: String = chars[chars.len().saturating_sub(n)..].iter().collect();
            *self.selected.borrow_mut() = Some(self.word_selects.clone().unwrap_or(piece));
            true
        }
        fn now_ms(&self) -> u64 {
            self.clock.set(self.clock.get() + 10);
            self.clock.get()
        }
        fn key_map(&mut self, _: usize) -> Result<KeyMap, String> {
            self.map_asked.set(true);
            self.map.clone().unwrap_or_else(|| Ok(us_map()))
        }
        fn console_attach(&mut self, _: usize) -> bool {
            self.attached.set(true);
            true
        }
        fn console_detach(&mut self) {
            self.attached.set(false);
        }
        fn console_processes(&self) -> Vec<String> {
            self.c_procs.clone()
        }
        fn console_input_mode(&self) -> Option<u32> {
            (!self.c_mode_unknown).then_some(self.c_mode)
        }
        fn console_selection_active(&self) -> bool {
            self.c_selection
        }
        fn console_cursor(&self) -> Option<(i32, i32, i32)> {
            Some(self.c_cursor.get())
        }
        fn console_read(&self, x: i32, y: i32, count: usize) -> Option<String> {
            if self.c_read_fails_after.get().is_some_and(|ax| x == ax) {
                return None;
            }
            let w = self.c_cursor.get().2;
            Some(self.c_screen.borrow().chars().skip((y * w + x) as usize).take(count).collect())
        }
        fn console_truetype(&self) -> Option<bool> {
            Some(self.c_truetype)
        }
        fn note(&self, line: &str) {
            self.ev(if line.starts_with("Line above: Shift+Up sent") { "note-shift-up" } else { "note" });
        }
        fn chars_before_caret(&self, _n: usize) -> Result<String, &'static str> {
            self.before_caret.borrow().clone().ok_or("no text pattern")
        }
        fn late_selection_empty(&self) -> Option<bool> {
            self.late_sel.and_then(|(n, b)| (self.sleeps_after_copy.get() >= n).then_some(b))
        }
        fn send_home(&self) -> bool {
            let c = self.c_cursor.get();
            self.c_cursor.set((self.c_prompt + 1, c.1, c.2));
            true
        }
        fn send_end(&self) -> bool {
            let c = self.c_cursor.get();
            self.c_cursor.set((self.c_prompt + 1 + self.c_line.chars().count() as i32, c.1, c.2));
            true
        }
        fn send_right(&self, n: usize) -> bool {
            let c = self.c_cursor.get();
            self.c_cursor.set((c.0 + n as i32, c.1, c.2));
            true
        }
        fn send_replace(&self, n: usize, text: &str) -> bool {
            *self.c_replaced.borrow_mut() = Some((n, text.into()));
            // the console shows it at once (conhost)
            if self.info.window_class == "ConsoleWindowClass" {
                let mut sc = self.c_screen.borrow_mut();
                let keep = sc.chars().count().saturating_sub(n);
                let new: String = sc.chars().take(keep).chain(text.chars()).collect();
                *sc = new;
                let c = self.c_cursor.get();
                self.c_cursor.set((sc.chars().count() as i32, c.1, c.2));
            }
            true
        }
        fn terminal_typed(&self) -> Option<(String, u64)> {
            self.t_typed.borrow().clone()
        }
        fn terminal_generation(&self) -> u64 {
            self.t_gen.get()
        }
        fn terminal_before_caret(&self, _n: usize) -> Result<String, &'static str> {
            let i = self.t_reads.get();
            self.t_reads.set(i + 1);
            let v = self.t_screen.borrow();
            v.get(i).or(v.last()).cloned().unwrap_or(Err("no answer"))
        }
        fn terminal_adopt(&self, text: &str) {
            *self.t_adopted.borrow_mut() = Some(text.into());
        }
        fn terminal_forget(&self) {
            self.t_forgot.set(true);
        }
    }

    /// 1.9.5: a Windows Terminal window with the option on, "akuo" typed and shown.
    fn terminal_mock() -> (Mock, AppSettings) {
        let mut m = Mock::new();
        m.info.window_class = "CASCADIA_HOSTING_WINDOW_CLASS".into();
        m.info.exe_name = "WindowsTerminal.exe".into();
        *m.t_typed.borrow_mut() = Some(("akuo".into(), 7));
        m.t_gen.set(7);
        // shown before F10, still there right before the keys, then the converted text
        *m.t_screen.borrow_mut() = vec![Ok("PS C:\\> akuo".into()), Ok("PS C:\\> akuo".into()), Ok("PS C:\\> שלום".into())];
        (m, AppSettings { terminal_support: true, ..settings() })
    }

    #[test]
    fn terminal_replaces_the_typed_run_without_clipboard_or_ctrl_c() {
        let (mut m, s) = terminal_mock();
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.c_replaced.borrow().clone(), Some((4, "שלום".to_string())));
        assert!(!m.happened("copy") && m.pasted.borrow().is_none(), "never Ctrl+C nor Ctrl+V");
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"), "clipboard untouched");
        assert_eq!(m.t_adopted.borrow().as_deref(), Some("שלום"), "confirmed: a second F10 toggles");
        assert!(!o.log.contains("akuo") && !o.log.contains("שלום"), "never the text in the journal: {}", o.log);
    }

    #[test]
    fn terminal_does_nothing_when_off_not_followed_or_not_on_the_screen() {
        // option off (unticked, or a school PC): refused as before
        let (mut m, _) = terminal_mock();
        let o = run(&mut m, &AppSettings { terminal_support: false, ..settings() });
        assert_eq!(o.msg, Some(Msg::ConsoleUnsupported), "{}", o.log);
        // nothing followed
        let (mut m, s) = terminal_mock();
        *m.t_typed.borrow_mut() = None;
        assert_eq!(run(&mut m, &s).msg, Some(Msg::TerminalRetype));
        // not on the screen (hidden password: nothing, or stars)
        for screen in ["Password: ", "Password: ****"] {
            let (mut m, s) = terminal_mock();
            *m.t_screen.borrow_mut() = vec![Ok(screen.into())];
            let o = run(&mut m, &s);
            assert_eq!(o.msg, Some(Msg::TerminalNotShown), "{}", o.log);
            assert!(m.c_replaced.borrow().is_none(), "nothing erased or typed");
        }
        // the screen cannot be read: never a blind replacement
        let (mut m, s) = terminal_mock();
        *m.t_screen.borrow_mut() = vec![Err("not the terminal control")];
        assert_eq!(run(&mut m, &s).msg, Some(Msg::TerminalNotShown));
        assert!(m.c_replaced.borrow().is_none());
        // careful mode
        let (mut m, mut s) = terminal_mock();
        s.require_selection = true;
        assert_eq!(run(&mut m, &s).msg, Some(Msg::CarefulMode));
    }

    #[test]
    fn terminal_stops_when_something_moves_before_the_keys() {
        // a key typed meanwhile (the run changed)
        let (mut m, s) = terminal_mock();
        m.t_gen.set(8);
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::UserMoved), "{}", o.log);
        assert!(m.c_replaced.borrow().is_none());
        // a click during the fix
        let (mut m, s) = terminal_mock();
        m.moving.set(true);
        assert_eq!(run(&mut m, &s).msg, Some(Msg::UserMoved));
        assert!(m.c_replaced.borrow().is_none());
        // the text changed on the screen right before the keys
        let (mut m, s) = terminal_mock();
        *m.t_screen.borrow_mut() = vec![Ok("> akuo".into()), Ok("> akuoX".into())];
        assert_eq!(run(&mut m, &s).msg, Some(Msg::TerminalNotShown));
        assert!(m.c_replaced.borrow().is_none());
        // a typed text with a line break or a control character is never sent
        let (mut m, s) = terminal_mock();
        *m.t_typed.borrow_mut() = Some(("ak\nuo".into(), 7));
        assert_eq!(run(&mut m, &s).msg, Some(Msg::TerminalRetype));
        assert!(m.c_replaced.borrow().is_none());
    }

    #[test]
    fn terminal_not_confirmed_forgets_the_run() {
        let (mut m, s) = terminal_mock();
        *m.t_screen.borrow_mut() = vec![Ok("> akuo".into()), Ok("> akuo".into()), Ok("> ???".into())];
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert!(o.log.contains("not confirmed"), "{}", o.log);
        assert!(m.t_forgot.get() && m.t_adopted.borrow().is_none());
    }

    /// Settings of the tests: defaults, console path switched on (off by default since 1.3.2).
    fn settings() -> AppSettings {
        AppSettings { console_support: true, ..AppSettings::default() }
    }

    fn go(m: &mut Mock) -> Outcome {
        run(m, &settings())
    }

    #[test]
    fn selection_converted_and_clipboard_restored() {
        let mut m = Mock::new();
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
        assert!(m.restored.get());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn no_selection_uses_shift_home() {
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert!(m.events.borrow().contains(&"shifthome".to_string()));
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn known_empty_selection_goes_straight_to_shift_home() {
        let mut m = Mock::new();
        m.info.selection = Some(Selection::Empty);
        go(&mut m);
        assert_eq!(m.events.borrow()[1], "shifthome", "right after emptying the clipboard");
    }

    #[test]
    fn vs_code_line_copy_is_not_pasted() {
        let mut m = Mock::new();
        m.info.window_class = "Chrome_WidgetWin_1".into();
        *m.selected.borrow_mut() = Some("let x = akuo;\n".into());
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::SelectText));
        assert!(m.pasted.borrow().is_none());
        assert!(m.restored.get(), "user clipboard must be put back");
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn word_paragraph_with_line_break_is_converted() {
        let mut m = Mock::new();
        m.info.focus_class = "_WwG".into();
        *m.selected.borrow_mut() = Some("akuo\r\n".into());
        assert_eq!(go(&mut m).msg, Some(Msg::Converted));
    }

    #[test]
    fn busy_or_too_big_clipboard_touches_nothing() {
        for (r, msg) in [(SaveResult::Busy, Msg::ClipboardBusy), (SaveResult::TooBig, Msg::ClipboardTooBig)] {
            let mut m = Mock::new();
            m.save = r;
            assert_eq!(go(&mut m).msg, Some(msg));
            assert!(m.events.borrow().is_empty(), "no key sent");
            assert_eq!(m.seq.get(), 1, "clipboard untouched");
        }
    }

    #[test]
    fn checks_before_anything() {
        let mut m = Mock::new();
        m.info.elevated = Some(true);
        assert_eq!(go(&mut m).msg, Some(Msg::AdminWindow));
        let mut m = Mock::new();
        m.info.elevated = None; // unknown -> go on
        assert_eq!(go(&mut m).msg, Some(Msg::Converted));
        let mut m = Mock::new();
        m.info.password_field = true;
        assert_eq!(go(&mut m).msg, Some(Msg::PasswordField));
        let mut m = Mock::new();
        m.info.exe_name = "C:\\x\\RustDesk.exe".into();
        assert_eq!(go(&mut m).msg, Some(Msg::ExcludedProgram));
        let mut m = Mock::new();
        m.keys_ok = false;
        assert_eq!(go(&mut m).msg, Some(Msg::KeysHeld));
        let mut m = Mock::new();
        m.fg.set(0);
        assert_eq!(go(&mut m).msg, None);
        assert_eq!(Mock::new().seq.get(), 1);
    }

    #[test]
    fn window_change_never_pastes_and_restores() {
        for after in 0..12 {
            let mut m = Mock::new();
            m.switch_window_after_sleeps.set(after);
            let o = go(&mut m);
            if o.msg == Some(Msg::Converted) {
                continue; // the change came after the paste
            }
            assert!(m.pasted.borrow().is_none(), "after {after}: {}", o.log);
            if m.seq.get() > 1 {
                assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"), "after {after}: {}", o.log);
            }
        }
    }

    #[test]
    fn other_field_of_same_window_never_pasted() {
        let mut m = Mock::new();
        m.focus_moved.set(true);
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::WindowChanged), "{}", o.log);
        assert!(m.pasted.borrow().is_none());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn user_copy_during_operation_is_kept() {
        // text or image, copied by the user at any moment after our capture: always kept
        for after in ["capture", "publish", "paste"] {
            for c in [text("NEW USER COPY"), Clip { text: None, image: true }, text("akuo")] {
                let mut m = Mock::new();
                m.user_copy = Some((after, c.clone()));
                let o = go(&mut m);
                assert!(m.happened("usercopy"), "{after}");
                if after == "capture" {
                    // copied before our text was put in: nothing pasted at all
                    assert!(m.pasted.borrow().is_none(), "{after} {c:?}: {}", o.log);
                    assert_eq!(o.msg, Some(Msg::NewCopyKept), "{}", o.log);
                }
                assert_eq!(*m.clip.borrow(), c, "{after} {c:?}: {}", o.log);
                assert!(!m.restored.get(), "{after} {c:?}");
            }
        }
    }

    #[test]
    fn user_copies_same_text_as_converted_after_paste_is_kept() {
        // same text as ours, but a new copy (sequence moved, owner not us): kept
        let mut m = Mock::new();
        m.user_copy = Some(("paste", text("שלום")));
        go(&mut m);
        assert!(!m.restored.get());
        assert_eq!(m.clip_text().as_deref(), Some("שלום"));
    }

    #[test]
    fn delayed_rendering_does_not_cancel() {
        // Office / Win+V move the sequence number after the capture without a new copy
        let mut m = Mock::new();
        m.seq_bump_after = Some("capture");
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert!(m.restored.get(), "{}", o.log);
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn app_copied_image_then_user_copies_image_is_kept() {
        let mut m = Mock::new();
        m.copy_image = true;
        m.user_copy = Some(("capture", Clip { text: None, image: true }));
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::NothingToConvert));
        assert!(!m.restored.get(), "user's new image must stay: {}", o.log);
        // without the user's copy, the application's image is replaced by the saved clipboard
        let mut m = Mock::new();
        m.copy_image = true;
        go(&mut m);
        assert!(m.restored.get());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn saved_image_comes_back() {
        let mut m = Mock::new();
        *m.clip.borrow_mut() = Clip { text: None, image: true };
        assert_eq!(go(&mut m).msg, Some(Msg::Converted));
        assert_eq!(*m.clip.borrow(), Clip { text: None, image: true });
    }

    #[test]
    fn read_error_touches_nothing() {
        let mut m = Mock::new();
        m.save = SaveResult::ReadError;
        assert_eq!(go(&mut m).msg, Some(Msg::ClipboardBusy));
        assert!(m.events.borrow().is_empty());
        assert_eq!(m.seq.get(), 1);
    }

    #[test]
    fn user_moving_never_pastes() {
        let mut m = Mock::new();
        m.moving.set(true);
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::UserMoved), "{}", o.log);
        assert!(m.pasted.borrow().is_none());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn excel_range_and_code_editor_untouched() {
        let mut m = Mock::new();
        m.info.focus_class = "EXCEL7".into();
        *m.selected.borrow_mut() = Some("akuo\tbla\r\nx\ty\r\n".into());
        assert_eq!(go(&mut m).msg, Some(Msg::SelectText));
        assert!(m.pasted.borrow().is_none());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
        let mut m = Mock::new();
        m.info.exe_name = "C:\\x\\Code.exe".into();
        assert_eq!(go(&mut m).msg, Some(Msg::ExcludedProgram));
        assert!(m.events.borrow().is_empty(), "no Ctrl+C sent in VS Code");
    }

    #[test]
    fn provenance_rules() {
        let obs = |seq, owner: usize, t: Option<&str>, foreign: bool| ClipObs {
            seq,
            owner_is_us: owner == US,
            owner,
            text: t.map(String::from),
            formats: if foreign { vec![13, 8] } else { vec![13] },
            foreign_formats: foreign,
        };
        let mut st = ClipState { seq_clear: 10, ..Default::default() };
        // nothing captured: only our own emptied clipboard is put back
        assert!(may_restore(&st, &obs(10, US, None, false)));
        assert!(!may_restore(&st, &obs(10, OTHER, Some("x"), false)), "same number, other owner: never trusted (R2)");
        assert!(!may_publish(&st, &obs(10, US, None, false)));
        // captured from the application
        st.seq_cap = Some(20);
        st.owner_cap = Some(APP);
        st.formats_cap = Some(vec![13, 8]);
        st.captured = Some("akuo".into());
        assert!(may_publish(&st, &obs(20, APP, Some("akuo"), true)));
        assert!(may_publish(&st, &obs(23, APP, Some("akuo"), true)), "delayed rendering: same owner, same text");
        assert!(!may_publish(&st, &obs(23, OTHER, Some("akuo"), true)), "same text, other owner (audit B1)");
        assert!(!may_publish(&st, &obs(23, APP, Some("other"), false)));
        assert!(!may_publish(&st, &obs(23, OTHER, None, true)), "new image");
        assert!(may_restore(&st, &obs(20, APP, None, true)));
        assert!(!may_restore(&st, &obs(21, OTHER, None, true)));
        let null_owner = ClipState { owner_cap: Some(0), ..st.clone() };
        assert!(!may_publish(&null_owner, &obs(23, 0, Some("akuo"), false)), "no owner: equal text proves nothing");
        // no text both times: the list of formats must match too (R3)
        let img = ClipState { captured: None, formats_cap: Some(vec![8]), ..st.clone() };
        let pic = |f: Vec<u32>| ClipObs { seq: 24, owner_is_us: false, owner: APP, text: None, formats: f, foreign_formats: true };
        assert!(may_restore(&img, &pic(vec![8])));
        assert!(!may_restore(&img, &pic(vec![8, 15])), "other formats from the same window: a new copy");
        // published
        st.seq_set = Some(30);
        st.converted = Some("שלום".into());
        assert!(still_ours(&st, &obs(31, US, Some("שלום"), false)));
        assert!(!still_ours(&st, &obs(30, OTHER, Some("x"), false)), "same number read after closing, other owner (R2)");
        assert!(may_restore(&st, &obs(31, US, None, true)), "our own partial restore (R1)");
        assert!(!may_restore(&st, &obs(30, OTHER, Some("שלום"), false)), "someone else's copy is kept");
        st.new_copy_seen = true;
        assert!(!may_restore(&st, &obs(30, US, Some("שלום"), false)));
    }

    #[test]
    fn failures_are_reported_and_clipboard_restored() {
        let mut m = Mock::new();
        m.set_ok = false;
        assert_eq!(go(&mut m).msg, Some(Msg::PasteFailed));
        assert!(m.pasted.borrow().is_none());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
        let mut m = Mock::new();
        m.copy_ok = false;
        assert_eq!(go(&mut m).msg, Some(Msg::KeysBlocked));
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
        let mut m = Mock::new();
        m.paste_ok = false;
        assert_eq!(go(&mut m).msg, Some(Msg::KeysBlocked));
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn unchanged_and_too_long() {
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("123".into());
        assert_eq!(go(&mut m).msg, Some(Msg::NothingToConvert));
        assert!(m.pasted.borrow().is_none());
        let mut m = Mock::new();
        let s = AppSettings { max_character_limit: 2, ..AppSettings::default() };
        assert_eq!(run(&mut m, &s).msg, Some(Msg::TooLong));
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn language_switch_right_after_paste() {
        let mut m = Mock::new();
        let s = AppSettings { switch_language_after_convert: true, ..AppSettings::default() };
        run(&mut m, &s);
        let ev = m.events.borrow();
        let l = ev.iter().position(|e| e == "lang-he").unwrap();
        let p = ev.iter().position(|e| e == "paste").unwrap();
        assert!(l < p, "the keyboard changes right before Ctrl+V (order certain)");
    }

    // ---- consoles ----

    #[test]
    fn audit_a03_window_changed_before_the_work_starts_stops_without_ctrl_c() {
        // F10 pressed in window 5, but window 7 is in the foreground when the work starts
        let mut m = Mock { start_fg: 5, ..Mock::new() };
        let o = run(&mut m, &AppSettings::default());
        assert_eq!(o.msg, Some(Msg::WindowChanged), "{}", o.log);
        assert!(!m.events.borrow().contains(&"copy".to_string()), "never Ctrl+C in the other window");
        assert!(!m.events.borrow().contains(&"paste".to_string()));
    }

    /// 1.9.6: a classic console (cmd), "akuo" typed and followed, shown after the prompt.
    fn console() -> Mock {
        let mut m = Mock::new();
        m.info.window_class = "ConsoleWindowClass".into();
        m.info.exe_name = "cmd.exe".into();
        *m.t_typed.borrow_mut() = Some(("akuo".into(), 7));
        m.t_gen.set(7);
        m.c_cursor.set((8, 0, 120)); // after "C:\>akuo"
        m
    }

    #[test]
    fn conhost_replaces_the_typed_run_without_clipboard_or_ctrl_c() {
        let mut m = console();
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.c_replaced.borrow().clone(), Some((4, "שלום".to_string())));
        assert_eq!(m.seq.get(), 1, "clipboard never touched");
        assert!(!m.events.borrow().contains(&"copy".to_string()), "never Ctrl+C");
        assert!(!m.attached.get(), "detached at the end");
        assert_eq!(m.t_adopted.borrow().as_deref(), Some("שלום"), "confirmed: a second F10 toggles");
        assert!(!o.log.contains("akuo") && !o.log.contains("שלום"), "{}", o.log);
    }

    #[test]
    fn conhost_is_off_with_the_terminal_option_or_its_own_switch() {
        for s in [AppSettings { terminal_support: false, ..settings() }, AppSettings { conhost_support: false, ..settings() }] {
            let mut m = console();
            assert_eq!(run(&mut m, &s).msg, Some(Msg::ConsoleUnsupported));
            assert!(m.c_replaced.borrow().is_none() && m.events.borrow().is_empty());
        }
    }

    #[test]
    fn conhost_refuses_without_echo_text_after_cursor_hidden_text_selection_or_font() {
        // a line read without echo (password)
        let mut m = console();
        m.c_mode = 0x1F7 & !0x4;
        assert_eq!(go(&mut m).msg, Some(Msg::TerminalNotShown));
        assert!(m.c_replaced.borrow().is_none());
        // text after the cursor in a line read by the console: it would be overwritten
        let mut m = console();
        *m.c_screen.borrow_mut() = "C:\\>akuo rest".into();
        assert_eq!(go(&mut m).msg, Some(Msg::TerminalNotShown));
        assert!(m.c_replaced.borrow().is_none());
        // shown as stars (Read-Host -AsSecureString)
        let mut m = console();
        *m.c_screen.borrow_mut() = "Pass:****".into();
        m.c_cursor.set((9, 0, 120));
        assert_eq!(go(&mut m).msg, Some(Msg::TerminalNotShown));
        assert!(m.c_replaced.borrow().is_none());
        // selection mode
        let mut m = console();
        m.c_selection = true;
        assert_eq!(go(&mut m).msg, Some(Msg::ConsoleBusy));
        // raster font: Hebrew would be shown as "?"
        let mut m = console();
        m.c_truetype = false;
        assert_eq!(go(&mut m).msg, Some(Msg::ConsoleBusy));
        assert!(m.c_replaced.borrow().is_none());
        // nothing followed
        let mut m = console();
        *m.t_typed.borrow_mut() = None;
        assert_eq!(go(&mut m).msg, Some(Msg::TerminalRetype));
        // careful mode
        let mut m = console();
        assert_eq!(run(&mut m, &AppSettings { require_selection: true, ..settings() }).msg, Some(Msg::CarefulMode));
    }

    #[test]
    fn conhost_fails_closed_and_reads_over_a_wrapped_line() {
        // the rest of the line cannot be read: refused (never "nothing after the cursor")
        let mut m = console();
        m.c_read_fails_after.set(Some(8));
        assert_eq!(go(&mut m).msg, Some(Msg::ConsoleBusy));
        assert!(m.c_replaced.borrow().is_none());
        // input mode unknown: refused
        let mut m = console();
        m.c_mode_unknown = true;
        assert_eq!(go(&mut m).msg, Some(Msg::ConsoleBusy));
        assert!(m.c_replaced.borrow().is_none());
        // "akuo" across the right edge: 3 cells on line 0, 1 on line 1 (width 10)
        let mut m = console();
        *m.c_screen.borrow_mut() = "C:\\>xx>akuo".into();
        m.c_cursor.set((1, 1, 10));
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.c_replaced.borrow().clone(), Some((4, "שלום".to_string())));
    }

    /// 1.9.7: the caret at the start of a wrapped (displayed) line: Shift+Home takes nothing.
    fn wrapped_line_start() -> Mock {
        let mut m = Mock::new();
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        *m.selected.borrow_mut() = None; // nothing selected, the page copies nothing for Ctrl+C
        m.line = None; // Shift+Home selects nothing (caret at the start of the displayed line)
        m.above = vec!["akuo".into()]; // the displayed line above, same paragraph
        *m.before_caret.borrow_mut() = Some("o".into());
        m
    }

    #[test]
    fn caret_at_a_wrapped_line_start_takes_the_line_above() {
        let mut m = wrapped_line_start();
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
        assert!(m.happened("extend-up") && m.happened("note-shift-up"), "Shift+Up written to the journal");
    }

    #[test]
    fn caret_after_a_line_break_or_unknown_takes_nothing_above() {
        for before in [Some("o\n"), Some("\r"), None] {
            let mut m = wrapped_line_start();
            *m.before_caret.borrow_mut() = before.map(String::from);
            let o = go(&mut m);
            assert_eq!(o.msg, Some(Msg::NothingToConvert), "{before:?}: {}", o.log);
            assert!(!m.happened("extend-up"), "{before:?}: never Shift+Up (address bar suggestions)");
            assert!(m.pasted.borrow().is_none());
        }
        // the line above holds a line break: refused, collapsed back
        let mut m = wrapped_line_start();
        m.above = vec!["a\r\nkuo".into()];
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::SelectText), "{}", o.log);
        assert!(m.happened("collapse") && m.pasted.borrow().is_none());
    }

    #[test]
    fn f9_in_console_swaps_the_typed_run() {
        let mut m = console();
        *m.t_typed.borrow_mut() = Some(("dIR".into(), 7));
        *m.c_screen.borrow_mut() = "C:\\>dIR".into();
        m.c_cursor.set((7, 0, 120));
        let s = AppSettings { action: Action::Case, ..settings() };
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.c_replaced.borrow().clone(), Some((3, "Dir".to_string())));
    }

    /// 2.0.0: the "fixed" sound starts right at Ctrl+V (before the wait that puts the clipboard
    /// back), once per fix, and only when the sound is on; in a terminal or a console, once too,
    /// only when the replacement is seen on the screen.
    #[test]
    fn fixed_sound_starts_at_the_paste_once() {
        let count = |m: &Mock| m.events.borrow().iter().filter(|e| *e == "sound").count();
        let mut m = Mock::new();
        let o = run(&mut m, &AppSettings { play_sound: true, ..settings() });
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(count(&m), 1);
        let ev = m.events.borrow().clone();
        let p = ev.iter().position(|e| e == "paste").unwrap();
        assert_eq!(ev.get(p + 1).map(String::as_str), Some("sound"), "{ev:?}");
        let mut m = Mock::new();
        run(&mut m, &AppSettings { play_sound: false, ..settings() });
        assert_eq!(count(&m), 0, "sound off: never");
        let (mut m, s) = terminal_mock();
        let o = run(&mut m, &AppSettings { play_sound: true, ..s });
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(count(&m), 1, "terminal");
        let mut m = console();
        *m.t_typed.borrow_mut() = Some(("dIR".into(), 7));
        *m.c_screen.borrow_mut() = "C:\\>dIR".into();
        m.c_cursor.set((7, 0, 120));
        let o = run(&mut m, &AppSettings { action: Action::Case, play_sound: true, ..settings() });
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(count(&m), 1, "console");
        // a terminal replacement not seen on the screen: silent
        let (mut m, s) = terminal_mock();
        *m.t_screen.borrow_mut() = vec![Ok("> akuo".into()), Ok("> akuo".into()), Ok("> ???".into())];
        let o = run(&mut m, &AppSettings { play_sound: true, ..s });
        assert!(o.log.contains("not confirmed"), "{}", o.log);
        assert_eq!(count(&m), 0, "terminal not confirmed");
        // nothing pasted (Ctrl+V refused by Windows): silent
        let mut m = Mock::new();
        m.paste_ok = false;
        let o = run(&mut m, &AppSettings { play_sound: true, ..settings() });
        assert_ne!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(count(&m), 0, "nothing pasted");
    }

    // Audit tests: expected user-facing safety properties, deliberately not implementation mirrors.
    #[test]
    fn audit_new_copy_before_capture_must_not_be_pasted() {
        let mut m = Mock::new();
        m.user_copy = Some(("copy", text("NEW USER COPY")));
        let o = go(&mut m);
        assert!(m.pasted.borrow().is_none(), "Other clipboard content was pasted: {:?}; {}", m.pasted.borrow(), o.log);
        assert_eq!(m.clip_text().as_deref(), Some("NEW USER COPY"));
    }

    #[test]
    fn audit_new_copy_between_publish_and_paste_must_cancel() {
        let mut m = Mock::new();
        m.user_copy = Some(("publish", text("NEW USER COPY")));
        let o = go(&mut m);
        assert!(m.pasted.borrow().is_none(), "Other clipboard content was pasted: {:?}; {}", m.pasted.borrow(), o.log);
    }

    #[test]
    fn audit_same_text_new_copy_before_publish_must_be_kept() {
        let mut m = Mock::new();
        m.user_copy = Some(("capture", text("akuo")));
        let o = go(&mut m);
        assert_eq!(m.clip_text().as_deref(), Some("akuo"), "{}", o.log);
    }

    #[test]
    fn audit_partial_publish_failure_must_restore_original() {
        let mut m = Mock::new();
        m.set_ok = false;
        m.audit_partial_publish = true;
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::PasteFailed));
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"), "{}", o.log);
    }

    #[test]
    fn audit_a08_failed_restore_keeps_the_copy_for_the_menu() {
        let mut m = Mock::new();
        m.audit_restore_failure = true;
        let o = run(&mut m, &AppSettings::default());
        assert_eq!(o.msg, Some(Msg::ClipboardNotRestored));
        assert_eq!(m.events.borrow().iter().filter(|e| *e == "park").count(), 1, "kept once, for the tray menu");
        let mut ok = Mock::new();
        run(&mut ok, &AppSettings::default());
        assert!(!ok.events.borrow().contains(&"park".to_string()), "nothing kept when the restore worked");
    }

    #[test]
    fn audit_restore_failure_must_not_show_success() {
        let mut m = Mock::new();
        m.audit_restore_failure = true;
        let o = go(&mut m);
        assert_ne!(o.msg, Some(Msg::Converted), "User sees success despite: {}", o.log);
    }

    #[test]
    fn audit_new_foreign_rich_copy_is_not_ours() {
        let st = ClipState { seq_cap: Some(20), captured: Some("akuo".into()), ..Default::default() };
        let now = ClipObs { seq: 30, owner_is_us: false, owner: OTHER, text: Some("akuo".into()), formats: vec![13, 8], foreign_formats: true };
        assert!(!may_publish(&st, &now), "Equal text does not establish the provenance of a new rich copy");
    }


    // ---- 1.3.2 ----

    #[test]
    fn busy_clipboard_restore_is_retried() {
        let mut m = Mock::new();
        m.restore_busy.set(2);
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn partial_publish_failure_restores_the_user_clipboard() {
        let mut m = Mock::new();
        m.set_ok = false;
        m.audit_partial_publish = true;
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::PasteFailed));
        assert!(m.pasted.borrow().is_none());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"), "{}", o.log);
    }

    #[test]
    fn busy_clipboard_before_paste_restores_and_pastes_nothing() {
        let mut m = Mock::new();
        m.still_busy = true;
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::ClipboardBusy), "{}", o.log);
        assert!(m.pasted.borrow().is_none());
        assert!(m.restored.get(), "user clipboard put back: {}", o.log);
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn image_copied_for_us_then_rendered_late_is_still_replaced_by_the_saved_clipboard() {
        let mut m = Mock::new();
        m.copy_image = true;
        m.seq_bump_after = Some("capture");
        go(&mut m);
        assert!(m.restored.get());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    // ---- audit 1.3.2 (contre-audit) ----

    #[test]
    fn audit132_partial_rich_restore_must_not_be_mistaken_for_user_copy() {
        let mut m = Mock::new();
        let original = Clip { text: Some("USER CLIPBOARD".into()), image: true };
        *m.clip.borrow_mut() = original.clone();
        m.audit_partial_rich_restore.set(true);
        let o = go(&mut m);
        assert_eq!(*m.clip.borrow(), original, "Partial restoration must be retried, not discarded: {}", o.log);
    }

    #[test]
    fn audit132_copy_after_publish_close_before_sequence_read_must_cancel() {
        let mut m = Mock::new();
        m.audit_copy_before_seq = true;
        let o = go(&mut m);
        assert!(m.pasted.borrow().is_none(), "Unrelated content pasted: {:?}; {}", m.pasted.borrow(), o.log);
        assert_eq!(m.clip_text().as_deref(), Some("UNRELATED COPY"));
    }

    /// Adapted: with a TEXT, "same window + same text" stays accepted, because
    /// Office may publish its object again with another list of formats (delayed rendering),
    /// and refusing would drop the user's saved clipboard. Known, documented limit. Without
    /// text, a different list of formats is a new copy.
    #[test]
    fn audit132_same_owner_does_not_prove_same_copy() {
        let st = ClipState { seq_cap: Some(20), owner_cap: Some(APP), captured: Some("akuo".into()), ..Default::default() };
        let now = ClipObs { seq: 30, owner_is_us: false, owner: APP, text: Some("akuo".into()), formats: vec![13, 8], foreign_formats: true };
        assert!(may_publish(&st, &now), "accepted limit with a text (documented)");
        let st = ClipState { seq_cap: Some(20), owner_cap: Some(APP), captured: None, formats_cap: Some(vec![8]), ..Default::default() };
        let now = ClipObs { seq: 30, owner_is_us: false, owner: APP, text: None, formats: vec![8, 15], foreign_formats: true };
        assert!(!may_restore(&st, &now), "a fresh non-text copy from the same window must be preserved");
    }

    #[test]
    fn audit132_cancelled_publish_must_not_switch_keyboard() {
        let mut m = Mock::new();
        m.user_copy = Some(("capture", text("NEW USER COPY")));
        let mut s = settings();
        s.switch_language_after_convert = true;
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::NewCopyKept));
        assert!(!m.happened("lang-he") && !m.happened("lang-en"), "Cancelled operation changed the keyboard");
    }

    #[test]
    fn careful_mode_never_selects_to_line_start() {
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        let mut s = settings();
        s.require_selection = true;
        assert_eq!(run(&mut m, &s).msg, Some(Msg::CarefulMode), "1.9.7: the bubble names the careful mode");
        assert!(!m.happened("shifthome"));
        // a press kept during the previous conversion: no bubble at all (it never blames the settings)
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        let s = AppSettings { require_selection: true, delayed_press: true, ..settings() };
        let o = run(&mut m, &s);
        assert_eq!(o.msg, None, "{}", o.log);
        assert!(!m.happened("shifthome"));
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    // ---- audit 1.3.3 ----

    #[test]
    fn audit133_failed_paste_should_not_change_keyboard() {
        let mut m = Mock::new();
        m.paste_ok = false;
        let mut s = settings();
        s.switch_language_after_convert = true;
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::KeysBlocked));
        // adapted: the language is asked before Ctrl+V, then put back at once
        let ev = m.events.borrow();
        let he = ev.iter().position(|e| e == "lang-he").expect("asked before Ctrl+V");
        let back = ev.iter().position(|e| e == "lang-restore").expect("The paste was blocked, but the keyboard stayed changed");
        assert!(he < back);
    }

    /// Accepted limit (R3): kept as a reminder, not counted as passing.
    #[test]
    #[ignore = "limite acceptee R3 : meme fenetre + meme texte non distingues"]
    fn audit133_original_r3_strict_property_remains_unfulfilled() {
        let st = ClipState { seq_cap: Some(20), owner_cap: Some(APP), captured: Some("akuo".into()), ..Default::default() };
        let now = ClipObs { seq: 30, owner_is_us: false, owner: APP, text: Some("akuo".into()), formats: vec![13, 8], foreign_formats: true };
        assert!(!may_publish(&st, &now));
    }

    /// Documents the remaining image ambiguity (same owner, same formats): accepted.
    #[test]
    fn audit133_image_with_same_owner_and_formats_is_still_accepted() {
        let st = ClipState { seq_cap: Some(20), owner_cap: Some(APP), captured: None, formats_cap: Some(vec![8]), ..Default::default() };
        let now = ClipObs { seq: 30, owner_is_us: false, owner: APP, text: None, formats: vec![8], foreign_formats: true };
        assert!(may_restore(&st, &now));
    }

    #[test]
    fn audit133_require_selection_must_also_protect_console() {
        let mut m = console();
        let mut s = settings();
        s.require_selection = true;
        let o = run(&mut m, &s);
        assert!(m.c_replaced.borrow().is_none(), "RequireSelection changed an unselected console command: {}", o.log);
    }

    // ---- 1.8.6 : the user's selection is selected again after the fix ----

    #[test]
    fn selection_kept_after_f10() {
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("שלום".into());
        run(&mut m, &settings());
        assert!(m.happened("select-back-4"), "a selected word is selected again");
        // a Hebrew result: Shift+Left would go the other way, never selected again
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("akuo".into());
        run(&mut m, &settings());
        assert!(!m.events.borrow().iter().any(|e| e.starts_with("select-back")));
        // without a selection (Shift+Home): nothing selected afterwards
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.line = Some("akuo".into());
        run(&mut m, &settings());
        assert!(!m.events.borrow().iter().any(|e| e.starts_with("select-back")));
    }

    // ---- 1.9.8 : a late answer of UI Automation ends the wait for the first copy ----

    #[test]
    fn a_late_answer_nothing_selected_ends_the_wait_at_once() {
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None; // the page copies nothing for Ctrl+C
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        m.line = Some("akuo".into());
        m.late_sel = Some((3, true));
        let o = run(&mut m, &settings());
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"), "{}", o.log);
        assert!(m.happened("note"), "the late answer is written in the journal");
        // the floor (10 polls), then the copy of Shift+Home (a few polls + settle)
        assert!(m.sleeps_after_copy.get() < 30, "{} waits of 5 ms", m.sleeps_after_copy.get());
        // without the late answer: the 400 ms (80 polls) are waited
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        m.line = Some("akuo".into());
        run(&mut m, &settings());
        assert!(m.sleeps_after_copy.get() >= 80, "{}", m.sleeps_after_copy.get());
    }

    #[test]
    fn a_late_nothing_selected_is_not_believed_before_the_floor() {
        // UI Automation wrong (answers "nothing" at once) and the page copies a real selection
        // after 20 ms: that copy is taken, never mixed with a Shift+Home
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        m.line = Some("other line".into());
        m.late_sel = Some((0, true));
        m.late_text = Some("akuo");
        m.late_at_sleep = 4;
        let o = run(&mut m, &settings());
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"), "{}", o.log);
        assert!(!m.happened("shifthome"), "{}", o.log);
        // the late "nothing" ends the wait right after the floor (50 ms = 10 rounds), not at 400 ms
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        m.line = Some("akuo".into());
        m.late_sel = Some((0, true));
        run(&mut m, &settings());
        let n = m.sleeps_after_copy.get();
        assert!((10..30).contains(&n), "{n} waits of 5 ms");
    }

    #[test]
    fn a_late_answer_text_selected_never_takes_the_line() {
        // a selection seen late, but the page did not copy it: Shift+Home would extend it
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        m.line = Some("akuo".into());
        m.late_sel = Some((2, false));
        let o = run(&mut m, &settings());
        assert_eq!(o.msg, Some(Msg::NothingToConvert), "{}", o.log);
        assert!(!m.happened("shifthome"), "{}", o.log);
        assert!(m.sleeps_after_copy.get() >= 300, "the full 1.5 s is given to a real selection");
        // the page copies it: converted as usual
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("akuo".into());
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        m.late_sel = Some((0, false));
        let o = run(&mut m, &settings());
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"), "{}", o.log);
        // outside a web page the late answer is never asked
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.line = Some("akuo".into());
        m.late_sel = Some((0, true));
        run(&mut m, &settings());
        assert!(!m.happened("note"));
    }

    // ---- 1.9.2 : a web page with nothing selected is not waited for 1.5 s ----

    #[test]
    fn a_web_page_without_selection_is_not_waited_for_long() {
        let run_in = |class: &str| {
            let mut m = Mock::new();
            *m.selected.borrow_mut() = None; // the page copies nothing for Ctrl+C
            m.info.focus_class = class.into();
            m.line = Some("akuo".into());
            let o = run(&mut m, &settings());
            assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"), "{class}: {}", o.log);
            m.sleeps_after_copy.get()
        };
        let web = run_in("Chrome_RenderWidgetHostHWND");
        let other = run_in("SomeUnknownEdit");
        assert!(web < 120, "web page: {web} waits of 5 ms after the first Ctrl+C");
        assert!(other >= 300, "unknown program: the full 1.5 s is kept ({other})");
    }

    #[test]
    fn f10_release_is_not_waited_for_in_chromium_only() {
        let mut m = Mock::new();
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        run(&mut m, &settings());
        assert_eq!(m.hotkey_waited.get(), Some(false), "Chrome/Edge/Electron: only the modifiers");
        let mut m = Mock::new();
        run(&mut m, &settings());
        assert_eq!(m.hotkey_waited.get(), Some(true), "other programs: F10 released first");
        // a hotkey with a modifier (or a letter): its key is waited for everywhere
        let mut m = Mock::new();
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        let mut st = settings();
        st.hotkey_modifiers = 2; // Ctrl
        run(&mut m, &st);
        assert_eq!(m.hotkey_waited.get(), Some(true), "Ctrl+F10: F10 released first");
        let mut m = Mock::new();
        m.info.focus_class = "Chrome_WidgetWin_1".into();
        let mut st = settings();
        st.hotkey_key = crate::settings::KEY_A; // a letter alone
        run(&mut m, &st);
        assert_eq!(m.hotkey_waited.get(), Some(true), "a letter: released first");
    }

    #[test]
    fn the_stop_says_which_check_failed() {
        let mut m = Mock::new();
        m.focus_moved.set(true);
        let o = run(&mut m, &settings());
        assert_eq!(o.msg, Some(Msg::WindowChanged), "{}", o.log);
        assert!(o.log.contains("(other field)"), "{}", o.log);
        let mut m = Mock::new();
        m.moving.set(true);
        let o = run(&mut m, &settings());
        assert!(o.log.contains("(click, Tab, Enter or arrow)"), "{}", o.log);
    }

    #[test]
    fn a_code_editor_never_gets_ctrl_c_without_a_seen_selection() {
        let mut m = Mock::new();
        m.info.exe_name = "Windsurf.exe".into(); // (VS Code, Cursor, VSCodium: excluded altogether)
        m.info.focus_class = "Chrome_RenderWidgetHostHWND".into();
        let o = run(&mut m, &settings());
        assert_eq!(o.msg, Some(Msg::SelectText), "{}", o.log);
        assert!(!m.happened("copy"), "no Ctrl+C: it would stop the program in the terminal");
        // a selection seen by Windows (UI Automation): converted as usual
        let mut m = Mock::new();
        m.info.exe_name = "Windsurf.exe".into(); // (VS Code, Cursor, VSCodium: excluded altogether)
        m.info.selection = Some(Selection::NonEmpty);
        let o = run(&mut m, &settings());
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
    }

    // ---- 1.8.8 : a selection we made never stays after a stop (audit Fable) ----

    #[test]
    fn our_shift_home_selection_is_collapsed_after_a_stop() {
        let count = |m: &Mock| m.events.borrow().iter().filter(|e| *e == "collapse").count();
        // nothing to convert on the line: it must not stay selected (the next key would erase it)
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.line = Some("2026 12345".into());
        let o = run(&mut m, &settings());
        assert_eq!(o.msg, Some(Msg::NothingToConvert), "{}", o.log);
        assert_eq!(count(&m), 1, "collapsed once");
        assert!(m.pasted.borrow().is_none());
        // converted: replaced by the paste, nothing collapsed
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.line = Some("akuo".into());
        let o = run(&mut m, &settings());
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(count(&m), 0);
        // several lines selected: collapsed too
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.line = Some("akuo\r\nnv".into());
        run(&mut m, &settings());
        assert_eq!(count(&m), 1);
        // the user moved meanwhile: never a key sent into what they are doing
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.line = Some("2026".into());
        m.moving.set(true);
        run(&mut m, &settings());
        assert_eq!(count(&m), 0);
        // an empty line (Shift+Home selects nothing): no Right arrow, the caret stays put
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.line = None;
        run(&mut m, &settings());
        assert_eq!(count(&m), 0);
        // the user's own selection (Ctrl+C worked): never collapsed by us
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("2026".into());
        run(&mut m, &settings());
        assert_eq!(count(&m), 0);
    }

    #[test]
    fn a_known_selection_that_is_not_copied_is_never_extended() {
        let mut m = Mock::new();
        m.info.selection = Some(Selection::NonEmpty);
        *m.selected.borrow_mut() = None; // the application copies nothing for Ctrl+C
        let o = run(&mut m, &settings());
        assert_eq!(o.msg, Some(Msg::NothingToConvert), "{}", o.log);
        assert!(!m.happened("shifthome"), "Shift+Home would extend the user's selection");
    }

    // ---- 1.8.5 : no selection = the whole paragraph, in a field that wraps ----

    #[test]
    fn no_selection_takes_the_whole_wrapped_paragraph() {
        // a paragraph displayed on 3 lines, a real line break before it
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.info.focus_class = "Chrome_RenderWidgetHostHWND".into();
        m.line = Some("vk ".into());
        m.above = vec!["nv ".into(), "akuo ".into()];
        m.break_above = true;
        let o = run(&mut m, &settings());
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום מה הל "));
        assert!(m.happened("shrink-down"), "one step back after the real line break");
        // the paragraph starts the field: no line break, the selection stops growing
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.info.focus_class = "Chrome_RenderWidgetHostHWND".into();
        m.line = Some("nv".into());
        m.above = vec!["akuo ".into()];
        let o = run(&mut m, &settings());
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום מה"), "{}", o.log);
        assert!(!m.happened("shrink-down"));
        // a single displayed line: as before
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.info.focus_class = "Chrome_RenderWidgetHostHWND".into();
        m.line = Some("akuo".into());
        run(&mut m, &settings());
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
    }

    // ---- 2.0.1 : a mouse button held ----

    fn paragraph_mock() -> Mock {
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.info.focus_class = "Edit".into();
        m.line = Some("vk ".into());
        m.above = vec!["nv ".into(), "akuo ".into()];
        m
    }

    #[test]
    fn mouse_held_at_the_press_is_awaited_then_nothing_if_still_held() {
        // released within the wait: the fix goes on (the selection made with the mouse is read after)
        let mut m = Mock::new();
        m.mouse_held = Some(true);
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert!(m.happened(&format!("mouse-wait-{MOUSE_RELEASE_MS}")));
        // still held after 1 s: nothing at all (no Ctrl+C, no Shift+Home), a clear bubble
        let mut m = paragraph_mock();
        m.mouse_held = Some(false);
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::MouseHeld), "{}", o.log);
        assert!(!m.happened("copy") && !m.happened("shifthome") && m.pasted.borrow().is_none());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
        assert!(text_has_key(Msg::MouseHeld));
    }

    fn text_has_key(m: Msg) -> bool {
        [crate::i18n::Lang::He, crate::i18n::Lang::Fr, crate::i18n::Lang::En].iter().all(|l| crate::i18n::text(*l, m).contains("{key}"))
    }

    #[test]
    fn mouse_pressed_during_the_paragraph_stops_with_the_reason() {
        // 23/11: a button pressed while the selection grows: stopped at once, never Shift+Down
        // against the mouse, never "could not be put back"
        for after in [0, 1] {
            let mut m = paragraph_mock();
            m.mouse_down_after_extend = Some(after);
            let o = go(&mut m);
            assert_eq!(o.msg, Some(Msg::UserMoved), "{after}: {}", o.log);
            assert!(!m.happened("shrink-down"), "{after}: no key against the mouse");
            assert!(!o.log.contains("could not be put back"), "{}", o.log);
            assert!(m.pasted.borrow().is_none());
            assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"), "clipboard put back");
        }
        // nobody moves: the whole paragraph, as before
        let mut m = paragraph_mock();
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
    }

    #[test]
    fn terminal_with_nothing_followed_answers_at_once() {
        let (mut m, s) = terminal_mock();
        *m.t_typed.borrow_mut() = None;
        assert_eq!(run(&mut m, &s).msg, Some(Msg::TerminalRetype));
        assert_eq!(m.hotkey_waited.get(), None, "no wait for the finger to leave F10");
        assert!(text_has_key(Msg::TerminalRetype));
        // a mouse button held in the terminal: still at once, never "release the mouse button"
        let (mut m, s) = terminal_mock();
        *m.t_typed.borrow_mut() = None;
        m.mouse_held = Some(false);
        assert_eq!(run(&mut m, &s).msg, Some(Msg::TerminalRetype));
        assert!(!m.happened(&format!("mouse-wait-{MOUSE_RELEASE_MS}")));
        // something followed: the release is awaited as before
        let (mut m, s) = terminal_mock();
        assert_eq!(run(&mut m, &s).msg, Some(Msg::Converted));
        assert_eq!(m.hotkey_waited.get(), Some(true));
    }

    // ---- 1.8.5 : F10 only the wrong words ----

    #[test]
    fn f10_only_wrong_words_when_asked() {
        let on = AppSettings { f10_only_wrong_words: true, ..settings() };
        // the option on and an answer: only the wrong words are pasted; the keyboard follows the last
        let mut m = Mock::new();
        m.smart = Some("שלום לכולם מה נשמע".into());
        *m.selected.borrow_mut() = Some("שלום לכולם nv bang".into());
        let o = run(&mut m, &on);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום לכולם מה נשמע"));
        // no answer (no word lists, nothing found wrong): everything is converted, as before
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("akuo".into());
        run(&mut m, &on);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
        // option off: never asked
        let mut m = Mock::new();
        m.smart = Some("x".into());
        *m.selected.borrow_mut() = Some("akuo".into());
        run(&mut m, &settings());
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
        assert!(language_after("hello akuo", "hello שלום"));
        assert!(!language_after("שלום ים' שרק", "שלום how are"), "last changed word is English");
    }

    // ---- 1.8.3 : F10 on text typed with Caps Lock ----

    #[test]
    fn f10_on_capitals_to_hebrew_turns_caps_lock_off() {
        assert!(typed_with_caps_lock("AKUO"));
        assert!(typed_with_caps_lock("AKUO 123"));
        assert!(!typed_with_caps_lock("Akuo") && !typed_with_caps_lock("A") && !typed_with_caps_lock("akuo") && !typed_with_caps_lock("שלום"));
        assert!(caps_fixed_to_hebrew("AKUO", "שלום"));
        assert!(!caps_fixed_to_hebrew("שלום AB", "akuo שב"), "mixed text: Caps Lock left alone");
        assert!(!caps_fixed_to_hebrew("AKUO", "AKUO"), "capitals left in the result");
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("AKUO".into());
        let o = run(&mut m, &settings());
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
        assert!(m.happened("caps-off"), "Caps Lock switched off after AKUO -> שלום");
        // small letters, or Hebrew to Latin: Caps Lock left alone
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("akuo".into());
        run(&mut m, &settings());
        assert!(!m.happened("caps-off"));
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("שלום".into());
        run(&mut m, &settings());
        assert!(!m.happened("caps-off"));
        // the user's choice "do not switch Caps Lock off" is kept
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("AKUO".into());
        run(&mut m, &AppSettings { turn_off_caps_lock: false, ..settings() });
        assert!(!m.happened("caps-off"));
    }

    // ---- 1.3.5 : Caps Lock fix (F9) ----

    fn caps(m: &mut Mock, selected: &str) -> Outcome {
        *m.selected.borrow_mut() = Some(selected.into());
        let s = AppSettings { action: Action::Case, switch_language_after_convert: true, ..settings() };
        run(m, &s)
    }

    #[test]
    fn f9_swaps_case_keeps_keyboard_and_turns_caps_lock_off() {
        let mut m = Mock::new();
        let o = caps(&mut m, "hELLO wORLD");
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("Hello World"));
        assert!(m.happened("caps-off"));
        assert!(!m.happened("lang-he") && !m.happened("lang-en"), "F9 never changes the keyboard language");
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"), "user clipboard put back");
    }

    #[test]
    fn f9_same_protections_as_f10() {
        let mut m = Mock::new();
        m.info.password_field = true;
        assert_eq!(caps(&mut m, "aBC").msg, Some(Msg::PasswordField));
        let mut m = Mock::new();
        m.info.exe_name = "C:\\x\\Code.exe".into();
        assert_eq!(caps(&mut m, "aBC").msg, Some(Msg::ExcludedProgram));
        let mut m = Mock::new();
        assert_eq!(caps(&mut m, "123 שלום").msg, Some(Msg::NothingToConvert), "nothing with a case");
        assert!(!m.happened("caps-off"), "Caps Lock left alone when nothing was pasted");
        let mut m = Mock::new();
        m.paste_ok = false;
        assert_eq!(caps(&mut m, "aBC").msg, Some(Msg::KeysBlocked));
        assert!(!m.happened("caps-off"));
    }

    // ---------------------------------------------------------------- 1.4.0: layouts, diagnostic

    #[test]
    fn unsupported_layout_is_refused_before_the_clipboard_is_touched() {
        let mut m = Mock::new();
        m.map = Some(Err("allemand (0x04070407)".into()));
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::LayoutUnsupported), "{}", o.log);
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
        assert!(m.pasted.borrow().is_none());
        assert!(m.saved.is_none(), "the clipboard was never saved");
    }

    #[test]
    fn caps_fix_does_not_depend_on_the_layout() {
        let mut m = Mock::new();
        m.map = Some(Err("allemand".into()));
        *m.selected.borrow_mut() = Some("hELLO".into());
        let s = AppSettings { action: Action::Case, ..settings() };
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("Hello"));
        assert!(!m.map_asked.get(), "F9 never asks for the layout");
    }

    #[test]
    fn azerty_map_is_used_when_the_host_gives_it() {
        use crate::layouts::{build_keymap, reference, LatinKind};
        let mut m = Mock::new();
        m.map = Some(Ok(build_keymap(LatinKind::FrenchAzerty, &reference::french_azerty(), &reference::hebrew()).unwrap()));
        *m.selected.borrow_mut() = Some("qkuo".into());
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
    }

    #[test]
    fn trace_notes_every_step_of_a_success_and_never_the_text() {
        let mut m = Mock::new();
        let mut t = Trace::default();
        let o = run_traced(&mut m, &settings(), &mut t);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        let (last, total) = t.finish(m.now_ms());
        assert_eq!(last, Some(Step::Restore));
        assert!(total > 0);
        let names: Vec<Step> = t.steps.iter().map(|(s, _)| *s).collect();
        for st in [Step::Checks, Step::KeysReleased, Step::ClipboardSave, Step::Copy, Step::Convert, Step::Publish, Step::Verify, Step::Paste, Step::WaitBeforeRestore, Step::Restore] {
            assert!(names.contains(&st), "{st:?} missing in {names:?}");
        }
        assert_eq!(t.chars, Some(4));
        assert_eq!(t.latin, Some("anglais (États-Unis)"));
        assert_eq!(t.info.as_ref().map(|i| i.exe_name.as_str()), Some("notepad.exe"));
    }

    #[test]
    fn rule_disabled_stops_and_selection_only_is_careful_mode() {
        let mut m = Mock::new();
        let mut s = settings();
        assert!(s.set_rule("Notepad.EXE", Some(RuleMode::Disabled)));
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::ExcludedProgram), "{}", o.log);
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
        // selection only: nothing selected -> no "start of the line" fallback
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.line = Some("akuo".into());
        assert!(s.set_rule("notepad.exe", Some(RuleMode::SelectionOnly)));
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::CarefulRule), "{}", o.log);
        // a selected text is still converted
        let mut m = Mock::new();
        let o = run(&mut m, &s);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
    }

    #[test]
    fn a_rule_never_lifts_a_protection() {
        // no rule mode can make a password field or an administrator window convertible
        for mode in [RuleMode::Disabled, RuleMode::SelectionOnly] {
            let mut m = Mock::new();
            m.info.password_field = true;
            let mut s = settings();
            s.set_rule("notepad.exe", Some(mode));
            let o = run(&mut m, &s);
            assert!(matches!(o.msg, Some(Msg::PasswordField) | Some(Msg::ExcludedProgram)), "{:?}", o.msg);
            assert!(m.pasted.borrow().is_none());
        }
    }

    // ---------------------------------------------------------------- 1.4.1: last word (trial)

    fn last_word_mock(line: &str, focus: &str) -> Mock {
        let mut m = Mock::new();
        *m.selected.borrow_mut() = None;
        m.info.selection = Some(Selection::Empty);
        m.info.focus_class = focus.into();
        m.line = Some(line.into());
        m
    }

    fn last_word_settings() -> AppSettings {
        AppSettings { last_word_only: true, ..settings() }
    }

    #[test]
    fn only_the_last_word_is_converted_and_checked_by_a_second_copy() {
        let mut m = last_word_mock("bonjour akuo", "Edit");
        let o = run(&mut m, &last_word_settings());
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
        assert!(m.events.borrow().iter().any(|e| e == "select-last"));
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn off_by_default_the_whole_line_as_before() {
        let mut m = last_word_mock("akuo akuo", "Edit");
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום שלום"));
        assert!(!m.events.borrow().iter().any(|e| e == "select-last"));
    }

    #[test]
    fn a_wrong_selection_is_never_pasted() {
        // right-to-left paragraph: Shift+Left selected something else
        let mut m = last_word_mock("bonjour akuo", "_WwG");
        m.word_selects = Some("bonjour".into());
        let o = run(&mut m, &last_word_settings());
        assert_eq!(o.msg, Some(Msg::SelectText), "{}", o.log);
        assert!(m.pasted.borrow().is_none());
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn excel_unknown_fields_held_keys_and_niqqud_are_safe() {
        // Excel: the usual "start of the line" path (no Shift+Left in a grid)
        let mut m = last_word_mock("x akuo", "EXCEL7");
        let _ = run(&mut m, &last_word_settings());
        assert!(!m.events.borrow().iter().any(|e| e == "select-last"));
        // modifiers held: refused
        let mut m = last_word_mock("x akuo", "Edit");
        m.mods_down = true;
        let o = run(&mut m, &last_word_settings());
        assert_eq!(o.msg, Some(Msg::KeysHeld), "{}", o.log);
        assert!(m.pasted.borrow().is_none());
        // niqqud: the caret moves by grapheme -> refused
        let mut m = last_word_mock("x שָׁלוֹם", "Edit");
        let o = run(&mut m, &last_word_settings());
        assert_eq!(o.msg, Some(Msg::SelectText), "{}", o.log);
        assert!(m.pasted.borrow().is_none());
    }

    #[test]
    fn word_typographic_quote_is_the_geresh_key() {
        // Word turned the ' typed on the w key into a typographic quote
        let mut m = last_word_mock("text akuo\u{2019}", "_WwG");
        let o = run(&mut m, &last_word_settings());
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום,"));
    }

    #[test]
    fn word_quote_and_office_delayed_rendering_keep_the_users_clipboard() {
        // G1: Word renders late (sequence moves after the 2nd capture) and the word has ’
        let mut m = last_word_mock("text akuo\u{2019}", "_WwG");
        m.bump_after_capture = Some(2);
        let o = run(&mut m, &last_word_settings());
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום,"));
        assert!(m.restored.get(), "{}", o.log);
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn wrong_selection_with_delayed_rendering_still_restores_the_clipboard() {
        // G2: right-to-left paragraph, Shift+Left selected something else, Office renders late
        let mut m = last_word_mock("bonjour akuo", "_WwG");
        m.word_selects = Some("our ak".into());
        m.bump_after_capture = Some(2);
        let o = run(&mut m, &last_word_settings());
        assert_eq!(o.msg, Some(Msg::SelectText), "{}", o.log);
        assert!(m.pasted.borrow().is_none());
        assert!(m.restored.get(), "{}", o.log);
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn a_tab_right_before_the_caret_is_refused_at_once() {
        let mut m = last_word_mock("akuo\t", "Edit");
        let o = run(&mut m, &last_word_settings());
        assert_eq!(o.msg, Some(Msg::SelectText), "{}", o.log);
        assert!(!m.events.borrow().iter().any(|e| e == "select-last"), "no key sent");
    }

    // ---------------------------------------------------------------- 1.5.1: speed

    #[test]
    fn an_application_writing_its_copy_in_two_steps_is_waited_for() {
        // first write "ak", then the full text: the second one must be converted
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("ak".into());
        m.late_text = Some("akuo");
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
        assert_eq!(m.clip_text().as_deref(), Some("USER CLIPBOARD"));
    }

    #[test]
    fn settle_and_release_waits_are_short() {
        const _: () = assert!(COPY_POLL_MS <= 5 && SETTLE_MS <= 20 && SETTLE_MAX_MS <= 100 && AFTER_RELEASE_MS <= 20);
    }

    #[test]
    fn g1_waits_for_a_text_written_later_than_the_first_sleep() {
        let mut m = Mock::new();
        *m.selected.borrow_mut() = Some("ak".into());
        m.late_text = Some("akuo");
        m.late_at_sleep = 3; // after 2 quiet sleeps (10 ms): still within the 15 ms window
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        assert_eq!(m.pasted.borrow().as_deref(), Some("שלום"));
    }

    #[test]
    fn g1_never_waits_more_than_its_cap_and_provenance_still_decides() {
        // the application keeps moving the sequence number (same text, same owner): bounded wait
        let mut m = Mock::new();
        m.churn = Some(APP);
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::Converted), "{}", o.log);
        let n = m.sleeps_before_capture.get().unwrap();
        assert!(n <= (SETTLE_MAX_MS / COPY_POLL_MS) as usize + 1, "{n} sleeps before the capture");
        // another program writes during that time: never converted nor pasted
        let mut m = Mock::new();
        m.churn = Some(OTHER);
        let o = go(&mut m);
        assert_eq!(o.msg, Some(Msg::NewCopyKept), "{}", o.log);
        assert!(m.pasted.borrow().is_none());
    }
}
